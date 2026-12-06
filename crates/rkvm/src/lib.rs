//! rkvm：极简 RFB（VNC）客户端，用来远程看屏幕、动键鼠（软件版 IP-KVM）。
//!
//! 依据 RFC 6143（RFB 3.8）与 rfbproto 社区文档，只实现自动化需要的最小子集：
//! - 握手：服务端 3.3 / 3.7 / 3.8 及更高，客户端按 3.3 / 3.7 / 3.8 应答；
//!   macOS 屏幕共享报 3.889 时按 3.889 应答，走苹果扩展（剪贴板、输入法、按距离滚动，见 [`apple`]）
//! - 认证：None（1）、VNC 密码（2）、Apple Remote Desktop（30，macOS 账号密码）
//! - 像素：连上后强制 32 位真彩色（小端，R16 G8 B0），不处理调色板
//! - 编码：zlib（6）、ZRLE（16）两种无损压缩，Raw（0）、CopyRect（1），伪编码 DesktopSize（-223，分辨率变化）、LastRect（-224）
//! - 输入：KeyEvent（keysym）、PointerEvent（按键掩码：1 左 / 2 中 / 4 右 / 8 / 16 滚轮）、剪贴板
//!
//! 同步 API：连接后起一个读线程，一直请求增量更新，把帧缓冲保持为最新；调用方随时取画面、等「画面稳定」、发键鼠。
pub mod apple;
pub mod auth;
mod decode;
pub mod keysym;
#[cfg(any(test, feature = "mock"))]
pub mod mock;

use anyhow::{anyhow, bail, Context, Result};
pub use auth::{Credentials, SecurityType};

/// 认证失败：密码 / 账号不对、服务端要求密码却没给、服务端提供的认证方式都不支持。
/// 上层用 `err.downcast_ref::<AuthFailed>()` 识别；`Display` 就是原来的报错文字
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthFailed(pub String);

impl std::fmt::Display for AuthFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AuthFailed {}

/// 等待超时：第一帧画面、画面更新、剪贴板回复。上层用 `err.downcast_ref::<TimedOut>()` 识别；`Display` 就是原来的报错文字
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedOut(pub String);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TimedOut {}
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 缺省端口（显示号 0）
pub const DEFAULT_PORT: u16 = 5900;

/// 连接参数
#[derive(Debug, Clone)]
pub struct Options {
    pub credentials: Credentials,
    /// 指定认证方式；缺省按账号密码自动选（有账号 → ARD，只有密码 → VNC，都没有 → None）
    pub security: Option<SecurityType>,
    /// 连接 + 握手 + 第一帧的超时
    pub timeout: Duration,
    /// 共享会话：不踢掉其他已连接的客户端（缺省 true）
    pub shared: bool,
    /// 请求压缩编码（zlib / ZRLE，缺省 true）；false = 只要 Raw（诊断用）
    pub compress: bool,
    /// 服务端是 macOS 屏幕共享（报 3.889）时走苹果扩展（缺省 true）；false = 按标准 3.8 连
    pub apple: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            credentials: Credentials::default(),
            security: None,
            timeout: Duration::from_secs(10),
            shared: true,
            compress: true,
            apple: true,
        }
    }
}

/// 握手得到的服务端信息
#[derive(Debug, Clone)]
pub struct ServerInfo {
    /// 地址（解析后）
    pub addr: String,
    /// 服务端报的版本（如 `003.889`）
    pub server_version: String,
    /// 实际使用的协议版本（3.3 / 3.7 / 3.8）
    pub protocol: (u8, u8),
    /// 服务端提供的认证方式（3.3 时只有它指定的那一个）
    pub offered: Vec<SecurityType>,
    pub security: SecurityType,
    /// 桌面名称（ServerInit）
    pub name: String,
    /// 连接时的分辨率
    pub width: u16,
    pub height: u16,
    /// 服务端原生像素格式：位数 / 色深
    pub native_bpp: u8,
    pub native_depth: u8,
    /// 走了苹果扩展（3.889）时远端的能力
    pub apple: Option<apple::ExtInit>,
}

impl ServerInfo {
    /// 协议说明：`RFB 3.8` / `RFB 3.889（macOS 屏幕共享扩展）`
    pub fn dialect(&self) -> String {
        match self.apple {
            Some(_) => "RFB 3.889（macOS 屏幕共享扩展）".into(),
            None => format!("RFB {}.{}", self.protocol.0, self.protocol.1),
        }
    }
}

/// 编码名（统计 / 诊断）
pub fn encoding_name(enc: i32) -> String {
    match enc {
        ENC_RAW => "Raw".into(),
        ENC_COPYRECT => "CopyRect".into(),
        decode::ENC_ZLIB => "zlib".into(),
        decode::ENC_ZRLE => "ZRLE".into(),
        other => format!("{other}"),
    }
}

/// 帧缓冲的一份拷贝（RGB，每像素 3 字节，行优先）
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    /// 第几次更新（单调递增；0 = 还没收到画面）
    pub seq: u64,
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frame({}x{}, seq {})", self.width, self.height, self.seq)
    }
}

/// 鼠标按键掩码
pub mod button {
    pub const LEFT: u8 = 1;
    pub const MIDDLE: u8 = 2;
    pub const RIGHT: u8 = 4;
    pub const WHEEL_UP: u8 = 8;
    pub const WHEEL_DOWN: u8 = 16;
    pub const WHEEL_LEFT: u8 = 32;
    pub const WHEEL_RIGHT: u8 = 64;
}

