pub mod discover;
mod event;
mod notify;
pub mod ui;

pub use event::{CancelToken, EventHook, RunEvent};
pub use ui::ArtifactsDir;

use crate::config::case::append_query;
use crate::config::{
    enabled_kv, load_strict, BodySpec, Collection, MultipartValue, Project, Protocol, TestCase,
    WsAction,
};
use crate::cookies::CookieJar;
use crate::engine::{CurlTransport, FormPart, PartValue, ResolvedRequest, Response};
use crate::script::{QuickJsHost, ReqData, RespData, ScriptHost, TestOutcome};
use crate::vars::{VarVal, Vars};
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

/// 运行选项
#[derive(Clone, Default)]
pub struct RunOptions {
    pub tags: Vec<String>,
    pub name_filter: String,
    pub fail_fast: bool,
    pub dry_run: bool,
    pub verbose: bool,
    /// 响应落盘目录（-o）：每用例一个 JSON（meta + body）
    pub output_dir: Option<std::path::PathBuf>,
    /// send 模式：成功也填充 full_response（交互展示用）
    pub send_mode: bool,
    /// 并发档位：None 串行；Some(n) 独立用例并发（依赖捕获链/带脚本的仍串行在前）
    pub parallel: Option<usize>,
    /// 协作式取消（Desktop 停止按钮 / Ctrl-C）
    pub cancel: Option<CancelToken>,
    /// 界面用例的证据目录（截图 / 失败现场）；None 时放到系统临时目录
    pub artifacts: Option<ArtifactsDir>,
    /// Web 用例显示浏览器窗口（--headed）
    pub headed: bool,
    /// 录屏会话：由 session / workflow / verify 在运行开始前建好；None = 不录屏
    pub video: Option<crate::video::session::VideoHandle>,
}

/// 响应快照里响应体的字符上限：用例通过
pub const SNAPSHOT_BODY_CHARS_PASSED: usize = 8_000;
/// 响应快照里响应体的字符上限：用例失败（保留更多现场，辅助 AI 自修复）
pub const SNAPSHOT_BODY_CHARS_FAILED: usize = 16_000;
/// 请求快照里请求体的字符上限
pub const REQUEST_BODY_CHARS: usize = 8_000;

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// 请求快照：实际发出的请求（变量已替换、pre 脚本已改写、自动 Cookie 已加入；secret 变量值已脱敏）
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RequestSnapshot {
    /// HTTP 方法 / "GRPC" / "WS"
    pub method: String,
    /// HTTP·WS 地址；gRPC 为「地址/包.服务/方法」
    pub url: String,
    /// HTTP 头 / gRPC 元数据 / WS 握手头
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    /// 请求体文本（multipart 每个字段一行；gRPC 流式输入为 JSON 数组；WS 为空）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// body 被截断
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// exec 用例的工作目录（解析后的绝对路径）；其他协议为空
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
}

/// 响应快照（进报告与运行历史：通过的保留 8000 字符供回看，失败的保留 16000 字符辅助 AI 自修复）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ResponseSnapshot {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// exec 用例的标准错误（截断上限与 body 相同）；其他协议为空
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    pub duration_ms: u64,
    /// body 被截断（完整响应需重新发送）
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// 响应体原始字节数
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub size: u64,
    #[serde(default, skip_serializing_if = "Protocol::is_http")]
    pub protocol: Protocol,
    /// 消息时间线（WebSocket / gRPC；条数与每条长度有上限）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<crate::engine::Frame>,
    /// 界面用例的证据：每一步的记录与截图（截图文件在证据目录里）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<crate::engine::ui::UiEvidence>,
    /// HTTP 流式响应汇总（非流式省略）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<crate::engine::StreamSummary>,
}

/// 状态文字：HTTP / WebSocket 显示数字，gRPC 显示状态名，界面用例执行完为「完成」（Web 有页面状态码时显示数字）；没有响应为 -
pub fn status_text(protocol: Protocol, status: u16, responded: bool) -> String {
    match (protocol, responded) {
        (_, false) => "-".into(),
        (Protocol::Grpc, true) => crate::config::protocols::grpc_code_name(status),
        (Protocol::Web, true) if status > 0 => status.to_string(),
        (Protocol::Web | Protocol::Android | Protocol::Desktop | Protocol::Vnc, true) => {
            "完成".into()
        }
        _ => status.to_string(),
    }
}

/// 状态是否异常
pub fn status_is_bad(protocol: Protocol, status: u16, responded: bool) -> bool {
    !responded
        || match protocol {
            Protocol::Http | Protocol::Web => status >= 400,
            Protocol::Ws => status != 101,
            Protocol::Grpc => status != 0,
            Protocol::Android | Protocol::Desktop | Protocol::Vnc => false,
            Protocol::Exec => status != 0,
        }
}

/// 一次交换的结果：统一成 RespData，后面的 capture / post / expect / tests 与协议无关
struct Exchanged {
    resp: RespData,
    /// 交换过程中产生的断言（WebSocket 步骤里的 receive / waitFor / 步骤 capture）
    outcomes: Vec<TestOutcome>,
}

/// 响应是否为二进制（图片 / 文件下载等）：按 Content-Type，或内容不是合法 UTF-8
pub fn is_binary(headers: &[(String, String)], body: &[u8]) -> bool {
    let ct = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.to_ascii_lowercase())
        .unwrap_or_default();
    let binary_ct = [
        "image/",
        "audio/",
        "video/",
        "application/octet-stream",
        "application/pdf",
        "application/zip",
        "application/gzip",
        "font/",
    ]
    .iter()
    .any(|p| ct.starts_with(p))
        && !ct.starts_with("image/svg");
    binary_ct || std::str::from_utf8(body).is_err()
}

/// 单用例执行结果
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CaseResult {
    pub rel: String,
    pub name: String,
    /// 用例的场景描述；setup / teardown 与配置错误的占位结果为空
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub tags: Vec<String>,
    /// HTTP 方法；gRPC 为 GRPC，WebSocket 为 WS
    pub method: String,
    /// HTTP / WebSocket 地址；gRPC 为「地址/包.服务/方法」
    pub url: String,
    #[serde(default, skip_serializing_if = "Protocol::is_http")]
    pub protocol: Protocol,
    /// HTTP 状态码（WebSocket 为握手状态，成功 101）；gRPC 为 gRPC 状态码（0 = OK）
    pub status: u16,
    pub duration_ms: u64,
    pub skipped: bool,
    pub error: Option<String>,
    pub tests: Vec<TestOutcome>,
    /// 编译出的 curl 命令（dry-run / -v 展示）
    pub curl_cmd: Option<String>,
    /// 实际发出的请求（dry-run 与发送失败也有）
    #[serde(default)]
    pub request: Option<RequestSnapshot>,
    /// body 内容预览（dry-run 展示用，截断）
    pub body_preview: Option<String>,
    /// 失败时的响应快照
    pub response_snapshot: Option<ResponseSnapshot>,
    /// 完整响应（send 模式交互展示用）
    pub full_response: Option<crate::script::RespData>,
    /// 二进制响应的原始字节（send 模式；图片预览 / 另存为）
    #[serde(skip)]
    pub raw_body: Option<std::sync::Arc<Vec<u8>>>,
    /// 脚本 console.log 输出（已脱敏）
    #[serde(default)]
    pub logs: Vec<String>,
    /// 用例结束的时刻（Unix 毫秒）；多端混合运行的时间线据此排序。0 = 未记录
    #[serde(default)]
    pub finished_at_ms: u64,
}

impl CaseResult {
    /// 记下结束时刻（只记一次：并发工作线程里已记过的不覆盖）
    pub(crate) fn stamped(mut self) -> Self {
        if self.finished_at_ms == 0 {
            self.finished_at_ms = crate::history::now_ms();
        }
        self
    }

    pub fn passed(&self) -> bool {
        !self.skipped && self.error.is_none() && self.tests.iter().all(|t| t.pass)
    }

    /// 拿到了响应（gRPC 的 OK 是 0，不能用 status 是否为 0 判断）
    pub fn responded(&self) -> bool {
        self.response_snapshot.is_some()
            || self.full_response.is_some()
            || (matches!(self.protocol, Protocol::Http | Protocol::Ws) && self.status > 0)
    }

    /// 状态列文字：200 / 101 / OK / NOT_FOUND；没有响应时为 -
    pub fn status_text(&self) -> String {
        status_text(self.protocol, self.status, self.responded())
    }

    /// 状态是否算异常（标红）：没有响应、HTTP ≥ 400、WebSocket 握手没成功、gRPC 非 OK
    pub fn status_is_bad(&self) -> bool {
        status_is_bad(self.protocol, self.status, self.responded())
    }

    /// 错误/占位构造器（统一 5 处样板）
    pub fn placeholder(rel: &str, name: &str, error: Option<String>) -> Self {
        Self {
            rel: rel.to_string(),
            name: name.to_string(),
            description: String::new(),
            tags: vec![],
            method: "-".into(),
            url: "-".into(),
            protocol: Protocol::Http,
            status: 0,
            duration_ms: 0,
            skipped: false,
            error,
            tests: vec![],
            curl_cmd: None,
            request: None,
            body_preview: None,
            response_snapshot: None,
            full_response: None,
            raw_body: None,
            logs: vec![],
            finished_at_ms: 0,
        }
    }
}

/// 项目上下文（一次 run 内共享）
#[derive(Clone)]
pub struct ProjectCtx {
    pub project: Project,
    pub env_vars: BTreeMap<String, String>,
    /// 敏感变量值清单（输出层脱敏用，保留兼容）
    pub secret_values: Vec<String>,
    /// 敏感变量名 → 值映射（按需脱敏：仅对本次运行中引用的 secret 变量生效）
    pub secret_vars: BTreeMap<String, String>,
    /// 加载上下文阶段（如 proxy 配置）已引用的 secret 变量名
    pub initial_used_secrets: std::collections::BTreeSet<String>,
    /// 代理规则（codebaby.json 的 proxy + CODEBABY_PROXY 覆盖）
    pub proxy: crate::engine::proxy::ProxyPolicy,
}

pub use crate::cookies::{OriginStorage, WebStorage};

/// 一个用户的登录态：Cookie + 网页存储。切换用户 = 换一份
#[derive(Debug, Clone, Default)]
pub struct UserSession {
    pub cookies: CookieJar,
    pub storage: WebStorage,
}

/// 跨请求的会话状态：运行时捕获的变量 + 默认用户的登录态（Cookie、网页存储）+ 其他用户各自的登录态。
/// 一次运行内自动共享；Desktop 在本次会话内跨「发送」保持（[`Runner::seed`] / [`Runner::state`]）
#[derive(Debug, Clone, Default)]
pub struct SessionState {
    pub vars: BTreeMap<String, VarVal>,
    pub cookies: CookieJar,
    pub storage: WebStorage,
    /// 命名用户（流程步骤的 `as`）的登录态，不含默认用户
    pub users: BTreeMap<String, UserSession>,
}

