//! 压缩编码的解码：zlib（6）与 ZRLE（16），都是无损的（文字识别要的是原样像素，不用有损的 JPEG 类编码）。
//!
//! - zlib：矩形 = u32 长度 + 一段 deflate 数据，解出来就是按像素格式排好的原始像素（与 Raw 相同）。
//!   整条连接共用一个 deflate 流（每个矩形末尾 sync flush，不结束流），漏解一个后面就全错
//! - ZRLE：矩形 = u32 长度 + deflate 数据（同样整条连接一个流），解出来按 64×64 分块，
//!   每块一个子编码：原样 / 纯色 / 调色板打包 / 游程 / 调色板游程（RFC 6143 §7.7.6）
//!
//! 像素格式固定为我们要求的 32 位真彩色（小端，R16 G8 B0）：内存里每像素 B G R X；
//! ZRLE 的 CPIXEL 只传低 3 字节，即 B G R。
use anyhow::{bail, ensure, Context, Result};
use flate2::{Decompress, FlushDecompress};

pub const ENC_ZLIB: i32 = 6;
pub const ENC_ZRLE: i32 = 16;

/// 一个矩形解出来的数据上限（防止服务端声明的长度不可信）：64MB
const MAX_COMPRESSED: usize = 64 << 20;

/// 每条连接的解码状态：两种编码各一个 deflate 流
pub struct Decoders {
    zlib: Decompress,
    zrle: Decompress,
}

impl Default for Decoders {
    fn default() -> Self {
        Decoders {
            zlib: Decompress::new(true),
            zrle: Decompress::new(true),
        }
    }
}

/// 把 `input` 全部喂给解压器，输出追加到 `out`；输出超过 `max` 字节报错
pub(crate) fn inflate(
    d: &mut Decompress,
    mut input: &[u8],
    out: &mut Vec<u8>,
    max: usize,
) -> Result<()> {
    loop {
        if out.capacity() - out.len() < 64 << 10 {
            out.reserve(256 << 10);
        }
        let (bi, bo) = (d.total_in(), d.total_out());
        d.decompress_vec(input, out, FlushDecompress::Sync)
            .context("解压失败（数据损坏或协议不同步）")?;
        let read = (d.total_in() - bi) as usize;
        let wrote = (d.total_out() - bo) as usize;
        input = &input[read..];
        ensure!(out.len() <= max, "解压后的数据超过预期（{} 字节以上）", max);
        // 输入用完、输出缓冲还有空位 = 这个矩形的数据全部解完（sync flush 保证不会有积压的输出）
        if input.is_empty() && out.len() < out.capacity() {
            return Ok(());
        }
        ensure!(read != 0 || wrote != 0, "解压卡住了（数据不完整）");
    }
}

impl Decoders {
    /// zlib 矩形：`data` 是长度字段之后的压缩数据；返回 w×h×4 字节的 BGRX
    pub fn zlib(&mut self, data: &[u8], w: usize, h: usize) -> Result<Vec<u8>> {
        let want = w * h * 4;
        let mut out = Vec::with_capacity(want + 1);
        inflate(&mut self.zlib, data, &mut out, want)?;
        ensure!(
            out.len() == want,
            "zlib 矩形解出 {} 字节，应为 {want}（{w}×{h}）",
            out.len()
        );
        Ok(out)
    }

    /// ZRLE 矩形：返回 w×h×4 字节的 BGRX
    pub fn zrle(&mut self, data: &[u8], w: usize, h: usize) -> Result<Vec<u8>> {
        let tiles = w.div_ceil(64) * h.div_ceil(64);
        // 上限：每像素最多 4 字节（游程 1 的游程编码）+ 每块调色板与子编码
        let max = w * h * 4 + tiles * (1 + 127 * 3) + 1024;
        let mut raw = Vec::with_capacity((w * h * 3).min(max) + 1024);
        inflate(&mut self.zrle, data, &mut raw, max)?;
        zrle_tiles(&raw, w, h)
    }
}

/// 读压缩数据的长度字段后，检查长度是否合理
pub fn check_len(n: u32) -> Result<usize> {
    let n = n as usize;
    ensure!(n <= MAX_COMPRESSED, "压缩矩形过大：{n} 字节");
    Ok(n)
}

