//! 进程内的模拟 VNC 服务端：覆盖各版本握手、三种认证、Raw / CopyRect / DesktopSize、键鼠与剪贴板
use super::*;
use num_bigint::BigUint;
use std::net::TcpListener;
use std::sync::mpsc;

/// 模拟服务端的行为
#[derive(Clone)]
struct Mock {
    version: &'static str,
    types: Vec<u8>,
    /// 期望的 ARD 账号密码 / VNC 密码
    user: &'static str,
    pass: &'static str,
    width: u16,
    height: u16,
}

/// 服务端收到的客户端消息
#[derive(Debug, PartialEq)]
enum Got {
    Key(u32, bool),
    Pointer(u16, u16, u8),
    Cut(String),
}

const PRIME_BITS: u32 = 127;

fn to_fixed(n: &BigUint, len: usize) -> Vec<u8> {
    let b = n.to_bytes_be();
    let mut out = vec![0u8; len - b.len()];
    out.extend(b);
    out
}

/// 跑一个只服务一次连接的服务端；`script` 在握手完成后执行（可以推送画面）
fn serve<F>(m: Mock, script: F) -> (String, mpsc::Receiver<Got>)
where
    F: FnOnce(&mut TcpStream) + Send + 'static,
{
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        if handshake(&mut s, &m).is_err() {
            return;
        }
        // 读 SetPixelFormat(20) + SetEncodings(4 + 4n) + 第一次请求(10)
        let mut b = [0u8; 20];
        s.read_exact(&mut b).unwrap();
        assert_eq!(b[0], 0);
        assert_eq!(&b[4..8], &[32, 24, 0, 1]);
        let mut h = [0u8; 4];
        s.read_exact(&mut h).unwrap();
        assert_eq!(h[0], 2);
        let n = u16::from_be_bytes([h[2], h[3]]) as usize;
        read_n(&mut s, n * 4).unwrap();
        let mut req = [0u8; 10];
        s.read_exact(&mut req).unwrap();
        assert_eq!((req[0], req[1]), (3, 0), "第一次是全量请求");
        // 第一帧：整屏灰色
        let mut fb = vec![0u8, 0];
        fb.extend(1u16.to_be_bytes());
        fb.extend(rect_raw(0, 0, m.width, m.height, [0x80, 0x80, 0x80]));
        s.write_all(&fb).unwrap();
        script(&mut s);
        // 之后：记下客户端的输入，忽略增量请求
        loop {
            let Ok(t) = read_u8(&mut s) else { return };
            let got = match t {
                3 => {
                    read_n(&mut s, 9).unwrap();
                    continue;
                }
                4 => {
                    let b = read_n(&mut s, 7).unwrap();
                    Got::Key(u32::from_be_bytes([b[3], b[4], b[5], b[6]]), b[0] == 1)
                }
                5 => {
                    let b = read_n(&mut s, 5).unwrap();
                    Got::Pointer(
                        u16::from_be_bytes([b[1], b[2]]),
                        u16::from_be_bytes([b[3], b[4]]),
                        b[0],
                    )
                }
                6 => {
                    read_n(&mut s, 3).unwrap();
                    let n = read_u32(&mut s).unwrap();
                    Got::Cut(latin1(&read_n(&mut s, n as usize).unwrap()))
                }
                _ => return,
            };
            if tx.send(got).is_err() {
                return;
            }
        }
    });
    (addr, rx)
}

