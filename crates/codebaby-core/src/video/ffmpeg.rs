//! ffmpeg 查找、参数与进程生命周期，以及录后处理（打码、关键帧）的命令构造。
//!
//! 约束：不给 ffmpeg 设独立进程组（D11 / R-9076）；停止顺序固定为
//! stdin 写 `q` → 等 q_timeout → SIGINT → 等 int_timeout → SIGKILL → wait。
use super::{PxRect, FFMPEG_ENV, STDERR_TAIL_LINES};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// `-version` / `-encoders` / `-list_devices` 的单次超时
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// 轮询子进程状态的间隔
const POLL: Duration = Duration::from_millis(10);

/// 正在录屏、尚未回收的 ffmpeg 的 pid（0 = 没有）。供第二次中断信号在 `_exit` 前通知它收尾（审查 m5）：
/// 第二次信号只发给 codebaby 时（如 `kill -INT` 连发两次），同组的 ffmpeg 收不到，会成为继续录屏的孤儿。
/// 回收子进程之前先摘掉登记，信号处理器不会把信号发给已被回收、可能被复用的 pid
static RECORDING_PID: AtomicI32 = AtomicI32::new(0);

/// 信号处理器专用（异步信号安全：只有原子读与 kill(2)）：给正在录屏的 ffmpeg 发 SIGINT，让它写完文件尾后退出
pub fn interrupt_recording() {
    let pid = RECORDING_PID.load(Ordering::SeqCst);
    #[cfg(unix)]
    if pid > 0 {
        // SAFETY: kill(2) 是异步信号安全的；pid 是尚未回收的子进程
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGINT);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// 摘掉登记（只摘自己的 pid）；返回之前是否登记着
fn forget_recording_pid(pid: u32) -> bool {
    RECORDING_PID
        .compare_exchange(pid as i32, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// `try_wait`，但回收前先摘掉登记，没退出再登记回去
fn try_wait_tracked(child: &mut Child) -> std::io::Result<Option<std::process::ExitStatus>> {
    let pid = child.id();
    let was = forget_recording_pid(pid);
    let r = child.try_wait();
    if was && matches!(r, Ok(None)) {
        RECORDING_PID.store(pid as i32, Ordering::SeqCst);
    }
    r
}

// ---------------------------------------------------------------- 查找与探测

/// 查找 ffmpeg：`CODEBABY_FFMPEG` → PATH 中的 `ffmpeg` → `/opt/homebrew/bin` → `/usr/local/bin`。
/// 环境变量设了但找不到时直接报错，不再往下找。
pub fn locate() -> Result<PathBuf, String> {
    locate_with(std::env::var(FFMPEG_ENV).ok().as_deref())
}

fn locate_with(env_value: Option<&str>) -> Result<PathBuf, String> {
    if let Some(v) = env_value.map(str::trim).filter(|v| !v.is_empty()) {
        let found = if v.contains(std::path::MAIN_SEPARATOR) {
            Some(PathBuf::from(v)).filter(|p| p.is_file())
        } else {
            crate::engine::cdp::which(v)
        };
        return found.ok_or_else(|| format!("找不到 ffmpeg（{FFMPEG_ENV}={v}）"));
    }
    if let Some(p) = crate::engine::cdp::which("ffmpeg") {
        return Ok(p);
    }
    for fixed in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"] {
        let p = PathBuf::from(fixed);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err("找不到 ffmpeg".to_string())
}

/// ffmpeg 能力：版本首行、视频编码器名、可录制的屏幕（avfoundation 设备编号, 设备名）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegCaps {
    pub version: String,
    pub encoders: Vec<String>,
    pub screens: Vec<(u32, String)>,
}

/// 探测 ffmpeg 能力（三条命令，各 10 s 超时）。
pub fn probe(ffmpeg: &Path) -> Result<FfmpegCaps> {
    let version = run_capture(ffmpeg, &["-hide_banner", "-version"], PROBE_TIMEOUT)?;
    let version = version
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_string();
    let encoders = run_capture(ffmpeg, &["-hide_banner", "-encoders"], PROBE_TIMEOUT)?;
    // 列设备的命令本身以非 0 退出（没有输入文件），属正常
    let devices = run_capture(
        ffmpeg,
        &[
            "-hide_banner",
            "-f",
            "avfoundation",
            "-list_devices",
            "true",
            "-i",
            "",
        ],
        PROBE_TIMEOUT,
    )?;
    Ok(FfmpegCaps {
        version,
        encoders: parse_encoders(&encoders),
        screens: parse_avfoundation_devices(&devices)
            .into_iter()
            .filter(|(_, n)| n.starts_with(SCREEN_PREFIX))
            .collect(),
    })
}

/// 运行命令并返回 stdout + stderr 合并文本；不看退出码；超时强杀并报错。
fn run_capture(ffmpeg: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    run_bounded(ffmpeg, &args, timeout, true, None).map(|(_, text)| text)
}

/// 子进程运行期间把 pid 登记在槽里：中断收尾据此杀掉后处理子进程。
/// 槽非零即表示该 pid 尚未被回收（Task 8 N5）：`run_bounded` 回收后立即清零，不等读线程结束；
/// Drop 只是兜底（例如 spawn 之后的 panic）
struct PidSlot<'a>(Option<&'a AtomicI32>);

impl PidSlot<'_> {
    fn clear(&self) {
        if let Some(s) = self.0 {
            s.store(0, Ordering::SeqCst);
        }
    }
}

impl Drop for PidSlot<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// 带超时的一次性运行：轮询到结束，超时强杀并 `wait` 回收；返回退出状态与输出文本
/// （`with_stdout` 时为 stdout + stderr，否则只有 stderr，stdout 丢弃）。
fn run_bounded(
    ffmpeg: &Path,
    args: &[String],
    timeout: Duration,
    with_stdout: bool,
    pid_slot: Option<&AtomicI32>,
) -> Result<(std::process::ExitStatus, String)> {
    let mut child = Command::new(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(if with_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("无法运行 ffmpeg：{}", ffmpeg.display()))?;
    // 声明在 child 之后：先于 child 析构，但所有返回路径在此之前都已 wait 回收
    let slot = PidSlot(pid_slot);
    if let Some(s) = pid_slot {
        s.store(child.id() as i32, Ordering::SeqCst);
    }
    let mut readers = Vec::new();
    if with_stdout {
        readers.push(drain(child.stdout.take().expect("piped")));
    }
    readers.push(drain(child.stderr.take().expect("piped")));
    let collect = |readers: Vec<JoinHandle<String>>| {
        readers
            .into_iter()
            .map(|r| r.join().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                // 已回收：立即清零，读线程可能还要等管道 EOF（孙进程拖着）
                slot.clear();
                break st;
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                // 强杀之后、回收之前清零：此刻 pid 仍属于它，中断收尾不会再去杀
                slot.clear();
                let _ = child.wait();
                return Err(e.into());
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            slot.clear();
            let _ = child.wait();
            let log = collect(readers);
            bail!(
                "ffmpeg 超过 {} 秒没有结束：{}",
                secs_text(timeout),
                tail_text(&log)
            );
        }
        std::thread::sleep(POLL);
    };
    Ok((status, collect(readers)))
}

fn drain<R: Read + Send + 'static>(mut r: R) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// 解析 `-encoders`：返回全部视频编码器名（行形如 ` V....D h264_videotoolbox   ...`）
pub fn parse_encoders(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let flags = it.next()?;
            let name = it.next()?;
            let ok = flags.len() == 6
                && flags.starts_with('V')
                && flags[1..]
                    .chars()
                    .all(|c| c == '.' || c.is_ascii_alphabetic())
                && name != "=";
            ok.then(|| name.to_string())
        })
        .collect()
}

const SCREEN_PREFIX: &str = "Capture screen ";

/// 解析 `-list_devices true -i ""` 的输出，只取 `AVFoundation video devices:` 段，
/// 返回 (设备编号, 设备名)。
pub fn parse_avfoundation_devices(text: &str) -> Vec<(u32, String)> {
    let mut in_video = false;
    let mut out = Vec::new();
    for line in text.lines() {
        // 去掉行首的 `[AVFoundation indev @ 0x…]`
        let body = match (line.find('['), line.find(']')) {
            (Some(0), Some(e)) => line[e + 1..].trim(),
            _ => line.trim(),
        };
        if body.contains("AVFoundation video devices") {
            in_video = true;
            continue;
        }
        if body.contains("AVFoundation audio devices") {
            in_video = false;
            continue;
        }
        if !in_video {
            continue;
        }
        let Some(rest) = body.strip_prefix('[') else {
            continue;
        };
        let Some((idx, name)) = rest.split_once(']') else {
            continue;
        };
        if let Ok(i) = idx.trim().parse::<u32>() {
            out.push((i, name.trim().to_string()));
        }
    }
    out
}

