//! 录制会话编排与运行入口接线（D2 / D5 / D11 / D12 / D14 / D16 / D17 / D21 / D22）。
//!
//! 一次运行（`run` / `workflow` / `verify`）至多一个 [`VideoHandle`]：入口在发出 `runStarted` 之前
//! [`VideoHandle::prepare`]（前置检查不过即报错），第一个 Web 用例的窗口摆好、带到前台后懒启动录制，
//! 整次运行结束时 [`VideoHandle::stop_and_annotate`] 停止录制并给 Web 步骤写 `video_ms`，
//! 再 [`VideoHandle::write_package`] 写出 `process/` 过程包（manifest 最后原子写入，作为完整标记）。
//!
//! 过程包的任何故障都不改变用例结论与退出码：只记入 `manifest.notes` 与结束提示。
//! Ctrl-C 时 CLI 在既有中断回调里、退出桌面应用时桌面端在 `on_app_quit` 里调用 [`shutdown_active`]
//! 收尾正在录的 ffmpeg（不写其他文件）。
use super::ffmpeg::{self, Encoder, FfmpegProcess, RecordParams};
use super::package::{self, SegmentClock, TraceInput};
use super::preflight::{self, PreflightFacts};
use super::screen::{self, CaptureGeometry, DisplayInfo, OcclusionSampler, WinInfo};
use super::*;
use crate::config::Project;
use crate::engine::ui::{Rect, SecretPos};
use crate::engine::web::{WebPage, WindowBounds, WindowFit};
use crate::report::RunReport;
use crate::runner::{ArtifactsDir, CaseResult};
use anyhow::{anyhow, bail, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

/// 还没结束的区间（缺口、打码）的止点占位；停止录制时换成实际时刻
const OPEN: u64 = u64::MAX;
/// 录制器名（manifest `segments[].recorder`）
const RECORDER_NAME: &str = "ffmpeg-avfoundation";

fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ───────────────────────── 几何 ─────────────────────────

/// 页面内容区（视口）的屏幕点矩形：录制裁剪区域，也是遮挡判定的区域
fn content_rect(origin: (f64, f64), size: (f64, f64)) -> PtRect {
    PtRect {
        x: origin.0,
        y: origin.1,
        w: size.0,
        h: size.1,
    }
}

/// 窗口点矩形 → 录制几何（D9）。返回的说明非空表示窗口有一部分在屏幕外（裁剪只含屏幕内部分）。
pub(crate) fn geometry_for(
    window_pt: PtRect,
    content_origin_pt: (f64, f64),
    content_size_pt: (f64, f64),
    display: DisplayInfo,
    max_width: u32,
) -> Result<(CaptureGeometry, Option<String>)> {
    // 只裁页面内容区：标签栏、地址栏不进视频（URL 里的 token、GET 提交的表单值打码覆盖不到）
    let content = content_rect(content_origin_pt, content_size_pt);
    let crop = screen::crop_px(content, &display).ok_or_else(|| {
        anyhow!(
            "录制区域（页面内容区 {:.0},{:.0} {:.0}×{:.0} 点）不在主显示器内",
            content.x,
            content.y,
            content.w,
            content.h
        )
    })?;
    let d = display.bounds_pt;
    let inside = content.x >= d.x
        && content.y >= d.y
        && content.x + content.w <= d.x + d.w
        && content.y + content.h <= d.y + d.h;
    let partial = (!inside).then(|| {
        format!(
            "录制区域（页面内容区 {:.0},{:.0} {:.0}×{:.0} 点）有一部分在主显示器（{:.0}×{:.0} 点）之外，视频只含屏幕内的部分",
            content.x, content.y, content.w, content.h, d.w, d.h
        )
    });
    Ok((
        CaptureGeometry {
            window_pt,
            content_origin_pt,
            display,
            crop_px: crop,
            out: screen::output_size(crop, max_width),
        },
        partial,
    ))
}

/// 去掉项目根的绝对路径前缀（`<根>/x` → `x`，单独的 `<根>` → `.`）。只认绝对化后的根：相对根按当前目录
/// 绝对化，另认它 canonicalize 后的形式（如 /var → /private/var），长的先换；相对路径（`../`、`./`）原样保留。
/// 单独出现的根要求其后不是路径名字符，不误伤同名前缀的兄弟目录；根是 `/` 时不处理。按整串查找替换，不做字节切片
fn scrub_root(s: &str, root: &Path) -> String {
    let abs = if root.is_absolute() {
        root.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(root),
            Err(_) => return s.to_string(),
        }
    };
    let abs: PathBuf = abs
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    let mut roots = vec![abs.clone()];
    if let Ok(c) = abs.canonicalize() {
        if c != abs {
            roots.push(c);
        }
    }
    let mut roots: Vec<String> = roots
        .iter()
        .map(|r| r.display().to_string().trim_end_matches('/').to_string())
        .filter(|r| !r.is_empty())
        .collect();
    roots.sort_by_key(|r| std::cmp::Reverse(r.len()));
    let mut out = s.to_string();
    for r in &roots {
        out = out.replace(&format!("{r}/"), "");
        out = replace_bare_root(&out, r);
    }
    out
}

/// 把单独出现的 `root`（其后是结尾或非路径名字符）换成 `.`
fn replace_bare_root(s: &str, root: &str) -> String {
    let name_char = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/');
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(root) {
        let after = &rest[i + root.len()..];
        out.push_str(&rest[..i]);
        if after.chars().next().is_some_and(name_char) {
            out.push_str(root);
        } else {
            out.push('.');
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn window_pt_of(b: &WindowBounds) -> PtRect {
    PtRect {
        x: b.left as f64,
        y: b.top as f64,
        w: b.width as f64,
        h: b.height as f64,
    }
}

fn encoder_name(e: Encoder) -> &'static str {
    match e {
        Encoder::VideoToolbox => "h264_videotoolbox",
        Encoder::X264 => "libx264",
    }
}

// ───────────────────────── Web 录制器 ─────────────────────────

struct Started {
    geometry: CaptureGeometry,
    screen: (u32, String),
    encoder: Encoder,
}

/// Web 录制器：ffmpeg avfoundation 录主显示器并裁剪到 Chrome 的页面内容区（不含标签栏、地址栏）+ 遮挡采样
pub struct WebRecorder {
    facts: PreflightFacts,
    config: VideoConfig,
    /// `process/.recording.mp4`
    raw: PathBuf,
    ready_timeout: std::time::Duration,
    stop_timeouts: (std::time::Duration, std::time::Duration),
    display: fn() -> Option<DisplayInfo>,
    windows: fn() -> Vec<WinInfo>,
    proc: Option<FfmpegProcess>,
    sampler: Option<OcclusionSampler>,
    started: Option<Started>,
    last_alive_wall_ms: u64,
    died: bool,
    stopped: bool,
}

impl WebRecorder {
    pub fn new(facts: PreflightFacts, config: VideoConfig, raw: PathBuf) -> Self {
        Self {
            facts,
            config,
            raw,
            ready_timeout: READY_TIMEOUT,
            stop_timeouts: (STOP_Q_TIMEOUT, STOP_INT_TIMEOUT),
            display: screen::main_display,
            windows: screen::window_list,
            proc: None,
            sampler: None,
            started: None,
            last_alive_wall_ms: 0,
            died: false,
            stopped: false,
        }
    }
}

impl Recorder for WebRecorder {
    fn side(&self) -> Side {
        Side::Web
    }

    fn preflight(&mut self) -> Vec<String> {
        preflight::problems(&self.facts)
    }

    fn start(&mut self, target: &CaptureTarget) -> Result<()> {
        if self.proc.is_some() || self.stopped {
            bail!("录制器只能启动一次");
        }
        let (pid, window_pt, content_origin_pt, content_size_pt) = match target {
            CaptureTarget::Window {
                pid,
                window_pt,
                content_origin_pt,
                content_size_pt,
            } => (*pid, *window_pt, *content_origin_pt, *content_size_pt),
        };
        let ffmpeg_path = self.facts.ffmpeg.clone().map_err(|e| anyhow!(e))?;
        let caps = self
            .facts
            .caps
            .as_ref()
            .ok_or_else(|| anyhow!("没有 ffmpeg 能力信息"))?;
        let screen =
            ffmpeg::pick_screen(caps).ok_or_else(|| anyhow!("ffmpeg 没有列出可录制的屏幕"))?;
        let encoder = ffmpeg::pick_encoder(caps)
            .ok_or_else(|| anyhow!("ffmpeg 没有 h264_videotoolbox 或 libx264 编码器"))?;
        let display = (self.display)().ok_or_else(|| anyhow!("读不到主显示器信息"))?;
        let (geometry, _) = geometry_for(
            window_pt,
            content_origin_pt,
            content_size_pt,
            display,
            self.config.max_width,
        )?;
        if let Some(dir) = self.raw.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let args = ffmpeg::record_args(&RecordParams {
            screen_index: screen.0,
            fps: self.config.fps,
            crop: geometry.crop_px,
            out: geometry.out,
            encoder,
            output: self.raw.clone(),
        });
        let proc = match FfmpegProcess::start(&ffmpeg_path, &args, self.ready_timeout) {
            Ok(p) => p,
            Err(e) => {
                let _ = std::fs::remove_file(&self.raw);
                return Err(e);
            }
        };
        // 遮挡看录制区域（内容区）；窗口外框只用来检测窗口移动
        self.sampler = Some(OcclusionSampler::start_with(
            self.windows,
            pid as i32,
            content_rect(content_origin_pt, content_size_pt),
            window_pt,
            SAMPLE_PERIOD,
        ));
        self.proc = Some(proc);
        self.started = Some(Started {
            geometry,
            screen,
            encoder,
        });
        self.last_alive_wall_ms = ffmpeg::now_wall_ms();
        Ok(())
    }

    fn mark(&mut self, mark: RecorderMark) {
        // 打码区域与用例时钟由会话登记；录制器只按用例起止开关遮挡采样（只在 Web 用例进行中采样）
        if let Some(s) = &self.sampler {
            match mark {
                RecorderMark::CaseBegin { .. } => s.set_active(true),
                RecorderMark::CaseEnd { .. } => s.set_active(false),
                RecorderMark::Secret { .. } => {}
            }
        }
    }

    fn alive(&mut self) -> bool {
        let alive = self.proc.as_mut().is_some_and(|p| p.alive());
        if alive {
            self.last_alive_wall_ms = ffmpeg::now_wall_ms();
        } else if self.proc.is_some() {
            self.died = true;
        }
        alive
    }

    fn stop(&mut self) -> Result<RecordedSegment> {
        if self.stopped {
            bail!("录制已停止");
        }
        self.stopped = true;
        let (occlusions, window_moves, overlay_owners) = self
            .sampler
            .take()
            .map(|s| s.stop_detailed())
            .unwrap_or_default();
        let Some(mut proc) = self.proc.take() else {
            bail!("录制没有开始");
        };
        let died = self.died || !proc.alive();
        let stopped = proc.stop(self.stop_timeouts.0, self.stop_timeouts.1);
        let tail = proc.stderr_tail().join(" | ");
        let alt_anchor = proc
            .ready_wall_ms()
            .saturating_sub(proc.first_out_time_us().max(0) as u64 / 1000);
        drop(proc);
        let info = match stopped {
            Ok(i) => i,
            Err(e) => {
                let _ = std::fs::remove_file(&self.raw);
                bail!("停止 ffmpeg 失败（{e:#}）：{tail}");
            }
        };
        let duration_ms = match mp4::duration_ms(&self.raw) {
            Ok(d) => d,
            Err(e) => {
                let _ = std::fs::remove_file(&self.raw);
                let what = if died {
                    "ffmpeg 中途退出，录屏文件不完整"
                } else {
                    "录屏文件不完整"
                };
                bail!("{what}（{e:#}）：{tail}");
            }
        };
        let st = self
            .started
            .as_ref()
            .ok_or_else(|| anyhow!("录制没有开始"))?;
        let fps = self.config.fps.max(1);
        let mut gaps = vec![];
        // D12：零点 = 发出 q 的时刻 − 成片时长；误差 = 与「就绪时刻 − 首块 out_time」之差 + 一帧。
        // 进程先于 q 退出（如终端 Ctrl-C 同时送到了 ffmpeg）或 q 没让它停下（升级到了信号）时，
        // q 的时刻不是收尾时刻：改用进度块估算（first_progress），误差无法估计
        let (anchor_wall_ms, method, error_ms) = if died || info.escalated.is_some() {
            (alt_anchor, AlignmentMethod::FirstProgress, None)
        } else {
            let a = info.q_sent_wall_ms.saturating_sub(duration_ms);
            (
                a,
                AlignmentMethod::StopMinusDuration,
                Some(a.abs_diff(alt_anchor) + package::frame_ms(fps)),
            )
        };
        if died {
            let code = info
                .exit
                .map(|c| c.to_string())
                .unwrap_or_else(|| "被信号结束".into());
            // 成片完整：真实停录时刻 = 零点 + 成片时长；之前的画面都在视频里
            let start = anchor_wall_ms + duration_ms;
            gaps.push(GapWall {
                start_wall_ms: start,
                end_wall_ms: info.q_sent_wall_ms.max(start),
                reason: format!(
                    "ffmpeg 先于停止指令退出（退出码 {code}；视频零点按首个进度块估算）：{tail}"
                ),
            });
        }
        let g = &st.geometry;
        Ok(RecordedSegment {
            side: Side::Web,
            recorder: RECORDER_NAME.into(),
            raw_file: Some(self.raw.clone()),
            duration_ms,
            anchor_wall_ms,
            alignment: SegmentAlignment { method, error_ms },
            params: SegmentParams {
                fps: self.config.fps,
                width: g.out.0,
                height: g.out.1,
                encoder: encoder_name(st.encoder).into(),
                capture: Some(SegmentCapture::ScreenWindow {
                    screen: ScreenInfo {
                        device_index: st.screen.0,
                        name: st.screen.1.clone(),
                        scale: screen::scale_of(&g.display),
                    },
                    window_pt: g.window_pt,
                    content_origin_pt: PointPt {
                        x: g.content_origin_pt.0,
                        y: g.content_origin_pt.1,
                    },
                    crop_px: g.crop_px,
                }),
            },
            occlusions,
            overlay_owners,
            window_moves,
            masks: vec![],
            gaps,
            cases: Default::default(),
        })
    }
}

// ───────────────────────── 收尾登记（Ctrl-C） ─────────────────────────

const PHASE_IDLE: u8 = 0;
const PHASE_RECORDING: u8 = 1;
const PHASE_STOPPED: u8 = 2;
const PHASE_POST: u8 = 3;
const PHASE_DONE: u8 = 4;
/// 已打好码的成片写出：中断收尾不再动它
const PHASE_MASKED: u8 = 5;

/// 会话里与中断收尾共享的部分：不经过会话锁也能停掉录制器、处理未打码的视频
struct Parts {
    recorder: Mutex<Box<dyn Recorder>>,
    phase: AtomicU8,
    /// 原始录像不能原样保留、必须经后处理（打码 / 涂黑）才能成为成片：中断收尾与二次信号据此删除它
    needs_post: AtomicBool,
    raw: PathBuf,
    video: PathBuf,
    /// 中断收尾停下的那一段：主线程随后写包时接着用（成片已被改名或删除）
    stopped: Mutex<Option<RecordedSegment>>,
    /// 正在运行的后处理（打码 / 抽帧）ffmpeg 的 pid；没有为 0（审查 Minor 11）
    post_pid: std::sync::atomic::AtomicI32,
}

impl Parts {
    /// 停止并按 D14 处理原始录像：需要后处理（打码 / 涂黑，录制一开始就置位）就删除（来不及处理），
    /// 否则改名为成片。不写其他文件
    fn shutdown(&self) {
        self.kill_post();
        let mut rec = lock(&self.recorder);
        match self.phase.load(Ordering::SeqCst) {
            PHASE_RECORDING => {
                let seg = rec.stop().ok();
                self.phase.store(PHASE_STOPPED, Ordering::SeqCst);
                if let Some(raw) = seg.as_ref().and_then(|s| s.raw_file.as_ref()) {
                    self.finish_raw(raw);
                }
                *lock(&self.stopped) = seg;
            }
            PHASE_STOPPED => self.finish_raw(&self.raw),
            PHASE_POST if self.needs_post.load(Ordering::SeqCst) => {
                // 正在打码：原始录像与半成品都删掉（打好码之后阶段是 MASKED，不会走到这里）
                let _ = std::fs::remove_file(&self.raw);
                let _ = std::fs::remove_file(&self.video);
                unmasked::set_pending(false);
            }
            _ => return,
        }
        self.phase.store(PHASE_DONE, Ordering::SeqCst);
    }

    /// 杀掉正在运行的后处理 ffmpeg，并等持有它的线程回收（槽清零，至多 2 s）；
    /// 否则进程退出后它会作为孤儿继续跑到输入结束
    fn kill_post(&self) {
        // 杀前核对：槽非零才杀。槽非零即该 pid 尚未被回收（`ffmpeg::run_bounded` 回收后立即清零，Task 8 N5）
        let pid = self.post_pid.load(Ordering::SeqCst);
        if pid <= 0 {
            return;
        }
        #[cfg(unix)]
        // SAFETY: kill(2) 只读整数参数；pid 来自仍未被回收的子进程（见上）
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while self.post_pid.load(Ordering::SeqCst) == pid && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn finish_raw(&self, raw: &Path) {
        if !raw.exists() {
            return;
        }
        if self.needs_post.load(Ordering::SeqCst) {
            let _ = std::fs::remove_file(raw);
            unmasked::set_pending(false);
        } else {
            let _ = std::fs::rename(raw, &self.video);
        }
    }
}

/// 二次 Ctrl-C 兜底（审查 I5）：`interrupt.rs` 第二次信号直接 `_exit`，`shutdown_active` 来不及执行，
/// 而 ffmpeg 已随第一次 SIGINT 写完未打码的完整录像。录制开始时把原始录像路径登记成预分配的 C 字符串，
/// 「需要后处理（打码 / 涂黑，录制一开始即是）、尚未处理完」时置位标志；信号处理器只做原子读与 `unlink(2)`（异步信号安全）
mod unmasked {
    use std::ffi::c_char;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

    static PATH: AtomicPtr<c_char> = AtomicPtr::new(std::ptr::null_mut());
    static PENDING: AtomicBool = AtomicBool::new(false);

    /// 登记路径（录制开始时）。旧字符串故意泄漏：信号处理器可能正在读它
    pub(super) fn register(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            if let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) {
                PATH.store(c.into_raw(), Ordering::SeqCst);
            }
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    pub(super) fn set_pending(on: bool) {
        PENDING.store(on, Ordering::SeqCst);
    }

    /// 只做原子读与 unlink：可在信号处理器里调用
    pub(super) fn unlink_if_pending() {
        if !PENDING.load(Ordering::SeqCst) {
            return;
        }
        let p = PATH.load(Ordering::SeqCst);
        #[cfg(unix)]
        if !p.is_null() {
            // SAFETY: p 指向登记时泄漏的、以 NUL 结尾的 C 字符串，永不释放；unlink 是异步信号安全的
            unsafe {
                libc::unlink(p);
            }
        }
        #[cfg(not(unix))]
        let _ = p;
    }
}

/// 信号处理器专用（异步信号安全）：原始录像需要后处理（打码 / 涂黑）、还没处理完时删除它。
/// `interrupt.rs` 第二次信号在 `_exit` 之前调用
pub fn unlink_unmasked_if_pending() {
    unmasked::unlink_if_pending();
}

static ACTIVE: Mutex<Vec<Weak<Parts>>> = Mutex::new(Vec::new());

fn register(parts: &Arc<Parts>) {
    let mut a = lock(&ACTIVE);
    a.retain(|w| w.strong_count() > 0);
    a.push(Arc::downgrade(parts));
}

fn unregister(parts: &Arc<Parts>) {
    lock(&ACTIVE).retain(|w| w.strong_count() > 0 && !std::ptr::eq(w.as_ptr(), Arc::as_ptr(parts)));
}

/// 中断收尾（CLI 中断回调、桌面端退出应用时在退出前调用）：停止正在录的 ffmpeg（D11 顺序）；
/// 原始录像需要后处理（打码 / 涂黑，AC3：录制一开始就需要）则删除 `.recording.mp4`（不留未经处理的视频），
/// 否则改名为 `process.mp4`。不写其他文件
pub fn shutdown_active() {
    let parts: Vec<Arc<Parts>> = {
        let mut a = lock(&ACTIVE);
        a.retain(|w| w.strong_count() > 0);
        a.iter().filter_map(Weak::upgrade).collect()
    };
    for p in parts {
        p.shutdown();
    }
}

// ───────────────────────── 会话 ─────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum RecState {
    /// 还没有 Web 用例
    Idle,
    Recording,
    /// 录制进程意外退出（D17：不重启）
    Died,
    Stopped,
    /// 没能开始录制
    Failed(String),
}

/// 录完后处理用的 ffmpeg 与编码器
type Tools = (PathBuf, Encoder);

pub struct VideoSession {
    mode: VideoMode,
    config: VideoConfig,
    artifacts: ArtifactsDir,
    parts: Arc<Parts>,
    state: RecState,
    geometry: Option<CaptureGeometry>,
    /// 录制区域（第一个 Web 用例读回的窗口外框）
    window: Option<WindowBounds>,
    cases: BTreeMap<String, CaseClock>,
    masks: Vec<MaskWall>,
    gaps: Vec<GapWall>,
    /// 会话自己登记的「录制进程意外退出」缺口（录制器报告了更具体的缺口时由后者取代）
    death_gap: Option<usize>,
    /// 录制进程先于停止指令退出、但成片完整时记下的缺口（`gaps` 下标范围）：运行被取消时只记 notes
    exit_gaps: std::ops::Range<usize>,
    /// 当前 Web 用例的内容区原点（屏幕点）：打码换算按用例取（审查 Minor 6）
    origin: Option<(f64, f64)>,
    secret_values: Vec<String>,
    /// D14 ②：各用例已登记的 secret 元素（标记号由页面驱动分配 → 跟踪状态）
    tracked: BTreeMap<String, BTreeMap<usize, Tracked>>,
    /// D14 ③：打码位置无法界定的原因（有则视频按 mask_failed 删除）
    track_failed: Option<String>,
    notes: Vec<String>,
    notices: Vec<String>,
    tools: Option<Tools>,
    display: fn() -> Option<DisplayInfo>,
    segment: Option<RecordedSegment>,
    web_cases: usize,
    last_alive_wall_ms: u64,
    stop_error: Option<String>,
    /// 被取消的运行打码 / 涂黑的时限：写方恒为 [`CANCEL_MASK_TIMEOUT`]。测试夹具的假 ffmpeg 是 bash 脚本，
    /// 主机负载高时光启动就可能超过 1.5 s，验证「打好码后保留」的测试放宽它；时限本身由专门的测试用真实值验证
    cancel_mask_timeout: std::time::Duration,
    /// 测试注入：渲染阶段 panic，验证写包故障不改变结论
    #[cfg(test)]
    inject_render_panic: bool,
    /// 测试注入：在写包的某个时刻插入一段动作（复现与中断收尾的竞态）
    #[cfg(test)]
    race: Option<(Race, Box<dyn Fn() + Send>)>,
}

/// 一个已登记的 secret 元素：最近一次测得的位置（视口 CSS px）与测得时刻
#[derive(Debug, Clone, Copy)]
struct Tracked {
    step: usize,
    rect_css: Rect,
    last_seen_wall_ms: u64,
    gone: bool,
}

/// 诊断用（真机测试定位打码位移）：设了 `CODEBABY_VIDEO_GEOMETRY_LOG`（文件路径）时，
/// 把窗口外框、内容区原点、敏感输入框矩形等几何事件按 JSON 行追加到该文件；没设时什么也不做
pub(crate) fn geometry_log(event: serde_json::Value) {
    let Some(path) = std::env::var_os("CODEBABY_VIDEO_GEOMETRY_LOG") else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{event}");
    }
}

/// 两次测得的矩形相差不足半个像素视为没动
fn same_rect(a: &Rect, b: &Rect) -> bool {
    (a.x - b.x).abs() < 0.5
        && (a.y - b.y).abs() < 0.5
        && (a.w - b.w).abs() < 0.5
        && (a.h - b.h).abs() < 0.5
}

/// 写包过程中可插入竞态动作的时刻（测试用）
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Race {
    /// 打码之前（原始录像还在）
    BeforeMask,
    /// 成片处理完、manifest 写出之前
    AfterVideo,
}

impl Drop for VideoSession {
    /// 入口出错提前返回（没走到写包）时也不留下仍在录的 ffmpeg 或未打码的视频
    fn drop(&mut self) {
        self.parts.shutdown();
        unregister(&self.parts);
    }
}

/// 测试注入：替代真实前置检查与录制器的会话工厂（入参即 `prepare` 收到的模式、证据目录与 secret 清单）
#[cfg(test)]
type PrepareOverride =
    std::rc::Rc<dyn Fn(VideoMode, Option<&ArtifactsDir>, &[String]) -> VideoHandle>;

#[cfg(test)]
thread_local! {
    static PREPARE_OVERRIDE: std::cell::RefCell<Option<PrepareOverride>> =
        const { std::cell::RefCell::new(None) };
}

/// 一次运行的录屏会话句柄（可克隆，跨工作线程共享）
#[derive(Clone)]
pub struct VideoHandle(Arc<Mutex<VideoSession>>);

impl std::fmt::Debug for VideoHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VideoHandle")
    }
}