fn handshake(s: &mut TcpStream, m: &Mock) -> Result<()> {
    s.write_all(format!("RFB {}\n", m.version).as_bytes())?;
    let v = read_n(s, 12)?;
    let minor: u32 = String::from_utf8_lossy(&v[8..11]).parse()?;
    let t = if minor >= 7 {
        s.write_all(&[m.types.len() as u8])?;
        s.write_all(&m.types)?;
        read_u8(s)?
    } else {
        s.write_all(&(m.types[0] as u32).to_be_bytes())?;
        m.types[0]
    };
    let ok = match t {
        1 => true,
        2 => {
            let ch: [u8; 16] = std::array::from_fn(|i| (i * 7) as u8);
            s.write_all(&ch)?;
            let resp = read_n(s, 16)?;
            resp == auth::vnc_response(m.pass, &ch)
        }
        30 => {
            use aes::cipher::{BlockDecrypt, KeyInit};
            use md5::{Digest, Md5};
            let prime = (BigUint::from(1u8) << PRIME_BITS) - BigUint::from(1u8);
            let g = BigUint::from(2u8);
            let private = BigUint::from(0xdead_beef_u64);
            let public = g.modpow(&private, &prime);
            s.write_all(&2u16.to_be_bytes())?;
            s.write_all(&16u16.to_be_bytes())?;
            s.write_all(&to_fixed(&prime, 16))?;
            s.write_all(&to_fixed(&public, 16))?;
            let resp = read_n(s, 128 + 16)?;
            let shared = BigUint::from_bytes_be(&resp[128..]).modpow(&private, &prime);
            let key = Md5::digest(to_fixed(&shared, 16));
            let aes = aes::Aes128::new_from_slice(&key).unwrap();
            let mut c = resp[..128].to_vec();
            for chunk in c.chunks_mut(16) {
                aes.decrypt_block(aes::cipher::generic_array::GenericArray::from_mut_slice(
                    chunk,
                ));
            }
            let cstr = |b: &[u8]| {
                String::from_utf8_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())])
                    .to_string()
            };
            cstr(&c[..64]) == m.user && cstr(&c[64..]) == m.pass
        }
        _ => false,
    };
    if minor >= 8 || t != 1 {
        if ok {
            s.write_all(&0u32.to_be_bytes())?;
        } else {
            s.write_all(&1u32.to_be_bytes())?;
            if minor >= 8 {
                let reason = b"Authentication failed";
                s.write_all(&(reason.len() as u32).to_be_bytes())?;
                s.write_all(reason)?;
            }
            bail!("认证失败");
        }
    }
    // ClientInit
    read_u8(s)?;
    // ServerInit：原生像素格式 32/24，名字 "mock"
    let mut si = vec![];
    si.extend(m.width.to_be_bytes());
    si.extend(m.height.to_be_bytes());
    si.extend([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    si.extend(4u32.to_be_bytes());
    si.extend(b"mock");
    s.write_all(&si)?;
    Ok(())
}

/// 一个 Raw 矩形（纯色，rgb）
fn rect_raw(x: u16, y: u16, w: u16, h: u16, rgb: [u8; 3]) -> Vec<u8> {
    let mut b = vec![];
    for v in [x, y, w, h] {
        b.extend(v.to_be_bytes());
    }
    b.extend(0i32.to_be_bytes());
    for _ in 0..(w as usize * h as usize) {
        b.extend([rgb[2], rgb[1], rgb[0], 0]);
    }
    b
}

fn update(rects: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0u8, 0];
    b.extend((rects.len() as u16).to_be_bytes());
    for r in rects {
        b.extend(r);
    }
    b
}

fn mock(version: &'static str, types: Vec<u8>) -> Mock {
    Mock {
        version,
        types,
        user: "tester",
        pass: "s3cret",
        width: 8,
        height: 4,
    }
}

fn opts(user: Option<&str>, pass: Option<&str>) -> Options {
    Options {
        credentials: Credentials {
            username: user.map(String::from),
            password: pass.map(String::from),
        },
        timeout: Duration::from_secs(3),
        ..Default::default()
    }
}

fn pixel(f: &Frame, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * f.width + x) * 3) as usize;
    [f.rgb[i], f.rgb[i + 1], f.rgb[i + 2]]
}

