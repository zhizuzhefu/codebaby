//! macOS 屏幕共享的私有扩展（RFB 003.889）：剪贴板、输入法、按距离滚动。
//!
//! 苹果没有公开这些格式。这里的字节布局来自公开的逆向测量
//! （remotex 项目的 docs/apple-vnc-889.md，MIT，github.com/andrewtheguy/remotex），按需要的最小子集自己实现：
//! - 握手：版本应答 `RFB 003.889`；ClientInit 加 0x80 要扩展 ServerInit（名称字段前多 22 字节：u16 0、u32 标志、16 字节命令位图）
//! - 不开加密记录层：苹果自己的客户端缺省也不开（encryptionLevel 0），整个会话明文
//! - 开场：ViewerInfo（0x21）→ SetMode(control)（0x0a）→ AutoPasteboard(start)（0x15），顺序不能换
//! - 剪贴板：远端变化时推 MiscStatus（0x14）命令 2；客户端发 fetch（0x0b）取，远端回 0x1f + zlib 归档；
//!   客户端发同样格式的 0x1f 设置远端剪贴板（UTF-8，中文也行）
//! - 输入法：SetEncodings 里列 0x455，远端连上时和输入法变化时发一个元数据矩形告诉当前输入法。
//!   切换靠系统快捷键（⌃Space / ⌃⌥Space）+ 这个通知确认；逆向文档里的 SetKeyboardInputSource（0x1a）真机实测不生效，不用
//! - 滚动：第二种事件消息（0x17）的滚轮事件，按点数滚，比滚轮按键位（每格约 2 点）准
//! - 指针：003.889 按 macOS 的按键编号读掩码（左 / 右 / 中），与 RFB 的中 / 右相反，要对调
use anyhow::{bail, ensure, Context, Result};
use flate2::{Compress, Compression, Decompress, FlushCompress};

/// 服务端报这个版本时走苹果扩展
pub const VERSION_MINOR: u32 = 889;

/// 元数据矩形：当前键盘输入法
pub const ENC_KEYBOARD_SOURCE: i32 = 0x455;

/// 服务端消息：状态通知
pub const MSG_MISC_STATUS: u8 = 0x14;
/// 服务端 / 客户端消息：剪贴板归档
pub const MSG_PASTEBOARD: u8 = 0x1f;
/// 客户端消息：滚轮等事件
const MSG_EVENT_2: u8 = 0x17;

/// MiscStatus 命令：远端剪贴板变了
pub const STATUS_PASTEBOARD_CHANGED: u16 = 2;

/// 剪贴板归档上限（压缩前后都按这个限）
pub const MAX_ARCHIVE: usize = 64 << 20;

const UTF8_TEXT: &[u8] = b"public.utf8-plain-text";

/// 扩展 ServerInit 名称字段里的结构
#[derive(Debug, Clone, Default)]
pub struct ExtInit {
    /// 0x01 只能看不能控；0x02 有控制权限；0x08 不允许截屏
    pub flags: u32,
    /// 远端接受的客户端消息类型，一位一个，高位在前
    pub commands: [u8; 16],
    pub name: String,
}

impl ExtInit {
    pub fn parse(raw: &[u8]) -> ExtInit {
        if raw.len() < 22 {
            return ExtInit {
                name: String::from_utf8_lossy(raw).to_string(),
                ..Default::default()
            };
        }
        ExtInit {
            flags: u32::from_be_bytes(raw[2..6].try_into().expect("4 字节")),
            commands: raw[6..22].try_into().expect("16 字节"),
            name: String::from_utf8_lossy(&raw[22..])
                .trim_end_matches('\0')
                .to_string(),
        }
    }

    /// 远端是否接受这种客户端消息
    pub fn accepts(&self, kind: u8) -> bool {
        self.commands
            .get(kind as usize / 8)
            .is_some_and(|b| b >> (7 - kind % 8) & 1 == 1)
    }

    pub fn observe_only(&self) -> bool {
        self.flags & 0x01 != 0
    }

    pub fn scrolls(&self) -> bool {
        self.accepts(MSG_EVENT_2)
    }
}

/// ViewerInfo：66 字节。版本号用苹果客户端的数值（应用类 1、应用 2、6.1.0；系统 26.6.2：
/// 远端对自认为早于 10.15 的客户端按旧方式处理按键），最后 32 字节是我们能处理的服务端消息类型位图。
/// 远端只看其中第 20 位（是否发 MiscStatus）与第 21 位（无障碍消息，不要）
pub fn viewer_info() -> [u8; 66] {
    let mut m = [0u8; 66];
    m[0] = 0x21;
    m[2..4].copy_from_slice(&62u16.to_be_bytes());
    m[4..6].copy_from_slice(&1u16.to_be_bytes());
    for (at, v) in [
        (6, 2u32),
        (10, 6),
        (14, 1),
        (18, 0),
        (22, 26),
        (26, 6),
        (30, 2),
    ] {
        m[at..at + 4].copy_from_slice(&v.to_be_bytes());
    }
    let mut bitmap = [0u8; 32];
    for t in [0u8, 1, 2, 3, MSG_MISC_STATUS, MSG_PASTEBOARD] {
        bitmap[t as usize / 8] |= 1 << (7 - t % 8);
    }
    m[34..].copy_from_slice(&bitmap);
    m
}

