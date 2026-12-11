//! `CBB1` + gzip 纯 Rust 归档编解码与安全解压。

use super::validate_rel_path;
use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::collections::HashSet;
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 4] = b"CBB1";
const HEADER_BYTES: u64 = 8;
const ENTRY_OVERHEAD_BYTES: u64 = 2 + 1 + 8;
const MAX_PATH_BYTES: usize = 4096;
/// 单个归档允许的最大条目数（防 0 字节多条目炸弹）
pub const MAX_BUNDLE_ENTRIES: usize = 100_000;
const FLAG_EXECUTABLE: u8 = 0x01;

/// 单个归档条目
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleEntry {
    pub rel_path: String,
    pub executable: bool,
    pub bytes: Vec<u8>,
}

/// 解包统计结果
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleStats {
    pub files: usize,
    pub total_bytes: u64,
}

fn write_header(enc: &mut GzEncoder<Vec<u8>>, count: usize) -> Result<()> {
    let count_u32 = u32::try_from(count).context("归档条目数超出 u32 上限")?;
    enc.write_all(MAGIC)?;
    enc.write_all(&count_u32.to_le_bytes())?;
    Ok(())
}

fn write_entry(
    enc: &mut GzEncoder<Vec<u8>>,
    seen: &mut HashSet<PathBuf>,
    rel_path: &str,
    executable: bool,
    bytes: &[u8],
) -> Result<()> {
    let clean = validate_rel_path(rel_path)?;
    if !seen.insert(clean) {
        bail!("归档内存在重复路径: {rel_path}");
    }
    let path_bytes = rel_path.as_bytes();
    if path_bytes.len() > MAX_PATH_BYTES {
        bail!("归档路径长度超过 {MAX_PATH_BYTES} 字节: {rel_path}");
    }
    let path_len = u16::try_from(path_bytes.len()).context("路径长度超出 u16")?;
    let flags = if executable { FLAG_EXECUTABLE } else { 0 };
    let data_len = u64::try_from(bytes.len()).context("文件长度超出 u64")?;

    enc.write_all(&path_len.to_le_bytes())?;
    enc.write_all(path_bytes)?;
    enc.write_all(&[flags])?;
    enc.write_all(&data_len.to_le_bytes())?;
    enc.write_all(bytes)?;
    Ok(())
}

/// 将内存条目编码为 `CBB1` + gzip 字节流。
pub fn encode_gzip(entries: &[BundleEntry]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    write_header(&mut enc, entries.len())?;
    let mut seen = HashSet::with_capacity(entries.len());
    for entry in entries {
        write_entry(
            &mut enc,
            &mut seen,
            &entry.rel_path,
            entry.executable,
            &entry.bytes,
        )?;
    }
    Ok(enc.finish()?)
}

/// 从磁盘路径清单 `(源路径, 归档内相对路径)` 读取并编码为 `CBB1` + gzip，受 `max_bytes` 体积上限约束。
pub fn encode_from_paths(
    root: &Path,
    items: &[(PathBuf, String)],
    max_bytes: u64,
) -> Result<Vec<u8>> {
    if items.len() > MAX_BUNDLE_ENTRIES {
        bail!("打包条目数超出上限 ({MAX_BUNDLE_ENTRIES})");
    }
    if HEADER_BYTES > max_bytes {
        bail!("打包依赖总大小超过上限 ({max_bytes} 字节)");
    }
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    write_header(&mut enc, items.len())?;
    let mut seen = HashSet::with_capacity(items.len());
    let mut total: u64 = HEADER_BYTES;

    for (src, rel) in items {
        let full = if src.is_absolute() {
            src.clone()
        } else {
            root.join(src)
        };
        let meta = std::fs::metadata(&full)
            .with_context(|| format!("读取依赖元数据失败: {}", full.display()))?;
        if !meta.is_file() {
            bail!("依赖路径不是普通文件: {}", full.display());
        }
        let framing = ENTRY_OVERHEAD_BYTES + rel.len() as u64;
        let next_total = total
            .checked_add(framing)
            .and_then(|v| v.checked_add(meta.len()))
            .ok_or_else(|| anyhow::anyhow!("归档总大小溢出"))?;
        if next_total > max_bytes {
            bail!("打包依赖总大小超过上限 ({max_bytes} 字节)");
        }
        let bytes = std::fs::read(&full)
            .with_context(|| format!("读取依赖文件失败: {}", full.display()))?;
        total = total
            .checked_add(framing)
            .and_then(|v| v.checked_add(bytes.len() as u64))
            .ok_or_else(|| anyhow::anyhow!("归档总大小溢出"))?;
        if total > max_bytes {
            bail!("打包依赖总大小超过上限 ({max_bytes} 字节)");
        }
        let executable = is_executable(&meta);
        write_entry(&mut enc, &mut seen, rel, executable, &bytes)?;
    }

    Ok(enc.finish()?)
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    (meta.permissions().mode() & 0o111) != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}