impl SessionState {
    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
            && self.cookies.is_empty()
            && self.storage.is_empty()
            && self.users.is_empty()
    }

    /// 后来者覆盖：同名变量 / 同一 Cookie / 同一站点的网页存储以 other 为准
    pub fn merge(&mut self, other: &SessionState) {
        self.vars
            .extend(other.vars.iter().map(|(k, v)| (k.clone(), v.clone())));
        self.cookies.merge(&other.cookies);
        self.storage
            .extend(other.storage.iter().map(|(k, v)| (k.clone(), v.clone())));
        for (name, u) in &other.users {
            let mine = self.users.entry(name.clone()).or_default();
            mine.cookies.merge(&u.cookies);
            mine.storage
                .extend(u.storage.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
    }
}

/// 编排器：discover → filter → execute（顺序/并行）→ results
#[derive(Clone)]
pub struct Runner {
    ctx: ProjectCtx,
    /// 执行引擎（libcurl binding）
    transport: CurlTransport,
    script: QuickJsHost,
    runtime_vars: BTreeMap<String, VarVal>,
    /// 当前用户的登录态：Cookie + 网页存储（HTTP / Web 用例共用）
    cookies: CookieJar,
    storage: WebStorage,
    /// 暂时不用的用户的登录态（含被切走的默认用户，键为空字符串）
    parked_users: BTreeMap<String, UserSession>,
    /// 当前用户（None = 默认用户）
    user: Option<String>,
    /// 运行期事件回调（caseStarted / log / caseFinished / notice）
    hook: Option<EventHook>,
    /// 非用例级提示（teardown 失败等），由上层渲染
    notices: Vec<String>,
    /// 界面用例共享的浏览器 / 已安装的 APK（一次运行内复用）
    ui: std::sync::Arc<std::sync::Mutex<ui::UiResources>>,
    /// 本次运行中实际引用过的变量名（跨并发用例共享，用于按需 secret 脱敏）
    used_vars: std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
}

impl Runner {
    pub fn new(ctx: ProjectCtx) -> Self {
        let used_vars =
            std::sync::Arc::new(std::sync::Mutex::new(ctx.initial_used_secrets.clone()));
        Self {
            script: QuickJsHost::with_proxy(ctx.proxy.clone()),
            ctx,
            transport: CurlTransport::new(),
            runtime_vars: BTreeMap::new(),
            cookies: CookieJar::default(),
            storage: WebStorage::new(),
            parked_users: BTreeMap::new(),
            user: None,
            hook: None,
            notices: vec![],
            ui: Default::default(),
            used_vars,
        }
    }

    /// 以已有会话状态开始（Desktop 单发：带上之前捕获的 token / Cookie）
    pub fn seed(&mut self, state: SessionState) {
        self.runtime_vars = state.vars;
        self.cookies = state.cookies;
        self.storage = state.storage;
        self.parked_users = state.users;
        self.user = None;
    }

    /// 当前会话状态（运行结束后回传给 Desktop 会话）：以默认用户为主，不管此刻正以谁的身份在跑
    pub fn state(&self) -> SessionState {
        let mut users = self.parked_users.clone();
        let current = UserSession {
            cookies: self.cookies.clone(),
            storage: self.storage.clone(),
        };
        let default = match &self.user {
            None => current,
            Some(name) => {
                users.insert(name.clone(), current);
                users.remove("").unwrap_or_default()
            }
        };
        SessionState {
            vars: self.runtime_vars.clone(),
            cookies: default.cookies,
            storage: default.storage,
            users,
        }
    }

    /// 切换用户：每个用户有各自的 Cookie 与网页存储，捕获的变量仍然共享。None = 默认用户；
    /// 第一次用到的用户从空白登录态开始
    pub fn switch_user(&mut self, name: Option<&str>) {
        let want = name.filter(|n| !n.is_empty());
        if want == self.user.as_deref() {
            return;
        }
        let parked = UserSession {
            cookies: std::mem::take(&mut self.cookies),
            storage: std::mem::take(&mut self.storage),
        };
        self.parked_users
            .insert(self.user.clone().unwrap_or_default(), parked);
        let next = self
            .parked_users
            .remove(want.unwrap_or(""))
            .unwrap_or_default();
        self.cookies = next.cookies;
        self.storage = next.storage;
        self.user = want.map(String::from);
    }

    /// 安装事件回调（Desktop 进度 / CLI `--json-stream`）
    pub fn set_hook(&mut self, hook: EventHook) {
        self.hook = Some(hook);
    }

    /// 取走运行期提示（teardown 失败等）
    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    fn emit(&self, ev: RunEvent) {
        if let Some(h) = &self.hook {
            h(&ev);
        }
    }

    fn notice(&mut self, message: String) {
        self.emit(RunEvent::Notice {
            message: message.clone(),
        });
        self.notices.push(message);
    }

    fn cancelled(opts: &RunOptions) -> bool {
        opts.cancel
            .as_ref()
            .map(|c| c.is_cancelled())
            .unwrap_or(false)
    }

    /// 构建某个用例的变量作用域：project < env < 集合链 < runtime
    fn vars_for(&self, chain: &[Collection]) -> Vars {
        let mut v = Vars::new();
        v.track_used(self.used_vars.clone());
        v.push_str_layer(self.ctx.project.vars.plain());
        v.push_str_layer(self.ctx.env_vars.clone());
        for c in chain {
            v.push_str_layer(c.vars.plain());
        }
        v.push_layer(self.runtime_vars.clone());
        v
    }

    /// 扫描脚本源码中提及的 secret 变量名，记入已使用集合（保守匹配变量名子串）
    fn mark_script_secrets(&self, script: &str) {
        if self.ctx.secret_vars.is_empty() || script.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.used_vars.lock() {
            for name in self.ctx.secret_vars.keys() {
                if script.contains(name.as_str()) {
                    guard.insert(name.clone());
                }
            }
        }
    }

    /// 本次运行中实际被引用的 secret 值清单（未被引用的 secret 不参与全局子串脱敏）。
    /// 若 `secret_vars` 为空但 `secret_values` 非空（手构上下文的兼容场景），退化为全部 `secret_values`。
    pub(crate) fn active_secret_values(&self) -> Vec<String> {
        if self.ctx.secret_vars.is_empty() {
            return self.ctx.secret_values.clone();
        }
        let Ok(guard) = self.used_vars.lock() else {
            return self.ctx.secret_values.clone();
        };
        let mut out: Vec<String> = guard
            .iter()
            .filter_map(|name| self.ctx.secret_vars.get(name))
            .filter(|v| !v.is_empty())
            .cloned()
            .collect();
        // 长的优先替换，避免短子串截断长 secret
        out.sort_by_key(|v| std::cmp::Reverse(v.len()));
        out.dedup();
        out
    }

    /// cur 相对 prev 新进入的目录层级（浅 → 深，含 cur 自身）
    fn entering_levels(prev: Option<&Path>, cur: &Path) -> Vec<std::path::PathBuf> {
        // 计算双方祖先链，取 cur 链中 prev 链前缀之后的部分
        let chain_of = |p: &Path| -> Vec<std::path::PathBuf> {
            let mut out = vec![];
            let mut acc = std::path::PathBuf::new();
            for seg in p.components() {
                use std::path::Component;
                match seg {
                    Component::RootDir | Component::Prefix(_) => {
                        acc.push(seg.as_os_str());
                    }
                    Component::Normal(n) => {
                        acc.push(n);
                        out.push(acc.clone());
                    }
                    _ => {}
                }
            }
            out
        };
        let cur_chain = chain_of(cur);
        let prev_len = prev
            .map(|p| {
                let pc = chain_of(p);
                // prev 是 cur 的祖先时：取其链长度；否则公共祖先长度
                let mut common = 0;
                for (a, b) in pc.iter().zip(cur_chain.iter()) {
                    if a == b {
                        common += 1;
                    } else {
                        break;
                    }
                }
                common
            })
            .unwrap_or(0);
        cur_chain[prev_len.min(cur_chain.len())..].to_vec()
    }

    /// name 过滤同时匹配用例名与文件名 stem（--name enable 能命中 03-enable.json）
    fn matches_filter(tags: &[String], name: &str, file_stem: &str, opts: &RunOptions) -> bool {
        if opts.tags.is_empty() && opts.name_filter.is_empty() {
            return true;
        }
        if !opts.tags.is_empty()
            && !opts
                .tags
                .iter()
                .any(|t| tags.iter().any(|x| x.eq_ignore_ascii_case(t)))
        {
            return false;
        }
        if !opts.name_filter.is_empty() {
            let kw = opts.name_filter.to_lowercase();
            if !name.to_lowercase().contains(&kw) && !file_stem.to_lowercase().contains(&kw) {
                return false;
            }
        }
        true
    }

    /// 执行全部发现用例：默认串行；--parallel N 时两阶段（依赖串行 → 独立并发）
    pub fn run(
        &mut self,
        cases: &[discover::DiscoveredCase],
        opts: &RunOptions,
        mut sink: impl FnMut(&CaseResult),
    ) -> Result<Vec<CaseResult>> {
        let hook = self.hook.clone();
        let mut sink = move |r: &CaseResult| {
            if let Some(h) = &hook {
                h(&RunEvent::CaseFinished {
                    result: crate::report::CaseReport::from_result(r, true),
                });
            }
            sink(r);
        };
        if opts.parallel.is_some() && !opts.dry_run {
            return self.run_parallel(cases, opts, sink);
        }
        self.run_serial(cases, opts, &mut sink)
    }

    /// 两阶段并行：带脚本或消费捕获变量的用例串行在前，其余按 chunk 并发
    fn run_parallel(
        &mut self,
        cases: &[discover::DiscoveredCase],
        opts: &RunOptions,
        mut sink: impl FnMut(&CaseResult),
    ) -> Result<Vec<CaseResult>> {
        let width = opts.parallel.unwrap().max(1);
        // 收集全部脚本写入的变量名（跨用例依赖判定）
        let mut written: Vec<String> = vec![];
        for dc in cases {
            if let Ok(c) = load_strict::<TestCase>(&dc.path) {
                for n in c.var_writes() {
                    if !written.contains(&n) {
                        written.push(n);
                    }
                }
            }
        }
        let consumes_written = |c: &TestCase| -> bool {
            let texts = c.referencing_texts();
            let mut found = false;
            for t in texts {
                for w in &written {
                    let ph = format!("{{{{{w}}}}}");
                    let env_ref = format!("env.{w}");
                    if t.contains(&ph) || t.contains(&env_ref) {
                        found = true;
                    }
                }
            }
            found
        };

        // 过滤 + 分类（保持原序）
        let mut serial: Vec<&discover::DiscoveredCase> = vec![];
        let mut parallel: Vec<&discover::DiscoveredCase> = vec![];
        for dc in cases {
            let Ok(case) = load_strict::<TestCase>(&dc.path) else {
                continue;
            };
            if !selected_case(dc, &case, opts) {
                continue;
            }
            // 写变量的（脚本 / capture）与读这些变量的都串行，保证捕获先于引用
            // 界面用例同样串行：共用一个浏览器 / 一台设备，截图证据按顺序可读
            let depends = !case.pre.is_empty()
                || !case.post.is_empty()
                || !case.capture.is_empty()
                || case.cases.is_some()
                || consumes_written(&case)
                || case.protocol().is_ui();
            if depends {
                serial.push(dc);
            } else {
                parallel.push(dc);
            }
        }

        let mut results: Vec<CaseResult> = vec![];
        // 阶段1：串行（含 setup/teardown 跟踪）
        if !serial.is_empty() {
            let ser: Vec<discover::DiscoveredCase> = serial.into_iter().cloned().collect();
            let mut sub_opts = opts.clone();
            sub_opts.parallel = None;
            let rs = self.run_serial(&ser, &sub_opts, &mut |r| sink(r))?;
            let stop = opts.fail_fast && rs.iter().any(|r| !r.passed() && !r.skipped);
            results.extend(rs);
            if stop {
                return Ok(results);
            }
        }
        // 阶段2：独立用例由 width 个工作线程领取执行（不按批等待：慢用例不拖住其他线程）；
        // 结果按原顺序交给 sink。跳过 setup/teardown；fail_fast 时不再领取新用例
        let jobs: Vec<discover::DiscoveredCase> = parallel.into_iter().cloned().collect();
        let next = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let jobs = std::sync::Arc::new(jobs);
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Vec<CaseResult>)>();
        let mut workers = vec![];
        for _ in 0..width.min(jobs.len()) {
            let (jobs, next, stop, tx) = (jobs.clone(), next.clone(), stop.clone(), tx.clone());
            let mut runner = self.clone();
            let o = RunOptions {
                verbose: opts.verbose,
                output_dir: opts.output_dir.clone(),
                cancel: opts.cancel.clone(),
                artifacts: opts.artifacts.clone(),
                headed: opts.headed,
                video: opts.video.clone(),
                ..Default::default()
            };
            let fail_fast = opts.fail_fast;
            workers.push(std::thread::spawn(move || loop {
                if stop.load(std::sync::atomic::Ordering::Relaxed) || Self::cancelled(&o) {
                    break;
                }
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(dc) = jobs.get(i) else { break };
                let mut out: Vec<CaseResult> = vec![];
                let _ =
                    runner.run_serial(std::slice::from_ref(dc), &o, &mut |x| out.push(x.clone()));
                if fail_fast && out.iter().any(|r| !r.passed() && !r.skipped) {
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if tx.send((i, out)).is_err() {
                    break;
                }
            }));
        }
        drop(tx);
        // 按原顺序吐出：先到的乱序结果暂存，等前面的到齐
        let mut pending: BTreeMap<usize, Vec<CaseResult>> = BTreeMap::new();
        let mut emit = 0usize;
        for (i, rs) in rx {
            pending.insert(i, rs);
            while let Some(rs) = pending.remove(&emit) {
                for r in rs {
                    let r = r.stamped();
                    sink(&r);
                    results.push(r);
                }
                emit += 1;
            }
        }
        // fail_fast / 取消时序号可能不连续：剩下的按序补上
        for (_, rs) in pending {
            for r in rs {
                let r = r.stamped();
                sink(&r);
                results.push(r);
            }
        }
        for w in workers {
            let _ = w.join();
        }
        Ok(results)
    }

    /// 执行全部发现用例（按 rel 路径序；目录进出触发集合 setup/teardown）
    ///
    /// 副作用隔离：先按 filters 计划存活用例，setup/teardown 仅为存活用例的目录执行
    /// —— `--tag smoke` 只读跑法不会触发其他集合的造数脚本
    fn run_serial(
        &mut self,
        cases: &[discover::DiscoveredCase],
        opts: &RunOptions,
        sink: &mut dyn FnMut(&CaseResult),
    ) -> Result<Vec<CaseResult>> {
        let mut results = vec![];
        let mut prev_dir: Option<std::path::PathBuf> = None;
        let mut active_dirs: Vec<std::path::PathBuf> = vec![]; // 当前进入的目录层级（浅→深）

        // ---- 计划阶段：加载 + 过滤（加载失败保留执行，报告配置错误）----
        let mut planned: Vec<(&discover::DiscoveredCase, Option<TestCase>)> = vec![];
        for dc in cases {
            match load_strict::<TestCase>(&dc.path) {
                Ok(case) => {
                    if selected_case(dc, &case, opts) {
                        planned.push((dc, Some(case)));
                    }
                }
                Err(_) => planned.push((dc, None)),
            }
        }

        for (dc, case_opt) in planned {
            if Self::cancelled(opts) {
                break;
            }
            let case_dir = dc
                .path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_default();

            // ---- 进入新目录层级：执行新增层级的 setup（浅 → 深）----
            if prev_dir.as_deref() != Some(case_dir.as_path())
                && !case_opt.as_ref().is_some_and(|case| case.skip)
            {
                let new_levels = Self::entering_levels(prev_dir.as_deref(), &case_dir);
                for lvl in &new_levels {
                    active_dirs.push(lvl.clone());
                    if !opts.dry_run {
                        if let Some(r) = self.run_collection_script(lvl, "setup") {
                            let r = r.stamped();
                            sink(&r);
                            results.push(r);
                            if opts.fail_fast {
                                return self.finish_teardown(opts, active_dirs, results);
                            }
                        }
                    }
                }
                prev_dir = Some(case_dir);
            }

            let case = match case_opt {
                Some(c) => c,
                None => {
                    let e = load_strict::<TestCase>(&dc.path)
                        .err()
                        .map(|e| format!("{e:#}"))
                        .unwrap_or_else(|| "配置错误".into());
                    let name = dc
                        .path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    let r = CaseResult::placeholder(&dc.rel, &name, Some(e));
                    let r = r.stamped();
                    sink(&r);
                    results.push(r);
                    if opts.fail_fast {
                        break;
                    }
                    continue;
                }
            };

            // 合并集合级 tags，计算展示名
            let mut all_tags: Vec<String> = dc.chain.iter().flat_map(|c| c.tags.clone()).collect();
            all_tags.extend(case.tags.iter().cloned());
            let name = display_name(dc, &case);

            // ---- 数据驱动展开（用例 × 行）----
            let rows = match case_rows(dc, &case) {
                Ok(rows) => rows,
                Err(e) => {
                    let r =
                        self.error_result(dc, &name, &all_tags, format!("数据文件加载失败: {e}"));
                    let r = r.stamped();
                    sink(&r);
                    results.push(r);
                    if opts.fail_fast {
                        break;
                    }
                    continue;
                }
            };

            let mut stop = false;
            for (i, row) in rows.iter().enumerate() {
                if Self::cancelled(opts) {
                    stop = true;
                    break;
                }
                let inst_name = instance_name(&name, i, row.as_ref());
                let r = self.execute_case(dc, &case, &all_tags, &inst_name, row.as_ref(), opts);
                let bad = !r.passed() && !r.skipped;
                let r = r.stamped();
                sink(&r);
                results.push(r);
                if opts.fail_fast && bad {
                    stop = true;
                    break;
                }
            }
            if stop {
                break;
            }
        }

        self.finish_teardown(opts, active_dirs, results)
    }

    /// teardown：活跃层级深 → 浅，无论成败执行（失败仅 stderr 提示）
    fn finish_teardown(
        &mut self,
        opts: &RunOptions,
        active_dirs: Vec<std::path::PathBuf>,
        results: Vec<CaseResult>,
    ) -> Result<Vec<CaseResult>> {
        if !opts.dry_run {
            for lvl in active_dirs.iter().rev() {
                if let Some(r) = self.run_collection_script(lvl, "teardown") {
                    self.notice(format!(
                        "[teardown] {} {}",
                        lvl.display(),
                        r.error.as_deref().unwrap_or("")
                    ));
                }
            }
        }
        Ok(results)
    }

    /// 执行某目录 collection.json 的 setup/teardown；失败返回合成结果
    fn run_collection_script(&mut self, dir: &Path, kind: &str) -> Option<CaseResult> {
        let cfg_path = dir.join("collection.json");
        let Ok(col) = load_strict::<Collection>(&cfg_path) else {
            return None;
        };
        let script = match kind {
            "setup" => &col.setup,
            _ => &col.teardown,
        };
        if script.is_empty() {
            return None;
        }
        let display_name = if col.name.is_empty() {
            dir.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            col.name.clone()
        };
        let env = {
            let mut v = Vars::new();
            v.push_str_layer(self.ctx.project.vars.plain());
            v.push_str_layer(self.ctx.env_vars.clone());
            v.push_str_layer(col.vars.plain());
            v.push_layer(self.runtime_vars.clone());
            v.env_snapshot()
        };
        // 失败结果：文件 = 该 collection.json（相对项目根，点开即是集合配置），方法列显示 setup / teardown
        let rel = discover::find_project_root(dir)
            .and_then(|root| {
                cfg_path
                    .strip_prefix(&root)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
            })
            .unwrap_or_else(|| cfg_path.display().to_string());
        let failed = |error: String| {
            let mut r =
                CaseResult::placeholder(&rel, &format!("集合 {kind}：{display_name}"), Some(error));
            r.method = kind.to_string();
            r.url = String::new();
            r
        };
        self.mark_script_secrets(script);
        match self.script.run_scoped(&self.runtime_vars, &env, script) {
            Ok(out) => {
                if let Some(e) = out.error {
                    return Some(failed(format!("{kind} 脚本失败: {e}")));
                }
                self.runtime_vars.extend(out.vars);
            }
            Err(e) => return Some(failed(format!("{kind} 宿主错误: {e:#}"))),
        }
        None
    }

    fn error_result(
        &self,
        dc: &discover::DiscoveredCase,
        name: &str,
        tags: &[String],
        msg: String,
    ) -> CaseResult {
        CaseResult {
            rel: dc.rel.clone(),
            name: name.to_string(),
            description: String::new(),
            tags: tags.to_vec(),
            method: "-".into(),
            url: "-".into(),
            protocol: Protocol::Http,
            status: 0,
            duration_ms: 0,
            skipped: false,
            error: Some(msg),
            tests: vec![],
            curl_cmd: None,
            request: None,
            body_preview: None,
            response_snapshot: None,
            full_response: None,
            raw_body: None,
            logs: vec![],
            finished_at_ms: 0,
        }
    }

    fn execute_case(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        tags: &[String],
        name: &str,
        row: Option<&crate::config::DataRow>,
        opts: &RunOptions,
    ) -> CaseResult {
        let mut vars = self.vars_for(&dc.chain);
        // 数据驱动行变量：优先级最高
        if let Some(row) = row {
            vars.push_layer(row.clone());
        }
        let mut result = CaseResult {
            rel: dc.rel.clone(),
            name: name.to_string(),
            description: case.description.clone(),
            tags: tags.to_vec(),
            method: "-".into(),
            url: "-".into(),
            protocol: case.protocol(),
            status: 0,
            duration_ms: 0,
            skipped: case.skip,
            error: None,
            tests: vec![],
            curl_cmd: None,
            request: None,
            body_preview: None,
            response_snapshot: None,
            full_response: None,
            raw_body: None,
            logs: vec![],
            finished_at_ms: 0,
        };
        if case.skip {
            return result;
        }
        self.emit(RunEvent::CaseStarted {
            file: dc.rel.clone(),
            name: name.to_string(),
        });

        if let Some(e) = case.spec_error() {
            result.error = Some(e);
            return result;
        }
        let protocol = case.protocol();
        result.protocol = protocol;
        self.mark_script_secrets(&case.pre);
        self.mark_script_secrets(&case.post);
        for t in &case.tests {
            self.mark_script_secrets(t);
        }
        let env_view = vars.env_snapshot();
        let exchanged = match protocol {
            Protocol::Http => self.exchange_http(dc, case, &vars, &env_view, &mut result, opts),
            Protocol::Grpc => self.exchange_grpc(dc, case, &vars, &env_view, &mut result, opts),
            Protocol::Ws => self.exchange_ws(dc, case, row, &vars, &env_view, &mut result, opts),
            Protocol::Web => self.exchange_web(dc, case, row, &vars, &env_view, &mut result, opts),
            Protocol::Android => {
                self.exchange_android(dc, case, row, &vars, &env_view, &mut result, opts)
            }
            Protocol::Desktop => self.exchange_desktop(dc, case, row, &vars, &mut result, opts),
            Protocol::Vnc => self.exchange_vnc(dc, case, row, &vars, &mut result, opts),
            Protocol::Exec => self.exchange_exec(dc, case, &vars, &mut result, opts),
        };
        let Some(Exchanged {
            resp: resp_data,
            outcomes: step_outcomes,
        }) = exchanged
        else {
            // 发送失败 / 校验失败等分支没有走 finalize_result：这里补一次脱敏（幂等）
            self.redact_result(&mut result);
            return result;
        };
        result.status = resp_data.status;
        result.duration_ms = resp_data.time_ms;

        let actual = crate::expect::Actual {
            status: resp_data.status,
            headers: &resp_data.headers,
            body: &resp_data.body,
            stderr: &resp_data.stderr,
            protocol,
            frames: &resp_data.frames,
            stream: resp_data.stream.as_ref(),
        };
        // ---- capture：声明式捕获，先于 post 脚本（脚本里可直接用捕获到的变量）----
        let mut outcomes: Vec<TestOutcome> = step_outcomes;
        if !case.capture.is_empty() {
            let captured = crate::expect::capture(&case.capture, &actual);
            self.runtime_vars.extend(captured.vars);
            outcomes.extend(captured.failures);
        }

        // ---- post 脚本 ----
        if !case.post.is_empty() {
            let mut runtime = self.runtime_vars.clone();
            match self
                .script
                .run_post(&resp_data, &runtime, &env_view, &case.post)
            {
                Ok(out) => {
                    if let Some(e) = out.error {
                        result.error = Some(format!("post 脚本失败: {e}"));
                    } else {
                        runtime.extend(out.vars);
                        self.runtime_vars = runtime;
                    }
                    self.collect_logs(&mut result, &dc.rel, &out.logs);
                }
                Err(e) => {
                    result.error = Some(format!("post 脚本宿主错误: {e:#}"));
                }
            }
        }

        // ---- 断言：expect（声明式，含旧写法 expectStatus）→ tests（JS）----
        let mut env_vars = self.vars_for(&dc.chain);
        if let Some(row) = row {
            env_vars.push_layer(row.clone());
        }
        let mut expect = case.expect.clone().unwrap_or_default();
        if expect.status.is_none() {
            expect.status = case.expect_status.clone();
        }
        if !expect.is_empty() {
            let mut with_runtime = env_vars.clone();
            with_runtime.push_layer(self.runtime_vars.clone());
            outcomes.extend(crate::expect::evaluate_with_redact(
                &expect,
                &actual,
                &with_runtime,
                &|s| self.redact_str(s),
            ));
        }
        if !case.tests.is_empty() {
            let env_now = env_vars.env_snapshot();
            match self
                .script
                .eval_tests(&resp_data, &self.runtime_vars, &env_now, &case.tests)
            {
                Ok(ts) => outcomes.extend(ts),
                Err(e) => result.error = Some(format!("tests 宿主错误: {e:#}")),
            }
        }
        result.tests = outcomes;

        // ---- 收尾：send 快照 / 失败快照 / 响应落盘（-o）/ 输出脱敏 ----
        self.finalize_result(&mut result, dc, &resp_data, opts);
        result
    }

    /// HTTP：组装请求 → pre 脚本 → 残留占位符检查 → Cookie → 编译 curl（dry-run 到此）→ 发送
    fn exchange_http(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        vars: &Vars,
        env_view: &BTreeMap<String, VarVal>,
        result: &mut CaseResult,
        opts: &RunOptions,
    ) -> Option<Exchanged> {
        // ---- 构建请求（变量替换 + headers 继承合并）----
        let spec = case.request.as_ref().expect("HTTP 用例");
        result.method = spec.method.clone();
        result.url = spec.url.clone();
        let timeout = spec.timeout_ms.unwrap_or(self.ctx.project.timeout_ms);
        // 集合链 headers（浅→深）→ 用例 headers 覆盖（key 小写归一防重复发送）
        let mut merged_headers: BTreeMap<String, (String, String)> = BTreeMap::new();
        for c in &dc.chain {
            for (k, v) in enabled_kv(&c.headers) {
                merged_headers.insert(k.to_lowercase(), (k.clone(), v.to_string()));
            }
        }
        for (k, v) in enabled_kv(&spec.headers) {
            merged_headers.insert(k.to_lowercase(), (k.clone(), v.to_string()));
        }
        let mut headers: Vec<(String, String)> = merged_headers
            .values()
            .map(|(k, v)| (k.clone(), vars.render(v)))
            .collect();
        let body = spec.body.as_ref();
        let body_str = body.and_then(|b| b.render_with(|t| vars.render(t)));
        if let Some(ct) = body.and_then(|b| b.default_content_type()) {
            if !merged_headers.contains_key("content-type") {
                headers.push(("Content-Type".into(), ct.into()));
            }
        }
        let case_dir = dc.path.parent().unwrap_or(std::path::Path::new("."));
        let multipart = match body {
            Some(BodySpec::Multipart { multipart }) => multipart
                .iter()
                .map(|(k, v)| FormPart {
                    name: vars.render(k),
                    value: match v {
                        MultipartValue::Text(t) => PartValue::Text(vars.render(t)),
                        MultipartValue::File {
                            file,
                            filename,
                            content_type,
                        } => PartValue::File {
                            path: case_dir.join(vars.render(file)),
                            filename: filename.as_ref().map(|f| vars.render(f)),
                            content_type: content_type.clone(),
                        },
                    },
                })
                .collect(),
            _ => vec![],
        };
        let query: Vec<(String, String)> = enabled_kv(&spec.query)
            .map(|(k, v)| (vars.render(k), vars.render(v)))
            .collect();
        let stream_disabled = spec.stream.as_ref().is_some_and(|s| s.is_disabled());
        let stream_opts = spec
            .stream
            .as_ref()
            .and_then(|s| s.to_options(|t| vars.render(t)));
        let mut req = ResolvedRequest {
            method: spec.method.clone(),
            url: append_query(&vars.render(&spec.url), &query),
            headers,
            body: body_str,
            multipart,
            timeout_ms: timeout,
            retry: spec.retry.unwrap_or(0),
            insecure: spec.insecure.unwrap_or(false),
            follow_redirects: spec.follow_redirects.unwrap_or(false),
            proxy: self.ctx.proxy.clone(),
            stream: stream_opts,
            stream_disabled,
        };

        // ---- pre 脚本 ----
        if !case.pre.is_empty() {
            let req_data = ReqData {
                method: req.method.clone(),
                url: req.url.clone(),
                headers: req.headers.iter().cloned().collect(),
                body: req.body.clone(),
            };
            if let Some(rd) = self.run_pre_script(dc, case, env_view, req_data, result)? {
                req.method = rd.method;
                req.url = rd.url;
                req.headers = rd.headers.into_iter().collect();
                req.body = rd.body;
            }
            // pre 写入的新变量参与最终渲染
            let vars2 = self.vars_for(&dc.chain);
            req.url = vars2.render(&req.url);
            req.headers = req
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), vars2.render(v)))
                .collect();
            if let Some(b) = &req.body {
                req.body = Some(vars2.render(b));
            }
            for part in &mut req.multipart {
                match &mut part.value {
                    PartValue::Text(t) => *t = vars2.render(t),
                    PartValue::File { path, .. } => {
                        *path = vars2.render(&path.to_string_lossy()).into()
                    }
                }
            }
            if let Some(so) = &mut req.stream {
                if let Some(u) = &mut so.until {
                    *u = vars2.render(u);
                }
                if let Some(c) = &mut so.concat {
                    *c = vars2.render(c);
                }
            }
        }

        result.url = req.url.clone();

        // ---- 残留占位符检查：真实执行时未定义变量提前清晰报错 ----
        // （dry-run 跳过：运行时捕获变量在前序未执行时残留属预期审阅内容）
        if !opts.dry_run {
            let mut texts = vec![req.url.clone()];
            texts.extend(req.headers.iter().map(|(_, v)| v.clone()));
            if let Some(b) = &req.body {
                texts.push(b.clone());
            }
            for part in &req.multipart {
                texts.push(match &part.value {
                    PartValue::Text(t) => t.clone(),
                    PartValue::File { path, .. } => path.to_string_lossy().into_owned(),
                });
            }
            if let Some(so) = &req.stream {
                texts.extend(so.until.iter().cloned());
                texts.extend(so.concat.iter().cloned());
            }
            if let Some(e) = leftover_error(&texts) {
                result.error = Some(e);
                return None;
            }
        }

        // ---- Cookie：自动带上之前响应设置的 Cookie（用例显式写了 Cookie 头则以用例为准）----
        if self.ctx.project.cookies
            && !req
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        {
            if let Some(cookie) = self.cookies.header_for(&req.url, crate::history::now_ms()) {
                req.headers.push(("Cookie".into(), cookie));
            }
        }

        // ---- 编译 curl 命令展示（dry-run / -v）----
        let inv = match self.transport.compile(&req) {
            Ok(i) => i,
            Err(e) => {
                result.error = Some(format!("编译 curl 失败: {e:#}"));
                return None;
            }
        };
        result.curl_cmd = Some(inv.shell());
        let body_text = match (&req.body, req.multipart.is_empty()) {
            (_, false) => req
                .multipart
                .iter()
                .map(|p| match &p.value {
                    PartValue::Text(t) => format!("{}={t}", p.name),
                    PartValue::File { path, .. } => {
                        format!("{}=@{}", p.name, path.to_string_lossy())
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
            (Some(b), true) => b.clone(),
            (None, true) => String::new(),
        };
        result.request =
            Some(self.request_snapshot(&req.method, &req.url, &req.headers, &body_text));

        if opts.dry_run {
            if let Some(content) = &inv.body {
                let mut preview: String = content.chars().take(800).collect();
                if content.len() > 800 {
                    preview.push('…');
                }
                result.body_preview = Some(preview);
            }
            self.redact_result(result);
            return None;
        }

        // ---- 执行 ----
        let rel = dc.rel.clone();
        let resp: Response =
            match self
                .transport
                .execute_streaming(&req, opts.cancel.as_ref(), &|ev| match ev {
                    crate::engine::StreamCallbackEvent::Started {
                        status,
                        format,
                        ttfb_ms,
                        headers,
                    } => {
                        let headers = headers
                            .iter()
                            .map(|(k, v)| (k.clone(), self.redact_str(v)))
                            .collect();
                        self.emit(RunEvent::StreamStarted {
                            file: rel.clone(),
                            status: *status,
                            format: *format,
                            ttfb_ms: *ttfb_ms,
                            headers,
                        });
                    }
                    crate::engine::StreamCallbackEvent::Frame(f) => {
                        let frame = crate::engine::Frame {
                            sent: f.sent,
                            kind: f.kind.clone(),
                            data: self.redact_str(&f.data),
                            event: f.event.as_ref().map(|s| self.redact_str(s)),
                            id: f.id.as_ref().map(|s| self.redact_str(s)),
                            at_ms: f.at_ms,
                        };
                        self.emit(RunEvent::StreamFrame {
                            file: rel.clone(),
                            frame,
                        });
                    }
                }) {
                Ok(r) => r,
                Err(e) => {
                    result.error = Some(format!("{e:#}"));
                    return None;
                }
            };
        result.status = resp.status;
        result.duration_ms = resp.time_ms;
        if self.ctx.project.cookies && resp.status > 0 {
            let set_cookies = resp
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
                .map(|(_, v)| v.as_str());
            self.cookies
                .store(&req.url, set_cookies, crate::history::now_ms());
        }

        let binary = is_binary(&resp.headers, &resp.body);
        if opts.send_mode && binary && resp.stream.is_none() {
            result.raw_body = Some(std::sync::Arc::new(resp.body.clone()));
        }
        let body_text = resp.body_text();
        let mut resp_data = RespData::http(
            resp.status,
            resp.time_ms,
            resp.size,
            resp.headers.clone(),
            body_text,
        );
        resp_data.frames = resp.frames;
        resp_data.stream = resp.stream;

        if let Some(e) = &resp.transport_error {
            let expects_stop_reason = case
                .expect
                .as_ref()
                .and_then(|ex| ex.stream.as_ref())
                .is_some_and(|se| se.stop_reason.is_some());
            let is_expected_stream_timeout = expects_stop_reason
                && resp_data.stream.as_ref().is_some_and(|s| {
                    matches!(
                        s.stop_reason,
                        crate::engine::StopReason::IdleTimeout | crate::engine::StopReason::Timeout
                    )
                });
            if !is_expected_stream_timeout {
                result.error = Some(format!("传输错误: {e}"));
                if resp_data.stream.is_some() {
                    self.finalize_result(result, dc, &resp_data, opts);
                } else {
                    self.redact_result(result);
                }
                return None;
            }
        }

        Some(Exchanged {
            resp: resp_data,
            outcomes: vec![],
        })
    }

    /// exec：替换变量 → 等价命令（dry-run 到此）→ 残留占位符与工作目录检查 → 执行。
    /// 退出码作 status、stdout 作 body、stderr 单列；没写 expect.exitCode 时隐含一条「exitCode = 0」
    fn exchange_exec(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        vars: &Vars,
        result: &mut CaseResult,
        opts: &RunOptions,
    ) -> Option<Exchanged> {
        use crate::engine::exec;
        let spec = case.exec.as_ref().expect("exec 用例");
        result.method = "EXEC".into();
        let run = vars.render(&spec.run);
        result.url = run.replace("\r\n", "\n").replace('\n', " ⏎ ");
        let env: Vec<(String, String)> = spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), vars.render(v)))
            .collect();
        let cwd_text = spec.cwd.as_ref().map(|c| vars.render(c));
        let root = discover::find_project_root(&dc.path)
            .unwrap_or_else(|| dc.path.parent().unwrap_or(Path::new(".")).to_path_buf());
        let cwd = match &cwd_text {
            Some(c) if Path::new(c).is_absolute() => std::path::PathBuf::from(c),
            Some(c) => root.join(c),
            None => root,
        };
        // 用例路径可能是相对路径（send 传入的文件名）：先补成绝对路径；
        // 存在时再规范化（报告与等价命令里看到的就是实际进入的目录）
        let cwd = if cwd.is_absolute() {
            cwd
        } else {
            std::env::current_dir().map(|d| d.join(&cwd)).unwrap_or(cwd)
        };
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        result.curl_cmd = Some(exec::equivalent_command(&run, &cwd, &env));
        let mut snapshot = self.request_snapshot("EXEC", &run, &env, "");
        snapshot.cwd = self.redact_str(&cwd.to_string_lossy());
        result.request = Some(snapshot);

        let timeout_text = spec.timeout.clone().unwrap_or_else(|| "30s".into());
        let timeout_ms = match &spec.timeout {
            None => exec::EXEC_DEFAULT_TIMEOUT_MS,
            Some(t) => match crate::config::ui::parse_duration_ms(t) {
                Ok(ms) => ms,
                Err(e) => {
                    result.error = Some(format!("exec 的 timeout 写法不对：{e}"));
                    return None;
                }
            },
        };

        if opts.dry_run {
            self.redact_result(result);
            return None;
        }
        let mut texts = vec![run.clone()];
        texts.extend(cwd_text.iter().cloned());
        texts.extend(env.iter().map(|(_, v)| v.clone()));
        if let Some(e) = leftover_error(&texts) {
            result.error = Some(e);
            return None;
        }
        if !cwd.is_dir() {
            result.error = Some(format!("工作目录不存在：{}", cwd.display()));
            return None;
        }

        let out = match exec::run(&exec::ExecRequest {
            run,
            cwd,
            env,
            timeout: Duration::from_millis(timeout_ms),
            cancel: opts.cancel.clone(),
        }) {
            Ok(o) => o,
            Err(e) => {
                result.error = Some(format!("启动命令失败：{e}"));
                return None;
            }
        };
        result.duration_ms = out.duration_ms;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let mut logs = vec![];
        for (name, truncated, total) in [
            ("stdout", out.stdout_truncated, out.stdout_total),
            ("stderr", out.stderr_truncated, out.stderr_total),
        ] {
            if truncated {
                logs.push(format!(
                    "{name} 超过 1 MiB，只保留了前 1 MiB（共 {total} 字节）"
                ));
            }
        }
        self.collect_logs(result, &dc.rel, &logs);
        if out.cancelled {
            result.error = Some("已取消".into());
            return None;
        }
        if out.timed_out {
            let mut e = format!("命令在 {timeout_text} 内没有结束，已结束整个进程组");
            let tail = stderr.trim_end();
            if !tail.is_empty() {
                let n = tail.chars().count();
                let tail: String = tail.chars().skip(n.saturating_sub(500)).collect();
                e.push_str(&format!("\nstderr: {tail}"));
            }
            result.error = Some(e);
            return None;
        }

        // 退出码进 u16：Windows 上超出范围（含负数）的截到 u16::MAX
        let code = out
            .exit
            .map(|c| u16::try_from(c).unwrap_or(u16::MAX))
            .unwrap_or(u16::MAX);
        let mut outcomes = vec![];
        let wants_exit = case.expect.as_ref().is_some_and(|e| e.exit_code.is_some());
        if !wants_exit {
            outcomes.push(TestOutcome {
                expr: "exitCode = 0".into(),
                pass: code == 0,
                detail: (code != 0).then(|| format!("实际 {code}")),
                actual: Some(code.to_string()),
            });
        }
        let resp = RespData {
            status: code,
            time_ms: out.duration_ms,
            size: out.stdout_total,
            headers: vec![],
            body: stdout,
            stderr,
            protocol: Protocol::Exec,
            frames: vec![],
            evidence: None,
            stream: None,
        };
        Some(Exchanged { resp, outcomes })
    }

    /// pre 脚本：Ok(Some) = 脚本改写后的请求；Err(()) = 失败（错误已写入 result）
    fn run_pre_script(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        env_view: &BTreeMap<String, VarVal>,
        req: ReqData,
        result: &mut CaseResult,
    ) -> Option<Option<ReqData>> {
        match self
            .script
            .run_pre(req, &self.runtime_vars, env_view, &case.pre)
        {
            Ok(out) => {
                if let Some(e) = out.error {
                    result.error = Some(format!("pre 脚本失败: {e}"));
                    return None;
                }
                self.runtime_vars.extend(out.vars);
                self.collect_logs(result, &dc.rel, &out.logs);
                Some(out.req)
            }
            Err(e) => {
                result.error = Some(format!("pre 脚本宿主错误: {e:#}"));
                None
            }
        }
    }

    /// 集合链 + 用例自己的请求头 / 元数据（浅 → 深，用例最后；键名不分大小写去重），值已替换变量
    fn merged_headers(
        &self,
        dc: &discover::DiscoveredCase,
        own: &BTreeMap<String, crate::config::KvValue>,
        vars: &Vars,
        skip: &[&str],
    ) -> Vec<(String, String)> {
        let mut merged: BTreeMap<String, (String, String)> = BTreeMap::new();
        for c in &dc.chain {
            for (k, v) in enabled_kv(&c.headers) {
                merged.insert(k.to_lowercase(), (k.clone(), v.to_string()));
            }
        }
        for (k, v) in enabled_kv(own) {
            merged.insert(k.to_lowercase(), (k.clone(), v.to_string()));
        }
        merged
            .into_iter()
            .filter(|(lk, _)| {
                !skip.iter().any(|s| {
                    lk == s || (s.ends_with('*') && lk.starts_with(s.trim_end_matches('*')))
                })
            })
            .map(|(_, (k, v))| (k, vars.render(&v)))
            .collect()
    }

    /// gRPC：组装调用 → pre 脚本 → 残留占位符检查 → 等价 grpcurl 命令（dry-run 到此，配置了 .proto 时离线校验方法与消息）→ 调用
    fn exchange_grpc(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        vars: &Vars,
        env_view: &BTreeMap<String, VarVal>,
        result: &mut CaseResult,
        opts: &RunOptions,
    ) -> Option<Exchanged> {
        use crate::engine::grpc;
        let spec = case.grpc.as_ref().expect("gRPC 用例");
        result.method = "GRPC".into();
        // 集合的公共请求头同样作为元数据发送（HTTP 专用的头跳过；gRPC 元数据名一律小写）
        const RESERVED: [&str; 9] = [
            "content-type",
            "content-length",
            "user-agent",
            "host",
            "connection",
            "te",
            "accept",
            "accept-encoding",
            "grpc-*",
        ];
        let mut metadata: Vec<(String, String)> = self
            .merged_headers(dc, &spec.metadata, vars, &RESERVED)
            .into_iter()
            .map(|(k, v)| (k.to_lowercase(), v))
            .collect();
        let mut target = vars.render(&spec.target);
        let mut method = vars.render(&spec.method);
        let streaming_input = spec.messages.is_some();
        let mut messages: Vec<String> = spec
            .outgoing()
            .iter()
            .map(|m| vars.render(&serde_json::to_string(m).unwrap_or_default()))
            .collect();

        if !case.pre.is_empty() {
            // 脚本里：req.url = 地址，req.method = 包.服务/方法，req.headers = 元数据，req.body = 消息 JSON（messages 时为数组）
            let body = if streaming_input {
                format!("[{}]", messages.join(","))
            } else {
                messages.first().cloned().unwrap_or_default()
            };
            let req = ReqData {
                method: method.clone(),
                url: target.clone(),
                headers: metadata.iter().cloned().collect(),
                body: Some(body),
            };
            if let Some(rd) = self.run_pre_script(dc, case, env_view, req, result)? {
                target = rd.url;
                method = rd.method;
                metadata = rd.headers.into_iter().collect();
                let body = rd.body.unwrap_or_default();
                messages = match serde_json::from_str::<serde_json::Value>(&body) {
                    Ok(serde_json::Value::Array(items)) if streaming_input => {
                        items.iter().map(|m| m.to_string()).collect()
                    }
                    _ => vec![body],
                };
            }
            let vars2 = self.vars_for(&dc.chain);
            target = vars2.render(&target);
            method = vars2.render(&method);
            metadata = metadata
                .into_iter()
                .map(|(k, v)| (k, vars2.render(&v)))
                .collect();
            messages = messages.iter().map(|m| vars2.render(m)).collect();
        }
        result.url = format!("{}/{}", target.trim_end_matches('/'), method);

        if !opts.dry_run {
            let mut texts = vec![target.clone(), method.clone()];
            texts.extend(metadata.iter().map(|(_, v)| v.clone()));
            texts.extend(messages.iter().cloned());
            if let Some(e) = leftover_error(&texts) {
                result.error = Some(e);
                return None;
            }
        }
        let root = discover::find_project_root(&dc.path);
        let source = match grpc::Source::from_config(
            root.as_deref().unwrap_or(Path::new(".")),
            &self.ctx.project.grpc,
        ) {
            Ok(s) => s,
            Err(e) => {
                result.error = Some(format!("{e:#}"));
                return None;
            }
        };
        let call = grpc::GrpcCall {
            target,
            method,
            messages,
            metadata,
            timeout_ms: spec.timeout_ms.unwrap_or(self.ctx.project.timeout_ms),
            insecure: spec.insecure.unwrap_or(false),
            source,
            proxy: self.ctx.proxy.clone(),
        };
        result.curl_cmd = Some(grpc::grpcurl_command(&call, root.as_deref()));
        let grpc_body = if streaming_input {
            format!("[{}]", call.messages.join(","))
        } else {
            call.messages.first().cloned().unwrap_or_default()
        };
        result.request =
            Some(self.request_snapshot("GRPC", &result.url, &call.metadata, &grpc_body));

        if opts.dry_run {
            result.body_preview = Some(clip_preview(&call.messages.join("\n")));
            // 配置了 .proto：不连服务也能确认方法存在、消息字段写对了
            if matches!(call.source, grpc::Source::Protos { .. })
                && leftover_error(&call.messages).is_none()
            {
                if let Err(e) = grpc::check_offline(&call.method, &call.messages, &call.source) {
                    result.error = Some(format!("{e:#}"));
                }
            }
            self.redact_result(result);
            return None;
        }

        let reply = match grpc::call(&call) {
            Ok(r) => r,
            Err(e) => {
                result.error = Some(format!("{e:#}"));
                self.redact_result(result);
                return None;
            }
        };
        let mut frames: Vec<crate::engine::Frame> = reply
            .sent
            .iter()
            .map(|m| crate::engine::Frame {
                sent: true,
                kind: "message".into(),
                data: m.to_string(),
                event: None,
                id: None,
                at_ms: 0,
            })
            .collect();
        frames.extend(reply.messages.iter().map(|m| crate::engine::Frame {
            sent: false,
            kind: "message".into(),
            data: m.to_string(),
            event: None,
            id: None,
            at_ms: reply.time_ms,
        }));
        let resp = RespData {
            status: reply.code,
            time_ms: reply.time_ms,
            size: reply.size,
            headers: reply.metadata.clone(),
            body: reply.body().to_string(),
            stderr: String::new(),
            protocol: Protocol::Grpc,
            frames,
            evidence: None,
            stream: None,
        };
        Some(Exchanged {
            resp,
            outcomes: vec![],
        })
    }

    /// WebSocket：握手（被拒时以握手状态作为结果）→ 按步骤收发，receive / waitFor 的断言与捕获即时生效
    #[allow(clippy::too_many_arguments)]
    fn exchange_ws(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        row: Option<&crate::config::DataRow>,
        vars: &Vars,
        env_view: &BTreeMap<String, VarVal>,
        result: &mut CaseResult,
        opts: &RunOptions,
    ) -> Option<Exchanged> {
        use crate::engine::ws;
        let spec = case.ws.as_ref().expect("WebSocket 用例");
        result.method = "WS".into();
        let query: Vec<(String, String)> = enabled_kv(&spec.query)
            .map(|(k, v)| (vars.render(k), vars.render(v)))
            .collect();
        let mut url = append_query(&vars.render(&spec.url), &query);
        let mut headers =
            self.merged_headers(dc, &spec.headers, vars, &["content-type", "content-length"]);
        if !case.pre.is_empty() {
            let req = ReqData {
                method: "GET".into(),
                url: url.clone(),
                headers: headers.iter().cloned().collect(),
                body: None,
            };
            if let Some(rd) = self.run_pre_script(dc, case, env_view, req, result)? {
                url = rd.url;
                headers = rd.headers.into_iter().collect();
            }
            let vars2 = self.vars_for(&dc.chain);
            url = vars2.render(&url);
            headers = headers
                .into_iter()
                .map(|(k, v)| (k, vars2.render(&v)))
                .collect();
        }
        result.url = url.clone();
        let http_url = ws::normalize_url(&url)
            .map(|u| u.replacen("ws", "http", 1))
            .unwrap_or_default();
        if !opts.dry_run {
            let mut texts = vec![url.clone()];
            texts.extend(headers.iter().map(|(_, v)| v.clone()));
            if let Some(e) = leftover_error(&texts) {
                result.error = Some(e);
                return None;
            }
            if self.ctx.project.cookies
                && !headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            {
                if let Some(cookie) = self.cookies.header_for(&http_url, crate::history::now_ms()) {
                    headers.push(("Cookie".into(), cookie));
                }
            }
        }
        let conn = ws::WsConnect {
            url,
            headers,
            subprotocols: spec.subprotocols.iter().map(|p| vars.render(p)).collect(),
            timeout_ms: spec.timeout_ms.unwrap_or(self.ctx.project.timeout_ms),
            insecure: spec.insecure.unwrap_or(false),
            proxy: self.ctx.proxy.clone(),
        };
        let sends: Vec<String> = spec
            .steps
            .iter()
            .filter_map(|s| s.send.as_ref().map(|v| render_ws_send(v, vars)))
            .collect();
        result.curl_cmd = Some(ws::websocat_command(&conn, &sends));
        result.request = Some(self.request_snapshot("WS", &conn.url, &conn.headers, ""));
        if opts.dry_run {
            result.body_preview = Some(clip_preview(
                &spec
                    .steps
                    .iter()
                    .enumerate()
                    .map(|(i, s)| format!("#{} {}", i + 1, describe_ws_step(s, vars)))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
            self.redact_result(result);
            return None;
        }

        let (mut session, hs) = match ws::connect(&conn) {
            Ok(x) => x,
            Err(e) => {
                result.error = Some(format!("{e:#}"));
                self.redact_result(result);
                return None;
            }
        };
        if self.ctx.project.cookies {
            let set_cookies = hs
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
                .map(|(_, v)| v.as_str());
            self.cookies
                .store(&http_url, set_cookies, crate::history::now_ms());
        }
        if hs.status != 101 {
            // 握手被拒：结果就是这次 HTTP 响应（expect.status 写 401 / 403 可断言）
            // 没写 expect.status 却握手失败：对话一步都没进行，不能算通过
            let outcomes = if case.expected_status().is_none() {
                let first = hs
                    .body
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                vec![TestOutcome {
                    expr: "握手 status = 101".into(),
                    pass: false,
                    detail: Some(format!(
                        "握手被拒：实际 {}{}",
                        hs.status,
                        if first.is_empty() {
                            String::new()
                        } else {
                            format!("（{first}）")
                        }
                    )),
                    ..Default::default()
                }]
            } else {
                vec![]
            };
            let resp = RespData {
                status: hs.status,
                time_ms: session.elapsed_ms(),
                size: hs.body.len() as u64,
                headers: hs.headers,
                body: hs.body,
                stderr: String::new(),
                protocol: Protocol::Ws,
                frames: vec![],
                evidence: None,
                stream: None,
            };
            return Some(Exchanged { resp, outcomes });
        }

        let mut outcomes: Vec<TestOutcome> = vec![];
        let default_wait = conn.timeout_ms;
        for (i, step) in spec.steps.iter().enumerate() {
            if Self::cancelled(opts) {
                break;
            }
            let n = i + 1;
            let step_vars = || {
                let mut v = self.vars_for(&dc.chain);
                if let Some(row) = row {
                    v.push_layer(row.clone());
                }
                v
            };
            let wait = Duration::from_millis(step.timeout_ms.unwrap_or(default_wait).max(1));
            let fail = |expr: String, detail: String| TestOutcome {
                expr,
                pass: false,
                detail: Some(detail),
                ..Default::default()
            };
            let Some(action) = step.action() else {
                outcomes.push(fail(
                    format!("#{n} 步骤"),
                    "每一步只能写一个动作：send / sendBinary / receive / waitFor / wait / close"
                        .into(),
                ));
                break;
            };
            match action {
                WsAction::Send | WsAction::SendBinary => {
                    let v = step_vars();
                    let text = match (&step.send, &step.send_binary) {
                        (Some(val), _) => render_ws_send(val, &v),
                        (_, Some(b)) => v.render(b),
                        _ => unreachable!(),
                    };
                    let label = format!("#{n} {} {}", action.label(), clip_preview_short(&text));
                    if let Some(e) = leftover_error(std::slice::from_ref(&text)) {
                        outcomes.push(fail(label, e));
                        break;
                    }
                    let sent = if action == WsAction::Send {
                        session.send_text(&text)
                    } else {
                        use base64::Engine;
                        match base64::engine::general_purpose::STANDARD.decode(text.trim()) {
                            Ok(bytes) => session.send_binary(bytes),
                            Err(e) => Err(anyhow::anyhow!("sendBinary 不是合法的 base64：{e}")),
                        }
                    };
                    if let Err(e) = sent {
                        outcomes.push(fail(label, format!("{e:#}")));
                        break;
                    }
                }
                WsAction::Receive | WsAction::WaitFor => {
                    let matcher = if action == WsAction::Receive {
                        step.receive.clone()
                    } else {
                        step.wait_for.clone()
                    }
                    .unwrap_or_default();
                    let v = step_vars();
                    let expect = crate::expect::Expect {
                        body: matcher.clone(),
                        ..Default::default()
                    };
                    let summary = if matcher.is_empty() {
                        "任意消息".to_string()
                    } else {
                        crate::expect::describe_matchers(&matcher, &v)
                    };
                    let label = format!("#{n} {} {summary}", action.label());
                    let started = Instant::now();
                    let mut matched: Option<(usize, Vec<TestOutcome>)> = None;
                    let mut last_fail: Vec<TestOutcome> = vec![];
                    let mut why = String::new();
                    loop {
                        let left = wait.saturating_sub(started.elapsed());
                        match session.recv(left) {
                            Ok(ws::Recv::Message(idx)) => {
                                let data = session.frames[idx].data.clone();
                                let actual = crate::expect::Actual {
                                    status: 101,
                                    headers: &[],
                                    body: &data,
                                    stderr: "",
                                    protocol: Protocol::Ws,
                                    frames: &[],
                                    stream: None,
                                };
                                let checks = crate::expect::evaluate(&expect, &actual, &v);
                                if checks.iter().all(|c| c.pass) {
                                    matched = Some((idx, checks));
                                    break;
                                }
                                if action == WsAction::Receive {
                                    last_fail = checks;
                                    break;
                                }
                            }
                            Ok(ws::Recv::Closed) => {
                                let (code, reason) = session
                                    .closed_by_server
                                    .clone()
                                    .unwrap_or((1006, String::new()));
                                why = format!(
                                    "连接已被服务端关闭（{code}{}）",
                                    if reason.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" {reason}")
                                    }
                                );
                                break;
                            }
                            Ok(ws::Recv::Timeout) => {
                                why = format!(
                                    "{} ms 内没有收到{}的消息",
                                    wait.as_millis(),
                                    if action == WsAction::WaitFor {
                                        "满足条件"
                                    } else {
                                        ""
                                    }
                                );
                                break;
                            }
                            Err(e) => {
                                why = format!("{e:#}");
                                break;
                            }
                        }
                    }
                    match matched {
                        Some((idx, checks)) => {
                            outcomes.push(TestOutcome {
                                expr: label,
                                pass: true,
                                detail: None,
                                ..Default::default()
                            });
                            let _ = checks;
                            if !step.capture.is_empty() {
                                let data = session.frames[idx].data.clone();
                                let actual = crate::expect::Actual {
                                    status: 101,
                                    headers: &[],
                                    body: &data,
                                    stderr: "",
                                    protocol: Protocol::Ws,
                                    frames: &[],
                                    stream: None,
                                };
                                let captured = crate::expect::capture(&step.capture, &actual);
                                self.runtime_vars.extend(captured.vars);
                                let failed = !captured.failures.is_empty();
                                outcomes.extend(captured.failures.into_iter().map(|mut f| {
                                    f.expr = format!("#{n} {}", f.expr);
                                    f
                                }));
                                if failed {
                                    break;
                                }
                            }
                        }
                        None if !last_fail.is_empty() => {
                            let detail = last_fail
                                .iter()
                                .filter(|c| !c.pass)
                                .map(|c| {
                                    format!(
                                        "{} → {}",
                                        c.expr.replacen("body", "消息", 1),
                                        c.detail.clone().unwrap_or_default()
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("；");
                            outcomes.push(fail(label, detail));
                            break;
                        }
                        None => {
                            outcomes.push(fail(label, why));
                            break;
                        }
                    }
                }
                WsAction::Wait => {
                    let _ = session.drain_for(Duration::from_millis(step.wait.unwrap_or(0)));
                }
                WsAction::Close => {
                    let _ = session.close(step.close.as_ref().map(|c| c.code()).unwrap_or(1000));
                }
            }
        }
        if session.is_open() {
            let _ = session.close(1000);
        }
        let received: Vec<serde_json::Value> = session
            .frames
            .iter()
            .filter(|f| !f.sent && f.kind != "close")
            .map(ws::frame_value)
            .collect();
        let mut headers = hs.headers;
        if let Some((code, reason)) = &session.closed_by_server {
            headers.push(("ws-close-code".into(), code.to_string()));
            headers.push(("ws-close-reason".into(), reason.clone()));
        }
        let resp = RespData {
            status: hs.status,
            time_ms: session.elapsed_ms(),
            size: session.received_bytes,
            headers,
            body: serde_json::Value::Array(received).to_string(),
            stderr: String::new(),
            protocol: Protocol::Ws,
            frames: session.frames.clone(),
            evidence: None,
            stream: None,
        };
        Some(Exchanged { resp, outcomes })
    }

    fn finalize_result(
        &self,
        result: &mut CaseResult,
        dc: &discover::DiscoveredCase,
        resp_data: &RespData,
        opts: &RunOptions,
    ) {
        if opts.send_mode {
            result.full_response = Some(resp_data.clone());
        }
        // 快照：失败的多留一些给 AI 自修复；通过的也留，历史里能回看「当时返回了什么」
        let limit = if result.passed() {
            SNAPSHOT_BODY_CHARS_PASSED
        } else {
            SNAPSHOT_BODY_CHARS_FAILED
        };
        let binary = resp_data.stream.is_none()
            && (is_binary(&resp_data.headers, resp_data.body.as_bytes())
                || resp_data.body.contains('\u{FFFD}'));
        // R-acec：先脱敏再截断，避免密值被截断点劈开漏出半截
        let (body, body_truncated) = if binary {
            (
                format!(
                    "<二进制响应 {} 字节，未保存到历史；发送该用例可预览 / 另存为>",
                    resp_data.size
                ),
                false,
            )
        } else {
            let redacted = self.redact_str(&resp_data.body);
            let truncated = redacted.chars().count() > limit;
            let text = if truncated {
                redacted.chars().take(limit).collect()
            } else {
                redacted
            };
            (text, truncated)
        };
        // exec 的标准错误：与 body 同一截断上限，任一路截断都算截断
        let redacted_stderr = self.redact_str(&resp_data.stderr);
        let stderr_truncated = redacted_stderr.chars().count() > limit;
        let stderr: String = if stderr_truncated {
            redacted_stderr.chars().take(limit).collect()
        } else {
            redacted_stderr
        };
        let stream = resp_data.stream.as_ref().map(|s| {
            let redacted = self.redact_str(&s.concat_text);
            let truncated = s.concat_truncated || redacted.chars().count() > limit;
            let concat_text = if redacted.chars().count() > limit {
                redacted.chars().take(limit).collect()
            } else {
                redacted
            };
            crate::engine::StreamSummary {
                concat_text,
                concat_truncated: truncated,
                ..s.clone()
            }
        });
        result.response_snapshot = Some(ResponseSnapshot {
            status: resp_data.status,
            headers: resp_data.headers.clone(),
            truncated: body_truncated || stderr_truncated,
            body,
            stderr,
            size: resp_data.size,
            duration_ms: resp_data.time_ms,
            protocol: resp_data.protocol,
            // 时间线进历史：最多 200 条，先脱敏再每条截到 500 字符（R-acec）
            frames: resp_data
                .frames
                .iter()
                .take(200)
                .map(|f| {
                    let mut f = f.clone();
                    let data = self.redact_str(&f.data);
                    f.data = if data.chars().count() > 500 {
                        format!("{}…", data.chars().take(500).collect::<String>())
                    } else {
                        data
                    };
                    f.event = f.event.as_ref().map(|s| self.redact_str(s));
                    f.id = f.id.as_ref().map(|s| self.redact_str(s));
                    f
                })
                .collect(),
            evidence: resp_data.evidence.clone(),
            stream,
        });
        if let Some(dir) = &opts.output_dir {
            let file = dir.join(format!("{}.resp.json", dc.rel.trim_end_matches(".json")));
            if let Some(parent) = file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // 落盘也打码：先按 secret 变量值脱敏（请求快照里的头值已是 ****，收不到原文），再按响应头名、本用例请求凭据替换成 ****
            let secrets = result
                .request
                .as_ref()
                .map(|r| {
                    if resp_data.protocol == Protocol::Exec {
                        crate::mask::exec_secrets(&r.headers, &r.url)
                    } else {
                        crate::mask::header_secrets(&r.headers)
                    }
                })
                .unwrap_or_default();
            let headers: Vec<(String, String)> = resp_data
                .headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        self.redact_str(&crate::mask::mask_header_value(k, v).0),
                    )
                })
                .collect();
            let frames: Vec<crate::engine::Frame> = resp_data
                .frames
                .iter()
                .map(|f| crate::engine::Frame {
                    data: crate::mask::replace_secrets(&self.redact_str(&f.data), &secrets),
                    event: f
                        .event
                        .as_ref()
                        .map(|s| crate::mask::replace_secrets(&self.redact_str(s), &secrets)),
                    id: f
                        .id
                        .as_ref()
                        .map(|s| crate::mask::replace_secrets(&self.redact_str(s), &secrets)),
                    ..f.clone()
                })
                .collect();
            let mut payload = serde_json::json!({
                "case": dc.rel,
                "name": &result.name,
                "status": resp_data.status,
                "durationMs": resp_data.time_ms,
                "headers": headers,
                "body": crate::mask::replace_secrets(&self.redact_str(&resp_data.body), &secrets),
                "frames": frames,
                "evidence": resp_data.evidence,
            });
            if let Some(st) = &resp_data.stream {
                let mut st = st.clone();
                st.concat_text =
                    crate::mask::replace_secrets(&self.redact_str(&st.concat_text), &secrets);
                payload["stream"] = serde_json::to_value(st).unwrap_or(serde_json::Value::Null);
            }
            if resp_data.protocol == Protocol::Exec {
                payload["stderr"] = serde_json::Value::String(crate::mask::replace_secrets(
                    &self.redact_str(&resp_data.stderr),
                    &secrets,
                ));
            }
            let _ = crate::fsx::write(
                &file,
                serde_json::to_vec_pretty(&payload).unwrap_or_default(),
            );
        }
        self.redact_result(result);
    }

    /// 脚本日志：脱敏后挂到结果上并实时发出 log 事件
    fn collect_logs(&self, result: &mut CaseResult, rel: &str, logs: &[String]) {
        for l in logs {
            let line = self.redact_str(l);
            self.emit(RunEvent::Log {
                file: rel.to_string(),
                line: line.clone(),
            });
            result.logs.push(line);
        }
    }

    /// 界面步骤描述里的敏感值（填写的密码等）
    fn redact_evidence(&self, ev: &mut crate::engine::ui::UiEvidence) {
        for s in &mut ev.steps {
            s.title = self.redact_str(&s.title);
            if let Some(d) = &mut s.detail {
                *d = self.redact_str(d);
            }
        }
    }

    /// 界面步骤的实时事件：与最终结果同样先脱敏（填写的密码 / 手机号等 secret 变量值不能出现在界面、终端和事件流里）
    pub(crate) fn emit_ui_step(&self, file: &str, dir: &str, rec: &crate::engine::ui::StepRecord) {
        let mut step = rec.clone();
        step.title = self.redact_str(&step.title);
        if let Some(d) = &mut step.detail {
            *d = self.redact_str(d);
        }
        self.emit(RunEvent::UiStep {
            file: file.to_string(),
            dir: dir.to_string(),
            step,
        });
    }

    /// 最外层循环开始新一轮：只发一条进度（循环里的步骤不逐条推送）
    pub(crate) fn emit_loop_progress(&self, file: &str, dir: &str, lp: &ui::LoopState) {
        self.emit(RunEvent::LoopProgress {
            file: file.to_string(),
            dir: dir.to_string(),
            round: lp.iter,
            elapsed_ms: lp.started.elapsed().as_millis() as u64,
            text: ui::loop_progress_text(lp),
        });
    }

    /// 请求快照：先按 secret 变量脱敏、再截断（避免密值被截断点劈开后漏出半截）
    fn request_snapshot(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &str,
    ) -> RequestSnapshot {
        let body = self.redact_str(body);
        let truncated = body.chars().count() > REQUEST_BODY_CHARS;
        RequestSnapshot {
            method: method.to_string(),
            url: self.redact_str(url),
            headers: headers
                .iter()
                .map(|(k, v)| (k.clone(), self.redact_str(v)))
                .collect(),
            body: if truncated {
                body.chars().take(REQUEST_BODY_CHARS).collect()
            } else {
                body
            },
            truncated,
            cwd: String::new(),
        }
    }

    /// 单段文本脱敏（仅对本次运行中实际引用的 secret 变量值生效）
    pub fn redact_str(&self, s: &str) -> String {
        let mut out = s.to_string();
        for sv in &self.active_secret_values() {
            if !sv.is_empty() && out.contains(sv.as_str()) {
                out = out.replace(sv.as_str(), "****");
            }
        }
        out
    }

    /// 输出层脱敏：本次运行引用的 secret 变量值在 curl 命令/URL/错误/预览/快照/完整响应中一律替换为 ****
    fn redact_result(&self, result: &mut CaseResult) {
        if self.active_secret_values().is_empty() {
            return;
        }
        result.url = self.redact_str(&result.url);
        if let Some(c) = &mut result.curl_cmd {
            *c = self.redact_str(c);
        }
        if let Some(r) = &mut result.request {
            r.url = self.redact_str(&r.url);
            for (_k, v) in &mut r.headers {
                *v = self.redact_str(v);
            }
            r.body = self.redact_str(&r.body);
            r.cwd = self.redact_str(&r.cwd);
        }
        if let Some(b) = &mut result.body_preview {
            *b = self.redact_str(b);
        }
        if let Some(e) = &mut result.error {
            *e = self.redact_str(e);
        }
        if let Some(snap) = &mut result.response_snapshot {
            snap.body = self.redact_str(&snap.body);
            snap.stderr = self.redact_str(&snap.stderr);
            for (_k, v) in &mut snap.headers {
                *v = self.redact_str(v);
            }
            for f in &mut snap.frames {
                f.data = self.redact_str(&f.data);
                if let Some(ev) = &mut f.event {
                    *ev = self.redact_str(ev);
                }
                if let Some(id) = &mut f.id {
                    *id = self.redact_str(id);
                }
            }
            if let Some(st) = &mut snap.stream {
                st.concat_text = self.redact_str(&st.concat_text);
            }
            if let Some(ev) = &mut snap.evidence {
                self.redact_evidence(ev);
            }
        }
        if let Some(fr) = &mut result.full_response {
            fr.body = self.redact_str(&fr.body);
            fr.stderr = self.redact_str(&fr.stderr);
            for (_k, v) in &mut fr.headers {
                *v = self.redact_str(v);
            }
            for f in &mut fr.frames {
                f.data = self.redact_str(&f.data);
                if let Some(ev) = &mut f.event {
                    *ev = self.redact_str(ev);
                }
                if let Some(id) = &mut f.id {
                    *id = self.redact_str(id);
                }
            }
            if let Some(st) = &mut fr.stream {
                st.concat_text = self.redact_str(&st.concat_text);
            }
            if let Some(ev) = &mut fr.evidence {
                self.redact_evidence(ev);
            }
        }
        for t in &mut result.tests {
            t.expr = self.redact_str(&t.expr);
            if let Some(d) = &mut t.detail {
                *d = self.redact_str(d);
            }
            if let Some(a) = &mut t.actual {
                *a = self.redact_str(a);
            }
        }
    }
}

