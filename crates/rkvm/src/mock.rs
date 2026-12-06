//! 测试用的模拟 VNC 服务端（feature = "mock"）：给依赖 rkvm 的上层（驱动、runner、命令行）做端到端测试。
//!
//! - RFB 3.8，无认证；纯色画面；可同时服务多条连接（runner 每个用例连一次）
//! - 画面编码跟着客户端的 SetEncodings 走：列了 ZRLE / zlib 就用（第一个出现的），否则 Raw
//! - `apple`：按 macOS 屏幕共享的 3.889 扩展应答（扩展 ServerInit、剪贴板、输入法通知、按点数滚动），
//!   ⌃Space 在 `input_sources` 之间切换并通知客户端
//! - 记录收到的键鼠、剪贴板与苹果扩展消息
//! - `react_after`：收到按下的按键后，过这么久推一次画面变化，模拟远端对操作的反应（用来测「等画面稳定」）
use crate::apple;
use flate2::{Compress, Compression, FlushCompress};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 服务端收到的客户端消息
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Key {
        keysym: u32,
        down: bool,
    },
    Pointer {
        x: u16,
        y: u16,
        buttons: u8,
    },
    /// 标准剪贴板（Latin-1）
    Cut(String),
    /// 苹果扩展：其他控制消息的类型（ViewerInfo 0x21 / SetMode 0x0a / AutoPasteboard 0x15 / fetch 0x0b）
    Apple(u8),
    /// 苹果扩展：客户端写入的剪贴板
    Pasteboard(String),
    /// 苹果扩展：按点数滚动（右 / 下为正，已还原成客户端的方向）
    Scroll {
        dx: i32,
        dy: i32,
        x: u16,
        y: u16,
    },
}

#[derive(Debug, Clone)]
pub struct MockConfig {
    pub width: u16,
    pub height: u16,
    /// 画面颜色（RGB）
    pub color: [u8; 3],
    /// 收到按键后多久推一次画面变化（None = 画面永远不变）
    pub react_after: Option<Duration>,
    /// 按 macOS 屏幕共享的 3.889 扩展应答
    pub apple: bool,
    /// 苹果扩展：启用的输入法，第一个是当前的；⌃Space 切到上一个用过的
    pub input_sources: Vec<String>,
    /// 苹果扩展：远端剪贴板的初始内容
    pub pasteboard: String,
    /// 要求 VNC 密码认证（只提供类型 2）；None = 无认证。密码错了回 SecurityResult 失败和原因「认证失败」后关连接
    pub password: Option<String>,
}

impl Default for MockConfig {
    fn default() -> Self {
        MockConfig {
            width: 64,
            height: 48,
            color: [0x80, 0x80, 0x80],
            react_after: None,
            apple: false,
            input_sources: vec![],
            pasteboard: String::new(),
            password: None,
        }
    }
}

/// 一台 macOS 屏幕共享：苹果扩展，当前是拼音输入法，另有 ABC
pub fn mac() -> MockConfig {
    MockConfig {
        apple: true,
        input_sources: vec![
            "com.apple.inputmethod.SCIM.ITABC".into(),
            "com.apple.keylayout.ABC".into(),
        ],
        ..Default::default()
    }
}

pub struct MockServer {
    /// `127.0.0.1:端口`
    pub addr: String,
    events: Arc<Mutex<Vec<(Instant, Event)>>>,
    /// 推送画面变化的时刻
    reactions: Arc<Mutex<Vec<Instant>>>,
    /// 远端（模拟）的当前输入法与剪贴板，所有连接共用
    remote: Arc<Mutex<Remote>>,
    /// 累计 accept 的连接数
    connections: Arc<AtomicUsize>,
}

#[derive(Default)]
struct Remote {
    sources: Vec<String>,
    pasteboard: String,
}