/// 限制总解压字节数（含归档头、路径、标志位、文件正文及尾部）的 Reader
struct BoundedReader<R> {
    inner: R,
    remaining: u64,
    max_bytes: u64,
}

impl<R> BoundedReader<R> {
    fn new(inner: R, max_bytes: u64) -> Self {
        Self {
            inner,
            remaining: max_bytes,
            max_bytes,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(std::io::Error::new(
                    ErrorKind::InvalidData,
                    format!("归档解压总大小超过上限 ({} 字节)", self.max_bytes),
                )),
            };
        }
        let cap = buf.len().min(self.remaining as usize);
        let n = self.inner.read(&mut buf[..cap])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// 流式校验并解压 `CBB1` + gzip 至 `dest`，严格检查条目数、路径安全与总解压字节 `max_bytes` 上限。
pub fn decode_gzip_to_dir(data: &[u8], dest: &Path, max_bytes: u64) -> Result<BundleStats> {
    std::fs::create_dir_all(dest)
        .with_context(|| format!("创建解压目标目录失败: {}", dest.display()))?;
    let mut dec = BoundedReader::new(GzDecoder::new(data), max_bytes);

    let mut magic = [0u8; 4];
    dec.read_exact(&mut magic)
        .context("读取 CBB1 归档魔数失败")?;
    if &magic != MAGIC {
        bail!("非法归档格式（缺少 CBB1 头）");
    }

    let mut count_buf = [0u8; 4];
    dec.read_exact(&mut count_buf)
        .context("读取 CBB1 条目数量失败")?;
    let count = u32::from_le_bytes(count_buf) as usize;
    if count > MAX_BUNDLE_ENTRIES {
        bail!("归档条目数超出上限 ({count} > {MAX_BUNDLE_ENTRIES})");
    }

    let mut seen = HashSet::new();
    let mut stats = BundleStats::default();

    for idx in 0..count {
        let mut path_len_buf = [0u8; 2];
        dec.read_exact(&mut path_len_buf)
            .with_context(|| format!("读取第 {idx} 个条目路径长度失败"))?;
        let path_len = u16::from_le_bytes(path_len_buf) as usize;
        if path_len == 0 || path_len > MAX_PATH_BYTES {
            bail!("第 {idx} 个条目路径长度非法: {path_len}");
        }

        let mut path_bytes = vec![0u8; path_len];
        dec.read_exact(&mut path_bytes)
            .with_context(|| format!("读取第 {idx} 个条目路径失败"))?;
        let rel_str = std::str::from_utf8(&path_bytes)
            .with_context(|| format!("第 {idx} 个条目路径不是合法 UTF-8"))?;
        let rel_buf = validate_rel_path(rel_str)?;
        if !seen.insert(rel_buf.clone()) {
            bail!("归档内存在重复路径: {rel_str}");
        }

        let mut flags_buf = [0u8; 1];
        dec.read_exact(&mut flags_buf)
            .with_context(|| format!("读取第 {idx} 个条目标志位失败"))?;
        let flags = flags_buf[0];
        if (flags & !FLAG_EXECUTABLE) != 0 {
            bail!("归档包含不支持的条目标志位: {flags:#x}");
        }
        let executable = (flags & FLAG_EXECUTABLE) != 0;

        let mut data_len_buf = [0u8; 8];
        dec.read_exact(&mut data_len_buf)
            .with_context(|| format!("读取第 {idx} 个条目长度失败"))?;
        let data_len = u64::from_le_bytes(data_len_buf);
        if data_len > dec.remaining {
            bail!("归档解压体积超过上限 ({max_bytes} 字节)");
        }
        let next_total = stats
            .total_bytes
            .checked_add(data_len)
            .ok_or_else(|| anyhow::anyhow!("归档解压总大小溢出"))?;

        let target = dest.join(&rel_buf);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建解压目录失败: {}", parent.display()))?;
        }
        let file = std::fs::File::create(&target)
            .with_context(|| format!("创建解压文件失败: {}", target.display()))?;
        let mut writer = BufWriter::new(file);
        let copied = std::io::copy(&mut dec.by_ref().take(data_len), &mut writer)
            .with_context(|| format!("解压条目内容失败: {rel_str}"))?;
        if copied != data_len {
            bail!("归档条目 `{rel_str}` 内容截断（期望 {data_len} 字节，实际 {copied} 字节）");
        }
        writer.flush()?;
        drop(writer);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = executable;

        stats.total_bytes = next_total;
        stats.files += 1;
    }

