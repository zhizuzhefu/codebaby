//! Chrome DevTools 协议（CDP）的最小同步客户端 + 浏览器进程管理。
//!
//! 不依赖 Playwright / Node / WebDriver：直接启动本机 Chrome / Edge / Chromium，
//! 通过 `--remote-debugging-port=0` 拿到调试地址，一条 WebSocket 连接收发 JSON 命令。
//! 也可以连接远程浏览器（Docker / 云浏览器 / 另一台机器上开了调试端口的 Chrome）：
//! `web.endpoint` / CODEBABY_BROWSER_URL 写 `http://主机:9222` 或 `ws(s)://…`。
//! 每个用例一个独立的浏览器上下文（Cookie / 存储互不影响），用完即销毁。
use super::proxy::{ProxyPolicy, Relay};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::{self, stream::MaybeTlsStream, Connector, Message, WebSocket};

/// 一条 CDP 事件
#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session: Option<String>,
}

pub struct Cdp {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    events: VecDeque<Event>,
}

/// Chrome 拒绝非 IP / localhost 的 Host 时的回复
const HOST_REJECTED: &str = "Host header is specified and is not an IP address or localhost";

fn handshake(
    url: &str,
    proxy: &ProxyPolicy,
    hostport: &str,
    tls: bool,
    timeout: Duration,
    host: Option<&str>,
) -> Result<WebSocket<MaybeTlsStream<TcpStream>>> {
    use tungstenite::client::IntoClientRequest;
    let (h, p) = super::proxy::split_host_port(hostport, if tls { 443 } else { 80 });
    let stream = super::proxy::connect(proxy, &h, p, tls, timeout)
        .with_context(|| format!("连接浏览器调试端口 {hostport} 失败"))?;
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let mut req = url
        .into_client_request()
        .map_err(|e| anyhow!("调试地址不对：{e}"))?;
    if let Some(h) = host {
        let port = hostport
            .rsplit_once(':')
            .map(|(_, p)| p)
            .unwrap_or_default();
        req.headers_mut()
            .insert("Host", format!("{h}:{port}").parse()?);
    }
    let connector = if tls {
        Connector::Rustls(super::tls::client_config(false, &[])?)
    } else {
        Connector::Plain
    };
    let (ws, _) = tungstenite::client_tls_with_config(req, stream, None, Some(connector)).map_err(
        |e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) => {
                let body = r
                    .body()
                    .as_ref()
                    .map(|b| {
                        String::from_utf8_lossy(b)
                            .trim()
                            .chars()
                            .take(200)
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                anyhow!(
                    "浏览器调试连接被拒绝（HTTP {}）{}",
                    r.status().as_u16(),
                    if body.is_empty() {
                        String::new()
                    } else {
                        format!("：{body}")
                    }
                )
            }
            e => anyhow!("浏览器调试连接握手失败：{e}"),
        },
    )?;
    Ok(ws)
}

impl Cdp {
    /// 连接调试地址：`ws://`（本机 / 内网）或 `wss://`（云浏览器，证书走系统校验）
    pub fn connect(url: &str, proxy: &ProxyPolicy, timeout: Duration) -> Result<Self> {
        let (tls, rest) = match url.split_once("://") {
            Some(("ws", r)) => (false, r),
            Some(("wss", r)) => (true, r),
            _ => bail!("调试地址不是 ws:// 或 wss://：{}", redact_url(url)),
        };
        let authority = rest.split(['/', '?']).next().unwrap_or_default();
        let authority = authority
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(authority);
        let hostport = if has_port(authority) {
            authority.to_string()
        } else {
            format!("{authority}:{}", if tls { 443 } else { 80 })
        };
        let ws = match handshake(url, proxy, &hostport, tls, timeout, None) {
            // Chrome 只接受 Host 为 IP / localhost 的调试连接：用域名（如 compose 里的服务名）访问时换成 localhost
            Err(e) if format!("{e}").contains(HOST_REJECTED) => {
                handshake(url, proxy, &hostport, tls, timeout, Some("localhost"))?
            }
            r => r?,
        };
        Ok(Self {
            ws,
            next_id: 1,
            events: VecDeque::new(),
        })
    }