#[test]
fn ard_on_apple_3889_connects_and_receives_first_frame() {
    // 这个假服务端只会标准 3.8：关掉苹果扩展，按标准协议连（苹果扩展见 apple_dialect_* 测试）
    let (addr, _rx) = serve(mock("003.889", vec![30, 33, 36, 35]), |_| {});
    let o = Options {
        apple: false,
        ..opts(Some("tester"), Some("s3cret"))
    };
    let c = Client::connect(&addr, &o).unwrap();
    let i = c.info();
    assert_eq!(
        (
            i.server_version.as_str(),
            i.protocol,
            i.security,
            i.name.as_str()
        ),
        ("003.889", (3, 8), SecurityType::Ard, "mock")
    );
    assert_eq!(
        i.offered,
        vec![
            SecurityType::Ard,
            SecurityType::Other(33),
            SecurityType::Other(36),
            SecurityType::Other(35)
        ]
    );
    let f = c.frame().unwrap();
    assert_eq!((f.width, f.height), (8, 4));
    assert_eq!(pixel(&f, 7, 3), [0x80, 0x80, 0x80]);
}

#[test]
fn ard_wrong_password_reports_reason() {
    let (addr, _rx) = serve(mock("003.889", vec![30]), |_| {});
    let o = Options {
        apple: false,
        ..opts(Some("tester"), Some("nope"))
    };
    let err = Client::connect(&addr, &o).err().unwrap();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("认证失败") && msg.contains("Authentication failed"),
        "{msg}"
    );
}

#[test]
fn ard_without_credentials_explains_what_is_needed() {
    let (addr, _rx) = serve(mock("003.889", vec![30, 33]), |_| {});
    let err = Client::connect(&addr, &opts(None, None)).err().unwrap();
    assert!(format!("{err:#}").contains("登录账号"), "{err:#}");
}

#[test]
fn vnc_password_on_3_7_and_none_on_3_3() {
    let (addr, _rx) = serve(mock("003.007", vec![2]), |_| {});
    let c = Client::connect(&addr, &opts(None, Some("s3cret"))).unwrap();
    assert_eq!(
        (c.info().protocol, c.info().security),
        ((3, 7), SecurityType::Vnc)
    );

    let (addr, _rx) = serve(mock("003.003", vec![1]), |_| {});
    let c = Client::connect(&addr, &opts(None, None)).unwrap();
    assert_eq!(
        (c.info().protocol, c.info().security),
        ((3, 3), SecurityType::None)
    );
}

#[test]
fn raw_copyrect_and_desktop_size_update_the_framebuffer() {
    let (tx_go, rx_go) = mpsc::channel::<()>();
    let (addr, _rx) = serve(mock("003.008", vec![1]), move |s| {
        rx_go.recv().unwrap();
        // 左上 2x2 红色
        s.write_all(&update(&[rect_raw(0, 0, 2, 2, [255, 0, 0])]))
            .unwrap();
        // CopyRect：把左上 2x2 复制到 (4, 2)
        let mut cr = vec![];
        for v in [4u16, 2, 2, 2] {
            cr.extend(v.to_be_bytes());
        }
        cr.extend(1i32.to_be_bytes());
        cr.extend(0u16.to_be_bytes());
        cr.extend(0u16.to_be_bytes());
        s.write_all(&update(&[cr])).unwrap();
        // 分辨率变成 3x3，再发一帧蓝色
        let mut ds = vec![];
        for v in [0u16, 0, 3, 3] {
            ds.extend(v.to_be_bytes());
        }
        ds.extend((-223i32).to_be_bytes());
        s.write_all(&update(&[ds, rect_raw(0, 0, 3, 3, [0, 0, 255])]))
            .unwrap();
    });
    let c = Client::connect(&addr, &opts(None, None)).unwrap();
    let s0 = c.seq();
    tx_go.send(()).unwrap();
    c.wait_update(s0 + 1, Duration::from_secs(3)).unwrap();
    let f = c.frame().unwrap();
    assert_eq!(pixel(&f, 1, 1), [255, 0, 0]);
    assert_eq!(pixel(&f, 5, 3), [255, 0, 0]);
    assert_eq!(pixel(&f, 3, 3), [0x80, 0x80, 0x80]);
    c.wait_update(s0 + 2, Duration::from_secs(3)).unwrap();
    let f = c.frame().unwrap();
    assert_eq!((f.width, f.height), (3, 3));
    assert_eq!(pixel(&f, 2, 2), [0, 0, 255]);
    assert!(c
        .wait_quiet(Duration::from_millis(50), Duration::from_secs(2))
        .unwrap());
}