/// 视频编码器
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    VideoToolbox,
    X264,
}

/// 优先硬件 h264_videotoolbox，其次 libx264，都没有为 None
pub fn pick_encoder(caps: &FfmpegCaps) -> Option<Encoder> {
    let has = |n: &str| caps.encoders.iter().any(|e| e == n);
    if has("h264_videotoolbox") {
        Some(Encoder::VideoToolbox)
    } else if has("libx264") {
        Some(Encoder::X264)
    } else {
        None
    }
}

/// 优先 `Capture screen 0`，否则编号（名字里的数字）最小的 `Capture screen N`。
/// 返回的 u32 是 avfoundation 设备编号（`-i "<编号>:none"`），不一定等于屏幕序号。
pub fn pick_screen(caps: &FfmpegCaps) -> Option<(u32, String)> {
    let screen_no = |name: &str| name.strip_prefix(SCREEN_PREFIX)?.trim().parse::<u32>().ok();
    caps.screens
        .iter()
        .filter_map(|(i, n)| screen_no(n).map(|no| (no, *i, n)))
        .min_by_key(|(no, _, _)| *no)
        .map(|(_, i, n)| (i, n.clone()))
}

// ---------------------------------------------------------------- 参数

/// 录制参数
#[derive(Debug, Clone, PartialEq)]
pub struct RecordParams {
    pub screen_index: u32,
    pub fps: u32,
    pub crop: PxRect,
    pub out: (u32, u32),
    pub encoder: Encoder,
    pub output: PathBuf,
}

fn s(v: impl ToString) -> String {
    v.to_string()
}

fn encoder_args(encoder: Encoder, fps: u32) -> Vec<String> {
    let gop = s(fps * 2);
    match encoder {
        Encoder::VideoToolbox => vec![
            "-c:v",
            "h264_videotoolbox",
            "-b:v",
            "3M",
            "-realtime",
            "1",
            "-g",
            &gop,
        ],
        Encoder::X264 => vec![
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-g", &gop,
        ],
    }
    .into_iter()
    .map(String::from)
    .collect()
}

/// 录制与打码共用的输出段：编码器参数 + 像素格式 + faststart + 无音频 + mp4 容器
fn output_tail(encoder: Encoder, fps: u32) -> Vec<String> {
    let mut a = encoder_args(encoder, fps);
    a.extend(
        [
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
            "-an",
            "-f",
            "mp4",
        ]
        .map(String::from),
    );
    a
}

/// D10：录制参数
pub fn record_args(p: &RecordParams) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner",
        "-nostats",
        "-loglevel",
        "warning",
        "-progress",
        "pipe:1",
        "-stats_period",
        "0.1",
        "-f",
        "avfoundation",
        "-capture_cursor",
        "1",
        "-framerate",
    ]
    .iter()
    .map(|x| x.to_string())
    .collect();
    a.push(s(p.fps));
    a.push("-i".into());
    a.push(format!("{}:none", p.screen_index));
    a.push("-vf".into());
    a.push(format!(
        "crop={}:{}:{}:{},scale={}:{},format=yuv420p",
        p.crop.w, p.crop.h, p.crop.x, p.crop.y, p.out.0, p.out.1
    ));
    a.extend(["-fps_mode", "cfr", "-r"].map(String::from));
    a.push(s(p.fps));
    a.extend(output_tail(p.encoder, p.fps));
    a.push("-y".into());
    a.push(p.output.to_string_lossy().into_owned());
    a
}

/// 一块要打黑的区域与时间窗（视频毫秒）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaskBox {
    pub rect: PxRect,
    pub start_ms: u64,
    pub end_ms: u64,
}

fn secs(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// 时间区间（视频毫秒，闭区间）→ 分块的 ffmpeg 时间表达式（`enable` / `select` 用）。
/// 先排序并合并重叠或相接的区间；每个区间一项 `between(t,a,b)`，止点到达段尾 `end_ms` 的写成 `gte(t,a)`
/// （成片末帧的 pts 可能因舍入超过 mvhd 时长，m-1）；每块至多 [`EXPR_TERMS_LIMIT`] 项用 `+` 连接
/// （ffmpeg 8.1.1 单个表达式超过 100 项即初始化失败，C-1）
pub fn time_span_exprs(spans: &[(u64, u64)], end_ms: u64) -> Vec<String> {
    let terms: Vec<String> = super::package::widen_spans(spans, 0)
        .into_iter()
        .map(|(from, to)| {
            if to >= end_ms {
                format!("gte(t,{})", secs(from))
            } else {
                format!("between(t,{},{})", secs(from), secs(to))
            }
        })
        .collect();
    terms
        .chunks(super::EXPR_TERMS_LIMIT)
        .map(|c| c.join("+"))
        .collect()
}

/// 打码与整帧涂黑（D1：同一遍重编码）：对每个框串一个 drawbox，`blackouts`（[`time_span_exprs`] 的分块）
/// 每块再串一个全画面黑色填充的 drawbox；重新编码（参数同录制），输出带 faststart。
pub fn mask_args(
    input: &Path,
    output: &Path,
    boxes: &[MaskBox],
    blackouts: &[String],
    encoder: Encoder,
    fps: u32,
) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-nostats", "-loglevel", "error", "-y", "-i"]
        .map(String::from)
        .to_vec();
    a.push(input.to_string_lossy().into_owned());
    let mut chain: Vec<String> = boxes
        .iter()
        .map(|b| {
            format!(
                "drawbox=x={}:y={}:w={}:h={}:color=black@1:t=fill:enable='between(t,{},{})'",
                b.rect.x,
                b.rect.y,
                b.rect.w,
                b.rect.h,
                secs(b.start_ms),
                secs(b.end_ms)
            )
        })
        .collect();
    chain.extend(
        blackouts
            .iter()
            .map(|e| format!("drawbox=x=0:y=0:w=iw:h=ih:color=black@1:t=fill:enable='{e}'")),
    );
    if !chain.is_empty() {
        a.push("-vf".into());
        a.push(chain.join(","));
    }
    a.extend(["-fps_mode", "cfr", "-r"].map(String::from));
    a.push(s(fps));
    a.extend(output_tail(encoder, fps));
    a.push(output.to_string_lossy().into_owned());
    a
}

/// 长边不超过 `max`、保持比例、宽高取偶数的尺寸（至少 2）。
pub fn fit_long_side(w: u32, h: u32, max: u32) -> (u32, u32) {
    let even = |v: u64| ((v & !1).max(2)) as u32;
    let (w64, h64, max64) = (w as u64, h as u64, max as u64);
    let long = w64.max(h64);
    if long <= max64 || long == 0 {
        return (even(w64), even(h64));
    }
    let scaled = |v: u64| (v * max64 + long / 2) / long;
    if w64 >= h64 {
        (even(max64), even(scaled(h64)))
    } else {
        (even(scaled(w64)), even(max64))
    }
}

fn frame_log_args(
    video: &Path,
    filter: String,
    extra: &[String],
    out_pattern: &Path,
) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-nostats", "-loglevel", "info", "-y", "-i"]
        .map(String::from)
        .to_vec();
    a.push(video.to_string_lossy().into_owned());
    a.push("-vf".into());
    a.push(filter);
    a.extend(["-fps_mode", "vfr", "-q:v", "3"].map(String::from));
    a.extend(extra.iter().cloned());
    a.push(out_pattern.to_string_lossy().into_owned());
    a
}

/// 第一遍：按计划帧号抽取（`select='eq(n,k1)+eq(n,k2)+…'`）。ffmpeg 8.1.1 单个表达式不分组超过 100 项即
/// 初始化失败：超过 [`EXPR_TERMS_LIMIT`] 帧时每块加括号分组再用 `+` 连起来（实测 300 帧一遍通过），
/// 仍是一个 select、一遍抽完，输出按帧号升序与计划一一对应。顶层组数至多 `KEYFRAME_LIMIT / EXPR_TERMS_LIMIT`
pub fn step_frame_args(
    video: &Path,
    frames: &[u64],
    size: (u32, u32),
    out_pattern: &Path,
) -> Vec<String> {
    let terms: Vec<String> = frames.iter().map(|n| format!("eq(n,{n})")).collect();
    let sel = match terms.len() {
        0 => "0".to_string(),
        n if n <= super::EXPR_TERMS_LIMIT => terms.join("+"),
        _ => terms
            .chunks(super::EXPR_TERMS_LIMIT)
            .map(|c| format!("({})", c.join("+")))
            .collect::<Vec<_>>()
            .join("+"),
    };
    let filter = format!("select='{sel}',scale={}:{},showinfo", size.0, size.1);
    frame_log_args(video, filter, &[], out_pattern)
}

