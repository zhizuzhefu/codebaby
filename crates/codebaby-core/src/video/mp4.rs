//! 纯 Rust 解析 MP4 的 moov/mvhd 时长与 faststart 布局。
//!
//! 只遍历 box 头，不读 mdat 内容；支持 `size == 1`（64 位长度）与 `size == 0`（延伸到容器尾）。
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

struct BoxHead {
    kind: [u8; 4],
    start: u64,
    header: u64,
    end: u64,
}

impl BoxHead {
    fn payload(&self) -> u64 {
        self.start + self.header
    }
}

/// 列出 `[start, end)` 范围内的同级 box（长度为声明值，可能越过 `end`）；遇到非法长度即停止。
fn list_boxes(f: &mut File, start: u64, end: u64) -> Result<Vec<BoxHead>> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 8];
        f.read_exact(&mut h)?;
        let mut size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
        let kind = [h[4], h[5], h[6], h[7]];
        let mut header = 8;
        if size == 1 {
            let mut big = [0u8; 8];
            f.read_exact(&mut big).context("box 64 位长度被截断")?;
            size = u64::from_be_bytes(big);
            header = 16;
        } else if size == 0 {
            size = end - pos;
        }
        if size < header {
            break; // 非法长度（文件尾的垃圾 / 填充）：不再往后找，调用方按「没有 moov」处理
        }
        // 声明长度可能超出容器（文件被截断）：保留声明值，由调用方判定是否完整
        let box_end = pos.saturating_add(size);
        out.push(BoxHead {
            kind,
            start: pos,
            header,
            end: box_end,
        });
        pos = box_end;
    }
    Ok(out)
}

fn top_level(f: &mut File) -> Result<Vec<BoxHead>> {
    let len = f.metadata()?.len();
    list_boxes(f, 0, len)
}

/// 视频时长（毫秒），取自 `moov/mvhd`；缺 `moov` 说明录制没有正常收尾。
pub fn duration_ms(path: &Path) -> Result<u64> {
    let mut f = File::open(path).with_context(|| format!("无法打开视频：{}", path.display()))?;
    let top = top_level(&mut f)?;
    let Some(moov) = top.iter().find(|b| &b.kind == b"moov") else {
        bail!("moov 缺失：录屏文件没有正常收尾");
    };
    if moov.end > f.metadata()?.len() {
        bail!("moov 被截断：声明长度超出文件，录屏文件没有写完");
    }
    let kids = list_boxes(&mut f, moov.payload(), moov.end)?;
    let Some(mvhd) = kids.iter().find(|b| &b.kind == b"mvhd") else {
        bail!("moov 里没有 mvhd");
    };
    if mvhd.end > moov.end {
        bail!("mvhd 被截断");
    }
    let mut body = [0u8; 32];
    let avail = (mvhd.end - mvhd.payload()).min(body.len() as u64) as usize;
    f.seek(SeekFrom::Start(mvhd.payload()))?;
    f.read_exact(&mut body[..avail])?;
    let be32 =
        |o: usize| u32::from_be_bytes([body[o], body[o + 1], body[o + 2], body[o + 3]]) as u64;
    let (timescale, duration, need) = match body[0] {
        0 => (be32(12), be32(16), 20),
        1 => {
            let mut d = [0u8; 8];
            d.copy_from_slice(&body[24..32]);
            (be32(20), u64::from_be_bytes(d), 32)
        }
        v => bail!("不认识的 mvhd 版本 {v}"),
    };
    if avail < need {
        bail!("mvhd 被截断");
    }
    if timescale == 0 {
        bail!("mvhd 的 timescale 为 0");
    }
    u64::try_from(duration as u128 * 1000 / timescale as u128).context("视频时长溢出")
}

