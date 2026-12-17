//! 真实录屏与过程包（`codebaby.process/1`）：契约类型、常量与录制抽象。
//!
//! 本模块只放跨任务共享的类型；录制、渲染、写包的实现在各子模块。
//! 过程包 JSON 统一 snake_case；`trace.jsonl` 是机器可读的唯一事实源。
pub mod analyze;
pub mod ffmpeg;
pub mod mp4;
pub mod package;
pub mod preflight;
pub mod screen;
pub mod session;

use crate::config::Protocol;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::time::Duration;

/// 过程包格式版本
pub const FORMAT: &str = "codebaby.process/1";
/// 分析结果格式版本
pub const ANALYSIS_FORMAT: &str = "codebaby.process-analysis/1";
pub const PACKAGE_DIR: &str = "process";
pub const VIDEO_FILE: &str = "process.mp4";
pub const RAW_FILE: &str = ".recording.mp4";
pub const TRACE_FILE: &str = "trace.jsonl";
pub const MARKDOWN_FILE: &str = "process.md";
pub const SUBTITLE_FILE: &str = "steps.vtt";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const ANALYZE_FILE: &str = "ANALYZE.md";
pub const KEYFRAME_DIR: &str = "keyframes";
pub const DEFAULT_FPS: u32 = 10;
pub const DEFAULT_MAX_WIDTH: u32 = 1280;
pub const FPS_RANGE: RangeInclusive<u32> = 1..=60;
pub const MAX_WIDTH_RANGE: RangeInclusive<u32> = 320..=3840;
pub const READY_TIMEOUT: Duration = Duration::from_secs(10);
pub const STOP_Q_TIMEOUT: Duration = Duration::from_secs(30);
pub const STOP_INT_TIMEOUT: Duration = Duration::from_secs(5);
pub const SAMPLE_PERIOD: Duration = Duration::from_millis(250);
pub const KEYFRAME_LIMIT: usize = 300;
pub const SCENE_FRAME_LIMIT: usize = 100;
pub const SCENE_THRESHOLD: f64 = 0.02;
pub const SCENE_MIN_GAP_MS: u64 = 500;
pub const MASK_PAD_PX: u32 = 6;
pub const MASK_LEAD_MS: u64 = 300;
pub const MASK_TAIL_MS: u64 = 300;
/// 单个 ffmpeg 表达式（`enable`、`select`）里时间区间项的上限：ffmpeg 8.1.1 超过 100 项即初始化失败，留一半余量
pub const EXPR_TERMS_LIMIT: usize = 50;
pub const EXCERPT_CHARS: usize = 1000;
pub const STDERR_TAIL_LINES: usize = 8;
/// 指定 ffmpeg 路径（文件或 PATH 中的名字）的环境变量
pub const FFMPEG_ENV: &str = "CODEBABY_FFMPEG";

/// 录屏模式（codebaby.json 的 `video.mode` / 命令行 `--video`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoMode {
    /// 不录屏（缺省）
    #[default]
    Off,
    /// 总是保留视频
    Always,
    /// 只在运行失败时保留视频
    Failed,
}

impl VideoMode {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoMode::Off => "off",
            VideoMode::Always => "always",
            VideoMode::Failed => "failed",
        }
    }
}

impl std::str::FromStr for VideoMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "off" => Ok(VideoMode::Off),
            "always" => Ok(VideoMode::Always),
            "failed" => Ok(VideoMode::Failed),
            other => Err(format!(
                "未知的录屏模式 {other}（可选 off / always / failed）"
            )),
        }
    }
}

/// codebaby.json 的 `video`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct VideoConfig {
    /// 录屏模式
    #[serde(default)]
    pub mode: VideoMode,
    /// 帧率（1–60）
    #[serde(default = "default_fps")]
    pub fps: u32,
    /// 成片最大宽度（320–3840）
    #[serde(default = "default_max_width")]
    pub max_width: u32,
}

fn default_fps() -> u32 {
    DEFAULT_FPS
}
fn default_max_width() -> u32 {
    DEFAULT_MAX_WIDTH
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            mode: VideoMode::Off,
            fps: DEFAULT_FPS,
            max_width: DEFAULT_MAX_WIDTH,
        }
    }
}