    /// 发送命令并等待结果；等待期间到达的事件进入队列
    pub fn call(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.ws
            .send(Message::Text(msg.to_string().into()))
            .map_err(|e| anyhow!("浏览器连接已断开（{method}）：{e}"))?;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("浏览器 {} ms 内没有响应 {method}", timeout.as_millis());
            }
            let Some(v) = self.read(left)? else { continue };
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = v.get("error") {
                    let m = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("未知错误");
                    let data = err
                        .get("data")
                        .and_then(Value::as_str)
                        .map(|d| format!("（{d}）"))
                        .unwrap_or_default();
                    bail!("{method} 失败：{m}{data}");
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            self.queue(v);
        }
    }

    /// 读取 wait 时间内到达的事件（没有就立即返回空）
    pub fn pump(&mut self, wait: Duration) -> Result<()> {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.read(left.max(Duration::from_millis(1)))? {
                Some(v) => self.queue(v),
                None => return Ok(()),
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
        }
    }

    pub fn take_events(&mut self) -> Vec<Event> {
        self.events.drain(..).collect()
    }

    fn queue(&mut self, v: Value) {
        if let Some(m) = v.get("method").and_then(Value::as_str) {
            // alert / confirm / prompt 会卡住页面（连点击命令都不返回）：立刻确认，事件照常入队留记录
            if m == "Page.javascriptDialogOpening" {
                let id = self.next_id;
                self.next_id += 1;
                let prompt = v["params"]
                    .get("defaultPrompt")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut msg = json!({ "id": id, "method": "Page.handleJavaScriptDialog", "params": { "accept": true, "promptText": prompt } });
                if let Some(s) = v.get("sessionId") {
                    msg["sessionId"] = s.clone();
                }
                let _ = self.ws.send(Message::Text(msg.to_string().into()));
            }
            self.events.push_back(Event {
                method: m.to_string(),
                params: v.get("params").cloned().unwrap_or(Value::Null),
                session: v.get("sessionId").and_then(Value::as_str).map(String::from),
            });
        }
    }

    /// 读一条消息；超时返回 None
    fn read(&mut self, wait: Duration) -> Result<Option<Value>> {
        let wait = Some(wait.max(Duration::from_millis(1)));
        match self.ws.get_mut() {
            MaybeTlsStream::Plain(s) => s.set_read_timeout(wait).ok(),
            MaybeTlsStream::Rustls(s) => s.get_mut().set_read_timeout(wait).ok(),
            _ => None,
        };
        match self.ws.read() {
            Ok(Message::Text(t)) => Ok(serde_json::from_str(t.as_str()).ok()),
            Ok(Message::Close(_)) => bail!("浏览器关闭了调试连接（可能已崩溃）"),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(e) => bail!("浏览器连接已断开：{e}"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 浏览器进程
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
pub(crate) static BROWSER_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const MACOS_BROWSER_APPS: &[&str] = &[
    "Google Chrome.app/Contents/MacOS/Google Chrome",
    "Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta",
    "Google Chrome Dev.app/Contents/MacOS/Google Chrome Dev",
    "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
    "Chromium.app/Contents/MacOS/Chromium",
    "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "Brave Browser.app/Contents/MacOS/Brave Browser",
];

const PATH_BROWSER_BINS: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "google-chrome-beta",
    "google-chrome-unstable",
    "chromium",
    "chromium-browser",
    "microsoft-edge",
    "microsoft-edge-stable",
    "chrome",
];

/// 本机可用的浏览器：环境变量 CODEBABY_BROWSER → 项目 web.browser → CHROME_PATH → 常见安装位置
pub fn find_browser(configured: Option<&str>) -> Result<PathBuf> {
    find_browser_in(
        configured,
        &BrowserEnv::from_process(),
        &browser_candidates(),
        std::env::var_os("PATH").as_deref(),
    )
}

/// 查找浏览器用到的环境变量（显式传入：测试不改进程级环境）
#[derive(Debug, Clone, Default)]
struct BrowserEnv {
    codebaby_browser: Option<String>,
    chrome_path: Option<String>,
}

impl BrowserEnv {
    fn from_process() -> Self {
        Self {
            codebaby_browser: std::env::var("CODEBABY_BROWSER").ok(),
            chrome_path: std::env::var("CHROME_PATH").ok(),
        }
    }
}

/// [`find_browser`] 的可注入版本：环境变量、安装位置候选与 PATH 都由调用方给出
fn find_browser_in(
    configured: Option<&str>,
    env: &BrowserEnv,
    candidates: &[PathBuf],
    path: Option<&std::ffi::OsStr>,
) -> Result<PathBuf> {
    for (val, source) in [
        (env.codebaby_browser.clone(), "CODEBABY_BROWSER"),
        (
            configured.map(str::to_owned),
            "codebaby.json 的 web.browser",
        ),
        (env.chrome_path.clone(), "CHROME_PATH"),
    ] {
        if let Some(p) = val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            return resolve_explicit_browser(&p, source, path);
        }
    }
    for c in candidates {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    for name in PATH_BROWSER_BINS {
        if let Some(p) = path.and_then(|p| which_in(name, p)) {
            return Ok(p);
        }
    }
    bail!("没有找到 Chrome / Edge / Chromium：安装其一，或用 CODEBABY_BROWSER / CHROME_PATH / codebaby.json 的 web.browser 指定路径")
}

fn resolve_explicit_browser(
    raw: &str,
    source: &str,
    path: Option<&std::ffi::OsStr>,
) -> Result<PathBuf> {
    let pb = PathBuf::from(raw);
    if pb.is_file() {
        return Ok(pb);
    }
    if let Some(found) = path.and_then(|p| which_in(raw, p)) {
        return Ok(found);
    }
    bail!("找不到浏览器 {raw}（{source}）");
}

fn macos_browser_candidates_in(roots: &[&Path]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(MACOS_BROWSER_APPS.len() * roots.len());
    for app in MACOS_BROWSER_APPS {
        for root in roots {
            out.push(root.join(app));
        }
    }
    out
}

fn browser_candidates() -> Vec<PathBuf> {
    let mut out = vec![];
    if cfg!(target_os = "macos") {
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            roots.push(home.join("Applications"));
        }
        let root_refs: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
        out.extend(macos_browser_candidates_in(&root_refs));
    } else if cfg!(windows) {
        for base in [
            std::env::var("ProgramFiles").ok(),
            std::env::var("ProgramFiles(x86)").ok(),
            std::env::var("LOCALAPPDATA").ok(),
        ]
        .into_iter()
        .flatten()
        {
            let b = PathBuf::from(base);
            out.push(b.join("Google/Chrome/Application/chrome.exe"));
            out.push(b.join("Microsoft/Edge/Application/msedge.exe"));
            out.push(b.join("Chromium/Application/chrome.exe"));
        }
    }
    out
}

pub fn which(name: &str) -> Option<PathBuf> {
    which_in(name, &std::env::var_os("PATH")?)
}

/// 在给定的 PATH 值里查找可执行文件
fn which_in(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path) {
        for ext in if cfg!(windows) {
            &["", ".exe"][..]
        } else {
            &[""][..]
        } {
            let p = dir.join(format!("{name}{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// 远程浏览器地址：环境变量 CODEBABY_BROWSER_URL → 项目 web.endpoint；都没有则启动本机浏览器
pub fn endpoint(configured: Option<&str>) -> Option<String> {
    std::env::var("CODEBABY_BROWSER_URL")
        .ok()
        .or(configured.map(String::from))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 按项目配置打开浏览器：配了远程地址就连接远程，否则启动本机浏览器
pub fn open_browser(
    cfg: &crate::config::ui::WebConfig,
    proxy: &ProxyPolicy,
    headed: bool,
    timeout: Duration,
) -> Result<Browser> {
    match endpoint(cfg.endpoint.as_deref()) {
        Some(ep) => Browser::connect_remote(&ep, proxy, headed, timeout),
        None => Browser::launch(
            &find_browser(cfg.browser.as_deref())?,
            proxy,
            headed,
            timeout,
        ),
    }
}

/// 地址里的查询串常带令牌（云浏览器 `?token=…`）：显示 / 记录时去掉
pub fn redact_url(url: &str) -> String {
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let base = match base.split_once("://") {
        Some((scheme, rest)) => match rest.split_once('/') {
            Some((auth, path)) => format!(
                "{scheme}://{}/{path}",
                auth.rsplit_once('@').map(|(_, h)| h).unwrap_or(auth)
            ),
            None => format!(
                "{scheme}://{}",
                rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest)
            ),
        },
        None => base.to_string(),
    };
    if query.is_empty() {
        base
    } else {
        format!("{base}?…")
    }
}

fn has_port(authority: &str) -> bool {
    // [::1]:9222 / host:9222；裸 IPv6 [::1] 没有端口
    match authority.rsplit_once(':') {
        Some((h, p)) => {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && (!h.contains(':') || h.ends_with(']'))
        }
        None => false,
    }
}

/// 把远程地址解析成浏览器级 WebSocket 调试地址。
///
/// - `ws://` / `wss://`：原样使用（云浏览器通常直接给这种地址，令牌在查询串里）
/// - `http(s)://主机:端口[/前缀]` 或 `主机:端口`：读 `/json/version` 里的 webSocketDebuggerUrl，
///   并把其中的主机端口换回远程地址（容器里的 Chrome 返回的是 127.0.0.1 / localhost）
pub fn resolve_endpoint(ep: &str, proxy: &ProxyPolicy, timeout: Duration) -> Result<String> {
    if ep.starts_with("ws://") || ep.starts_with("wss://") {
        return Ok(ep.to_string());
    }
    let base = if ep.starts_with("http://") || ep.starts_with("https://") {
        ep.to_string()
    } else {
        format!("http://{ep}")
    };
    let (base, query) = base
        .split_once('?')
        .map(|(b, q)| (b.to_string(), q.to_string()))
        .unwrap_or((base.clone(), String::new()));
    let url = format!(
        "{}/json/version{}",
        base.trim_end_matches('/'),
        if query.is_empty() {
            String::new()
        } else {
            format!("?{query}")
        }
    );
    let mut body = http_get(&url, proxy, None, timeout)?;
    // Chrome 只接受 Host 为 IP / localhost 的调试请求（防 DNS 重绑定）：用域名访问时换成 localhost 再试
    if body.contains(HOST_REJECTED) {
        body = http_get(&url, proxy, Some("localhost"), timeout)?;
    }
    let v: Value = serde_json::from_str(&body).map_err(|_| {
        anyhow!(
            "{} 不是浏览器调试端口（/json/version 没有返回 JSON）：{}",
            redact_url(ep),
            body.trim().chars().take(200).collect::<String>()
        )
    })?;
    let ws = v
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow!(
                "{} 的 /json/version 里没有 webSocketDebuggerUrl",
                redact_url(ep)
            )
        })?;
    Ok(rewrite_ws(&base, &query, ws))
}

/// ws 地址的主机端口换成 base 的，base 的路径前缀与查询串保留（反向代理 / 令牌）
fn rewrite_ws(base: &str, query: &str, ws: &str) -> String {
    let (scheme, rest) = base.split_once("://").unwrap_or(("http", base));
    let (authority, prefix) = rest
        .split_once('/')
        .map(|(a, p)| (a, format!("/{}", p.trim_end_matches('/'))))
        .unwrap_or((rest, String::new()));
    let prefix = if prefix == "/" { String::new() } else { prefix };
    let ws_path = ws
        .split_once("://")
        .map(|(_, r)| r)
        .and_then(|r| r.find('/').map(|i| &r[i..]))
        .unwrap_or("/");
    let ws_scheme = if scheme == "https" { "wss" } else { "ws" };
    let (path, ws_query) = ws_path.split_once('?').unwrap_or((ws_path, ""));
    let q: Vec<&str> = [ws_query, query]
        .into_iter()
        .filter(|q| !q.is_empty())
        .collect();
    format!(
        "{ws_scheme}://{authority}{prefix}{path}{}",
        if q.is_empty() {
            String::new()
        } else {
            format!("?{}", q.join("&"))
        }
    )
}

fn http_get(
    url: &str,
    proxy: &ProxyPolicy,
    host: Option<&str>,
    timeout: Duration,
) -> Result<String> {
    let mut easy = curl::easy::Easy::new();
    easy.url(url)?;
    easy.connect_timeout(timeout)?;
    easy.timeout(timeout)?;
    // 与用例请求、随后的 WebSocket 连接同一套代理规则
    match proxy.route_url(url) {
        Some(p) => {
            easy.proxy(&p.url())?;
            easy.noproxy(&p.curl_no_proxy())?;
        }
        None => easy.proxy("")?,
    }
    if let Some(h) = host {
        let mut list = curl::easy::List::new();
        list.append(&format!("Host: {h}"))?;
        easy.http_headers(list)?;
    }
    let mut body = Vec::new();
    {
        let mut t = easy.transfer();
        t.write_function(|d| {
            body.extend_from_slice(d);
            Ok(d.len())
        })?;
        t.perform().map_err(|e| {
            anyhow!(
                "连接远程浏览器 {} 失败：{}",
                redact_url(url),
                e.description()
            )
        })?;
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// 一个浏览器：本机启动的（drop 时关闭并删除临时用户目录），或连接的远程浏览器（drop 时只断开连接）
pub struct Browser {
    child: Option<Child>,
    pub cdp: Cdp,
    user_dir: Option<PathBuf>,
    /// Chrome/157.0.xxxx
    pub product: String,
    pub user_agent: String,
    pub headed: bool,
    pub path: PathBuf,
    /// 远程浏览器地址（已去掉令牌，用于显示）；本机浏览器为 None
    pub remote: Option<String>,
    /// 打开时的代理规则（规则变了就不复用）
    pub proxy: ProxyPolicy,
    /// 本机浏览器经代理时的本地中转（随浏览器关闭）
    relay: Option<Relay>,
}

impl Browser {
    /// 连接远程浏览器；不关闭它，每个用例照样用独立的浏览器上下文
    pub fn connect_remote(
        ep: &str,
        proxy: &ProxyPolicy,
        headed: bool,
        timeout: Duration,
    ) -> Result<Self> {
        let ws = resolve_endpoint(ep, proxy, timeout)?;
        let mut cdp = Cdp::connect(&ws, proxy, timeout)
            .with_context(|| format!("连接远程浏览器 {} 失败", redact_url(ep)))?;
        let v = cdp
            .call(None, "Browser.getVersion", json!({}), timeout)
            .unwrap_or_default();
        let product = v
            .get("product")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let user_agent = v
            .get("userAgent")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(Self {
            child: None,
            cdp,
            user_dir: None,
            product,
            user_agent,
            headed,
            path: PathBuf::new(),
            remote: Some(redact_url(ep)),
            proxy: proxy.clone(),
            relay: None,
        })
    }

    /// 本机浏览器的模式说明 / 远程浏览器的地址
    pub fn mode(&self) -> String {
        match &self.remote {
            Some(ep) => format!("远程（{ep}）"),
            None if self.headed => "有界面".into(),
            None => "无界面（headless）".into(),
        }
    }

    /// 页面流量经哪个代理（运行环境里记录）；直连为 None
    pub fn proxy_note(&self) -> Option<String> {
        match (&self.remote, &self.proxy) {
            (Some(_), ProxyPolicy::On(p)) => Some(format!(
                "调试连接经 {}（页面流量由远程浏览器自己的网络决定）",
                p.display()
            )),
            (Some(_), _) => None,
            (None, ProxyPolicy::Off) => Some("已禁用（直连）".into()),
            (None, p) => self.relay.as_ref().map(|_| p.describe()),
        }
    }

    pub fn launch(
        path: &Path,
        proxy: &ProxyPolicy,
        headed: bool,
        timeout: Duration,
    ) -> Result<Self> {
        let user_dir = std::env::temp_dir().join(user_data_dir_name());
        std::fs::create_dir_all(&user_dir)?;
        let mut cmd = Command::new(path);
        cmd.args(browser_args(&user_dir, headed));
        // 代理：浏览器只认不带认证的 SOCKS5，给它一个本地中转，出口按项目规则直连或经代理（含账号密码）；
        // 禁用时明确直连，不用系统代理设置
        let relay = match proxy {
            ProxyPolicy::Off => {
                cmd.arg("--no-proxy-server");
                None
            }
            p if p.route("example.com", true).is_some()
                || p.route("example.com", false).is_some() =>
            {
                let r = Relay::start(p.clone())?;
                cmd.arg(format!("--proxy-server=socks5://{}", r.addr));
                // WebRTC 的 UDP 不经 SOCKS：禁止它绕开代理
                cmd.arg("--force-webrtc-ip-handling-policy=disable_non_proxied_udp");
                Some(r)
            }
            _ => None,
        };
        cmd.arg("about:blank");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .with_context(|| format!("启动浏览器失败：{}", path.display()))?;
        // 调试地址打印在 stderr；之后继续读走 stderr，避免管道写满卡住浏览器
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("无法读取浏览器输出"))?;
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let tail: Arc<Mutex<Vec<String>>> = Arc::default();
        let tail2 = tail.clone();
        std::thread::spawn(move || {
            let mut sent = false;
            for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
                if !sent {
                    if let Some(i) = line.find("ws://") {
                        let _ = tx.send(line[i..].trim().to_string());
                        sent = true;
                        continue;
                    }
                    let mut t = tail2.lock().unwrap();
                    t.push(line);
                    if t.len() > 20 {
                        t.remove(0);
                    }
                }
            }
        });
        let ws_url = match rx.recv_timeout(timeout) {
            Ok(u) => u,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&user_dir);
                let tail = tail.lock().unwrap().join("\n");
                bail!(
                    "浏览器 {} 秒内没有就绪：{}\n{tail}",
                    timeout.as_secs(),
                    path.display()
                );
            }
        };
        let mut cdp = match Cdp::connect(&ws_url, &ProxyPolicy::Off, timeout) {
            Ok(c) => c,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&user_dir);
                return Err(e);
            }
        };
        let v = cdp
            .call(None, "Browser.getVersion", json!({}), timeout)
            .unwrap_or_default();
        let product = v
            .get("product")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let user_agent = v
            .get("userAgent")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(Self {
            child: Some(child),
            cdp,
            user_dir: Some(user_dir),
            product,
            user_agent,
            headed,
            path: path.to_path_buf(),
            remote: None,
            proxy: proxy.clone(),
            relay,
        })
    }

    /// 本机启动的浏览器子进程 pid；远程浏览器为 None
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    /// 把不属于 `keep_contexts` 的页面窗口（如启动时的 about:blank）放到 `bounds`
    pub fn place_idle_windows(
        &mut self,
        bounds: super::web::WindowBounds,
        keep_contexts: &[String],
    ) -> Result<()> {
        let t = Duration::from_secs(30);
        let r = self.cdp.call(None, "Target.getTargets", json!({}), t)?;
        let infos = r["targetInfos"].as_array().cloned().unwrap_or_default();
        for info in infos {
            if info["type"].as_str() != Some("page") {
                continue;
            }
            let ctx = info["browserContextId"].as_str().unwrap_or_default();
            if keep_contexts.iter().any(|k| k == ctx) {
                continue;
            }
            let Some(id) = info["targetId"].as_str() else {
                continue;
            };
            // 目标可能在枚举后刚好关闭：单个失败不影响其余窗口
            let Ok(w) = self.cdp.call(
                None,
                "Browser.getWindowForTarget",
                json!({ "targetId": id }),
                t,
            ) else {
                continue;
            };
            let Some(win) = w["windowId"].as_i64() else {
                continue;
            };
            let _ = self.cdp.call(
                None,
                "Browser.setWindowBounds",
                json!({ "windowId": win, "bounds": super::web::window_rect(
                    (bounds.left, bounds.top), bounds.width as f64, bounds.height as f64) }),
                t,
            );
        }
        Ok(())
    }

    /// 本机浏览器进程还在（远程浏览器以调试连接能否应答为准）
    pub fn alive(&mut self) -> bool {
        match &mut self.child {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => true,
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let Some(child) = &mut self.child else {
            // 远程浏览器不归我们管：只断开连接（各用例的上下文已在 WebPage drop 时销毁）
            let _ = self.cdp.ws.close(None);
            let _ = self.cdp.ws.flush();
            return;
        };
        let _ = self.cdp.call(
            None,
            "Browser.close",
            json!({}),
            Duration::from_millis(1500),
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !matches!(child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        if let Some(d) = &self.user_dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// 启动本机浏览器的固定参数（不含代理相关与起始页）。
/// Chrome 只认最后一个 `--disable-features`，所有要关的特性必须合在这一个开关里：
/// MacAppCodeSignClone 让 macOS 版每次启动把整个 .app 克隆进临时目录，强杀后克隆残留，
/// 克隆在启动途中被删还会 dyld 报错崩溃并弹系统崩溃框。
fn browser_args(user_dir: &Path, headed: bool) -> Vec<String> {
    let mut args: Vec<String> = [
        "--remote-debugging-port=0",
        &format!("--user-data-dir={}", user_dir.display()),
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-extensions",
        "--disable-sync",
        "--disable-features=Translate,MediaRouter,OptimizationHints,MacAppCodeSignClone",
        "--disable-popup-blocking",
        "--disable-backgrounding-occluded-windows",
        "--disable-renderer-backgrounding",
        "--metrics-recording-only",
        "--password-store=basic",
        "--use-mock-keychain",
        "--hide-scrollbars",
        "--mute-audio",
        "--force-color-profile=srgb",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if !headed {
        args.push("--headless=new".into());
    }
    args
}

/// 本机浏览器的 user-data-dir 目录名：pid + 进程内计数 + 亚秒时间。
/// 计数保证同一进程里并行启动不撞名（macOS 的 SystemTime 只有微秒精度，撞名时 Chrome 报
/// SingletonLock: File exists）；时间部分让 pid 被复用后的新进程也不撞上残留目录
fn user_data_dir_name() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("codebaby-browser-{}-{seq}-{nanos}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 启动参数里只能有一个 --disable-features（Chrome 只认最后一个），且合并了全部要关的特性
    #[test]
    fn browser_args_has_single_merged_disable_features() {
        for headed in [false, true] {
            let args = browser_args(Path::new("/tmp/x"), headed);
            let flags: Vec<_> = args
                .iter()
                .filter(|a| a.starts_with("--disable-features"))
                .collect();
            assert_eq!(flags.len(), 1, "只能有一个 --disable-features：{flags:?}");
            let list: Vec<_> = flags[0]
                .trim_start_matches("--disable-features=")
                .split(',')
                .collect();
            for f in [
                "MacAppCodeSignClone",
                "Translate",
                "MediaRouter",
                "OptimizationHints",
            ] {
                assert!(list.contains(&f), "缺少 {f}：{list:?}");
            }
            assert_eq!(args.iter().any(|a| a == "--headless=new"), !headed);
        }
    }

    /// 最终审查 I3：同一进程里并行启动浏览器时 user-data-dir 不能撞名
    /// （macOS 的 SystemTime 只有微秒精度，撞名时 Chrome 报 SingletonLock: File exists）
    #[test]
    fn user_data_dir_names_are_unique_under_concurrent_launches() {
        let threads = 8;
        let per_thread = 200;
        let barrier = Arc::new(std::sync::Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    (0..per_thread)
                        .map(|_| user_data_dir_name())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let names: Vec<String> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        let unique: std::collections::BTreeSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "目录名撞名");
        let pid = format!("codebaby-browser-{}-", std::process::id());
        assert!(names.iter().all(|n| n.starts_with(&pid)), "{names:?}");
        // 同一线程连续两次也不同
        assert_ne!(user_data_dir_name(), user_data_dir_name());
    }

    #[test]
    fn remote_ws_address_keeps_endpoint_host_prefix_and_token() {
        let ws = "ws://127.0.0.1:9222/devtools/browser/abc";
        assert_eq!(
            rewrite_ws("http://10.0.0.5:9222", "", ws),
            "ws://10.0.0.5:9222/devtools/browser/abc"
        );
        assert_eq!(
            rewrite_ws("https://chrome.example.com/", "", ws),
            "wss://chrome.example.com/devtools/browser/abc"
        );
        assert_eq!(
            rewrite_ws("https://gw.example.com/chrome/", "token=x", ws),
            "wss://gw.example.com/chrome/devtools/browser/abc?token=x"
        );
        assert_eq!(
            rewrite_ws(
                "http://[::1]:9222",
                "",
                "ws://localhost:9222/devtools/browser/abc?a=1"
            ),
            "ws://[::1]:9222/devtools/browser/abc?a=1"
        );
    }

    #[test]
    fn remote_address_display_hides_token_and_userinfo() {
        assert_eq!(
            redact_url("wss://cloud.example.com?token=secret"),
            "wss://cloud.example.com?…"
        );
        assert_eq!(
            redact_url("wss://u:p@cloud.example.com/chrome?token=s"),
            "wss://cloud.example.com/chrome?…"
        );
        assert_eq!(redact_url("http://10.0.0.5:9222"), "http://10.0.0.5:9222");
    }

    #[test]
    fn port_detection() {
        assert!(has_port("host:9222"));
        assert!(has_port("[::1]:9222"));
        assert!(!has_port("host"));
        assert!(!has_port("[::1]"));
    }

    /// 不改进程级环境（PATH / CHROME_PATH / CODEBABY_BROWSER）：并行的测试起子进程时会继承被改的 PATH
    #[test]
    fn browser_discovery_covers_chrome_channels_and_env_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("Applications");
        let dev_bin = apps.join("Google Chrome Dev.app/Contents/MacOS/Google Chrome Dev");
        std::fs::create_dir_all(dev_bin.parent().unwrap()).unwrap();
        std::fs::write(&dev_bin, b"").unwrap();

        let candidates = macos_browser_candidates_in(&[&apps]);
        assert!(candidates
            .iter()
            .any(|p| p.ends_with("Google Chrome Dev.app/Contents/MacOS/Google Chrome Dev")));
        assert!(candidates
            .iter()
            .any(|p| p.ends_with("Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta")));
        assert!(candidates
            .iter()
            .any(|p| p.ends_with("Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary")));
        assert!(PATH_BROWSER_BINS.contains(&"google-chrome-beta"));
        assert!(PATH_BROWSER_BINS.contains(&"google-chrome-unstable"));

        let no_env = BrowserEnv::default();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let empty_path = empty.as_os_str();

        // 1. macOS 候选发现 Google Chrome Dev.app
        assert_eq!(
            find_browser_in(None, &no_env, &candidates, Some(empty_path)).unwrap(),
            dev_bin
        );

        // 2. Linux / PATH 候选发现 google-chrome-unstable
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let unstable_name = if cfg!(windows) {
            "google-chrome-unstable.exe"
        } else {
            "google-chrome-unstable"
        };
        let unstable_bin = bin_dir.join(unstable_name);
        std::fs::write(&unstable_bin, b"").unwrap();
        assert_eq!(
            find_browser_in(None, &no_env, &[], Some(bin_dir.as_os_str())).unwrap(),
            unstable_bin
        );
        assert!(find_browser_in(None, &no_env, &[], Some(empty_path)).is_err());

        // 3. CHROME_PATH < web.browser < CODEBABY_BROWSER 优先级
        let cp_bin = tmp.path().join("chrome-path-bin");
        let cfg_bin = tmp.path().join("cfg-bin");
        let cb_bin = tmp.path().join("cb-bin");
        std::fs::write(&cp_bin, b"").unwrap();
        std::fs::write(&cfg_bin, b"").unwrap();
        std::fs::write(&cb_bin, b"").unwrap();
        let s = |p: &Path| Some(p.to_string_lossy().into_owned());

        let env = BrowserEnv {
            codebaby_browser: None,
            chrome_path: s(&cp_bin),
        };
        assert_eq!(
            find_browser_in(None, &env, &candidates, Some(empty_path)).unwrap(),
            cp_bin
        );
        assert_eq!(
            find_browser_in(cfg_bin.to_str(), &env, &candidates, Some(empty_path)).unwrap(),
            cfg_bin
        );
        let env = BrowserEnv {
            codebaby_browser: s(&cb_bin),
            chrome_path: s(&cp_bin),
        };
        assert_eq!(
            find_browser_in(cfg_bin.to_str(), &env, &candidates, Some(empty_path)).unwrap(),
            cb_bin
        );
        // 显式写名字时在 PATH 里找
        let env = BrowserEnv {
            codebaby_browser: Some(unstable_name.into()),
            chrome_path: None,
        };
        assert_eq!(
            find_browser_in(None, &env, &[], Some(bin_dir.as_os_str())).unwrap(),
            unstable_bin
        );

        // 4. 无效 CHROME_PATH 报错明确提示 CHROME_PATH
        let env = BrowserEnv {
            codebaby_browser: None,
            chrome_path: s(&tmp.path().join("missing-chrome")),
        };
        let err = find_browser_in(None, &env, &candidates, Some(empty_path))
            .unwrap_err()
            .to_string();
        assert!(err.contains("CHROME_PATH"), "err={err}");
    }
}