/// WebSocket 要发送的文本：字符串原样（替换变量），其余按 JSON 发送（`"{{id:number}}"` 输出裸数字）
pub fn render_ws_send(v: &serde_json::Value, vars: &Vars) -> String {
    match v {
        serde_json::Value::String(s) => vars.render(s),
        other => vars.render(&other.to_string()),
    }
}

/// 步骤的一行描述（dry-run / 界面）
pub fn describe_ws_step(s: &crate::config::WsStep, vars: &Vars) -> String {
    match s.action() {
        Some(WsAction::Send) => format!(
            "发送 {}",
            clip_preview_short(&render_ws_send(s.send.as_ref().unwrap(), vars))
        ),
        Some(WsAction::SendBinary) => format!(
            "发送二进制 {} 字节（base64）",
            s.send_binary.as_ref().map(|b| b.len()).unwrap_or(0)
        ),
        Some(a @ (WsAction::Receive | WsAction::WaitFor)) => {
            let m = if a == WsAction::Receive {
                &s.receive
            } else {
                &s.wait_for
            };
            let m = m.clone().unwrap_or_default();
            let what = if m.is_empty() {
                "任意消息".into()
            } else {
                crate::expect::describe_matchers(&m, vars)
            };
            let cap = if s.capture.is_empty() {
                String::new()
            } else {
                format!(
                    "，捕获 {}",
                    s.capture.keys().cloned().collect::<Vec<_>>().join("、")
                )
            };
            format!("{} {what}{cap}", a.label())
        }
        Some(WsAction::Wait) => format!("静候 {} ms", s.wait.unwrap_or(0)),
        Some(WsAction::Close) => format!(
            "关闭（{}）",
            s.close.as_ref().map(|c| c.code()).unwrap_or(1000)
        ),
        None => "（每一步只能写一个动作）".into(),
    }
}

