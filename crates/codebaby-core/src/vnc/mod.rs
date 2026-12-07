//! VNC 子命令给 AI / 脚本调用的核心：结构化结果（`--json`）、错误分类与退出码、动作后读屏。
//!
//! 一条命令 = 一个 [`VncRequest`]，结果是一个 [`VncOutput`]：直连（`run_direct`）和会话进程里复用连接（`run_on`）
//! 走同一份实现，CLI 只负责参数、调度和打印。
use crate::engine::rkvm::Remote;
use crate::engine::ui::UiDriver;
use crate::protocols::{self, UiSnapshot, VncAct};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 会话模式（D14–D19）：只支持 macOS / Linux
#[cfg(unix)]
pub mod session;

/// 失败的类别。退出码见 [`VncErrorKind::exit_code`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VncErrorKind {
    /// 其他运行时错误：远端不支持的操作、剪贴板读回不一致、本平台不支持 OCR 却用了 `--text`、写截图失败
    Failed,
    /// 参数 / 用法错误
    Usage,
    /// 连不上：拒绝连接、DNS 失败、端口上不是 VNC、连接中途断开
    Connect,
    /// 认证失败、服务端要求密码却没给、`passwordEnv` / `usernameEnv` 指定的环境变量没设置
    Auth,
    /// `--text` 没找到、`--nth` 超出、同一文字多处却没写 `--nth`
    NotFound,
    /// 握手 / 首帧 / 剪贴板回复等超时
    Timeout,
    /// 会话相关：起不来、目录不安全、socket 路径过长、会话进程中途退出、本平台不支持会话
    Session,
}

impl VncErrorKind {
    pub const ALL: [VncErrorKind; 7] = [
        VncErrorKind::Failed,
        VncErrorKind::Usage,
        VncErrorKind::Connect,
        VncErrorKind::Auth,
        VncErrorKind::NotFound,
        VncErrorKind::Timeout,
        VncErrorKind::Session,
    ];

    /// 进程退出码（0 = 成功，不在这里）
    pub fn exit_code(self) -> u8 {
        match self {
            VncErrorKind::Failed => 1,
            VncErrorKind::Usage => 2,
            VncErrorKind::Connect => 3,
            VncErrorKind::Auth => 4,
            VncErrorKind::NotFound => 5,
            VncErrorKind::Timeout => 6,
            VncErrorKind::Session => 7,
        }
    }
}

/// 带类别的错误：`Display` 就是原来的错误文字，类别只给 [`classify`] 用
#[derive(Debug, Clone)]
pub struct VncError {
    pub kind: VncErrorKind,
    pub message: String,
}

impl VncError {
    pub fn new(kind: VncErrorKind, message: impl Into<String>) -> VncError {
        VncError {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for VncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for VncError {}

/// 打上类别的新错误（文字原样）
pub fn tag(kind: VncErrorKind, message: impl Into<String>) -> anyhow::Error {
    VncError::new(kind, message).into()
}

/// 错误 → 类别。优先级：链上有认证失败 → Auth；有 rkvm 超时、或 io 错误的 kind 为 TimedOut / WouldBlock
/// （静默监听卡在版本握手是未带类型的 io 超时）→ Timeout；链上有 [`VncError`] → 它的类别；否则 Failed
pub fn classify(e: &anyhow::Error) -> VncErrorKind {
    if e.chain().any(|c| c.is::<rkvm::AuthFailed>()) {
        return VncErrorKind::Auth;
    }
    let timed_out = e.chain().any(|c| {
        c.is::<rkvm::TimedOut>()
            || c.downcast_ref::<std::io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                )
            })
    });
    if timed_out {
        return VncErrorKind::Timeout;
    }
    // 上下文（`.context(VncError)`）只能用 anyhow 自己的 downcast 取；根错误和链上的源错误再逐层找
    e.downcast_ref::<VncError>()
        .or_else(|| e.chain().find_map(|c| c.downcast_ref::<VncError>()))
        .map(|v| v.kind)
        .unwrap_or(VncErrorKind::Failed)
}