/// 第二遍：场景变化帧，限最小间隔与总数。`exclude`（[`time_span_exprs`] 的分块）里的时刻在场景判定之前
/// 就被丢掉（I-1）：涂黑边界不会被当成场景变化、占用配额与最小间隔。
pub fn scene_frame_args(
    video: &Path,
    threshold: f64,
    min_gap_ms: u64,
    max: usize,
    size: (u32, u32),
    out_pattern: &Path,
    exclude: &[String],
) -> Vec<String> {
    let skip: String = exclude
        .iter()
        .map(|e| format!("select='not({e})',"))
        .collect();
    let filter = format!(
        "{skip}select='gt(scene,{threshold})*(isnan(prev_selected_t)+gte(t-prev_selected_t,{}))',scale={}:{},showinfo",
        secs(min_gap_ms),
        size.0,
        size.1
    );
    frame_log_args(
        video,
        filter,
        &["-frames:v".to_string(), s(max)],
        out_pattern,
    )
}

/// 解析 showinfo 日志里每帧的 `pts_time`，换算成视频毫秒（四舍五入）。
pub fn parse_showinfo_times(stderr: &str) -> Vec<u64> {
    stderr
        .lines()
        .filter(|l| l.contains("showinfo"))
        .filter_map(|l| {
            let rest = &l[l.find("pts_time:")? + "pts_time:".len()..];
            let tok = rest.split_whitespace().next()?;
            let v: f64 = tok.parse().ok()?;
            (v.is_finite() && v >= 0.0).then(|| (v * 1000.0).round() as u64)
        })
        .collect()
}

/// 运行一条一次性 ffmpeg 命令到结束；超时强杀。失败报错带 stderr 末尾。
/// 失败或超时被杀时，半成品输出文件由调用方负责删除（本函数不碰输出路径）。
pub fn run_to_completion(ffmpeg: &Path, args: &[String], timeout: Duration) -> Result<()> {
    run_to_completion_log(ffmpeg, args, timeout).map(|_| ())
}

/// 同 [`run_to_completion_log`]，运行期间把子进程 pid 登记在 `pid_slot`（结束、回收后清零）
pub fn run_to_completion_log_tracked(
    ffmpeg: &Path,
    args: &[String],
    timeout: Duration,
    pid_slot: &AtomicI32,
) -> Result<String> {
    let (status, log) = run_bounded(ffmpeg, args, timeout, false, Some(pid_slot))?;
    if !status.success() {
        bail!("ffmpeg 失败（{status}）：{}", tail_text(&log));
    }
    Ok(log)
}

/// ffmpeg 输出一帧都没有时的报错（8.x：图片序列输出没收到任何帧）
const NOTHING_WRITTEN: &str = "Nothing was written into output file";

/// 场景帧那一遍专用：同 [`run_to_completion_log_tracked`]，但 select 一帧都没选中时
/// ffmpeg 以非零退出并报 [`NOTHING_WRITTEN`]，这不是故障，返回日志（里面没有 showinfo 行，即没有帧）。
/// 步骤帧那一遍不得用它：计划帧都在成片内，同样的报错可能是输入截断等真实故障，用 [`run_to_completion_log_tracked`]
pub fn run_scene_frames_log_tracked(
    ffmpeg: &Path,
    args: &[String],
    timeout: Duration,
    pid_slot: &AtomicI32,
) -> Result<String> {
    let (status, log) = run_bounded(ffmpeg, args, timeout, false, Some(pid_slot))?;
    if !status.success() && !log.contains(NOTHING_WRITTEN) {
        bail!("ffmpeg 失败（{status}）：{}", tail_text(&log));
    }
    Ok(log)
}

/// 同 [`run_to_completion`]，成功时返回 stderr 全文（关键帧抽取要读 showinfo）。
pub fn run_to_completion_log(ffmpeg: &Path, args: &[String], timeout: Duration) -> Result<String> {
    let (status, log) = run_bounded(ffmpeg, args, timeout, false, None)?;
    if !status.success() {
        bail!("ffmpeg 失败（{status}）：{}", tail_text(&log));
    }
    Ok(log)
}

/// 时长按实际秒数显示（1.5 s 不显示成「1 秒」）：整秒不带小数，其余保留到毫秒、去掉末尾的 0
fn secs_text(d: Duration) -> String {
    let ms = d.as_millis();
    if ms.is_multiple_of(1000) {
        (ms / 1000).to_string()
    } else {
        format!("{}.{:03}", ms / 1000, ms % 1000)
            .trim_end_matches('0')
            .to_string()
    }
}

fn tail_text(log: &str) -> String {
    let lines: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty()).collect();
    let from = lines.len().saturating_sub(STDERR_TAIL_LINES);
    lines[from..].join(" | ")
}

// ---------------------------------------------------------------- 录制进程

/// 当前墙钟（Unix 毫秒）
pub fn now_wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Default)]
struct Shared {
    /// 首个 `frame >= 1` 的 progress 块到达时的墙钟，以及该块的 out_time_us
    ready: Mutex<Option<(u64, i64)>>,
    tail: Mutex<VecDeque<String>>,
}

/// 停止结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopInfo {
    /// 写入 `q` 的墙钟（Unix 毫秒）
    pub q_sent_wall_ms: u64,
    /// 退出码；被信号杀死时为 None
    pub exit: Option<i32>,
    /// 升级到了哪一级：`"SIGINT"` 或 `"SIGKILL"`；`q` 即正常退出为 None
    pub escalated: Option<&'static str>,
}

/// 正在运行的 ffmpeg 录制进程
pub struct FfmpegProcess {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    shared: Arc<Shared>,
    readers: Vec<JoinHandle<()>>,
    stopped: Option<StopInfo>,
    /// 测试注入：让 `wait_step` 报错，验证出错路径仍然强杀回收
    #[cfg(test)]
    inject_wait_error: bool,
}