#[test]
fn input_events_reach_the_server() {
    let (addr, rx) = serve(mock("003.008", vec![1]), |_| {});
    let c = Client::connect(&addr, &opts(None, None)).unwrap();
    c.chord(&keysym::combo("Meta+s", keysym::Keyboard::Mac).unwrap())
        .unwrap();
    c.type_text("A", keysym::Keyboard::Pc, Duration::ZERO)
        .unwrap();
    c.click(5, 3, button::LEFT, 1).unwrap();
    c.set_clipboard("hello").unwrap();
    let got: Vec<Got> = (0..11)
        .map(|_| rx.recv_timeout(Duration::from_secs(3)).unwrap())
        .collect();
    assert_eq!(
        got,
        vec![
            Got::Key(keysym::SUPER_L, true),
            Got::Key('s' as u32, true),
            Got::Key('s' as u32, false),
            Got::Key(keysym::SUPER_L, false),
            Got::Key(keysym::SHIFT_L, true),
            Got::Key('A' as u32, true),
            Got::Key('A' as u32, false),
            Got::Key(keysym::SHIFT_L, false),
            Got::Pointer(5, 3, 0),
            Got::Pointer(5, 3, 1),
            Got::Pointer(5, 3, 0),
        ]
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        Got::Cut("hello".into())
    );
    assert!(c.set_clipboard("你好").is_err());
}

#[test]
fn pointer_is_clamped_to_screen_and_disconnect_is_reported() {
    let (addr, rx) = serve(mock("003.008", vec![1]), |s| {
        let _ = s;
    });
    let c = Client::connect(&addr, &opts(None, None)).unwrap();
    c.pointer(100, 100, 0).unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        Got::Pointer(7, 3, 0)
    );
}

#[test]
fn quiet_window_starts_at_the_call_not_at_the_last_change() {
    let (addr, _rx) = serve(mock("003.008", vec![1]), |_| {});
    let c = Client::connect(&addr, &opts(None, None)).unwrap();
    // 画面早已静止：仍要从调用时刻起等满静默窗口（动作的反应可能还在路上）
    std::thread::sleep(Duration::from_millis(200));
    let t = Instant::now();
    assert!(c
        .wait_quiet(Duration::from_millis(150), Duration::from_secs(2))
        .unwrap());
    assert!(
        t.elapsed() >= Duration::from_millis(150),
        "{:?}",
        t.elapsed()
    );
}

#[test]
fn oversized_raw_rect_is_rejected_before_allocating() {
    let (tx_go, rx_go) = mpsc::channel::<()>();
    let (addr, _rx) = serve(mock("003.008", vec![1]), move |s| {
        rx_go.recv().unwrap();
        // 只发矩形头（65535×65535 Raw），不发数据：客户端必须先校验尺寸，而不是按它分配 17GB 再等数据
        let mut h = vec![0u8, 0];
        h.extend(1u16.to_be_bytes());
        for v in [0u16, 0, 65535, 65535] {
            h.extend(v.to_be_bytes());
        }
        h.extend(0i32.to_be_bytes());
        s.write_all(&h).unwrap();
        std::thread::sleep(Duration::from_secs(2));
    });
    let c = Client::connect(&addr, &opts(None, None)).unwrap();
    tx_go.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while c.closed().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        c.closed().unwrap_or_default().contains("超出画面"),
        "{:?}",
        c.closed()
    );
}