impl MockServer {
    pub fn start(cfg: MockConfig) -> MockServer {
        let l = TcpListener::bind("127.0.0.1:0").expect("绑定本机端口");
        let addr = l.local_addr().expect("本机地址").to_string();
        let events = Arc::new(Mutex::new(vec![]));
        let reactions = Arc::new(Mutex::new(vec![]));
        let remote = Arc::new(Mutex::new(Remote {
            sources: cfg.input_sources.clone(),
            pasteboard: cfg.pasteboard.clone(),
        }));
        let connections = Arc::new(AtomicUsize::new(0));
        let (ev, re, rm) = (events.clone(), reactions.clone(), remote.clone());
        let count = connections.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let (cfg, ev, re, rm) = (cfg.clone(), ev.clone(), re.clone(), rm.clone());
                std::thread::spawn(move || {
                    let _ = serve(s, &cfg, &ev, &re, &rm);
                });
            }
        });
        MockServer {
            addr,
            events,
            reactions,
            remote,
            connections,
        }
    }

    /// 到目前为止 accept 的连接数
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// 到目前为止收到的消息
    pub fn events(&self) -> Vec<Event> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|(_, e)| e.clone())
            .collect()
    }

    /// 按下的按键（keysym，按顺序）
    pub fn keys_down(&self) -> Vec<u32> {
        self.events()
            .into_iter()
            .filter_map(|e| match e {
                Event::Key { keysym, down: true } => Some(keysym),
                _ => None,
            })
            .collect()
    }

    /// 推送画面变化的时刻
    pub fn reactions(&self) -> Vec<Instant> {
        self.reactions.lock().unwrap().clone()
    }

    /// 远端当前输入法
    pub fn input_source(&self) -> Option<String> {
        self.remote.lock().unwrap().sources.first().cloned()
    }

    /// 远端剪贴板
    pub fn pasteboard(&self) -> String {
        self.remote.lock().unwrap().pasteboard.clone()
    }
}

fn read_exact(s: &mut TcpStream, n: usize) -> std::io::Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    s.read_exact(&mut b)?;
    Ok(b)
}

/// 一条连接的发送端：画面编码与压缩流
struct Conn {
    stream: TcpStream,
    encoding: i32,
    zlib: Compress,
    zrle: Compress,
}

fn deflate(z: &mut Compress, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 1024);
    let start = z.total_in();
    loop {
        let done = (z.total_in() - start) as usize;
        z.compress_vec(&data[done..], &mut out, FlushCompress::Sync)
            .expect("压缩");
        if (z.total_in() - start) as usize == data.len() && out.len() < out.capacity() {
            return out;
        }
        out.reserve(64 << 10);
    }
}

impl Conn {
    /// 一个纯色矩形的画面更新，按协商的编码
    fn update(&mut self, x: u16, y: u16, w: u16, h: u16, rgb: [u8; 3]) -> std::io::Result<()> {
        let mut b = vec![0u8, 0];
        b.extend(1u16.to_be_bytes());
        for v in [x, y, w, h] {
            b.extend(v.to_be_bytes());
        }
        b.extend(self.encoding.to_be_bytes());
        let px = [rgb[2], rgb[1], rgb[0], 0];
        match self.encoding {
            6 => {
                let raw: Vec<u8> = (0..w as usize * h as usize).flat_map(|_| px).collect();
                let data = deflate(&mut self.zlib, &raw);
                b.extend((data.len() as u32).to_be_bytes());
                b.extend(data);
            }
            16 => {
                // 每个 64×64 分块：纯色（子编码 1）
                let tiles = (w as usize).div_ceil(64) * (h as usize).div_ceil(64);
                let mut raw = vec![];
                for _ in 0..tiles {
                    raw.push(1);
                    raw.extend(&px[..3]);
                }
                let data = deflate(&mut self.zrle, &raw);
                b.extend((data.len() as u32).to_be_bytes());
                b.extend(data);
            }
            _ => {
                for _ in 0..(w as usize * h as usize) {
                    b.extend(px);
                }
            }
        }
        self.stream.write_all(&b)
    }