impl FfmpegProcess {
    /// 启动并等到就绪（progress 里出现 `frame >= 1`）。不设进程组。
    /// 超时或提前退出：强杀、回收，并返回带 stderr 末尾的错误。
    pub fn start(ffmpeg: &Path, args: &[String], ready_timeout: Duration) -> Result<Self> {
        let mut child = Command::new(ffmpeg)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("无法启动 ffmpeg：{}", ffmpeg.display()))?;
        let shared = Arc::new(Shared::default());
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let sh = shared.clone();
        let out_reader = std::thread::spawn(move || read_progress(stdout, &sh));
        let sh = shared.clone();
        let err_reader = std::thread::spawn(move || read_stderr(stderr, &sh));
        let mut p = FfmpegProcess {
            stdin: child.stdin.take(),
            child: Some(child),
            shared,
            readers: vec![out_reader, err_reader],
            stopped: None,
            #[cfg(test)]
            inject_wait_error: false,
        };
        let deadline = Instant::now() + ready_timeout;
        let why = loop {
            if p.shared.ready.lock().map(|r| r.is_some()).unwrap_or(false) {
                if let Some(c) = p.child.as_ref() {
                    RECORDING_PID.store(c.id() as i32, Ordering::SeqCst);
                }
                return Ok(p);
            }
            if let Some(st) = p.child.as_mut().and_then(|c| c.try_wait().ok().flatten()) {
                break format!("ffmpeg 在出第一帧前就退出了（{st}）");
            }
            if Instant::now() >= deadline {
                break format!("ffmpeg {} 秒内没有出第一帧", secs_text(ready_timeout));
            }
            std::thread::sleep(POLL);
        };
        p.kill_and_reap();
        let tail = p.stderr_tail().join(" | ");
        Err(anyhow!("{why}：{tail}"))
    }

    /// 首个 progress 块（frame >= 1）到达的墙钟（Unix 毫秒）
    pub fn ready_wall_ms(&self) -> u64 {
        self.shared
            .ready
            .lock()
            .ok()
            .and_then(|r| *r)
            .map(|(w, _)| w)
            .unwrap_or(0)
    }

    /// 首个 progress 块的 `out_time_us`
    pub fn first_out_time_us(&self) -> i64 {
        self.shared
            .ready
            .lock()
            .ok()
            .and_then(|r| *r)
            .map(|(_, o)| o)
            .unwrap_or(0)
    }

    /// 进程是否仍在运行
    pub fn alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(try_wait_tracked(c), Ok(None)),
            None => false,
        }
    }

    /// D11 顺序停止：写 `q` → 等 q_timeout → SIGINT → 等 int_timeout → SIGKILL → wait。
    /// 写 `q` 遇 EPIPE（进程已退出）忽略；返回前一定已 `wait` 回收。
    pub fn stop(&mut self, q_timeout: Duration, int_timeout: Duration) -> Result<StopInfo> {
        if let Some(info) = &self.stopped {
            return Ok(info.clone());
        }
        if self.child.is_none() {
            bail!("ffmpeg 进程不存在");
        }
        let q_sent_wall_ms = now_wall_ms();
        let mut escalated = None;
        match self.escalate(q_timeout, int_timeout, &mut escalated) {
            Ok(status) => {
                // 保持 stdin 到进程回收之后才关闭，避免 EOF 抢在 `q` 之前改变 ffmpeg 行为
                self.child = None;
                self.stdin = None;
                self.join_readers();
                let info = StopInfo {
                    q_sent_wall_ms,
                    exit: status.code(),
                    escalated,
                };
                self.stopped = Some(info.clone());
                Ok(info)
            }
            Err(e) => {
                // 任何出错路径都必须强杀并回收，不能留下仍在录屏的进程
                self.kill_and_reap();
                Err(e)
            }
        }
    }

    /// 按 D11 逐级升级直到进程退出；`self.child` 在这里保持不动，出错由调用方兜底回收。
    fn escalate(
        &mut self,
        q_timeout: Duration,
        int_timeout: Duration,
        escalated: &mut Option<&'static str>,
    ) -> Result<std::process::ExitStatus> {
        if let Some(stdin) = self.stdin.as_mut() {
            let _ = stdin.write_all(b"q");
            let _ = stdin.flush();
        }
        if let Some(st) = self.wait_step(q_timeout)? {
            return Ok(st);
        }
        *escalated = Some("SIGINT");
        if let Some(c) = self.child.as_ref() {
            send_sigint(c);
        }
        if let Some(st) = self.wait_step(int_timeout)? {
            return Ok(st);
        }
        *escalated = Some("SIGKILL");
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| anyhow!("ffmpeg 进程不存在"))?;
        let _ = child.kill();
        forget_recording_pid(child.id());
        Ok(child.wait()?)
    }

    fn wait_step(&mut self, timeout: Duration) -> Result<Option<std::process::ExitStatus>> {
        #[cfg(test)]
        if self.inject_wait_error {
            bail!("注入的 wait 失败");
        }
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| anyhow!("ffmpeg 进程不存在"))?;
        wait_for(child, timeout)
    }

    /// stderr 末 `STDERR_TAIL_LINES` 行
    pub fn stderr_tail(&self) -> Vec<String> {
        self.shared
            .tail
            .lock()
            .map(|t| t.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut c) = self.child.take() {
            forget_recording_pid(c.id());
            let _ = c.kill();
            let _ = c.wait();
        }
        self.stdin = None;
        self.join_readers();
    }

    fn join_readers(&mut self) {
        for r in self.readers.drain(..) {
            let _ = r.join();
        }
    }
}

impl Drop for FfmpegProcess {
    /// 兜底：任何路径丢弃句柄都不能留下仍在录屏的 ffmpeg。
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn wait_for(child: &mut Child, timeout: Duration) -> Result<Option<std::process::ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(st) = try_wait_tracked(child)? {
            return Ok(Some(st));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(unix)]
fn send_sigint(child: &Child) {
    // SAFETY: kill(2) 只读整数参数；pid 来自仍未被回收的子进程。
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
}

#[cfg(not(unix))]
fn send_sigint(_child: &Child) {}

fn read_lines<R: Read>(r: R, mut f: impl FnMut(&str)) {
    let mut r = BufReader::new(r);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => f(String::from_utf8_lossy(&buf).trim_end()),
        }
    }
}

/// 解析 `-progress` 块：`key=value` 行，以 `progress=` 行结束一个块。
fn read_progress<R: Read>(r: R, shared: &Shared) {
    let (mut frame, mut out_us) = (0u64, None::<i64>);
    read_lines(r, |line| {
        let Some((k, v)) = line.split_once('=') else {
            return;
        };
        match k.trim() {
            "frame" => frame = v.trim().parse().unwrap_or(0),
            "out_time_us" => out_us = v.trim().parse().ok(), // `N/A` 记为未知
            "progress" => {
                // out_time_us 未知（`N/A`）的块不算就绪，等下一个能解析的块，避免锚点偏成 0
                if let (true, Some(us)) = (frame >= 1, out_us) {
                    if let Ok(mut ready) = shared.ready.lock() {
                        ready.get_or_insert((now_wall_ms(), us));
                    }
                }
                frame = 0;
                out_us = None;
            }
            _ => {}
        }
    });
}

fn read_stderr<R: Read>(r: R, shared: &Shared) {
    read_lines(r, |line| {
        if line.trim().is_empty() {
            return;
        }
        if let Ok(mut t) = shared.tail.lock() {
            if t.len() >= STDERR_TAIL_LINES {
                t.pop_front();
            }
            t.push_back(line.to_string());
        }
    });
}

/// 测试辅助：bash 假 ffmpeg（供 Task 8 的会话测试复用）。
#[cfg(test)]
#[cfg(unix)]
pub(crate) mod fake {
    use std::path::{Path, PathBuf};

    pub const ENCODERS: &str = "Encoders:\n V..... = Video\n A..... = Audio\n ------\n V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)\n V....D h264_videotoolbox    VideoToolbox H.264 Encoder (codec h264)\n A....D aac                  AAC (Advanced Audio Coding)\n";
    pub const DEVICES: &str = "[AVFoundation indev @ 0x1] AVFoundation video devices:\n[AVFoundation indev @ 0x1] [0] FaceTime Camera\n[AVFoundation indev @ 0x1] [1] Capture screen 0\n[AVFoundation indev @ 0x1] AVFoundation audio devices:\n[AVFoundation indev @ 0x1] [0] Microphone\n";

    /// 是否能跑假 ffmpeg（需要 /bin/bash）
    pub fn available() -> bool {
        Path::new("/bin/bash").is_file()
    }

    /// 假 ffmpeg：按参数分派。录制模式把 argv 写到旁边的 `argv.txt`，每 0.2 s 打一个 progress 块，
    /// 读到 stdin 的 `q` 后写一个带 ftyp + moov/mvhd 的最小 MP4（duration = 已运行毫秒）并退出。
    /// `FAKE_FFMPEG_MODE`：normal | ignore_q | ignore_all | die_after_ready | never_ready | mask_fail。
    pub struct FakeFfmpeg {
        dir: tempfile::TempDir,
        pub path: PathBuf,
    }

    impl FakeFfmpeg {
        /// `mode` 写进脚本作为缺省，环境变量 `FAKE_FFMPEG_MODE` 仍可覆盖（并行测试用缺省，不碰环境）。
        pub fn new(mode: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("ffmpeg");
            let script = SCRIPT.replace("@MODE@", mode);
            std::fs::write(&path, script).expect("write fake");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            FakeFfmpeg { dir, path }
        }

        pub fn dir(&self) -> &Path {
            self.dir.path()
        }

        /// 录制模式记下的假 ffmpeg 自身 pid（`$$`）
        pub fn pid(&self) -> i32 {
            let t = std::time::Instant::now();
            loop {
                if let Ok(s) = std::fs::read_to_string(self.dir.path().join("pid.txt")) {
                    if let Ok(p) = s.trim().parse() {
                        return p;
                    }
                }
                assert!(t.elapsed().as_secs() < 5, "假 ffmpeg 没有写出 pid.txt");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }

        /// 该 pid 已被回收（kill(pid, 0) == ESRCH；僵尸进程仍会返回 0）
        pub fn assert_reaped(&self) {
            let pid = self.pid();
            // SAFETY: 信号 0 只探测进程是否存在。
            let r = unsafe { libc::kill(pid, 0) };
            let err = std::io::Error::last_os_error().raw_os_error();
            assert!(
                r == -1 && err == Some(libc::ESRCH),
                "pid {pid} 未回收：r={r} errno={err:?}"
            );
        }

        /// 录制模式记下的 argv（每个参数一行）
        pub fn argv(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("argv.txt"))
                .unwrap_or_default()
                .lines()
                .map(String::from)
                .collect()
        }
    }