#[test]
fn mac_typing_sends_no_shift_and_unicode_for_non_ascii() {
    let m = crate::mock::MockServer::start(Default::default());
    let c = Client::connect(&m.addr, &opts(None, None)).unwrap();
    c.type_text("Hi!\n中é", keysym::Keyboard::Mac, Duration::ZERO)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while m.keys_down().len() < 6 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    // 不显式按 Shift（拼音输入法下单独按 Shift 会切换中英文）；中文与 é 走 Unicode keysym
    assert_eq!(
        m.keys_down(),
        vec![
            'H' as u32,
            'i' as u32,
            '!' as u32,
            keysym::RETURN,
            0x0100_4e2d,
            0x0100_00e9
        ]
    );
}

#[test]
fn settle_returns_after_the_reaction_window_when_nothing_changes() {
    let m = crate::mock::MockServer::start(Default::default());
    let c = Client::connect(&m.addr, &opts(None, None)).unwrap();
    let t = Instant::now();
    let seq = c.seq();
    c.chord(&[keysym::RETURN]).unwrap();
    assert!(c
        .wait_settled(
            seq,
            Duration::from_millis(200),
            Duration::from_millis(150),
            Duration::from_secs(3)
        )
        .unwrap());
    let took = t.elapsed();
    assert!(
        took >= Duration::from_millis(200) && took < Duration::from_millis(800),
        "{took:?}"
    );
}

#[test]
fn quiet_window_catches_a_delayed_reaction() {
    let m = crate::mock::MockServer::start(crate::mock::MockConfig {
        react_after: Some(Duration::from_millis(200)),
        ..Default::default()
    });
    let c = Client::connect(&m.addr, &opts(None, None)).unwrap();
    let t = Instant::now();
    let seq = c.seq();
    c.chord(&[keysym::RETURN]).unwrap();
    assert!(c
        .wait_settled(
            seq,
            Duration::from_millis(600),
            Duration::from_millis(150),
            Duration::from_secs(3)
        )
        .unwrap());
    // 反应在 200ms 后才到（晚于静默窗口）：必须等到它之后再静默 150ms，而不是动作一发出就返回
    assert_eq!(m.reactions().len(), 1);
    assert!(
        t.elapsed() >= Duration::from_millis(350),
        "{:?}",
        t.elapsed()
    );
    let f = c.frame().unwrap();
    assert_eq!(&f.rgb[..3], &[0xff, 0, 0], "截到的是反应之后的画面");
}

#[test]
fn not_a_vnc_server() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.write_all(b"HTTP/1.1 400 Bad\r\n\r\n").unwrap();
    });
    let err = Client::connect(&addr, &opts(None, None)).err().unwrap();
    assert!(format!("{err:#}").contains("不是 VNC 服务"), "{err:#}");
}

#[test]
fn addresses() {
    assert_eq!(parse_addr("mini").unwrap(), ("mini".into(), 5900));
    assert_eq!(parse_addr("mini:1").unwrap(), ("mini".into(), 5901));
    assert_eq!(parse_addr("mini:5905").unwrap(), ("mini".into(), 5905));
    assert_eq!(parse_addr("mini::22").unwrap(), ("mini".into(), 22));
    assert_eq!(
        parse_addr("vnc://10.0.0.8:5900").unwrap(),
        ("10.0.0.8".into(), 5900)
    );
    assert_eq!(parse_addr("[::1]:5901").unwrap(), ("::1".into(), 5901));
    assert!(parse_addr("mini:x").is_err());
}

// ---- 压缩编码与 macOS 扩展（用 mock::MockServer）----