/// AutoFrameBufferUpdate（0x09）：让远端在画面变化时主动推送，`interval_us` 是两次推送的最小间隔（0 = 随变随推），
/// 矩形是要推的范围。macOS 的物理屏幕光靠增量请求会回得很慢（甚至不回），苹果自己的客户端也是这样开的
pub fn auto_framebuffer_update(interval_us: u32, w: u16, h: u16) -> Vec<u8> {
    let mut m = vec![0x09, 0];
    m.extend(1u16.to_be_bytes());
    m.extend(interval_us.to_be_bytes());
    for v in [0, 0, w, h] {
        m.extend(v.to_be_bytes());
    }
    m
}

/// SetMode(control)
pub fn set_mode_control() -> [u8; 4] {
    [0x0a, 0, 0, 1]
}

/// AutoPasteboard：开始 / 停止监视远端剪贴板
pub fn auto_pasteboard(on: bool) -> [u8; 8] {
    [0x15, 0, 0, if on { 1 } else { 2 }, 0, 0, 0, 0]
}

/// 取远端剪贴板；`id` 远端原样带回
pub fn fetch(id: u32) -> [u8; 8] {
    let mut m = [0u8; 8];
    m[0] = 0x0b;
    m[4..8].copy_from_slice(&id.to_be_bytes());
    m
}

/// 设置远端剪贴板：一个条目、一种类型（UTF-8 文本）；空文本 = 一个没有类型的条目（清空剪贴板）
pub fn set_pasteboard(text: &str) -> Result<Vec<u8>> {
    let mut archive = vec![];
    if text.is_empty() {
        archive.extend(0u32.to_be_bytes());
    } else {
        archive.extend(1u32.to_be_bytes());
        archive.extend((UTF8_TEXT.len() as u32).to_be_bytes());
        archive.extend(UTF8_TEXT);
        archive.extend(0u32.to_be_bytes()); // 保留
        archive.extend(0u32.to_be_bytes()); // 标签数
        archive.extend((text.len() as u32).to_be_bytes());
        archive.extend(text.as_bytes());
    }
    ensure!(
        archive.len() <= MAX_ARCHIVE,
        "剪贴板内容过大：{} 字节",
        text.len()
    );
    let compressed = deflate(&archive)?;
    let mut m = Vec::with_capacity(16 + compressed.len());
    m.extend([MSG_PASTEBOARD, 0, 0, 0]);
    m.extend(0u32.to_be_bytes());
    m.extend((archive.len() as u32).to_be_bytes());
    m.extend((compressed.len() as u32).to_be_bytes());
    m.extend(compressed);
    Ok(m)
}

fn deflate(input: &[u8]) -> Result<Vec<u8>> {
    let mut c = Compress::new(Compression::default(), true);
    let mut out = Vec::with_capacity(input.len() + 1024);
    loop {
        let consumed = c.total_in() as usize;
        c.compress_vec(&input[consumed..], &mut out, FlushCompress::Sync)
            .context("压缩剪贴板内容失败")?;
        if c.total_in() as usize == input.len() && out.len() < out.capacity() {
            return Ok(out);
        }
        out.reserve(64 << 10);
    }
}

/// 远端剪贴板消息（0x1f）类型字节之后的 15 字节头
#[derive(Debug, Clone, Copy)]
pub struct PasteboardHeader {
    pub id: u32,
    pub uncompressed: usize,
    pub compressed: usize,
}

impl PasteboardHeader {
    pub fn parse(raw: &[u8; 15]) -> Result<PasteboardHeader> {
        let h = PasteboardHeader {
            id: u32::from_be_bytes(raw[3..7].try_into().expect("4 字节")),
            uncompressed: u32::from_be_bytes(raw[7..11].try_into().expect("4 字节")) as usize,
            compressed: u32::from_be_bytes(raw[11..15].try_into().expect("4 字节")) as usize,
        };
        ensure!(
            h.compressed <= MAX_ARCHIVE && h.uncompressed <= MAX_ARCHIVE,
            "远端剪贴板过大：压缩后 {} 字节、原始 {} 字节",
            h.compressed,
            h.uncompressed
        );
        Ok(h)
    }
}