/// `moov` 在 `mdat` 之前（可边下边播）；没有 `moov` 为 false。
pub fn is_faststart(path: &Path) -> Result<bool> {
    let mut f = File::open(path).with_context(|| format!("无法打开视频：{}", path.display()))?;
    let top = top_level(&mut f)?;
    let moov = top.iter().find(|b| &b.kind == b"moov");
    let mdat = top.iter().find(|b| &b.kind == b"mdat");
    Ok(match (moov, mdat) {
        (Some(m), Some(d)) => m.start < d.start,
        (Some(_), None) => true,
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(payload);
        v
    }

    fn bx64(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = 1u32.to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(&((payload.len() + 16) as u64).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut p = vec![0u8; 4]; // version + flags
        p.extend_from_slice(&[0; 8]); // creation + modification
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
        p.extend_from_slice(&[0; 80]);
        bx(b"mvhd", &p)
    }

    fn mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
        let mut p = vec![1u8, 0, 0, 0];
        p.extend_from_slice(&[0; 16]); // creation + modification (64 位)
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
        p.extend_from_slice(&[0; 80]);
        bx(b"mvhd", &p)
    }

    fn write(parts: &[Vec<u8>]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        std::fs::write(&path, parts.concat()).unwrap();
        (dir, path)
    }

    fn ftyp() -> Vec<u8> {
        bx(b"ftyp", b"isom\0\0\x02\0isom")
    }

    #[test]
    fn mvhd_v0_duration() {
        let (_d, p) = write(&[
            ftyp(),
            bx(b"moov", &mvhd_v0(1000, 4321)),
            bx(b"mdat", b"xx"),
        ]);
        assert_eq!(duration_ms(&p).unwrap(), 4321);
    }

    #[test]
    fn mvhd_v0_timescale_conversion() {
        let (_d, p) = write(&[ftyp(), bx(b"moov", &mvhd_v0(90000, 45000))]);
        assert_eq!(duration_ms(&p).unwrap(), 500);
    }

    #[test]
    fn mvhd_v1_duration_beyond_u32() {
        let big = 5_000_000_000u64; // 超过 u32，毫秒时间刻度下约 57 天
        let (_d, p) = write(&[ftyp(), bx(b"moov", &mvhd_v1(1000, big))]);
        assert_eq!(duration_ms(&p).unwrap(), big);
    }

    #[test]
    fn mvhd_found_after_other_children() {
        let moov = bx(b"moov", &[bx(b"udta", b"abcd"), mvhd_v0(1000, 77)].concat());
        let (_d, p) = write(&[ftyp(), moov]);
        assert_eq!(duration_ms(&p).unwrap(), 77);
    }

    #[test]
    fn large_size_boxes() {
        // mdat 与 moov 都用 64 位长度
        let (_d, p) = write(&[
            ftyp(),
            bx64(b"mdat", &[7u8; 20]),
            bx64(b"moov", &mvhd_v0(1000, 900)),
        ]);
        assert_eq!(duration_ms(&p).unwrap(), 900);
        assert!(!is_faststart(&p).unwrap());
    }

    #[test]
    fn size_zero_box_runs_to_eof() {
        // 末尾 mdat 的 size == 0：延伸到文件尾，其后没有别的 box
        let mut mdat = 0u32.to_be_bytes().to_vec();
        mdat.extend_from_slice(b"mdat");
        mdat.extend_from_slice(&[9u8; 33]);
        let (_d, p) = write(&[ftyp(), bx(b"moov", &mvhd_v0(1000, 12)), mdat]);
        assert_eq!(duration_ms(&p).unwrap(), 12);
        assert!(is_faststart(&p).unwrap());
    }

    #[test]
    fn size_zero_moov_runs_to_eof() {
        let mut moov = 0u32.to_be_bytes().to_vec();
        moov.extend_from_slice(b"moov");
        moov.extend_from_slice(&mvhd_v0(1000, 31));
        let (_d, p) = write(&[ftyp(), bx(b"mdat", b"x"), moov]);
        assert_eq!(duration_ms(&p).unwrap(), 31);
    }

    #[test]
    fn missing_moov_is_error() {
        let (_d, p) = write(&[ftyp(), bx(b"mdat", &[0u8; 64])]);
        let e = duration_ms(&p).unwrap_err().to_string();
        assert!(e.contains("moov 缺失：录屏文件没有正常收尾"), "{e}");
        assert!(!is_faststart(&p).unwrap());
    }

    #[test]
    fn truncated_or_garbage_file_is_error() {
        let (_d, p) = write(&[vec![1, 2, 3]]);
        assert!(duration_ms(&p).is_err());
        let (_d, p) = write(&[ftyp(), bx(b"moov", &[bx(b"udta", b"ab")].concat())]);
        assert!(duration_ms(&p).unwrap_err().to_string().contains("mvhd"));
        let mut cut = bx(b"moov", &mvhd_v0(1000, 5));
        cut.truncate(20); // 被截断的 moov
        let (_d, p) = write(&[ftyp(), cut]);
        assert!(duration_ms(&p).is_err());
        assert!(duration_ms(std::path::Path::new("/nonexistent/none.mp4")).is_err());
    }

    #[test]
    fn moov_declared_longer_than_file_is_truncated() {
        // mvhd 完整，但 moov 声明的长度比文件实际多（ffmpeg 被杀 / 磁盘写满时的形态）
        let moov = bx(b"moov", &[mvhd_v0(1000, 4321), vec![0u8; 50]].concat());
        let mut bytes = [ftyp(), moov].concat();
        bytes.truncate(bytes.len() - 30);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.mp4");
        std::fs::write(&p, &bytes).unwrap();
        let e = duration_ms(&p).unwrap_err().to_string();
        assert!(e.contains("moov 被截断"), "{e}");
        // 对照：同样的内容不截断时正常解析
        let full = [
            ftyp(),
            bx(b"moov", &[mvhd_v0(1000, 4321), vec![0u8; 50]].concat()),
        ]
        .concat();
        std::fs::write(&p, &full).unwrap();
        assert_eq!(duration_ms(&p).unwrap(), 4321);
    }

    #[test]
    fn trailing_garbage_after_moov_is_ignored_and_without_moov_is_missing() {
        let mut junk = vec![0, 0, 0, 3]; // 长度 3 < 8：非法
        junk.extend_from_slice(b"junkjunk");
        let (_d, p) = write(&[ftyp(), bx(b"moov", &mvhd_v0(1000, 8)), junk.clone()]);
        assert_eq!(duration_ms(&p).unwrap(), 8);
        let (_d, p) = write(&[ftyp(), junk]);
        let e = duration_ms(&p).unwrap_err().to_string();
        assert!(e.contains("moov 缺失"), "{e}");
    }

    #[test]
    fn zero_timescale_is_error() {
        let (_d, p) = write(&[ftyp(), bx(b"moov", &mvhd_v0(0, 5))]);
        assert!(duration_ms(&p).is_err());
    }

    #[test]
    fn faststart_detects_moov_position() {
        let moov = bx(b"moov", &mvhd_v0(1000, 1));
        let mdat = bx(b"mdat", b"data");
        let (_d, front) = write(&[ftyp(), moov.clone(), mdat.clone()]);
        let (_d2, back) = write(&[ftyp(), mdat, moov]);
        assert!(is_faststart(&front).unwrap());
        assert!(!is_faststart(&back).unwrap());
    }
}