/// 读线程与调用方共享的状态
struct State {
    width: u16,
    height: u16,
    /// 每像素 4 字节：B G R X（我们要求的像素格式在小端下的字节序）
    pixels: Vec<u8>,
    seq: u64,
    /// 带画面的更新次数（只有元数据的更新不算）
    pictures: u64,
    last_change: Instant,
    /// 服务端剪贴板（标准协议，Latin-1 解码）
    cut_text: Option<String>,
    /// 苹果扩展：远端剪贴板变化的次数
    pasteboard_changes: u64,
    /// 苹果扩展：最近一次取剪贴板的回复（请求号, 文本或错误）
    pasteboard: Option<(u32, std::result::Result<Option<String>, String>)>,
    /// 苹果扩展：远端当前输入法、焦点是否在密码框、收到输入法通知的次数
    input_source: Option<String>,
    secure_input: bool,
    input_source_seq: u64,
    /// 各编码收到的矩形数（统计）
    rects: std::collections::BTreeMap<i32, u64>,
    bells: u64,
    /// 连接断开的原因（读线程退出时写）
    closed: Option<String>,
    /// 统计：收到的字节数
    bytes: u64,
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 一条 RFB 连接
pub struct Client {
    info: ServerInfo,
    shared: Arc<Shared>,
    writer: Arc<Mutex<TcpStream>>,
    reader: Option<JoinHandle<()>>,
    /// 最近一次发出的指针位置与按键（移动时保持按键状态，拖拽用）
    pointer: Mutex<(u16, u16, u8)>,
    /// 取剪贴板的请求号
    fetch_id: std::sync::atomic::AtomicU32,
}

// ---------------------------------------------------------------------------------------------
// 读写小工具
// ---------------------------------------------------------------------------------------------

fn read_n<R: Read>(r: &mut R, n: usize) -> Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    r.read_exact(&mut b)?;
    Ok(b)
}

fn read_u8<R: Read>(r: &mut R) -> Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u16<R: Read>(r: &mut R) -> Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}

fn read_u32<R: Read>(r: &mut R) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn read_i32<R: Read>(r: &mut R) -> Result<i32> {
    Ok(read_u32(r)? as i32)
}

/// 失败原因字符串（u32 长度 + 文字）
fn read_reason<R: Read>(r: &mut R) -> String {
    match read_u32(r) {
        Ok(n) if n <= 4096 => read_n(r, n as usize)
            .map(|b| String::from_utf8_lossy(&b).to_string())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|c| *c as char).collect()
}

/// `host` / `host:port` / `host::port`（VNC 写法，直接端口）/ `host:1`（显示号 < 100 时按 5900 + 显示号）
pub fn parse_addr(addr: &str) -> Result<(String, u16)> {
    let a = addr.trim().trim_start_matches("vnc://");
    let a = a.split('/').next().unwrap_or(a);
    if a.is_empty() {
        bail!("地址不能为空：写 主机 或 主机:端口");
    }
    // IPv6 字面量 [::1]:5900
    if let Some(rest) = a.strip_prefix('[') {
        let (h, tail) = rest
            .split_once(']')
            .ok_or_else(|| anyhow!("地址不对：{a}"))?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| anyhow!("端口不对：{p}"))?,
            None => DEFAULT_PORT,
        };
        return Ok((h.to_string(), port));
    }
    if let Some((h, p)) = a.split_once("::") {
        return Ok((
            h.to_string(),
            p.parse().map_err(|_| anyhow!("端口不对：{p}"))?,
        ));
    }
    match a.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => {
            let n: u16 = p.parse().map_err(|_| anyhow!("端口不对：{p}"))?;
            Ok((h.to_string(), if n < 100 { DEFAULT_PORT + n } else { n }))
        }
        _ => Ok((a.to_string(), DEFAULT_PORT)),
    }
}

// ---------------------------------------------------------------------------------------------
// 握手
// ---------------------------------------------------------------------------------------------

/// 读服务端版本，决定客户端应答的版本；返回（服务端版本, 协议版本, 是否走苹果扩展）
fn negotiate_version(s: &mut TcpStream, apple: bool) -> Result<(String, (u8, u8), bool)> {
    let b = read_n(s, 12).context("读取服务端版本失败（端口上不是 VNC 服务？）")?;
    let text = String::from_utf8_lossy(&b).to_string();
    if !text.starts_with("RFB ") || b[7] != b'.' || b[11] != b'\n' {
        bail!("端口上不是 VNC 服务：收到 {:?}", text);
    }
    let major: u32 = text[4..7]
        .parse()
        .map_err(|_| anyhow!("服务端版本不对：{text:?}"))?;
    let minor: u32 = text[8..11]
        .parse()
        .map_err(|_| anyhow!("服务端版本不对：{text:?}"))?;
    if major != 3 {
        bail!("不支持 RFB {major}.{minor}（只支持 3.x）");
    }
    let proto = match minor {
        0..=6 => (3, 3),
        7 => (3, 7),
        _ => (3, 8),
    };
    let apple = apple && minor == apple::VERSION_MINOR;
    if apple {
        s.write_all(b"RFB 003.889\n")?;
    } else {
        s.write_all(format!("RFB 003.00{}\n", proto.1).as_bytes())?;
    }
    Ok((text[4..11].to_string(), proto, apple))
}

/// 错误链上有没有读 / 写超时的 io 错误
fn io_timed_out(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            )
        })
    })
}