/// 解压远端剪贴板归档，取出其中的文本（有内容但没有文本类型，比如只有图片 = None；剪贴板是空的 = 空字符串）
pub fn pasteboard_text(h: &PasteboardHeader, compressed: &[u8]) -> Result<Option<String>> {
    if h.uncompressed == 0 {
        return Ok(Some(String::new()));
    }
    let mut d = Decompress::new(true);
    let mut out = Vec::with_capacity(h.uncompressed + 1);
    crate::decode::inflate(&mut d, compressed, &mut out, h.uncompressed)
        .context("解压远端剪贴板失败")?;
    ensure!(
        out.len() == h.uncompressed,
        "远端剪贴板解出 {} 字节，应为 {}",
        out.len(),
        h.uncompressed
    );
    archive_text(&out)
}

/// 归档：一串条目；条目 = u32 类型数 + 若干类型；类型 = 带长度的名称、u32 保留、u32 标签数 +（带长度的键、值）× 标签数、带长度的数据。
/// 数字都是大端 u32
fn archive_text(b: &[u8]) -> Result<Option<String>> {
    let mut at = 0usize;
    let u32_at = |at: &mut usize| -> Result<usize> {
        ensure!(*at + 4 <= b.len(), "远端剪贴板归档不完整");
        let v = u32::from_be_bytes(b[*at..*at + 4].try_into().expect("4 字节")) as usize;
        *at += 4;
        Ok(v)
    };
    let counted = |at: &mut usize| -> Result<(usize, usize)> {
        let n = u32_at(at)?;
        ensure!(n <= b.len() - *at, "远端剪贴板归档不完整");
        let start = *at;
        *at += n;
        Ok((start, n))
    };
    let mut total = 0;
    while at < b.len() {
        let flavors = u32_at(&mut at)?;
        total += flavors;
        for _ in 0..flavors {
            let (ns, nn) = counted(&mut at)?;
            let name = &b[ns..ns + nn];
            at += 4; // 保留
            let tags = u32_at(&mut at)?;
            ensure!(tags <= 64, "远端剪贴板归档不对（{tags} 个标签）");
            for _ in 0..tags * 2 {
                counted(&mut at)?;
            }
            let (ds, dn) = counted(&mut at)?;
            if name == UTF8_TEXT {
                return String::from_utf8(b[ds..ds + dn].to_vec())
                    .map(Some)
                    .context("远端剪贴板文本不是 UTF-8");
            }
        }
    }
    // 一种类型都没有 = 剪贴板是空的
    Ok((total == 0).then(String::new))
}

/// 滚轮事件（0x17，类型 11）：`dx` / `dy` 是点数，右 / 下为正（发出时取反：macOS 上 / 左为正）
pub fn scroll_wheel(dx: i32, dy: i32, x: u16, y: u16) -> Vec<u8> {
    const POINTS_PER_LINE: i32 = 10;
    const CONTINUOUS: u32 = 0x02;
    let axes = [-dx, -dy, 0];
    let mut m = Vec::with_capacity(58);
    m.extend([MSG_EVENT_2, 0]);
    m.extend(54u16.to_be_bytes());
    m.extend(1u16.to_be_bytes());
    m.extend(11u16.to_be_bytes());
    for p in axes {
        m.extend(((p / POINTS_PER_LINE) as i16).to_be_bytes());
    }
    for p in axes {
        m.extend(((p as i64 * 65536 / POINTS_PER_LINE as i64) as i32).to_be_bytes());
    }
    for p in axes {
        m.extend(p.to_be_bytes());
    }
    m.extend([0u8; 12]);
    m.extend(CONTINUOUS.to_be_bytes());
    m.extend(x.to_be_bytes());
    m.extend(y.to_be_bytes());
    m
}

/// 输入法元数据矩形的内容（u16 长度之后的部分）：u16 版本、u32 标志（1 = 焦点在密码框）、u16 长度 + 输入法标识
pub fn parse_keyboard_source(body: &[u8]) -> Result<(String, bool)> {
    if body.len() < 8 {
        bail!("输入法消息不完整");
    }
    let secure = u32::from_be_bytes(body[2..6].try_into().expect("4 字节")) & 1 != 0;
    let n = u16::from_be_bytes([body[6], body[7]]) as usize;
    ensure!(8 + n <= body.len(), "输入法消息不完整");
    Ok((String::from_utf8_lossy(&body[8..8 + n]).to_string(), secure))
}

/// 这个输入法打 ASCII 时会不会被输入法截住：键盘布局（`com.apple.keylayout.*`）直接出字，
/// 输入法（`com.apple.inputmethod.*`，拼音、日文…）会截
pub fn is_input_method(source: &str) -> bool {
    !source.starts_with("com.apple.keylayout.")
}

