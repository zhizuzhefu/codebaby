//! 屏幕几何、录屏权限与遮挡采样（D9 / D14 / D20）。
//!
//! 纯函数部分（换算、判定、合并）不依赖平台；系统调用（主显示器、权限、窗口列表）只在 macOS 实现，
//! 其他平台返回 None / 空。不读取、不记录窗口标题（`kCGWindowName`）。
use super::{OcclusionKind, OcclusionWall, PtRect, PxRect, WindowMove};
use crate::engine::ui::Rect;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 主显示器：点坐标边界与物理像素尺寸
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayInfo {
    pub bounds_pt: PtRect,
    pub pixel_w: u32,
    pub pixel_h: u32,
}

/// 物理像素 / 屏幕点（按宽度算；边界宽非正或非有限时按 1.0）
pub fn scale_of(d: &DisplayInfo) -> f64 {
    let w = d.bounds_pt.w;
    if w.is_finite() && w > 0.0 && d.pixel_w > 0 {
        d.pixel_w as f64 / w
    } else {
        1.0
    }
}

fn even_floor(v: f64) -> u32 {
    ((v.floor().max(0.0) as u32) / 2) * 2
}

/// D9：录制区域（页面内容区）点矩形 ∩ 显示器点矩形，减显示器原点，乘缩放，x / y / w / h 向下取偶数。
/// 交集为空、不足 2 px 或几何非有限时返回 None（不产生 NaN 坐标）。
pub fn crop_px(window: PtRect, display: &DisplayInfo) -> Option<PxRect> {
    if !window.is_finite() || !display.bounds_pt.is_finite() {
        return None;
    }
    let d = display.bounds_pt;
    let x0 = window.x.max(d.x);
    let y0 = window.y.max(d.y);
    let x1 = (window.x + window.w).min(d.x + d.w);
    let y1 = (window.y + window.h).min(d.y + d.h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let s = scale_of(display);
    let c = PxRect {
        x: even_floor((x0 - d.x) * s),
        y: even_floor((y0 - d.y) * s),
        w: even_floor((x1 - x0) * s),
        h: even_floor((y1 - y0) * s),
    };
    (c.w >= 2 && c.h >= 2).then_some(c)
}

/// D9：输出宽 = min(max_width, 裁剪宽) 取偶数；输出高 = 裁剪高 × 输出宽 / 裁剪宽 四舍五入后取偶数（至少 2）
pub fn output_size(crop: PxRect, max_width: u32) -> (u32, u32) {
    if crop.w == 0 || crop.h == 0 {
        return (2, 2);
    }
    let w = (crop.w.min(max_width) / 2 * 2).max(2);
    let h = (crop.h as f64 * w as f64 / crop.w as f64).round() as u32;
    (w, (h / 2 * 2).max(2))
}

/// 一段录制的几何：从屏幕点到输出像素的全部中间量。`crop_px` 是页面内容区（不含标签栏、地址栏），
/// `window_pt` 是窗口外框，只用来检测窗口移动
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureGeometry {
    pub window_pt: PtRect,
    pub content_origin_pt: (f64, f64),
    pub display: DisplayInfo,
    pub crop_px: PxRect,
    pub out: (u32, u32),
}

/// D14：视口 CSS px 矩形 → 输出像素矩形。视口 CSS px 等于屏幕点（页面缩放 100%）。
/// 外扩 `pad` 像素后裁到输出画面内；几何非有限或裁完为空时返回 None。
pub fn viewport_rect_to_output(rect_css: &Rect, g: &CaptureGeometry, pad: u32) -> Option<PxRect> {
    let vals = [
        rect_css.x,
        rect_css.y,
        rect_css.w,
        rect_css.h,
        g.content_origin_pt.0,
        g.content_origin_pt.1,
    ];
    if vals.iter().any(|v| !v.is_finite()) || !g.display.bounds_pt.is_finite() {
        return None;
    }
    if g.crop_px.w == 0 || g.crop_px.h == 0 {
        return None;
    }
    let s = scale_of(&g.display);
    let k_x = g.out.0 as f64 / g.crop_px.w as f64;
    let k_y = g.out.1 as f64 / g.crop_px.h as f64;
    let px = |pt: f64, origin_pt: f64, crop_origin: u32, k: f64| {
        ((pt - origin_pt) * s - crop_origin as f64) * k
    };
    let d = g.display.bounds_pt;
    let sx = g.content_origin_pt.0 + rect_css.x;
    let sy = g.content_origin_pt.1 + rect_css.y;
    let pad = pad as f64;
    let x0 = (px(sx, d.x, g.crop_px.x, k_x) - pad).floor().max(0.0);
    let y0 = (px(sy, d.y, g.crop_px.y, k_y) - pad).floor().max(0.0);
    let x1 = (px(sx + rect_css.w, d.x, g.crop_px.x, k_x) + pad)
        .ceil()
        .min(g.out.0 as f64);
    let y1 = (px(sy + rect_css.h, d.y, g.crop_px.y, k_y) + pad)
        .ceil()
        .min(g.out.1 as f64);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(PxRect {
        x: x0 as u32,
        y: y0 as u32,
        w: (x1 - x0) as u32,
        h: (y1 - y0) as u32,
    })
}

// ───────────────────────── 遮挡判定 ─────────────────────────

/// 窗口列表的一项（只含判定所需字段；不含窗口标题）
#[derive(Debug, Clone, PartialEq)]
pub struct WinInfo {
    /// macOS `kCGWindowNumber`（0 表示未知 / 测试未指定）
    pub window_id: u32,
    pub pid: i32,
    pub layer: i32,
    pub alpha: f64,
    pub bounds: PtRect,
    pub owner: String,
}

/// 一次采样的判定
#[derive(Debug, Clone, PartialEq)]
pub enum Visibility {
    Clear,
    NotFrontmost,
    /// 遮挡者应用名（去重，按前后顺序）
    Occluded(Vec<String>),
    Missing,
}

/// 系统窗口忽略名单：这些进程的窗口是菜单栏、Dock、窗口服务的全屏透明覆盖层等，
/// 不是用户会感知为「挡住了画面」的应用窗口（依据见 Task 5 报告的真机窗口列表校准）。
pub const IGNORED_OWNERS: &[&str] = &["Window Server", "Dock", "SystemUIServer", "Control Center"];

/// 系统通知浮层进程名单：局部浮层只记 warning、不整帧涂黑；全屏遮挡仍按 Occluded 处理
pub const SYSTEM_OVERLAY_OWNERS: &[&str] = &["UserNotificationCenter", "NotificationCenter"];

/// 系统通知浮层被视为「局部浮层」的最大面积占比（相对录制区域）
const SYSTEM_OVERLAY_MAX_COVERAGE: f64 = 0.5;

fn intersects(a: &PtRect, b: &PtRect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

fn intersection_area(a: &PtRect, b: &PtRect) -> f64 {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    if x1 <= x0 || y1 <= y0 {
        0.0
    } else {
        (x1 - x0) * (y1 - y0)
    }
}

/// 判断一个窗口是否为「系统局部通知浮层」：属于系统通知进程、位于高 layer（> 0），
/// 且与录制区域的交集面积占录制区域不足 50%。全屏或大面积系统弹窗仍按普通遮挡涂黑。
pub fn is_system_local_overlay(w: &WinInfo, region: PtRect) -> bool {
    if w.layer <= 0 || !SYSTEM_OVERLAY_OWNERS.contains(&w.owner.as_str()) {
        return false;
    }
    let reg_area = region.w * region.h;
    if !reg_area.is_finite() || reg_area <= 0.0 {
        return false;
    }
    let cover = intersection_area(&w.bounds, &region);
    cover > 0.0 && (cover / reg_area) < SYSTEM_OVERLAY_MAX_COVERAGE
}

/// 按列表前后顺序（前 = 上层）判定，并返回同时检测到的系统局部通知浮层名单（去重，按顺序）。
/// 跳过 alpha ≤ 0.01、忽略名单内的窗口；系统局部通知浮层只记入 overlays 不触发整帧涂黑；
/// 遇到第一个与区域相交且属于 chrome 的窗口即停，之前相交的其他应用窗口为遮挡者；
/// 无遮挡时若第一个 layer = 0 的窗口不属于 chrome 则 NotFrontmost；没有任何 chrome 窗口与区域相交则 Missing。
pub fn classify_with_overlays(
    wins: &[WinInfo],
    chrome_pid: i32,
    region: PtRect,
) -> (Visibility, Vec<String>) {
    let mut occluders: Vec<String> = Vec::new();
    let mut overlays: Vec<String> = Vec::new();
    let mut first_normal: Option<i32> = None;
    for w in wins {
        if w.alpha.is_nan() || w.alpha <= 0.01 || !w.bounds.is_finite() {
            continue;
        }
        if IGNORED_OWNERS.contains(&w.owner.as_str()) {
            continue;
        }
        if w.layer == 0 && first_normal.is_none() {
            first_normal = Some(w.pid);
        }
        if !intersects(&w.bounds, &region) {
            continue;
        }
        if w.pid == chrome_pid {
            if !occluders.is_empty() {
                return (Visibility::Occluded(occluders), overlays);
            }
            let vis = match first_normal {
                Some(pid) if pid != chrome_pid => Visibility::NotFrontmost,
                _ => Visibility::Clear,
            };
            return (vis, overlays);
        }
        if is_system_local_overlay(w, region) {
            if !overlays.contains(&w.owner) {
                overlays.push(w.owner.clone());
            }
            continue;
        }
        if !occluders.contains(&w.owner) {
            occluders.push(w.owner.clone());
        }
    }
    (Visibility::Missing, overlays)
}

/// 按列表前后顺序（前 = 上层）判定。
pub fn classify(wins: &[WinInfo], chrome_pid: i32, region: PtRect) -> Visibility {
    classify_with_overlays(wins, chrome_pid, region).0
}

/// 桌面当前常驻的高 layer（> 0）非忽略可见窗口名单（去重，按前后顺序）：供 `doctor` 录屏检查提前告警。
pub fn persistent_overlay_owners(wins: &[WinInfo], display: Option<DisplayInfo>) -> Vec<String> {
    let mut owners = Vec::new();
    for w in wins {
        if w.layer <= 0
            || w.alpha.is_nan()
            || w.alpha <= 0.01
            || !w.bounds.is_finite()
            || w.bounds.w < 50.0
            || w.bounds.h < 50.0
            || w.owner.is_empty()
            || IGNORED_OWNERS.contains(&w.owner.as_str())
        {
            continue;
        }
        if let Some(d) = display {
            if !intersects(&w.bounds, &d.bounds_pt) {
                continue;
            }
        }
        if !owners.contains(&w.owner) {
            owners.push(w.owner.clone());
        }
    }
    owners
}

/// 录制启动时按 `pid` + 录制开始时的主窗口外框锁定目标主窗口的 `CGWindowID`（忽略同 PID 的气泡 / 辅助小窗）。
pub fn pick_target_window_id(wins: &[WinInfo], chrome_pid: i32, frame: PtRect) -> Option<u32> {
    wins.iter()
        .find(|w| {
            w.window_id != 0
                && w.pid == chrome_pid
                && w.layer == 0
                && w.alpha > 0.01
                && w.bounds.is_finite()
                && same_frame(&w.bounds, &frame)
        })
        .map(|w| w.window_id)
}

/// 按锁定的 `CGWindowID` 查找 Chrome 主窗口外框；已锁定 ID 时只跟踪该主窗口，忽略同 PID 的气泡 / 辅助小窗；
/// 未锁定（如单测未指定 window_id）时退化为 [`chrome_window`]。
pub fn chrome_window_for_id(
    wins: &[WinInfo],
    chrome_pid: i32,
    region: PtRect,
    target_id: Option<u32>,
) -> Option<PtRect> {
    if let Some(id) = target_id.filter(|id| *id != 0) {
        return wins
            .iter()
            .find(|w| {
                w.window_id == id && w.pid == chrome_pid && w.alpha > 0.01 && w.bounds.is_finite()
            })
            .map(|w| w.bounds);
    }
    chrome_window(wins, chrome_pid, region)
}

/// Chrome 自己 z 序最前、与录制区域相交的普通窗口（0 层、不透明）的外框；没有为 None（D14 ② 窗口外框跟踪）。
/// `wins` 按从前到后排列（CGWindowList）；每个用例开始时用例窗口都被带到前台，所以它就是最前的那个。
/// 不按「尺寸最接近录制区域」挑（审查复审 N1）：用例窗口改了尺寸时，后面与录制区域完全重合的空闲
/// about:blank 窗口会被误选，尺寸变化就检测不到。Chrome 的气泡窗口若在最前，会被当成尺寸变化而删视频（误删但安全）
pub fn chrome_window(wins: &[WinInfo], chrome_pid: i32, region: PtRect) -> Option<PtRect> {
    wins.iter()
        .find(|w| {
            w.pid == chrome_pid
                && w.layer == 0
                && w.alpha > 0.01
                && w.bounds.is_finite()
                && intersects(&w.bounds, &region)
        })
        .map(|w| w.bounds)
}

/// 外框与录制开始时的外框在 1 点以内视为没动
fn same_frame(a: &PtRect, b: &PtRect) -> bool {
    (a.x - b.x).abs() <= 1.0
        && (a.y - b.y).abs() <= 1.0
        && (a.w - b.w).abs() <= 1.0
        && (a.h - b.h).abs() <= 1.0
}

/// Chrome 窗口外框样本 → 偏离 `expected`（录制开始时的窗口外框）的区间：同一外框的连续样本合并，止点 = 最后样本 + 周期；
/// 找不到窗口的样本不算偏离（已作为「missing」遮挡记录）
pub fn merge_moves(
    samples: &[(u64, Option<PtRect>)],
    expected: PtRect,
    period_ms: u64,
) -> Vec<WindowMove> {
    let mut out: Vec<WindowMove> = vec![];
    let mut open: Option<WindowMove> = None;
    for (t, b) in samples {
        let moved = b.filter(|b| !same_frame(b, &expected));
        match (&mut open, moved) {
            (Some(m), Some(b)) if same_frame(&m.window_pt, &b) => m.end_wall_ms = t + period_ms,
            (_, Some(b)) => {
                out.extend(open.take());
                open = Some(WindowMove {
                    start_wall_ms: *t,
                    end_wall_ms: t + period_ms,
                    window_pt: b,
                });
            }
            (_, None) => out.extend(open.take()),
        }
    }
    out.extend(open);
    out
}

fn kind_of(v: &Visibility) -> Option<OcclusionKind> {
    match v {
        Visibility::Clear => None,
        Visibility::NotFrontmost => Some(OcclusionKind::NotFrontmost),
        Visibility::Occluded(_) => Some(OcclusionKind::Occluded),
        Visibility::Missing => Some(OcclusionKind::Missing),
    }
}

/// 同类连续样本合并为区间；Clear 不产出区间；区间止 = 最后一个同类样本时刻 + period。
/// `by` 为区间内出现过的遮挡者并集（按首次出现顺序）。
pub fn merge_samples(samples: &[(u64, Visibility)], period_ms: u64) -> Vec<OcclusionWall> {
    let mut out: Vec<OcclusionWall> = Vec::new();
    let mut open = false;
    for (t, v) in samples {
        let Some(kind) = kind_of(v) else {
            open = false;
            continue;
        };
        let by: &[String] = match v {
            Visibility::Occluded(b) => b,
            _ => &[],
        };
        match out.last_mut() {
            Some(last) if open && last.kind == kind => {
                last.end_wall_ms = t + period_ms;
                for b in by {
                    if !last.by.contains(b) {
                        last.by.push(b.clone());
                    }
                }
            }
            _ => {
                out.push(OcclusionWall {
                    start_wall_ms: *t,
                    end_wall_ms: t + period_ms,
                    kind,
                    by: by.to_vec(),
                });
                open = true;
            }
        }
    }
    out
}

// ───────────────────────── 采样器 ─────────────────────────

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 后台按周期采样窗口列表；仅在 `set_active(true)` 期间记样本
pub struct OcclusionSampler {
    active: Arc<AtomicBool>,
    stop_tx: mpsc::Sender<()>,
    handle: Option<JoinHandle<Samples>>,
    period_ms: u64,
    /// 录制开始时的窗口外框：偏离它即窗口移动
    frame: PtRect,
}

/// 采样线程的结果：遮挡判定、Chrome 主窗口外框与系统局部通知浮层名单
type Samples = (
    Vec<(u64, Visibility)>,
    Vec<(u64, Option<PtRect>)>,
    Vec<String>,
);

impl OcclusionSampler {
    /// `region`：录制区域（页面内容区），判定遮挡、找 Chrome 窗口；`frame`：录制开始时的窗口外框，检测窗口移动
    pub fn start(chrome_pid: i32, region: PtRect, frame: PtRect, period: Duration) -> Self {
        Self::start_with(window_list, chrome_pid, region, frame, period)
    }

    /// 采样函数可注入（单测用）
    pub fn start_with(
        sample: fn() -> Vec<WinInfo>,
        chrome_pid: i32,
        region: PtRect,
        frame: PtRect,
        period: Duration,
    ) -> Self {
        let active = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let flag = active.clone();
        // 录制启动时即尝试锁定目标主窗口 CGWindowID（后续忽略同 PID 的气泡 / 辅助小窗）
        let initial_target_id = pick_target_window_id(&sample(), chrome_pid, frame);
        let handle = std::thread::spawn(move || {
            let mut samples: Vec<(u64, Visibility)> = Vec::new();
            let mut frames: Vec<(u64, Option<PtRect>)> = Vec::new();
            let mut overlays: Vec<String> = Vec::new();
            let mut target_id = initial_target_id;
            let mut was_active = false;
            loop {
                if flag.load(Ordering::SeqCst) {
                    let now = now_ms();
                    let wins = sample();
                    if target_id.is_none() {
                        target_id = pick_target_window_id(&wins, chrome_pid, frame);
                    }
                    let (vis, ov) = classify_with_overlays(&wins, chrome_pid, region);
                    for owner in ov {
                        if !overlays.contains(&owner) {
                            overlays.push(owner);
                        }
                    }
                    samples.push((now, vis));
                    frames.push((
                        now,
                        chrome_window_for_id(&wins, chrome_pid, region, target_id),
                    ));
                    was_active = true;
                } else if was_active {
                    // 非活动期间不采样：落一个 Clear 把前后的区间隔开，避免跨用例合并
                    samples.push((now_ms(), Visibility::Clear));
                    was_active = false;
                }
                match stop_rx.recv_timeout(period) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    _ => break,
                }
            }
            (samples, frames, overlays)
        });
        Self {
            active,
            stop_tx,
            handle: Some(handle),
            period_ms: period.as_millis() as u64,
            frame,
        }
    }

    pub fn set_active(&self, on: bool) {
        self.active.store(on, Ordering::SeqCst);
    }

    /// 线程退出并合并
    pub fn stop(self) -> Vec<OcclusionWall> {
        self.stop_full().0
    }

    /// 线程退出并合并：遮挡区间与 Chrome 窗口外框偏离录制区域的区间
    pub fn stop_full(self) -> (Vec<OcclusionWall>, Vec<WindowMove>) {
        let (occlusions, moves, _) = self.stop_detailed();
        (occlusions, moves)
    }

    /// 线程退出并合并：遮挡区间、Chrome 主窗口外框偏离录制区域的区间、以及检测到的系统局部通知浮层名单
    pub fn stop_detailed(mut self) -> (Vec<OcclusionWall>, Vec<WindowMove>, Vec<String>) {
        let _ = self.stop_tx.send(());
        let (samples, frames, overlays) = self
            .handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        (
            merge_samples(&samples, self.period_ms),
            merge_moves(&frames, self.frame, self.period_ms),
            overlays,
        )
    }
}

impl Drop for OcclusionSampler {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ───────────────────────── 系统调用 ─────────────────────────

/// 主显示器的点边界与物理像素尺寸
#[cfg(target_os = "macos")]
pub fn main_display() -> Option<DisplayInfo> {
    use objc2_core_graphics::{
        CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID,
    };
    let id = CGMainDisplayID();
    let b = CGDisplayBounds(id);
    let mode = CGDisplayCopyDisplayMode(id)?;
    let pw = CGDisplayMode::pixel_width(Some(&mode));
    let ph = CGDisplayMode::pixel_height(Some(&mode));
    if pw == 0 || ph == 0 {
        return None;
    }
    let bounds_pt = PtRect {
        x: b.origin.x,
        y: b.origin.y,
        w: b.size.width,
        h: b.size.height,
    };
    (bounds_pt.is_finite() && bounds_pt.w > 0.0 && bounds_pt.h > 0.0).then_some(DisplayInfo {
        bounds_pt,
        pixel_w: pw as u32,
        pixel_h: ph as u32,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn main_display() -> Option<DisplayInfo> {
    None
}

/// 屏幕录制权限（只查询，不弹窗）
#[cfg(target_os = "macos")]
pub fn screen_capture_allowed() -> Option<bool> {
    Some(objc2_core_graphics::CGPreflightScreenCaptureAccess())
}

#[cfg(not(target_os = "macos"))]
pub fn screen_capture_allowed() -> Option<bool> {
    None
}

/// D20：`CGWindowListCopyWindowInfo(OnScreenOnly | ExcludeDesktopElements)`，按前后顺序。
/// 只读 owner pid / layer / alpha / bounds / owner name，不读窗口标题。
#[cfg(target_os = "macos")]
pub fn window_list() -> Vec<WinInfo> {
    use objc2_core_foundation::{CFDictionary, CFNumber, CFNumberType, CFString, CGRect};
    use objc2_core_graphics::{
        kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowNumber, kCGWindowOwnerName,
        kCGWindowOwnerPID, CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo,
        CGWindowListOption,
    };
    use std::ffi::c_void;

    let opt = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(arr) = CGWindowListCopyWindowInfo(opt, 0) else {
        return Vec::new();
    };
    let n = arr.count();
    let mut out = Vec::with_capacity(n.max(0) as usize);
    for i in 0..n {
        // SAFETY: 数组元素是 CFDictionary（CGWindowListCopyWindowInfo 的文档契约）；
        // 字典值的类型按各键的文档断言：pid / layer 为 CFNumber，alpha 为 CFNumber，bounds 为 CFDictionary，owner 为 CFString。
        unsafe {
            let dp = arr.value_at_index(i) as *const CFDictionary;
            let Some(d) = dp.as_ref() else { continue };
            let get = |key: &CFString| -> *const c_void {
                d.value(key as *const CFString as *const c_void)
            };
            let num = |p: *const c_void, ty: CFNumberType, buf: *mut c_void| -> bool {
                match (p as *const CFNumber).as_ref() {
                    Some(n) => n.value(ty, buf),
                    None => false,
                }
            };
            let mut window_id: i32 = 0;
            let mut pid: i32 = 0;
            let mut layer: i32 = 0;
            let mut alpha: f64 = 1.0;
            if !num(
                get(kCGWindowOwnerPID),
                CFNumberType::IntType,
                &mut pid as *mut i32 as *mut c_void,
            ) {
                continue;
            }
            num(
                get(kCGWindowNumber),
                CFNumberType::IntType,
                &mut window_id as *mut i32 as *mut c_void,
            );
            num(
                get(kCGWindowLayer),
                CFNumberType::IntType,
                &mut layer as *mut i32 as *mut c_void,
            );
            num(
                get(kCGWindowAlpha),
                CFNumberType::Float64Type,
                &mut alpha as *mut f64 as *mut c_void,
            );
            let mut r = CGRect::default();
            let bd = (get(kCGWindowBounds) as *const CFDictionary).as_ref();
            if !CGRectMakeWithDictionaryRepresentation(bd, &mut r) {
                continue;
            }
            let owner = (get(kCGWindowOwnerName) as *const CFString)
                .as_ref()
                .map(|s| s.to_string())
                .unwrap_or_default();
            out.push(WinInfo {
                window_id: u32::try_from(window_id).unwrap_or(0),
                pid,
                layer,
                alpha,
                bounds: PtRect {
                    x: r.origin.x,
                    y: r.origin.y,
                    w: r.size.width,
                    h: r.size.height,
                },
                owner,
            });
        }
    }
    out
}

#[cfg(not(target_os = "macos"))]
pub fn window_list() -> Vec<WinInfo> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn pt(x: f64, y: f64, w: f64, h: f64) -> PtRect {
        PtRect { x, y, w, h }
    }
    fn disp(w: f64, h: f64, pw: u32, ph: u32) -> DisplayInfo {
        DisplayInfo {
            bounds_pt: pt(0.0, 0.0, w, h),
            pixel_w: pw,
            pixel_h: ph,
        }
    }
    fn px(x: u32, y: u32, w: u32, h: u32) -> PxRect {
        PxRect { x, y, w, h }
    }

    #[test]
    fn scale_of_retina_plain_fractional() {
        assert_eq!(scale_of(&disp(1512.0, 982.0, 3024, 1964)), 2.0);
        assert_eq!(scale_of(&disp(1920.0, 1080.0, 1920, 1080)), 1.0);
        assert_eq!(scale_of(&disp(1710.0, 1107.0, 3420, 2214)), 2.0);
        let s = scale_of(&disp(1440.0, 900.0, 2880, 1800));
        assert_eq!(s, 2.0);
        let f = scale_of(&disp(1000.0, 600.0, 1500, 900));
        assert!((f - 1.5).abs() < 1e-9);
        // 退化输入不产生 NaN / inf
        assert_eq!(scale_of(&disp(0.0, 0.0, 100, 100)), 1.0);
        assert_eq!(scale_of(&disp(f64::NAN, 1.0, 100, 100)), 1.0);
    }

    #[test]
    fn crop_px_retina_window() {
        let d = disp(1512.0, 982.0, 3024, 1964);
        // 点 (100,50) 800x600 → 像素 (200,100) 1600x1200
        assert_eq!(
            crop_px(pt(100.0, 50.0, 800.0, 600.0), &d),
            Some(px(200, 100, 1600, 1200))
        );
    }

    #[test]
    fn crop_px_scale_one() {
        let d = disp(1920.0, 1080.0, 1920, 1080);
        assert_eq!(
            crop_px(pt(10.0, 20.0, 800.0, 600.0), &d),
            Some(px(10, 20, 800, 600))
        );
    }

    #[test]
    fn crop_px_fractional_scale_floors_each_to_even() {
        // 缩放 1.5：x=101*1.5=151.5→150，w=801*1.5=1201.5→1200
        let d = disp(1000.0, 600.0, 1500, 900);
        assert_eq!(
            crop_px(pt(101.0, 51.0, 801.0, 401.0), &d),
            Some(px(150, 76, 1200, 600))
        );
    }

    #[test]
    fn crop_px_odd_alignment() {
        let d = disp(1920.0, 1080.0, 1920, 1080);
        assert_eq!(
            crop_px(pt(11.0, 13.0, 801.0, 601.0), &d),
            Some(px(10, 12, 800, 600))
        );
    }

    #[test]
    fn crop_px_clips_to_display_bottom_right() {
        let d = disp(1000.0, 800.0, 2000, 1600);
        // 窗口 (900,700) 400x400，只剩 100x100 点在屏内 → 200x200 像素
        assert_eq!(
            crop_px(pt(900.0, 700.0, 400.0, 400.0), &d),
            Some(px(1800, 1400, 200, 200))
        );
    }

    #[test]
    fn crop_px_clips_negative_origin_and_display_offset() {
        let mut d = disp(1000.0, 800.0, 1000, 800);
        d.bounds_pt.x = 100.0;
        // 窗口左边在显示器外 50 点
        assert_eq!(
            crop_px(pt(50.0, 10.0, 300.0, 100.0), &d),
            Some(px(0, 10, 250, 100))
        );
    }

    #[test]
    fn crop_px_outside_or_tiny_or_nonfinite_is_none() {
        let d = disp(1000.0, 800.0, 1000, 800);
        assert_eq!(crop_px(pt(1000.0, 0.0, 100.0, 100.0), &d), None); // 刚好贴边外
        assert_eq!(crop_px(pt(-500.0, -500.0, 100.0, 100.0), &d), None);
        assert_eq!(crop_px(pt(10.0, 10.0, 1.0, 100.0), &d), None); // 宽不足 2 px
        assert_eq!(crop_px(pt(f64::NAN, 0.0, 100.0, 100.0), &d), None);
        assert_eq!(crop_px(pt(0.0, 0.0, f64::INFINITY, 100.0), &d), None);
    }

    #[test]
    fn output_size_examples() {
        assert_eq!(output_size(px(0, 0, 1600, 1200), 1280), (1280, 960));
        assert_eq!(output_size(px(0, 0, 800, 600), 1280), (800, 600)); // 不放大
                                                                       // 1710 点 ↔ 3420 像素：裁剪宽 3420 → 输出 1280，高 2214*1280/3420=828.6→829→828
        assert_eq!(output_size(px(0, 0, 3420, 2214), 1280), (1280, 828));
        // 奇数 max_width 取偶数
        assert_eq!(output_size(px(0, 0, 1600, 1200), 1001), (1000, 750));
        assert_eq!(output_size(px(0, 0, 0, 0), 1280), (2, 2));
        // 裁决：先四舍五入再向下取偶数（2000*1280/3000=853.33→853→852），与 Task 4 fit_long_side 一致
        assert_eq!(output_size(px(0, 0, 3000, 2000), 1280), (1280, 852));
    }

    /// 窗口外框 (100,50) 800×600 点；标签栏 / 工具栏占 80 点，内容区（视口）(100,130) 800×520 点。
    /// 录制区域是内容区：裁剪 (200,260) 1600×1040 px，输出 800×520，比例 0.5
    fn geom() -> CaptureGeometry {
        let display = disp(1512.0, 982.0, 3024, 1964);
        let window_pt = pt(100.0, 50.0, 800.0, 600.0);
        let content = pt(100.0, 130.0, 800.0, 520.0);
        let crop = crop_px(content, &display).unwrap();
        assert_eq!(crop, px(200, 260, 1600, 1040));
        CaptureGeometry {
            window_pt,
            content_origin_pt: (content.x, content.y),
            display,
            crop_px: crop,
            out: output_size(crop, 800),
        }
    }

    #[test]
    fn viewport_rect_maps_to_expected_pixels() {
        let g = geom();
        assert_eq!(g.out, (800, 520));
        // 视口 (10,20) 100x40 → 屏幕点 (110,150) → 像素 (220,300) → 减裁剪原点 (200,260) = (20,40) → ×0.5 = (10,20)，
        // 尺寸 200x80 → 100x40：裁剪从内容区原点开始，视口坐标与成片坐标只差缩放
        let r = Rect {
            x: 10.0,
            y: 20.0,
            w: 100.0,
            h: 40.0,
        };
        assert_eq!(
            viewport_rect_to_output(&r, &g, 0),
            Some(px(10, 20, 100, 40))
        );
        // 外扩 6 px
        assert_eq!(viewport_rect_to_output(&r, &g, 6), Some(px(4, 14, 112, 52)));
    }

    #[test]
    fn viewport_rect_padding_clamped_to_frame() {
        let g = geom();
        // 贴左上角
        let r = Rect {
            x: 0.0,
            y: -80.0,
            w: 20.0,
            h: 90.0,
        };
        let got = viewport_rect_to_output(&r, &g, 6).unwrap();
        assert_eq!((got.x, got.y), (0, 0));
        // 贴右下角：视口右下 (800,520)，外扩后裁到 800x520
        let r = Rect {
            x: 790.0,
            y: 510.0,
            w: 10.0,
            h: 10.0,
        };
        let got = viewport_rect_to_output(&r, &g, 6).unwrap();
        assert_eq!((got.x + got.w, got.y + got.h), (800, 520), "{got:?}");
    }

    #[test]
    fn viewport_rect_outside_or_nonfinite_is_none() {
        let g = geom();
        let far = Rect {
            x: 5000.0,
            y: 5000.0,
            w: 10.0,
            h: 10.0,
        };
        assert_eq!(viewport_rect_to_output(&far, &g, 6), None);
        let nan = Rect {
            x: f64::NAN,
            y: 0.0,
            w: 10.0,
            h: 10.0,
        };
        assert_eq!(viewport_rect_to_output(&nan, &g, 6), None);
        let mut bad = g;
        bad.content_origin_pt = (f64::INFINITY, 0.0);
        let r = Rect {
            x: 1.0,
            y: 1.0,
            w: 10.0,
            h: 10.0,
        };
        assert_eq!(viewport_rect_to_output(&r, &bad, 0), None);
    }

    fn win(pid: i32, owner: &str, layer: i32, alpha: f64, b: PtRect) -> WinInfo {
        WinInfo {
            window_id: 0,
            pid,
            layer,
            alpha,
            bounds: b,
            owner: owner.to_string(),
        }
    }
    const CHROME: i32 = 100;
    fn region() -> PtRect {
        pt(100.0, 100.0, 800.0, 600.0)
    }
    fn chrome_win() -> WinInfo {
        win(
            CHROME,
            "Google Chrome",
            0,
            1.0,
            pt(100.0, 100.0, 800.0, 600.0),
        )
    }

    #[test]
    fn classify_table() {
        let other_over = win(200, "Notes", 0, 1.0, pt(300.0, 300.0, 200.0, 200.0));
        let other_away = win(201, "Mail", 0, 1.0, pt(2000.0, 0.0, 200.0, 200.0));
        let ghost = win(202, "Overlay", 0, 0.0, pt(0.0, 0.0, 3000.0, 3000.0));
        let dock = win(300, "Dock", 20, 1.0, pt(0.0, 0.0, 3000.0, 3000.0));
        let chrome_popup = win(
            CHROME,
            "Google Chrome",
            3,
            1.0,
            pt(200.0, 200.0, 100.0, 100.0),
        );
        let cases: Vec<(&str, Vec<WinInfo>, Visibility)> = vec![
            (
                "无遮挡",
                vec![chrome_win(), other_away.clone()],
                Visibility::Clear,
            ),
            (
                "他人窗口在上且相交",
                vec![other_over.clone(), chrome_win()],
                Visibility::Occluded(vec!["Notes".into()]),
            ),
            (
                "他人窗口在下不算遮挡",
                vec![chrome_win(), other_over.clone()],
                Visibility::Clear,
            ),
            (
                "遮挡者去重且保持顺序",
                vec![
                    other_over.clone(),
                    win(203, "Notes", 0, 1.0, pt(310.0, 310.0, 50.0, 50.0)),
                    win(204, "Slack", 0, 1.0, pt(320.0, 320.0, 50.0, 50.0)),
                    chrome_win(),
                ],
                Visibility::Occluded(vec!["Notes".into(), "Slack".into()]),
            ),
            (
                "Chrome 自己的弹出窗口在上",
                vec![chrome_popup, chrome_win()],
                Visibility::Clear,
            ),
            (
                "透明窗口被跳过",
                vec![ghost, chrome_win()],
                Visibility::Clear,
            ),
            (
                "忽略名单内的覆盖层被跳过",
                vec![dock, chrome_win()],
                Visibility::Clear,
            ),
            (
                "Chrome 不在列表",
                vec![other_over.clone(), other_away.clone()],
                Visibility::Missing,
            ),
            ("空列表", vec![], Visibility::Missing),
            (
                "Chrome 窗口不与区域相交",
                vec![win(
                    CHROME,
                    "Google Chrome",
                    0,
                    1.0,
                    pt(5000.0, 0.0, 10.0, 10.0),
                )],
                Visibility::Missing,
            ),
            (
                "最前窗口不是 Chrome 且不相交 → 不在最前",
                vec![other_away, chrome_win()],
                Visibility::NotFrontmost,
            ),
        ];
        for (name, wins, want) in cases {
            assert_eq!(classify(&wins, CHROME, region()), want, "{name}");
        }
    }

    fn s(t: u64, v: Visibility) -> (u64, Visibility) {
        (t, v)
    }
    fn wall(a: u64, b: u64, kind: OcclusionKind, by: &[&str]) -> OcclusionWall {
        OcclusionWall {
            start_wall_ms: a,
            end_wall_ms: b,
            kind,
            by: by.iter().map(|x| x.to_string()).collect(),
        }
    }

    #[test]
    fn merge_samples_cases() {
        use Visibility::*;
        assert!(merge_samples(&[], 250).is_empty());
        assert!(merge_samples(&[s(0, Clear), s(250, Clear)], 250).is_empty());
        // 抖动：Clear 把两段隔开
        let v = vec![
            s(0, Occluded(vec!["A".into()])),
            s(250, Occluded(vec!["A".into(), "B".into()])),
            s(500, Clear),
            s(750, Occluded(vec!["A".into()])),
        ];
        assert_eq!(
            merge_samples(&v, 250),
            vec![
                wall(0, 500, OcclusionKind::Occluded, &["A", "B"]),
                wall(750, 1000, OcclusionKind::Occluded, &["A"]),
            ]
        );
        // 不同类相邻：各自成段
        let v = vec![s(0, NotFrontmost), s(250, Missing), s(500, Missing)];
        assert_eq!(
            merge_samples(&v, 250),
            vec![
                wall(0, 250, OcclusionKind::NotFrontmost, &[]),
                wall(250, 750, OcclusionKind::Missing, &[]),
            ]
        );
        // 首尾开区间：从第一个样本就遮挡、到最后一个样本仍遮挡
        let v = vec![s(1000, Missing), s(1250, Missing)];
        assert_eq!(
            merge_samples(&v, 250),
            vec![wall(1000, 1500, OcclusionKind::Missing, &[])]
        );
    }

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn fake_list() -> Vec<WinInfo> {
        // 偶数次调用被遮挡，奇数次干净
        let n = CALLS.fetch_add(1, Ordering::SeqCst);
        let chrome = win(
            CHROME,
            "Google Chrome",
            0,
            1.0,
            pt(100.0, 100.0, 800.0, 600.0),
        );
        if n.is_multiple_of(2) {
            vec![
                win(200, "Notes", 0, 1.0, pt(300.0, 300.0, 50.0, 50.0)),
                chrome,
            ]
        } else {
            vec![chrome]
        }
    }
    fn always_occluded() -> Vec<WinInfo> {
        vec![
            win(200, "Notes", 0, 1.0, pt(300.0, 300.0, 50.0, 50.0)),
            win(
                CHROME,
                "Google Chrome",
                0,
                1.0,
                pt(100.0, 100.0, 800.0, 600.0),
            ),
        ]
    }

    #[test]
    fn sampler_inactive_records_nothing() {
        let sm = OcclusionSampler::start_with(
            always_occluded,
            CHROME,
            region(),
            region(),
            Duration::from_millis(10),
        );
        std::thread::sleep(Duration::from_millis(80));
        assert!(sm.stop().is_empty());
    }

    #[test]
    fn sampler_records_only_while_active_and_separates_spans() {
        let sm = OcclusionSampler::start_with(
            always_occluded,
            CHROME,
            region(),
            region(),
            Duration::from_millis(10),
        );
        sm.set_active(true);
        std::thread::sleep(Duration::from_millis(100));
        sm.set_active(false);
        std::thread::sleep(Duration::from_millis(60));
        sm.set_active(true);
        std::thread::sleep(Duration::from_millis(100));
        let walls = sm.stop();
        assert_eq!(walls.len(), 2, "{walls:?}");
        assert!(walls
            .iter()
            .all(|w| w.kind == OcclusionKind::Occluded && w.by == ["Notes"]));
        assert!(walls[0].end_wall_ms <= walls[1].start_wall_ms);
    }

    #[test]
    fn sampler_alternating_list_yields_multiple_intervals() {
        CALLS.store(0, Ordering::SeqCst);
        let sm = OcclusionSampler::start_with(
            fake_list,
            CHROME,
            region(),
            region(),
            Duration::from_millis(10),
        );
        sm.set_active(true);
        std::thread::sleep(Duration::from_millis(150));
        let walls = sm.stop();
        assert!(walls.len() >= 3, "{walls:?}");
        assert!(walls.iter().all(|w| w.by == ["Notes"]));
    }

    /// 录制区域是内容区（窗口外框之内、标签栏 / 地址栏之下）：遮挡按内容区判定，窗口移动按外框判定。
    /// 窗口没动时不能因为「外框 ≠ 内容区」被当成移动；只盖住标签栏的窗口不算遮挡
    fn chrome_at_frame_with_toolbar_cover() -> Vec<WinInfo> {
        vec![
            // 浮在最上层、只盖住窗口顶部标签栏 / 地址栏（y 33..93）的面板，不碰内容区
            win(200, "Notes", 3, 1.0, pt(0.0, 33.0, 400.0, 60.0)),
            win(
                CHROME,
                "Google Chrome",
                0,
                1.0,
                pt(0.0, 33.0, 1280.0, 887.0),
            ),
        ]
    }

    #[test]
    fn sampler_judges_occlusion_on_content_and_moves_on_frame() {
        let frame = pt(0.0, 33.0, 1280.0, 887.0);
        let content = pt(0.0, 120.0, 1280.0, 800.0);
        let sm = OcclusionSampler::start_with(
            chrome_at_frame_with_toolbar_cover,
            CHROME,
            content,
            frame,
            Duration::from_millis(10),
        );
        sm.set_active(true);
        std::thread::sleep(Duration::from_millis(80));
        let (occlusions, moves) = sm.stop_full();
        assert!(moves.is_empty(), "窗口没动：{moves:?}");
        assert!(
            occlusions.is_empty(),
            "只盖住地址栏不算遮挡：{occlusions:?}"
        );
    }

    #[test]
    fn sampler_stop_returns_promptly_with_long_period() {
        let sm = OcclusionSampler::start_with(
            always_occluded,
            CHROME,
            region(),
            region(),
            Duration::from_secs(30),
        );
        let t = std::time::Instant::now();
        let _ = sm.stop();
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_main_display_and_window_list() {
        let d = main_display().expect("main display");
        assert!(scale_of(&d) >= 1.0, "{d:?}");
        assert!(d.bounds_pt.is_finite());
        let wins = window_list(); // 不断言内容，只要不 panic
        assert!(wins.iter().all(|w| w.bounds.is_finite()));
        assert!(screen_capture_allowed().is_some());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_returns_none_or_empty() {
        assert!(main_display().is_none());
        assert!(screen_capture_allowed().is_none());
        assert!(window_list().is_empty());
    }

    fn cwin(pid: i32, layer: i32, alpha: f64, b: (f64, f64, f64, f64)) -> WinInfo {
        WinInfo {
            window_id: 0,
            pid,
            layer,
            alpha,
            bounds: PtRect {
                x: b.0,
                y: b.1,
                w: b.2,
                h: b.3,
            },
            owner: format!("app{pid}"),
        }
    }

    /// Chrome 窗口外框：取 Chrome 自己最上面、与录制区域相交的普通窗口；透明、非 0 层、不相交的跳过
    #[test]
    fn chrome_window_picks_topmost_intersecting_chrome_window() {
        let region = PtRect {
            x: 0.0,
            y: 33.0,
            w: 1280.0,
            h: 887.0,
        };
        let wins = vec![
            cwin(7, 0, 1.0, (0.0, 0.0, 500.0, 500.0)),
            cwin(42, 3, 1.0, (0.0, 33.0, 300.0, 300.0)),
            cwin(42, 0, 0.0, (0.0, 33.0, 1280.0, 887.0)),
            cwin(42, 0, 1.0, (2000.0, 0.0, 100.0, 100.0)),
            cwin(42, 0, 1.0, (10.0, 43.0, 1280.0, 887.0)),
            cwin(42, 0, 1.0, (0.0, 33.0, 1280.0, 887.0)),
        ];
        assert_eq!(
            chrome_window(&wins, 42, region),
            Some(PtRect {
                x: 10.0,
                y: 43.0,
                w: 1280.0,
                h: 887.0
            })
        );
        assert_eq!(chrome_window(&wins[..4], 42, region), None);
    }

    /// 审查复审 N1：空闲 about:blank 窗口（D8 摆在同一位置）与用例窗口完全重合时取最前的用例窗口；
    /// 用例窗口改了尺寸时取到的是改后的尺寸（能检测到变化），不会被后面那个与录制区域完全一致的空闲窗口掩盖
    #[test]
    fn chrome_window_prefers_frontmost_case_window_over_idle_window() {
        let region = PtRect {
            x: 0.0,
            y: 33.0,
            w: 1280.0,
            h: 887.0,
        };
        let idle = cwin(42, 0, 1.0, (0.0, 33.0, 1280.0, 887.0));
        let case = cwin(42, 0, 1.0, (0.0, 33.0, 1280.0, 887.0));
        assert_eq!(
            chrome_window(&[case.clone(), idle.clone()], 42, region),
            Some(region)
        );
        let resized = cwin(42, 0, 1.0, (0.0, 33.0, 1000.0, 700.0));
        let got = chrome_window(&[resized, idle], 42, region).unwrap();
        assert_eq!((got.w, got.h), (1000.0, 700.0));
        // 尺寸变化进入偏离区间（调用方据此按 mask_failed 删除视频）
        let moves = merge_moves(&[(1_000, Some(got))], region, 250);
        assert_eq!(moves.len(), 1, "{moves:?}");
    }

    /// 窗口外框偏离录制区域的样本合并成区间（同一外框连续合并，止点 = 最后样本 + 周期）；
    /// 1 点以内的抖动不算偏离；找不到窗口的样本不算偏离（那是「missing」遮挡）
    #[test]
    fn merge_moves_cases() {
        let at = |x: f64, y: f64, w: f64| Some(PtRect { x, y, w, h: 887.0 });
        let home = at(0.0, 33.0, 1280.0).unwrap();
        let samples = vec![
            (1_000, at(0.0, 33.0, 1280.0)),
            (1_250, at(0.5, 33.0, 1280.0)),
            (1_500, at(0.0, 73.0, 1280.0)),
            (1_750, at(0.0, 73.0, 1280.0)),
            (2_000, None),
            (2_250, at(0.0, 33.0, 1280.0)),
            (2_500, at(0.0, 33.0, 1000.0)),
        ];
        let moves = merge_moves(&samples, home, 250);
        assert_eq!(
            moves,
            vec![
                WindowMove {
                    start_wall_ms: 1_500,
                    end_wall_ms: 2_000,
                    window_pt: at(0.0, 73.0, 1280.0).unwrap()
                },
                WindowMove {
                    start_wall_ms: 2_500,
                    end_wall_ms: 2_750,
                    window_pt: at(0.0, 33.0, 1000.0).unwrap()
                },
            ]
        );
        assert!(merge_moves(&samples[..2], home, 250).is_empty());
    }

    #[test]
    fn target_window_id_ignores_chrome_auxiliary_popup() {
        let home = pt(0.0, 33.0, 1280.0, 847.0);
        let content = pt(0.0, 120.0, 1280.0, 760.0);
        let main_win = WinInfo {
            window_id: 1001,
            pid: CHROME,
            layer: 0,
            alpha: 1.0,
            bounds: home,
            owner: "Google Chrome Dev".into(),
        };
        let aux_popup = WinInfo {
            window_id: 1002,
            pid: CHROME,
            layer: 0,
            alpha: 1.0,
            bounds: pt(900.0, 140.0, 358.0, 126.0),
            owner: "Google Chrome Dev".into(),
        };
        let target = pick_target_window_id(std::slice::from_ref(&main_win), CHROME, home);
        assert_eq!(target, Some(1001));
        // 即使辅助小窗排在最前面，按已锁定的 window_id 仍只追踪主窗口 bounds
        let got = chrome_window_for_id(
            &[aux_popup.clone(), main_win.clone()],
            CHROME,
            content,
            target,
        );
        assert_eq!(got, Some(home));
        // 若主窗口真的改了尺寸，按 window_id 依然能准确检测到
        let mut resized = main_win;
        resized.bounds.w = 1000.0;
        let got_resized =
            chrome_window_for_id(&[aux_popup, resized.clone()], CHROME, content, target);
        assert_eq!(got_resized, Some(resized.bounds));
    }

    #[test]
    fn system_local_overlay_warns_without_occluding_but_large_overlay_still_occludes() {
        let content = pt(0.0, 120.0, 1280.0, 760.0);
        let chrome = win(CHROME, "Google Chrome", 0, 1.0, content);
        let notif_local = win(
            500,
            "UserNotificationCenter",
            8,
            1.0,
            pt(755.0, 113.0, 410.0, 342.0),
        );
        let (vis, overlays) =
            classify_with_overlays(&[notif_local, chrome.clone()], CHROME, content);
        assert_eq!(vis, Visibility::Clear);
        assert_eq!(overlays, vec!["UserNotificationCenter".to_string()]);

        // 覆盖 >= 50% 录制区域的系统弹窗仍按 Occluded 处理
        let notif_large = win(
            500,
            "UserNotificationCenter",
            8,
            1.0,
            pt(0.0, 120.0, 1000.0, 600.0),
        );
        let (vis_large, overlays_large) =
            classify_with_overlays(&[notif_large, chrome], CHROME, content);
        assert_eq!(
            vis_large,
            Visibility::Occluded(vec!["UserNotificationCenter".into()])
        );
        assert!(overlays_large.is_empty());
    }

    #[test]
    fn persistent_overlay_owners_detects_high_layer_windows() {
        let d = disp(1920.0, 1080.0, 1920, 1080);
        let wins = vec![
            win(10, "Dock", 20, 1.0, pt(0.0, 1000.0, 1920.0, 80.0)),
            win(
                20,
                "UserNotificationCenter",
                8,
                1.0,
                pt(755.0, 113.0, 410.0, 342.0),
            ),
            win(30, "TinyBadge", 8, 1.0, pt(10.0, 10.0, 20.0, 20.0)),
            win(40, "Ghost", 8, 0.0, pt(100.0, 100.0, 400.0, 400.0)),
            win(50, "Google Chrome", 0, 1.0, pt(0.0, 0.0, 1280.0, 800.0)),
        ];
        assert_eq!(
            persistent_overlay_owners(&wins, Some(d)),
            vec!["UserNotificationCenter".to_string()]
        );
    }
}