    /// 输入法元数据矩形（一个只有它的画面更新）
    fn input_source(&mut self, src: &str) -> std::io::Result<()> {
        let mut b = vec![0u8, 0];
        b.extend(1u16.to_be_bytes());
        b.extend([0u8; 8]);
        b.extend(apple::ENC_KEYBOARD_SOURCE.to_be_bytes());
        b.extend(((src.len() + 8) as u16).to_be_bytes());
        b.extend(1u16.to_be_bytes());
        b.extend(0u32.to_be_bytes());
        b.extend((src.len() as u16).to_be_bytes());
        b.extend(src.as_bytes());
        self.stream.write_all(&b)
    }
}

fn io_err(e: anyhow::Error) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

fn serve(
    mut s: TcpStream,
    cfg: &MockConfig,
    events: &Mutex<Vec<(Instant, Event)>>,
    reactions: &Arc<Mutex<Vec<Instant>>>,
    remote: &Mutex<Remote>,
) -> std::io::Result<()> {
    s.write_all(if cfg.apple {
        b"RFB 003.889\n"
    } else {
        b"RFB 003.008\n"
    })?;
    read_exact(&mut s, 12)?;
    match &cfg.password {
        None => {
            s.write_all(&[1, 1])?;
            read_exact(&mut s, 1)?;
        }
        Some(pw) => {
            // 只提供 VNC 密码认证：固定挑战，校验 DES 应答
            s.write_all(&[1, 2])?;
            read_exact(&mut s, 1)?;
            let challenge: [u8; 16] = *b"mock-challenge!!";
            s.write_all(&challenge)?;
            let got = read_exact(&mut s, 16)?;
            if got != crate::auth::vnc_response(pw, &challenge) {
                s.write_all(&1u32.to_be_bytes())?;
                // 3.889（苹果）失败时只有结果字，没有原因文字
                if !cfg.apple {
                    let reason = "认证失败";
                    s.write_all(&(reason.len() as u32).to_be_bytes())?;
                    s.write_all(reason.as_bytes())?;
                }
                return Ok(());
            }
        }
    }
    s.write_all(&0u32.to_be_bytes())?;
    let init = read_exact(&mut s, 1)?[0];
    let mut name = vec![];
    if cfg.apple && init & 0x80 != 0 {
        // 扩展 ServerInit：u16 0、u32 标志（有控制权限）、16 字节命令位图（接受 0x17 滚轮事件）
        name.extend(0u16.to_be_bytes());
        name.extend(0x12u32.to_be_bytes());
        let mut cmds = [0u8; 16];
        cmds[2] |= 0x01; // 0x17：第 2 字节最低位
        name.extend(cmds);
    }
    name.extend(b"mock");
    let mut si = vec![];
    si.extend(cfg.width.to_be_bytes());
    si.extend(cfg.height.to_be_bytes());
    si.extend([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    si.extend((name.len() as u32).to_be_bytes());
    si.extend(name);
    s.write_all(&si)?;
    let conn = Arc::new(Mutex::new(Conn {
        stream: s.try_clone()?,
        encoding: 0,
        zlib: Compress::new(Compression::default(), true),
        zrle: Compress::new(Compression::default(), true),
    }));
    let mut sent_first = false;
    let mut wants_source = false;
    let mut ctrl = false;
    loop {
        let t = read_exact(&mut s, 1)?[0];
        let ev = match t {
            0 => {
                read_exact(&mut s, 19)?;
                continue;
            }
            2 => {
                let h = read_exact(&mut s, 3)?;
                let n = u16::from_be_bytes([h[1], h[2]]) as usize;
                let list: Vec<i32> = read_exact(&mut s, n * 4)?
                    .chunks(4)
                    .map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
                conn.lock().unwrap().encoding = list
                    .iter()
                    .copied()
                    .find(|e| *e == 6 || *e == 16)
                    .unwrap_or(0);
                wants_source = cfg.apple && list.contains(&apple::ENC_KEYBOARD_SOURCE);
                continue;
            }
            3 => {
                let b = read_exact(&mut s, 9)?;
                // 全量请求回整屏（苹果扩展：先发一个只有输入法的更新，和真机一样）；增量请求挂起（画面没变）
                if b[0] == 0 || !sent_first {
                    let mut c = conn.lock().unwrap();
                    if !sent_first && wants_source {
                        let src = remote.lock().unwrap().sources.first().cloned();
                        if let Some(src) = src {
                            c.input_source(&src)?;
                        }
                    }
                    sent_first = true;
                    c.update(0, 0, cfg.width, cfg.height, cfg.color)?;
                }
                continue;
            }
            4 => {
                let b = read_exact(&mut s, 7)?;
                let (keysym, down) = (u32::from_be_bytes([b[3], b[4], b[5], b[6]]), b[0] == 1);
                if keysym == crate::keysym::CONTROL_L {
                    ctrl = down;
                }
                // ⌃Space：切到上一个用过的输入法，通知客户端
                if cfg.apple && ctrl && down && keysym == 0x20 {
                    let src = {
                        let mut r = remote.lock().unwrap();
                        if r.sources.len() >= 2 {
                            r.sources.swap(0, 1);
                        }
                        r.sources.first().cloned()
                    };
                    if let (Some(src), true) = (src, wants_source) {
                        conn.lock().unwrap().input_source(&src)?;
                    }
                }
                Event::Key { keysym, down }
            }
            5 => {
                let b = read_exact(&mut s, 5)?;
                Event::Pointer {
                    x: u16::from_be_bytes([b[1], b[2]]),
                    y: u16::from_be_bytes([b[3], b[4]]),
                    buttons: b[0],
                }
            }
            6 => {
                let h = read_exact(&mut s, 7)?;
                let n = u32::from_be_bytes([h[3], h[4], h[5], h[6]]) as usize;
                Event::Cut(
                    read_exact(&mut s, n)?
                        .into_iter()
                        .map(|c| c as char)
                        .collect(),
                )
            }
            0x21 if cfg.apple => {
                read_exact(&mut s, 65)?;
                Event::Apple(0x21)
            }
            0x0a if cfg.apple => {
                read_exact(&mut s, 3)?;
                Event::Apple(0x0a)
            }
            0x15 if cfg.apple => {
                read_exact(&mut s, 7)?;
                Event::Apple(0x15)
            }
            0x0b if cfg.apple => {
                let b = read_exact(&mut s, 7)?;
                // 回复剪贴板：与客户端写入同一种格式，带回请求号
                let text = remote.lock().unwrap().pasteboard.clone();
                let mut m = apple::set_pasteboard(&text).map_err(io_err)?;
                m[4..8].copy_from_slice(&b[3..7]);
                conn.lock().unwrap().stream.write_all(&m)?;
                Event::Apple(0x0b)
            }
            0x1f if cfg.apple => {
                let h: [u8; 15] = read_exact(&mut s, 15)?.try_into().expect("15 字节");
                let h = apple::PasteboardHeader::parse(&h).map_err(io_err)?;
                let data = read_exact(&mut s, h.compressed)?;
                let text = apple::pasteboard_text(&h, &data)
                    .map_err(io_err)?
                    .unwrap_or_default();
                remote.lock().unwrap().pasteboard = text.clone();
                Event::Pasteboard(text)
            }
            0x17 if cfg.apple => {
                // 类型字节之后：标志 1、长度 2、版本 2、种类 2、行 6、定点 12，点数从下标 25 起；位置在最后 4 字节
                let b = read_exact(&mut s, 57)?;
                let i32_at =
                    |at: usize| i32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
                Event::Scroll {
                    dx: -i32_at(25),
                    dy: -i32_at(29),
                    x: u16::from_be_bytes([b[53], b[54]]),
                    y: u16::from_be_bytes([b[55], b[56]]),
                }
            }
            _ => return Ok(()),
        };
        let react = matches!(ev, Event::Key { down: true, .. });
        events.lock().unwrap().push((Instant::now(), ev));
        if let (true, Some(after)) = (react, cfg.react_after) {
            // 模拟远端的反应：过一会儿左上角 1×1 变色
            let (c, re) = (conn.clone(), reactions.clone());
            std::thread::spawn(move || {
                std::thread::sleep(after);
                if c.lock().unwrap().update(0, 0, 1, 1, [0xff, 0, 0]).is_ok() {
                    re.lock().unwrap().push(Instant::now());
                }
            });
        }
    }
}