/// 003.889 的指针掩码按 macOS 按键编号（左 / 右 / 中）读：RFB 的中（2）、右（4）对调
pub fn swap_buttons(mask: u8) -> u8 {
    (mask & !0b110) | ((mask & 0b010) << 1) | ((mask & 0b100) >> 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_formats() {
        let v = viewer_info();
        assert_eq!(&v[..10], &[0x21, 0, 0, 62, 0, 1, 0, 0, 0, 2]);
        assert_eq!(&v[22..34], &[0, 0, 0, 26, 0, 0, 0, 6, 0, 0, 0, 2]);
        // 位图：0..3、0x14（第 20 位）、0x1f（第 31 位）；不含第 21 位
        assert_eq!(v[34], 0xf0);
        assert_eq!(v[36], 0x08);
        assert_eq!(v[37], 0x01);
        assert_eq!(auto_pasteboard(true), [0x15, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(fetch(0x01020304), [0x0b, 0, 0, 0, 1, 2, 3, 4]);
        let s = scroll_wheel(0, 120, 10, 20);
        assert_eq!(s.len(), 58);
        assert_eq!(&s[..8], &[0x17, 0, 0, 54, 0, 1, 0, 11]);
        assert_eq!(&s[30..34], &(-120i32).to_be_bytes());
        assert_eq!(&s[54..], &[0, 10, 0, 20]);
        assert_eq!(swap_buttons(0b001), 0b001);
        assert_eq!(swap_buttons(0b100), 0b010);
        assert_eq!(swap_buttons(0b010), 0b100);
        assert_eq!(swap_buttons(0b1000), 0b1000);
    }

    #[test]
    fn pasteboard_round_trip() {
        for text in ["你好，剪贴板 ☕", ""] {
            let m = set_pasteboard(text).unwrap();
            let h = PasteboardHeader::parse(&m[1..16].try_into().unwrap()).unwrap();
            assert_eq!(h.compressed, m.len() - 16);
            assert_eq!(
                pasteboard_text(&h, &m[16..]).unwrap(),
                Some(text.to_string())
            );
        }
    }

    #[test]
    fn archive_skips_other_flavors_and_tags() {
        let mut a = vec![];
        a.extend(2u32.to_be_bytes());
        // 第一种类型：public.rtf，带一个标签
        a.extend(10u32.to_be_bytes());
        a.extend(b"public.rtf");
        a.extend(0u32.to_be_bytes());
        a.extend(1u32.to_be_bytes());
        a.extend(1u32.to_be_bytes());
        a.extend(b"k");
        a.extend(2u32.to_be_bytes());
        a.extend(b"vv");
        a.extend(3u32.to_be_bytes());
        a.extend(b"rtf");
        // 第二种：文本
        a.extend((UTF8_TEXT.len() as u32).to_be_bytes());
        a.extend(UTF8_TEXT);
        a.extend(0u32.to_be_bytes());
        a.extend(0u32.to_be_bytes());
        a.extend(5u32.to_be_bytes());
        a.extend(b"hello");
        assert_eq!(archive_text(&a).unwrap(), Some("hello".into()));
        assert_eq!(archive_text(&a[..20]).ok().flatten(), None);
        // 只有图片：没有文本
        let mut img = vec![];
        img.extend(1u32.to_be_bytes());
        img.extend(10u32.to_be_bytes());
        img.extend(b"public.png");
        img.extend([0u8; 8]);
        img.extend(1u32.to_be_bytes());
        img.push(7);
        assert_eq!(archive_text(&img).unwrap(), None);
    }

    #[test]
    fn keyboard_source_and_ext_init() {
        let id = b"com.apple.inputmethod.SCIM.ITABC";
        let mut body = vec![0, 1, 0, 0, 0, 1];
        body.extend((id.len() as u16).to_be_bytes());
        body.extend(id);
        let (src, secure) = parse_keyboard_source(&body).unwrap();
        assert_eq!(src, "com.apple.inputmethod.SCIM.ITABC");
        assert!(secure && is_input_method(&src));
        assert!(!is_input_method("com.apple.keylayout.ABC"));

        let mut raw = vec![0u8, 0, 0, 0, 0, 0x12];
        let mut cmds = [0u8; 16];
        cmds[2] = 0x01; // 0x17
        cmds[3] = 0x20; // 0x1a
        raw.extend(cmds);
        raw.extend("mini 的 Mac".as_bytes());
        let e = ExtInit::parse(&raw);
        assert_eq!(e.name, "mini 的 Mac");
        assert!(e.scrolls() && e.accepts(0x1a) && !e.observe_only());
        assert!(!e.accepts(0x1d));
    }
}