    const SCRIPT: &str = r##"#!/bin/bash
dir="$(cd "$(dirname "$0")" && pwd)"
mode="${FAKE_FFMPEG_MODE:-@MODE@}"
has() { for a in "$@"; do [ "$a" = "$WANT" ] && return 0; done; return 1; }
args=("$@")
last="${args[$(( ${#args[@]} - 1 ))]}"
for a in "$@"; do
  case "$a" in
    -version) echo "ffmpeg version 8.1.1-fake Copyright (c) the fake authors"; echo "built with fake bash"; exit 0 ;;
    -encoders) if [ -f "$dir/encoders.txt" ]; then cat "$dir/encoders.txt"; else printf '%s' "$FAKE_ENCODERS"; fi; exit 0 ;;
    -list_devices) if [ -f "$dir/devices.txt" ]; then cat "$dir/devices.txt" >&2; else printf '%s' "$FAKE_DEVICES" >&2; fi; exit 1 ;;
  esac
done
be32() { printf "\\x$(printf %02x $(( ($1 >> 24) & 255 )))\\x$(printf %02x $(( ($1 >> 16) & 255 )))\\x$(printf %02x $(( ($1 >> 8) & 255 )))\\x$(printf %02x $(( $1 & 255 )))"; }
write_mp4() {
  local dur=$1 out=$2
  { be32 20; printf 'ftypisom'; be32 512; printf 'isom'
    be32 116; printf 'moov'
    be32 108; printf 'mvhd'; be32 0; be32 0; be32 0; be32 1000; be32 "$dur"
    head -c 80 /dev/zero
    be32 8; printf 'mdat'; } > "$out"
}
# 打码模式
case " $* " in *drawbox*)
  if [ "$mode" = mask_fail ]; then echo "Error: fake mask failure" >&2; exit 1; fi
  inp=""; prev=""
  for a in "$@"; do [ "$prev" = "-i" ] && inp="$a"; prev="$a"; done
  cp "$inp" "$last"; exit $? ;;
esac
# 关键帧模式
case " $* " in *showinfo*)
  n="${FAKE_FRAMES:-3}"
  i=0
  while [ $i -lt $n ]; do
    f=$(printf "$last" $((i + 1))); : > "$f"
    echo "[Parsed_showinfo_2 @ 0x1] n:   $i pts:  $((i * 5)) pts_time:$(( i / 2 )).$(( (i % 2) * 5 ))00 duration: 1" >&2
    i=$((i + 1))
  done
  exit 0 ;;
esac
# 录制模式
printf '%s\n' "$@" > "$dir/argv.txt"
echo $$ > "$dir/pid.txt"
[ "$mode" = never_ready ] && { trap '' INT; while true; do sleep 0.1; done; }
[ "$mode" = ignore_all ] && trap '' INT TERM
[ "$mode" = ignore_q ] && trap '' TERM
rm -f "$dir/q.flag"
( read -n 1 c; [ "$c" = q ] && touch "$dir/q.flag"; while read -r -n 1 c; do :; done ) <&0 >/dev/null 2>&1 &
reader=$!
finish() { kill $reader 2>/dev/null; write_mp4 $(( tick * 200 )) "$last"; exit 0; }
[ "$mode" = ignore_q ] || [ "$mode" = normal ] || [ "$mode" = die_after_ready ] && trap 'finish' INT
tick=0
while true; do
  printf 'frame=%d\nfps=5.00\nout_time_us=%d\nprogress=continue\n' $((tick + 1)) $((tick * 200000))
  if [ "$mode" = die_after_ready ] && [ $tick -ge 1 ]; then echo "fake: encoder crashed" >&2; exit 1; fi
  if [ -f "$dir/q.flag" ] && [ "$mode" = normal -o "$mode" = die_after_ready ]; then finish; fi
  sleep 0.2 & wait $!
  tick=$((tick + 1))
done
"##;
}

#[cfg(test)]
mod tests {
    use super::*;

    // 真实 `ffmpeg -hide_banner -f avfoundation -list_devices true -i ""` 形态（本机 ffmpeg 8.1.1）
    const DEVICES_REAL: &str = "\
[AVFoundation indev @ 0xb8cc58140] AVFoundation video devices:
[AVFoundation indev @ 0xb8cc58140] [0] MacBook Pro Camera
[AVFoundation indev @ 0xb8cc58140] [1] MacBook Pro Desk View Camera
[AVFoundation indev @ 0xb8cc58140] [2] Capture screen 0
[AVFoundation indev @ 0xb8cc58140] AVFoundation audio devices:
[AVFoundation indev @ 0xb8cc58140] [0] MacBook Pro Microphone
[in#0 @ 0xb8cc58000] Error opening input: Input/output error
Error opening input file .
Error opening input files: Input/output error
";
    const DEVICES_TWO_SCREENS: &str = "\
[AVFoundation indev @ 0x1] AVFoundation video devices:
[AVFoundation indev @ 0x1] [0] FaceTime HD Camera
[AVFoundation indev @ 0x1] [1] Capture screen 1
[AVFoundation indev @ 0x1] [2] Capture screen 0
[AVFoundation indev @ 0x1] AVFoundation audio devices:
[AVFoundation indev @ 0x1] [0] [Fake Mic] with brackets
";
    const DEVICES_CAMERA_ONLY: &str = "\
[AVFoundation indev @ 0x1] AVFoundation video devices:
[AVFoundation indev @ 0x1] [0] FaceTime HD Camera
[AVFoundation indev @ 0x1] AVFoundation audio devices:
[AVFoundation indev @ 0x1] [0] Capture screen 7
";
    const DEVICES_NONE: &str = "\
[AVFoundation indev @ 0x1] AVFoundation video devices:
[AVFoundation indev @ 0x1] AVFoundation audio devices:
";

    fn caps(encoders: &[&str], screens: &[(u32, &str)]) -> FfmpegCaps {
        FfmpegCaps {
            version: "ffmpeg version x".into(),
            encoders: encoders.iter().map(|s| s.to_string()).collect(),
            screens: screens.iter().map(|(i, n)| (*i, n.to_string())).collect(),
        }
    }

    #[test]
    fn parse_devices_real_output() {
        let d = parse_avfoundation_devices(DEVICES_REAL);
        assert_eq!(
            d,
            vec![
                (0, "MacBook Pro Camera".to_string()),
                (1, "MacBook Pro Desk View Camera".to_string()),
                (2, "Capture screen 0".to_string()),
            ]
        );
    }

    #[test]
    fn parse_devices_only_video_section() {
        assert!(parse_avfoundation_devices(DEVICES_NONE).is_empty());
        // 音频段里的 "Capture screen 7" 不能算屏幕
        let d = parse_avfoundation_devices(DEVICES_CAMERA_ONLY);
        assert_eq!(d, vec![(0, "FaceTime HD Camera".to_string())]);
        let d = parse_avfoundation_devices(DEVICES_TWO_SCREENS);
        assert_eq!(d.len(), 3);
        assert!(parse_avfoundation_devices("").is_empty());
    }

    #[test]
    fn parse_encoders_real_lines() {
        let text = " Encoders:\n V..... = Video\n A..... = Audio\n ------\n \
V....D libx264              libx264 H.264 / AVC (codec h264)\n \
V....D h264_videotoolbox    VideoToolbox H.264 Encoder (codec h264)\n \
A....D aac                  AAC (Advanced Audio Coding)\n S..... srt  SubRip\n";
        assert_eq!(parse_encoders(text), vec!["libx264", "h264_videotoolbox"]);
        assert!(parse_encoders("").is_empty());
    }

    #[test]
    fn pick_encoder_prefers_videotoolbox() {
        assert_eq!(
            pick_encoder(&caps(&["libx264", "h264_videotoolbox"], &[])),
            Some(Encoder::VideoToolbox)
        );
        assert_eq!(pick_encoder(&caps(&["libx264"], &[])), Some(Encoder::X264));
        assert_eq!(pick_encoder(&caps(&["mpeg4"], &[])), None);
    }

    #[test]
    fn pick_screen_prefers_screen_zero_then_lowest() {
        // 设备编号 2 才是 Capture screen 0（前面有摄像头）
        let c = caps(&[], &[(3, "Capture screen 1"), (2, "Capture screen 0")]);
        assert_eq!(pick_screen(&c), Some((2, "Capture screen 0".to_string())));
        let c = caps(&[], &[(5, "Capture screen 2"), (4, "Capture screen 1")]);
        assert_eq!(pick_screen(&c), Some((4, "Capture screen 1".to_string())));
        assert_eq!(pick_screen(&caps(&[], &[])), None);
        assert_eq!(pick_screen(&caps(&[], &[(0, "FaceTime HD Camera")])), None);
    }

    fn params(encoder: Encoder) -> RecordParams {
        RecordParams {
            screen_index: 2,
            fps: 10,
            crop: PxRect {
                x: 100,
                y: 200,
                w: 2000,
                h: 1200,
            },
            out: (1280, 768),
            encoder,
            output: PathBuf::from("/out/.recording.mp4"),
        }
    }

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn record_args_videotoolbox_exact() {
        let expected = v(&[
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "warning",
            "-progress",
            "pipe:1",
            "-stats_period",
            "0.1",
            "-f",
            "avfoundation",
            "-capture_cursor",
            "1",
            "-framerate",
            "10",
            "-i",
            "2:none",
            "-vf",
            "crop=2000:1200:100:200,scale=1280:768,format=yuv420p",
            "-fps_mode",
            "cfr",
            "-r",
            "10",
            "-c:v",
            "h264_videotoolbox",
            "-b:v",
            "3M",
            "-realtime",
            "1",
            "-g",
            "20",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
            "-an",
            "-f",
            "mp4",
            "-y",
            "/out/.recording.mp4",
        ]);
        assert_eq!(record_args(&params(Encoder::VideoToolbox)), expected);
    }

    #[test]
    fn record_args_x264_exact() {
        let a = record_args(&params(Encoder::X264));
        let i = a.iter().position(|x| x == "-c:v").unwrap();
        assert_eq!(
            &a[i..i + 8],
            v(&["-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-g", "20"]).as_slice()
        );
        assert!(!a.contains(&"-realtime".to_string()));
        assert!(!a.contains(&"-nostdin".to_string()), "-nostdin 会让 q 失效");
        assert_eq!(a.last().unwrap(), "/out/.recording.mp4");
    }

    #[test]
    fn mask_args_two_boxes_filter_text() {
        let boxes = [
            MaskBox {
                rect: PxRect {
                    x: 10,
                    y: 20,
                    w: 300,
                    h: 40,
                },
                start_ms: 1200,
                end_ms: 3456,
            },
            MaskBox {
                rect: PxRect {
                    x: 0,
                    y: 5,
                    w: 64,
                    h: 8,
                },
                start_ms: 0,
                end_ms: 100,
            },
        ];
        let a = mask_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &boxes,
            &[],
            Encoder::X264,
            10,
        );
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert_eq!(
            vf,
            "drawbox=x=10:y=20:w=300:h=40:color=black@1:t=fill:enable='between(t,1.200,3.456)',\
drawbox=x=0:y=5:w=64:h=8:color=black@1:t=fill:enable='between(t,0.000,0.100)'"
        );
        assert!(a.windows(2).any(|w| w == ["-i", "in.mp4"]));
        assert!(a.windows(2).any(|w| w == ["-movflags", "+faststart"]));
        assert!(a.contains(&"libx264".to_string()));
        assert_eq!(a.last().unwrap(), "out.mp4");
    }