fn clip_preview(s: &str) -> String {
    let mut preview: String = s.chars().take(800).collect();
    if s.chars().count() > 800 {
        preview.push('…');
    }
    preview
}

fn clip_preview_short(s: &str) -> String {
    let one = s.replace('\n', " ");
    if one.chars().count() > 60 {
        format!("{}…", one.chars().take(60).collect::<String>())
    } else {
        one
    }
}

/// 真实执行前的残留占位符检查：未定义变量提前清晰报错
fn leftover_error(texts: &[String]) -> Option<String> {
    let mut leftovers: Vec<String> = vec![];
    for t in texts {
        for lo in scan_leftover_placeholders(t) {
            if !leftovers.contains(&lo) {
                leftovers.push(lo);
            }
        }
    }
    if leftovers.is_empty() {
        return None;
    }
    let detail: Vec<String> = leftovers
        .iter()
        .map(|lo| {
            if let Some(name) = lo.strip_prefix('%') {
                format!("环境变量 {name} 未设置（{{{{{lo}}}}} 依赖进程环境变量，请先 export {name}）")
            } else {
                format!("变量 {lo} 未定义（检查 codebaby.json / envs / collection vars / 前序用例 capture）")
            }
        })
        .collect();
    Some(format!("占位符未替换: {}", detail.join("; ")))
}