/// 一条 vnc 命令的请求（会话 socket 的请求体也是它）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum VncRequest {
    Snapshot {
        ocr: bool,
    },
    Act {
        act: VncAct,
        /// 动作后读屏（OCR）
        ocr: bool,
    },
    Clipboard {
        set: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VncPoint {
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VncErrorInfo {
    pub kind: VncErrorKind,
    /// 等于进程退出码
    pub code: u8,
    pub message: String,
}

/// `probe` 的结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeInfo {
    pub name: String,
    pub address: String,
    pub server_version: String,
    pub dialect: String,
    pub security: String,
    pub offered: Vec<String>,
    pub width: u16,
    pub height: u16,
    pub native_bpp: u8,
    pub native_depth: u8,
    /// `mac` / `pc`
    pub keyboard: String,
    pub via: String,
    pub connect_ms: u64,
    pub bytes: u64,
    pub encodings: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_source: Option<String>,
}

/// 一个会话（`session start / stop / status` 的结果）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub key: String,
    pub pid: u32,
    pub socket: String,
    pub host: String,
    pub address: String,
    pub env: String,
    pub idle_secs: u64,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused: Option<bool>,
}

/// `--json` 输出的那个 JSON 文档
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VncOutput {
    pub ok: bool,
    pub command: String,
    pub host: String,
    /// 本次是否经会话执行
    pub session: bool,
    pub elapsed_ms: u64,
    /// 动作说明，与文本模式 `✔` 后的文字相同；`type` 只写字符数，不回显内容
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// click / move 实际操作的帧缓冲坐标
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<VncPoint>,
    /// 操作类、probe：整屏 PNG 的绝对路径。snapshot 的截图在 `snapshot.screenshot`（平铺，避免重复键）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<PathBuf>,
    /// snapshot：`location` `title` `elements` `screenshot` 平铺在最外层，与旧 `snapshot --json` 同名同结构
    #[serde(default, flatten, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<UiSnapshot>,
    /// 操作类：动作后的 OCR
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<UiSnapshot>,
    /// `screen` 缺省的原因（平台不支持 OCR、识别失败）；`--no-ocr` 时没有
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_info: Option<SessionInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<SessionInfo>,
    /// 重连等提示
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VncErrorInfo>,
}

impl VncOutput {
    pub fn new(command: &str, host: &str) -> VncOutput {
        VncOutput {
            command: command.into(),
            host: host.into(),
            ..Default::default()
        }
    }

    /// 失败的结果：类别按 [`classify`]，文字是完整错误链
    pub fn failed(
        command: &str,
        host: &str,
        session: bool,
        started: Instant,
        e: &anyhow::Error,
    ) -> VncOutput {
        let mut o = VncOutput::new(command, host);
        o.session = session;
        o.elapsed_ms = started.elapsed().as_millis() as u64;
        o.set_error(e);
        o
    }

    pub fn set_error(&mut self, e: &anyhow::Error) {
        let kind = classify(e);
        self.ok = false;
        self.error = Some(VncErrorInfo {
            kind,
            code: kind.exit_code(),
            message: format!("{e:#}"),
        });
    }

    /// 进程退出码：成功 0，失败取 `error.code`
    pub fn exit_code(&self) -> u8 {
        match (&self.error, self.ok) {
            (Some(e), _) => e.code,
            (None, true) => 0,
            (None, false) => VncErrorKind::Failed.exit_code(),
        }
    }

    /// 本次结果的截图：操作类 / probe 在 `screenshot`，snapshot 在平铺的 `snapshot.screenshot`
    pub fn shot(&self) -> Option<&Path> {
        self.screenshot
            .as_deref()
            .or_else(|| self.snapshot.as_ref().and_then(|s| s.screenshot.as_deref()))
    }
}

fn absolute(p: PathBuf) -> PathBuf {
    std::path::absolute(&p).unwrap_or(p)
}

/// 在已连上的远端上执行一条命令。不 panic：任何错误都转成 `ok: false` + `error`
pub fn run_on(
    r: &mut Remote,
    root: Option<&Path>,
    command: &str,
    host: &str,
    req: &VncRequest,
) -> VncOutput {
    let started = Instant::now();
    let mut out = VncOutput::new(command, host);
    match exec(r, root, req, &mut out) {
        Ok(()) => out.ok = true,
        Err(e) => out.set_error(&e),
    }
    out.notes = r.take_notes();
    out.elapsed_ms = started.elapsed().as_millis() as u64;
    out
}