struct Cursor<'a> {
    b: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn u8(&mut self) -> Result<u8> {
        let v = *self
            .b
            .get(self.at)
            .ok_or_else(|| anyhow::anyhow!("ZRLE 数据不完整"))?;
        self.at += 1;
        Ok(v)
    }
    /// CPIXEL：3 字节 B G R → BGRX
    fn cpixel(&mut self) -> Result<[u8; 4]> {
        ensure!(self.at + 3 <= self.b.len(), "ZRLE 数据不完整");
        let p = [self.b[self.at], self.b[self.at + 1], self.b[self.at + 2], 0];
        self.at += 3;
        Ok(p)
    }
    /// 游程长度：一串字节相加，遇到不是 255 的为止，再加 1
    fn run(&mut self) -> Result<usize> {
        let mut n = 1usize;
        loop {
            let b = self.u8()?;
            n += b as usize;
            if b != 255 {
                return Ok(n);
            }
        }
    }
}

/// 解出的 ZRLE 字节流 → BGRX 像素
fn zrle_tiles(raw: &[u8], w: usize, h: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; w * h * 4];
    let mut c = Cursor { b: raw, at: 0 };
    let put = |out: &mut Vec<u8>, tx: usize, ty: usize, tw: usize, i: usize, p: [u8; 4]| {
        let (x, y) = (tx + i % tw, ty + i / tw);
        let at = (y * w + x) * 4;
        out[at..at + 4].copy_from_slice(&p);
    };
    for ty in (0..h).step_by(64) {
        for tx in (0..w).step_by(64) {
            let tw = 64.min(w - tx);
            let th = 64.min(h - ty);
            let n = tw * th;
            let sub = c.u8()?;
            match sub {
                0 => {
                    for i in 0..n {
                        let p = c.cpixel()?;
                        put(&mut out, tx, ty, tw, i, p);
                    }
                }
                1 => {
                    let p = c.cpixel()?;
                    for i in 0..n {
                        put(&mut out, tx, ty, tw, i, p);
                    }
                }
                2..=16 => {
                    let size = sub as usize;
                    let mut pal = Vec::with_capacity(size);
                    for _ in 0..size {
                        pal.push(c.cpixel()?);
                    }
                    let bits = match size {
                        2 => 1,
                        3 | 4 => 2,
                        _ => 4,
                    };
                    let mask = (1u8 << bits) - 1;
                    // 每行按字节对齐，高位在前
                    for row in 0..th {
                        let mut byte = 0u8;
                        let mut left = 0;
                        for col in 0..tw {
                            if left == 0 {
                                byte = c.u8()?;
                                left = 8;
                            }
                            left -= bits;
                            let idx = ((byte >> left) & mask) as usize;
                            let p = *pal
                                .get(idx)
                                .ok_or_else(|| anyhow::anyhow!("ZRLE 调色板下标越界"))?;
                            put(&mut out, tx, ty, tw, row * tw + col, p);
                        }
                    }
                }
                128 => {
                    let mut i = 0;
                    while i < n {
                        let p = c.cpixel()?;
                        let run = c.run()?;
                        ensure!(i + run <= n, "ZRLE 游程超出分块");
                        for k in 0..run {
                            put(&mut out, tx, ty, tw, i + k, p);
                        }
                        i += run;
                    }
                }
                130..=255 => {
                    let size = sub as usize - 128;
                    let mut pal = Vec::with_capacity(size);
                    for _ in 0..size {
                        pal.push(c.cpixel()?);
                    }
                    let mut i = 0;
                    while i < n {
                        let b = c.u8()?;
                        let p = *pal
                            .get((b & 0x7f) as usize)
                            .ok_or_else(|| anyhow::anyhow!("ZRLE 调色板下标越界"))?;
                        let run = if b & 0x80 != 0 { c.run()? } else { 1 };
                        ensure!(i + run <= n, "ZRLE 游程超出分块");
                        for k in 0..run {
                            put(&mut out, tx, ty, tw, i + k, p);
                        }
                        i += run;
                    }
                }
                other => bail!("ZRLE 子编码 {other} 不存在（协议不同步）"),
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    /// 测试用：同一个压缩流，每段 sync flush（和服务端一样）
    pub(crate) struct Deflater(Compress);
    impl Deflater {
        pub fn new() -> Self {
            Deflater(Compress::new(Compression::default(), true))
        }
        pub fn chunk(&mut self, data: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(data.len() + 1024);
            let start = self.0.total_in();
            loop {
                let consumed = (self.0.total_in() - start) as usize;
                self.0
                    .compress_vec(&data[consumed..], &mut out, FlushCompress::Sync)
                    .unwrap();
                if (self.0.total_in() - start) as usize == data.len() && out.len() < out.capacity()
                {
                    return out;
                }
                out.reserve(64 << 10);
            }
        }
    }

    #[test]
    fn zlib_rects_share_one_stream() {
        let mut enc = Deflater::new();
        let mut dec = Decoders::default();
        for round in 0..3u8 {
            let px: Vec<u8> = (0..(5 * 3 * 4))
                .map(|i| (i as u8).wrapping_mul(round + 1))
                .collect();
            let got = dec.zlib(&enc.chunk(&px), 5, 3).unwrap();
            assert_eq!(got, px);
        }
        // 数据比矩形多：报错
        let mut enc = Deflater::new();
        let mut dec = Decoders::default();
        assert!(dec.zlib(&enc.chunk(&[0u8; 100]), 2, 2).is_err());
    }

    #[test]
    fn zrle_subencodings() {
        // 一个 66×2 的矩形：两块（64×2、2×2）
        let (w, h) = (66usize, 2usize);
        let red = [0u8, 0, 0xff];
        let blue = [0xffu8, 0, 0];
        let green = [0u8, 0xff, 0];
        let mut raw = vec![];
        // 第一块 64×2：调色板游程（2 色）：前 100 个红、后 28 个蓝
        raw.push(130);
        raw.extend(red);
        raw.extend(blue);
        raw.push(0x80);
        raw.push(99); // 游程 100 = 1 + 99
        raw.push(0x81);
        raw.push(27);
        // 第二块 2×2：调色板打包（2 色，1 位/像素，每行一字节）：行 0 = 绿红，行 1 = 红绿
        raw.push(2);
        raw.extend(green);
        raw.extend(red);
        raw.push(0b0100_0000);
        raw.push(0b1000_0000);
        let mut enc = Deflater::new();
        let mut dec = Decoders::default();
        let px = dec.zrle(&enc.chunk(&raw), w, h).unwrap();
        let at = |x: usize, y: usize| &px[(y * w + x) * 4..(y * w + x) * 4 + 3];
        assert_eq!(at(0, 0), red);
        assert_eq!(at(35, 1), red); // 第 99 个（1×64 + 35）
        assert_eq!(at(36, 1), blue);
        assert_eq!(at(64, 0), green);
        assert_eq!(at(65, 0), red);
        assert_eq!(at(64, 1), red);
        assert_eq!(at(65, 1), green);

        // 纯色 + 原样 + 普通游程，同一个流里的第二个矩形
        let mut raw = vec![1u8];
        raw.extend(blue); // 第一块纯色
        raw.push(0); // 第二块原样 2×2
        for p in [red, green, blue, red] {
            raw.extend(p);
        }
        let px = dec.zrle(&enc.chunk(&raw), w, h).unwrap();
        let at = |x: usize, y: usize| &px[(y * w + x) * 4..(y * w + x) * 4 + 3];
        assert_eq!(at(63, 1), blue);
        assert_eq!(at(65, 1), red);
        let mut raw = vec![128u8];
        raw.extend(green);
        raw.push(127); // 128 个
        raw.push(128);
        raw.extend(red);
        raw.push(3);
        let px = dec.zrle(&enc.chunk(&raw), w, h).unwrap();
        assert_eq!(&px[0..3], green);
        assert_eq!(&px[(w + 65) * 4..(w + 65) * 4 + 3], red);

        // 坏数据：游程超出分块
        let mut raw = vec![128u8];
        raw.extend(green);
        raw.push(200);
        raw.push(0);
        assert!(dec.zrle(&enc.chunk(&raw), 2, 2).is_err());
    }
}
