//! 协议层冒烟：连上 → 打印服务端信息、编码统计、输入法、剪贴板 → 存一张 PPM 截图。
//! `RKVM_USER=… RKVM_PASS=… cargo run -p rkvm --example probe -- 192.168.1.20 /tmp/shot.ppm`
//! `RKVM_RAW=1` 只要 Raw（对比压缩效果）；`RKVM_STD=1` 不走 macOS 扩展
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
        compress: std::env::var_os("RKVM_RAW").is_none(),
        apple: std::env::var_os("RKVM_STD").is_none(),
        ..Default::default()
    };
    let t = Instant::now();
    let c = rkvm::Client::connect(&addr, &opts)?;
    let first = t.elapsed();
    let i = c.info();
    println!(
        "连接 {} 首帧用时 {first:?}，首帧收到 {} 字节",
        i.addr,
        c.bytes_received()
    );
    println!(
        "服务端版本 {} → {}，认证 {}（服务端提供：{}）",
        i.server_version,
        i.dialect(),
        i.security.label(),
        i.offered
            .iter()
            .map(|t| t.code().to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    println!(
        "桌面「{}」{}×{}，原生像素 {} 位 / 色深 {}",
        i.name, i.width, i.height, i.native_bpp, i.native_depth
    );
    if let Some(e) = &i.apple {
        println!(
            "macOS 扩展：标志 {:#x}，按点滚动 {}，只能看不能控 {}",
            e.flags,
            e.scrolls(),
            e.observe_only()
        );
    }
    let quiet = c.wait_quiet(Duration::from_millis(500), Duration::from_secs(5))?;
    println!(
        "画面稳定：{quiet}，更新序号 {}，累计收到 {} 字节",
        c.seq(),
        c.bytes_received()
    );
    let rects: Vec<String> = c
        .rect_counts()
        .iter()
        .map(|(e, n)| format!("{} ×{n}", rkvm::encoding_name(*e)))
        .collect();
    println!("矩形编码：{}", rects.join("，"));
    println!("输入法：{:?}", c.input_source());
    if i.apple.is_some() {
        let t = Instant::now();
        match c.clipboard(Duration::from_secs(5)) {
            Ok(Some(text)) => println!(
                "剪贴板（{:?}）：{} 个字符",
                t.elapsed(),
                text.chars().count()
            ),
            Ok(None) => println!("剪贴板（{:?}）：没有文本", t.elapsed()),
            Err(e) => println!("剪贴板：{e:#}"),
        }
    }
    if let Some(path) = out {
        let f = c.frame()?;
        let mut file = std::fs::File::create(&path)?;
        write!(file, "P6\n{} {}\n255\n", f.width, f.height)?;
        file.write_all(&f.rgb)?;
        println!("截图已存到 {path}");
    }
    Ok(())
}