fn exec(
    r: &mut Remote,
    root: Option<&Path>,
    req: &VncRequest,
    out: &mut VncOutput,
) -> anyhow::Result<()> {
    match req {
        VncRequest::Snapshot { ocr } => {
            let mut snap = protocols::vnc_snapshot_on(r, root, *ocr)?;
            snap.screenshot = snap.screenshot.map(absolute);
            out.snapshot = Some(snap);
        }
        VncRequest::Act { act, ocr } => {
            let done = protocols::vnc_act_on(r, root, act.clone())?;
            out.action = Some(done.what);
            out.point = done.point.map(|(x, y)| VncPoint { x, y });
            out.screenshot = Some(absolute(done.screenshot));
            if *ocr {
                let project = root.map(protocols::project).unwrap_or_default();
                let (screen, note) = protocols::vnc_screen_on(r, root, &project);
                out.screen = screen.map(|mut s| {
                    s.screenshot = s.screenshot.map(absolute);
                    s
                });
                out.screen_note = note;
            }
        }
        VncRequest::Clipboard { set } => {
            let text = protocols::vnc_clipboard_on(r, set.as_deref())?;
            if set.is_some() {
                out.action = Some(format!(
                    "已写入远端剪贴板（{} 个字符，已读回确认）",
                    text.chars().count()
                ));
            }
            out.clipboard = Some(text);
        }
    }
    Ok(())
}

/// 新建连接执行一条命令（不经会话）。`elapsed_ms` 含连接与认证
pub fn run_direct(
    root: Option<&Path>,
    env: &str,
    host: &str,
    timeout: Duration,
    command: &str,
    req: &VncRequest,
) -> VncOutput {
    let started = Instant::now();
    let mut out = match protocols::vnc_remote(root, env, host, timeout) {
        Ok(mut r) => run_on(&mut r, root, command, host, req),
        Err(e) => return VncOutput::failed(command, host, false, started, &e),
    };
    out.elapsed_ms = started.elapsed().as_millis() as u64;
    out
}