/// 扫描文本中残留的 {{...}} 占位符（返回内部表达式，如 %ENV / name / name:number）
pub fn scan_leftover_placeholders(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        if let Some(end) = after.find("}}") {
            let inner = after[..end].trim().to_string();
            if !inner.is_empty() && !out.contains(&inner) {
                out.push(inner);
            }
            rest = &after[end + 2..];
        } else {
            break;
        }
    }
    out
}

/// 用例展示名：name 字段缺省回落文件名 stem
pub(crate) fn display_name(dc: &discover::DiscoveredCase, case: &TestCase) -> String {
    if case.name.is_empty() {
        dc.path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    } else {
        case.name.clone()
    }
}

pub(crate) fn selected_case(
    dc: &discover::DiscoveredCase,
    case: &TestCase,
    opts: &RunOptions,
) -> bool {
    let tags = dc
        .chain
        .iter()
        .flat_map(|c| &c.tags)
        .chain(&case.tags)
        .cloned()
        .collect::<Vec<_>>();
    let stem = dc.path.file_stem().unwrap_or_default().to_string_lossy();
    Runner::matches_filter(&tags, &display_name(dc, case), &stem, opts)
}

pub(crate) fn case_rows(
    dc: &discover::DiscoveredCase,
    case: &TestCase,
) -> std::io::Result<Vec<Option<crate::config::DataRow>>> {
    let Some(spec) = &case.cases else {
        return Ok(vec![None]);
    };
    let rows = spec.resolve(dc.path.parent().unwrap_or(std::path::Path::new(".")))?;
    Ok(if rows.is_empty() {
        vec![None]
    } else {
        rows.into_iter().map(Some).collect()
    })
}