    /// D1 / AC1：涂黑区间并集 → 一个全画面黑色填充的 drawbox，接在打码框之后，同一遍重编码
    #[test]
    fn mask_args_blackouts_fill_whole_frame() {
        let boxes = [MaskBox {
            rect: PxRect {
                x: 10,
                y: 20,
                w: 300,
                h: 40,
            },
            start_ms: 1200,
            end_ms: 3456,
        }];
        let vf_of = |a: &[String]| a[a.iter().position(|x| x == "-vf").unwrap() + 1].clone();
        let a = mask_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &boxes,
            &time_span_exprs(&[(0, 1_500), (9_000, 12_345)], 60_000),
            Encoder::X264,
            10,
        );
        assert_eq!(
            vf_of(&a),
            "drawbox=x=10:y=20:w=300:h=40:color=black@1:t=fill:enable='between(t,1.200,3.456)',\
drawbox=x=0:y=0:w=iw:h=ih:color=black@1:t=fill:enable='between(t,0.000,1.500)+between(t,9.000,12.345)'"
        );
        assert_eq!(a.iter().filter(|x| *x == "-vf").count(), 1, "只有一遍滤镜");
        // 只有涂黑、没有打码框
        let a = mask_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &[],
            &time_span_exprs(&[(250, 250)], 60_000),
            Encoder::VideoToolbox,
            30,
        );
        assert_eq!(
            vf_of(&a),
            "drawbox=x=0:y=0:w=iw:h=ih:color=black@1:t=fill:enable='between(t,0.250,0.250)'"
        );
        assert!(a.windows(2).any(|w| w == ["-r", "30"]));
        // 都没有：不加滤镜（时长、帧率、尺寸参数不变）
        let a = mask_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &[],
            &[],
            Encoder::X264,
            10,
        );
        assert!(!a.contains(&"-vf".to_string()));
        assert!(a.windows(2).any(|w| w == ["-fps_mode", "cfr"]));
    }

    /// C-1 / m-6：区间很多时按 EXPR_TERMS_LIMIT 分块，每块一个整帧 drawbox，一个区间都不漏；
    /// 先合并重叠或相接的区间；m-1：止点到达段尾的区间写成 gte(t,a)
    #[test]
    fn time_span_exprs_chunk_merge_and_open_tail() {
        use crate::video::EXPR_TERMS_LIMIT;
        let spans: Vec<(u64, u64)> = (0..120).map(|i| (i * 1_000, i * 1_000 + 100)).collect();
        let exprs = time_span_exprs(&spans, 500_000);
        assert_eq!(exprs.len(), 3, "{exprs:?}");
        let mut terms = vec![];
        for e in &exprs {
            let t: Vec<&str> = e.split('+').collect();
            assert!(t.len() <= EXPR_TERMS_LIMIT, "{} 项", t.len());
            terms.extend(t.into_iter().map(String::from));
        }
        let want: Vec<String> = spans
            .iter()
            .map(|(a, b)| format!("between(t,{},{})", secs(*a), secs(*b)))
            .collect();
        assert_eq!(terms, want, "每个区间恰好一项、顺序不变");
        let a = mask_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &[],
            &exprs,
            Encoder::X264,
            10,
        );
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert_eq!(vf.matches("drawbox=x=0:y=0:w=iw:h=ih").count(), 3, "{vf}");
        // 乱序、重叠、相接的先合并；触到段尾的写成 gte
        assert_eq!(
            time_span_exprs(
                &[
                    (5_000, 6_000),
                    (0, 100),
                    (100, 200),
                    (150, 300),
                    (9_500, 10_000)
                ],
                10_000
            ),
            vec!["between(t,0.000,0.300)+between(t,5.000,6.000)+gte(t,9.500)".to_string()]
        );
        assert!(time_span_exprs(&[], 10_000).is_empty());
    }

    /// 步骤帧那一遍：计划帧超过 EXPR_TERMS_LIMIT 时按块加括号分组（ffmpeg 8.1.1 单个表达式不分组超过 100 项
    /// 即初始化失败），一个 select 一遍抽完，帧号按计划顺序一个不漏
    #[test]
    fn step_frame_args_group_many_frames() {
        use crate::video::EXPR_TERMS_LIMIT;
        let frames: Vec<u64> = (0..120).map(|i| i * 3).collect();
        let a = step_frame_args(
            Path::new("v.mp4"),
            &frames,
            (64, 48),
            Path::new("kf/%04d.jpg"),
        );
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert_eq!(vf.matches("select=").count(), 1, "一遍抽完：{vf}");
        let sel = vf
            .strip_prefix("select='")
            .and_then(|v| v.strip_suffix("',scale=64:48,showinfo"))
            .unwrap_or_else(|| panic!("{vf}"));
        let inner = sel
            .strip_prefix('(')
            .and_then(|v| v.strip_suffix(')'))
            .unwrap_or_else(|| panic!("分组要加括号：{sel}"));
        let groups: Vec<&str> = inner.split(")+(").collect();
        assert_eq!(groups.len(), 3, "{sel}");
        let mut got = vec![];
        for g in &groups {
            let terms: Vec<&str> = g.split('+').collect();
            assert!(terms.len() <= EXPR_TERMS_LIMIT, "{} 项", terms.len());
            got.extend(terms.into_iter().map(String::from));
        }
        let want: Vec<String> = frames.iter().map(|n| format!("eq(n,{n})")).collect();
        assert_eq!(got, want, "帧号按计划顺序、不漏不重");
        assert!(
            sel.starts_with("(eq(n,0)+") && sel.ends_with("+eq(n,357))"),
            "{sel}"
        );
    }

    /// I-1：场景帧那一遍先按分块的 select='not(…)' 丢掉涂黑时刻，再做场景判定
    #[test]
    fn scene_frame_args_exclude_blackouts_before_scene_detection() {
        let exclude = time_span_exprs(&[(0, 1_000), (5_000, 6_000)], 6_000);
        let a = scene_frame_args(
            Path::new("v.mp4"),
            0.02,
            500,
            101,
            (640, 360),
            Path::new("kf/%08d.jpg"),
            &exclude,
        );
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert_eq!(
            vf,
            "select='not(between(t,0.000,1.000)+gte(t,5.000))',\
select='gt(scene,0.02)*(isnan(prev_selected_t)+gte(t-prev_selected_t,0.500))',scale=640:360,showinfo"
        );
        let many: Vec<(u64, u64)> = (0..120).map(|i| (i * 1_000, i * 1_000 + 100)).collect();
        let a = scene_frame_args(
            Path::new("v.mp4"),
            0.02,
            500,
            101,
            (640, 360),
            Path::new("kf/%08d.jpg"),
            &time_span_exprs(&many, 500_000),
        );
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert_eq!(vf.matches("select='not(").count(), 3, "{vf}");
    }

    #[test]
    fn fit_long_side_cases() {
        assert_eq!(fit_long_side(3000, 2000, 1280), (1280, 852)); // 横（853.3 四舍五入 853，再取偶数）
        assert_eq!(fit_long_side(2000, 3000, 1280), (852, 1280)); // 竖
        assert_eq!(fit_long_side(800, 600, 1280), (800, 600)); // 已小于上限
        assert_eq!(fit_long_side(801, 601, 1280), (800, 600)); // 奇数取偶
        assert_eq!(fit_long_side(1281, 1000, 1280), (1280, 998)); // 略超
        let (w, h) = fit_long_side(1999, 1001, 1279);
        assert!(w % 2 == 0 && h % 2 == 0 && w.max(h) <= 1279);
    }

    #[test]
    fn frame_args_shapes() {
        let a = step_frame_args(
            Path::new("v.mp4"),
            &[0, 15, 42],
            (640, 360),
            Path::new("kf/%08d.jpg"),
        );
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert_eq!(
            vf,
            "select='eq(n,0)+eq(n,15)+eq(n,42)',scale=640:360,showinfo"
        );
        assert!(a.windows(2).any(|w| w == ["-fps_mode", "vfr"]));
        assert!(a.windows(2).any(|w| w == ["-q:v", "3"]));
        let a = scene_frame_args(
            Path::new("v.mp4"),
            0.02,
            500,
            100,
            (640, 360),
            Path::new("kf/%08d.jpg"),
            &[],
        );
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert_eq!(
            vf,
            "select='gt(scene,0.02)*(isnan(prev_selected_t)+gte(t-prev_selected_t,0.500))',scale=640:360,showinfo"
        );
        assert!(a.windows(2).any(|w| w == ["-frames:v", "100"]));
        assert!(a.windows(2).any(|w| w == ["-fps_mode", "vfr"]));
        assert_eq!(a.last().unwrap(), "kf/%08d.jpg");
    }

    #[test]
    fn showinfo_times_parse() {
        let log = "\
[Parsed_showinfo_2 @ 0x6000] n:   0 pts:      0 pts_time:0       duration:      1 duration_time:0.1
[Parsed_showinfo_2 @ 0x6000] n:   1 pts:   1234 pts_time:1.234   duration:      1
frame=2 fps=0.0 size=N/A
[Parsed_showinfo_2 @ 0x6000] n:   2 pts:   2 pts_time:12.0005 duration: 1
[other @ 0x1] pts_time:9
";
        assert_eq!(parse_showinfo_times(log), vec![0, 1234, 12001]);
        assert!(parse_showinfo_times("").is_empty());
    }

    #[test]
    fn locate_env_wins_and_never_falls_through() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("my-ffmpeg");
        std::fs::write(&f, "x").unwrap();
        assert_eq!(locate_with(Some(f.to_str().unwrap())).unwrap(), f);
        let missing = dir.path().join("nope");
        let e = locate_with(Some(missing.to_str().unwrap())).unwrap_err();
        assert!(e.contains("找不到 ffmpeg（CODEBABY_FFMPEG="), "{e}");
        let e = locate_with(Some("definitely-not-a-real-binary-name")).unwrap_err();
        assert!(
            e.contains("CODEBABY_FFMPEG=definitely-not-a-real-binary-name"),
            "{e}"
        );
    }

    #[cfg(unix)]
    mod process {
        use super::super::fake::{self, FakeFfmpeg};
        use super::super::*;
        use crate::video::mp4;

        const SHORT: Duration = Duration::from_millis(300);
        const READY: Duration = Duration::from_secs(30);

        fn args_to(dir: &Path) -> Vec<String> {
            vec![
                "-i".into(),
                "x".into(),
                dir.join("out.mp4").to_string_lossy().into_owned(),
            ]
        }

        #[test]
        fn probe_reads_fixtures() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("normal");
            std::fs::write(f.dir().join("encoders.txt"), fake::ENCODERS).unwrap();
            std::fs::write(f.dir().join("devices.txt"), fake::DEVICES).unwrap();
            let c = probe(&f.path).unwrap();
            assert!(c.version.starts_with("ffmpeg version 8.1.1-fake"));
            assert_eq!(c.encoders, vec!["libx264", "h264_videotoolbox"]);
            assert_eq!(c.screens, vec![(1, "Capture screen 0".to_string())]);
            assert_eq!(pick_screen(&c), Some((1, "Capture screen 0".to_string())));
        }

        #[test]
        fn normal_start_stop_produces_parsable_file() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("normal");
            let mut p = FfmpegProcess::start(&f.path, &args_to(f.dir()), READY).unwrap();
            assert!(p.ready_wall_ms() > 0);
            assert_eq!(p.first_out_time_us(), 0);
            assert!(p.alive());
            std::thread::sleep(Duration::from_millis(450));
            let info = p
                .stop(Duration::from_secs(5), Duration::from_secs(2))
                .unwrap();
            assert_eq!(info.escalated, None, "{info:?}");
            assert_eq!(info.exit, Some(0));
            assert!(info.q_sent_wall_ms >= p.ready_wall_ms());
            assert!(!p.alive());
            f.assert_reaped();
            let ms = mp4::duration_ms(&f.dir().join("out.mp4")).unwrap();
            assert!((400..=2000).contains(&ms), "{ms}");
            // 再次 stop 幂等
            assert_eq!(p.stop(SHORT, SHORT).unwrap(), info);
            // 回收后不再登记它的 pid（第二次中断信号不会发给可能被复用的 pid）
            assert_ne!(RECORDING_PID.load(Ordering::SeqCst), f.pid());
            assert!(f.argv().contains(&"x".to_string()));
        }

        #[test]
        fn ignore_q_escalates_to_sigint() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("ignore_q");
            let mut p = FfmpegProcess::start(&f.path, &args_to(f.dir()), READY).unwrap();
            let info = p.stop(SHORT, Duration::from_secs(3)).unwrap();
            assert_eq!(info.escalated, Some("SIGINT"), "{info:?}");
            assert!(!p.alive());
            f.assert_reaped();
            assert!(mp4::duration_ms(&f.dir().join("out.mp4")).is_ok());
        }

        #[test]
        fn ignore_all_escalates_to_sigkill_in_time() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("ignore_all");
            let mut p = FfmpegProcess::start(&f.path, &args_to(f.dir()), READY).unwrap();
            let t = Instant::now();
            let info = p.stop(SHORT, SHORT).unwrap();
            assert_eq!(info.escalated, Some("SIGKILL"), "{info:?}");
            assert_eq!(info.exit, None, "被信号杀死没有退出码");
            assert!(
                t.elapsed() < SHORT + SHORT + Duration::from_secs(1),
                "{:?}",
                t.elapsed()
            );
            assert!(!p.alive());
            f.assert_reaped();
        }

        #[test]
        fn never_ready_times_out_and_reaps() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("never_ready");
            // 先跑一次 -version 预热：新脚本首次执行在 macOS 上可能被系统扫描拖慢数秒，
            // 预热后再计时，超时才只衡量「脚本已在跑却不出帧」。就绪超时单独注入，产品常量不变。
            let _ = std::process::Command::new(&f.path).arg("-version").output();
            let wait = Duration::from_secs(3);
            let t = Instant::now();
            let e = match FfmpegProcess::start(&f.path, &args_to(f.dir()), wait) {
                Ok(_) => panic!("不应就绪"),
                Err(e) => e.to_string(),
            };
            assert!(
                t.elapsed() >= wait && t.elapsed() < Duration::from_secs(15),
                "{:?}",
                t.elapsed()
            );
            assert!(e.contains("没有出第一帧"), "{e}");
            f.assert_reaped();
        }

        #[test]
        fn stop_error_path_still_kills_and_reaps() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("ignore_all"); // q / SIGINT 都不响应，只有强杀能让它退出
            let mut p = FfmpegProcess::start(&f.path, &args_to(f.dir()), READY).unwrap();
            let pid = f.pid();
            p.inject_wait_error = true;
            let e = p.stop(SHORT, SHORT).unwrap_err().to_string();
            assert!(e.contains("注入的 wait 失败"), "{e}");
            f.assert_reaped();
            assert!(!p.alive());
            assert!(pid > 0);
        }

        #[test]
        fn progress_with_unknown_out_time_is_not_ready() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("normal");
            let sh = f.dir().join("na");
            std::fs::write(
                &sh,
                "#!/bin/bash\nprintf 'frame=1\\nout_time_us=N/A\\nprogress=continue\\n'\nsleep 0.3\nprintf 'frame=2\\nout_time_us=700000\\nprogress=continue\\n'\nsleep 5\n",
            )
            .unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let mut p = FfmpegProcess::start(&sh, &[], READY).unwrap();
            assert_eq!(p.first_out_time_us(), 700000);
            p.stop(SHORT, SHORT).unwrap();
        }

        #[test]
        fn die_after_ready_is_not_alive() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("die_after_ready");
            let mut p = FfmpegProcess::start(&f.path, &args_to(f.dir()), READY).unwrap();
            let t = Instant::now();
            while p.alive() && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(!p.alive());
            // 进程已死时 stop：EPIPE 被忽略，仍能回收
            let info = p.stop(SHORT, SHORT).unwrap();
            assert_eq!(info.escalated, None);
            assert_eq!(info.exit, Some(1));
            assert!(
                p.stderr_tail()
                    .iter()
                    .any(|l| l.contains("encoder crashed")),
                "{:?}",
                p.stderr_tail()
            );
        }

        #[test]
        fn early_exit_before_first_frame_reports_stderr() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("normal");
            // 用 sh 这样的假程序：立刻退出并写 stderr
            let sh = f.dir().join("dead");
            std::fs::write(
                &sh,
                "#!/bin/bash\necho 'Permission denied for screen' >&2\nexit 3\n",
            )
            .unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let e = match FfmpegProcess::start(&sh, &[], READY) {
                Ok(_) => panic!("不应就绪"),
                Err(e) => e.to_string(),
            };
            assert!(e.contains("ffmpeg 在出第一帧前就退出了"), "{e}");
            assert!(e.contains("Permission denied for screen"), "{e}");
        }

        #[test]
        fn stderr_tail_keeps_last_lines_only() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("normal");
            let sh = f.dir().join("chatty");
            std::fs::write(
                &sh,
                "#!/bin/bash\nfor i in $(seq 1 30); do echo \"line $i\" >&2; done\nprintf 'frame=1\\nout_time_us=500000\\nprogress=continue\\n'\nsleep 5\n",
            )
            .unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let mut p = FfmpegProcess::start(&sh, &[], READY).unwrap();
            assert_eq!(p.first_out_time_us(), 500000);
            std::thread::sleep(Duration::from_millis(100));
            let tail = p.stderr_tail();
            assert_eq!(tail.len(), STDERR_TAIL_LINES);
            assert_eq!(tail.last().unwrap(), "line 30");
            p.stop(SHORT, SHORT).unwrap();
        }

        #[test]
        fn run_to_completion_mask_and_failure() {
            if !fake::available() {
                return;
            }
            let ok = FakeFfmpeg::new("normal");
            let input = ok.dir().join("in.mp4");
            std::fs::write(&input, "payload").unwrap();
            let out = ok.dir().join("masked.mp4");
            let boxes = [MaskBox {
                rect: PxRect {
                    x: 1,
                    y: 2,
                    w: 3,
                    h: 4,
                },
                start_ms: 0,
                end_ms: 10,
            }];
            let a = mask_args(&input, &out, &boxes, &[], Encoder::X264, 10);
            run_to_completion(&ok.path, &a, READY).unwrap();
            assert_eq!(std::fs::read_to_string(&out).unwrap(), "payload");

            let bad = FakeFfmpeg::new("mask_fail");
            let e = run_to_completion(&bad.path, &a, READY)
                .unwrap_err()
                .to_string();
            assert!(e.contains("fake mask failure"), "{e}");
        }

        #[test]
        fn run_to_completion_times_out() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("never_ready");
            let t = Instant::now();
            // 录制模式（无 drawbox / showinfo）下假 ffmpeg 永不结束
            let e = run_to_completion(&f.path, &["-i".into(), "x".into(), "o".into()], SHORT);
            assert!(e.is_err());
            assert!(t.elapsed() < Duration::from_secs(3));
        }

        /// Task 8 N5：子进程一被回收，pid 槽就要清零。读线程要等管道 EOF 才结束（这里由后台进程拖住 stderr），
        /// 槽若等到读线程结束才清零，期间被回收的 pid 可能被复用，中断收尾的 kill_post 会误杀无关进程
        #[test]
        fn pid_slot_clears_as_soon_as_child_is_reaped() {
            use std::os::unix::fs::PermissionsExt;
            use std::sync::Arc;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ffmpeg");
            // 后台 sleep 继承 stderr，主进程退出后管道仍开着 2 s
            std::fs::write(&path, "#!/bin/sh\nsleep 2 >&2 &\nsleep 0.3\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            let slot = Arc::new(AtomicI32::new(0));
            let run = {
                let (path, slot) = (path.clone(), slot.clone());
                std::thread::spawn(move || {
                    run_to_completion_log_tracked(&path, &[], Duration::from_secs(10), &slot)
                })
            };
            let t = Instant::now();
            let pid = loop {
                let p = slot.load(Ordering::SeqCst);
                if p > 0 {
                    break p;
                }
                assert!(t.elapsed() < Duration::from_secs(5), "子进程没有登记 pid");
                std::thread::sleep(Duration::from_millis(1));
            };
            // 等到子进程被回收（kill(pid, 0) 报 ESRCH；僵尸仍返回 0）
            let reaped = || {
                // SAFETY: 信号 0 只探测进程是否存在，不发信号
                let r = unsafe { libc::kill(pid, 0) };
                r == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            };
            let t = Instant::now();
            while !reaped() {
                assert!(t.elapsed() < Duration::from_secs(5), "子进程没有被回收");
                std::thread::sleep(Duration::from_millis(1));
            }
            let t = Instant::now();
            while slot.load(Ordering::SeqCst) != 0 && t.elapsed() < Duration::from_millis(300) {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(
                slot.load(Ordering::SeqCst),
                0,
                "子进程已被回收，槽里仍是它的 pid"
            );
            assert!(
                !run.is_finished(),
                "读线程还在等管道 EOF：这时 run 尚未返回"
            );
            run.join().unwrap().unwrap();
        }

        #[test]
        fn timeout_text_shows_actual_seconds() {
            assert_eq!(secs_text(Duration::from_millis(1_500)), "1.5");
            assert_eq!(secs_text(Duration::from_millis(300)), "0.3");
            assert_eq!(secs_text(Duration::from_millis(1_250)), "1.25");
            assert_eq!(secs_text(Duration::from_secs(10)), "10");
        }

        #[test]
        fn keyframe_mode_writes_jpgs_and_showinfo() {
            if !fake::available() {
                return;
            }
            let f = FakeFfmpeg::new("normal");
            let pattern = f.dir().join("kf-%03d.jpg");
            let a = step_frame_args(Path::new("v.mp4"), &[0, 5, 9], (64, 36), &pattern);
            let log = run_to_completion_log(&f.path, &a, READY).unwrap();
            assert_eq!(parse_showinfo_times(&log), vec![0, 500, 1000]);
            for n in 1..=3 {
                assert!(f.dir().join(format!("kf-{n:03}.jpg")).exists());
            }
        }
    }
}