/// `probe`：新连一次，报告服务端信息并截一张整屏图
pub fn probe_output(root: Option<&Path>, env: &str, host: &str, timeout: Duration) -> VncOutput {
    let started = Instant::now();
    match protocols::vnc_probe_with(root, env, host, timeout) {
        Ok((t, p, shot)) => {
            let i = &p.info;
            let mut o = VncOutput::new("probe", host);
            o.ok = true;
            o.screenshot = Some(absolute(shot));
            o.probe = Some(ProbeInfo {
                name: i.name.clone(),
                address: if i.addr.is_empty() {
                    t.address.clone()
                } else {
                    i.addr.clone()
                },
                server_version: i.server_version.clone(),
                dialect: i.dialect(),
                security: i.security.label(),
                offered: i.offered.iter().map(|t| t.label()).collect(),
                width: i.width,
                height: i.height,
                native_bpp: i.native_bpp,
                native_depth: i.native_depth,
                keyboard: if p.keyboard == crate::engine::rkvm::Keyboard::Mac {
                    "mac".into()
                } else {
                    "pc".into()
                },
                via: p.via.clone(),
                connect_ms: p.connect_ms,
                bytes: p.bytes,
                encodings: p.encodings.clone(),
                input_source: p.input_source.clone(),
            });
            o.elapsed_ms = started.elapsed().as_millis() as u64;
            o
        }
        Err(e) => VncOutput::failed("probe", host, false, started, &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rkvm::mock::{MockConfig, MockServer};

    fn click_at(x: u16, y: u16) -> VncRequest {
        VncRequest::Act {
            act: VncAct::Click {
                text: None,
                nth: None,
                at: Some((x, y)),
                button: 1,
                count: 1,
            },
            ocr: false,
        }
    }

    /// 写一个只有 `vnc.hosts.box` 的项目；密码环境变量名由调用方起（每个测试一个，免得互相影响）
    fn project(addr: &str, password_env: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let mut host = serde_json::json!({ "address": addr, "keyboard": "pc" });
        if let Some(n) = password_env {
            host["passwordEnv"] = n.into();
        }
        std::fs::write(
            dir.path().join("codebaby.json"),
            serde_json::json!({ "version": 1, "vnc": { "hosts": { "box": host } } }).to_string(),
        )
        .unwrap();
        dir
    }

    fn kind_of(o: &VncOutput) -> VncErrorKind {
        assert!(!o.ok, "{o:?}");
        let e = o.error.as_ref().expect("失败要带 error");
        assert_eq!(e.code, e.kind.exit_code());
        assert!(!e.message.is_empty());
        e.kind
    }

    #[test]
    fn exit_codes_are_stable() {
        let codes: Vec<u8> = VncErrorKind::ALL.iter().map(|k| k.exit_code()).collect();
        assert_eq!(codes, vec![1, 2, 3, 4, 5, 6, 7]);
        let json = serde_json::to_string(&VncErrorKind::NotFound).unwrap();
        assert_eq!(json, "\"notFound\"");
    }

    #[test]
    fn classify_every_kind() {
        use std::io::{Error, ErrorKind};
        for k in VncErrorKind::ALL {
            // 直接打标签，和包在上下文里（Remote::connect 的写法）
            assert_eq!(classify(&tag(k, "x")), k);
            let wrapped = anyhow::Error::new(Error::new(ErrorKind::ConnectionRefused, "refused"))
                .context(VncError::new(k, "x"));
            let expect = k;
            assert_eq!(classify(&wrapped), expect);
        }
        assert_eq!(classify(&anyhow::anyhow!("别的错")), VncErrorKind::Failed);
        assert_eq!(
            classify(&anyhow::Error::new(rkvm::AuthFailed("认证失败".into()))),
            VncErrorKind::Auth
        );
        assert_eq!(
            classify(&anyhow::Error::new(rkvm::TimedOut(
                "等待第一帧画面超时".into()
            ))),
            VncErrorKind::Timeout
        );
        // 未带类型的 io 超时（静默服务端卡在版本握手），包了 Connect 的上下文也判超时
        for io in [ErrorKind::TimedOut, ErrorKind::WouldBlock] {
            let e = anyhow::Error::new(Error::new(io, "slow"))
                .context("读服务端版本")
                .context(VncError::new(VncErrorKind::Connect, "连接远程桌面 x 失败"));
            assert_eq!(classify(&e), VncErrorKind::Timeout, "{io:?}");
        }
        // 认证失败优先于外层的 Connect 标签
        let e = anyhow::Error::new(rkvm::AuthFailed("认证失败".into()))
            .context(VncError::new(VncErrorKind::Connect, "连接远程桌面 x 失败"));
        assert_eq!(classify(&e), VncErrorKind::Auth);
        // 别的 io 错误不算超时
        let e = anyhow::Error::new(Error::new(ErrorKind::UnexpectedEof, "eof"))
            .context(VncError::new(VncErrorKind::Connect, "x"));
        assert_eq!(classify(&e), VncErrorKind::Connect);
    }

    #[test]
    fn tag_keeps_the_message_text() {
        let e = tag(VncErrorKind::Usage, "文字不变");
        assert_eq!(format!("{e}"), "文字不变");
        assert_eq!(format!("{e:#}"), "文字不变");
    }

    #[test]
    fn run_direct_click_at_reports_point_and_screenshot() {
        let m = MockServer::start(MockConfig::default());
        let o = run_direct(
            None,
            "dev",
            &m.addr,
            Duration::from_secs(5),
            "click",
            &click_at(10, 10),
        );
        assert!(o.ok, "{o:?}");
        assert_eq!(o.exit_code(), 0);
        assert_eq!(o.command, "click");
        assert_eq!(o.host, m.addr);
        assert!(!o.session);
        assert_eq!(o.point, Some(VncPoint { x: 10, y: 10 }));
        assert!(o
            .action
            .as_deref()
            .unwrap()
            .starts_with("点击 (10, 10) @ (10, 10)"));
        let shot = o.screenshot.clone().expect("操作类要有截图");
        assert!(shot.is_absolute());
        assert!(std::fs::read(&shot).unwrap().starts_with(b"\x89PNG"));
        assert!(o.error.is_none() && o.screen.is_none() && o.screen_note.is_none());
        // 鼠标确实点到了远端（肯定断言）
        assert!(!m.events().is_empty());
    }

    #[test]
    fn json_shape_has_no_duplicate_keys_and_round_trips() {
        let m = MockServer::start(MockConfig::default());
        let o = run_direct(
            None,
            "dev",
            &m.addr,
            Duration::from_secs(5),
            "snapshot",
            &VncRequest::Snapshot { ocr: false },
        );
        assert!(o.ok, "{o:?}");
        let text = serde_json::to_string(&o).unwrap();
        // 平铺的 UiSnapshot：location / title / elements / screenshot 各只出现一次
        for key in ["location", "title", "elements", "screenshot"] {
            assert_eq!(
                text.matches(&format!("\"{key}\":")).count(),
                1,
                "{key} 重复：{text}"
            );
        }
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["ok"], true);
        assert!(v["elements"].is_array());
        assert!(v.get("snapshot").is_none() && v.get("error").is_none());
        let back: VncOutput = serde_json::from_str(&text).unwrap();
        assert!(back.ok && back.shot().is_some_and(|p| p.exists()));
        assert_eq!(back.command, "snapshot");
        // 操作类的结果往返后没有凭空多出 snapshot
        let a = run_direct(
            None,
            "dev",
            &m.addr,
            Duration::from_secs(5),
            "press",
            &VncRequest::Act {
                act: VncAct::Press("Enter".into()),
                ocr: false,
            },
        );
        let back: VncOutput = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        assert!(
            back.ok && back.snapshot.is_none() && back.screenshot.is_some(),
            "{back:?}"
        );
    }

    #[test]
    fn type_does_not_echo_the_text() {
        let m = MockServer::start(MockConfig::default());
        let o = run_direct(
            None,
            "dev",
            &m.addr,
            Duration::from_secs(5),
            "type",
            &VncRequest::Act {
                act: VncAct::Type("s3cr3t-text".into()),
                ocr: false,
            },
        );
        assert_eq!(o.action.as_deref(), Some("输入 11 个字符"));
        assert!(!serde_json::to_string(&o).unwrap().contains("s3cr3t-text"));
        // 肯定：远端确实收到了按键
        assert!(!m.keys_down().is_empty());
    }

    #[test]
    fn run_direct_clipboard_and_probe() {
        let m = MockServer::start(rkvm::mock::mac());
        let o = run_direct(
            None,
            "dev",
            &m.addr,
            Duration::from_secs(5),
            "clipboard",
            &VncRequest::Clipboard {
                set: Some("abc".into()),
            },
        );
        assert!(o.ok, "{o:?}");
        assert_eq!(o.clipboard.as_deref(), Some("abc"));
        assert!(o.action.as_deref().unwrap().contains("3 个字符"));
        let o = run_direct(
            None,
            "dev",
            &m.addr,
            Duration::from_secs(5),
            "clipboard",
            &VncRequest::Clipboard { set: None },
        );
        assert_eq!(o.clipboard.as_deref(), Some("abc"));
        assert!(o.action.is_none());
        let p = probe_output(None, "dev", &m.addr, Duration::from_secs(5));
        assert!(p.ok, "{p:?}");
        let info = p.probe.as_ref().unwrap();
        assert_eq!((info.width, info.height), (64, 48));
        assert_eq!(info.keyboard, "mac");
        assert!(p.screenshot.as_ref().unwrap().exists());
    }

    #[test]
    fn closed_port_is_connect() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let o = run_direct(
            None,
            "dev",
            &format!("127.0.0.1:{port}"),
            Duration::from_secs(3),
            "press",
            &VncRequest::Act {
                act: VncAct::Press("Enter".into()),
                ocr: false,
            },
        );
        assert_eq!(kind_of(&o), VncErrorKind::Connect);
        assert_eq!(o.exit_code(), 3);
        assert!(o.error.unwrap().message.contains("连接远程桌面"));
    }

    #[test]
    fn wrong_or_missing_password_is_auth() {
        let m = MockServer::start(MockConfig {
            password: Some("pw-0123456789".into()),
            ..Default::default()
        });
        let req = VncRequest::Act {
            act: VncAct::Press("Enter".into()),
            ocr: false,
        };
        let name = "CB_TEST_VNC_PW_WRONG_T8";
        let dir = project(&m.addr, Some(name));
        std::env::set_var(name, "wrong-0123456789");
        let o = run_direct(
            Some(dir.path()),
            "dev",
            "box",
            Duration::from_secs(5),
            "press",
            &req,
        );
        assert_eq!(kind_of(&o), VncErrorKind::Auth);
        let text = serde_json::to_string(&o).unwrap();
        assert!(text.contains("认证失败"));
        assert!(!text.contains("wrong-0123456789") && !text.contains("pw-0123456789"));
        // 正确密码能连上（肯定：密码确实被用上了）
        std::env::set_var(name, "pw-0123456789");
        let o = run_direct(
            Some(dir.path()),
            "dev",
            "box",
            Duration::from_secs(5),
            "press",
            &req,
        );
        assert!(o.ok, "{o:?}");
        // 直接写地址又不给密码：服务端要求密码
        let o = run_direct(None, "dev", &m.addr, Duration::from_secs(5), "press", &req);
        assert_eq!(kind_of(&o), VncErrorKind::Auth);
        assert!(o.error.unwrap().message.contains("需要填写 password"));
    }

    #[test]
    fn unset_password_env_is_auth() {
        let m = MockServer::start(MockConfig::default());
        let dir = project(&m.addr, Some("CB_TEST_VNC_PW_UNSET_T8"));
        std::env::remove_var("CB_TEST_VNC_PW_UNSET_T8");
        let o = run_direct(
            Some(dir.path()),
            "dev",
            "box",
            Duration::from_secs(5),
            "press",
            &VncRequest::Act {
                act: VncAct::Press("Enter".into()),
                ocr: false,
            },
        );
        assert_eq!(kind_of(&o), VncErrorKind::Auth);
        assert!(o.error.unwrap().message.contains("CB_TEST_VNC_PW_UNSET_T8"));
    }

    #[test]
    fn usage_errors() {
        let m = MockServer::start(MockConfig::default());
        let dir = project(&m.addr, None);
        let press = VncRequest::Act {
            act: VncAct::Press("Enter".into()),
            ocr: false,
        };
        // vnc.hosts 里没有这个名字
        let o = run_direct(
            Some(dir.path()),
            "dev",
            "nobox",
            Duration::from_secs(3),
            "click",
            &click_at(1, 1),
        );
        assert_eq!(kind_of(&o), VncErrorKind::Usage);
        assert!(o
            .error
            .unwrap()
            .message
            .contains("vnc.hosts 里没有「nobox」"));
        // 空 host
        let o = run_direct(None, "dev", "  ", Duration::from_secs(3), "press", &press);
        assert_eq!(kind_of(&o), VncErrorKind::Usage);
        // 端口写错
        let o = run_direct(
            None,
            "dev",
            "127.0.0.1:abc",
            Duration::from_secs(3),
            "press",
            &press,
        );
        assert_eq!(kind_of(&o), VncErrorKind::Usage);
        // 没写 --text / --at
        let none = VncRequest::Act {
            act: VncAct::Click {
                text: None,
                nth: None,
                at: None,
                button: 1,
                count: 1,
            },
            ocr: false,
        };
        let o = run_direct(None, "dev", &m.addr, Duration::from_secs(3), "click", &none);
        assert_eq!(kind_of(&o), VncErrorKind::Usage);
        // 滚动方向不对
        let bad = VncRequest::Act {
            act: VncAct::Scroll {
                direction: "sideways".into(),
                distance: None,
                notches: None,
                at: None,
            },
            ocr: false,
        };
        let o = run_direct(None, "dev", &m.addr, Duration::from_secs(3), "scroll", &bad);
        assert_eq!(kind_of(&o), VncErrorKind::Usage);
        assert!(o.error.unwrap().message.contains("不认识 sideways"));
    }

    #[test]
    fn silent_listener_is_timeout() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let t = Instant::now();
        let o = run_direct(
            None,
            "dev",
            &addr,
            Duration::from_secs(1),
            "press",
            &VncRequest::Act {
                act: VncAct::Press("Enter".into()),
                ocr: false,
            },
        );
        assert_eq!(kind_of(&o), VncErrorKind::Timeout, "{o:?}");
        assert_eq!(o.exit_code(), 6);
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        drop(l);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn missing_text_is_not_found() {
        let m = MockServer::start(MockConfig::default());
        let req = VncRequest::Act {
            act: VncAct::Click {
                text: Some("不存在的文字".into()),
                nth: None,
                at: None,
                button: 1,
                count: 1,
            },
            ocr: false,
        };
        let o = run_direct(None, "dev", &m.addr, Duration::from_secs(5), "click", &req);
        assert_eq!(kind_of(&o), VncErrorKind::NotFound, "{o:?}");
    }

    #[test]
    fn screen_after_action_follows_platform() {
        let m = MockServer::start(MockConfig::default());
        let req = VncRequest::Act {
            act: VncAct::Press("Enter".into()),
            ocr: true,
        };
        let o = run_direct(None, "dev", &m.addr, Duration::from_secs(5), "press", &req);
        assert!(o.ok && o.exit_code() == 0, "{o:?}");
        if cfg!(target_os = "macos") {
            let s = o.screen.as_ref().expect("macOS 有 screen");
            assert!(s
                .screenshot
                .as_ref()
                .is_some_and(|p| p.is_absolute() && p.exists()));
            assert!(o.screen_note.is_none());
        } else {
            assert!(o.screen.is_none());
            assert!(o.screen_note.as_deref().unwrap().contains("OCR"));
        }
    }
}