pub(crate) fn instance_name(
    name: &str,
    index: usize,
    row: Option<&crate::config::DataRow>,
) -> String {
    match row {
        Some(row) => {
            let label = row
                .get("label")
                .map(|v| v.to_render())
                .unwrap_or_else(|| format!("#{index}"));
            format!("{name} [{label}]")
        }
        None => name.to_string(),
    }
}

/// 加载项目上下文：定位 root、加载 codebaby.json 与 env 文件
pub fn load_project_ctx(start: &Path, env_name: &str) -> Result<ProjectCtx> {
    let root = discover::find_project_root(start);
    let project = match &root {
        Some(r) => discover::project_file(r)
            .and_then(|p| load_strict::<Project>(&p).ok())
            .unwrap_or_default(),
        None => Project::default(),
    };
    let env = match &root {
        Some(r) => crate::config::load_env(r, env_name)?,
        None => None,
    };
    let env_vars = env.as_ref().map(|e| e.vars.plain()).unwrap_or_default();
    let mut secret_vars = project.vars.secret_entries();
    if let Some(e) = &env {
        secret_vars.extend(e.vars.secret_entries());
    }
    let mut secret_values = project.vars.secret_values();
    secret_values.extend(
        env.as_ref()
            .map(|e| e.vars.secret_values())
            .unwrap_or_default(),
    );
    let initial_used_secrets =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let proxy = {
        let mut v = crate::vars::Vars::new();
        v.track_used(initial_used_secrets.clone());
        v.push_str_layer(project.vars.plain());
        v.push_str_layer(env_vars.clone());
        crate::engine::proxy::ProxyPolicy::resolve(project.proxy.as_ref(), |s| v.render(s))?
    };
    let initial_used_secrets = initial_used_secrets
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    Ok(ProjectCtx {
        project,
        env_vars,
        secret_values,
        secret_vars,
        initial_used_secrets,
        proxy,
    })
}