/// 事件所属的端（由 [`Protocol`] 映射）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Web,
    Android,
    Desktop,
    Vnc,
    Http,
    Grpc,
    Ws,
    Exec,
    /// 读侧：遇到本版本不认识的端时落到这里（消费者 MUST 忽略未知取值）；写侧永不产出
    #[serde(other)]
    Unknown,
}

impl From<Protocol> for Side {
    fn from(p: Protocol) -> Self {
        match p {
            Protocol::Http => Side::Http,
            Protocol::Grpc => Side::Grpc,
            Protocol::Ws => Side::Ws,
            Protocol::Web => Side::Web,
            Protocol::Android => Side::Android,
            Protocol::Desktop => Side::Desktop,
            Protocol::Vnc => Side::Vnc,
            Protocol::Exec => Side::Exec,
        }
    }
}

/// 屏幕点矩形（左上原点）
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct PtRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl PtRect {
    /// 四个分量都是有限数。非有限值会被 serde_json 写成 null，使 manifest 不合规：
    /// 写包前用它检查，非有限时记一条 notes 并钳到 0。
    pub fn is_finite(&self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.w.is_finite() && self.h.is_finite()
    }
}

/// 像素矩形
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PxRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// 录制目标
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum CaptureTarget {
    /// 浏览器窗口：进程号、窗口外框（屏幕点，只用来检测窗口移动）、内容区原点与宽高（屏幕点）。
    /// 录制只裁内容区，不含标签栏和地址栏
    Window {
        pid: u32,
        window_pt: PtRect,
        content_origin_pt: (f64, f64),
        content_size_pt: (f64, f64),
    },
}

/// 录制过程中的打点（墙钟 = Unix 毫秒）
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum RecorderMark {
    /// `wall_ms` 必须是该用例 `StepRecord.at_ms` 的零点（进入步骤循环的墙钟），
    /// 即 `CaseClock.steps_started_wall_ms`；在浏览器启动前打点会让所有 `video_ms` 差一个冷启动时间。
    CaseBegin {
        key: String,
        wall_ms: u64,
    },
    CaseEnd {
        key: String,
        wall_ms: u64,
    },
    /// 敏感区域：该步定位到的元素矩形（视口 CSS px）
    Secret {
        key: String,
        step: usize,
        rect_css: crate::engine::ui::Rect,
        wall_ms: u64,
    },
}

/// 一个端的录制器（第一期只有 Web）
pub trait Recorder: Send {
    fn side(&self) -> Side;
    /// 不满足的条件（人话，一条一句）；空 = 可以录
    fn preflight(&mut self) -> Vec<String>;
    /// 开始录制：阻塞到首帧落盘或超时
    fn start(&mut self, target: &CaptureTarget) -> anyhow::Result<()>;
    /// 打点：用例起止、敏感区域
    fn mark(&mut self, mark: RecorderMark);
    /// 仍在录（进程意外退出为 false）
    fn alive(&mut self) -> bool;
    /// 停止并收尾，返回这一段（文件完整、可解析）
    fn stop(&mut self) -> anyhow::Result<RecordedSegment>;
}

/// 屏幕设备
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenInfo {
    pub device_index: u32,
    pub name: String,
    /// 物理像素 / 屏幕点
    pub scale: f64,
}

/// 点坐标
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct PointPt {
    pub x: f64,
    pub y: f64,
}

/// 与录制方式相关的几何（判别字段 `kind`）。以后新增端（Android / VNC）加新取值，不改已有取值的字段语义；
/// 消费者遇到未知 `kind` 忽略该段的这个属性。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SegmentCapture {
    /// 本机屏幕上的一个窗口（avfoundation 裁剪）
    ScreenWindow {
        screen: ScreenInfo,
        window_pt: PtRect,
        content_origin_pt: PointPt,
        crop_px: PxRect,
    },
    /// 读侧：遇到本版本不认识的 `kind` 时落到这里（消费者 MUST 忽略未知取值）；写侧永不产出
    #[serde(other)]
    Unknown,
}

/// 一段录制的参数（manifest `segments[]` 的录制部分）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentParams {
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub encoder: String,
    /// 该段没有对应几何时为 None
    pub capture: Option<SegmentCapture>,
}