impl VideoHandle {
    /// 按有效模式建会话：off → None；前置检查有问题 → `Err(error_text)`（运行未开始）
    pub fn prepare(
        mode: VideoMode,
        project: Option<&Project>,
        root: Option<&Path>,
        artifacts: Option<&ArtifactsDir>,
        secret_values: &[String],
    ) -> Result<Option<VideoHandle>> {
        if mode == VideoMode::Off {
            return Ok(None);
        }
        #[cfg(test)]
        if let Some(f) = PREPARE_OVERRIDE.with(|o| o.borrow().clone()) {
            return Ok(Some(f(mode, artifacts, secret_values)));
        }
        let facts = preflight::gather(project, root);
        let config = project.map(|p| p.video).unwrap_or_default();
        let tools = match (&facts.ffmpeg, facts.caps.as_ref()) {
            (Ok(p), Some(c)) => ffmpeg::pick_encoder(c).map(|e| (p.clone(), e)),
            _ => None,
        };
        let raw = artifacts
            .map(|a| a.dir.join(PACKAGE_DIR).join(RAW_FILE))
            .unwrap_or_default();
        let mut rec = WebRecorder::new(facts, config, raw);
        let problems = rec.preflight();
        if !problems.is_empty() {
            bail!(preflight::error_text(&problems));
        }
        let Some(artifacts) = artifacts else {
            bail!(preflight::error_text(&[
                "录屏需要在项目内运行（找不到 codebaby.json）".to_string()
            ]));
        };
        Ok(Some(Self::with_recorder(
            mode,
            config,
            artifacts.clone(),
            Box::new(rec),
            tools,
            screen::main_display,
            secret_values.to_vec(),
        )))
    }

    /// 用给定录制器建会话（`prepare` 与测试注入共用）
    pub(crate) fn with_recorder(
        mode: VideoMode,
        config: VideoConfig,
        artifacts: ArtifactsDir,
        recorder: Box<dyn Recorder>,
        tools: Option<Tools>,
        display: fn() -> Option<DisplayInfo>,
        secret_values: Vec<String>,
    ) -> VideoHandle {
        let dir = artifacts.dir.join(PACKAGE_DIR);
        let parts = Arc::new(Parts {
            recorder: Mutex::new(recorder),
            phase: AtomicU8::new(PHASE_IDLE),
            needs_post: AtomicBool::new(false),
            raw: dir.join(RAW_FILE),
            video: dir.join(VIDEO_FILE),
            stopped: Mutex::new(None),
            post_pid: std::sync::atomic::AtomicI32::new(0),
        });
        register(&parts);
        VideoHandle(Arc::new(Mutex::new(VideoSession {
            mode,
            config,
            artifacts,
            parts,
            state: RecState::Idle,
            geometry: None,
            window: None,
            cases: BTreeMap::new(),
            masks: vec![],
            gaps: vec![],
            death_gap: None,
            exit_gaps: 0..0,
            origin: None,
            secret_values,
            tracked: BTreeMap::new(),
            track_failed: None,
            notes: vec![],
            notices: vec![],
            tools,
            display,
            segment: None,
            web_cases: 0,
            last_alive_wall_ms: 0,
            stop_error: None,
            cancel_mask_timeout: CANCEL_MASK_TIMEOUT,
            #[cfg(test)]
            inject_render_panic: false,
            #[cfg(test)]
            race: None,
        })))
    }

    fn inner(&self) -> MutexGuard<'_, VideoSession> {
        lock(&self.0)
    }

    /// 正在录制时的录制区域：用例之间的空白窗口也放到这里（D8）
    pub fn idle_bounds(&self) -> Option<WindowBounds> {
        let s = self.inner();
        (s.state == RecState::Recording)
            .then_some(s.window)
            .flatten()
    }

    /// Web 用例的页面打开后：固定窗口（D7）→ 带到前台 → 第一次时启动录制（D2）。
    /// 失败只记缺口与提示，不影响用例；返回要提示给用户的一句话
    pub fn web_case_open(
        &self,
        browser_pid: u32,
        page: &mut WebPage,
        project_viewport: (u32, u32),
        case_viewport: (u32, u32),
        case_label: &str,
    ) -> Option<String> {
        if !matches!(self.inner().state, RecState::Idle | RecState::Recording) {
            return None;
        }
        // 录屏期间不模拟视口与设备像素比：模拟设备像素比 1 时，CDP 截图会让窗口闪出一帧缩小的画面，
        // 输入框跑出打码框（Task 10 修复轮）。失败也不再套模拟（标志先置），只记一条说明。
        // 录屏模式下 fill / select 的 secret 目标由 runner 判定后经 `UiDriver::protect_secret` 加保护（D14 ①）
        if let Err(e) = page.use_native_metrics() {
            self.inner()
                .notes
                .push(format!("「{case_label}」没能清除浏览器的视口模拟：{e:#}"));
        }
        let fit = match page.fit_window(project_viewport, (0, 0)) {
            Ok(f) => f,
            Err(e) => {
                let note = self.window_failed(&format!("摆放浏览器窗口失败：{e:#}"));
                // 本次运行因此不再录（还没开录就失败）时恢复视口模拟，这个用例与之后的用例一样按不录屏运行；
                // 已在录时保持不模拟（模拟会让截图闪帧，审查 m9）
                if self.inner().state != RecState::Recording {
                    if let Err(e) = page.use_emulated_metrics() {
                        self.inner()
                            .notes
                            .push(format!("「{case_label}」没能恢复浏览器的视口模拟：{e:#}"));
                    }
                }
                return note;
            }
        };
        if let Err(e) = page.bring_to_front() {
            self.inner().notes.push(format!(
                "「{case_label}」开始时没能把 Chrome 带到前台：{e:#}"
            ));
        }
        self.window_ready(
            browser_pid,
            &fit,
            project_viewport,
            case_viewport,
            case_label,
        )
    }

    /// 窗口没法摆放 / 没有本机浏览器进程：还没开录则本次不再录（记缺口），已在录则记一条说明
    pub fn window_failed(&self, why: &str) -> Option<String> {
        let mut s = self.inner();
        s.web_cases += 1;
        match s.state {
            RecState::Idle => Some(s.fail_start(why)),
            RecState::Recording => {
                s.notes
                    .push(format!("{why}；该用例的画面可能不在录制区域内"));
                None
            }
            _ => None,
        }
    }

    /// Web 用例在开页之前就失败了（浏览器没启动、标签页没打开）：计入 Web 用例，
    /// 还没开录时记一条（瞬时）缺口说明原因；之后的 Web 用例仍可能开始录制
    pub fn web_case_unopened(&self, why: &str) {
        let mut s = self.inner();
        s.web_cases += 1;
        if s.state == RecState::Idle {
            let now = ffmpeg::now_wall_ms();
            s.gaps.push(GapWall {
                start_wall_ms: now,
                end_wall_ms: now,
                reason: format!("Web 用例没能打开页面，没有开始录制：{why}"),
            });
        }
    }

    /// 窗口已摆好（`fit_window` 的结果）：第一次启动录制，之后核对窗口是否仍是录制区域
    pub fn window_ready(
        &self,
        browser_pid: u32,
        fit: &WindowFit,
        project_viewport: (u32, u32),
        case_viewport: (u32, u32),
        case_label: &str,
    ) -> Option<String> {
        geometry_log(serde_json::json!({
            "event": "window_ready", "wall_ms": ffmpeg::now_wall_ms(), "case": case_label,
            "window": [fit.window.left, fit.window.top, fit.window.width, fit.window.height],
            "content_origin": [fit.content_origin.0, fit.content_origin.1], "clamped": fit.clamped,
        }));
        let mut s = self.inner();
        s.web_cases += 1;
        s.origin = Some(fit.content_origin);
        if let Some(g) = s
            .geometry
            .filter(|g| g.content_origin_pt != fit.content_origin)
        {
            s.notes.push(format!(
                "「{case_label}」的页面内容区原点（{:.0},{:.0} 点）与录制开始时（{:.0},{:.0} 点）不同，打码按该用例的原点换算",
                fit.content_origin.0, fit.content_origin.1, g.content_origin_pt.0, g.content_origin_pt.1
            ));
        }
        if case_viewport != project_viewport {
            s.notes.push(format!(
                "「{case_label}」的视口 {}×{} 与录制窗口（项目视口 {}×{}）不同：录屏时不模拟视口，页面按录制窗口的实际尺寸渲染，布局可能与不录屏时不同",
                case_viewport.0, case_viewport.1, project_viewport.0, project_viewport.1
            ));
        }
        match s.state {
            RecState::Idle => s.start_recording(browser_pid, fit),
            RecState::Recording => {
                if s.window.is_some_and(|w| w != fit.window) {
                    let w = fit.window;
                    s.notes.push(format!(
                        "「{case_label}」的窗口（{},{} {}×{}）与录制区域不同，视频里该用例的画面可能不完整",
                        w.left, w.top, w.width, w.height
                    ));
                }
                None
            }
            _ => None,
        }
    }

    /// 进入步骤循环（`wall_ms` = `StepRecord.at_ms` 的零点）
    pub fn case_begin(&self, key: &str, wall_ms: u64) {
        let mut s = self.inner();
        s.check_alive(wall_ms);
        s.cases.insert(
            key.to_string(),
            CaseClock {
                steps_started_wall_ms: wall_ms,
                ended_wall_ms: wall_ms,
            },
        );
        s.forward(RecorderMark::CaseBegin {
            key: key.to_string(),
            wall_ms,
        });
    }

    /// 步骤循环结束
    pub fn case_end(&self, key: &str, wall_ms: u64) {
        let mut s = self.inner();
        if let Some(c) = s.cases.get_mut(key) {
            c.ended_wall_ms = wall_ms;
        }
        for m in s.masks.iter_mut().filter(|m| m.case == key) {
            if m.end_wall_ms == OPEN {
                m.end_wall_ms = wall_ms + MASK_TAIL_MS;
            }
        }
        s.forward(RecorderMark::CaseEnd {
            key: key.to_string(),
            wall_ms,
        });
        s.check_alive(wall_ms);
    }

    /// 登记敏感输入区域（D14）：[该步开始 − 300 ms, 该用例结束 + 300 ms] 在成片里涂黑。
    /// `protected`：页面驱动给这个元素加保护的结果（`UiDriver::protect_secret`，fill / select 同一套标记）。
    /// Ok(标记号) → 之后每步按标记号重测（D14 ②）；Err → 视同没有保护，视频按 mask_failed 删除（D14 ③）
    pub fn secret(
        &self,
        key: &str,
        step: usize,
        rect_css: Rect,
        wall_ms: u64,
        protected: Result<usize>,
    ) {
        let mut s = self.inner();
        if s.state != RecState::Recording {
            return;
        }
        match protected {
            Ok(id) => {
                s.tracked.entry(key.to_string()).or_default().insert(
                    id,
                    Tracked {
                        step,
                        rect_css,
                        last_seen_wall_ms: wall_ms,
                        gone: false,
                    },
                );
            }
            Err(e) => {
                geometry_log(serde_json::json!({
                    "event": "track_failed", "wall_ms": wall_ms, "case": key, "step": step, "error": format!("{e:#}"),
                }));
                s.track_failed
                    .get_or_insert(format!("第 {step} 步的敏感输入框没能加上保护：{e:#}"));
                s.raw_unsafe();
            }
        }
        let Some(mut g) = s.geometry else { return };
        if let Some(o) = s.origin {
            g.content_origin_pt = o;
        }
        geometry_log(serde_json::json!({
            "event": "secret", "wall_ms": wall_ms, "case": key, "step": step,
            "rect_css": [rect_css.x, rect_css.y, rect_css.w, rect_css.h],
            "content_origin": [g.content_origin_pt.0, g.content_origin_pt.1],
            "rect_px": screen::viewport_rect_to_output(&rect_css, &g, MASK_PAD_PX),
        }));
        match screen::viewport_rect_to_output(&rect_css, &g, MASK_PAD_PX) {
            Some(rect_px) => {
                s.masks.push(MaskWall {
                    case: key.to_string(),
                    step,
                    start_wall_ms: wall_ms.saturating_sub(MASK_LEAD_MS),
                    end_wall_ms: OPEN,
                    rect_px,
                });
                s.raw_unsafe();
            }
            None => s.notes.push(format!(
                "第 {step} 步的敏感输入框不在录制画面内，没有登记打码区域"
            )),
        }
        s.forward(RecorderMark::Secret {
            key: key.to_string(),
            step,
            rect_css,
            wall_ms,
        });
    }

    /// D14 ② 位置跟踪：每步结束时重测本用例已登记的 secret 元素（标记号 → 位置）。
    /// 位置变了 → 从上一次在旧位置看到它的时刻起，为新位置追加一条打码区域（原有的照旧到用例结束）；
    /// 已确定不会再绘制（[`SecretPos::Gone`]）→ 不处理；
    /// 重测失败、驱动没有给出结果（`None`）、或某个已登记的标记号没有出现在结果里 → 位置无法界定，
    /// 记下原因，写包时按 mask_failed 删除视频（D14 ③）
    pub fn track_secrets(
        &self,
        key: &str,
        measured: Option<Result<Vec<(usize, SecretPos)>>>,
        wall_ms: u64,
    ) {
        let mut s = self.inner();
        if s.state != RecState::Recording || s.tracked.get(key).is_none_or(|t| t.is_empty()) {
            return;
        }
        let fail = |s: &mut VideoSession, why: String| {
            geometry_log(serde_json::json!({
                "event": "track_failed", "wall_ms": wall_ms, "case": key, "error": why,
            }));
            s.track_failed
                .get_or_insert(format!("重测敏感输入框位置失败：{why}"));
            s.raw_unsafe();
        };
        let list: BTreeMap<usize, SecretPos> = match measured {
            None => return fail(&mut s, "页面没有返回已登记输入框的位置".into()),
            Some(Err(e)) => return fail(&mut s, format!("{e:#}")),
            Some(Ok(list)) => list.into_iter().collect(),
        };
        geometry_log(serde_json::json!({
            "event": "track", "wall_ms": wall_ms, "case": key,
            "rects_css": list.iter().map(|(id, p)| match p {
                SecretPos::At(r) => serde_json::json!([id, r.x, r.y, r.w, r.h]),
                SecretPos::Gone => serde_json::json!([id, "gone"]),
            }).collect::<Vec<_>>(),
        }));
        let missing: Vec<usize> = s.tracked[key]
            .keys()
            .filter(|id| !list.contains_key(id))
            .copied()
            .collect();
        if !missing.is_empty() {
            return fail(&mut s, format!("找不到已登记的输入框（标记 {missing:?}）"));
        }
        let Some(mut g) = s.geometry else { return };
        if let Some(o) = s.origin {
            g.content_origin_pt = o;
        }
        let mut added = vec![];
        let mut gone_steps = vec![];
        if let Some(tracked) = s.tracked.get_mut(key) {
            for (id, t) in tracked.iter_mut() {
                match list[id] {
                    SecretPos::Gone => {
                        if !t.gone {
                            t.gone = true;
                            gone_steps.push(t.step);
                        }
                    }
                    SecretPos::At(rect) => {
                        if !same_rect(&t.rect_css, &rect) && rect.w > 0.0 && rect.h > 0.0 {
                            if let Some(rect_px) =
                                screen::viewport_rect_to_output(&rect, &g, MASK_PAD_PX)
                            {
                                added.push(MaskWall {
                                    case: key.to_string(),
                                    step: t.step,
                                    start_wall_ms: t.last_seen_wall_ms.saturating_sub(MASK_LEAD_MS),
                                    end_wall_ms: OPEN,
                                    rect_px,
                                });
                            }
                            t.rect_css = rect;
                        }
                        t.last_seen_wall_ms = wall_ms;
                    }
                }
            }
        }
        if !gone_steps.is_empty() {
            for m in s.masks.iter_mut() {
                if m.case == key && m.end_wall_ms == OPEN && gone_steps.contains(&m.step) {
                    m.end_wall_ms = wall_ms + MASK_TAIL_MS;
                }
            }
        }
        if !added.is_empty() {
            s.raw_unsafe();
            s.masks.extend(added);
        }
    }

    /// 停止录制，并按登记的用例时钟给 Web 步骤写 `video_ms`（`response_snapshot` 与 `full_response` 两处）
    pub fn stop_and_annotate(&self, results: &mut [CaseResult]) {
        let mut s = self.inner();
        s.stop_recording();
        for r in results.iter_mut() {
            if r.protocol != crate::config::Protocol::Web {
                continue;
            }
            let evs = [
                r.response_snapshot
                    .as_mut()
                    .and_then(|x| x.evidence.as_mut()),
                r.full_response.as_mut().and_then(|x| x.evidence.as_mut()),
            ];
            for ev in evs.into_iter().flatten() {
                let Some(clock) = s.cases.get(&ev.dir).copied() else {
                    continue;
                };
                for step in &mut ev.steps {
                    step.video_ms = s.video_ms_at(clock.steps_started_wall_ms + step.at_ms);
                }
            }
        }
    }

    /// 写出过程包，返回结束提示。任何故障（含内部 panic）都只记入 notes 与提示，不改变结论
    pub fn write_package(
        &self,
        report: &RunReport,
        results: &[CaseResult],
        run_passed: bool,
        cancelled: bool,
    ) -> Vec<String> {
        let mut s = self.inner();
        s.stop_recording();
        s.parts.phase.store(PHASE_POST, Ordering::SeqCst);
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            s.write_package_inner(report, results, run_passed, cancelled)
        }));
        let notices = match out {
            Ok(n) => n,
            Err(p) => {
                // 原始录像按中断收尾的规则处理：需要后处理就删除，否则改名为成片
                s.parts.phase.store(PHASE_STOPPED, Ordering::SeqCst);
                s.parts.shutdown();
                vec![format!(
                    "过程包写入失败（内部错误：{}），{} 不完整",
                    panic_text(&p),
                    s.package_rel()
                )]
            }
        };
        s.parts.phase.store(PHASE_DONE, Ordering::SeqCst);
        unregister(&s.parts);
        let secrets = crate::mask::report_secrets(results);
        // 先打码再去路径前缀（D15：任何字符串变换都不早于首次打码）
        notices
            .iter()
            .map(|n| s.scrub(&package::redact_text(n, &s.secret_values, &secrets)))
            .collect()
    }

    #[cfg(test)]
    fn parts(&self) -> Arc<Parts> {
        self.inner().parts.clone()
    }
}

fn panic_text(p: &Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "未知".into())
}

/// 原子写：临时文件 + rename
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// 对齐误差未知（`error_ms` 为 null）时按此计入打码时间窗
const UNKNOWN_ALIGNMENT_ERROR_MS: u64 = 1_000;

/// 打码时间窗在 MASK_LEAD_MS / MASK_TAIL_MS 之外再外扩的量：对齐误差 + 一帧
fn mask_pad_ms(a: &SegmentAlignment, fps: u32) -> u64 {
    a.error_ms.unwrap_or(UNKNOWN_ALIGNMENT_ERROR_MS) + package::frame_ms(fps)
}

/// 被取消的运行打码的时限：CLI 中断宽限只有 2 s，来不及就删除视频（`interrupted`）
const CANCEL_MASK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1_500);

/// 没有成片的各个原因（可同时成立）
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Removal {
    no_web_cases: bool,
    not_started: bool,
    interrupted: bool,
    incomplete: bool,
    mask_failed: bool,
    all_passed: bool,
}

impl Removal {
    /// 契约：多个原因同时成立时取优先级最高者
    /// `no_web_cases` > `not_started` > `interrupted` > `incomplete` > `mask_failed` > `all_passed`
    fn reason(self) -> Option<RemovedReason> {
        [
            (self.no_web_cases, RemovedReason::NoWebCases),
            (self.not_started, RemovedReason::NotStarted),
            (self.interrupted, RemovedReason::Interrupted),
            (self.incomplete, RemovedReason::Incomplete),
            (self.mask_failed, RemovedReason::MaskFailed),
            (self.all_passed, RemovedReason::AllPassed),
        ]
        .into_iter()
        .find_map(|(on, r)| on.then_some(r))
    }
}

/// 关键帧抽取结果
struct Keyframes {
    count: usize,
    truncated: bool,
    scene: Vec<SceneKeyframe>,
}

impl VideoSession {
    /// 审查 N4 / AC3：这段录像不能按原样保留（要涂黑用例外的时段、登记了打码区域，或 secret 输入框的
    /// 保护 / 位置无法确认）。置位后中断收尾与二次信号都会删除未经后处理的原始录像，不管有没有登记黑框
    fn raw_unsafe(&mut self) {
        self.parts.needs_post.store(true, Ordering::SeqCst);
        unmasked::set_pending(true);
    }

    fn package_dir(&self) -> PathBuf {
        self.artifacts.dir.join(PACKAGE_DIR)
    }

    /// 过程包目录相对项目根（提示用）
    fn package_rel(&self) -> String {
        let d = self.package_dir();
        d.strip_prefix(&self.artifacts.root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| d.display().to_string())
    }

    /// 去掉项目根的绝对路径前缀（gap 原因里的 ffmpeg stderr、提示等；按整串替换，不做字节切片）
    fn scrub(&self, s: &str) -> String {
        scrub_root(s, &self.artifacts.root)
    }

    #[cfg(test)]
    fn race(&self, at: Race) {
        if let Some((p, f)) = &self.race {
            if *p == at {
                f();
            }
        }
    }

    /// manifest 登记的成片必须在磁盘上（审查 M4 / M5）：写包期间被中断收尾删掉了就按没有成片登记。
    /// 返回是否改动
    fn reconcile_video(&self, m: &mut Manifest, dir: &Path, cancelled: bool) -> bool {
        let Some(file) = m.video.file.clone() else {
            return false;
        };
        if dir.join(&file).is_file() {
            return false;
        }
        m.video.file = None;
        m.video.duration_ms = None;
        m.video.removed_reason = Some(if cancelled {
            RemovedReason::Interrupted
        } else {
            RemovedReason::Incomplete
        });
        for seg in &mut m.segments {
            seg.file = None;
        }
        m.notes
            .push("成片在写包期间被删除（中断收尾），manifest 按磁盘实际登记为没有成片".into());
        true
    }

    /// 写进 manifest.json 的值：先打码，再去项目根路径前缀（D15 顺序）
    fn manifest_value(
        &self,
        m: &Manifest,
        secret_values: &[String],
        secrets: &[String],
    ) -> serde_json::Value {
        let mut value = serde_json::to_value(m).expect("Manifest 可序列化");
        package::redact_value(&mut value, secret_values, secrets);
        self.scrub_value(&mut value);
        value
    }

    /// 与 manifest.json 内容相同的 [`Manifest`]（md 按它渲染）
    fn written_manifest(
        &self,
        m: &Manifest,
        secret_values: &[String],
        secrets: &[String],
    ) -> Manifest {
        serde_json::from_value(self.manifest_value(m, secret_values, secrets))
            .expect("manifest 值可反序列化")
    }

    /// 对 JSON 值树每个字符串做 [`Self::scrub`]（在打码之后调用）
    fn scrub_value(&self, v: &mut serde_json::Value) {
        match v {
            serde_json::Value::String(s) => *s = self.scrub(s),
            serde_json::Value::Array(a) => a.iter_mut().for_each(|x| self.scrub_value(x)),
            serde_json::Value::Object(o) => o.values_mut().for_each(|x| self.scrub_value(x)),
            _ => {}
        }
    }

    fn forward(&mut self, mark: RecorderMark) {
        if self.state == RecState::Recording {
            lock(&self.parts.recorder).mark(mark);
        }
    }

    fn fail_start(&mut self, why: &str) -> String {
        let now = ffmpeg::now_wall_ms();
        self.state = RecState::Failed(why.to_string());
        self.parts.phase.store(PHASE_IDLE, Ordering::SeqCst);
        self.gaps.push(GapWall {
            start_wall_ms: now,
            end_wall_ms: OPEN,
            reason: why.to_string(),
        });
        // 只在运行中提示一次（结束提示里的「录屏缺口」再说明原因）
        let msg = format!("录屏没能开始，本次运行不再录屏（用例结论不受影响）：{why}");
        self.scrub(&package::redact_text(&msg, &self.secret_values, &[]))
    }