#[cfg(test)]
mod session_tests {
    use super::*;

    fn runner() -> (tempfile::TempDir, Runner) {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let ctx = load_project_ctx(dir.path(), "dev").unwrap();
        (dir, Runner::new(ctx))
    }

    fn cookie(n: &str) -> crate::cookies::Cookie {
        crate::cookies::Cookie {
            name: n.into(),
            value: "v".into(),
            domain: "h".into(),
            host_only: true,
            path: "/".into(),
            secure: false,
            expires_at_ms: None,
        }
    }

    /// 切换用户：Cookie 与网页存储各用各的，变量共享；state() 以默认用户为主
    #[test]
    fn switch_user_isolates_login_state_but_shares_vars() {
        let (_d, mut r) = runner();
        r.cookies.insert(cookie("teacher"));
        r.storage.insert(
            "https://h".into(),
            OriginStorage {
                local: [("token".to_string(), "t1".to_string())].into(),
                session: Default::default(),
            },
        );
        r.runtime_vars
            .insert("taskId".into(), VarVal::Str("7".into()));
        r.switch_user(Some("student"));
        assert!(
            r.cookies.is_empty() && r.storage.is_empty(),
            "新用户从空白登录态开始"
        );
        assert!(r.runtime_vars.contains_key("taskId"), "变量共享");
        r.cookies.insert(cookie("student"));
        let st = r.state();
        assert_eq!(
            st.cookies
                .iter()
                .map(|c| c.name.clone())
                .collect::<Vec<_>>(),
            ["teacher"],
            "state() 以默认用户为主"
        );
        assert_eq!(st.users["student"].cookies.len(), 1);
        r.switch_user(None);
        assert_eq!(r.cookies.iter().next().unwrap().name, "teacher");
        assert_eq!(r.storage["https://h"].local["token"], "t1");
        r.switch_user(Some("student"));
        assert_eq!(
            r.cookies.iter().next().unwrap().name,
            "student",
            "切回来登录态还在"
        );
        // seed 还原
        let (_d2, mut r2) = runner();
        r2.seed(r.state());
        assert_eq!(r2.cookies.iter().next().unwrap().name, "teacher");
        r2.switch_user(Some("student"));
        assert_eq!(r2.cookies.iter().next().unwrap().name, "student");
    }

