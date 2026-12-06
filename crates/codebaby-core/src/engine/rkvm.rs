//! 远程桌面驱动（VNC / RFB，协议客户端见 `rkvm` crate）：软件版 IP-KVM。
//!
//! 只有屏幕和键鼠：按屏幕上看到的文字（OCR，`ocr_match` 三端共用）定位，按坐标点击，键盘发 keysym。
//! 坐标系 = 远端帧缓冲像素（截图 1:1，`Shot.scale = 1`），没有点 / 像素换算。
//! 「界面稳定」不靠反复截图比对：服务端每次推送变化区域，连续一段时间没有推送就是稳定了。
//!
//! 只用 VNC 协议本身，不调用任何外部程序：
//! - 文字输入发 keysym：中文等非 ASCII 发 Unicode keysym，macOS 直接送字符、不经过输入法；
//!   ASCII 和物理键盘一样经过远端输入法。macOS 上 rkvm 能看到远端当前输入法，是拼音这类输入法时
//!   自动按 ⌃Space 切到英文键盘、打完切回（见 `rkvm::Client::type_text`）
//! - macOS 屏幕共享走苹果扩展（3.889）：剪贴板可读可写（UTF-8）、按点数滚动
//! - 画面用 ZRLE / zlib 无损压缩
use super::proxy::ProxyPolicy;
use super::ui::{Actionable, Artifact, Element, PageInfo, Shot, UiDriver};
use crate::config::ui::{VncAuth, VncHost, VncKeyboard};
use crate::config::{Locator, UiKind};
use crate::vnc::{tag, VncError, VncErrorKind};
use anyhow::{anyhow, bail, Context, Result};
use rkvm::keysym;
pub use rkvm::keysym::Keyboard;
use rkvm::{button, Client, Credentials, Options, SecurityType};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 用例直接写 `主机[:端口]`（没在 codebaby.json 里配置）时，账号密码取这两个环境变量（没设置 = 不带账号密码）
pub const ENV_USER: &str = "CODEBABY_VNC_USER";
pub const ENV_PASSWORD: &str = "CODEBABY_VNC_PASSWORD";

/// 环境变量名的写法：字母 / 数字 / 下划线，不以数字开头（防止把密码本身写进配置）
pub fn check_env_name(field: &str, name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit());
    if !ok {
        bail!("{field} 写环境变量的名字（如 VNC_MINI_PASSWORD），不要写账号密码本身：codebaby 不保存账号密码");
    }
    Ok(())
}

/// 解析后的连接目标。账号密码只记环境变量名，连接时才读取，不进配置、报告和日志
#[derive(Debug, Clone, Default)]
pub struct Target {
    /// 用例里写的名字（报告里显示）
    pub name: String,
    pub address: String,
    pub username_env: Option<String>,
    pub password_env: Option<String>,
    /// 环境变量名来自 codebaby.json（没设置时报错）；否则是缺省的 CODEBABY_VNC_*（没设置 = 不带账号密码）
    pub required: bool,
    pub auth: Option<VncAuth>,
    pub keyboard: Option<VncKeyboard>,
}