/// 认证：返回服务端提供的类型与实际使用的类型
fn authenticate(
    s: &mut TcpStream,
    proto: (u8, u8),
    apple: bool,
    opts: &Options,
) -> Result<(Vec<SecurityType>, SecurityType)> {
    let offered: Vec<SecurityType> = if proto.1 >= 7 {
        let n = read_u8(s)?;
        if n == 0 {
            bail!("服务端拒绝连接：{}", read_reason(s));
        }
        read_n(s, n as usize)?
            .into_iter()
            .map(SecurityType::from_u8)
            .collect()
    } else {
        match read_u32(s)? {
            0 => bail!("服务端拒绝连接：{}", read_reason(s)),
            t => vec![SecurityType::from_u8(t as u8)],
        }
    };
    let chosen = auth::choose(&offered, opts.security, &opts.credentials)?;
    if proto.1 >= 7 {
        s.write_all(&[chosen.code()])?;
    }
    let cred = &opts.credentials;
    match chosen {
        SecurityType::None => {}
        SecurityType::Vnc => {
            let mut ch = [0u8; 16];
            s.read_exact(&mut ch)?;
            let pw = cred.password.as_deref().unwrap_or_default();
            s.write_all(&auth::vnc_response(pw, &ch))?;
        }
        SecurityType::Ard => {
            let generator = read_u16(s)?;
            let key_len = read_u16(s)? as usize;
            if key_len == 0 || key_len > 1024 {
                bail!("服务端给的 ARD 密钥长度不合理：{key_len}");
            }
            let prime = read_n(s, key_len)?;
            let server_public = read_n(s, key_len)?;
            let params = auth::ArdParams {
                generator: num_bigint::BigUint::from(generator),
                key_len,
                prime: num_bigint::BigUint::from_bytes_be(&prime),
                server_public: num_bigint::BigUint::from_bytes_be(&server_public),
            };
            let private = auth::random_bytes(key_len)?;
            let filler: [u8; 128] = auth::random_bytes(128)?.try_into().expect("128 字节");
            let user = cred.username.as_deref().unwrap_or_default();
            let pw = cred.password.as_deref().unwrap_or_default();
            s.write_all(&auth::ard_response(&params, user, pw, &private, &filler)?)?;
        }
        SecurityType::Other(_) => unreachable!("choose 只返回支持的类型"),
    }
    // SecurityResult：3.8 一律有；3.3 / 3.7 只在非 None 时有
    if proto.1 >= 8 || chosen != SecurityType::None {
        const READ_FAILED: &str =
            "读取认证结果失败（服务端断开了连接：账号密码不对，或者这个账号没有屏幕共享权限）";
        let r = read_u32(s).map_err(|e| {
            // 读超时不是认证失败：交给上层按超时处理
            if io_timed_out(&e) {
                e.context(TimedOut(READ_FAILED.into()))
            } else {
                e.context(AuthFailed(READ_FAILED.into()))
            }
        })?;
        if r != 0 {
            // 3.889 失败时只有结果字，没有原因文字
            let reason = if proto.1 >= 8 && !apple {
                read_reason(s)
            } else {
                String::new()
            };
            let hint = match chosen {
                SecurityType::Ard => "：检查 mac 上的登录账号和密码，以及「系统设置 → 通用 → 共享 → 屏幕共享」里是否允许这个用户",
                SecurityType::Vnc => "：检查 VNC 密码",
                _ => "",
            };
            return Err(anyhow::Error::new(AuthFailed(format!(
                "认证失败{}{hint}",
                if reason.is_empty() {
                    String::new()
                } else {
                    format!("（{reason}）")
                }
            ))));
        }
    }
    Ok((offered, chosen))
}

/// 我们要求的像素格式：32 位、色深 24、小端、真彩色、R16 G8 B0
const PIXEL_FORMAT: [u8; 16] = [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0];
const ENC_RAW: i32 = 0;
const ENC_COPYRECT: i32 = 1;
const ENC_LASTRECT: i32 = -224;
const ENC_DESKTOPSIZE: i32 = -223;

impl Client {
    /// 直连 `addr`，认证、初始化，并等到第一帧完整画面
    pub fn connect(addr: &str, opts: &Options) -> Result<Client> {
        let (host, port) = parse_addr(addr)?;
        let target = format!("{host}:{port}");
        let sock = (host.as_str(), port)
            .to_socket_addrs()
            .with_context(|| format!("解析地址 {target} 失败"))?
            .next()
            .ok_or_else(|| anyhow!("解析地址 {target} 失败"))?;
        let s = TcpStream::connect_timeout(&sock, opts.timeout)
            .with_context(|| format!("连接 {target} 失败（远端没开屏幕共享 / VNC，或网络不通）"))?;
        Self::connect_stream(s, &target, opts)
    }