    // 读至 gzip 流真正结束，确保校验尾部 CRC32 / ISIZE 捕获截断包
    let mut extra = [0u8; 1];
    loop {
        match dec.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => bail!("CBB1 归档包含多余尾部数据"),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("CBB1 归档流校验失败（可能已截断或损坏）"),
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn raw_cbb1_gzip(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"CBB1");
        raw.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (path, flags, data) in entries {
            let pb = path.as_bytes();
            raw.extend_from_slice(&(pb.len() as u16).to_le_bytes());
            raw.extend_from_slice(pb);
            raw.push(*flags);
            raw.extend_from_slice(&(data.len() as u64).to_le_bytes());
            raw.extend_from_slice(data);
        }
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn roundtrip_preserves_bytes_and_unix_executable_bits() {
        let dir = tempfile::tempdir().unwrap();
        let entries = vec![
            BundleEntry {
                rel_path: "codebaby.json".into(),
                executable: false,
                bytes: b"{\"version\":1}".to_vec(),
            },
            BundleEntry {
                rel_path: "bin/run.sh".into(),
                executable: true,
                bytes: b"#!/bin/sh\necho ok\n".to_vec(),
            },
            BundleEntry {
                rel_path: "assets/img.bin".into(),
                executable: false,
                bytes: vec![0, 159, 146, 150, 255, 0, 1],
            },
        ];

        let packed = encode_gzip(&entries).unwrap();
        let stats = decode_gzip_to_dir(&packed, dir.path(), 1024 * 1024).unwrap();
        assert_eq!(stats.files, 3);
        assert_eq!(
            std::fs::read(dir.path().join("codebaby.json")).unwrap(),
            b"{\"version\":1}"
        );
        assert_eq!(
            std::fs::read(dir.path().join("bin/run.sh")).unwrap(),
            b"#!/bin/sh\necho ok\n"
        );
        assert_eq!(
            std::fs::read(dir.path().join("assets/img.bin")).unwrap(),
            vec![0, 159, 146, 150, 255, 0, 1]
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script_mode = std::fs::metadata(dir.path().join("bin/run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = std::fs::metadata(dir.path().join("codebaby.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(script_mode, 0o755);
            assert_eq!(file_mode, 0o644);
        }
    }

    #[test]
    fn encode_from_paths_reads_disk_permissions_and_enforces_limit() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(src.path().join("scripts")).unwrap();
        let script = src.path().join("scripts/go.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cfg = src.path().join("codebaby.json");
        std::fs::write(&cfg, "{}").unwrap();

        let items = vec![
            (cfg, "codebaby.json".into()),
            (script, "scripts/go.sh".into()),
        ];
        let packed = encode_from_paths(src.path(), &items, 1024).unwrap();
        let stats = decode_gzip_to_dir(&packed, dst.path(), 1024).unwrap();
        assert_eq!(stats.files, 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dst.path().join("scripts/go.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o755);
        }

        // 超限拒绝
        assert!(encode_from_paths(src.path(), &items, 5).is_err());
    }

    #[test]
    fn decoder_rejects_traversal_bad_paths_limits_and_truncated_streams() {
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("sandbox");
        std::fs::create_dir_all(&dest).unwrap();

        for bad_path in [
            "../escape.txt",
            "a/../../escape.txt",
            "/abs/path.txt",
            ".",
            "",
            "a\\b.txt",
            "a\0b.txt",
        ] {
            let gz = raw_cbb1_gzip(&[(bad_path, 0, b"boom")]);
            assert!(
                decode_gzip_to_dir(&gz, &dest, 1024 * 1024).is_err(),
                "expected error for {bad_path:?}"
            );
            assert!(!parent.path().join("escape.txt").exists());
        }

        // 体积超限拒绝
        let large = encode_gzip(&[BundleEntry {
            rel_path: "big.bin".into(),
            executable: false,
            bytes: vec![b'x'; 128],
        }])
        .unwrap();
        let dest_limit = parent.path().join("limit");
        std::fs::create_dir_all(&dest_limit).unwrap();
        assert!(decode_gzip_to_dir(&large, &dest_limit, 64).is_err());

        // 截断末尾 1 字节报错（防半截包假阳性）
        let multi = encode_gzip(&[
            BundleEntry {
                rel_path: "a.txt".into(),
                executable: false,
                bytes: b"hello".to_vec(),
            },
            BundleEntry {
                rel_path: "b.txt".into(),
                executable: false,
                bytes: b"world".to_vec(),
            },
        ])
        .unwrap();
        let truncated = &multi[..multi.len() - 1];
        let dest_trunc = parent.path().join("trunc");
        std::fs::create_dir_all(&dest_trunc).unwrap();
        assert!(decode_gzip_to_dir(truncated, &dest_trunc, 1024 * 1024).is_err());

        // 0 字节多条目炸弹（总解压头/路径字节超出 max_bytes）必须报错拒绝
        let zero_entries: Vec<BundleEntry> = (0..64)
            .map(|i| BundleEntry {
                rel_path: format!("empty/f_{i:03}.txt"),
                executable: false,
                bytes: Vec::new(),
            })
            .collect();
        let zero_bomb = encode_gzip(&zero_entries).unwrap();
        let dest_zero = parent.path().join("zero_bomb");
        std::fs::create_dir_all(&dest_zero).unwrap();
        assert!(decode_gzip_to_dir(&zero_bomb, &dest_zero, 256).is_err());

        // 条目数量超出上限（即使数据流已结束）必须报错拒绝
        let mut huge_count_raw = Vec::new();
        huge_count_raw.extend_from_slice(b"CBB1");
        huge_count_raw.extend_from_slice(&(u32::MAX).to_le_bytes());
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&huge_count_raw).unwrap();
        let huge_count_gz = enc.finish().unwrap();
        let dest_count = parent.path().join("huge_count");
        std::fs::create_dir_all(&dest_count).unwrap();
        assert!(decode_gzip_to_dir(&huge_count_gz, &dest_count, 1024 * 1024).is_err());
    }
}
