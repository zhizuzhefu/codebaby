//! 测试用的模拟 VNC 服务端（feature = "mock"）：给依赖 rkvm 的上层（驱动、runner、命令行）做端到端测试。
//!
//! - RFB 3.8，无认证；纯色画面；可同时服务多条连接（runner 每个用例连一次）
//! - 记录收到的键鼠与剪贴板消息
//! - `react_after`：收到按下的按键后，过这么久推一次画面变化，模拟远端对操作的反应（用来测「等画面稳定」）
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 服务端收到的客户端消息
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Key { keysym: u32, down: bool },
    Pointer { x: u16, y: u16, buttons: u8 },
    Cut(String),
}

#[derive(Debug, Clone)]
pub struct MockConfig {
    pub width: u16,
    pub height: u16,
    /// 画面颜色（RGB）
    pub color: [u8; 3],
    /// 收到按键后多久推一次画面变化（None = 画面永远不变）
    pub react_after: Option<Duration>,
}

impl Default for MockConfig {
    fn default() -> Self {
        MockConfig {
            width: 64,
            height: 48,
            color: [0x80, 0x80, 0x80],
            react_after: None,
        }
    }
}

pub struct MockServer {
    /// `127.0.0.1:端口`
    pub addr: String,
    events: Arc<Mutex<Vec<(Instant, Event)>>>,
    /// 推送画面变化的时刻
    reactions: Arc<Mutex<Vec<Instant>>>,
}

impl MockServer {
    pub fn start(cfg: MockConfig) -> MockServer {
        let l = TcpListener::bind("127.0.0.1:0").expect("绑定本机端口");
        let addr = l.local_addr().expect("本机地址").to_string();
        let events = Arc::new(Mutex::new(vec![]));
        let reactions = Arc::new(Mutex::new(vec![]));
        let (ev, re) = (events.clone(), reactions.clone());
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let (cfg, ev, re) = (cfg.clone(), ev.clone(), re.clone());
                std::thread::spawn(move || {
                    let _ = serve(s, &cfg, &ev, &re);
                });
            }
        });
        MockServer {
            addr,
            events,
            reactions,
        }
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
}

fn read_exact(s: &mut TcpStream, n: usize) -> std::io::Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    s.read_exact(&mut b)?;
    Ok(b)
}

/// 一个纯色 Raw 矩形的画面更新
fn update(x: u16, y: u16, w: u16, h: u16, rgb: [u8; 3]) -> Vec<u8> {
    let mut b = vec![0u8, 0];
    b.extend(1u16.to_be_bytes());
    for v in [x, y, w, h] {
        b.extend(v.to_be_bytes());
    }
    b.extend(0i32.to_be_bytes());
    for _ in 0..(w as usize * h as usize) {
        b.extend([rgb[2], rgb[1], rgb[0], 0]);
    }
    b
}

fn serve(
    mut s: TcpStream,
    cfg: &MockConfig,
    events: &Mutex<Vec<(Instant, Event)>>,
    reactions: &Arc<Mutex<Vec<Instant>>>,
) -> std::io::Result<()> {
    s.write_all(b"RFB 003.008\n")?;
    read_exact(&mut s, 12)?;
    s.write_all(&[1, 1])?;
    read_exact(&mut s, 1)?;
    s.write_all(&0u32.to_be_bytes())?;
    read_exact(&mut s, 1)?;
    let mut si = vec![];
    si.extend(cfg.width.to_be_bytes());
    si.extend(cfg.height.to_be_bytes());
    si.extend([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    si.extend(4u32.to_be_bytes());
    si.extend(b"mock");
    s.write_all(&si)?;
    let writer = Arc::new(Mutex::new(s.try_clone()?));
    let mut sent_first = false;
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
                read_exact(&mut s, n * 4)?;
                continue;
            }
            3 => {
                let b = read_exact(&mut s, 9)?;
                // 全量请求回整屏；增量请求挂起（画面没变）
                if b[0] == 0 || !sent_first {
                    sent_first = true;
                    writer
                        .lock()
                        .unwrap()
                        .write_all(&update(0, 0, cfg.width, cfg.height, cfg.color))?;
                }
                continue;
            }
            4 => {
                let b = read_exact(&mut s, 7)?;
                Event::Key {
                    keysym: u32::from_be_bytes([b[3], b[4], b[5], b[6]]),
                    down: b[0] == 1,
                }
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
            _ => return Ok(()),
        };
        let react = matches!(ev, Event::Key { down: true, .. });
        events.lock().unwrap().push((Instant::now(), ev));
        if let (true, Some(after)) = (react, cfg.react_after) {
            // 模拟远端的反应：过一会儿左上角 1×1 变色
            let (w, re) = (writer.clone(), reactions.clone());
            std::thread::spawn(move || {
                std::thread::sleep(after);
                if w.lock()
                    .unwrap()
                    .write_all(&update(0, 0, 1, 1, [0xff, 0, 0]))
                    .is_ok()
                {
                    re.lock().unwrap().push(Instant::now());
                }
            });
        }
    }
}