impl Target {
    /// `host` 是 codebaby.json `vnc.hosts` 里的名字就用那里的配置，否则当作地址（账号密码取 CODEBABY_VNC_USER / CODEBABY_VNC_PASSWORD）
    pub fn resolve(
        host: &str,
        hosts: &std::collections::BTreeMap<String, VncHost>,
        render: &dyn Fn(&str) -> String,
    ) -> Result<Target> {
        let host = host.trim();
        if host.is_empty() {
            return Err(tag(
                VncErrorKind::Usage,
                "vnc.host 不能为空：写 codebaby.json 里 vnc.hosts 的名字，或 主机[:端口]",
            ));
        }
        let opt = |o: &Option<String>| {
            o.as_ref()
                .map(|s| render(s).trim().to_string())
                .filter(|s| !s.is_empty())
        };
        if let Some(h) = hosts.get(host) {
            let (u, p) = (opt(&h.username_env), opt(&h.password_env));
            let usage = |e: anyhow::Error| tag(VncErrorKind::Usage, format!("{e:#}"));
            if let Some(n) = &u {
                check_env_name(&format!("vnc.hosts.{host}.usernameEnv"), n).map_err(usage)?;
            }
            if let Some(n) = &p {
                check_env_name(&format!("vnc.hosts.{host}.passwordEnv"), n).map_err(usage)?;
            }
            return Ok(Target {
                name: host.to_string(),
                address: render(&h.address),
                username_env: u,
                password_env: p,
                required: true,
                auth: h.auth,
                keyboard: h.keyboard,
            });
        }
        if !hosts.is_empty() && !host.contains(['.', ':']) && host != "localhost" {
            let names: Vec<&str> = hosts.keys().map(|s| s.as_str()).collect();
            return Err(tag(
                VncErrorKind::Usage,
                format!(
                    "codebaby.json 的 vnc.hosts 里没有「{host}」：已配置 {}",
                    names.join(" / ")
                ),
            ));
        }
        Ok(Target {
            name: host.to_string(),
            address: host.to_string(),
            username_env: Some(ENV_USER.into()),
            password_env: Some(ENV_PASSWORD.into()),
            ..Default::default()
        })
    }

    /// 连接时从环境变量读账号 / 密码：先看本进程的环境；没有时问一次登录 shell（从程序坞 / Finder 打开的桌面端读不到 ~/.zshenv）
    fn credential(&self, name: &Option<String>, what: &str) -> Result<Option<String>> {
        let Some(n) = name else { return Ok(None) };
        match std::env::var(n).ok().filter(|v| !v.is_empty()).or_else(|| login_shell_env(n)) {
            Some(v) => Ok(Some(v)),
            None if self.required => Err(tag(VncErrorKind::Auth, format!("环境变量 {n} 没有设置（远程桌面 {} 的{what}）：在 ~/.zshenv 里写 export {n}=…，再重新打开终端；codebaby 不保存账号密码", self.name))),
            None => Ok(None),
        }
    }

    fn options(&self, timeout: Duration) -> Result<Options> {
        Ok(Options {
            credentials: Credentials {
                username: self.credential(&self.username_env, "账号")?,
                password: self.credential(&self.password_env, "密码")?,
            },
            security: self.auth.map(|a| match a {
                VncAuth::Ard => SecurityType::Ard,
                VncAuth::Vnc => SecurityType::Vnc,
                VncAuth::None => SecurityType::None,
            }),
            timeout,
            ..Default::default()
        })
    }
}