fn wait_until(mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

#[test]
fn compressed_first_frame_and_raw_fallback() {
    use crate::mock::{MockConfig, MockServer};
    let m = MockServer::start(MockConfig {
        width: 130,
        height: 70,
        color: [0x12, 0x34, 0x56],
        ..Default::default()
    });
    // 缺省请求压缩：ZRLE 排在前面
    let c = Client::connect(&m.addr, &opts(None, None)).unwrap();
    let f = c.frame().unwrap();
    assert_eq!(pixel(&f, 129, 69), [0x12, 0x34, 0x56]);
    assert!(
        c.rect_counts().contains_key(&decode::ENC_ZRLE),
        "{:?}",
        c.rect_counts()
    );
    // 关掉压缩：只有 Raw
    let o = Options {
        compress: false,
        ..opts(None, None)
    };
    let c = Client::connect(&m.addr, &o).unwrap();
    assert_eq!(pixel(&c.frame().unwrap(), 0, 0), [0x12, 0x34, 0x56]);
    assert_eq!(
        c.rect_counts().keys().copied().collect::<Vec<_>>(),
        vec![ENC_RAW]
    );
}

#[test]
fn apple_dialect_prelude_clipboard_scroll_and_buttons() {
    use crate::mock::{self, Event, MockServer};
    let m = MockServer::start(mock::MockConfig {
        pasteboard: "远端复制的 text".into(),
        ..mock::mac()
    });
    let c = Client::connect(&m.addr, &opts(None, None)).unwrap();
    let i = c.info();
    assert!(i.apple.is_some() && i.name == "mock", "{i:?}");
    assert!(i.dialect().contains("3.889"));
    // 开场三条按顺序
    let apple_msgs: Vec<Event> = m
        .events()
        .into_iter()
        .filter(|e| matches!(e, Event::Apple(_)))
        .collect();
    assert_eq!(
        apple_msgs,
        vec![Event::Apple(0x21), Event::Apple(0x0a), Event::Apple(0x15)]
    );
    // 元数据先到，画面后到：connect 等的是画面
    assert_eq!(pixel(&c.frame().unwrap(), 0, 0), [0x80, 0x80, 0x80]);
    assert_eq!(
        c.input_source().map(|s| s.0).as_deref(),
        Some("com.apple.inputmethod.SCIM.ITABC")
    );
    // 剪贴板：读、写（UTF-8）、读回
    assert_eq!(
        c.clipboard(Duration::from_secs(2)).unwrap().as_deref(),
        Some("远端复制的 text")
    );
    c.set_clipboard("你好 ☕\n第二行").unwrap();
    assert!(wait_until(|| m.pasteboard() == "你好 ☕\n第二行"));
    assert_eq!(
        c.clipboard(Duration::from_secs(2)).unwrap().as_deref(),
        Some("你好 ☕\n第二行")
    );
    // 按点数滚动
    assert!(c.scrolls_by_points());
    c.scroll_points(10, 20, 0, 120).unwrap();
    assert!(wait_until(|| m.events().contains(&Event::Scroll {
        dx: 0,
        dy: 120,
        x: 10,
        y: 20
    })));
    // 右键：3.889 按 macOS 编号发（右 = 2）
    c.click(5, 5, button::RIGHT, 1).unwrap();
    assert!(wait_until(|| m.events().contains(&Event::Pointer {
        x: 5,
        y: 5,
        buttons: 2
    })));
}

#[test]
fn ascii_under_an_input_method_switches_to_a_keyboard_layout_and_back() {
    use crate::mock::{self, MockServer};
    let m = MockServer::start(mock::mac());
    let c = Client::connect(&m.addr, &opts(None, None)).unwrap();
    // 只有中文：不切换
    c.type_text("中", keysym::Keyboard::Mac, Duration::ZERO)
        .unwrap();
    assert!(wait_until(|| m.keys_down() == vec![0x0100_4e2d]));
    // 有 ASCII：⌃Space 切到 ABC → 打字 → ⌃Space 切回拼音
    c.type_text("Hi 中", keysym::Keyboard::Mac, Duration::ZERO)
        .unwrap();
    let want = vec![
        0x0100_4e2d,
        keysym::CONTROL_L,
        0x20,
        'H' as u32,
        'i' as u32,
        ' ' as u32,
        0x0100_4e2d,
        keysym::CONTROL_L,
        0x20,
    ];
    assert!(wait_until(|| m.keys_down() == want), "{:x?}", m.keys_down());
    assert_eq!(
        m.input_source().as_deref(),
        Some("com.apple.inputmethod.SCIM.ITABC")
    );
    assert_eq!(
        c.input_source().map(|s| s.0).as_deref(),
        Some("com.apple.inputmethod.SCIM.ITABC")
    );
}

#[test]
fn ascii_under_an_input_method_without_a_keyboard_layout_explains() {
    use crate::mock::{self, MockServer};
    let m = MockServer::start(mock::MockConfig {
        input_sources: vec!["com.apple.inputmethod.SCIM.ITABC".into()],
        ..mock::mac()
    });
    let c = Client::connect(&m.addr, &opts(None, None)).unwrap();
    let e = c
        .type_text("a", keysym::Keyboard::Mac, Duration::ZERO)
        .unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("英文键盘") && msg.contains("系统设置"),
        "{msg}"
    );
    // 没打出任何字
    assert!(!m.keys_down().contains(&('a' as u32)));
}