    fn start_recording(&mut self, pid: u32, fit: &WindowFit) -> Option<String> {
        let window_pt = window_pt_of(&fit.window);
        let Some(display) = (self.display)() else {
            return Some(self.fail_start("读不到主显示器信息"));
        };
        let (g, partial) = match geometry_for(
            window_pt,
            fit.content_origin,
            fit.content_size,
            display,
            self.config.max_width,
        ) {
            Ok(x) => x,
            Err(e) => return Some(self.fail_start(&format!("{e:#}"))),
        };
        // AC3 / I-2：录制从窗口摆好开始，早于第一个用例进入步骤循环，开头总有一段在用例之外、要涂黑，
        // 所以原始录像必须经后处理才能成为成片。ffmpeg 在 start 等就绪期间就已在写原始录像：
        // 登记路径与置位（中断收尾、二次信号据此删除它）都要在 start 之前，启动失败再复位
        unmasked::register(&self.parts.raw);
        self.raw_unsafe();
        let started = {
            let mut rec = lock(&self.parts.recorder);
            self.parts.phase.store(PHASE_RECORDING, Ordering::SeqCst);
            let r = rec.start(&CaptureTarget::Window {
                pid,
                window_pt,
                content_origin_pt: fit.content_origin,
                content_size_pt: fit.content_size,
            });
            if r.is_err() {
                self.parts.phase.store(PHASE_IDLE, Ordering::SeqCst);
            }
            r
        };
        if let Err(e) = started {
            // 没开始录：不会有成片。删掉可能残留的半截原始录像后复位
            let _ = std::fs::remove_file(&self.parts.raw);
            self.parts.needs_post.store(false, Ordering::SeqCst);
            unmasked::set_pending(false);
            return Some(self.fail_start(&format!("{e:#}")));
        }
        self.state = RecState::Recording;
        self.geometry = Some(g);
        self.window = Some(fit.window);
        self.last_alive_wall_ms = ffmpeg::now_wall_ms();
        self.notes.extend(partial);
        if fit.clamped {
            let w = fit.window;
            self.notes.push(format!(
                "Chrome 窗口被屏幕限制，小于目标尺寸（读回 {}×{} 点），视频里页面可能被裁切",
                w.width, w.height
            ));
        }
        None
    }

    /// 录制中核对录制进程；意外退出则从上次确认存活的时刻起记缺口（D17：不重启）
    fn check_alive(&mut self, wall_ms: u64) {
        if self.state != RecState::Recording {
            return;
        }
        if lock(&self.parts.recorder).alive() {
            self.last_alive_wall_ms = wall_ms;
            return;
        }
        self.state = RecState::Died;
        self.death_gap = Some(self.gaps.len());
        self.gaps.push(GapWall {
            start_wall_ms: self.last_alive_wall_ms,
            end_wall_ms: OPEN,
            reason: "录制进程意外退出，之后不再录制".into(),
        });
    }

    fn stop_recording(&mut self) {
        if self.state == RecState::Recording {
            self.check_alive(ffmpeg::now_wall_ms());
        }
        if matches!(self.state, RecState::Recording | RecState::Died) {
            let died = self.state == RecState::Died;
            let stopped = {
                let mut rec = lock(&self.parts.recorder);
                if self.parts.phase.load(Ordering::SeqCst) == PHASE_RECORDING {
                    let r = rec.stop();
                    self.parts.phase.store(PHASE_STOPPED, Ordering::SeqCst);
                    r
                } else {
                    // 中断收尾已经停掉了录制器：接着用它停下的那一段
                    lock(&self.parts.stopped)
                        .take()
                        .ok_or_else(|| anyhow!("录制已被中断收尾停止"))
                }
            };
            self.close_open(ffmpeg::now_wall_ms());
            match stopped {
                Ok(mut seg) => {
                    let complete = seg.raw_file.is_some();
                    let video_end_wall = seg.anchor_wall_ms + seg.duration_ms;
                    let mut gaps = std::mem::take(&mut seg.gaps);
                    if let Some(i) = self.death_gap.take() {
                        let g = self.gaps.remove(i);
                        // 录制器报告了更具体的缺口就用它的；否则成片完整时缺口从成片末尾开始（审查 I3）
                        if gaps.is_empty() {
                            gaps.push(GapWall {
                                start_wall_ms: if complete {
                                    video_end_wall
                                } else {
                                    g.start_wall_ms
                                },
                                end_wall_ms: g.end_wall_ms.max(video_end_wall),
                                ..g
                            });
                        }
                    }
                    let from = self.gaps.len();
                    self.gaps.append(&mut gaps);
                    if complete && (died || self.gaps.len() > from) {
                        self.exit_gaps = from..self.gaps.len();
                    }
                    if !complete {
                        self.stop_error = Some("录制器没有产出视频文件".into());
                    }
                    if !seg.overlay_owners.is_empty() {
                        let msg = format!(
                            "录制期间检测到系统局部通知浮层（{}），未整帧涂黑，部分画面可能被该浮层遮挡",
                            seg.overlay_owners.join("、")
                        );
                        self.notes.push(msg.clone());
                        self.notices.push(msg);
                    }
                    self.apply_window_moves(&seg);
                    self.widen_masks(&seg);
                    self.segment = Some(seg);
                }
                Err(e) => {
                    let e = format!("{e:#}");
                    match self.death_gap {
                        Some(i) => self.gaps[i].reason = format!("录制进程意外退出：{e}"),
                        None => self.notes.push(format!("停止录制失败：{e}")),
                    }
                    self.stop_error = Some(e);
                }
            }
            self.state = RecState::Stopped;
        }
        self.close_open(ffmpeg::now_wall_ms());
    }

    /// 还开着的缺口、打码区间收口到 `now`
    fn close_open(&mut self, now: u64) {
        for g in &mut self.gaps {
            if g.end_wall_ms == OPEN {
                g.end_wall_ms = now;
            }
        }
        for m in &mut self.masks {
            if m.end_wall_ms == OPEN {
                m.end_wall_ms = now + MASK_TAIL_MS;
            }
        }
    }

    /// D14 ②：Chrome 窗口外框偏离录制区域的时段与打码区间重叠时，平移（尺寸不变）就按位移追加一份打码区域；
    /// 尺寸变了或换算不出（无法界定页面位置）→ 记下原因，写包时按 mask_failed 删除视频
    fn apply_window_moves(&mut self, seg: &RecordedSegment) {
        geometry_log(serde_json::json!({
            "event": "segment", "anchor_wall_ms": seg.anchor_wall_ms, "duration_ms": seg.duration_ms,
            "window_moves": seg.window_moves.len(),
        }));
        for mv in &seg.window_moves {
            geometry_log(serde_json::json!({
                "event": "window_move", "start_wall_ms": mv.start_wall_ms, "end_wall_ms": mv.end_wall_ms,
                "window_pt": [mv.window_pt.x, mv.window_pt.y, mv.window_pt.w, mv.window_pt.h],
            }));
        }
        let Some(g) = self.geometry else { return };
        let home = g.window_pt;
        let mut added = vec![];
        for mv in &seg.window_moves {
            let from = mv
                .start_wall_ms
                .saturating_sub(SAMPLE_PERIOD.as_millis() as u64 + MASK_LEAD_MS);
            let to = mv.end_wall_ms.saturating_add(MASK_TAIL_MS);
            let overlapping: Vec<&MaskWall> = self
                .masks
                .iter()
                .filter(|m| m.start_wall_ms <= to && from <= m.end_wall_ms)
                .collect();
            if overlapping.is_empty() {
                continue;
            }
            let p = mv.window_pt;
            if (p.w - home.w).abs() > 1.0 || (p.h - home.h).abs() > 1.0 {
                self.track_failed.get_or_insert(format!(
                    "录制期间 Chrome 窗口尺寸变了（{:.0}×{:.0} 点 → {:.0}×{:.0} 点），无法换算敏感输入框位置",
                    home.w, home.h, p.w, p.h
                ));
                return;
            }
            // 屏幕点位移 → 输出像素位移（× 缩放 × 输出宽 / 裁剪宽）
            let k = screen::scale_of(&g.display) * g.out.0 as f64 / g.crop_px.w.max(1) as f64;
            let (dx, dy) = ((p.x - home.x) * k, (p.y - home.y) * k);
            for m in overlapping {
                let r = m.rect_px;
                let x0 = (r.x as f64 + dx).max(0.0);
                let y0 = (r.y as f64 + dy).max(0.0);
                let x1 = (r.x as f64 + r.w as f64 + dx).min(g.out.0 as f64);
                let y1 = (r.y as f64 + r.h as f64 + dy).min(g.out.1 as f64);
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }
                added.push(MaskWall {
                    case: m.case.clone(),
                    step: m.step,
                    start_wall_ms: from.max(m.start_wall_ms),
                    end_wall_ms: to.min(m.end_wall_ms),
                    rect_px: PxRect {
                        x: x0.floor() as u32,
                        y: y0.floor() as u32,
                        w: (x1.ceil() - x0.floor()) as u32,
                        h: (y1.ceil() - y0.floor()) as u32,
                    },
                });
            }
        }
        self.masks.extend(added);
    }

    /// 审查 I6：打码时间窗两端再各外扩该段对齐误差 + 一帧（误差未知按 1000 ms），宁可多遮不可漏遮
    fn widen_masks(&mut self, seg: &RecordedSegment) {
        let pad = mask_pad_ms(&seg.alignment, seg.params.fps);
        for m in &mut self.masks {
            m.start_wall_ms = m.start_wall_ms.saturating_sub(pad);
            m.end_wall_ms = m.end_wall_ms.saturating_add(pad);
        }
    }

    /// 有可用视频文件的段的时钟
    fn seg_clock(&self) -> Option<SegmentClock> {
        let seg = self.segment.as_ref()?;
        seg.raw_file.as_ref()?;
        Some(SegmentClock {
            index: 0,
            anchor_wall_ms: seg.anchor_wall_ms,
            end_ms: seg.duration_ms,
        })
    }

    /// 墙钟 → 视频毫秒：在段内且不在缺口内（与 trace 的换算规则一致）
    fn video_ms_at(&self, wall_ms: u64) -> Option<u64> {
        if self
            .gaps
            .iter()
            .any(|g| g.start_wall_ms <= wall_ms && wall_ms <= g.end_wall_ms)
        {
            return None;
        }
        package::to_video_ms(wall_ms, &self.seg_clock()?)
    }

    /// D2：有可用视频文件的段的整帧涂黑区间（用例外 + occluded / missing 遮挡，两端各外扩一帧 + 对齐误差）
    fn blackouts(&self) -> Vec<ManifestBlackout> {
        let (Some(seg), Some(clock)) = (self.segment.as_ref(), self.seg_clock()) else {
            return vec![];
        };
        let cases: Vec<CaseClock> = self.cases.values().copied().collect();
        package::plan_blackouts(
            &cases,
            &seg.occlusions,
            &clock,
            mask_pad_ms(&seg.alignment, seg.params.fps),
        )
    }

    /// D16 → D14 打码 + 涂黑 → 成片；返回 (成片是否存在, 没有成片的原因)。
    /// 各原因可能同时成立，按契约优先级取第一个（[`Removal::reason`]）
    fn finish_video(
        &mut self,
        run_passed: bool,
        cancelled: bool,
        blackouts: &[(u64, u64)],
        notices: &mut Vec<String>,
    ) -> (bool, Option<RemovedReason>) {
        let video = self.parts.video.clone();
        // 原始录像不能原样保留：要涂黑（AC3）、登记过打码区域，或保护 / 位置无法确认（审查 N4：没有黑框也算）
        let needs_post = !blackouts.is_empty()
            || !self.masks.is_empty()
            || self.track_failed.is_some()
            || self.parts.needs_post.load(Ordering::SeqCst);
        let no_web_cases = self.web_cases == 0;
        let not_started = !no_web_cases
            && (matches!(self.state, RecState::Failed(_))
                || (self.segment.is_none() && self.stop_error.is_none()));
        let mut why = Removal {
            no_web_cases,
            not_started,
            // 被取消且需要后处理：只要最后没有处理好的成片，就是「来不及打码 / 涂黑」
            interrupted: cancelled && needs_post,
            all_passed: self.mode == VideoMode::Failed && run_passed,
            ..Default::default()
        };
        let raw = self
            .segment
            .as_ref()
            .and_then(|s| s.raw_file.clone())
            .filter(|p| p.exists());
        let Some(raw) = raw else {
            // 中断收尾已把（不需要后处理的）原始录像改名为成片：按成片存在处理（审查 Minor 5）
            if !needs_post && self.segment.is_some() && video.is_file() {
                if why.all_passed {
                    let _ = std::fs::remove_file(&video);
                    return (false, why.reason());
                }
                return (true, None);
            }
            why.incomplete = !no_web_cases && !not_started;
            return (false, why.reason());
        };
        if why.all_passed {
            let _ = std::fs::remove_file(&raw);
            unmasked::set_pending(false);
            return (false, why.reason());
        }
        // D14 ③：打码位置无法界定（重测失败、窗口位移无法换算）→ 不打码、直接删除，按 mask_failed
        if let Some(reason) = self.track_failed.clone() {
            let _ = std::fs::remove_file(&raw);
            let _ = std::fs::remove_file(&video);
            unmasked::set_pending(false);
            if !cancelled {
                why.mask_failed = true;
            }
            self.notes
                .push(format!("{reason}，已删除视频（不留可能含明文的成片）"));
            notices.push(format!(
                "{reason}，已删除视频（宁可没有视频也不留可能含明文的成片）"
            ));
            return (false, why.reason());
        }
        if !needs_post {
            return match std::fs::rename(&raw, &video) {
                Ok(()) => (true, None),
                Err(e) => {
                    let _ = std::fs::remove_file(&raw);
                    self.notes.push(format!("视频改名失败：{e}"));
                    why.incomplete = true;
                    (false, why.reason())
                }
            };
        }
        // 被取消时只在中断宽限内尝试打码，来不及就删除（interrupted）
        let timeout = cancelled.then_some(self.cancel_mask_timeout);
        #[cfg(test)]
        self.race(Race::BeforeMask);
        let masked = self.mask_video(&raw, &video, blackouts, timeout);
        let _ = std::fs::remove_file(&raw);
        unmasked::set_pending(false);
        match masked {
            Ok(()) => {
                // 成片已打好码：中断收尾不能再删它（审查 Minor 4）
                self.parts.phase.store(PHASE_MASKED, Ordering::SeqCst);
                (true, None)
            }
            Err(e) => {
                let _ = std::fs::remove_file(&video);
                let why_text = format!("{e:#}");
                let what = if cancelled {
                    "运行被取消，来不及打码"
                } else {
                    why.mask_failed = true;
                    "视频打码失败"
                };
                self.notes.push(format!(
                    "{what}，已删除视频（不留未打码的成片）：{why_text}"
                ));
                notices.push(format!(
                    "{what}，已删除视频（宁可没有视频也不留未打码的成片）：{why_text}"
                ));
                (false, why.reason())
            }
        }
    }

    fn mask_video(
        &self,
        raw: &Path,
        video: &Path,
        blackouts: &[(u64, u64)],
        timeout: Option<std::time::Duration>,
    ) -> Result<()> {
        let (ffmpeg_path, encoder) = self
            .tools
            .clone()
            .ok_or_else(|| anyhow!("没有可用于打码的 ffmpeg"))?;
        let seg = self.segment.as_ref().ok_or_else(|| anyhow!("没有录制段"))?;
        let clocks: Vec<SegmentClock> = self.seg_clock().into_iter().collect();
        let boxes: Vec<ffmpeg::MaskBox> = self
            .masks
            .iter()
            .filter_map(|m| {
                let (_, start_ms, end_ms) =
                    package::wall_to_video_span(m.start_wall_ms, m.end_wall_ms, &clocks)?;
                Some(ffmpeg::MaskBox {
                    rect: m.rect_px,
                    start_ms,
                    end_ms,
                })
            })
            .collect();
        let exprs = ffmpeg::time_span_exprs(blackouts, seg.duration_ms);
        let args = ffmpeg::mask_args(raw, video, &boxes, &exprs, encoder, seg.params.fps);
        let timeout = timeout
            .unwrap_or_else(|| std::time::Duration::from_millis(60_000 + seg.duration_ms * 3));
        ffmpeg::run_to_completion_log_tracked(&ffmpeg_path, &args, timeout, &self.parts.post_pid)?;
        mp4::duration_ms(video)?;
        Ok(())
    }

    /// D21 两遍抽关键帧（从打码、涂黑后的成片），挂到 trace 步骤；返回计数与未挂到步骤的场景帧。
    /// AC4：落在涂黑区间内的步骤帧不抽、场景帧丢弃
    fn extract_keyframes(
        &self,
        events: &mut [TraceEvent],
        video: &Path,
        kdir: &Path,
        blackouts: &[(u64, u64)],
    ) -> Result<Keyframes> {
        let (ffmpeg_path, _) = self
            .tools
            .clone()
            .ok_or_else(|| anyhow!("没有可用于抽帧的 ffmpeg"))?;
        let seg = self.segment.as_ref().ok_or_else(|| anyhow!("没有录制段"))?;
        let fps = seg.params.fps.max(1);
        let size =
            ffmpeg::fit_long_side(seg.params.width, seg.params.height, self.config.max_width);
        let timeout = std::time::Duration::from_millis(60_000 + seg.duration_ms * 3);
        let all = package::drop_blacked_frames(
            package::plan_step_frames(events, fps, seg.duration_ms, usize::MAX),
            blackouts,
            fps,
        );
        let mut truncated = all.len() > KEYFRAME_LIMIT;
        let plan: Vec<package::PlannedFrame> = all.into_iter().take(KEYFRAME_LIMIT).collect();
        let numbered = |prefix: &str, i: usize| kdir.join(format!(".{prefix}-{i:04}.jpg"));
        let outputs = |prefix: &str| -> Vec<PathBuf> {
            (1..)
                .map(|i| numbered(prefix, i))
                .take_while(|p| p.exists())
                .collect()
        };
        // 第一遍：计划帧号。select 按帧号升序输出，与计划顺序一一对应；没出的（超出成片的）帧不挂
        let mut produced: Vec<package::PlannedFrame> = vec![];
        if !plan.is_empty() {
            let frames: Vec<u64> = plan.iter().map(|p| p.frame).collect();
            let pattern = kdir.join(".step-%04d.jpg");
            let args = ffmpeg::step_frame_args(video, &frames, size, &pattern);
            ffmpeg::run_to_completion_log_tracked(
                &ffmpeg_path,
                &args,
                timeout,
                &self.parts.post_pid,
            )?;
            let files = outputs("step");
            for (i, f) in files.iter().enumerate() {
                match plan.get(i) {
                    Some(p) => {
                        std::fs::rename(f, kdir.join(&p.name))?;
                        produced.push(p.clone());
                    }
                    None => {
                        let _ = std::fs::remove_file(f);
                    }
                }
            }
        }
        // 第二遍：场景变化帧，先保步骤帧
        let room = KEYFRAME_LIMIT.saturating_sub(produced.len());
        let max = SCENE_FRAME_LIMIT.min(room);
        let mut scene: Vec<(u64, String)> = vec![];
        if max == 0 {
            truncated = true;
        } else {
            let pattern = kdir.join(".scene-%04d.jpg");
            // 多要一帧：抽到超过上限才算截断（恰好等于上限不误报，审查 Minor 10）
            // I-1：涂黑时刻（两端各放宽一帧）在场景判定之前就丢掉，不占配额与最小间隔
            let exclude = ffmpeg::time_span_exprs(
                &package::widen_spans(blackouts, package::frame_ms(fps)),
                seg.duration_ms,
            );
            let args = ffmpeg::scene_frame_args(
                video,
                SCENE_THRESHOLD,
                SCENE_MIN_GAP_MS,
                max + 1,
                size,
                &pattern,
                &exclude,
            );
            let log = ffmpeg::run_scene_frames_log_tracked(
                &ffmpeg_path,
                &args,
                timeout,
                &self.parts.post_pid,
            )?;
            let times = ffmpeg::parse_showinfo_times(&log);
            let files = outputs("scene");
            // 没有对上 showinfo 时间的多余输出（无法确定时间）不保留
            for f in files.iter().skip(times.len()) {
                let _ = std::fs::remove_file(f);
            }
            // 安全网：select 已排除涂黑时刻，仍落在涂黑区间里的丢掉；配额与截断只统计剩下的（I-1）
            let mut kept: Vec<(&PathBuf, u64)> = vec![];
            for (f, ms) in files.iter().zip(times.iter().copied()) {
                if package::frame_blacked(ms, blackouts, fps) {
                    let _ = std::fs::remove_file(f);
                } else {
                    kept.push((f, ms));
                }
            }
            if kept.len() > max {
                truncated = true;
                for (f, _) in kept.split_off(max) {
                    let _ = std::fs::remove_file(f);
                }
            }
            // 文件名前缀与写进 manifest 的 video_ms 取同一个数（showinfo 的 pts 换算的毫秒）
            for (f, ms) in kept {
                let mut name = format!("{ms:08}-scene.jpg");
                let mut k = 2;
                while kdir.join(&name).exists() {
                    name = format!("{ms:08}-scene-{k}.jpg");
                    k += 1;
                }
                std::fs::rename(f, kdir.join(&name))?;
                scene.push((ms, name));
            }
        }
        let rest = package::attach_keyframes(events, &package::frame_refs(&produced), &scene);
        Ok(Keyframes {
            count: produced.len() + scene.len(),
            truncated,
            scene: rest
                .into_iter()
                .map(|(video_ms, name)| SceneKeyframe {
                    video_ms,
                    file: format!("{KEYFRAME_DIR}/{name}"),
                })
                .collect(),
        })
    }

    fn write_package_inner(
        &mut self,
        report: &RunReport,
        results: &[CaseResult],
        run_passed: bool,
        cancelled: bool,
    ) -> Vec<String> {
        let dir = self.package_dir();
        let rel = self.package_rel();
        let kdir = dir.join(KEYFRAME_DIR);
        if let Err(e) = std::fs::create_dir_all(&kdir) {
            // 原始录像仍按中断收尾的规则处理（有打码区域就删除）
            self.parts.shutdown();
            return vec![format!("无法创建过程包目录 {rel}：{e}")];
        }
        let mut notices = std::mem::take(&mut self.notices);
        // 运行已被取消、录制进程随中断先行收尾且成片完整：不是意外退出，不记缺口（审查 I3）
        if cancelled && !self.exit_gaps.is_empty() {
            let r = std::mem::replace(&mut self.exit_gaps, 0..0);
            self.gaps.drain(r);
            self.notes
                .push("运行被中断，ffmpeg 已随中断收尾（视频到中断时刻为止）".into());
        }

        // 1. 视频：打码 + 涂黑 → mode=failed
        let blackouts = self.blackouts();
        let spans = package::blackout_union(&blackouts);
        let (video_present, removed_reason) =
            self.finish_video(run_passed, cancelled, &spans, &mut notices);
        #[cfg(test)]
        self.race(Race::AfterVideo);

        // 2. trace（数据源为导出层打码后的报告；所有字符串先打码再截断）
        let masked = crate::mask::mask_for_export(report);
        let secrets = crate::mask::report_secrets(results);
        let artifacts_rel = self
            .artifacts
            .dir
            .strip_prefix(&self.artifacts.root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| self.artifacts.dir.display().to_string());
        let clocks: Vec<SegmentClock> = self.seg_clock().into_iter().collect();
        let occlusions = self
            .segment
            .as_ref()
            .map(|s| s.occlusions.clone())
            .unwrap_or_default();
        let gaps = self.gaps.clone();
        let mut events = package::build_trace(&TraceInput {
            report: &masked,
            artifacts_rel: &artifacts_rel,
            clocks: &self.cases,
            segments: &clocks,
            recorded_sides: &[Side::Web],
            gaps: &gaps,
            occlusions: &occlusions,
            masks: &self.masks,
            secret_values: &self.secret_values,
            secrets: &secrets,
        });

        // 3. 关键帧（D21）：从打码后的成片抽；被取消的运行、没有成片时不抽
        let video = self.parts.video.clone();
        let mut keyframes = ManifestKeyframes {
            count: 0,
            limit: KEYFRAME_LIMIT,
            scene_threshold: SCENE_THRESHOLD,
            truncated: false,
            skipped_reason: None,
            scene: vec![],
        };
        if cancelled {
            keyframes.skipped_reason = Some("运行被取消，不抽关键帧".into());
        } else if !video_present {
            keyframes.skipped_reason = Some("没有视频".into());
        } else {
            match self.extract_keyframes(&mut events, &video, &kdir, &spans) {
                Ok(k) => {
                    keyframes.count = k.count;
                    keyframes.truncated = k.truncated;
                    keyframes.scene = k.scene;
                }
                Err(e) => {
                    // 半成品与已挂上的引用一并撤掉
                    let _ = std::fs::remove_dir_all(&kdir);
                    let _ = std::fs::create_dir_all(&kdir);
                    for ev in &mut events {
                        if let TraceEvent::Step { keyframes, .. } = ev {
                            keyframes.clear();
                        }
                    }
                    let why = format!("关键帧抽取失败：{e:#}");
                    keyframes.skipped_reason = Some(why.clone());
                    self.notes.push(why);
                }
            }
        }

        // 4. manifest
        if !self.masks.is_empty() {
            self.notes.push(
                "视频打码：录屏时 fill 的敏感输入框按圆点绘制（不渲染明文），fill / select 的目标由黑框覆盖到用例结束并随位置变化逐步追加，圆点保护没生效、位置无法界定或页面重建了输入框时删除视频；页面在别处回显该值、select 选中项含敏感值（只有黑框）、或敏感值不经 secret 变量输入时，视频里仍可能看见".into(),
            );
        }
        let mut manifest = self.manifest(
            report,
            &masked,
            run_passed,
            video_present,
            removed_reason,
            &clocks,
            &gaps,
            &occlusions,
            blackouts,
            keyframes,
        );
        package::sanitize_manifest(&mut manifest);
        self.reconcile_video(&mut manifest, &dir, cancelled);

        // 5. trace / md / vtt / ANALYZE（先打码后渲染；内部不变式被破坏时 panic 只让对应文件缺失）
        let sv = self.secret_values.clone();
        let mut failures: Vec<String> = vec![];
        #[cfg(test)]
        let inject = self.inject_render_panic;
        #[cfg(not(test))]
        let inject = false;
        let guarded = |what: &str, f: &dyn Fn() -> String| -> Option<String> {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if inject {
                    panic!("注入的渲染故障");
                }
                f()
            }))
            .map_err(|p| format!("{what} 生成失败（内部错误：{}）", panic_text(&p)))
            .ok()
        };
        let trace_text = guarded(TRACE_FILE, &|| {
            package::redact_events(&events, &sv, &secrets)
                .iter()
                .map(|e| serde_json::to_string(e).expect("TraceEvent 可序列化") + "\n")
                .collect()
        });
        // md 由 trace 事件与「将写出的 manifest」（先打码、再去项目根路径前缀，D15）渲染，
        // 不再对 md 全文去前缀：否则 md 与按包内 trace + manifest 重新渲染的结果不一致（规范第 8 节）
        let md = guarded(MARKDOWN_FILE, &|| {
            let written = self.written_manifest(&manifest, &sv, &secrets);
            package::render_markdown(&events, &written, &sv, &secrets)
        });
        let vtt = guarded(SUBTITLE_FILE, &|| {
            package::render_vtt(&events, &sv, &secrets)
        });
        for (name, text) in [
            (TRACE_FILE, trace_text),
            (MARKDOWN_FILE, md),
            (SUBTITLE_FILE, vtt),
            (ANALYZE_FILE, Some(analyze::TEMPLATE.to_string())),
        ] {
            let Some(text) = text else {
                failures.push(format!("{name} 生成失败（内部错误），过程包缺少该文件"));
                continue;
            };
            if let Err(e) = std::fs::write(dir.join(name), text) {
                failures.push(format!("写入 {name} 失败：{e}"));
            }
        }
        for f in &failures {
            notices.push(format!("过程包不完整：{f}"));
        }
        manifest.notes.extend(failures);
        // 渲染之后到写 manifest 之前成片又被删：按磁盘实际改登记，并重渲染 md 保持一致
        if self.reconcile_video(&mut manifest, &dir, cancelled) {
            if let Some(md) = guarded(MARKDOWN_FILE, &|| {
                let written = self.written_manifest(&manifest, &sv, &secrets);
                package::render_markdown(&events, &written, &sv, &secrets)
            }) {
                let _ = std::fs::write(dir.join(MARKDOWN_FILE), md);
            }
        }

        // 6. manifest.json 最后原子写入（完整性标记）
        let value = self.manifest_value(&manifest, &sv, &secrets);
        let text = serde_json::to_string_pretty(&value).expect("JSON 值可序列化");
        if let Err(e) = write_atomic(&dir.join(MANIFEST_FILE), text.as_bytes()) {
            notices.push(format!("写入 {MANIFEST_FILE} 失败，过程包不完整：{e}"));
        }

        // 7. 结束提示（D22）
        // 以写出的 manifest 为准（写包期间成片可能被中断收尾删掉）
        let video_line = match &manifest.video.file {
            Some(f) => format!("视频 {f}"),
            None => format!(
                "没有视频：{}",
                manifest
                    .video
                    .removed_reason
                    .map(removed_text)
                    .unwrap_or("未知原因")
            ),
        };
        let mut out = vec![format!("过程包：{rel}/（{video_line}）")];
        out.extend(notices);
        if !manifest.gaps.is_empty() {
            out.push(format!(
                "录屏缺口 {} 处（这些时段的步骤没有视频时间）：{}",
                manifest.gaps.len(),
                manifest
                    .gaps
                    .iter()
                    .map(|g| g.reason.as_str())
                    .collect::<Vec<_>>()
                    .join("；")
            ));
        }
        if !manifest.occlusions.is_empty() {
            out.push(format!(
                "录制期间 Chrome 窗口被遮挡或不在前台 {} 段，见 process.md「遮挡时段」",
                manifest.occlusions.len()
            ));
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn manifest(
        &self,
        report: &RunReport,
        masked: &RunReport,
        run_passed: bool,
        video_present: bool,
        removed_reason: Option<RemovedReason>,
        clocks: &[SegmentClock],
        gaps: &[GapWall],
        occlusions: &[OcclusionWall],
        blackouts: Vec<ManifestBlackout>,
        keyframes: ManifestKeyframes,
    ) -> Manifest {
        let meta = masked.meta.as_ref();
        let video_file = video_present.then(|| VIDEO_FILE.to_string());
        let segments = match (&self.segment, clocks.first()) {
            (Some(seg), Some(c)) => vec![ManifestSegment {
                index: c.index,
                side: seg.side,
                recorder: seg.recorder.clone(),
                file: video_file.clone(),
                start_ms: 0,
                end_ms: seg.duration_ms,
                anchor_wall_ms: seg.anchor_wall_ms,
                fps: seg.params.fps,
                width: seg.params.width,
                height: seg.params.height,
                encoder: seg.params.encoder.clone(),
                capture: seg.params.capture.clone(),
                alignment: seg.alignment.clone(),
            }],
            _ => vec![],
        };
        let duration_ms = if video_present {
            mp4::duration_ms(&self.parts.video)
                .ok()
                .or(self.segment.as_ref().map(|s| s.duration_ms))
        } else {
            None
        };
        Manifest {
            format: FORMAT.into(),
            codebaby_version: env!("CARGO_PKG_VERSION").into(),
            run: ManifestRun {
                id: meta.map(|m| m.id.clone()).unwrap_or_default(),
                env: meta.map(|m| m.env.clone()).unwrap_or_default(),
                command: meta.map(|m| m.command.clone()).unwrap_or_default(),
                source: meta.map(|m| m.source.clone()).unwrap_or_default(),
                started_wall_ms: meta.map_or(0, |m| m.started_at_ms),
                finished_wall_ms: meta.map_or(0, |m| m.finished_at_ms),
                cancelled: meta.is_some_and(|m| m.cancelled),
                git: meta.and_then(|m| m.git.as_ref()).map(|g| ManifestGit {
                    commit: (!g.commit.is_empty()).then(|| g.commit.clone()),
                    branch: (!g.branch.is_empty()).then(|| g.branch.clone()),
                    dirty: Some(g.dirty),
                }),
            },
            result: ManifestResult {
                total: report.total,
                passed: report.passed,
                failed: report.failed,
                skipped: report.skipped,
                run_passed,
            },
            video: ManifestVideo {
                mode: self.mode,
                file: video_file,
                removed_reason,
                duration_ms,
            },
            segments,
            gaps: package::gaps_to_manifest(gaps, clocks),
            occlusions: package::occlusions_to_manifest(occlusions, clocks),
            masks: package::masks_to_manifest(
                &self.masks,
                clocks,
                &package::case_index_by_dir(masked),
            ),
            blackouts,
            keyframes,
            notes: self.notes.clone(),
            files: ManifestFiles {
                trace: TRACE_FILE.into(),
                markdown: MARKDOWN_FILE.into(),
                subtitles: SUBTITLE_FILE.into(),
                analyze: ANALYZE_FILE.into(),
                keyframes_dir: KEYFRAME_DIR.into(),
            },
        }
    }
}

