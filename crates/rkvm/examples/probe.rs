//! 协议层冒烟：连上 → 打印服务端信息 → 存一张 PPM 截图。
//! `RKVM_USER=… RKVM_PASS=… cargo run -p rkvm --example probe -- 192.168.1.20 /tmp/shot.ppm`
use std::io::Write;
use std::time::{Duration, Instant};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let addr = args.next().expect("用法：probe <地址> [截图.ppm]");
    let out = args.next();
    let opts = rkvm::Options {
        credentials: rkvm::Credentials {
            username: std::env::var("RKVM_USER").ok(),
            password: std::env::var("RKVM_PASS").ok(),
        },
        timeout: Duration::from_secs(15),
        ..Default::default()
    };
    let t = Instant::now();
    let c = rkvm::Client::connect(&addr, &opts)?;
    let i = c.info();
    println!("连接 {} 用时 {:?}", i.addr, t.elapsed());
    println!(
        "服务端版本 {} → 协议 {}.{}，认证 {}（服务端提供：{}）",
        i.server_version,
        i.protocol.0,
        i.protocol.1,
        i.security.label(),
        i.offered
            .iter()
            .map(|t| t.code().to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    println!(
        "桌面「{}」{}×{}，原生像素 {} 位 / 色深 {}，首帧收到 {} 字节",
        i.name,
        i.width,
        i.height,
        i.native_bpp,
        i.native_depth,
        c.bytes_received()
    );
    let quiet = c.wait_quiet(Duration::from_millis(300), Duration::from_secs(5))?;
    println!("画面稳定：{quiet}，更新序号 {}", c.seq());
    if let Some(path) = out {
        let f = c.frame()?;
        let mut file = std::fs::File::create(&path)?;
        write!(file, "P6\n{} {}\n255\n", f.width, f.height)?;
        file.write_all(&f.rgb)?;
        println!("截图已存到 {path}");
    }
    Ok(())
}