/// 时间对齐方法；以后新增方法加变体，消费者忽略未知取值
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AlignmentMethod {
    /// 零点 = 发出停止指令的墙钟 − 成片时长
    StopMinusDuration,
    /// 零点 = 首帧就绪墙钟 − 首个进度块的输出时间。停止时刻不能代表收尾时刻（录制进程先行退出、
    /// 或 `q` 没让它停下而升级到了信号）时的退化方法；误差无法估计（`error_ms` 为 null）
    FirstProgress,
    /// 读侧：遇到本版本不认识的方法时落到这里（消费者 MUST 忽略未知取值）；写侧永不产出
    #[serde(other)]
    Unknown,
}

/// 遮挡种类
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OcclusionKind {
    Occluded,
    NotFrontmost,
    Missing,
}

/// 遮挡区间（墙钟）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcclusionWall {
    pub start_wall_ms: u64,
    pub end_wall_ms: u64,
    pub kind: OcclusionKind,
    pub by: Vec<String>,
}

/// 打码区间（墙钟）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MaskWall {
    pub case: String,
    pub step: usize,
    pub start_wall_ms: u64,
    pub end_wall_ms: u64,
    pub rect_px: PxRect,
}

/// 录制缺口（墙钟）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GapWall {
    pub start_wall_ms: u64,
    pub end_wall_ms: u64,
    pub reason: String,
}

/// 录制期间 Chrome 窗口外框偏离录制区域的一段（墙钟；D14 ② 位置跟踪用）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowMove {
    pub start_wall_ms: u64,
    pub end_wall_ms: u64,
    /// 这段时间里 Chrome 窗口的外框（屏幕点）
    pub window_pt: PtRect,
}

/// 一个用例在录制期间登记的时钟
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseClock {
    /// 进入步骤循环的墙钟（`StepRecord.at_ms` 以此为零点）
    pub steps_started_wall_ms: u64,
    pub ended_wall_ms: u64,
}

/// 录制器 `stop` 返回的一段（墙钟时间，打包时再换算为视频时间）
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedSegment {
    pub side: Side,
    pub recorder: String,
    /// 原始录制文件（打码前）；没有文件为 None
    pub raw_file: Option<PathBuf>,
    pub duration_ms: u64,
    pub anchor_wall_ms: u64,
    /// 该段的对齐方法与误差；不同录制器可以报告各自的方法
    pub alignment: SegmentAlignment,
    pub params: SegmentParams,
    pub occlusions: Vec<OcclusionWall>,
    /// 录制期间检测到的系统局部通知浮层名单（不触发整帧涂黑，仅写入 notes/notices 告警）
    pub overlay_owners: Vec<String>,
    /// Chrome 窗口外框偏离录制区域的时段（遮挡采样线程检测）
    pub window_moves: Vec<WindowMove>,
    pub masks: Vec<MaskWall>,
    pub gaps: Vec<GapWall>,
    pub cases: BTreeMap<String, CaseClock>,
}

// 过程包契约（以下类型即 trace.jsonl / manifest.json 的形状）：
// 不得使用 skip_serializing / skip_serializing_if / flatten——可空字段一律输出 null，
// 这样 schema 的 properties 键集合才能和 Rust 序列化出的键集合逐一比对（见 tests.rs 的守卫测试）。
// ───────────────────────── 过程包契约：trace.jsonl ─────────────────────────

/// 用例 / 步骤状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceStatus {
    Passed,
    Failed,
    Skipped,
}

/// 请求摘要
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceRequest {
    pub method: String,
    pub url: String,
    /// 没有 body（或为空）时写 null，不写 `""`
    pub body: Option<String>,
    pub truncated: bool,
}

/// 响应摘要
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceResponse {
    pub status: u32,
    /// 没有状态文本时写 null，不写 `""`
    pub status_text: Option<String>,
    /// 没有 body（或为空）时写 null，不写 `""`
    pub body: Option<String>,
    pub truncated: bool,
}