/// 问登录 shell 要一个环境变量的值（只在内存里，不落盘）。变量名已经过 [`check_env_name`]，不会被当成命令执行
fn login_shell_env(name: &str) -> Option<String> {
    if check_env_name("", name).is_err() {
        return None;
    }
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/zsh".into());
    // 前后加分隔符：交互 shell 的启动脚本可能往标准输出打印别的东西
    let script = format!("printf '\\036%s\\036' \"${name}\"");
    let mut child = Command::new(shell)
        .args(["-lic", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // 启动脚本卡住（更新提示、网络调用）时不能把连接一起挂住：最多等 5 秒
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = vec![];
    std::io::Read::read_to_end(&mut child.stdout.take()?, &mut out).ok()?;
    let text = String::from_utf8_lossy(&out);
    let mut parts = text.rsplit('\u{1e}');
    parts.next();
    parts.next().map(str::to_string).filter(|v| !v.is_empty())
}

/// 一块远端屏幕
pub struct Remote {
    pub target: Target,
    timeout: Duration,
    client: Option<Client>,
    keyboard: Keyboard,
    /// 最近一次操作的位置（滚动在这里滚）
    last_point: Option<(u16, u16)>,
    /// 最近一次动作发出前的画面序号：settle 从这里开始等动作引起的变化
    seq_before: Option<u64>,
    /// 代理规则（与 HTTP / gRPC / 浏览器 / adb 同一条）：经 SOCKS5 / HTTP CONNECT 连远端，本机地址与例外直连
    proxy: ProxyPolicy,
    /// 实际连接方式（运行环境里显示）
    via: String,
    notes: Vec<String>,
}

impl Remote {
    pub fn new(target: Target, timeout: Duration) -> Remote {
        Remote {
            target,
            timeout,
            client: None,
            keyboard: Keyboard::Mac,
            last_point: None,
            seq_before: None,
            proxy: ProxyPolicy::Off,
            via: "直连".into(),
            notes: vec![],
        }
    }

    /// 按项目的代理规则连接（缺省直连）
    pub fn with_proxy(mut self, proxy: ProxyPolicy) -> Remote {
        self.proxy = proxy;
        self
    }

    /// 连接（已连着且没断就不动）
    pub fn connect(&mut self) -> Result<&Client> {
        if self.client.as_ref().is_some_and(|c| c.closed().is_some()) {
            let why = self
                .client
                .as_ref()
                .and_then(|c| c.closed())
                .unwrap_or_default();
            self.notes.push(format!(
                "与 {} 的连接断开（{why}），已重新连接",
                self.target.address
            ));
            self.client = None;
        }
        if self.client.is_none() {
            let opts = self.target.options(self.timeout)?;
            let (host, port) = rkvm::parse_addr(&self.target.address)
                .map_err(|e| tag(VncErrorKind::Usage, format!("{e:#}")))?;
            let label = format!("{host}:{port}");
            let route = self.proxy.route(&host, false);
            self.via = route
                .as_ref()
                .map(|p| format!("经代理 {}", p.display()))
                .unwrap_or_else(|| "直连".into());
            let stream = super::proxy::connect(&self.proxy, &host, port, false, self.timeout)
                .with_context(|| {
                    VncError::new(
                        VncErrorKind::Connect,
                        format!(
                            "连接远程桌面 {label} 失败（{}；远端没开屏幕共享 / VNC，或网络不通）",
                            self.via
                        ),
                    )
                })?;
            let c = Client::connect_stream(stream, &label, &opts).with_context(|| {
                VncError::new(
                    VncErrorKind::Connect,
                    format!("连接远程桌面 {} 失败", self.target.address),
                )
            })?;
            self.keyboard = match self.target.keyboard {
                Some(VncKeyboard::Mac) => Keyboard::Mac,
                Some(VncKeyboard::Pc) => Keyboard::Pc,
                // macOS 屏幕共享报 3.889，或者用了 ARD 认证
                None if c.info().apple.is_some()
                    || c.info().server_version == "003.889"
                    || c.info().security == SecurityType::Ard =>
                {
                    Keyboard::Mac
                }
                None => Keyboard::Pc,
            };
            self.client = Some(c);
        }
        Ok(self.client.as_ref().expect("刚连上"))
    }

    fn c(&mut self) -> Result<&Client> {
        self.connect()
    }

    /// 动作前调用：记下画面序号，settle 据此等这个动作引起的变化
    fn act(&mut self) -> Result<&Client> {
        let seq = self.connect()?.seq();
        self.seq_before = Some(seq);
        self.c()
    }

    pub fn keyboard(&self) -> Keyboard {
        self.keyboard
    }

    /// 整屏截图（PNG）
    pub fn png(&mut self) -> Result<Vec<u8>> {
        let f = self.c()?.frame()?;
        encode_png(f)
    }

    /// 元素中心点（帧缓冲像素），超出屏幕的报错
    fn point_of(&mut self, el: &Element) -> Result<(u16, u16)> {
        let (cx, cy) = el.rect.center();
        let (w, h) = self.c()?.size();
        if cx < 0.0 || cy < 0.0 || cx >= w as f64 || cy >= h as f64 {
            bail!("{} 在屏幕外（{cx:.0}, {cy:.0}），屏幕 {w}×{h}", el.tag);
        }
        let p = (cx.round() as u16, cy.round() as u16);
        self.last_point = Some(p);
        Ok(p)
    }

    /// 输入文字：只发 keysym（见模块说明），不调用任何外部程序
    fn input(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let kb = self.keyboard;
        self.act()?.type_text(text, kb, Duration::from_millis(8))
    }
}

/// 命令行 scroll 用滚轮按键时的缺省格数：macOS 屏幕共享一格约 1 像素，滚 300 格（约 230 像素，用时约 2 秒）；pc 类服务端 5 格。
/// macOS 走苹果扩展时按点数滚，不用这个
pub fn default_notches(kb: Keyboard) -> u32 {
    match kb {
        Keyboard::Mac => 300,
        Keyboard::Pc => 5,
    }
}

/// 帧缓冲 → PNG
pub fn encode_png(f: rkvm::Frame) -> Result<Vec<u8>> {
    let img = image::RgbImage::from_raw(f.width, f.height, f.rgb)
        .ok_or_else(|| anyhow!("画面数据不完整"))?;
    let mut out = vec![];
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)?;
    Ok(out)
}

impl UiDriver for Remote {
    fn kind(&self) -> UiKind {
        UiKind::Vnc
    }

    fn find(&mut self, _loc: &Locator) -> Result<Vec<Element>> {
        bail!("远程桌面只能按屏幕上看到的文字定位：写 {{\"ocr\": \"文字\"}}（可加 region / row / nth / exact）。没有界面结构，role / text / id 这些用不了")
    }

    fn page(&mut self) -> Result<PageInfo> {
        let c = self.c()?;
        Ok(PageInfo {
            location: c.info().addr.clone(),
            title: c.info().name.clone(),
        })
    }

    fn actionable(&mut self, el: &Element) -> Result<Actionable> {
        Ok(Actionable::Ok(el.clone()))
    }

    fn click(&mut self, el: &Element) -> Result<()> {
        let (x, y) = self.point_of(el)?;
        self.act()?.click(x, y, button::LEFT, 1)
    }

    fn long_press(&mut self, el: &Element) -> Result<()> {
        let (x, y) = self.point_of(el)?;
        let c = self.act()?;
        c.pointer(x, y, 0)?;
        c.pointer(x, y, button::LEFT)?;
        std::thread::sleep(Duration::from_millis(800));
        c.pointer(x, y, 0)
    }

    fn hover(&mut self, el: &Element) -> Result<()> {
        let (x, y) = self.point_of(el)?;
        self.act()?.pointer(x, y, 0)
    }

    /// 点进输入框 → 全选 → 输入（输入会替换选中的内容；值为空时删掉选中的内容）
    fn fill(&mut self, el: &Element, value: &str) -> Result<()> {
        let before = self.connect()?.seq();
        self.click(el)?;
        std::thread::sleep(Duration::from_millis(120));
        let select_all = match self.keyboard {
            Keyboard::Mac => "Meta+a",
            Keyboard::Pc => "Control+a",
        };
        self.press(select_all)?;
        let r = if value.is_empty() {
            self.press("Backspace")
        } else {
            self.input(value)
        };
        // settle 要等的是整个填写引起的变化，从点击之前算起
        self.seq_before = Some(before);
        r
    }

    fn select(&mut self, _el: &Element, _value: &str) -> Result<String> {
        bail!("远程桌面不支持 select：先 click 点开下拉框，再对选项文字写一步 click")
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        self.input(text)
    }

    fn press(&mut self, key: &str) -> Result<()> {
        let keys = keysym::combo(key, self.keyboard)?;
        self.act()?.chord(&keys)
    }

    /// 滚动：在最近一次操作的位置（没有就是屏幕中央）滚一段。方向写手指移动的方向（与 Android 一致：up = 内容往下翻）。
    /// macOS 屏幕共享（苹果扩展）按点数滚屏幕的三分之一；其他服务端发滚轮按键，每格多远由远端决定（pc 类通常是几行）
    fn swipe(&mut self, direction: &str) -> Result<()> {
        let (btn, sx, sy) = match direction.to_ascii_lowercase().as_str() {
            "up" => (button::WHEEL_DOWN, 0, 1),
            "down" => (button::WHEEL_UP, 0, -1),
            "left" => (button::WHEEL_RIGHT, 1, 0),
            "right" => (button::WHEEL_LEFT, -1, 0),
            other => {
                bail!("swipe 方向写 up / down / left / right（手指移动的方向），不认识 {other}")
            }
        };
        let (w, h) = self.c()?.size();
        let (x, y) = self.last_point.unwrap_or((w / 2, h / 2));
        if self.c()?.scrolls_by_points() {
            let (dx, dy) = (sx * w as i32 / 3, sy * h as i32 / 3);
            return self.act()?.scroll_points(x, y, dx, dy);
        }
        let notches = default_notches(self.keyboard);
        self.act()?.scroll(x, y, btn, notches)
    }

    fn back(&mut self) -> Result<()> {
        bail!("远程桌面不支持 back：用 press 发快捷键（如 Meta+[），或点界面上的返回按钮")
    }

    fn goto(&mut self, _url: &str) -> Result<()> {
        bail!("远程桌面不支持 goto（Web 专用）")
    }

    fn launch(&mut self, _clear_data: bool) -> Result<()> {
        bail!("远程桌面不支持 launch / stop：在远端用快捷键或点击启动应用（macOS：press Meta+Space 后输入应用名）")
    }

    /// 连上远端屏幕（步骤 0）
    fn attach(&mut self) -> Result<()> {
        self.connect().map(|_| ())
    }

    fn stop(&mut self) -> Result<()> {
        self.launch(false)
    }

    /// 等动作生效且画面稳定：先等动作引起的第一次画面变化（最多 700ms，没有变化 = 动作不改画面），
    /// 再等连续 300ms 没有变化。光标闪烁之类的小变化会让它等到上限（3 秒和 timeout 的较小值）。
    /// 不是动作之后（连接后、截图前）调用时，只等静默
    fn settle(&mut self, timeout: Duration) {
        let before = self.seq_before.take();
        if let Ok(c) = self.c() {
            let max = timeout.min(Duration::from_secs(3));
            let _ = match before {
                Some(seq) => c.wait_settled(
                    seq,
                    Duration::from_millis(700),
                    Duration::from_millis(300),
                    max,
                ),
                None => c.wait_quiet(Duration::from_millis(300), max),
            };
        }
    }

    fn screenshot(&mut self) -> Result<Shot> {
        Ok(Shot {
            bytes: self.png()?,
            scale: 1.0,
        })
    }

    fn attr(&mut self, _el: &Element, _name: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// 远端剪贴板里的文本（macOS 屏幕共享：苹果扩展，UTF-8；其他服务端：最近推过来的，只有 Latin-1）
    fn clipboard(&mut self) -> Result<String> {
        let timeout = self.timeout.min(Duration::from_secs(10));
        match self.c()?.clipboard(timeout)? {
            Some(t) => Ok(t),
            None if self.c()?.info().apple.is_some() => {
                bail!("远端剪贴板里没有文本（可能是图片或文件）")
            }
            None => {
                bail!("远端没有推送过剪贴板（这台 VNC 服务端不支持读剪贴板，或者还没复制过东西）")
            }
        }
    }

    fn failure_scene(&mut self, dir: &Path) -> Vec<Artifact> {
        let mut out = vec![];
        if let Ok(png) = self.png() {
            if crate::fsx::write(dir.join("screen.png"), &png).is_ok() {
                out.push(Artifact {
                    label: "远端整屏（原始分辨率）".into(),
                    file: "screen.png".into(),
                });
            }
        }
        if let Some(c) = &self.client {
            if let Some(e) = c.closed() {
                self.notes.push(format!("失败时连接已断开：{e}"));
            }
        }
        out
    }

    fn environment(&mut self) -> Vec<(String, String)> {
        let kb = self.keyboard;
        let Some(c) = &self.client else {
            return vec![("远端".into(), self.target.address.clone())];
        };
        let i = c.info();
        let (w, h) = c.size();
        let mut env = vec![
            (
                "远端".into(),
                format!("{}（{}，{}）", self.target.name, i.addr, self.via),
            ),
            ("桌面".into(), i.name.clone()),
            ("分辨率".into(), format!("{w}×{h}")),
            (
                "协议".into(),
                format!(
                    "服务端 RFB {} → {} · {} · 画面 {}",
                    i.server_version,
                    i.dialect(),
                    i.security.label(),
                    encodings_used(c)
                ),
            ),
            (
                "键盘".into(),
                if kb == Keyboard::Mac {
                    "mac".into()
                } else {
                    "pc".into()
                },
            ),
        ];
        if let Some((src, _)) = c.input_source() {
            env.push(("输入法".into(), src));
        }
        env
    }

    fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }
}

/// 收到过的画面编码（「ZRLE」「Raw、CopyRect」；还没收到为「-」）
fn encodings_used(c: &Client) -> String {
    let names: Vec<String> = c
        .rect_counts()
        .keys()
        .filter(|e| matches!(**e, 0 | 1 | 6 | 16))
        .map(|e| rkvm::encoding_name(*e))
        .collect();
    if names.is_empty() {
        "-".into()
    } else {
        names.join("、")
    }
}

/// 探测：连上、读服务端信息、截一张图（CLI `vnc probe` / `vnc snapshot` 与 doctor 共用）
pub struct Probe {
    pub info: rkvm::ServerInfo,
    pub keyboard: Keyboard,
    /// 直连 / 经代理 …
    pub via: String,
    pub connect_ms: u64,
    /// 首屏收到的字节数与用到的编码
    pub bytes: u64,
    pub encodings: String,
    /// 远端当前输入法（macOS）
    pub input_source: Option<String>,
    pub png: Vec<u8>,
}

pub fn probe(target: &Target, proxy: &ProxyPolicy, timeout: Duration) -> Result<Probe> {
    let t = Instant::now();
    let mut r = Remote::new(target.clone(), timeout).with_proxy(proxy.clone());
    r.connect()?;
    let connect_ms = t.elapsed().as_millis() as u64;
    if let Some(c) = &r.client {
        let _ = c.wait_quiet(Duration::from_millis(300), Duration::from_secs(3));
    }
    let png = r.png()?;
    let c = r.client.as_ref().expect("已连接");
    Ok(Probe {
        info: c.info().clone(),
        keyboard: r.keyboard,
        via: r.via.clone(),
        connect_ms,
        bytes: c.bytes_received(),
        encodings: encodings_used(c),
        input_source: c.input_source().map(|s| s.0),
        png,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn resolves_named_hosts_and_raw_addresses() {
        let mut hosts = BTreeMap::new();
        hosts.insert(
            "mini".to_string(),
            VncHost {
                address: "10.0.0.8".into(),
                username_env: Some("RKVM_T_USER".into()),
                password_env: Some("RKVM_T_PASS_UNSET".into()),
                ..Default::default()
            },
        );
        let render = |s: &str| s.to_string();
        let t = Target::resolve("mini", &hosts, &render).unwrap();
        assert_eq!(
            (t.address.as_str(), t.username_env.as_deref(), t.required),
            ("10.0.0.8", Some("RKVM_T_USER"), true)
        );
        // 配置了变量名但没设置：连接时报错，说清楚是哪个变量
        let e = t.options(Duration::from_secs(1)).unwrap_err().to_string();
        assert!(
            e.contains("RKVM_T_USER") || e.contains("RKVM_T_PASS_UNSET"),
            "{e}"
        );
        // 不是名字但像地址：直接连，缺省变量没设置 = 不带账号密码
        let raw = Target::resolve("10.0.0.9:5901", &hosts, &render).unwrap();
        assert_eq!(
            (raw.address.as_str(), raw.required),
            ("10.0.0.9:5901", false)
        );
        // 像名字却没配置：报错并列出已有的
        assert!(Target::resolve("mni", &hosts, &render)
            .unwrap_err()
            .to_string()
            .contains("mini"));
        assert!(Target::resolve(" ", &hosts, &render).is_err());
        assert_eq!(
            Target::resolve("lab-mac", &BTreeMap::new(), &render)
                .unwrap()
                .address,
            "lab-mac"
        );
    }

    #[test]
    fn env_names_reject_secrets() {
        assert!(check_env_name("passwordEnv", "VNC_MINI_PASSWORD").is_ok());
        for bad in ["p@ssw0rd!", "1ABC", "my pass", ""] {
            assert!(check_env_name("passwordEnv", bad).is_err(), "{bad}");
        }
        let mut hosts = BTreeMap::new();
        hosts.insert(
            "mini".to_string(),
            VncHost {
                address: "h".into(),
                password_env: Some("hunter2!".into()),
                ..Default::default()
            },
        );
        assert!(Target::resolve("mini", &hosts, &|s: &str| s.to_string())
            .unwrap_err()
            .to_string()
            .contains("不要写账号密码本身"));
    }
}

/// 驱动层端到端：连模拟 VNC 服务端，走 UiDriver 的各个动作
#[cfg(test)]
mod driver_tests {
    use super::*;
    use rkvm::mock::{MockConfig, MockServer};

    fn remote(m: &MockServer, kb: VncKeyboard) -> Remote {
        let t = Target {
            name: "mock".into(),
            address: m.addr.clone(),
            keyboard: Some(kb),
            ..Default::default()
        };
        let mut r = Remote::new(t, Duration::from_secs(3));
        r.attach().unwrap();
        r
    }

    fn wait_keys(m: &MockServer, n: usize) -> Vec<u32> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while m.keys_down().len() < n && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        m.keys_down()
    }

    #[test]
    fn type_and_press_send_keysyms_without_external_programs() {
        let m = MockServer::start(MockConfig::default());
        let mut r = remote(&m, VncKeyboard::Mac);
        r.type_text("Ab 中").unwrap();
        r.press("Meta+s").unwrap();
        // ASCII 不按 Shift；中文走 Unicode keysym；⌘ = Super_L
        assert_eq!(
            wait_keys(&m, 6),
            vec![
                'A' as u32,
                'b' as u32,
                ' ' as u32,
                0x0100_4e2d,
                keysym::SUPER_L,
                's' as u32
            ]
        );
    }

    #[test]
    fn settle_waits_for_the_reaction_to_an_action() {
        let m = MockServer::start(MockConfig {
            react_after: Some(Duration::from_millis(250)),
            ..Default::default()
        });
        let mut r = remote(&m, VncKeyboard::Mac);
        let t = Instant::now();
        r.press("Enter").unwrap();
        r.settle(Duration::from_secs(5));
        // 反应 250ms 后才到，之后还要静默 300ms
        assert_eq!(m.reactions().len(), 1);
        assert!(
            t.elapsed() >= Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        let png = r.screenshot().unwrap().bytes;
        let img = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!((img.width(), img.height()), (64, 48));
        assert_eq!(
            img.get_pixel(0, 0).0,
            [0xff, 0, 0],
            "截到的是反应之后的画面"
        );
    }

    /// 最小 SOCKS5 服务端（无认证）：记下请求的目标，一律转到 `to`
    fn socks5(to: String) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut b = [0u8; 2];
                c.read_exact(&mut b).unwrap();
                let mut m = vec![0u8; b[1] as usize];
                c.read_exact(&mut m).unwrap();
                c.write_all(&[5, 0]).unwrap();
                let mut h = [0u8; 4];
                c.read_exact(&mut h).unwrap();
                let host = match h[3] {
                    3 => {
                        let mut n = [0u8; 1];
                        c.read_exact(&mut n).unwrap();
                        let mut d = vec![0u8; n[0] as usize];
                        c.read_exact(&mut d).unwrap();
                        String::from_utf8(d).unwrap()
                    }
                    _ => {
                        let mut ip = [0u8; 4];
                        c.read_exact(&mut ip).unwrap();
                        std::net::Ipv4Addr::from(ip).to_string()
                    }
                };
                let mut port = [0u8; 2];
                c.read_exact(&mut port).unwrap();
                log.lock()
                    .unwrap()
                    .push(format!("{host}:{}", u16::from_be_bytes(port)));
                let up = std::net::TcpStream::connect(&to).unwrap();
                c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
                let (mut a, mut b2) = (c.try_clone().unwrap(), up.try_clone().unwrap());
                std::thread::spawn(move || std::io::copy(&mut a, &mut b2));
                let (mut u, mut cc) = (up, c);
                std::thread::spawn(move || std::io::copy(&mut u, &mut cc));
            }
        });
        (addr, seen)
    }

    #[test]
    fn connects_through_the_project_proxy() {
        let m = MockServer::start(MockConfig::default());
        let (proxy_addr, seen) = socks5(m.addr.clone());
        let p = crate::engine::proxy::Proxy::parse(&format!("socks5h://{proxy_addr}")).unwrap();
        let t = Target {
            name: "box".into(),
            address: "vnc-box.example:5901".into(),
            keyboard: Some(VncKeyboard::Pc),
            ..Default::default()
        };
        let mut r = Remote::new(t, Duration::from_secs(3)).with_proxy(ProxyPolicy::On(p));
        r.attach().unwrap();
        r.press("Enter").unwrap();
        assert_eq!(wait_keys(&m, 1), vec![keysym::RETURN]);
        // 主机名交给代理解析（socks5h），本机不解析
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec!["vnc-box.example:5901".to_string()]
        );
        let env = r.environment();
        assert!(
            env.iter().any(|(k, v)| k == "远端" && v.contains("经代理")),
            "{env:?}"
        );
    }

    #[test]
    fn mac_extensions_clipboard_swipe_and_input_source() {
        let m = MockServer::start(rkvm::mock::MockConfig {
            pasteboard: "订单号 A-1024".into(),
            ..rkvm::mock::mac()
        });
        let t = Target {
            name: "mac".into(),
            address: m.addr.clone(),
            ..Default::default()
        };
        let mut r = Remote::new(t, Duration::from_secs(3));
        r.attach().unwrap();
        // 3.889 自动按 mac 键盘
        assert_eq!(r.keyboard(), Keyboard::Mac);
        assert_eq!(r.clipboard().unwrap(), "订单号 A-1024");
        // swipe 按点数滚屏幕的三分之一（64×48 → 16 点），在屏幕中央
        r.swipe("up").unwrap();
        let want = rkvm::mock::Event::Scroll {
            dx: 0,
            dy: 16,
            x: 32,
            y: 24,
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !m.events().contains(&want) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(m.events().contains(&want), "{:?}", m.events());
        // 拼音输入法下打英文：自动切换并切回
        r.type_text("ok").unwrap();
        assert_eq!(
            m.input_source().as_deref(),
            Some("com.apple.inputmethod.SCIM.ITABC")
        );
        let env = r.environment();
        assert!(
            env.iter()
                .any(|(k, v)| k == "协议" && v.contains("3.889") && v.contains("ZRLE")),
            "{env:?}"
        );
        assert!(
            env.iter()
                .any(|(k, v)| k == "输入法" && v.contains("ITABC")),
            "{env:?}"
        );
    }

    #[test]
    fn click_fill_and_failure_scene() {
        let m = MockServer::start(MockConfig::default());
        let mut r = remote(&m, VncKeyboard::Pc);
        let el = Element {
            rect: crate::engine::ui::Rect {
                x: 10.0,
                y: 10.0,
                w: 20.0,
                h: 10.0,
            },
            visible: true,
            visual: true,
            ..Default::default()
        };
        r.fill(&el, "x").unwrap();
        // 点中心 → Ctrl+A → 输入
        let ev = m.events();
        assert!(
            ev.contains(&rkvm::mock::Event::Pointer {
                x: 20,
                y: 15,
                buttons: 1
            }),
            "{ev:?}"
        );
        assert_eq!(
            wait_keys(&m, 3),
            vec![keysym::CONTROL_L, 'a' as u32, 'x' as u32]
        );
        // 屏幕外的元素明确报错
        let off = Element {
            rect: crate::engine::ui::Rect {
                x: 500.0,
                y: 500.0,
                w: 1.0,
                h: 1.0,
            },
            tag: "屏幕文字「远」".into(),
            ..Default::default()
        };
        assert!(r.click(&off).unwrap_err().to_string().contains("在屏幕外"));
        let dir = tempfile::tempdir().unwrap();
        let arts = r.failure_scene(dir.path());
        assert_eq!(arts.len(), 1);
        assert!(dir.path().join("screen.png").is_file());
        let env: Vec<String> = r.environment().into_iter().map(|(k, _)| k).collect();
        assert!(
            env.contains(&"分辨率".to_string()) && env.contains(&"协议".to_string()),
            "{env:?}"
        );
    }
}