    #[test]
    fn unused_secret_var_does_not_redact_unrelated_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("envs")).unwrap();
        std::fs::write(dir.path().join("codebaby.json"), r#"{"version":1}"#).unwrap();
        std::fs::write(
            dir.path().join("envs/dev.json"),
            serde_json::json!({
                "vars": {
                    "usedToken": {"value": "tok-998877", "secret": true},
                    "verifyCode": {"value": "111111", "secret": true}
                }
            })
            .to_string(),
        )
        .unwrap();
        let ctx = load_project_ctx(dir.path(), "dev").unwrap();
        let r = Runner::new(ctx);
        let vars = r.vars_for(&[]);
        // 仅引用 usedToken，不引用 verifyCode
        assert_eq!(vars.render("Bearer {{usedToken}}"), "Bearer tok-998877");
        let redacted = r.redact_str("token=tok-998877 task=11111111111");
        assert!(
            redacted.contains("token=****"),
            "已引用的 secret 必须脱敏：{redacted}"
        );
        assert!(
            !redacted.contains("tok-998877"),
            "已引用的 secret 不得残留原文：{redacted}"
        );
        assert!(
            redacted.contains("task=11111111111"),
            "未引用的短 secret 不得误脱敏无关业务字段：{redacted}"
        );
    }

    #[test]
    fn response_snapshot_legacy_json_deserializes_without_stream() {
        let old_json = r#"{
            "status": 200,
            "headers": [["Content-Type", "application/json"]],
            "body": "{\"ok\":true}",
            "duration_ms": 12
        }"#;
        let snap: ResponseSnapshot = serde_json::from_str(old_json).unwrap();
        assert_eq!(snap.status, 200);
        assert!(snap.stream.is_none());
        let out = serde_json::to_value(&snap).unwrap();
        assert!(
            out.get("stream").is_none(),
            "非流式快照不应序列化 stream 键"
        );
    }

    #[test]
    fn stream_e2e_redaction_output_capture_and_idle_timeout() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        const SECRET: &str = "sec-0123456789ABCDEF";
        const SECRET_HALF: &str = "sec-0123";

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(5) {
                let Ok(mut s) = stream else { break };
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                if path == "/sse-secret" {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nX-Secret-Echo: sec-0123456789ABCDEF\r\nConnection: close\r\n\r\n",
                    );
                    let pad495 = "a".repeat(495);
                    let f1 = format!(
                        "id: id-{SECRET}\nevent: ev-{SECRET}\ndata: {pad495}{SECRET}END1\n\n"
                    );
                    let _ = s.write_all(f1.as_bytes());
                    let pad7495 = "x".repeat(7495);
                    let f2 = format!("data: {pad7495}{SECRET}END2\n\n");
                    let _ = s.write_all(f2.as_bytes());
                    let _ = s.flush();
                } else if path == "/sse-chain" {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                    );
                    let _ = s.write_all(
                        "id: msg-1\ndata: {\"text\":\"你好\"}\n\nid: msg-2\ndata: {\"text\":\"世界\"}\n\n"
                            .as_bytes(),
                    );
                    let _ = s.flush();
                } else if path.starts_with("/echo") {
                    let body = serde_json::json!({ "path": path }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                } else if path == "/sse-idle" {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                    );
                    let _ = s.write_all(b"id: first\ndata: hello\n\n");
                    let _ = s.flush();
                    std::thread::sleep(Duration::from_millis(2200));
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(dir.path().join("envs")).unwrap();
        std::fs::create_dir_all(dir.path().join("collections/stream")).unwrap();
        std::fs::write(dir.path().join("codebaby.json"), r#"{"version":1}"#).unwrap();
        std::fs::write(
            dir.path().join("envs/dev.json"),
            serde_json::json!({
                "vars": {
                    "base": format!("http://{addr}"),
                    "apiSecret": {"value": SECRET, "secret": true}
                }
            })
            .to_string(),
        )
        .unwrap();

        // 01: 跨 500/8000 截断边界脱敏 + -o 落盘
        std::fs::write(
            dir.path().join("collections/stream/01-secret.json"),
            serde_json::json!({
                "name": "secret-stream",
                "request": {
                    "method": "GET",
                    "url": "{{base}}/sse-secret",
                    "headers": { "X-Key": "{{apiSecret}}" }
                },
                "expect": { "status": 200, "stream": { "events": 2 } }
            })
            .to_string(),
        )
        .unwrap();

        // 02 + 03: expect.stream + capture 跨用例串联
        std::fs::write(
            dir.path().join("collections/stream/02-chain.json"),
            serde_json::json!({
                "name": "chain-1",
                "request": {
                    "method": "GET",
                    "url": "{{base}}/sse-chain",
                    "stream": { "concat": "text" }
                },
                "expect": {
                    "status": 200,
                    "stream": {
                        "events": 2,
                        "stopReason": "eof",
                        "concat": "你好世界",
                        "items": { "[-1].id": "msg-2" }
                    }
                },
                "capture": {
                    "lastId": "stream:[-1].id",
                    "answer": "stream:concat"
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("collections/stream/03-use.json"),
            serde_json::json!({
                "name": "chain-2",
                "request": {
                    "method": "GET",
                    "url": "{{base}}/echo",
                    "query": { "id": "{{lastId}}", "ans": "{{answer}}" }
                },
                "expect": {
                    "status": 200,
                    "body": { "path": { "contains": "id=msg-2" } }
                }
            })
            .to_string(),
        )
        .unwrap();

        // 04: idleTimeoutMs 未写 expect.stream.stopReason → 报错但保留首帧
        std::fs::write(
            dir.path().join("collections/stream/04-idle-err.json"),
            serde_json::json!({
                "name": "idle-err",
                "request": {
                    "method": "GET",
                    "url": "{{base}}/sse-idle",
                    "stream": { "idleTimeoutMs": 250 }
                }
            })
            .to_string(),
        )
        .unwrap();

        // 05: idleTimeoutMs 写了 expect.stream.stopReason → 交由 expect.stream 求值并通过
        std::fs::write(
            dir.path().join("collections/stream/05-idle-ok.json"),
            serde_json::json!({
                "name": "idle-ok",
                "request": {
                    "method": "GET",
                    "url": "{{base}}/sse-idle",
                    "stream": { "idleTimeoutMs": 250 }
                },
                "expect": {
                    "stream": {
                        "stopReason": "idle_timeout",
                        "events": 1
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let ctx = load_project_ctx(dir.path(), "dev").unwrap();
        let mut runner = Runner::new(ctx);
        let events: Arc<Mutex<Vec<RunEvent>>> = Arc::new(Mutex::new(vec![]));
        let ev_clone = events.clone();
        runner.set_hook(Arc::new(move |ev| {
            ev_clone.lock().unwrap().push(ev.clone());
        }));
        let cases = discover::discover(&[dir.path().join("collections/stream")]).unwrap();
        let opts = RunOptions {
            output_dir: Some(out_dir.clone()),
            send_mode: true,
            ..Default::default()
        };
        let results = runner.run(&cases, &opts, |_| {}).unwrap();
        assert_eq!(results.len(), 5);

        // 验证 01: 实时事件脱敏 + 先脱敏再截断 + -o 落盘
        let r1 = &results[0];
        assert!(r1.passed(), "01 应通过: {:?} {:?}", r1.error, r1.tests);
        let snap1 = r1.response_snapshot.as_ref().unwrap();
        // R-acec + R-214a: frame 500 字符截断边界
        assert!(
            snap1.frames[0].data.contains("****"),
            "{}",
            snap1.frames[0].data
        );
        assert!(!snap1.frames[0].data.contains(SECRET));
        assert!(!snap1.frames[0].data.contains(SECRET_HALF));
        assert_eq!(snap1.frames[0].id.as_deref(), Some("id-****"));
        assert_eq!(snap1.frames[0].event.as_deref(), Some("ev-****"));
        // concat_text 8000 字符截断边界
        let st1 = snap1.stream.as_ref().unwrap();
        assert!(st1.concat_text.contains("****"));
        assert!(!st1.concat_text.contains(SECRET));
        assert!(!st1.concat_text.contains(SECRET_HALF));
        assert!(st1.concat_truncated);
        // body 8000 字符截断边界
        assert!(snap1.body.contains("****"));
        assert!(!snap1.body.contains(SECRET));
        assert!(!snap1.body.contains(SECRET_HALF));

        // 实时事件脱敏
        let evs = events.lock().unwrap();
        let started_01 = evs.iter().find_map(|e| match e {
            RunEvent::StreamStarted { file, headers, .. } if file.ends_with("01-secret.json") => {
                Some(headers.clone())
            }
            _ => None,
        });
        let started_headers = started_01.expect("应发出 StreamStarted");
        assert!(started_headers.iter().any(|(_, v)| v.contains("****")));
        assert!(!started_headers.iter().any(|(_, v)| v.contains(SECRET)));
        let frames_01: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                RunEvent::StreamFrame { file, frame } if file.ends_with("01-secret.json") => {
                    Some(frame.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(frames_01.len(), 2);
        assert!(frames_01[0].data.contains("****"));
        assert!(!frames_01[0].data.contains(SECRET));
        assert_eq!(frames_01[0].id.as_deref(), Some("id-****"));

        // -o 落盘
        let resp_file = out_dir.join(format!("{}.resp.json", r1.rel.trim_end_matches(".json")));
        let resp_text = std::fs::read_to_string(&resp_file).unwrap();
        let resp_json: serde_json::Value = serde_json::from_str(&resp_text).unwrap();
        assert!(resp_json.get("stream").is_some(), "落盘应含 stream 字段");
        assert!(resp_text.contains("****"));
        assert!(!resp_text.contains(SECRET));

        // 验证 02 + 03: expect.stream 与 capture 跨用例串联
        assert!(
            results[1].passed(),
            "02 应通过: {:?} {:?}",
            results[1].error,
            results[1].tests
        );
        assert!(
            results[2].passed(),
            "03 应通过: {:?} {:?}",
            results[2].error,
            results[2].tests
        );

        // 验证 04: idleTimeoutMs 未写 expect.stream.stopReason → 报错但保留首帧
        let r4 = &results[3];
        assert!(r4.error.is_some(), "04 未写 stopReason 应报错");
        let snap4 = r4
            .response_snapshot
            .as_ref()
            .expect("04 报错也应保留 response_snapshot");
        assert_eq!(snap4.frames.len(), 1);
        assert_eq!(
            snap4.stream.as_ref().map(|s| s.stop_reason),
            Some(crate::engine::StopReason::IdleTimeout)
        );

        // 验证 05: idleTimeoutMs 写了 expect.stream.stopReason → 交由 expect.stream 求值并通过
        let r5 = &results[4];
        assert!(
            r5.error.is_none(),
            "05 写了 stopReason 不应报错: {:?}",
            r5.error
        );
        assert!(r5.passed(), "05 应通过: {:?}", r5.tests);

        let _ = server.join();
    }

    #[test]
    fn stream_concat_redacts_secret_before_120_char_clip() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        const SECRET: &str = "secret-concat-boundary-9876543210-tail";
        const SECRET_HALF: &str = "secret-concat-boundary";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            // 105 个 'a' + SECRET（38 字符）+ 20 个 'z'，使 SECRET 恰好跨越第 120 字符截断边界
            let payload = format!("{}{SECRET}{}", "a".repeat(105), "z".repeat(20));
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            let _ = s.write_all(format!("data: {payload}\n\n").as_bytes());
            let _ = s.flush();
        });

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("envs")).unwrap();
        std::fs::create_dir_all(dir.path().join("collections/stream")).unwrap();
        std::fs::write(dir.path().join("codebaby.json"), r#"{"version":1}"#).unwrap();
        std::fs::write(
            dir.path().join("envs/dev.json"),
            serde_json::json!({
                "vars": {
                    "base": format!("http://{addr}"),
                    "apiSecret": {"value": SECRET, "secret": true}
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("collections/stream/01-clip.json"),
            serde_json::json!({
                "name": "concat-clip-redaction",
                "request": {
                    "method": "GET",
                    "url": "{{base}}/sse",
                    "headers": { "X-Key": "{{apiSecret}}" }
                },
                "expect": {
                    "status": 200,
                    "stream": {
                        "concat": { "contains": "never-matches-needle" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let ctx = load_project_ctx(dir.path(), "dev").unwrap();
        let mut runner = Runner::new(ctx);
        let cases = discover::discover(&[dir.path().join("collections/stream")]).unwrap();
        let results = runner.run(&cases, &RunOptions::default(), |_| {}).unwrap();
        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert!(!r.passed(), "concat 断言应失败以验证失败展示文本");
        let t = r
            .tests
            .iter()
            .find(|t| t.expr.starts_with("stream.concat "))
            .expect("应有 stream.concat 断言");
        let actual = t.actual.as_deref().expect("应有 actual");
        let detail = t.detail.as_deref().expect("应有 detail");
        // R-214a + R-acec：肯定出现 ****，否定不含完整密值也不含截断前半截
        assert!(actual.contains("****"), "actual 应含 ****：{actual}");
        assert!(!actual.contains(SECRET), "actual 不应含完整密值：{actual}");
        assert!(
            !actual.contains(SECRET_HALF),
            "actual 不应泄露跨 120 边界前半截：{actual}"
        );
        assert!(detail.contains("****"), "detail 应含 ****：{detail}");
        assert!(!detail.contains(SECRET), "detail 不应含完整密值：{detail}");
        assert!(
            !detail.contains(SECRET_HALF),
            "detail 不应泄露跨 120 边界前半截：{detail}"
        );

        let _ = server.join();
    }

    #[test]
    fn stream_items_redacts_secret_before_120_char_clip() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        const SECRET: &str = "secret-items-boundary-9876543210-tail";
        const SECRET_HALF: &str = "secret-items-boundary";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let long_val = format!("{}{SECRET}{}", "a".repeat(105), "z".repeat(20));
            let json_frame = serde_json::json!({ "msg": long_val }).to_string();
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            let _ = s.write_all(format!("data: {json_frame}\n\ndata: {long_val}\n\n").as_bytes());
            let _ = s.flush();
        });

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("envs")).unwrap();
        std::fs::create_dir_all(dir.path().join("collections/stream")).unwrap();
        std::fs::write(dir.path().join("codebaby.json"), r#"{"version":1}"#).unwrap();
        std::fs::write(
            dir.path().join("envs/dev.json"),
            serde_json::json!({
                "vars": {
                    "base": format!("http://{addr}"),
                    "apiSecret": {"value": SECRET, "secret": true}
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("collections/stream/01-items-clip.json"),
            serde_json::json!({
                "name": "items-clip-redaction",
                "request": {
                    "method": "GET",
                    "url": "{{base}}/sse",
                    "headers": { "X-Key": "{{apiSecret}}" }
                },
                "expect": {
                    "status": 200,
                    "stream": {
                        "items": {
                            "[0].data.msg": { "contains": "never-matches" },
                            "[-1].data": { "contains": "never-matches" }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let ctx = load_project_ctx(dir.path(), "dev").unwrap();
        let mut runner = Runner::new(ctx);
        let cases = discover::discover(&[dir.path().join("collections/stream")]).unwrap();
        let results = runner.run(&cases, &RunOptions::default(), |_| {}).unwrap();
        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert!(!r.passed(), "items 断言应失败以验证失败展示文本");
        let item_tests: Vec<_> = r
            .tests
            .iter()
            .filter(|t| t.expr.starts_with("stream.items"))
            .collect();
        assert_eq!(item_tests.len(), 2);
        for t in item_tests {
            let actual = t.actual.as_deref().expect("应有 actual");
            let detail = t.detail.as_deref().expect("应有 detail");
            assert!(
                actual.contains("****"),
                "{} actual 应含 ****：{actual}",
                t.expr
            );
            assert!(
                !actual.contains(SECRET),
                "{} actual 不应含完整密值：{actual}",
                t.expr
            );
            assert!(
                !actual.contains(SECRET_HALF),
                "{} actual 不应泄露跨 120 边界前半截：{actual}",
                t.expr
            );
            assert!(
                detail.contains("****"),
                "{} detail 应含 ****：{detail}",
                t.expr
            );
            assert!(
                !detail.contains(SECRET),
                "{} detail 不应含完整密值：{detail}",
                t.expr
            );
            assert!(
                !detail.contains(SECRET_HALF),
                "{} detail 不应泄露跨 120 边界前半截：{detail}",
                t.expr
            );
        }

        let _ = server.join();
    }
}