    /// 在已经建好的 TCP 连接上握手（调用方自己拨号：经 SOCKS5 / HTTP CONNECT 代理、隧道…）。`label` 是报错与信息里显示的地址
    pub fn connect_stream(mut s: TcpStream, label: &str, opts: &Options) -> Result<Client> {
        let target = label.to_string();
        s.set_nodelay(true).ok();
        s.set_read_timeout(Some(opts.timeout))?;
        s.set_write_timeout(Some(opts.timeout))?;

        let (server_version, proto, is_apple) = negotiate_version(&mut s, opts.apple)?;
        let (offered, security) = authenticate(&mut s, proto, is_apple, opts)?;

        // ClientInit / ServerInit（苹果扩展：0x80 要扩展 ServerInit）
        s.write_all(&[opts.shared as u8 | if is_apple { 0x80 } else { 0 }])?;
        let width = read_u16(&mut s)?;
        let height = read_u16(&mut s)?;
        let pf = read_n(&mut s, 16)?;
        let name_len = read_u32(&mut s)? as usize;
        if name_len > 1 << 16 {
            bail!("服务端初始化消息不对（桌面名称长度 {name_len}）");
        }
        let raw_name = read_n(&mut s, name_len)?;
        let (name, ext) = if is_apple {
            let e = apple::ExtInit::parse(&raw_name);
            (e.name.clone(), Some(e))
        } else {
            (String::from_utf8_lossy(&raw_name).to_string(), None)
        };

        let mut msg = vec![];
        if is_apple {
            // 开场三条，顺序不能换：之后远端才会发剪贴板变化通知
            msg.extend(apple::viewer_info());
            msg.extend(apple::set_mode_control());
            msg.extend(apple::auto_pasteboard(true));
        }
        // SetPixelFormat + SetEncodings + 第一次全量请求
        msg.extend_from_slice(&[0u8, 0, 0, 0]);
        msg.extend_from_slice(&PIXEL_FORMAT);
        let mut encs = vec![];
        if opts.compress {
            // macOS 只用列表里第一个出现的 zlib / ZRLE。真机实测（1080p、照片壁纸）：ZRLE 整屏 3.9MB，zlib 4.8MB，Raw 8.3MB
            encs.extend([decode::ENC_ZRLE, decode::ENC_ZLIB]);
        }
        encs.extend([ENC_COPYRECT, ENC_RAW, ENC_DESKTOPSIZE, ENC_LASTRECT]);
        if is_apple {
            encs.push(apple::ENC_KEYBOARD_SOURCE);
        }
        msg.extend_from_slice(&[2, 0]);
        msg.extend_from_slice(&(encs.len() as u16).to_be_bytes());
        for e in encs {
            msg.extend_from_slice(&e.to_be_bytes());
        }
        msg.extend(update_request(false, 0, 0, width, height));
        s.write_all(&msg)?;

        let info = ServerInfo {
            addr: target,
            server_version,
            protocol: proto,
            offered,
            security,
            name,
            width,
            height,
            native_bpp: pf[0],
            native_depth: pf[1],
            apple: ext,
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                width,
                height,
                pixels: vec![0u8; width as usize * height as usize * 4],
                seq: 0,
                pictures: 0,
                last_change: Instant::now(),
                cut_text: None,
                pasteboard_changes: 0,
                pasteboard: None,
                input_source: None,
                secure_input: false,
                input_source_seq: 0,
                rects: Default::default(),
                bells: 0,
                closed: None,
                bytes: 0,
            }),
            cv: Condvar::new(),
        });
        // 读线程不设超时：画面没变化时服务端可以很久不发消息
        s.set_read_timeout(None)?;
        let reader_stream = s.try_clone()?;
        let writer = Arc::new(Mutex::new(s));
        let reader = {
            let shared = shared.clone();
            let writer = writer.clone();
            std::thread::Builder::new()
                .name("rkvm-reader".into())
                .spawn(move || {
                    let err = read_loop(reader_stream, &shared, &writer, is_apple)
                        .err()
                        .map(|e| format!("{e:#}"))
                        .unwrap_or_else(|| "连接已关闭".into());
                    shared.lock().closed = Some(err);
                    shared.cv.notify_all();
                })?
        };
        let client = Client {
            info,
            shared,
            writer,
            reader: Some(reader),
            pointer: Mutex::new((0, 0, 0)),
            fetch_id: std::sync::atomic::AtomicU32::new(1),
        };
        // 等第一帧画面（macOS 先发输入法之类的元数据，画面要晚一点）
        if client
            .wait_for(opts.timeout, |st| (st.pictures > 0).then_some(()))?
            .is_none()
        {
            return Err(anyhow::Error::new(TimedOut(format!(
                "等待第一帧画面超时（{} ms）",
                opts.timeout.as_millis()
            ))));
        }
        Ok(client)
    }

    pub fn info(&self) -> &ServerInfo {
        &self.info
    }

    /// 当前分辨率
    pub fn size(&self) -> (u16, u16) {
        let st = self.shared.lock();
        (st.width, st.height)
    }

    /// 连接断开的原因（还连着为 None）
    pub fn closed(&self) -> Option<String> {
        self.shared.lock().closed.clone()
    }

    fn check_open(&self) -> Result<()> {
        match self.closed() {
            Some(e) => bail!("与 {} 的连接已断开：{e}", self.info.addr),
            None => Ok(()),
        }
    }

    /// 取当前画面（RGB 拷贝）
    pub fn frame(&self) -> Result<Frame> {
        self.check_open()?;
        let st = self.shared.lock();
        let n = st.width as usize * st.height as usize;
        let mut rgb = Vec::with_capacity(n * 3);
        for px in st.pixels.as_chunks::<4>().0 {
            rgb.extend_from_slice(&[px[2], px[1], px[0]]);
        }
        Ok(Frame {
            width: st.width as u32,
            height: st.height as u32,
            rgb,
            seq: st.seq,
        })
    }

    /// 当前更新序号（画面每更新一次 +1）
    pub fn seq(&self) -> u64 {
        self.shared.lock().seq
    }

    /// 等到序号超过 `after`（有新画面）；超时返回 Err
    pub fn wait_update(&self, after: u64, timeout: Duration) -> Result<u64> {
        let deadline = Instant::now() + timeout;
        let mut st = self.shared.lock();
        loop {
            if let Some(e) = &st.closed {
                bail!("与 {} 的连接已断开：{e}", self.info.addr);
            }
            if st.seq > after {
                return Ok(st.seq);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(anyhow::Error::new(TimedOut(format!(
                    "{} ms 内画面没有更新",
                    timeout.as_millis()
                ))));
            }
            st = self
                .shared
                .cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// 等画面稳定：从调用时刻起连续 `quiet` 没有任何更新就返回 true；`max` 内一直在变返回 false。
    /// 静默窗口从调用时刻起算（不是从上一次变化起算）：动作刚发出时画面往往早已静止，
    /// 远端的反应还在路上，按上一次变化算会立刻返回，截到的还是动作前的画面
    pub fn wait_quiet(&self, quiet: Duration, max: Duration) -> Result<bool> {
        let start = Instant::now();
        let deadline = start + max;
        loop {
            let (since, closed) = {
                let st = self.shared.lock();
                (
                    st.last_change.elapsed().min(start.elapsed()),
                    st.closed.clone(),
                )
            };
            if let Some(e) = closed {
                bail!("与 {} 的连接已断开：{e}", self.info.addr);
            }
            if since >= quiet {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            std::thread::sleep(
                (quiet - since)
                    .min(deadline - now)
                    .max(Duration::from_millis(10)),
            );
        }
    }

    /// 动作之后等界面稳定：先等动作引起的第一次画面变化（序号超过 `after_seq`，最多等 `react`），
    /// 有变化就再等连续 `quiet` 没有变化；`react` 内一直没变化 = 这个动作不改画面，直接返回。
    /// 返回 true = 稳定了（或没有变化），false = `max` 内一直在变
    pub fn wait_settled(
        &self,
        after_seq: u64,
        react: Duration,
        quiet: Duration,
        max: Duration,
    ) -> Result<bool> {
        let start = Instant::now();
        match self.wait_update(after_seq, react.min(max)) {
            Ok(_) => {}
            Err(_) if self.closed().is_none() => return Ok(true),
            Err(e) => return Err(e),
        }
        self.wait_quiet(quiet, max.saturating_sub(start.elapsed()))
    }

    /// 服务端最近一次推送的剪贴板（标准协议只有 Latin-1）
    pub fn server_cut_text(&self) -> Option<String> {
        self.shared.lock().cut_text.clone()
    }

    /// 收到的字节数（统计 / 诊断）
    pub fn bytes_received(&self) -> u64 {
        self.shared.lock().bytes
    }

    /// 各编码收到的矩形数（统计 / 诊断）
    pub fn rect_counts(&self) -> std::collections::BTreeMap<i32, u64> {
        self.shared.lock().rects.clone()
    }

    /// 等到 `f` 返回 Some；超时返回 None，连接断开返回 Err
    fn wait_for<T>(
        &self,
        timeout: Duration,
        mut f: impl FnMut(&State) -> Option<T>,
    ) -> Result<Option<T>> {
        let deadline = Instant::now() + timeout;
        let mut st = self.shared.lock();
        loop {
            if let Some(v) = f(&st) {
                return Ok(Some(v));
            }
            if let Some(e) = &st.closed {
                bail!("与 {} 的连接已断开：{e}", self.info.addr);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            st = self
                .shared
                .cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn send(&self, bytes: &[u8]) -> Result<()> {
        self.check_open()?;
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        w.write_all(bytes)
            .with_context(|| format!("发送到 {} 失败", self.info.addr))
    }

    /// 发原始字节（实验 / 诊断用）
    #[doc(hidden)]
    pub fn send_raw(&self, bytes: &[u8]) -> Result<()> {
        self.send(bytes)
    }

    /// 请求一次全量刷新（画面疑似不同步时用）
    pub fn refresh(&self) -> Result<()> {
        let (w, h) = self.size();
        self.send(&update_request(false, 0, 0, w, h))
    }

    // ---- 键盘 ----

    /// 发一个按键事件
    pub fn key(&self, keysym: u32, down: bool) -> Result<()> {
        let mut m = vec![4u8, down as u8, 0, 0];
        m.extend_from_slice(&keysym.to_be_bytes());
        self.send(&m)
    }

    /// 按下并松开一组键（修饰键在前）：依次按下，逆序松开；中途出错也尽量松开已按下的键
    pub fn chord(&self, keys: &[u32]) -> Result<()> {
        let mut pressed = vec![];
        let mut res = Ok(());
        for k in keys {
            if let Err(e) = self.key(*k, true) {
                res = Err(e);
                break;
            }
            pressed.push(*k);
        }
        for k in pressed.iter().rev() {
            let r = self.key(*k, false);
            if res.is_ok() {
                res = r;
            }
        }
        res
    }

    /// 逐字符打字。
    /// - ASCII 发普通 keysym：会经过远端的输入法（和物理键盘一样）；苹果扩展下自动切英文（见下），其他服务端要处于英文输入状态
    /// - 其他字符（中文、é…）发 Unicode keysym（0x01000000 + 码点）：macOS 屏幕共享直接把字符送进去，不经过输入法
    /// - mac 不显式按 Shift：服务端按 keysym 自己处理大写和符号；显式按 Shift 会让拼音输入法切换中英文（真机验证）。
    ///   pc 类服务端（x11vnc / TigerVNC…）不一定这样处理，按 US 键盘显式按 Shift
    ///
    /// 苹果扩展下自动处理输入法：要打 ASCII 而远端当前是拼音这类输入法时，先用系统快捷键（⌃Space / ⌃⌥Space）
    /// 切到英文键盘布局，打完再切回原来的输入法；每一步都等远端的输入法通知确认
    pub fn type_text(&self, text: &str, kb: keysym::Keyboard, delay: Duration) -> Result<()> {
        let restore = if text.chars().any(|c| (' '..='~').contains(&c)) {
            self.ensure_keylayout()?
        } else {
            None
        };
        let r = self.type_chars(text, kb, delay);
        if let Some(prev) = restore {
            let back = self.switch_input_source(&prev);
            if r.is_ok() {
                back.with_context(|| format!("打完字切回原来的输入法 {prev} 失败"))?;
            }
        }
        r
    }

    fn type_chars(&self, text: &str, kb: keysym::Keyboard, delay: Duration) -> Result<()> {
        for c in text.chars() {
            let sym = keysym::of_char(c);
            if kb == keysym::Keyboard::Pc && keysym::needs_shift(c) {
                self.chord(&[keysym::SHIFT_L, sym])?;
            } else {
                self.chord(&[sym])?;
            }
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
        }
        Ok(())
    }

    // ---- 输入法（苹果扩展）----

    /// 远端当前输入法（如 `com.apple.keylayout.ABC`、`com.apple.inputmethod.SCIM.ITABC`）与焦点是否在密码框；
    /// 不是苹果扩展、或远端还没报过时为 None
    pub fn input_source(&self) -> Option<(String, bool)> {
        let st = self.shared.lock();
        st.input_source.clone().map(|s| (s, st.secure_input))
    }

    /// 按一次切换输入法的快捷键，等远端报告新的输入法；远端没有反应（快捷键没开）返回 None
    fn press_input_switch(&self, keys: &[u32]) -> Result<Option<String>> {
        let seq = self.shared.lock().input_source_seq;
        self.chord(keys)?;
        self.wait_for(Duration::from_millis(1500), |st| {
            (st.input_source_seq > seq).then(|| st.input_source.clone().unwrap_or_default())
        })
    }

    /// 用系统快捷键切换输入法，直到远端报告的输入法满足 `want`：先按 ⌃Space（上一个），不行再按 ⌃⌥Space（下一个）轮一圈。
    /// 苹果扩展专用（要靠远端的输入法通知确认）；返回 Err 时说明原因
    fn cycle_input_source(&self, what: &str, want: &dyn Fn(&str) -> bool) -> Result<()> {
        if self.info.apple.is_none() {
            bail!("只有 macOS 屏幕共享（苹果扩展）能确认输入法");
        }
        let cur = self.input_source().map(|c| c.0).unwrap_or_default();
        if want(&cur) {
            return Ok(());
        }
        const PREV: [u32; 2] = [keysym::CONTROL_L, 0x20];
        const NEXT: [u32; 3] = [keysym::CONTROL_L, keysym::META_L, 0x20];
        let Some(got) = self.press_input_switch(&PREV)? else {
            bail!("远端输入法是 {cur}，按 ⌃Space 没有切换：在远端「系统设置 → 键盘 → 键盘快捷键 → 输入法」打开「选择上一个输入法」，或者让这台机器只留英文键盘（ABC / US）");
        };
        if want(&got) {
            return Ok(());
        }
        let mut seen = vec![cur, got];
        for _ in 0..8 {
            match self.press_input_switch(&NEXT)? {
                Some(s) if want(&s) => return Ok(()),
                // 轮回到开始轮换的那个 = 转了一圈
                Some(s) if s == seen[1] => break,
                Some(s) => {
                    if !seen.contains(&s) {
                        seen.push(s)
                    }
                }
                None => break,
            }
        }
        bail!(
            "远端输入法里没有找到{what}（轮到过：{}）：在远端「系统设置 → 键盘 → 输入法」加上，并打开「键盘快捷键 → 输入法」里的两个快捷键",
            seen.join("、")
        )
    }

    /// 切换远端输入法到 `id`（如 `com.apple.keylayout.ABC`）：按系统快捷键轮换，靠远端的输入法通知确认
    pub fn switch_input_source(&self, id: &str) -> Result<()> {
        self.cycle_input_source(id, &|s| s == id)
    }

    /// 远端当前是输入法（会截住 ASCII）时切到英文键盘布局；返回切换前的输入法（要切回去），不用切换返回 None
    fn ensure_keylayout(&self) -> Result<Option<String>> {
        if self.info.apple.is_none() {
            return Ok(None);
        }
        let cur = match self.input_source() {
            Some((cur, _)) if apple::is_input_method(&cur) => cur,
            _ => return Ok(None),
        };
        self.cycle_input_source("英文键盘布局（ABC / US…）", &|s| {
            !apple::is_input_method(s)
        })
        .with_context(|| {
            format!("远端当前输入法是 {cur}，英文字符会被它截住，自动切换到英文键盘失败")
        })?;
        Ok(Some(cur))
    }

    // ---- 鼠标 ----

    /// 指针事件：位置 + 当前按下的按键掩码
    pub fn pointer(&self, x: u16, y: u16, buttons: u8) -> Result<()> {
        let (w, h) = self.size();
        let (x, y) = (x.min(w.saturating_sub(1)), y.min(h.saturating_sub(1)));
        *self.pointer.lock().unwrap_or_else(|e| e.into_inner()) = (x, y, buttons);
        let wire = if self.info.apple.is_some() {
            apple::swap_buttons(buttons)
        } else {
            buttons
        };
        let mut m = vec![5u8, wire];
        m.extend_from_slice(&x.to_be_bytes());
        m.extend_from_slice(&y.to_be_bytes());
        self.send(&m)
    }

    /// 移动到 (x, y)（保持当前按键状态，拖拽时有用）
    pub fn move_to(&self, x: u16, y: u16) -> Result<()> {
        let b = self.pointer.lock().unwrap_or_else(|e| e.into_inner()).2;
        self.pointer(x, y, b)
    }

    /// 在 (x, y) 点击 `count` 次（1 = 单击，2 = 双击）
    pub fn click(&self, x: u16, y: u16, btn: u8, count: u32) -> Result<()> {
        self.pointer(x, y, 0)?;
        std::thread::sleep(Duration::from_millis(30));
        for i in 0..count.max(1) {
            self.pointer(x, y, btn)?;
            std::thread::sleep(Duration::from_millis(40));
            self.pointer(x, y, 0)?;
            if i + 1 < count {
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        Ok(())
    }

    /// 按住拖到另一点（分 `steps` 段移动，让远端看到连续的拖动）
    pub fn drag(&self, from: (u16, u16), to: (u16, u16), btn: u8, steps: u32) -> Result<()> {
        self.pointer(from.0, from.1, 0)?;
        std::thread::sleep(Duration::from_millis(30));
        self.pointer(from.0, from.1, btn)?;
        let n = steps.max(1);
        for i in 1..=n {
            std::thread::sleep(Duration::from_millis(15));
            let t = i as f64 / n as f64;
            let x = from.0 as f64 + (to.0 as f64 - from.0 as f64) * t;
            let y = from.1 as f64 + (to.1 as f64 - from.1 as f64) * t;
            self.pointer(x.round() as u16, y.round() as u16, btn)?;
        }
        std::thread::sleep(Duration::from_millis(30));
        self.pointer(to.0, to.1, 0)
    }

    /// 滚轮：在 (x, y) 处滚 `notches` 格；`btn` 用 [`button::WHEEL_UP`] 等
    pub fn scroll(&self, x: u16, y: u16, btn: u8, notches: u32) -> Result<()> {
        self.pointer(x, y, 0)?;
        std::thread::sleep(Duration::from_millis(30));
        for _ in 0..notches {
            // 按下与松开之间要有间隔：不留间隔会被 macOS 屏幕共享合并掉，一格都不滚；3ms 真机验证可用
            self.pointer(x, y, btn)?;
            std::thread::sleep(Duration::from_millis(3));
            self.pointer(x, y, 0)?;
            std::thread::sleep(Duration::from_millis(3));
        }
        Ok(())
    }

    /// 能否按点数滚动（苹果扩展且远端接受滚轮事件消息）
    pub fn scrolls_by_points(&self) -> bool {
        self.info.apple.as_ref().is_some_and(|e| e.scrolls())
    }

    /// 在 (x, y) 处按点数滚动：`dx` / `dy` 右 / 下为正（内容往上走 = 看下面的内容）。只有苹果扩展支持
    pub fn scroll_points(&self, x: u16, y: u16, dx: i32, dy: i32) -> Result<()> {
        if !self.scrolls_by_points() {
            bail!("远端不支持按点数滚动（只有 macOS 屏幕共享支持），用滚轮按键");
        }
        self.pointer(x, y, 0)?;
        std::thread::sleep(Duration::from_millis(30));
        let (x, y, _) = *self.pointer.lock().unwrap_or_else(|e| e.into_inner());
        self.send(&apple::scroll_wheel(dx, dy, x, y))
    }

    // ---- 剪贴板 ----

    /// 读远端剪贴板里的文本。
    /// - 苹果扩展：向远端要一次（UTF-8，中文也行）；剪贴板里没有文本（比如只有图片）返回 None
    /// - 标准协议：返回远端最近推过来的（Latin-1），没推过为 None
    pub fn clipboard(&self, timeout: Duration) -> Result<Option<String>> {
        if self.info.apple.is_none() {
            return Ok(self.server_cut_text());
        }
        let id = self
            .fetch_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.send(&apple::fetch(id))?;
        match self.wait_for(timeout, |st| match &st.pasteboard {
            Some((got, r)) if *got == id => Some(r.clone()),
            _ => None,
        })? {
            Some(Ok(text)) => Ok(text),
            Some(Err(e)) => bail!("读远端剪贴板失败：{e}"),
            None => Err(anyhow::Error::new(TimedOut(format!(
                "{} ms 内远端没有回复剪贴板内容",
                timeout.as_millis()
            )))),
        }
    }

    /// 远端剪贴板变化的次数（苹果扩展；远端复制了东西就 +1）
    pub fn clipboard_changes(&self) -> u64 {
        self.shared.lock().pasteboard_changes
    }

    /// 设置远端剪贴板。
    /// - 苹果扩展：UTF-8，任意文字
    /// - 标准协议：只能传 Latin-1，含其他字符时返回 Err
    pub fn set_clipboard(&self, text: &str) -> Result<()> {
        if self.info.apple.is_some() {
            return self.send(&apple::set_pasteboard(text)?);
        }
        if let Some(c) = text.chars().find(|c| *c as u32 > 0xff) {
            bail!("VNC 标准剪贴板只支持 Latin-1 字符，「{c}」发不过去");
        }
        let bytes: Vec<u8> = text.chars().map(|c| c as u32 as u8).collect();
        let mut m = vec![6u8, 0, 0, 0];
        m.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        m.extend(bytes);
        self.send(&m)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // 松开可能还按着的鼠标键，再断开
        let (x, y, b) = *self.pointer.lock().unwrap_or_else(|e| e.into_inner());
        if b != 0 && self.closed().is_none() {
            let _ = self.pointer(x, y, 0);
        }
        if let Ok(w) = self.writer.lock() {
            let _ = w.shutdown(Shutdown::Both);
        }
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

fn update_request(incremental: bool, x: u16, y: u16, w: u16, h: u16) -> Vec<u8> {
    let mut m = vec![3u8, incremental as u8];
    for v in [x, y, w, h] {
        m.extend_from_slice(&v.to_be_bytes());
    }
    m
}

/// 统计字节数的读取器
struct Counting<R> {
    inner: R,
    n: u64,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.n += n as u64;
        Ok(n)
    }
}

/// 读线程：处理服务端消息，每处理完一次画面更新就再要一次增量更新
fn read_loop(
    stream: TcpStream,
    shared: &Shared,
    writer: &Mutex<TcpStream>,
    is_apple: bool,
) -> Result<()> {
    let mut dec = decode::Decoders::default();
    let mut r = Counting {
        inner: std::io::BufReader::with_capacity(1 << 20, stream),
        n: 0,
    };
    let mut last_request = Instant::now();
    loop {
        let t = match read_u8(&mut r) {
            Ok(t) => t,
            Err(e) => {
                let io = e.downcast_ref::<std::io::Error>().map(|e| e.kind());
                if matches!(
                    io,
                    Some(
                        std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    )
                ) {
                    bail!("远端关闭了连接");
                }
                return Err(e);
            }
        };
        match t {
            0 => {
                let before = {
                    let st = shared.lock();
                    (st.width, st.height)
                };
                let changed = read_update(&mut r, shared, &mut dec)?;
                {
                    let mut st = shared.lock();
                    st.seq += 1;
                    if changed {
                        st.last_change = Instant::now();
                        st.pictures += 1;
                    }
                    st.bytes = r.n;
                }
                shared.cv.notify_all();
                // 增量请求：最多每 33ms 一次（约 30 帧），服务端没有变化时会挂起这个请求
                let gap = last_request.elapsed();
                if gap < Duration::from_millis(33) {
                    std::thread::sleep(Duration::from_millis(33) - gap);
                }
                let (w, h) = {
                    let st = shared.lock();
                    (st.width, st.height)
                };
                last_request = Instant::now();
                // 分辨率变了：要一次全量画面
                let incremental = (w, h) == before;
                writer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .write_all(&update_request(incremental, 0, 0, w, h))?;
            }
            1 => {
                // SetColourMapEntries：我们要求了真彩色，不该收到；读掉忽略
                read_n(&mut r, 1)?;
                let _first = read_u16(&mut r)?;
                let n = read_u16(&mut r)?;
                read_n(&mut r, n as usize * 6)?;
            }
            2 => shared.lock().bells += 1,
            3 => {
                read_n(&mut r, 3)?;
                let len = read_i32(&mut r)?;
                // 负数 = 扩展剪贴板（未声明，不该收到）：读掉
                let n = len.unsigned_abs() as usize;
                if n > 64 << 20 {
                    bail!("服务端剪贴板消息过大：{n} 字节");
                }
                let b = read_n(&mut r, n)?;
                if len >= 0 {
                    shared.lock().cut_text = Some(latin1(&b));
                    shared.cv.notify_all();
                }
            }
            t if is_apple && t == apple::MSG_MISC_STATUS => {
                read_n(&mut r, 1)?;
                let n = read_u16(&mut r)? as usize;
                let body = read_n(&mut r, n)?;
                if body.len() >= 4
                    && u16::from_be_bytes([body[2], body[3]]) == apple::STATUS_PASTEBOARD_CHANGED
                {
                    shared.lock().pasteboard_changes += 1;
                    shared.cv.notify_all();
                }
            }
            t if is_apple && t == apple::MSG_PASTEBOARD => {
                let raw: [u8; 15] = read_n(&mut r, 15)?.try_into().expect("15 字节");
                let h = apple::PasteboardHeader::parse(&raw)?;
                let data = read_n(&mut r, h.compressed)?;
                let text = apple::pasteboard_text(&h, &data).map_err(|e| format!("{e:#}"));
                shared.lock().pasteboard = Some((h.id, text));
                shared.cv.notify_all();
            }
            other => bail!("收到不认识的服务端消息类型 {other}（协议不同步）"),
        }
    }
}

/// 一次 FramebufferUpdate；返回画面是否有变化（没有矩形的空更新为 false）
/// 矩形是否在画面内（读数据之前先校验：服务端给的尺寸不可信，不能按它直接分配，65535² 会申请约 17GB）
fn check_rect(shared: &Shared, x: usize, y: usize, w: usize, h: usize) -> Result<()> {
    let (fw, fh) = {
        let st = shared.lock();
        (st.width as usize, st.height as usize)
    };
    if x + w > fw || y + h > fh {
        bail!("服务端发来的矩形超出画面：{x},{y} {w}×{h}（画面 {fw}×{fh}）");
    }
    Ok(())
}

/// 把 w×h×4 字节的 BGRX 拷进帧缓冲（调用前已 check_rect；画面尺寸只会被读线程自己改，仍然有效）
fn blit(shared: &Shared, x: usize, y: usize, w: usize, h: usize, data: &[u8]) {
    let mut st = shared.lock();
    let fw = st.width as usize;
    for row in 0..h {
        let dst = ((y + row) * fw + x) * 4;
        st.pixels[dst..dst + w * 4].copy_from_slice(&data[row * w * 4..(row + 1) * w * 4]);
    }
}

fn read_update<R: Read>(r: &mut R, shared: &Shared, dec: &mut decode::Decoders) -> Result<bool> {
    read_n(r, 1)?;
    let count = read_u16(r)?;
    let mut changed = false;
    let mut i = 0u32;
    while count == 0xffff || i < count as u32 {
        i += 1;
        let x = read_u16(r)? as usize;
        let y = read_u16(r)? as usize;
        let w = read_u16(r)? as usize;
        let h = read_u16(r)? as usize;
        let enc = read_i32(r)?;
        *shared.lock().rects.entry(enc).or_default() += 1;
        match enc {
            ENC_RAW => {
                check_rect(shared, x, y, w, h)?;
                // 读网络时不占锁
                let data = read_n(r, w * h * 4)?;
                blit(shared, x, y, w, h, &data);
                changed = true;
            }
            decode::ENC_ZLIB | decode::ENC_ZRLE => {
                check_rect(shared, x, y, w, h)?;
                let n = decode::check_len(read_u32(r)?)?;
                let data = read_n(r, n)?;
                let px = if enc == decode::ENC_ZLIB {
                    dec.zlib(&data, w, h)?
                } else {
                    dec.zrle(&data, w, h)?
                };
                blit(shared, x, y, w, h, &px);
                changed = true;
            }
            apple::ENC_KEYBOARD_SOURCE => {
                let n = read_u16(r)? as usize;
                let body = read_n(r, n)?;
                if let Ok((src, secure)) = apple::parse_keyboard_source(&body) {
                    let mut st = shared.lock();
                    st.input_source = Some(src);
                    st.secure_input = secure;
                    st.input_source_seq += 1;
                }
            }
            ENC_COPYRECT => {
                let sx = read_u16(r)? as usize;
                let sy = read_u16(r)? as usize;
                let mut st = shared.lock();
                let fw = st.width as usize;
                let fh = st.height as usize;
                if x + w > fw || y + h > fh || sx + w > fw || sy + h > fh {
                    bail!("服务端发来的 CopyRect 超出画面");
                }
                let mut tmp = vec![0u8; w * h * 4];
                for row in 0..h {
                    let src = ((sy + row) * fw + sx) * 4;
                    tmp[row * w * 4..(row + 1) * w * 4]
                        .copy_from_slice(&st.pixels[src..src + w * 4]);
                }
                for row in 0..h {
                    let dst = ((y + row) * fw + x) * 4;
                    st.pixels[dst..dst + w * 4]
                        .copy_from_slice(&tmp[row * w * 4..(row + 1) * w * 4]);
                }
                changed = true;
            }
            ENC_DESKTOPSIZE => {
                let mut st = shared.lock();
                st.width = w as u16;
                st.height = h as u16;
                st.pixels = vec![0u8; w * h * 4];
                changed = true;
                drop(st);
            }
            ENC_LASTRECT => break,
            other => bail!("服务端用了没有声明的编码 {other}（协议不同步）"),
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests;