fn removed_text(r: RemovedReason) -> &'static str {
    match r {
        RemovedReason::AllPassed => "mode=failed 且本次运行全部通过，视频已删除",
        RemovedReason::MaskFailed => "打码失败，视频已删除",
        RemovedReason::Incomplete => "录屏文件不完整，已删除",
        RemovedReason::NotStarted => "录屏没能开始",
        RemovedReason::NoWebCases => "本次运行没有 Web 用例，没有启动录屏",
        RemovedReason::Interrupted => "运行被取消，来不及打码，视频已删除",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Protocol;
    use crate::engine::ui::{StepRecord, UiEvidence, UiStepStatus};
    use crate::report::RunMeta;
    use crate::runner::{RequestSnapshot, ResponseSnapshot};
    use jsonschema::JSONSchema;
    use serde_json::Value;

    const TRACE_SCHEMA: &str = include_str!("../../../../docs/schema/process-trace.schema.json");
    const MANIFEST_SCHEMA: &str =
        include_str!("../../../../docs/schema/process-manifest.schema.json");
    /// 合成墙钟（早于真实时间：停止录制时以真实「现在」收口的区间都落在它之后）
    const T0: u64 = 1_000_000_000_000;
    const RUN: &str = ".codebaby/runs/r1";
    const KEY_A: &str = ".codebaby/runs/r1/web-a";
    const KEY_B: &str = ".codebaby/runs/r1/web-b";
    const SECRET: &str = "S3cr3t-Value-xyz";
    const TOKEN: &str = "tok-abcdefgh12345678";

    fn compile(text: &str) -> JSONSchema {
        let v: Value = serde_json::from_str(text).unwrap();
        JSONSchema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .compile(&v)
            .unwrap()
    }

    fn assert_valid(schema: &JSONSchema, v: &Value, what: &str) {
        if let Err(errs) = schema.validate(v) {
            let msgs: Vec<String> = errs
                .map(|e| format!("{} @ {}", e, e.instance_path))
                .collect();
            panic!("{what} 不符合 schema：{msgs:?}\n{v:#}");
        }
    }

    /// 最小 MP4：ftyp + moov/mvhd（timescale 1000）+ 空 mdat，与 Task 4 假 ffmpeg 写出的布局相同
    fn write_mp4(path: &Path, duration_ms: u32) {
        let mut b: Vec<u8> = vec![];
        let be = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_be_bytes());
        be(&mut b, 20);
        b.extend_from_slice(b"ftypisom");
        be(&mut b, 512);
        b.extend_from_slice(b"isom");
        be(&mut b, 116);
        b.extend_from_slice(b"moov");
        be(&mut b, 108);
        b.extend_from_slice(b"mvhd");
        for v in [0, 0, 0, 1000, duration_ms] {
            be(&mut b, v);
        }
        b.extend_from_slice(&[0u8; 80]);
        be(&mut b, 8);
        b.extend_from_slice(b"mdat");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b).unwrap();
    }

    #[derive(Default)]
    struct FakeState {
        alive: bool,
        started: bool,
        stopped: bool,
        start_err: Option<String>,
        marks: Vec<String>,
        /// 成片时长（零点固定为 T0，成片覆盖 [T0, T0 + duration]）
        duration_ms: u32,
        error_ms: Option<u64>,
        /// 录制器自己报告的缺口
        gaps: Vec<GapWall>,
        /// stop 报「文件不完整」
        stop_err: bool,
        /// 采样线程测到的窗口外框偏离
        window_moves: Vec<WindowMove>,
        /// start 期间（检查 start_err 之前）调用一次：观察录制器启动时会话已置位的状态
        on_start: Option<Box<dyn FnMut() + Send>>,
    }

    /// 假录制器：start 只记状态；stop 在原始录像位置写一个最小 MP4，零点固定为 T0
    struct FakeRecorder {
        st: Arc<Mutex<FakeState>>,
        raw: PathBuf,
        occlusions: Vec<OcclusionWall>,
    }

    impl Recorder for FakeRecorder {
        fn side(&self) -> Side {
            Side::Web
        }
        fn preflight(&mut self) -> Vec<String> {
            vec![]
        }
        fn start(&mut self, _: &CaptureTarget) -> Result<()> {
            let hook = lock(&self.st).on_start.take();
            if let Some(mut h) = hook {
                h();
            }
            let mut st = lock(&self.st);
            if let Some(e) = &st.start_err {
                bail!("{e}");
            }
            st.started = true;
            st.alive = true;
            Ok(())
        }
        fn mark(&mut self, mark: RecorderMark) {
            lock(&self.st).marks.push(format!("{mark:?}"));
        }
        fn alive(&mut self) -> bool {
            lock(&self.st).alive
        }
        fn stop(&mut self) -> Result<RecordedSegment> {
            let mut st = lock(&self.st);
            if st.stopped {
                bail!("录制已停止");
            }
            st.stopped = true;
            if st.stop_err {
                bail!("录屏文件不完整（moov 缺失）");
            }
            write_mp4(&self.raw, st.duration_ms);
            Ok(RecordedSegment {
                side: Side::Web,
                recorder: RECORDER_NAME.into(),
                raw_file: Some(self.raw.clone()),
                duration_ms: st.duration_ms as u64,
                anchor_wall_ms: T0,
                alignment: SegmentAlignment {
                    method: AlignmentMethod::StopMinusDuration,
                    error_ms: st.error_ms,
                },
                params: SegmentParams {
                    fps: 10,
                    width: 1280,
                    height: 800,
                    encoder: "libx264".into(),
                    capture: Some(SegmentCapture::ScreenWindow {
                        screen: ScreenInfo {
                            device_index: 1,
                            name: "Capture screen 0".into(),
                            scale: 2.0,
                        },
                        window_pt: PtRect {
                            x: 0.0,
                            y: 25.0,
                            w: 1280.0,
                            h: 900.0,
                        },
                        content_origin_pt: PointPt { x: 0.0, y: 125.0 },
                        crop_px: PxRect {
                            x: 0,
                            y: 250,
                            w: 2560,
                            h: 1600,
                        },
                    }),
                },
                occlusions: self.occlusions.clone(),
                overlay_owners: vec![],
                window_moves: st.window_moves.clone(),
                masks: vec![],
                gaps: st.gaps.clone(),
                cases: Default::default(),
            })
        }
    }

    fn display() -> Option<DisplayInfo> {
        Some(DisplayInfo {
            bounds_pt: PtRect {
                x: 0.0,
                y: 0.0,
                w: 1512.0,
                h: 982.0,
            },
            pixel_w: 3024,
            pixel_h: 1964,
        })
    }

    fn fit() -> WindowFit {
        WindowFit {
            window: WindowBounds {
                left: 0,
                top: 25,
                width: 1280,
                height: 900,
            },
            content_origin: (0.0, 125.0),
            content_size: (1280.0, 800.0),
            clamped: false,
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        st: Arc<Mutex<FakeState>>,
        h: VideoHandle,
        #[allow(dead_code)]
        ffmpeg: Option<ffmpeg::fake::FakeFfmpeg>,
    }

    impl Fixture {
        fn pkg(&self) -> PathBuf {
            self.dir.path().join(RUN).join(PACKAGE_DIR)
        }
        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.pkg().join(name)).unwrap_or_default()
        }
        fn manifest(&self) -> Value {
            serde_json::from_str(&self.read(MANIFEST_FILE)).expect("manifest.json")
        }
        fn trace(&self) -> Vec<Value> {
            self.read(TRACE_FILE)
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }
    }

    /// `ffmpeg_mode`：Task 4 假 ffmpeg 的模式（打码 / 抽帧用）；None = 没有后处理工具
    fn fixture(mode: VideoMode, ffmpeg_mode: Option<&str>) -> Fixture {
        fixture_rooted(mode, ffmpeg_mode, None)
    }

    /// `root`：项目根（缺省为临时目录本身）；CLI 在项目根运行时它是相对路径 "."
    fn fixture_rooted(
        mode: VideoMode,
        ffmpeg_mode: Option<&str>,
        root: Option<PathBuf>,
    ) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = ArtifactsDir {
            root: root.unwrap_or_else(|| dir.path().to_path_buf()),
            dir: dir.path().join(RUN),
        };
        let st = Arc::new(Mutex::new(FakeState {
            duration_ms: 60_000,
            error_ms: Some(120),
            ..Default::default()
        }));
        let rec = FakeRecorder {
            st: st.clone(),
            raw: artifacts.dir.join(PACKAGE_DIR).join(RAW_FILE),
            occlusions: vec![OcclusionWall {
                start_wall_ms: T0 + 1_100,
                end_wall_ms: T0 + 1_400,
                kind: OcclusionKind::Occluded,
                by: vec!["终端".into()],
            }],
        };
        let ff = ffmpeg_mode
            .filter(|_| ffmpeg::fake::available())
            .map(ffmpeg::fake::FakeFfmpeg::new);
        let tools = ff.as_ref().map(|f| (f.path.clone(), Encoder::X264));
        let h = VideoHandle::with_recorder(
            mode,
            VideoConfig {
                mode,
                ..Default::default()
            },
            artifacts,
            Box::new(rec),
            tools,
            display,
            vec![SECRET.to_string()],
        );
        // 夹具的后处理是 bash 假 ffmpeg：主机负载高时启动就可能超过 1.5 s。这些测试验证的是「打好码之后」
        // 的行为，不是时限；时限由 cancelled_mask_timeout_deletes_video_and_reaps_child 用真实值验证
        h.inner().cancel_mask_timeout = std::time::Duration::from_secs(30);
        Fixture {
            dir,
            st,
            h,
            ffmpeg: ff,
        }
    }

    fn step(index: usize, action: &str, title: &str, at: u64, dur: u64) -> StepRecord {
        StepRecord {
            index,
            action: action.into(),
            title: title.into(),
            status: UiStepStatus::Passed,
            at_ms: at,
            duration_ms: dur,
            screenshot: None,
            detail: None,
            video_ms: None,
        }
    }

    fn ui_result(
        rel: &str,
        protocol: Protocol,
        key: &str,
        steps: Vec<StepRecord>,
        finished: u64,
        dur: u64,
    ) -> CaseResult {
        let mut r = CaseResult::placeholder(rel, rel, None);
        r.protocol = protocol;
        r.method = "WEB".into();
        r.finished_at_ms = finished;
        r.duration_ms = dur;
        r.response_snapshot = Some(ResponseSnapshot {
            status: 200,
            headers: vec![],
            body: String::new(),
            stderr: String::new(),
            duration_ms: dur,
            truncated: false,
            size: 0,
            protocol,
            frames: vec![],
            evidence: Some(UiEvidence {
                dir: key.into(),
                steps,
                environment: vec![],
                artifacts: vec![],
            }),
            stream: None,
        });
        r
    }

    /// Web A（有时钟、第 2 步填 secret）+ HTTP（secret 与凭据在请求体 / 响应体 / 头里）+ exec + Android（无时钟）
    fn mixed_results() -> Vec<CaseResult> {
        let web_a = ui_result(
            "collections/web/a.json",
            Protocol::Web,
            KEY_A,
            vec![
                step(0, "open", "打开 http://127.0.0.1:9/login", 0, 500),
                step(1, "click", "点击 按钮「登录」", 1_000, 200),
                step(
                    2,
                    "fill",
                    &format!("填写 密码 = {SECRET}，令牌 {TOKEN}"),
                    2_000,
                    300,
                ),
            ],
            T0 + 6_100,
            6_000,
        );
        let mut http = CaseResult::placeholder("collections/api/login.json", "登录接口", None);
        http.method = "POST".into();
        http.url = "http://127.0.0.1:9/login".into();
        http.status = 200;
        http.duration_ms = 40;
        http.finished_at_ms = T0 + 7_000;
        http.request = Some(RequestSnapshot {
            method: "POST".into(),
            url: "http://127.0.0.1:9/login".into(),
            headers: vec![("Authorization".into(), format!("Bearer {TOKEN}"))],
            body: format!(r#"{{"password":"{SECRET}"}}"#),
            truncated: false,
            cwd: String::new(),
        });
        http.response_snapshot = Some(ResponseSnapshot {
            status: 200,
            headers: vec![("X-Echo".into(), SECRET.into())],
            body: format!(r#"{{"echo":"{SECRET}","token":"{TOKEN}"}}"#),
            stderr: String::new(),
            duration_ms: 40,
            truncated: false,
            size: 10,
            protocol: Protocol::Http,
            frames: vec![],
            evidence: None,
            stream: None,
        });
        let mut ex = CaseResult::placeholder("collections/ex/a.json", "脚本", None);
        ex.protocol = Protocol::Exec;
        ex.method = "EXEC".into();
        ex.finished_at_ms = T0 + 7_500;
        ex.duration_ms = 100;
        let android = ui_result(
            "collections/and/a.json",
            Protocol::Android,
            ".codebaby/runs/r1/and-a",
            vec![
                step(0, "open", "启动应用", 0, 50),
                step(1, "tap", "点按 首页", 500, 50),
            ],
            T0 + 9_000,
            900,
        );
        vec![web_a, http, ex, android]
    }

    fn report_of(results: &[CaseResult]) -> RunReport {
        let meta = RunMeta {
            id: "r1".into(),
            source: "cli".into(),
            command: format!("codebaby run --video -e {SECRET}"),
            env: "dev".into(),
            started_at_ms: T0,
            finished_at_ms: T0 + 10_000,
            ..Default::default()
        };
        RunReport::new(results, true, Some(meta))
    }

    /// 录制 Web A：开窗（启动录制）→ 进入步骤 → 第 2 步登记 secret → 结束
    fn record_web_a(h: &VideoHandle) {
        assert_eq!(
            h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        h.case_begin(KEY_A, T0 + 1_000);
        h.secret(
            KEY_A,
            2,
            Rect {
                x: 100.0,
                y: 200.0,
                w: 300.0,
                h: 40.0,
            },
            T0 + 3_000,
            Ok(0),
        );
        h.case_end(KEY_A, T0 + 6_000);
    }

    fn finish(
        f: &Fixture,
        results: &mut [CaseResult],
        run_passed: bool,
        cancelled: bool,
    ) -> Vec<String> {
        f.h.stop_and_annotate(results);
        let mut report = report_of(results);
        report.meta.as_mut().unwrap().cancelled = cancelled;
        f.h.write_package(&report, results, run_passed, cancelled)
    }

    /// 过程包不变式（规范定稿）：逐行 schema、seq、首行 run、video_ms 与 segment 同空同不空、
    /// case 行 estimated ⇔ 没有时钟；manifest schema、video.file 与 removed_reason 恰有一个为 null、
    /// not_frontmost / missing 的 by 为空；manifest 最后原子写入（不留临时文件）
    fn assert_invariants(f: &Fixture, clocked: &[usize]) {
        let ts = compile(TRACE_SCHEMA);
        let trace = f.trace();
        assert!(!trace.is_empty());
        for (i, row) in trace.iter().enumerate() {
            assert_valid(&ts, row, &format!("trace 第 {} 行", i + 1));
            assert_eq!(row["seq"], i as u64);
            assert_eq!(row["type"] == "run", i == 0, "只有首行是 run：{row}");
            if i > 0 {
                assert_eq!(row["video_ms"].is_null(), row["segment"].is_null(), "{row}");
            }
            if row["type"] == "case" {
                let case = row["case"].as_u64().unwrap() as usize;
                assert_eq!(row["estimated"], !clocked.contains(&case), "{row}");
            }
        }
        assert_eq!(trace[0]["format"], FORMAT);
        let m = f.manifest();
        assert_valid(&compile(MANIFEST_SCHEMA), &m, "manifest");
        assert_eq!(m["format"], FORMAT);
        assert_ne!(
            m["video"]["file"].is_null(),
            m["video"]["removed_reason"].is_null(),
            "video.file 与 removed_reason 恰有一个为 null：{}",
            m["video"]
        );
        // 没有成片时 duration_ms 也为 null；有成片时文件存在
        assert_eq!(
            m["video"]["file"].is_null(),
            m["video"]["duration_ms"].is_null(),
            "{}",
            m["video"]
        );
        if let Some(file) = m["video"]["file"].as_str() {
            assert!(f.pkg().join(file).is_file());
        }
        assert_eq!(trace[0]["run_id"], m["run"]["id"]);
        // 一致性清单第 3 项：video_ms = wall_ms − 段零点，且落在段内；为 null 时 recorded 为 false
        for row in &trace[1..] {
            match row["video_ms"].as_u64() {
                Some(v) => {
                    let seg = &m["segments"][row["segment"].as_u64().unwrap() as usize];
                    let anchor = seg["anchor_wall_ms"].as_u64().unwrap();
                    assert_eq!(v, row["wall_ms"].as_u64().unwrap() - anchor, "{row}");
                    assert!(v >= seg["start_ms"].as_u64().unwrap());
                    assert!(v <= seg["end_ms"].as_u64().unwrap());
                }
                None => assert_eq!(row["recorded"], false, "{row}"),
            }
        }
        // 第 7 项：每条打码登记对应一条 masked 的 step 行
        for mk in m["masks"].as_array().unwrap() {
            let row = trace_step(
                &trace,
                mk["case"].as_u64().unwrap() as usize,
                mk["step"].as_u64().unwrap() as usize,
            );
            assert_eq!(row["masked"], true, "{row}");
        }
        // 第 6 项：关键帧文件名格式、步骤帧前缀、场景帧前缀 = scene[].video_ms
        let name_re = regex::Regex::new(
            r"^([0-9]{8,})-(c([0-9]+)-s([0-9]+)-(start|end)|scene)(-[0-9]+)?\.jpg$",
        )
        .unwrap();
        let kfiles: Vec<String> = std::fs::read_dir(f.pkg().join(KEYFRAME_DIR))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(m["keyframes"]["count"].as_u64(), Some(kfiles.len() as u64));
        assert!(kfiles.len() <= KEYFRAME_LIMIT);
        // AC4：没有关键帧落在涂黑区间（按帧号对应的时刻，两端各放宽一帧）
        let spans: Vec<(u64, u64)> = m["blackouts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                (
                    b["start_ms"].as_u64().unwrap(),
                    b["end_ms"].as_u64().unwrap(),
                )
            })
            .collect();
        let fps = m["segments"][0]["fps"].as_u64().unwrap_or(10).max(1);
        for n in &kfiles {
            let c = name_re
                .captures(n)
                .unwrap_or_else(|| panic!("关键帧文件名不合契约：{n}"));
            let prefix: u64 = c[1].parse().unwrap();
            let frame_ms = prefix * fps / 1000 * 1000 / fps;
            assert!(
                !package::frame_blacked(frame_ms, &spans, fps as u32),
                "关键帧 {n} 落在涂黑区间 {spans:?}"
            );
            if let (Some(case), Some(step), Some(tag)) = (c.get(3), c.get(4), c.get(5)) {
                let row = trace_step(
                    &trace,
                    case.as_str().parse().unwrap(),
                    step.as_str().parse().unwrap(),
                );
                let v = row["video_ms"].as_u64().unwrap();
                let want = match tag.as_str() {
                    "start" => v,
                    _ => (v + row["duration_ms"].as_u64().unwrap())
                        .min(m["segments"][0]["end_ms"].as_u64().unwrap()),
                };
                assert_eq!(prefix, want, "{n}");
            }
        }
        for sc in m["keyframes"]["scene"].as_array().unwrap() {
            let file = sc["file"].as_str().unwrap();
            let name = file.strip_prefix("keyframes/").unwrap();
            let c = name_re.captures(name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(&c[2], "scene");
            assert_eq!(
                c[1].parse::<u64>().unwrap(),
                sc["video_ms"].as_u64().unwrap(),
                "{file}"
            );
            assert!(f.pkg().join(file).is_file());
        }
        for o in m["occlusions"].as_array().unwrap() {
            if o["kind"] != "occluded" {
                assert_eq!(o["by"], serde_json::json!([]));
            }
        }
        assert_eq!(
            std::fs::read(f.pkg().join(ANALYZE_FILE)).unwrap(),
            analyze::TEMPLATE.as_bytes()
        );
        assert_md_matches_trace(f);
        for name in [TRACE_FILE, MARKDOWN_FILE, SUBTITLE_FILE, ANALYZE_FILE] {
            assert!(f.pkg().join(name).is_file(), "缺 {name}");
        }
        assert!(f.pkg().join(KEYFRAME_DIR).is_dir());
        let leftovers: Vec<String> = std::fs::read_dir(f.pkg())
            .unwrap()
            .chain(std::fs::read_dir(f.pkg().join(KEYFRAME_DIR)).unwrap())
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(
            leftovers.is_empty(),
            "残留临时文件 / 原始录像：{leftovers:?}"
        );
    }

    /// 一致性清单第 9 项：process.md / steps.vtt 与按包内 trace + manifest 重新渲染的结果逐字节相同
    fn assert_md_matches_trace(f: &Fixture) {
        let events: Vec<TraceEvent> = f
            .read(TRACE_FILE)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let m: Manifest = serde_json::from_str(&f.read(MANIFEST_FILE)).unwrap();
        assert_eq!(
            package::render_markdown(&events, &m, &[], &[]),
            f.read(MARKDOWN_FILE),
            "process.md 不是由包内 trace + manifest 渲染的"
        );
        assert_eq!(
            package::render_vtt(&events, &[], &[]),
            f.read(SUBTITLE_FILE)
        );
    }

    /// 项目根是相对路径 "."（CLI 在项目根运行）时，去路径前缀不得改写 "../"、"./" 这类相对路径；
    /// md 仍与 trace 一致（Task 10 修复轮：曾把截图列的 "../用例/01.jpg" 改成 ".用例/01.jpg"）
    #[test]
    fn relative_project_root_keeps_relative_paths_and_md_matches_trace() {
        let f = fixture_rooted(VideoMode::Always, None, Some(PathBuf::from(".")));
        record_web_a(&f.h);
        let mut results = mixed_results();
        if let Some(ev) = results[0]
            .response_snapshot
            .as_mut()
            .and_then(|r| r.evidence.as_mut())
        {
            ev.steps[1].title = "点击 链接 ../docs/a.html 与 ./b.html".into();
        }
        lock(&f.st).gaps.push(GapWall {
            start_wall_ms: T0 + 50_000,
            end_wall_ms: T0 + 51_000,
            reason: "打开 ../x/y.mp4 失败".into(),
        });
        finish(&f, &mut results, false, false);
        let md = f.read(MARKDOWN_FILE);
        assert!(md.contains("../docs/a.html 与 ./b.html"), "{md}");
        assert!(md.contains("打开 ../x/y.mp4 失败"), "{md}");
        assert!(
            f.manifest()["gaps"].to_string().contains("../x/y.mp4"),
            "{}",
            f.manifest()["gaps"]
        );
        assert_md_matches_trace(&f);
    }

    /// 项目根的绝对路径出现在步骤标题（trace 原样保留）与缺口原因（manifest 去前缀）里时，
    /// md 仍是包内 trace + manifest 的渲染结果：去前缀作用在 manifest 上，不对 md 全文再做
    #[test]
    fn absolute_root_paths_keep_md_consistent_with_trace() {
        let f = fixture(VideoMode::Always, None);
        let root = f.dir.path().display().to_string();
        record_web_a(&f.h);
        let mut results = mixed_results();
        if let Some(ev) = results[0]
            .response_snapshot
            .as_mut()
            .and_then(|r| r.evidence.as_mut())
        {
            ev.steps[0].title = format!("打开 file://{root}/page.html");
        }
        lock(&f.st).gaps.push(GapWall {
            start_wall_ms: T0 + 50_000,
            end_wall_ms: T0 + 51_000,
            reason: format!("打开 {root}/x.mp4 失败"),
        });
        finish(&f, &mut results, false, false);
        let gaps = f.manifest()["gaps"].to_string();
        assert!(gaps.contains("打开 x.mp4 失败"), "{gaps}");
        assert!(!gaps.contains(&root), "{gaps}");
        assert!(f
            .read(TRACE_FILE)
            .contains(&format!("file://{root}/page.html")));
        assert_md_matches_trace(&f);
    }

    fn css(x: f64, y: f64) -> Rect {
        Rect {
            x,
            y,
            w: 300.0,
            h: 40.0,
        }
    }

    /// 打开窗口、进入步骤、第 2 步登记 secret（css 100,200）
    fn begin_web_a_with_secret(h: &VideoHandle) {
        assert_eq!(
            h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        h.case_begin(KEY_A, T0 + 1_000);
        h.secret(KEY_A, 2, css(100.0, 200.0), T0 + 3_000, Ok(0));
    }

    fn mask_rows(f: &Fixture) -> Vec<(u64, u64, Value)> {
        f.manifest()["masks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["step"].as_u64().unwrap(),
                    m["start_ms"].as_u64().unwrap(),
                    m["rect_px"].clone(),
                )
            })
            .collect()
    }

    /// D14 ②：登记过的 secret 元素每步结束重测；位置没变不加打码，变了就从上一次看到它的时刻起
    /// 为新位置追加一条打码区域（同一步号），原有的不动
    #[cfg(unix)]
    #[test]
    fn moved_secret_element_gets_an_extra_mask_from_last_seen() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        begin_web_a_with_secret(&f.h);
        let at = |x, y| SecretPos::At(css(x, y));
        f.h.track_secrets(KEY_A, Some(Ok(vec![(0, at(100.0, 200.0))])), T0 + 3_500);
        f.h.track_secrets(KEY_A, Some(Ok(vec![(0, at(100.0, 260.0))])), T0 + 4_500);
        // 不认识的标记号（本会话没有登记过）不处理
        f.h.track_secrets(
            KEY_A,
            Some(Ok(vec![(0, at(100.0, 260.0)), (7, at(500.0, 500.0))])),
            T0 + 4_600,
        );
        f.h.case_end(KEY_A, T0 + 6_000);
        let mut results = mixed_results();
        finish(&f, &mut results, true, false);
        let m = f.manifest();
        assert_eq!(m["video"]["file"], VIDEO_FILE, "{}", m["video"]);
        let rows = mask_rows(&f);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0].0, 2);
        assert_eq!(rows[1].0, 2);
        // 几何：裁剪从内容区原点开始，css → 输出像素为 (x, y)（Retina 2 倍裁剪、缩到一半），外扩 6
        assert_eq!(
            rows[0].2,
            serde_json::json!({"x": 94, "y": 194, "w": 312, "h": 52})
        );
        assert_eq!(
            rows[1].2,
            serde_json::json!({"x": 94, "y": 254, "w": 312, "h": 52})
        );
        // 新位置从上一次看到旧位置（3500）起算，早于本次测量（4500）
        assert!(rows[1].1 < 3_500, "{rows:?}");
        assert!(rows[1].1 > rows[0].1, "{rows:?}");
        assert_invariants(&f, &[0]);
    }

    /// D14 ③：重测失败（位置无法界定）→ 视频按 mask_failed 删除，不留可能含明文的成片
    #[cfg(unix)]
    #[test]
    fn failed_secret_measurement_deletes_video_as_mask_failed() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        begin_web_a_with_secret(&f.h);
        f.h.track_secrets(KEY_A, Some(Err(anyhow!("页面脚本出错"))), T0 + 4_000);
        f.h.case_end(KEY_A, T0 + 6_000);
        let mut results = mixed_results();
        let notices = finish(&f, &mut results, true, false);
        let m = f.manifest();
        assert_eq!(
            m["video"]["removed_reason"], "mask_failed",
            "{}",
            m["video"]
        );
        assert!(m["video"]["file"].is_null());
        assert!(!f.pkg().join(VIDEO_FILE).exists());
        assert!(!f.pkg().join(RAW_FILE).exists());
        assert!(
            m["notes"].to_string().contains("页面脚本出错"),
            "{}",
            m["notes"]
        );
        assert!(
            notices.iter().any(|n| n.contains("已删除视频")),
            "{notices:?}"
        );
    }

    /// 视频按 mask_failed 删除且 notes 写明原因
    fn assert_mask_failed(f: &Fixture, notices: &[String], why: &str) {
        let m = f.manifest();
        assert_eq!(
            m["video"]["removed_reason"], "mask_failed",
            "{}",
            m["video"]
        );
        assert!(m["video"]["file"].is_null());
        assert!(!f.pkg().join(VIDEO_FILE).exists());
        assert!(!f.pkg().join(RAW_FILE).exists());
        assert!(m["notes"].to_string().contains(why), "{}", m["notes"]);
        assert!(
            notices.iter().any(|n| n.contains("已删除视频")),
            "{notices:?}"
        );
    }

    /// D14 ①③：页面驱动没能给 secret 输入框加上保护（含读回的计算样式不是 disc）→ 视同没有保护，
    /// 视频按 mask_failed 删除；对照：保护成功的同一流程保留视频
    #[cfg(unix)]
    #[test]
    fn failed_protection_deletes_video_as_mask_failed() {
        if !fake_ready() {
            return;
        }
        for ok in [true, false] {
            let f = fixture(VideoMode::Always, Some("normal"));
            assert_eq!(
                f.h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A"),
                None
            );
            f.h.case_begin(KEY_A, T0 + 1_000);
            let protected = if ok {
                Ok(0)
            } else {
                Err(anyhow!("没能让输入框按圆点显示"))
            };
            f.h.secret(KEY_A, 2, css(100.0, 200.0), T0 + 3_000, protected);
            f.h.track_secrets(
                KEY_A,
                ok.then(|| Ok(vec![(0, SecretPos::At(css(100.0, 200.0)))])),
                T0 + 3_500,
            );
            f.h.case_end(KEY_A, T0 + 6_000);
            let mut results = mixed_results();
            let notices = finish(&f, &mut results, true, false);
            if ok {
                assert_eq!(f.manifest()["video"]["file"], VIDEO_FILE);
                assert_eq!(mask_rows(&f).len(), 1);
            } else {
                assert_mask_failed(&f, &notices, "没能让输入框按圆点显示");
            }
        }
    }

    /// D14 ③：已登记的输入框找不到（不在测量结果里），或驱动没有给出测量结果 → mask_failed，不当作「已离开页面」跳过
    #[cfg(unix)]
    #[test]
    fn missing_secret_measurement_deletes_video_as_mask_failed() {
        if !fake_ready() {
            return;
        }
        type Measured = Option<Result<Vec<(usize, SecretPos)>>>;
        let cases: [(Measured, &str); 2] = [
            (
                Some(Ok(vec![(1, SecretPos::At(css(100.0, 200.0)))])),
                "找不到已登记的输入框",
            ),
            (None, "页面没有返回"),
        ];
        for (measured, why) in cases {
            let f = fixture(VideoMode::Always, Some("normal"));
            begin_web_a_with_secret(&f.h);
            f.h.track_secrets(KEY_A, measured, T0 + 4_000);
            f.h.case_end(KEY_A, T0 + 6_000);
            let mut results = mixed_results();
            let notices = finish(&f, &mut results, true, false);
            assert_mask_failed(&f, &notices, why);
        }
    }

    /// 审查 I1：标记号由页面驱动分配（不按登记顺序），fill 与 select 共用一套；select 先登记、
    /// 页面给的标记号不连续时，各自的新位置仍归到各自的步骤。已确定不再绘制（Gone）的不追加、不判失败
    #[cfg(unix)]
    #[test]
    fn select_and_fill_marks_track_their_own_steps() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        assert_eq!(
            f.h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        // 第 1 步 select（标记 5），第 2 步 fill（标记 2）
        f.h.secret(KEY_A, 1, css(100.0, 100.0), T0 + 2_000, Ok(5));
        f.h.secret(KEY_A, 2, css(100.0, 200.0), T0 + 3_000, Ok(2));
        let at = |x, y| SecretPos::At(css(x, y));
        // 两个都下移 50
        f.h.track_secrets(
            KEY_A,
            Some(Ok(vec![(2, at(100.0, 250.0)), (5, at(100.0, 150.0))])),
            T0 + 4_000,
        );
        // fill 的输入框所在文档已被替换（Gone），select 不动
        f.h.track_secrets(
            KEY_A,
            Some(Ok(vec![(2, SecretPos::Gone), (5, at(100.0, 150.0))])),
            T0 + 5_000,
        );
        f.h.case_end(KEY_A, T0 + 6_000);
        let mut results = mixed_results();
        finish(&f, &mut results, true, false);
        assert_eq!(f.manifest()["video"]["file"], VIDEO_FILE);
        let mut rows: Vec<(u64, Value)> = mask_rows(&f).into_iter().map(|r| (r.0, r.2)).collect();
        rows.sort_by_key(|r| (r.0, r.1["y"].as_u64()));
        let px = |y: u64| serde_json::json!({"x": 94, "y": y, "w": 312, "h": 52});
        // css y → 输出 y（裁剪从内容区原点开始），外扩 6
        assert_eq!(
            rows,
            vec![(1, px(94)), (1, px(144)), (2, px(194)), (2, px(244))]
        );
        assert_invariants(&f, &[0]);
    }

    /// 敏感输入框因页面跳转变为 Gone 时，对应打码区间立即收口；
    /// 后续步骤或退出阶段的窗口尺寸变化不再追溯触发 mask_failed 删片
    #[cfg(unix)]
    #[test]
    fn secret_gone_closes_mask_before_later_window_resize() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        f.st.lock().unwrap().window_moves.push(WindowMove {
            start_wall_ms: T0 + 7_000,
            end_wall_ms: T0 + 7_500,
            window_pt: PtRect {
                x: 900.0,
                y: 140.0,
                w: 358.0,
                h: 126.0,
            },
        });
        assert_eq!(
            f.h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        f.h.secret(KEY_A, 1, css(100.0, 200.0), T0 + 2_000, Ok(0));
        // 跳转到非敏感页，输入框销毁 → 立即收口打码区间到 T0 + 3_300
        f.h.track_secrets(KEY_A, Some(Ok(vec![(0, SecretPos::Gone)])), T0 + 3_000);
        // 后续在 T0 + 7_000 出现窗口尺寸抖动，距收口已有 3.7s，不应重叠删片
        f.h.case_end(KEY_A, T0 + 8_000);
        let mut results = mixed_results();
        finish(&f, &mut results, true, false);
        assert_eq!(f.manifest()["video"]["file"], VIDEO_FILE);
        assert_eq!(f.manifest()["video"]["removed_reason"], Value::Null);
    }

    /// 没有登记 secret 时重测失败不影响视频
    #[cfg(unix)]
    #[test]
    fn measurement_failure_without_secrets_is_ignored() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        assert_eq!(
            f.h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        f.h.track_secrets(KEY_A, Some(Err(anyhow!("x"))), T0 + 2_000);
        f.h.case_end(KEY_A, T0 + 6_000);
        let mut results = mixed_results();
        finish(&f, &mut results, true, false);
        assert_eq!(f.manifest()["video"]["file"], VIDEO_FILE);
    }

    /// D14 ②：采样线程测到 Chrome 窗口平移（尺寸不变）→ 与之重叠的打码区域按位移追加一份；
    /// 尺寸变了（无法换算）→ mask_failed 删除视频
    #[cfg(unix)]
    #[test]
    fn window_moves_shift_masks_or_fail() {
        if !fake_ready() {
            return;
        }
        let moved = |w: f64, dy: f64| WindowMove {
            start_wall_ms: T0 + 4_000,
            end_wall_ms: T0 + 4_500,
            window_pt: PtRect {
                x: 0.0,
                y: 25.0 + dy,
                w,
                h: 900.0,
            },
        };
        let f = fixture(VideoMode::Always, Some("normal"));
        lock(&f.st).window_moves = vec![moved(1280.0, 40.0)];
        begin_web_a_with_secret(&f.h);
        f.h.case_end(KEY_A, T0 + 6_000);
        let mut results = mixed_results();
        finish(&f, &mut results, true, false);
        assert_eq!(f.manifest()["video"]["file"], VIDEO_FILE);
        let rows = mask_rows(&f);
        assert_eq!(rows.len(), 2, "{rows:?}");
        // 窗口下移 40 点 → 输出下移 40 像素
        assert_eq!(
            rows[1].2,
            serde_json::json!({"x": 94, "y": 234, "w": 312, "h": 52})
        );
        assert_invariants(&f, &[0]);

        let f = fixture(VideoMode::Always, Some("normal"));
        lock(&f.st).window_moves = vec![moved(1000.0, 0.0)];
        begin_web_a_with_secret(&f.h);
        f.h.case_end(KEY_A, T0 + 6_000);
        let mut results = mixed_results();
        finish(&f, &mut results, true, false);
        let m = f.manifest();
        assert_eq!(
            m["video"]["removed_reason"], "mask_failed",
            "{}",
            m["video"]
        );
        assert!(!f.pkg().join(VIDEO_FILE).exists());
        assert!(m["notes"].to_string().contains("窗口"), "{}", m["notes"]);
    }

    /// 去项目根前缀只认绝对化后的根（相对根按当前目录绝对化），不改相对路径，也不误伤同名前缀的兄弟目录
    #[test]
    fn scrub_root_only_strips_the_absolute_project_root() {
        let cwd = std::env::current_dir().unwrap();
        let here = cwd.display().to_string();
        let s = format!("../a.jpg ./b {here}/c.txt {here}x/d {here}");
        assert_eq!(
            scrub_root(&s, Path::new(".")),
            format!("../a.jpg ./b c.txt {here}x/d .")
        );
        let abs = Path::new("/srv/proj");
        assert_eq!(
            scrub_root("/srv/proj/a /srv/project/b /srv/proj ../c", abs),
            "a /srv/project/b . ../c"
        );
        // 根是 "/" 时不动（否则会吃掉所有斜杠）
        assert_eq!(scrub_root("/a/b ../c", Path::new("/")), "/a/b ../c");
    }

    fn trace_step(trace: &[Value], case: usize, step: usize) -> &Value {
        trace
            .iter()
            .find(|r| r["type"] == "step" && r["case"] == case && r["step"] == step)
            .unwrap_or_else(|| panic!("trace 里没有 case {case} step {step}"))
    }

    fn evidence(r: &CaseResult) -> &UiEvidence {
        r.response_snapshot
            .as_ref()
            .unwrap()
            .evidence
            .as_ref()
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn full_package_is_written_and_consistent() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        let mut results = mixed_results();
        record_web_a(&f.h);
        let notices = finish(&f, &mut results, true, false);
        assert_invariants(&f, &[0]);
        let pkg = f.pkg();
        // 成片：打过码（假 ffmpeg 复制输入），可解析；原始录像已删
        assert!(mp4::duration_ms(&pkg.join(VIDEO_FILE)).is_ok());
        assert!(!pkg.join(RAW_FILE).exists());
        let m = f.manifest();
        assert_eq!(m["video"]["file"], VIDEO_FILE);
        assert_eq!(m["video"]["duration_ms"], 60_000);
        assert_eq!(m["segments"][0]["anchor_wall_ms"], T0);
        assert_eq!(m["segments"][0]["file"], VIDEO_FILE);
        assert_eq!(m["result"]["run_passed"], true);
        // 打码登记：第 0 个用例第 2 步，从该步开始前 300 ms 到用例结束后 300 ms
        let masks = m["masks"].as_array().unwrap();
        assert_eq!(masks.len(), 1, "{m:#}");
        assert_eq!(
            (masks[0]["case"].as_u64(), masks[0]["step"].as_u64()),
            (Some(0), Some(2))
        );
        // 两端各外扩 300 ms + 对齐误差 120 ms + 一帧 100 ms（审查 I6）
        assert_eq!(masks[0]["start_ms"], 3_000 - 300 - 120 - 100);
        assert_eq!(masks[0]["end_ms"], 6_000 + 300 + 120 + 100);
        // D14 残余风险写进 notes
        assert!(m["notes"].to_string().contains("视频里仍可能看见"), "{m:#}");
        // 遮挡：段内区间与遮挡者
        assert_eq!(m["occlusions"][0]["by"], serde_json::json!(["终端"]));

        let trace = f.trace();
        // AC7：StepRecord.video_ms 与 trace 的 video_ms 相等；同一用例内单调不减
        let ev = evidence(&results[0]);
        let mut last = 0;
        for s in &ev.steps {
            let row = trace_step(&trace, 0, s.index);
            assert_eq!(row["video_ms"].as_u64(), s.video_ms, "{row}");
            let v = s.video_ms.expect("录到的 Web 步骤有视频时间");
            assert!(v >= last);
            last = v;
            assert_eq!(row["recorded"], true);
            assert_eq!(row["estimated"], false);
        }
        assert_eq!(ev.steps[1].video_ms, Some(2_000));
        assert_eq!(trace_step(&trace, 0, 2)["masked"], true);
        // 遮挡区间 [1100, 1400] 只与第 0 步（[1000, 1500]）重叠
        assert_eq!(trace_step(&trace, 0, 0)["occluded"], true);
        assert_eq!(trace_step(&trace, 0, 1)["occluded"], false);
        // AC9：非录屏端进时间轴、不录屏；API 类带请求与响应摘要
        let case_row = |i: usize| {
            trace
                .iter()
                .find(|r| r["type"] == "case" && r["case"] == i)
                .unwrap()
                .clone()
        };
        let http = case_row(1);
        assert_eq!(
            (http["side"].as_str(), http["recorded"].as_bool()),
            (Some("http"), Some(false))
        );
        assert_eq!(http["request"]["method"], "POST");
        assert_eq!(http["response"]["status"], 200);
        assert_eq!(case_row(2)["side"], "exec");
        assert!(case_row(2)["video_ms"].is_null());
        let and = trace_step(&trace, 3, 1);
        assert_eq!(
            (and["side"].as_str(), and["recorded"].as_bool()),
            (Some("android"), Some(false))
        );
        assert_eq!(and["estimated"], true);
        assert!(f.read(MARKDOWN_FILE).contains("未录屏"));
        // 关键帧：步骤帧（假 ffmpeg 出 3 张）+ 场景帧，文件都在、引用都指向真实文件
        let kdir = pkg.join(KEYFRAME_DIR);
        let files: Vec<String> = std::fs::read_dir(&kdir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            m["keyframes"]["count"].as_u64(),
            Some(files.len() as u64),
            "{files:?}"
        );
        assert!(
            files.iter().any(|n| n.ends_with("-c0-s1-start.jpg")),
            "{files:?}"
        );
        // 假 ffmpeg 的场景帧在 0 / 500 / 1000 ms，都落在第一个用例开始前的涂黑区间里：全部丢弃（AC4）
        assert!(
            !files.iter().any(|n| n.ends_with("-scene.jpg")),
            "{files:?}"
        );
        for row in &trace {
            for k in row["keyframes"].as_array().into_iter().flatten() {
                assert!(pkg.join(k.as_str().unwrap()).is_file(), "{k}");
            }
        }
        for s in m["keyframes"]["scene"].as_array().unwrap() {
            assert!(pkg.join(s["file"].as_str().unwrap()).is_file());
        }
        // VTT 只含录到的步骤
        let vtt = f.read(SUBTITLE_FILE);
        assert!(vtt.starts_with("WEBVTT"));
        assert_eq!(vtt.matches(" --> ").count(), 3, "{vtt}");
        // 结束提示（D22）
        assert!(
            notices[0].starts_with(&format!("过程包：{RUN}/process/")),
            "{notices:?}"
        );
        assert!(notices.iter().any(|n| n.contains("遮挡")), "{notices:?}");
        // 录制器收到用例起止与敏感区域打点
        let marks = lock(&f.st).marks.clone();
        assert_eq!(marks.len(), 3, "{marks:?}");
        // 写完后不再登记为活动会话
        let parts = f.h.parts();
        assert!(!lock(&ACTIVE)
            .iter()
            .any(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(&parts))));
    }

    /// R-214a 成对断言：secret 值与只出现在 Authorization 头里的凭据，经步骤标题、请求体、响应体、命令行带进来
    #[cfg(unix)]
    #[test]
    fn secrets_never_reach_text_outputs() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        // 结束提示也是出口（审查 I4）：录制器报告的缺口原因（ffmpeg stderr）带出 secret 与凭据
        lock(&f.st).gaps.push(GapWall {
            start_wall_ms: T0 + 50_000,
            end_wall_ms: T0 + 51_000,
            reason: format!("ffmpeg stderr：-i {SECRET} Authorization: Bearer {TOKEN}"),
        });
        let mut results = mixed_results();
        record_web_a(&f.h);
        let notices = finish(&f, &mut results, true, false);
        for name in [TRACE_FILE, MARKDOWN_FILE, SUBTITLE_FILE, MANIFEST_FILE] {
            let text = f.read(name);
            assert!(!text.is_empty(), "{name}");
            assert!(!text.contains(SECRET), "{name} 含 secret 原文");
            assert!(!text.contains(TOKEN), "{name} 含凭据原文");
            assert!(
                text.contains(crate::mask::MASK),
                "{name} 没有 ****（夹具没把敏感值带到这个出口）"
            );
        }
        // trace 里四个出口确实带过敏感值
        let trace = f.trace();
        let title = trace_step(&trace, 0, 2)["title"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(title.contains("****"), "{title}");
        let http = trace
            .iter()
            .find(|r| r["type"] == "case" && r["case"] == 1)
            .unwrap();
        assert!(http["request"]["body"].as_str().unwrap().contains("****"));
        assert!(http["response"]["body"].as_str().unwrap().contains("****"));
        assert!(f.manifest()["run"]["command"]
            .as_str()
            .unwrap()
            .contains("****"));
        let all = notices.join("\n");
        assert!(!all.contains(SECRET) && !all.contains(TOKEN), "{all}");
        let gap_notice = notices
            .iter()
            .find(|n| n.contains("录屏缺口"))
            .unwrap_or_else(|| panic!("缺口提示没有带出：{notices:?}"));
        assert!(
            gap_notice.contains("-i **** Authorization: Bearer ****"),
            "{gap_notice}"
        );
    }

    /// AC10(c)：打码那一遍失败 → 两个视频文件都不存在，removed_reason = mask_failed，并给出提示
    #[cfg(unix)]
    #[test]
    fn mask_failure_deletes_every_video_file() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("mask_fail"));
        let mut results = mixed_results();
        record_web_a(&f.h);
        let notices = finish(&f, &mut results, false, false);
        assert!(!f.pkg().join(VIDEO_FILE).exists());
        assert!(!f.pkg().join(RAW_FILE).exists());
        let m = f.manifest();
        assert_eq!(m["video"]["removed_reason"], "mask_failed");
        assert!(m["video"]["file"].is_null());
        assert!(m["video"]["duration_ms"].is_null());
        assert!(m["segments"][0]["file"].is_null());
        assert_eq!(m["keyframes"]["count"], 0);
        assert!(
            notices.iter().any(|n| n.contains("打码失败")),
            "{notices:?}"
        );
        assert_invariants(&f, &[0]);
    }

    /// AC12：录制器在第 2 个 Web 用例前退出 → 缺口、之后的步骤 video_ms 为 null、结论不变
    #[cfg(unix)]
    #[test]
    fn recorder_death_becomes_a_gap_and_keeps_conclusions() {
        if !fake_ready() {
            return;
        }
        // 成片要经涂黑后处理（AC3），需要假 ffmpeg
        let f = fixture(VideoMode::Always, Some("normal"));
        let mut results = mixed_results();
        results.push(ui_result(
            "collections/web/b.json",
            Protocol::Web,
            KEY_B,
            vec![
                step(0, "open", "打开退出页", 0, 400),
                step(1, "click", "点击 退出", 1_000, 100),
            ],
            T0 + 13_000,
            2_000,
        ));
        assert_eq!(
            f.h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        f.h.case_end(KEY_A, T0 + 6_000);
        {
            // 录制进程在 A 之后退出：成片完整，覆盖到 T0 + 7000
            let mut st = lock(&f.st);
            st.alive = false;
            st.duration_ms = 7_000;
        }
        f.h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "B");
        f.h.case_begin(KEY_B, T0 + 11_000);
        f.h.case_end(KEY_B, T0 + 12_500);
        let before: Vec<bool> = results.iter().map(|r| r.passed()).collect();
        let notices = finish(&f, &mut results, true, false);
        let after: Vec<bool> = results.iter().map(|r| r.passed()).collect();
        assert_eq!(before, after, "录制缺口不改变用例结论");
        assert_invariants(&f, &[0, 4]);
        let m = f.manifest();
        let gaps = m["gaps"].as_array().unwrap();
        assert_eq!(gaps.len(), 1, "{m:#}");
        assert_eq!(
            gaps[0]["start_wall_ms"],
            T0 + 7_000,
            "成片完整：缺口从成片末尾（零点 + 时长）开始（审查 I3）"
        );
        assert_eq!(gaps[0]["segment"], 0);
        assert_eq!(gaps[0]["video_start_ms"], 7_000);
        assert!(gaps[0]["reason"].as_str().unwrap().contains("意外退出"));
        let trace = f.trace();
        for s in &evidence(&results[0]).steps {
            assert!(s.video_ms.is_some());
            assert_eq!(trace_step(&trace, 0, s.index)["recorded"], true);
        }
        for s in &evidence(&results[4]).steps {
            assert_eq!(s.video_ms, None);
            let row = trace_step(&trace, 4, s.index);
            assert!(row["video_ms"].is_null() && row["segment"].is_null());
            assert_eq!(row["recorded"], false);
            assert_eq!(row["estimated"], false, "有时钟的用例墙钟仍精确");
        }
        assert!(
            notices.iter().any(|n| n.contains("录屏缺口 1 处")),
            "{notices:?}"
        );
        // 视频本身（缺口之前的部分）仍保留
        assert_eq!(m["video"]["file"], VIDEO_FILE);
        assert!(f.read(MARKDOWN_FILE).contains("录制缺口"));
    }

    /// 录制进程意外退出且成片不完整：缺口从上次确认存活的时刻起，视频按 incomplete 删除
    #[test]
    fn recorder_death_with_incomplete_file_gaps_from_last_alive() {
        let f = fixture(VideoMode::Always, None);
        let mut results = mixed_results();
        assert_eq!(
            f.h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        {
            let mut st = lock(&f.st);
            st.alive = false;
            st.stop_err = true;
        }
        f.h.case_end(KEY_A, T0 + 6_000);
        finish(&f, &mut results, false, false);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert_eq!(m["video"]["removed_reason"], "incomplete");
        assert_eq!(m["gaps"][0]["start_wall_ms"], T0 + 1_000);
        assert!(m["gaps"][0]["reason"].as_str().unwrap().contains("不完整"));
        assert!(m["segments"].as_array().unwrap().is_empty());
    }

    /// 审查 I3：终端 Ctrl-C 让同组 ffmpeg 在用例中途先收尾（成片完整）。已录到的步骤仍有视频时间；
    /// 运行被取消时不记「意外退出」缺口，只记 notes；没取消时缺口从成片末尾开始
    #[cfg(unix)]
    #[test]
    fn early_ffmpeg_exit_with_complete_file_keeps_recorded_steps() {
        if !fake_ready() {
            return;
        }
        for cancelled in [true, false] {
            // 成片要经涂黑后处理（AC3），需要假 ffmpeg
            let f = fixture(VideoMode::Always, Some("normal"));
            let mut results = mixed_results();
            assert_eq!(
                f.h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A"),
                None
            );
            f.h.case_begin(KEY_A, T0 + 1_000);
            {
                // 第 2 步（T0 + 3000 起 300 ms）之后、用例结束之前 ffmpeg 已收尾退出
                let mut st = lock(&f.st);
                st.alive = false;
                st.duration_ms = 3_500;
            }
            f.h.case_end(KEY_A, T0 + 6_000);
            let notices = finish(&f, &mut results, false, cancelled);
            assert_invariants(&f, &[0]);
            let trace = f.trace();
            for s in &evidence(&results[0]).steps {
                assert!(s.video_ms.is_some(), "cancelled={cancelled} {s:?}");
                assert_eq!(trace_step(&trace, 0, s.index)["recorded"], true);
            }
            let m = f.manifest();
            assert_eq!(m["video"]["file"], VIDEO_FILE);
            let gaps = m["gaps"].as_array().unwrap();
            if cancelled {
                assert!(gaps.is_empty(), "{m:#}");
                assert!(m["notes"].to_string().contains("随中断收尾"), "{m:#}");
                assert!(
                    !notices.iter().any(|n| n.contains("录屏缺口")),
                    "{notices:?}"
                );
            } else {
                assert_eq!(gaps.len(), 1, "{m:#}");
                assert_eq!(gaps[0]["start_wall_ms"], T0 + 3_500);
            }
        }
    }

    /// 写方的取消时限恒为 1.5 s（CLI 中断宽限 2 s 之内）：夹具为假 ffmpeg 放宽的只是测试会话
    #[test]
    fn cancel_mask_budget_defaults_to_the_product_grace() {
        assert_eq!(CANCEL_MASK_TIMEOUT, std::time::Duration::from_millis(1_500));
        let dir = tempfile::tempdir().unwrap();
        let h = VideoHandle::with_recorder(
            VideoMode::Always,
            VideoConfig::default(),
            ArtifactsDir {
                root: dir.path().to_path_buf(),
                dir: dir.path().join(RUN),
            },
            Box::new(FakeRecorder {
                st: Arc::new(Mutex::new(FakeState::default())),
                raw: dir.path().join(RAW_FILE),
                occlusions: vec![],
            }),
            None,
            display,
            vec![],
        );
        assert_eq!(h.inner().cancel_mask_timeout, CANCEL_MASK_TIMEOUT);
    }

    /// 审查 Minor 13：被取消时打码超过时限（1.5 s）→ 删除视频、记 interrupted、打码子进程已回收，提示按实际时长写「1.5 秒」
    #[cfg(unix)]
    #[test]
    fn cancelled_mask_timeout_deletes_video_and_reaps_child() {
        if !fake_ready() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let f = fixture(VideoMode::Always, None);
        // 慢打码的假 ffmpeg：记下自己的 pid 后 exec sleep（被杀的就是这个 pid，没有孙进程）
        let bin = f.dir.path().join("slow-ffmpeg");
        let pid_file = f.dir.path().join("mask.pid");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/bash\necho $$ > '{}'\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        f.h.inner().tools = Some((bin.clone(), Encoder::X264));
        // 这条测试验证时限本身：用写方的真实值（夹具缺省放宽到 30 s）
        f.h.inner().cancel_mask_timeout = CANCEL_MASK_TIMEOUT;
        let mut results = mixed_results();
        record_web_a(&f.h);
        let t = std::time::Instant::now();
        let notices = finish(&f, &mut results, false, true);
        let took = t.elapsed();
        assert!(
            took >= CANCEL_MASK_TIMEOUT
                && took < CANCEL_MASK_TIMEOUT + std::time::Duration::from_secs(2),
            "打码按取消时限结束：{took:?}"
        );
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert_eq!(m["video"]["removed_reason"], "interrupted");
        assert!(m["video"]["file"].is_null() && m["video"]["duration_ms"].is_null());
        assert!(!f.pkg().join(VIDEO_FILE).exists() && !f.pkg().join(RAW_FILE).exists());
        match std::fs::read_to_string(&pid_file) {
            Ok(text) => {
                let pid: i32 = text.trim().parse().unwrap();
                // SAFETY: 信号 0 只探测进程是否存在（僵尸仍返回 0，所以 ESRCH 证明已回收）
                let r = unsafe { libc::kill(pid, 0) };
                let err = std::io::Error::last_os_error().raw_os_error();
                assert!(
                    r == -1 && err == Some(libc::ESRCH),
                    "打码子进程 {pid} 未回收"
                );
            }
            // 主机负载高时，假 ffmpeg 还没执行到第一行就被时限杀掉：没有 pid 文件，
            // 改为按唯一的脚本路径确认没有残留进程
            Err(_) => {
                let out = std::process::Command::new("pgrep")
                    .args(["-f", &bin.to_string_lossy()])
                    .output()
                    .unwrap();
                assert!(
                    out.stdout.is_empty(),
                    "打码子进程残留：{}",
                    String::from_utf8_lossy(&out.stdout)
                );
            }
        }
        assert!(
            notices
                .iter()
                .any(|n| n.contains("来不及打码") && n.contains("超过 1.5 秒")),
            "{notices:?}"
        );
    }

    /// 写一个 bash 假 ffmpeg（`body` 是脚本正文）
    #[cfg(unix)]
    fn script_ffmpeg(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join(name);
        std::fs::write(&bin, format!("#!/bin/bash\n{body}")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    /// 打码模式（参数含 drawbox）：把 -i 的输入复制到最后一个参数
    #[cfg(unix)]
    const MASK_COPY: &str = r#"args=("$@"); last="${args[$((${#args[@]}-1))]}"
case " $* " in *drawbox*)
  prev=""; for a in "$@"; do [ "$prev" = "-i" ] && inp="$a"; prev="$a"; done
  cp "$inp" "$last"; exit $? ;;
esac
"#;

    #[cfg(unix)]
    fn pid_gone(pid: i32) -> bool {
        // SAFETY: 信号 0 只探测进程是否存在（僵尸仍返回 0，所以 ESRCH 证明已回收）
        let r = unsafe { libc::kill(pid, 0) };
        r == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    const SIGTERM_POST_ENV: &str = "CODEBABY_TEST_SIGTERM_POST_DIR";

    /// 子进程入口（只在父测试设了环境变量时运行）：登记打码区域后写包，打码用的假 ffmpeg 很慢；
    /// 打码进行中对本进程发 SIGTERM，中断回调与 CLI 相同：shutdown_active() 后 exit
    #[cfg(unix)]
    #[test]
    fn sigterm_during_post_processing_child() {
        let Ok(dir) = std::env::var(SIGTERM_POST_ENV) else {
            return;
        };
        let root = PathBuf::from(dir);
        let pid_file = root.join("post.pid");
        let bin = script_ffmpeg(
            &root,
            "slow-ffmpeg",
            &format!("echo $$ > '{}'\nexec sleep 30\n", pid_file.display()),
        );
        let artifacts = ArtifactsDir {
            root: root.clone(),
            dir: root.join(RUN),
        };
        let st = Arc::new(Mutex::new(FakeState {
            duration_ms: 60_000,
            error_ms: Some(120),
            ..Default::default()
        }));
        let h = VideoHandle::with_recorder(
            VideoMode::Always,
            VideoConfig::default(),
            artifacts.clone(),
            Box::new(FakeRecorder {
                st,
                raw: artifacts.dir.join(PACKAGE_DIR).join(RAW_FILE),
                occlusions: vec![],
            }),
            Some((bin, Encoder::X264)),
            display,
            vec![],
        );
        record_web_a(&h);
        crate::interrupt::install(|code| {
            shutdown_active();
            std::process::exit(i32::from(code));
        });
        std::thread::spawn(move || {
            while !pid_file.exists() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            // SAFETY: 向本进程发 SIGTERM（模拟外部单独 kill codebaby）
            unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        });
        let mut results = mixed_results();
        h.stop_and_annotate(&mut results);
        h.write_package(&report_of(&results), &results, false, false);
        std::thread::sleep(std::time::Duration::from_secs(10));
        panic!("SIGTERM 之后进程应已退出");
    }

    /// 审查 Minor 11：后处理（打码）进行中 codebaby 被外部 SIGTERM：退出 143，不残留后处理 ffmpeg，
    /// 登记过打码区域的原始录像已删除
    #[cfg(unix)]
    #[test]
    fn sigterm_during_post_processing_leaves_no_ffmpeg_behind() {
        if !fake_ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "video::session::tests::sigterm_during_post_processing_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SIGTERM_POST_ENV, dir.path())
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(143),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let pid: i32 = std::fs::read_to_string(dir.path().join("post.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let t = std::time::Instant::now();
        while !pid_gone(pid) {
            if t.elapsed() > std::time::Duration::from_secs(3) {
                // 不留下测试自己造成的孤儿
                // SAFETY: 向残留的假 ffmpeg 发 SIGKILL
                unsafe { libc::kill(pid, libc::SIGKILL) };
                panic!("后处理 ffmpeg {pid} 在 codebaby 退出后仍在运行");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let pkg = dir.path().join(RUN).join(PACKAGE_DIR);
        assert!(!pkg.join(RAW_FILE).exists(), "未打码的原始录像必须已删除");
    }

    /// 审查 M3（D15 顺序）：缺口原因与 notes 先打码、再去项目根路径前缀。
    /// secret 横跨项目根的末级目录与其后的路径时，先去前缀会把它切开、留下后半截原文
    #[test]
    fn gap_reasons_and_notes_are_redacted_before_path_scrub() {
        let f = fixture(VideoMode::Always, None);
        let root = f.dir.path().display().to_string();
        let last = f
            .dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let tail = "leak-suffix-0123";
        f.h.inner().secret_values.push(format!("{last}/{tail}"));
        let reason = format!("打开 {root}/{tail}/x 失败");
        lock(&f.st).gaps.push(GapWall {
            start_wall_ms: T0 + 50_000,
            end_wall_ms: T0 + 51_000,
            reason: reason.clone(),
        });
        assert_eq!(
            f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        // 录制中窗口摆放失败 → 记一条 notes（原因同样带路径与 secret）
        assert_eq!(f.h.window_failed(&reason), None);
        f.h.case_end(KEY_A, T0 + 6_000);
        let mut results = mixed_results();
        let notices = finish(&f, &mut results, false, false);
        let m = f.manifest();
        let outputs = [
            ("manifest.gaps", m["gaps"].to_string()),
            ("manifest.notes", m["notes"].to_string()),
            ("process.md", f.read(MARKDOWN_FILE)),
            ("notices", notices.join("\n")),
        ];
        for (what, text) in outputs {
            assert!(
                !text.contains(tail),
                "{what} 留下了 secret 的后半截：{text}"
            );
            assert!(text.contains("****"), "{what} 没有打码标记：{text}");
        }
    }

    /// 审查 M4：打好码之后、写 manifest 之前中断收尾到来：已打码的 process.mp4 不能被删，manifest 与磁盘一致
    #[cfg(unix)]
    #[test]
    fn interrupt_after_masking_keeps_masked_video() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        record_web_a(&f.h);
        let parts = f.h.parts();
        f.h.inner().race = Some((Race::AfterVideo, Box::new(move || parts.shutdown())));
        let mut results = mixed_results();
        finish(&f, &mut results, false, true);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert_eq!(m["video"]["file"], VIDEO_FILE, "{m:#}");
        assert!(mp4::duration_ms(&f.pkg().join(VIDEO_FILE)).is_ok());
    }

    /// 打码之前中断收尾到来（删掉原始录像）：没有成片，原因 interrupted，manifest 不登记不存在的文件
    #[cfg(unix)]
    #[test]
    fn interrupt_before_masking_leaves_no_video_and_says_interrupted() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        record_web_a(&f.h);
        let parts = f.h.parts();
        f.h.inner().race = Some((Race::BeforeMask, Box::new(move || parts.shutdown())));
        let mut results = mixed_results();
        finish(&f, &mut results, false, true);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert_eq!(m["video"]["removed_reason"], "interrupted");
        assert!(!f.pkg().join(VIDEO_FILE).exists() && !f.pkg().join(RAW_FILE).exists());
    }

    /// 审查 M5：成片在写包期间消失（中断收尾删了它）：manifest 按磁盘实际登记为没有成片
    #[cfg(unix)]
    #[test]
    fn video_vanishing_during_packaging_is_not_listed() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        assert_eq!(
            f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        f.h.case_end(KEY_A, T0 + 6_000);
        let video = f.pkg().join(VIDEO_FILE);
        f.h.inner().race = Some((
            Race::AfterVideo,
            Box::new(move || {
                let _ = std::fs::remove_file(&video);
            }),
        ));
        let mut results = mixed_results();
        let notices = finish(&f, &mut results, false, false);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert!(m["video"]["file"].is_null(), "{m:#}");
        assert_eq!(m["video"]["removed_reason"], "incomplete");
        assert!(m["segments"][0]["file"].is_null());
        assert!(m["notes"].to_string().contains("写包期间被删除"));
        assert!(notices[0].contains("没有视频"), "{notices:?}");
    }

    /// 审查 M2：关键帧抽取失败的原因（ffmpeg stderr 带绝对路径）写进 skipped_reason 前去掉项目根前缀
    #[cfg(unix)]
    #[test]
    fn keyframe_failure_reason_has_no_absolute_path() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, None);
        // 打码 / 涂黑那一遍照常复制（成片要先存在），抽帧那两遍失败
        let bin = script_ffmpeg(
            f.dir.path(),
            "broken-frames-ffmpeg",
            &format!(
                r#"{MASK_COPY}prev=""; for a in "$@"; do [ "$prev" = "-i" ] && inp="$a"; prev="$a"; done
echo "Error opening input file $inp: Invalid data" >&2
exit 1
"#
            ),
        );
        f.h.inner().tools = Some((bin, Encoder::X264));
        assert_eq!(
            f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        f.h.case_end(KEY_A, T0 + 6_000);
        let mut results = mixed_results();
        finish(&f, &mut results, false, false);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        let reason = m["keyframes"]["skipped_reason"]
            .as_str()
            .unwrap()
            .to_string();
        let root = f.dir.path().display().to_string();
        assert!(reason.contains("关键帧抽取失败"), "{reason}");
        assert!(
            reason.contains(&format!("{RUN}/process/process.mp4")),
            "原因仍应可读：{reason}"
        );
        assert!(!reason.contains(&root), "{reason}");
        assert!(!m["notes"].to_string().contains(&root));
        assert!(!f.read(MARKDOWN_FILE).contains(&root));
    }

    /// 审查 M10：场景帧恰好等于上限不算截断；超过上限才截断，且只保留上限内的帧
    #[cfg(unix)]
    #[test]
    fn scene_frames_truncated_only_beyond_limit() {
        if !fake_ready() {
            return;
        }
        for (made, truncated) in [(SCENE_FRAME_LIMIT, false), (SCENE_FRAME_LIMIT + 50, true)] {
            let f = fixture(VideoMode::Always, None);
            // 抽帧：写 min(-frames:v, made) 帧（步骤帧那一遍没有 -frames:v，写 0 帧）
            let body = format!(
                r#"{MASK_COPY}args=("$@"); last="${{args[$((${{#args[@]}}-1))]}}"
max=0; prev=""; for a in "$@"; do [ "$prev" = "-frames:v" ] && max="$a"; prev="$a"; done
n=$max; [ $n -gt {made} ] && n={made}
i=0; while [ $i -lt $n ]; do f=$(printf "$last" $((i + 1))); : > "$f"; echo "[Parsed_showinfo_2 @ 0x1] n: $i pts: $i pts_time:$((i + 100)) duration: 1" >&2; i=$((i + 1)); done
exit 0
"#
            );
            let bin = script_ffmpeg(f.dir.path(), "frames-ffmpeg", &body);
            f.h.inner().tools = Some((bin, Encoder::X264));
            assert_eq!(
                f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
                None
            );
            f.h.case_begin(KEY_A, T0 + 1_000);
            f.h.case_end(KEY_A, T0 + 6_000);
            let mut results = mixed_results();
            finish(&f, &mut results, false, false);
            assert_invariants(&f, &[0]);
            let m = f.manifest();
            assert_eq!(m["keyframes"]["truncated"], truncated, "made={made}");
            assert_eq!(m["keyframes"]["count"], SCENE_FRAME_LIMIT, "made={made}");
            assert_eq!(
                m["keyframes"]["scene"].as_array().unwrap().len(),
                SCENE_FRAME_LIMIT
            );
        }
    }

    /// 审查 M12：verify 把项目上下文里的 secret 交给录屏会话（打码生效）；上下文读不到时报错，
    /// 不以空 secret 清单继续
    #[test]
    fn verify_hands_project_secrets_to_the_video_session() {
        const VERIFY_SECRET: &str = "verify-secret-value-0123";
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("codebaby.json"),
            serde_json::json!({
                "vars": {"pw": {"value": VERIFY_SECRET, "secret": true}},
                "video": {"mode": "always"}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("collections")).unwrap();
        std::fs::write(
            root.join("collections/a.json"),
            r#"{"name":"脚本","exec":{"run":"true"}}"#,
        )
        .unwrap();
        let seen: std::rc::Rc<std::cell::RefCell<Vec<Vec<String>>>> = Default::default();
        let log = seen.clone();
        PREPARE_OVERRIDE.with(|o| {
            *o.borrow_mut() = Some(std::rc::Rc::new(
                move |mode: VideoMode, artifacts: Option<&ArtifactsDir>, sv: &[String]| {
                    log.borrow_mut().push(sv.to_vec());
                    let artifacts = artifacts.cloned().unwrap();
                    let h = VideoHandle::with_recorder(
                        mode,
                        VideoConfig::default(),
                        artifacts.clone(),
                        Box::new(FakeRecorder {
                            st: Default::default(),
                            raw: artifacts.dir.join(PACKAGE_DIR).join(RAW_FILE),
                            occlusions: vec![],
                        }),
                        None,
                        display,
                        sv.to_vec(),
                    );
                    // 只有会话自己的 secret 清单才会打到的出口：缺口原因
                    h.web_case_unopened(&format!("浏览器参数含 {VERIFY_SECRET}"));
                    h
                },
            ));
        });
        let spec = |root: &Path| crate::verify::VerifySpec {
            root: root.to_path_buf(),
            env: None,
            selection: Default::default(),
            output: None,
            send_mode: false,
            source: "cli".into(),
            record_history: true,
            cancel: None,
            video: None,
            headed: false,
        };
        let out = crate::verify::run(&spec(root), None, |_| {});
        let out = out.unwrap_or_else(|e| panic!("{e:#}"));
        let id = out.report.meta.as_ref().unwrap().id.clone();
        assert_eq!(seen.borrow().len(), 1, "外层只建一个会话");
        assert!(seen.borrow()[0].contains(&VERIFY_SECRET.to_string()));
        let pkg = crate::history::runs_dir(root).join(&id).join(PACKAGE_DIR);
        let manifest = std::fs::read_to_string(pkg.join(MANIFEST_FILE)).unwrap();
        assert!(!manifest.contains(VERIFY_SECRET), "{manifest}");
        assert!(manifest.contains("浏览器参数含 ****"), "{manifest}");
        let md = std::fs::read_to_string(pkg.join(MARKDOWN_FILE)).unwrap();
        assert!(!md.contains(VERIFY_SECRET) && md.contains("****"));
        let all = out.notices.join("\n");
        assert!(
            !all.contains(VERIFY_SECRET) && all.contains("浏览器参数含 ****"),
            "{all}"
        );

        // 环境文件坏了：上下文读不到 → verify 报错，不以空 secret 清单建会话
        std::fs::create_dir_all(root.join("envs")).unwrap();
        std::fs::write(root.join("envs/dev.json"), "{ 坏的 json").unwrap();
        seen.borrow_mut().clear();
        let r = crate::verify::run(&spec(root), None, |_| {});
        PREPARE_OVERRIDE.with(|o| *o.borrow_mut() = None);
        assert!(r.is_err(), "上下文读不到必须报错");
        assert!(seen.borrow().is_empty(), "不得以空 secret 清单建会话");
    }

    /// 审查 I6：对齐误差未知（first_progress）时按 1000 ms 计入打码时间窗
    #[cfg(unix)]
    #[test]
    fn mask_window_uses_conservative_pad_when_alignment_error_unknown() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        lock(&f.st).error_ms = None;
        let mut results = mixed_results();
        record_web_a(&f.h);
        finish(&f, &mut results, false, false);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert_eq!(m["masks"][0]["start_ms"], 3_000 - 300 - 1_000 - 100);
        assert_eq!(m["masks"][0]["end_ms"], 6_000 + 300 + 1_000 + 100);
        assert_eq!(
            mask_pad_ms(
                &SegmentAlignment {
                    method: AlignmentMethod::StopMinusDuration,
                    error_ms: Some(40)
                },
                25
            ),
            80
        );
    }

    /// 审查 Minor 6：后来用例的内容区原点不同（如出现信息栏）→ 记 notes，打码按该用例的原点换算
    #[test]
    fn secret_rect_uses_current_case_content_origin() {
        let f = fixture(VideoMode::Always, None);
        let rect = Rect {
            x: 100.0,
            y: 200.0,
            w: 300.0,
            h: 40.0,
        };
        assert_eq!(
            f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        f.h.secret(KEY_A, 1, rect, T0 + 1_500, Ok(0));
        f.h.case_end(KEY_A, T0 + 2_000);
        let mut shifted = fit();
        shifted.content_origin.1 += 40.0;
        assert_eq!(
            f.h.window_ready(1, &shifted, (1280, 800), (1280, 800), "B"),
            None
        );
        f.h.case_begin(KEY_B, T0 + 3_000);
        f.h.secret(KEY_B, 1, rect, T0 + 3_500, Ok(0));
        f.h.case_end(KEY_B, T0 + 4_000);
        let (a, b) = {
            let s = f.h.inner();
            (s.masks[0].rect_px, s.masks[1].rect_px)
        };
        // 40 点 × 缩放 2 × 输出/裁剪 0.5 = 40 像素
        assert_eq!(b.y, a.y + 40, "{a:?} {b:?}");
        assert_eq!((a.x, a.w, a.h), (b.x, b.w, b.h));
        let mut results = vec![];
        finish(&f, &mut results, false, false);
        assert!(f.manifest()["notes"].to_string().contains("内容区原点"));
    }

    /// 审查 Minor 7：Web 用例在开页之前失败也算 Web 用例：原因是 not_started（见缺口），不是 no_web_cases
    #[test]
    fn web_case_failing_before_open_is_not_started() {
        let f = fixture(VideoMode::Always, None);
        f.h.web_case_unopened("浏览器没能启动：找不到 Chrome");
        let mut results = vec![];
        finish(&f, &mut results, false, false);
        assert_invariants(&f, &[]);
        let m = f.manifest();
        assert_eq!(m["video"]["removed_reason"], "not_started");
        assert!(m["gaps"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("找不到 Chrome"));
        assert!(m["gaps"][0]["segment"].is_null());
    }

    /// ffmpeg 没能启动：不是失败，只是缺口（没有段）与提示
    #[test]
    fn start_failure_is_recorded_as_a_gap_without_segment() {
        let f = fixture(VideoMode::Always, None);
        lock(&f.st).start_err = Some("ffmpeg 10 秒内没有出第一帧：stderr 末尾".into());
        let mut results = mixed_results();
        let msg =
            f.h.window_ready(4242, &fit(), (1280, 800), (1280, 800), "A");
        assert!(
            msg.as_deref().is_some_and(|m| m.contains("录屏没能开始")),
            "{msg:?}"
        );
        assert_eq!(f.h.idle_bounds(), None);
        f.h.case_begin(KEY_A, T0 + 1_000);
        f.h.secret(KEY_A, 2, Rect::default(), T0 + 3_000, Ok(0));
        f.h.case_end(KEY_A, T0 + 6_000);
        let notices = finish(&f, &mut results, true, false);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert_eq!(m["video"]["removed_reason"], "not_started");
        assert!(m["video"]["duration_ms"].is_null());
        assert!(m["segments"].as_array().unwrap().is_empty());
        assert!(m["gaps"][0]["segment"].is_null());
        assert!(
            m["masks"].as_array().unwrap().is_empty(),
            "没在录就不登记打码"
        );
        for s in &evidence(&results[0]).steps {
            assert_eq!(s.video_ms, None);
        }
        // 运行中已提示过一次（返回值），结束提示只以缺口说明原因，不重复（审查 Minor 1）
        assert!(
            !notices.iter().any(|n| n.contains("本次运行不再录屏")),
            "{notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|n| n.contains("录屏缺口 1 处") && n.contains("没有出第一帧")),
            "{notices:?}"
        );
        assert!(!lock(&f.st).stopped, "没开始的录制器不需要停");
    }

    /// AC13：mode=failed 三种结论
    #[cfg(unix)]
    #[test]
    fn failed_mode_keeps_video_only_for_failed_or_cancelled_runs() {
        if !fake_ready() {
            return;
        }
        let run = |run_passed: bool, cancelled: bool| {
            let f = fixture(VideoMode::Failed, Some("normal"));
            let mut results = mixed_results();
            assert_eq!(
                f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
                None
            );
            f.h.case_begin(KEY_A, T0 + 1_000);
            f.h.case_end(KEY_A, T0 + 6_000);
            finish(&f, &mut results, run_passed, cancelled);
            assert_invariants(&f, &[0]);
            f
        };
        // 全部通过：删视频、不抽关键帧，其余文件保留
        let f = run(true, false);
        let m = f.manifest();
        assert_eq!(m["video"]["removed_reason"], "all_passed");
        assert!(m["video"]["file"].is_null());
        assert!(m["video"]["duration_ms"].is_null());
        assert!(!f.pkg().join(VIDEO_FILE).exists() && !f.pkg().join(RAW_FILE).exists());
        assert_eq!(m["keyframes"]["count"], 0);
        assert!(m["keyframes"]["skipped_reason"].is_string());
        assert_eq!(
            std::fs::read_dir(f.pkg().join(KEYFRAME_DIR))
                .unwrap()
                .count(),
            0
        );
        // 有失败：视频保留、抽关键帧
        let f = run(false, false);
        let m = f.manifest();
        assert_eq!(m["video"]["file"], VIDEO_FILE);
        assert!(m["keyframes"]["count"].as_u64().unwrap() > 0);
        // 被取消：视频保留，不抽关键帧
        let f = run(false, true);
        let m = f.manifest();
        assert_eq!(m["video"]["file"], VIDEO_FILE);
        assert!(f.pkg().join(VIDEO_FILE).is_file());
        assert_eq!(m["keyframes"]["count"], 0);
        assert!(m["keyframes"]["skipped_reason"]
            .as_str()
            .unwrap()
            .contains("取消"));
    }

    #[test]
    fn run_without_web_cases_never_starts_recorder() {
        let f = fixture(VideoMode::Always, None);
        let mut results: Vec<CaseResult> = mixed_results().into_iter().skip(1).collect();
        let notices = finish(&f, &mut results, true, false);
        assert!(!lock(&f.st).started);
        assert_invariants(&f, &[]);
        let m = f.manifest();
        assert_eq!(m["video"]["removed_reason"], "no_web_cases");
        assert!(m["video"]["duration_ms"].is_null());
        assert!(m["segments"].as_array().unwrap().is_empty());
        assert!(!f.pkg().join(VIDEO_FILE).exists());
        assert!(notices[0].contains("没有 Web 用例"), "{notices:?}");
    }

    /// 用例视口与项目视口不同、后来的窗口与录制区域不同、窗口被屏幕限制：只记 notes
    #[test]
    fn window_mismatches_are_noted() {
        let f = fixture(VideoMode::Always, None);
        let mut clamped = fit();
        clamped.clamped = true;
        assert_eq!(
            f.h.window_ready(1, &clamped, (1280, 800), (800, 600), "A"),
            None
        );
        assert_eq!(f.h.idle_bounds(), Some(fit().window));
        let mut moved = fit();
        moved.window.left = 40;
        assert_eq!(
            f.h.window_ready(1, &moved, (1280, 800), (1280, 800), "B"),
            None
        );
        let mut results = vec![];
        finish(&f, &mut results, false, false);
        let notes = f.manifest()["notes"].to_string();
        assert!(notes.contains("「A」的视口 800×600"), "{notes}");
        assert!(notes.contains("被屏幕限制"), "{notes}");
        assert!(
            notes.contains("「B」的窗口（40,25 1280×900）与录制区域不同"),
            "{notes}"
        );
    }

    /// 隐私（最终修复轮）：录制裁剪区域是页面内容区，不含标签栏和地址栏——裁剪顶边 = 内容区原点，
    /// 在窗口顶边之下；尺寸 = 视口。打码换算以内容区为原点
    #[test]
    fn crop_is_content_area_below_window_top() {
        let d = display().unwrap();
        let s = screen::scale_of(&d);
        let f = fit();
        let (g, note) = geometry_for(
            window_pt_of(&f.window),
            f.content_origin,
            f.content_size,
            d,
            1280,
        )
        .unwrap();
        assert_eq!(note, None);
        assert_eq!(g.crop_px.x as f64, f.content_origin.0 * s);
        assert_eq!(g.crop_px.y as f64, f.content_origin.1 * s, "{g:?}");
        assert!(
            g.crop_px.y as f64 > f.window.top as f64 * s,
            "裁剪顶边必须在窗口顶边之下：{g:?}"
        );
        assert_eq!((g.crop_px.w, g.crop_px.h), (2560, 1600), "{g:?}");
        assert_eq!(g.out, (1280, 800));
        // 内容区左上角的元素落在成片左上角（外扩 MASK_PAD_PX 后裁到画面内）
        let r = screen::viewport_rect_to_output(
            &Rect {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 20.0,
            },
            &g,
            0,
        )
        .unwrap();
        assert_eq!(
            r,
            PxRect {
                x: 0,
                y: 0,
                w: 100,
                h: 20
            }
        );
    }

    #[test]
    fn geometry_detects_partial_crop() {
        let d = display().unwrap();
        let window = PtRect {
            x: 0.0,
            y: 25.0,
            w: 1280.0,
            h: 900.0,
        };
        let size = (1280.0, 800.0);
        let (g, note) = geometry_for(window, (0.0, 125.0), size, d, 1280).unwrap();
        assert_eq!(note, None);
        // 裁剪的是内容区（原点 125 点 × 2 = 250 px），不是窗口外框（25 点）
        assert_eq!(
            g.crop_px,
            PxRect {
                x: 0,
                y: 250,
                w: 2560,
                h: 1600
            }
        );
        assert_eq!(g.out, screen::output_size(g.crop_px, 1280));
        assert_eq!(g.window_pt, window, "外框照记，用来检测窗口移动");
        // 内容区有一部分在屏幕外：只裁屏幕内部分，并给出说明
        let (g, note) = geometry_for(
            PtRect {
                x: 1000.0,
                ..window
            },
            (1000.0, 125.0),
            size,
            d,
            1280,
        )
        .unwrap();
        assert!(note.unwrap().contains("有一部分在主显示器"));
        assert_eq!(g.crop_px.w, 1024);
        // 窗口在屏幕内、内容区高出屏幕底边：按内容区判定
        let (_, note) = geometry_for(window, (0.0, 300.0), size, d, 1280).unwrap();
        assert!(note.unwrap().contains("页面内容区"));
        assert!(geometry_for(window, (2000.0, 125.0), size, d, 1280).is_err());
    }

    /// AC14（会话侧）：中断收尾时删除未经后处理的原始录像（登记过打码区域，或只有涂黑区间，AC3）
    #[test]
    fn shutdown_deletes_unmasked_recording_when_masks_registered() {
        let f = fixture(VideoMode::Always, None);
        assert_eq!(
            f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        f.h.secret(
            KEY_A,
            2,
            Rect {
                x: 10.0,
                y: 10.0,
                w: 100.0,
                h: 20.0,
            },
            T0 + 2_000,
            Ok(0),
        );
        let parts = f.h.parts();
        assert!(lock(&ACTIVE)
            .iter()
            .any(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(&parts))));
        parts.shutdown();
        assert!(lock(&f.st).stopped, "录制器已按停止顺序收尾");
        assert!(
            !f.pkg().join(RAW_FILE).exists(),
            "来不及打码的原始录像必须删除"
        );
        assert!(!f.pkg().join(VIDEO_FILE).exists());
        assert!(
            !f.pkg().join(MANIFEST_FILE).exists(),
            "中断收尾不写其他文件"
        );
        parts.shutdown(); // 幂等

        let f = fixture(VideoMode::Always, None);
        assert_eq!(
            f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.parts().shutdown();
        assert!(!f.pkg().join(RAW_FILE).exists());
        assert!(
            !f.pkg().join(VIDEO_FILE).exists(),
            "没有打码区域也要删：开头总在用例之外，成片必须经涂黑后处理（AC3）"
        );
        // 之后主线程再收尾：录制器已停，不再重复停止，接着用中断收尾停下的那一段写包；
        // manifest 与磁盘一致——没有成片，按 interrupted 登记（审查 Minor 5）
        let mut results = vec![];
        finish(&f, &mut results, false, true);
        assert_invariants(&f, &[]);
        let m = f.manifest();
        assert!(m["video"]["file"].is_null(), "{m:#}");
        assert_eq!(m["video"]["removed_reason"], "interrupted", "{m:#}");
        assert!(m["segments"][0]["file"].is_null());
    }

    /// 审查复审 N4：保护没生效（或登记后重测失败）时，即使输入框不在录制画面内、没有登记任何黑框，
    /// 也要置待删除：中断收尾删掉未打码的原始录像、二次信号路径也会删；正常写包按 mask_failed 删除
    #[test]
    fn protection_failure_without_masks_still_deletes_unmasked_recording() {
        let off = Rect {
            x: 5_000.0,
            y: 5_000.0,
            w: 100.0,
            h: 20.0,
        };
        for protect_fails in [true, false] {
            for interrupt in [true, false] {
                let f = fixture(VideoMode::Always, None);
                assert_eq!(
                    f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
                    None
                );
                f.h.case_begin(KEY_A, T0 + 1_000);
                if protect_fails {
                    f.h.secret(
                        KEY_A,
                        2,
                        off,
                        T0 + 2_000,
                        Err(anyhow!("没能让输入框按圆点显示")),
                    );
                } else {
                    f.h.secret(KEY_A, 2, off, T0 + 2_000, Ok(0));
                    f.h.track_secrets(KEY_A, Some(Err(anyhow!("页面脚本出错"))), T0 + 2_500);
                }
                assert!(f.h.inner().masks.is_empty(), "输入框在画面外：没有登记黑框");
                let parts = f.h.parts();
                assert!(
                    parts.needs_post.load(Ordering::SeqCst),
                    "保护 / 位置无法确认：原始录像不能原样保留"
                );
                if interrupt {
                    parts.shutdown();
                    assert!(!f.pkg().join(RAW_FILE).exists(), "{protect_fails}");
                    assert!(!f.pkg().join(VIDEO_FILE).exists(), "{protect_fails}");
                } else {
                    f.h.case_end(KEY_A, T0 + 6_000);
                    let mut results = mixed_results();
                    finish(&f, &mut results, true, false);
                    let m = f.manifest();
                    assert_eq!(
                        m["video"]["removed_reason"], "mask_failed",
                        "{}",
                        m["video"]
                    );
                    assert!(!f.pkg().join(RAW_FILE).exists());
                    assert!(!f.pkg().join(VIDEO_FILE).exists());
                }
            }
        }
        // 对照：保护成功、没有黑框也没有失败 → 正常写包经后处理保留成片（不误删）
        #[cfg(unix)]
        if fake_ready() {
            let f = fixture(VideoMode::Always, Some("normal"));
            assert_eq!(
                f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
                None
            );
            f.h.case_begin(KEY_A, T0 + 1_000);
            f.h.secret(KEY_A, 2, off, T0 + 2_000, Ok(0));
            f.h.case_end(KEY_A, T0 + 6_000);
            let mut results = mixed_results();
            finish(&f, &mut results, true, false);
            assert!(mp4::duration_ms(&f.pkg().join(VIDEO_FILE)).is_ok());
            assert_eq!(f.manifest()["video"]["file"], VIDEO_FILE);
        }
    }

    /// AC3：没有打码区域、只有涂黑区间（开头、结尾总在用例之外）时，原始录像同样必须经后处理才成为成片：
    /// 后处理失败 → 删视频（mask_failed），不改名保留；对照：后处理成功 → 保留成片，manifest 登记涂黑区间
    #[cfg(unix)]
    #[test]
    fn blackouts_alone_require_post_processing() {
        if !fake_ready() {
            return;
        }
        for mode in ["mask_fail", "normal"] {
            let f = fixture(VideoMode::Always, Some(mode));
            assert_eq!(
                f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
                None
            );
            let parts = f.h.parts();
            assert!(
                parts.needs_post.load(Ordering::SeqCst),
                "录制一开始就需要后处理：第一个用例开始前的画面在用例之外"
            );
            f.h.case_begin(KEY_A, T0 + 1_000);
            f.h.case_end(KEY_A, T0 + 6_000);
            let mut results = mixed_results();
            let notices = finish(&f, &mut results, true, false);
            assert_invariants(&f, &[0]);
            let m = f.manifest();
            assert!(m["masks"].as_array().unwrap().is_empty(), "{m:#}");
            assert!(!f.pkg().join(RAW_FILE).exists(), "{mode}");
            let blackouts = m["blackouts"].as_array().unwrap();
            assert!(
                blackouts.iter().any(|b| b["reason"] == "outside_case"),
                "{m:#}"
            );
            if mode == "mask_fail" {
                assert_eq!(m["video"]["removed_reason"], "mask_failed", "{m:#}");
                assert!(!f.pkg().join(VIDEO_FILE).exists());
                assert!(
                    notices.iter().any(|n| n.contains("已删除视频")),
                    "{notices:?}"
                );
            } else {
                assert_eq!(m["video"]["file"], VIDEO_FILE, "{m:#}");
                assert!(mp4::duration_ms(&f.pkg().join(VIDEO_FILE)).is_ok());
            }
        }
    }

    /// AC1 / AC2：manifest.blackouts = 用例外（开头、结尾）+ occluded 遮挡，两端各外扩对齐误差 + 一帧
    /// （遮挡再加一个采样周期），裁到段内
    #[cfg(unix)]
    #[test]
    fn manifest_lists_blackouts_outside_cases_and_occlusions() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("normal"));
        let mut results = mixed_results();
        record_web_a(&f.h);
        finish(&f, &mut results, true, false);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        // 用例 A：视频 [1000, 6000]；遮挡 [1100, 1400]；外扩 120 + 100 = 220，遮挡再加采样周期 250；段长 60_000
        assert_eq!(
            m["blackouts"],
            serde_json::json!([
                {"segment": 0, "start_ms": 0, "end_ms": 1_220, "reason": "outside_case"},
                {"segment": 0, "start_ms": 630, "end_ms": 1_870, "reason": "occluded"},
                {"segment": 0, "start_ms": 5_780, "end_ms": 60_000, "reason": "outside_case"},
            ]),
            "{m:#}"
        );
    }

    /// I-1：场景帧配额与 truncated 只统计没被涂黑的帧。假 ffmpeg 不认 select 的排除项，
    /// 输出 101 个（= 上限 + 1）全在开头涂黑区间里的场景帧：安全网全部丢掉，不算截断；
    /// 场景帧那一遍的参数里带着排除涂黑时刻的 select
    #[cfg(unix)]
    #[test]
    fn scene_quota_counts_only_unblacked_frames() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, None);
        let scene_args = f.dir.path().join("scene-args.txt");
        let body = format!(
            r#"{MASK_COPY}case " $* " in *-frames:v*)
  printf '%s
' "$@" > '{}'
  i=0; while [ $i -lt 101 ]; do f=$(printf "$last" $((i + 1))); : > "$f"; echo "[Parsed_showinfo_2 @ 0x1] n: $i pts: $i pts_time:0.$(printf %03d $((i * 9))) duration: 1" >&2; i=$((i + 1)); done
  exit 0 ;;
esac
n=$(printf '%s' "$*" | grep -o 'eq(n,' | wc -l)
i=0; while [ $i -lt $n ]; do f=$(printf "$last" $((i + 1))); : > "$f"; echo "[Parsed_showinfo_2 @ 0x1] n: $i pts: $i pts_time:0 duration: 1" >&2; i=$((i + 1)); done
exit 0
"#,
            scene_args.display()
        );
        let bin = script_ffmpeg(f.dir.path(), "quota-ffmpeg", &body);
        f.h.inner().tools = Some((bin, Encoder::X264));
        let mut results = mixed_results();
        record_web_a(&f.h);
        finish(&f, &mut results, true, false);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert_eq!(m["keyframes"]["truncated"], false, "{m:#}");
        assert!(m["keyframes"]["scene"].as_array().unwrap().is_empty());
        assert_eq!(m["keyframes"]["count"], 4, "只剩 4 个步骤帧：{m:#}");
        let args = std::fs::read_to_string(&scene_args).unwrap();
        assert!(
            args.contains("select='not(between(t,0.000,1.970)+gte(t,5.680))'"),
            "{args}"
        );
    }

    /// 场景帧那一遍一帧都没选中（涂黑边界已被排除、画面没有变化）时，真实 ffmpeg 报
    /// 「Nothing was written into output file」并以非零退出：按没有场景帧处理，步骤帧照常保留，不是抽帧失败
    #[cfg(unix)]
    #[test]
    fn scene_pass_selecting_nothing_is_not_a_failure() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, None);
        let body = format!(
            r#"{MASK_COPY}case " $* " in *-frames:v*)
  echo "[out#0/image2 @ 0x1] Nothing was written into output file, because at least one of its streams received no packets." >&2
  echo "Conversion failed!" >&2
  exit 234 ;;
esac
n=$(printf '%s' "$*" | grep -o 'eq(n,' | wc -l)
i=0; while [ $i -lt $n ]; do f=$(printf "$last" $((i + 1))); : > "$f"; echo "[Parsed_showinfo_2 @ 0x1] n: $i pts: $i pts_time:0 duration: 1" >&2; i=$((i + 1)); done
exit 0
"#
        );
        let bin = script_ffmpeg(f.dir.path(), "empty-scene-ffmpeg", &body);
        f.h.inner().tools = Some((bin, Encoder::X264));
        let mut results = mixed_results();
        record_web_a(&f.h);
        finish(&f, &mut results, true, false);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert!(m["keyframes"]["skipped_reason"].is_null(), "{m:#}");
        assert_eq!(m["keyframes"]["count"], 4, "{m:#}");
        assert_eq!(m["keyframes"]["truncated"], false);
        // 对照：别的失败仍是抽帧失败
        let f = fixture(VideoMode::Always, None);
        let body = format!(
            r#"{MASK_COPY}case " $* " in *-frames:v*)
  echo "Error opening input: Invalid data" >&2
  exit 1 ;;
esac
n=$(printf '%s' "$*" | grep -o 'eq(n,' | wc -l)
i=0; while [ $i -lt $n ]; do f=$(printf "$last" $((i + 1))); : > "$f"; i=$((i + 1)); done
exit 0
"#
        );
        let bin = script_ffmpeg(f.dir.path(), "broken-scene-ffmpeg", &body);
        f.h.inner().tools = Some((bin, Encoder::X264));
        let mut results = mixed_results();
        record_web_a(&f.h);
        finish(&f, &mut results, true, false);
        let m = f.manifest();
        assert!(
            m["keyframes"]["skipped_reason"]
                .as_str()
                .is_some_and(|r| r.contains("关键帧抽取失败")),
            "{m:#}"
        );
    }

    /// m-7：「Nothing was written」的容忍只属于场景帧那一遍；步骤帧那一遍出现同样的报错照常是抽帧失败
    #[cfg(unix)]
    #[test]
    fn nothing_written_in_the_step_pass_is_a_failure() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, None);
        // 两遍都报 Nothing was written：场景帧那一遍被容忍，步骤帧那一遍不容忍
        let body = format!(
            r#"{MASK_COPY}case " $* " in *-frames:v*)
  echo "[out#0/image2 @ 0x1] Nothing was written into output file, because at least one of its streams received no packets." >&2
  echo "Conversion failed!" >&2
  exit 234 ;;
esac
n=$(printf '%s' "$*" | grep -o 'eq(n,' | wc -l)
if [ "$n" -gt 0 ]; then
  echo "[out#0/image2 @ 0x1] Nothing was written into output file, because at least one of its streams received no packets." >&2
  exit 234
fi
exit 0
"#
        );
        let bin = script_ffmpeg(f.dir.path(), "empty-step-ffmpeg", &body);
        f.h.inner().tools = Some((bin, Encoder::X264));
        let mut results = mixed_results();
        record_web_a(&f.h);
        finish(&f, &mut results, true, false);
        let m = f.manifest();
        assert!(
            m["keyframes"]["skipped_reason"]
                .as_str()
                .is_some_and(|r| r.contains("关键帧抽取失败")),
            "{m:#}"
        );
    }

    /// I-2：录制器启动期间（ffmpeg 已在写原始录像、start 还没返回）原始录像就已标记为需要后处理；
    /// 启动失败时复位
    #[test]
    fn recording_is_marked_for_post_processing_before_start() {
        for fail in [false, true] {
            let f = fixture(VideoMode::Always, None);
            let parts = Arc::downgrade(&f.h.parts());
            let seen = Arc::new(Mutex::new(None));
            {
                let seen = seen.clone();
                let mut st = lock(&f.st);
                if fail {
                    st.start_err = Some("ffmpeg 没有就绪".into());
                }
                st.on_start = Some(Box::new(move || {
                    let p = parts.upgrade().unwrap();
                    *lock(&seen) = Some(p.needs_post.load(Ordering::SeqCst));
                }));
            }
            let note = f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A");
            assert_eq!(*lock(&seen), Some(true), "fail={fail}");
            let needs = f.h.parts().needs_post.load(Ordering::SeqCst);
            assert_eq!(note.is_some(), fail, "{note:?}");
            assert_eq!(needs, !fail, "启动失败时复位：fail={fail}");
        }
    }

    /// AC4：关键帧不在涂黑区间内取：步骤帧落在涂黑区间内不出图（两帧都涂黑的步骤 keyframes 为空），
    /// 场景帧落在涂黑区间内的丢弃；对照：用例中段的场景帧与步骤帧照常保留
    #[cfg(unix)]
    #[test]
    fn keyframes_skip_blacked_out_frames() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, None);
        // 步骤帧那一遍：select 里每个 eq(n,…) 出一帧；场景帧那一遍：0.5 s（开头涂黑）、3 s（用例中段）、7 s（结尾涂黑）
        let body = format!(
            r#"{MASK_COPY}case " $* " in *-frames:v*)
  i=0; for t in 0.500 3.000 7.000; do f=$(printf "$last" $((i + 1))); : > "$f"; echo "[Parsed_showinfo_2 @ 0x1] n: $i pts: $i pts_time:$t duration: 1" >&2; i=$((i + 1)); done
  exit 0 ;;
esac
n=$(printf '%s' "$*" | grep -o 'eq(n,' | wc -l)
i=0; while [ $i -lt $n ]; do f=$(printf "$last" $((i + 1))); : > "$f"; echo "[Parsed_showinfo_2 @ 0x1] n: $i pts: $i pts_time:0 duration: 1" >&2; i=$((i + 1)); done
exit 0
"#
        );
        let bin = script_ffmpeg(f.dir.path(), "frames-ffmpeg", &body);
        f.h.inner().tools = Some((bin, Encoder::X264));
        let mut results = mixed_results();
        record_web_a(&f.h);
        finish(&f, &mut results, true, false);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        let kdir = f.pkg().join(KEYFRAME_DIR);
        let mut files: Vec<String> = std::fs::read_dir(&kdir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        // 第 0 步 [1000, 1500]：开始帧在开头涂黑里、结束帧在遮挡涂黑里 → 都不出图
        assert_eq!(
            files,
            vec![
                "00002000-c0-s1-start.jpg",
                "00002200-c0-s1-end.jpg",
                "00003000-c0-s2-start.jpg",
                "00003000-scene.jpg",
                "00003300-c0-s2-end.jpg",
            ],
            "{m:#}"
        );
        assert_eq!(m["keyframes"]["count"], 5);
        let trace = f.trace();
        assert_eq!(trace_step(&trace, 0, 0)["keyframes"], serde_json::json!([]));
        assert!(trace_step(&trace, 0, 2)["keyframes"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("keyframes/00003000-scene.jpg")));
        assert!(
            m["keyframes"]["scene"].as_array().unwrap().is_empty(),
            "{m:#}"
        );
    }

    /// 入口出错提前返回（会话被丢弃）时同样收尾，不留在录的录制器
    #[test]
    fn dropping_a_recording_session_stops_the_recorder() {
        let f = fixture(VideoMode::Always, None);
        assert_eq!(
            f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        let st = f.st.clone();
        let pkg = f.pkg();
        let dir = f.dir;
        drop(f.h);
        assert!(lock(&st).stopped);
        // 没走到写包：未经涂黑后处理的原始录像删除，不留成片（AC3）
        assert!(!pkg.join(VIDEO_FILE).exists());
        assert!(!pkg.join(RAW_FILE).exists());
        drop(dir);
    }

    /// 写包内部 panic（如 redact_events 不变式被破坏）：结论不变，manifest 仍写出并记 notes，提示里说明
    #[test]
    fn internal_panic_while_rendering_only_degrades_the_package() {
        let f = fixture(VideoMode::Always, None);
        f.h.0.lock().unwrap().inject_render_panic = true;
        let mut results = mixed_results();
        assert_eq!(
            f.h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        f.h.case_begin(KEY_A, T0 + 1_000);
        f.h.case_end(KEY_A, T0 + 6_000);
        let notices = finish(&f, &mut results, true, false);
        assert!(!f.pkg().join(TRACE_FILE).exists());
        let m = f.manifest();
        assert!(
            m["notes"].to_string().contains("trace.jsonl 生成失败"),
            "{m:#}"
        );
        assert!(
            notices.iter().any(|n| n.contains("过程包不完整")),
            "{notices:?}"
        );
        assert!(f.pkg().join(ANALYZE_FILE).is_file());
    }

    /// 契约：多个 removed_reason 同时成立时取优先级最高者
    #[test]
    fn removed_reason_follows_contract_priority() {
        use RemovedReason::*;
        let all = Removal {
            no_web_cases: true,
            not_started: true,
            interrupted: true,
            incomplete: true,
            mask_failed: true,
            all_passed: true,
        };
        assert_eq!(Removal::default().reason(), None);
        // 依次去掉最高的那个，下一个接上：完整给出优先级顺序
        let mut r = all;
        let mut got = vec![];
        while let Some(x) = r.reason() {
            got.push(x);
            match x {
                NoWebCases => r.no_web_cases = false,
                NotStarted => r.not_started = false,
                Interrupted => r.interrupted = false,
                Incomplete => r.incomplete = false,
                MaskFailed => r.mask_failed = false,
                AllPassed => r.all_passed = false,
            }
        }
        assert_eq!(
            got,
            vec![
                NoWebCases,
                NotStarted,
                Interrupted,
                Incomplete,
                MaskFailed,
                AllPassed
            ]
        );
        // 两两相邻成立时取靠前者
        let pair = |a: fn(&mut Removal), b: fn(&mut Removal)| {
            let mut r = Removal::default();
            a(&mut r);
            b(&mut r);
            r.reason()
        };
        assert_eq!(
            pair(|r| r.interrupted = true, |r| r.incomplete = true),
            Some(Interrupted)
        );
        assert_eq!(
            pair(|r| r.incomplete = true, |r| r.mask_failed = true),
            Some(Incomplete)
        );
        assert_eq!(
            pair(|r| r.mask_failed = true, |r| r.all_passed = true),
            Some(MaskFailed)
        );
        assert_eq!(
            pair(|r| r.not_started = true, |r| r.interrupted = true),
            Some(NotStarted)
        );
    }

    /// 被取消且登记过打码区域：宽限内打好码就保留；打码失败（来不及）取 interrupted（高于 mask_failed）
    #[cfg(unix)]
    #[test]
    fn cancelled_run_with_masks_is_interrupted_unless_masked_in_time() {
        if !fake_ready() {
            return;
        }
        let f = fixture(VideoMode::Always, Some("mask_fail"));
        let mut results = mixed_results();
        record_web_a(&f.h);
        let notices = finish(&f, &mut results, false, true);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert_eq!(m["video"]["removed_reason"], "interrupted");
        assert!(m["video"]["duration_ms"].is_null());
        assert!(!f.pkg().join(VIDEO_FILE).exists() && !f.pkg().join(RAW_FILE).exists());
        assert!(
            notices.iter().any(|n| n.contains("来不及打码")),
            "{notices:?}"
        );

        let f = fixture(VideoMode::Always, Some("normal"));
        let mut results = mixed_results();
        record_web_a(&f.h);
        finish(&f, &mut results, false, true);
        assert_invariants(&f, &[0]);
        let m = f.manifest();
        assert_eq!(m["video"]["file"], VIDEO_FILE);
        assert_eq!(m["keyframes"]["count"], 0, "被取消的运行不抽关键帧");
    }

    const DOUBLE_SIGINT_ENV: &str = "CODEBABY_TEST_DOUBLE_SIGINT_DIR";

    /// 子进程入口（只在父测试设了环境变量时运行）：开始录制 →（可选）登记打码区域 →
    /// ffmpeg 随第一次 SIGINT 写完未打码的完整录像 → 2 s 宽限内第二次 SIGINT（interrupt.rs 直接 _exit）
    #[cfg(unix)]
    #[test]
    fn double_sigint_child() {
        let Ok(spec) = std::env::var(DOUBLE_SIGINT_ENV) else {
            return;
        };
        let (dir, masked) = spec.rsplit_once('|').unwrap();
        let artifacts = ArtifactsDir {
            root: PathBuf::from(dir),
            dir: Path::new(dir).join(RUN),
        };
        let raw = artifacts.dir.join(PACKAGE_DIR).join(RAW_FILE);
        // "start"：两次 SIGINT 都落在录制器启动期间（录像已在写、start 还没返回，I-2）
        let during_start = masked == "start";
        // 经 impl FnMut() 约束推断闭包签名（结尾的 panic 不让返回类型推成 `!`）
        fn boxed(f: impl FnMut() + Send + 'static) -> Box<dyn FnMut() + Send> {
            Box::new(f)
        }
        let on_start: Option<Box<dyn FnMut() + Send>> = during_start.then(|| {
            let raw = raw.clone();
            boxed(move || {
                write_mp4(&raw, 5_000);
                crate::interrupt::install(|_| {
                    std::thread::sleep(std::time::Duration::from_secs(60))
                });
                // SAFETY: 向本进程发信号，处理器只做异步信号安全的操作
                unsafe { libc::raise(libc::SIGINT) };
                std::thread::sleep(std::time::Duration::from_millis(100));
                // SAFETY: 同上；第二次信号在处理器里 _exit(130)
                unsafe { libc::raise(libc::SIGINT) };
                std::thread::sleep(std::time::Duration::from_secs(5));
                panic!("第二次 SIGINT 后进程应已退出");
            })
        });
        let st = Arc::new(Mutex::new(FakeState {
            duration_ms: 5_000,
            on_start,
            ..Default::default()
        }));
        let h = VideoHandle::with_recorder(
            VideoMode::Always,
            VideoConfig::default(),
            artifacts,
            Box::new(FakeRecorder {
                st,
                raw: raw.clone(),
                occlusions: vec![],
            }),
            None,
            display,
            vec![],
        );
        assert_eq!(
            h.window_ready(1, &fit(), (1280, 800), (1280, 800), "A"),
            None
        );
        h.case_begin(KEY_A, T0 + 1_000);
        if masked == "1" {
            h.secret(
                KEY_A,
                1,
                Rect {
                    x: 10.0,
                    y: 10.0,
                    w: 100.0,
                    h: 20.0,
                },
                T0 + 1_500,
                Ok(0),
            );
        }
        write_mp4(&raw, 5_000);
        // 第一次信号的回调在宽限内什么都不做（CLI 是 sleep 2 s 后才 shutdown_active）
        crate::interrupt::install(|_| std::thread::sleep(std::time::Duration::from_secs(60)));
        // SAFETY: 向本进程发信号，处理器只做异步信号安全的操作
        unsafe { libc::raise(libc::SIGINT) };
        std::thread::sleep(std::time::Duration::from_millis(100));
        // SAFETY: 同上；第二次信号在处理器里 _exit(130)
        unsafe { libc::raise(libc::SIGINT) };
        std::thread::sleep(std::time::Duration::from_secs(5));
        panic!("第二次 SIGINT 后进程应已退出");
    }

    /// 审查 I5 / AC3：二次 Ctrl-C 直接 _exit 时，未经后处理的原始录像一律被 unlink：
    /// 登记过打码区域要打码，没有打码区域也要涂黑开头（第一个用例开始前在用例之外）
    #[cfg(unix)]
    #[test]
    fn second_sigint_unlinks_unprocessed_recording() {
        // "1" / "0"：录制中（有 / 没有打码区域）；"start"：录制器启动期间（I-2）
        for masked in ["1", "0", "start"] {
            let dir = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "video::session::tests::double_sigint_child",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(
                    DOUBLE_SIGINT_ENV,
                    format!("{}|{masked}", dir.path().display()),
                )
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(130),
                "masked={masked} stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let raw = dir.path().join(RUN).join(PACKAGE_DIR).join(RAW_FILE);
            assert!(
                !raw.exists(),
                "masked={masked}：未经后处理的原始录像必须已删除"
            );
        }
    }

    // ───── WebRecorder + Task 4 假 ffmpeg ─────

    /// 假 ffmpeg 需要 /bin/bash：macOS / Linux 上必须能跑（不允许静默跳过），其他 Unix 打印原因后跳过
    #[cfg(unix)]
    fn fake_ready() -> bool {
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert!(
                ffmpeg::fake::available(),
                "需要 /bin/bash 才能运行假 ffmpeg"
            );
        } else if !ffmpeg::fake::available() {
            eprintln!("跳过：没有 /bin/bash，无法运行假 ffmpeg");
            return false;
        }
        true
    }

    #[cfg(unix)]
    fn web_recorder(ff: &ffmpeg::fake::FakeFfmpeg, raw: &Path) -> WebRecorder {
        let caps = ffmpeg::FfmpegCaps {
            version: "ffmpeg version 8.1.1-fake".into(),
            encoders: ffmpeg::parse_encoders(ffmpeg::fake::ENCODERS),
            screens: ffmpeg::parse_avfoundation_devices(ffmpeg::fake::DEVICES)
                .into_iter()
                .filter(|(_, n)| n.starts_with("Capture screen"))
                .collect(),
        };
        let facts = PreflightFacts {
            is_macos: true,
            remote_browser: false,
            headed_config: None,
            in_project: true,
            fps: 5,
            max_width: 1280,
            ffmpeg: Ok(ff.path.clone()),
            caps: Some(caps),
            permission: Some(true),
            overlay_windows: vec![],
        };
        let mut r = WebRecorder::new(
            facts,
            VideoConfig {
                mode: VideoMode::Always,
                fps: 5,
                max_width: 1280,
            },
            raw.to_path_buf(),
        );
        r.display = display;
        r.windows = Vec::new;
        // 写方的就绪时限：假 ffmpeg 是 bash 脚本，主机负载高时 3 s 内可能还没打出第一个进度块
        r.ready_timeout = READY_TIMEOUT;
        r.stop_timeouts = (
            std::time::Duration::from_millis(2_000),
            std::time::Duration::from_millis(500),
        );
        r
    }

    #[cfg(unix)]
    fn target() -> CaptureTarget {
        CaptureTarget::Window {
            pid: 1,
            window_pt: PtRect {
                x: 0.0,
                y: 25.0,
                w: 1280.0,
                h: 900.0,
            },
            content_origin_pt: (0.0, 125.0),
            content_size_pt: (1280.0, 800.0),
        }
    }

    #[cfg(unix)]
    #[test]
    fn web_recorder_records_and_anchors_by_stop_minus_duration() {
        if !fake_ready() {
            return;
        }
        let ff = ffmpeg::fake::FakeFfmpeg::new("normal");
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join(PACKAGE_DIR).join(RAW_FILE);
        let mut r = web_recorder(&ff, &raw);
        assert!(r.preflight().is_empty());
        r.start(&target()).unwrap();
        let argv = ff.argv();
        assert!(
            argv.contains(&"1:none".to_string()),
            "设备编号取 -list_devices 的序号：{argv:?}"
        );
        assert!(
            argv.iter()
                .any(|a| a.starts_with("crop=2560:1600:0:250,scale=1280:800")),
            "{argv:?}"
        );
        assert_eq!(argv.last(), Some(&raw.to_string_lossy().into_owned()));
        assert!(r.alive());
        r.mark(RecorderMark::CaseBegin {
            key: "k".into(),
            wall_ms: 0,
        });
        std::thread::sleep(std::time::Duration::from_millis(700));
        let before_stop = ffmpeg::now_wall_ms();
        let seg = r.stop().unwrap();
        ff.assert_reaped();
        assert_eq!(seg.raw_file.as_deref(), Some(raw.as_path()));
        assert_eq!(mp4::duration_ms(&raw).unwrap(), seg.duration_ms);
        assert!(seg.duration_ms > 0);
        assert!(seg.anchor_wall_ms + seg.duration_ms >= before_stop.saturating_sub(5));
        assert!(seg.anchor_wall_ms + seg.duration_ms <= ffmpeg::now_wall_ms());
        assert!(
            seg.alignment.error_ms.is_some_and(|e| e >= 200),
            "误差至少一帧：{:?}",
            seg.alignment
        );
        assert!(seg.gaps.is_empty());
        assert_eq!(seg.alignment.method, AlignmentMethod::StopMinusDuration);
        assert_eq!(
            (seg.params.width, seg.params.height, seg.params.fps),
            (1280, 800, 5)
        );
        assert_eq!(seg.params.encoder, "h264_videotoolbox");
        match seg.params.capture {
            Some(SegmentCapture::ScreenWindow {
                screen, crop_px, ..
            }) => {
                assert_eq!((screen.device_index, screen.scale), (1, 2.0));
                // 裁剪的是内容区（原点 125 点），不是窗口外框（25 点）：标签栏、地址栏不进视频
                assert_eq!(
                    crop_px,
                    PxRect {
                        x: 0,
                        y: 250,
                        w: 2560,
                        h: 1600
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        // 采样器在用例进行中工作：窗口列表为空 → 找不到 Chrome 窗口
        assert!(seg
            .occlusions
            .iter()
            .any(|o| o.kind == OcclusionKind::Missing));
        assert!(r.stop().is_err(), "只停一次");
    }

    /// 审查 I1 / I3：终端 Ctrl-C 同时送到同组的 ffmpeg，它先正常收尾退出——成片完整，
    /// 零点按首个进度块估算（first_progress，误差未知），缺口从成片末尾（零点 + 时长）开始
    #[cfg(unix)]
    #[test]
    fn web_recorder_exit_before_stop_keeps_complete_video() {
        if !fake_ready() {
            return;
        }
        let ff = ffmpeg::fake::FakeFfmpeg::new("normal");
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join(RAW_FILE);
        let mut r = web_recorder(&ff, &raw);
        r.start(&target()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(600));
        // SAFETY: 向假 ffmpeg 自己发 SIGINT（模拟终端 Ctrl-C 送到前台进程组）
        unsafe { libc::kill(ff.pid(), libc::SIGINT) };
        let t = std::time::Instant::now();
        while r.alive() {
            assert!(
                t.elapsed().as_secs() < 5,
                "假 ffmpeg 应响应 SIGINT 收尾退出"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let seg = r.stop().unwrap();
        ff.assert_reaped();
        assert_eq!(seg.alignment.method, AlignmentMethod::FirstProgress);
        assert_eq!(seg.alignment.error_ms, None);
        assert_eq!(mp4::duration_ms(&raw).unwrap(), seg.duration_ms);
        assert_eq!(seg.gaps.len(), 1, "{:?}", seg.gaps);
        assert_eq!(
            seg.gaps[0].start_wall_ms,
            seg.anchor_wall_ms + seg.duration_ms
        );
        assert!(seg.gaps[0].end_wall_ms >= seg.gaps[0].start_wall_ms);
        assert!(seg.gaps[0].reason.contains("先于停止指令退出"));
    }

    /// 审查 I1：q 没让 ffmpeg 停下、升级到 SIGINT 才收尾 → first_progress，误差未知，不算缺口
    #[cfg(unix)]
    #[test]
    fn web_recorder_escalated_stop_uses_first_progress() {
        if !fake_ready() {
            return;
        }
        let ff = ffmpeg::fake::FakeFfmpeg::new("ignore_q");
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join(RAW_FILE);
        let mut r = web_recorder(&ff, &raw);
        r.stop_timeouts = (
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(3_000),
        );
        r.start(&target()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(400));
        let seg = r.stop().unwrap();
        ff.assert_reaped();
        assert_eq!(seg.alignment.method, AlignmentMethod::FirstProgress);
        assert_eq!(seg.alignment.error_ms, None);
        assert!(seg.gaps.is_empty());
        assert!(mp4::duration_ms(&raw).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn web_recorder_death_and_start_timeout() {
        if !fake_ready() {
            return;
        }
        let ff = ffmpeg::fake::FakeFfmpeg::new("die_after_ready");
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join(RAW_FILE);
        let mut r = web_recorder(&ff, &raw);
        r.start(&target()).unwrap();
        let t = std::time::Instant::now();
        while r.alive() {
            assert!(t.elapsed().as_secs() < 5, "假 ffmpeg 应在就绪后退出");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let e = r.stop().unwrap_err().to_string();
        assert!(
            e.contains("中途退出") && e.contains("fake: encoder crashed"),
            "{e}"
        );
        assert!(!raw.exists(), "不完整的录像删除");
        ff.assert_reaped();

        let ff = ffmpeg::fake::FakeFfmpeg::new("never_ready");
        let mut r = web_recorder(&ff, &raw);
        r.ready_timeout = std::time::Duration::from_millis(300);
        let e = r.start(&target()).unwrap_err().to_string();
        assert!(e.contains("没有出第一帧") || e.contains("退出"), "{e}");
        assert!(!raw.exists(), "启动失败不留半成品");
        // 就绪超时后的强杀回收由 Task 4 的 never_ready_times_out_and_reaps 覆盖
    }

    #[test]
    fn prepare_off_does_nothing_and_problems_block_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = ArtifactsDir {
            root: dir.path().to_path_buf(),
            dir: dir.path().join(RUN),
        };
        preflight::GATHER_CALLS.with(|c| c.set(0));
        let h = VideoHandle::prepare(VideoMode::Off, None, None, Some(&artifacts), &[]).unwrap();
        assert!(h.is_none());
        assert_eq!(preflight::GATHER_CALLS.with(|c| c.get()), 0);
        let mut p = Project::default();
        p.web.headed = Some(false);
        let e = VideoHandle::prepare(
            VideoMode::Always,
            Some(&p),
            Some(dir.path()),
            Some(&artifacts),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(e.starts_with("无法录屏，运行未开始：\n- "), "{e}");
        assert!(e.contains("web.headed 为 false"), "{e}");
        assert!(e.ends_with("不想录屏可加 --video=off）"), "{e}");
        assert!(!dir.path().join(RUN).exists(), "检查不通过时不建任何目录");
    }
}