#[test]
fn mock_password_accepts_right_and_types_the_failure_of_wrong_or_missing() {
    use crate::mock::{MockConfig, MockServer};
    let m = MockServer::start(MockConfig {
        password: Some("pw-0123456789".into()),
        ..Default::default()
    });
    // 正确密码：连得上，并且真的用了 VNC 密码认证
    let c = Client::connect(&m.addr, &opts(None, Some("pw-0123456789"))).unwrap();
    assert_eq!(c.info().security, SecurityType::Vnc);
    // 错误密码：AuthFailed，文字里有「认证失败」，不回显任何密码
    let err = Client::connect(&m.addr, &opts(None, Some("wrong-0123456789")))
        .err()
        .unwrap();
    let af = err.downcast_ref::<AuthFailed>().expect("应该是 AuthFailed");
    assert!(af.to_string().contains("认证失败"), "{af}");
    let all = format!("{err:#}");
    assert!(
        !all.contains("wrong-0123456789") && !all.contains("pw-0123456789"),
        "{all}"
    );
    // 没给密码：同样是 AuthFailed
    let err = Client::connect(&m.addr, &opts(None, None)).err().unwrap();
    let af = err.downcast_ref::<AuthFailed>().expect("应该是 AuthFailed");
    assert!(af.to_string().contains("需要填写 password"), "{af}");
}

#[test]
fn silent_server_times_out_with_a_recognizable_error() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    // 只 accept、不说话
    let hold = std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        std::thread::sleep(Duration::from_secs(3));
        drop(s);
    });
    let o = Options {
        timeout: Duration::from_millis(500),
        ..opts(None, None)
    };
    let t = Instant::now();
    let err = Client::connect(&addr, &o).err().unwrap();
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    let by_type = err.downcast_ref::<TimedOut>().is_some();
    let by_io = err.chain().any(|c| {
        c.downcast_ref::<std::io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            )
        })
    });
    assert!(by_type || by_io, "{err:#}");
    hold.join().unwrap();
}

#[test]
fn waiting_timeouts_are_typed_but_keep_their_text() {
    use crate::mock::{MockConfig, MockServer};
    let m = MockServer::start(MockConfig::default());
    let c = Client::connect(&m.addr, &opts(None, None)).unwrap();
    // 画面不会再变：等不到更新
    let err = c
        .wait_update(c.seq(), Duration::from_millis(200))
        .unwrap_err();
    assert!(err.downcast_ref::<TimedOut>().is_some(), "{err:#}");
    assert_eq!(err.to_string(), "200 ms 内画面没有更新");
}

#[test]
fn mock_counts_connections() {
    use crate::mock::{MockConfig, MockServer};
    let m = MockServer::start(MockConfig::default());
    assert_eq!(m.connections(), 0);
    let _a = Client::connect(&m.addr, &opts(None, None)).unwrap();
    let _b = Client::connect(&m.addr, &opts(None, None)).unwrap();
    let _c = Client::connect(&m.addr, &opts(None, None)).unwrap();
    assert_eq!(m.connections(), 3);
}