/// trace.jsonl 的一行；`seq` 从 0 递增且等于行号 − 1，首行且只有首行是 `run`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TraceEvent {
    Run {
        seq: u64,
        format: String,
        run_id: String,
        codebaby_version: String,
        env: String,
        command: String,
        source: String,
        started_wall_ms: u64,
        finished_wall_ms: u64,
        cancelled: bool,
    },
    Case {
        seq: u64,
        side: Side,
        recorded: bool,
        /// `RunReport.results` 下标
        case: usize,
        file: String,
        name: String,
        status: TraceStatus,
        wall_ms: u64,
        duration_ms: u64,
        estimated: bool,
        video_ms: Option<u64>,
        segment: Option<usize>,
        detail: Option<String>,
        request: Option<TraceRequest>,
        response: Option<TraceResponse>,
    },
    Step {
        seq: u64,
        side: Side,
        recorded: bool,
        case: usize,
        /// `StepRecord.index`
        step: usize,
        action: String,
        title: String,
        status: TraceStatus,
        wall_ms: u64,
        duration_ms: u64,
        estimated: bool,
        video_ms: Option<u64>,
        segment: Option<usize>,
        detail: Option<String>,
        /// 相对 `process/` 的路径
        screenshot: Option<String>,
        keyframes: Vec<String>,
        occluded: bool,
        masked: bool,
    },
}

// ───────────────────────── 过程包契约：manifest.json ─────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestGit {
    pub commit: Option<String>,
    pub branch: Option<String>,
    pub dirty: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestRun {
    pub id: String,
    pub env: String,
    pub command: String,
    pub source: String,
    pub started_wall_ms: u64,
    pub finished_wall_ms: u64,
    pub cancelled: bool,
    pub git: Option<ManifestGit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestResult {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub run_passed: bool,
}

/// 视频被删除 / 没有产生的原因
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovedReason {
    AllPassed,
    MaskFailed,
    Incomplete,
    NotStarted,
    NoWebCases,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestVideo {
    pub mode: VideoMode,
    pub file: Option<String>,
    pub removed_reason: Option<RemovedReason>,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestSegment {
    pub index: usize,
    pub side: Side,
    pub recorder: String,
    pub file: Option<String>,
    pub start_ms: u64,
    pub end_ms: u64,
    pub anchor_wall_ms: u64,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub encoder: String,
    pub capture: Option<SegmentCapture>,
    pub alignment: SegmentAlignment,
}

/// 一段的时间对齐信息
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentAlignment {
    pub method: AlignmentMethod,
    pub error_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestGap {
    pub segment: Option<usize>,
    pub start_wall_ms: u64,
    pub end_wall_ms: u64,
    pub video_start_ms: Option<u64>,
    pub video_end_ms: Option<u64>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestOcclusion {
    pub segment: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub kind: OcclusionKind,
    pub by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestMask {
    pub segment: usize,
    pub case: usize,
    pub step: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub rect_px: PxRect,
}

/// 整帧涂黑的原因（开放枚举）：以后新增原因加变体，消费者忽略未知取值
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BlackoutReason {
    /// 不在任何 Web 用例区间内（开头、用例之间、结尾）
    OutsideCase,
    /// 录制区域被其他应用遮挡（`occlusions[].kind = occluded`）
    Occluded,
    /// 找不到 Chrome 窗口（`occlusions[].kind = missing`）
    Missing,
    /// 读侧：遇到本版本不认识的原因时落到这里（消费者 MUST 忽略未知取值）；写侧永不产出
    #[serde(other)]
    Unknown,
}

/// 整帧涂黑区间（视频毫秒，闭区间，已裁到段内）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestBlackout {
    pub segment: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub reason: BlackoutReason,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneKeyframe {
    pub video_ms: u64,
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestKeyframes {
    pub count: usize,
    pub limit: usize,
    pub scene_threshold: f64,
    pub truncated: bool,
    pub skipped_reason: Option<String>,
    pub scene: Vec<SceneKeyframe>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestFiles {
    pub trace: String,
    pub markdown: String,
    pub subtitles: String,
    pub analyze: String,
    pub keyframes_dir: String,
}

/// manifest.json
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: String,
    pub codebaby_version: String,
    pub run: ManifestRun,
    pub result: ManifestResult,
    pub video: ManifestVideo,
    pub segments: Vec<ManifestSegment>,
    pub gaps: Vec<ManifestGap>,
    pub occlusions: Vec<ManifestOcclusion>,
    pub masks: Vec<ManifestMask>,
    /// 同一主版本内新增的可选字段（0.7.1 起写出）：旧包里缺失时读作空
    #[serde(default)]
    pub blackouts: Vec<ManifestBlackout>,
    pub keyframes: ManifestKeyframes,
    pub notes: Vec<String>,
    pub files: ManifestFiles,
}

#[cfg(test)]
mod tests;
