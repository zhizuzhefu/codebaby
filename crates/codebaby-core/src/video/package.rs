//! 过程包的构建与渲染：trace / md / vtt / 关键帧计划 / 时间换算 / 文本打码（纯函数，不碰文件系统与进程）
//!
//! trace 是唯一事实源；`process.md` 与 `steps.vtt` 只由 trace 事件（加 manifest）渲染，
//! 同一输入渲染两次字节相同。

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use super::*;
use crate::engine::ui::UiStepStatus;
use crate::mask::{replace_secrets, MASK};
use crate::report::{CaseReport, RunReport};

// ───────────────────────── 时间换算与格式 ─────────────────────────

/// 一段录制在时间换算里的最小信息：`[anchor, anchor + end_ms]`（墙钟毫秒）闭区间内的时刻才有视频时间
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentClock {
    pub index: usize,
    pub anchor_wall_ms: u64,
    pub end_ms: u64,
}

/// 墙钟 → 段内视频毫秒；落在 `[anchor, anchor + end_ms]` 闭区间外为 `None`
pub fn to_video_ms(wall_ms: u64, seg: &SegmentClock) -> Option<u64> {
    let off = wall_ms.checked_sub(seg.anchor_wall_ms)?;
    (off <= seg.end_ms).then_some(off)
}

/// `mm:ss.SSS`（分钟至少两位、不封顶）；`None` 写 `—`
pub fn fmt_md_time(ms: Option<u64>) -> String {
    match ms {
        None => "—".into(),
        Some(ms) => format!(
            "{:02}:{:02}.{:03}",
            ms / 60_000,
            ms / 1_000 % 60,
            ms % 1_000
        ),
    }
}

/// `hh:mm:ss.mmm`
pub fn fmt_vtt_time(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1_000 % 60,
        ms % 1_000
    )
}

/// Unix 毫秒 → `2026-12-15T02:00:03.456Z`（Hinnant civil_from_days，仓库没有日期库）
pub fn iso_utc(ms: u64) -> String {
    let days = (ms / 86_400_000) as i64;
    let rem = ms % 86_400_000;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1_000 % 60,
        rem % 1_000
    )
}

// ───────────────────────── 构建 trace ─────────────────────────

pub struct TraceInput<'a> {
    /// 已 `mask_for_export` 的报告
    pub report: &'a RunReport,
    /// 证据目录相对项目根，如 `.codebaby/runs/<id>`
    pub artifacts_rel: &'a str,
    /// 键 = `UiEvidence.dir`
    pub clocks: &'a BTreeMap<String, CaseClock>,
    pub segments: &'a [SegmentClock],
    /// 有录制器的端
    pub recorded_sides: &'a [Side],
    pub gaps: &'a [GapWall],
    pub occlusions: &'a [OcclusionWall],
    pub masks: &'a [MaskWall],
    /// `ProjectCtx.secret_values`：先于截断、转义整体替换为 `****`（D15）
    pub secret_values: &'a [String],
    /// `mask::report_secrets` 收集的凭据
    pub secrets: &'a [String],
}

/// 墙钟 → (视频毫秒, 段下标)。非录屏端、缺口内、不在任何段内都是 `(None, None)`。
/// 注意：没有时钟登记的界面用例（`estimated = true`）按估算墙钟换算，落入段内时仍会给出看似精确的值，
/// 精度只到「用例结束时刻 − 耗时 + 步骤偏移」的估算；md 的说明列会标「估算」
fn locate(wall_ms: u64, side: Side, input: &TraceInput) -> (Option<u64>, Option<usize>) {
    if !input.recorded_sides.contains(&side) {
        return (None, None);
    }
    if input
        .gaps
        .iter()
        .any(|g| g.start_wall_ms <= wall_ms && wall_ms <= g.end_wall_ms)
    {
        return (None, None);
    }
    input
        .segments
        .iter()
        .find_map(|s| to_video_ms(wall_ms, s).map(|v| (Some(v), Some(s.index))))
        .unwrap_or((None, None))
}

fn overlaps(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start <= b_end && b_start <= a_end
}

/// 最多取 `EXCERPT_CHARS` 个字符；空串为 `None`
fn excerpt(body: &str, already_truncated: bool) -> (Option<String>, bool) {
    if body.is_empty() {
        return (None, already_truncated);
    }
    let cut = body.chars().count() > EXCERPT_CHARS;
    let text: String = body.chars().take(EXCERPT_CHARS).collect();
    (Some(text), already_truncated || cut)
}

fn case_status(c: &CaseReport) -> TraceStatus {
    if c.skipped {
        TraceStatus::Skipped
    } else if c.passed {
        TraceStatus::Passed
    } else {
        TraceStatus::Failed
    }
}

/// 错误，没有则取首个失败断言
fn case_detail(c: &CaseReport) -> Option<String> {
    if let Some(e) = &c.error {
        return Some(e.clone());
    }
    c.tests.iter().find(|t| !t.pass).map(|t| match &t.detail {
        Some(d) => format!("{} — {d}", t.expr),
        None => t.expr.clone(),
    })
}

/// `<证据目录>/<文件>` → 相对 `process/` 的 `../<子目录>/<文件>`
fn screenshot_rel(artifacts_rel: &str, dir: &str, file: &str) -> String {
    let base = artifacts_rel.trim_end_matches('/');
    let dir = dir.trim_end_matches('/');
    let sub = match dir.strip_prefix(base) {
        Some(rest) if !base.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            rest.trim_start_matches('/')
        }
        // 证据目录不在运行目录下（绝对路径等）：只保留最后一级目录名
        _ => dir.rsplit('/').next().unwrap_or(dir),
    };
    if sub.is_empty() {
        format!("../{file}")
    } else {
        format!("../{sub}/{file}")
    }
}

/// 构建 trace：`run` 首行，随后用例与步骤按 `(wall_ms, 构造顺序)` 稳定排序，`seq` 从 0 递增
///
/// 打码顺序（D15）：所有字符串先整体替换 secret 再做截断，截断点落在 secret 中间时不会留下原文片段
pub fn build_trace(input: &TraceInput) -> Vec<TraceEvent> {
    let report = input.report;
    let sv = sorted_nonempty(input.secret_values);
    let sc = sorted_nonempty(input.secrets);
    let rd = |s: &str| redact_with(s, &sv, &sc);
    let mut body: Vec<TraceEvent> = vec![];
    for (ci, c) in report.results.iter().enumerate() {
        let side = Side::from(c.protocol);
        let case_wall = c.finished_at_ms.saturating_sub(c.duration_ms);
        let (video_ms, segment) = locate(case_wall, side, input);
        let evidence = c.response.as_ref().and_then(|r| r.evidence.as_ref());
        let request = c.request.as_ref().map(|r| {
            let (b, t) = excerpt(&rd(&r.body), r.truncated);
            TraceRequest {
                method: rd(&r.method),
                url: rd(&r.url),
                body: b,
                truncated: t,
            }
        });
        let response = c.response.as_ref().map(|r| {
            let (b, t) = excerpt(&rd(&r.body), r.truncated);
            TraceResponse {
                status: u32::from(r.status),
                status_text: (!c.status_text.is_empty()).then(|| rd(&c.status_text)),
                body: b,
                truncated: t,
            }
        });
        body.push(TraceEvent::Case {
            seq: 0,
            side,
            recorded: video_ms.is_some(),
            case: ci,
            file: rd(&c.file),
            name: rd(&c.name),
            status: case_status(c),
            wall_ms: case_wall,
            duration_ms: c.duration_ms,
            // 不变式：用例行 estimated = true 当且仅当该用例没有登记录制时钟
            estimated: evidence.is_none_or(|ev| !input.clocks.contains_key(&ev.dir)),
            video_ms,
            segment,
            detail: case_detail(c).map(|d| rd(&d)),
            request,
            response,
        });
        let Some(ev) = evidence else { continue };
        let clock = input.clocks.get(&ev.dir);
        for s in &ev.steps {
            let (wall_ms, estimated) = match clock {
                Some(k) => (k.steps_started_wall_ms + s.at_ms, false),
                None => (case_wall + s.at_ms, true),
            };
            let (video_ms, segment) = locate(wall_ms, side, input);
            let end = wall_ms + s.duration_ms;
            let recorded_side = input.recorded_sides.contains(&side);
            body.push(TraceEvent::Step {
                seq: 0,
                side,
                recorded: video_ms.is_some(),
                case: ci,
                step: s.index,
                action: rd(&s.action),
                title: rd(&s.title),
                status: match s.status {
                    UiStepStatus::Passed => TraceStatus::Passed,
                    UiStepStatus::Failed => TraceStatus::Failed,
                    UiStepStatus::Skipped => TraceStatus::Skipped,
                },
                wall_ms,
                duration_ms: s.duration_ms,
                estimated,
                video_ms,
                segment,
                detail: s.detail.as_deref().map(&rd),
                screenshot: s
                    .screenshot
                    .as_ref()
                    .map(|f| rd(&screenshot_rel(input.artifacts_rel, &ev.dir, f))),
                keyframes: vec![],
                occluded: recorded_side
                    && input
                        .occlusions
                        .iter()
                        .any(|o| overlaps(wall_ms, end, o.start_wall_ms, o.end_wall_ms)),
                masked: input.masks.iter().any(|m| {
                    m.case == ev.dir && overlaps(wall_ms, end, m.start_wall_ms, m.end_wall_ms)
                }),
            });
        }
    }
    body.sort_by_key(|e| match e {
        TraceEvent::Case { wall_ms, .. } | TraceEvent::Step { wall_ms, .. } => *wall_ms,
        TraceEvent::Run { .. } => 0,
    });

    let meta = report.meta.as_ref();
    let mut out = vec![TraceEvent::Run {
        seq: 0,
        format: FORMAT.into(),
        run_id: meta.map(|m| rd(&m.id)).unwrap_or_default(),
        codebaby_version: env!("CARGO_PKG_VERSION").into(),
        env: meta.map(|m| rd(&m.env)).unwrap_or_default(),
        command: meta.map(|m| rd(&m.command)).unwrap_or_default(),
        source: meta.map(|m| rd(&m.source)).unwrap_or_default(),
        started_wall_ms: meta.map_or(0, |m| m.started_at_ms),
        finished_wall_ms: meta.map_or(0, |m| m.finished_at_ms),
        cancelled: meta.is_some_and(|m| m.cancelled),
    }];
    out.extend(body);
    for (i, e) in out.iter_mut().enumerate() {
        match e {
            TraceEvent::Run { seq, .. }
            | TraceEvent::Case { seq, .. }
            | TraceEvent::Step { seq, .. } => *seq = i as u64,
        }
    }
    out
}

// ───────────────────────── 渲染 ─────────────────────────

fn enum_str<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// 表格单元格：转义 `|`，换行写成 `<br>`
fn cell(s: &str) -> String {
    s.replace('\r', "")
        .replace('|', "\\|")
        .replace('\n', "<br>")
}

/// 围栏比正文里最长的反引号串多一个，正文不会提前关闭它
fn fenced(content: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in content.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}\n{content}\n{fence}\n")
}

/// 标题行里的名称不得带换行（会破坏 `###` 标题）
fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

fn status_mark(s: TraceStatus) -> &'static str {
    match s {
        TraceStatus::Passed => "✔ 通过",
        TraceStatus::Failed => "✘ 失败",
        TraceStatus::Skipped => "⏭ 跳过",
    }
}

fn fmt_dur(ms: u64) -> String {
    format!("{}.{:03} s", ms / 1_000, ms % 1_000)
}

fn side_str(s: Side) -> String {
    enum_str(&s)
}

fn occlusion_label(k: OcclusionKind) -> &'static str {
    match k {
        OcclusionKind::Occluded => "被其他应用的窗口遮挡",
        OcclusionKind::NotFrontmost => "Chrome 不是最前面的应用",
        OcclusionKind::Missing => "找不到 Chrome 窗口",
    }
}

fn blackout_label(r: BlackoutReason) -> &'static str {
    match r {
        BlackoutReason::OutsideCase => "不在任何用例内（开头、用例之间、结尾）",
        BlackoutReason::Occluded => "录制区域被其他应用遮挡",
        BlackoutReason::Missing => "找不到 Chrome 窗口",
        BlackoutReason::Unknown => "其他原因",
    }
}

/// 录屏开启且有涂黑区间时才渲染涂黑相关内容（节与步骤标注）
fn blackouts_shown(m: &Manifest) -> bool {
    m.video.file.is_some() && !m.blackouts.is_empty()
}

/// 步骤区间 `[开始, 结束]` 与所在段的任一涂黑区间（两端各放宽一帧，同 [`frame_blacked`] 的口径）有重叠：
/// 起止帧都在区间外、但区间落在长步骤中段的也算（m-2）
fn step_blacked(m: &Manifest, segment: Option<usize>, video_ms: Option<u64>, dur: u64) -> bool {
    let (Some(seg), Some(v)) = (segment, video_ms) else {
        return false;
    };
    if !blackouts_shown(m) {
        return false;
    }
    let fps = m
        .segments
        .iter()
        .find(|s| s.index == seg)
        .map_or(DEFAULT_FPS, |s| s.fps);
    let spans: Vec<(u64, u64)> = m
        .blackouts
        .iter()
        .filter(|b| b.segment == seg)
        .map(|b| (b.start_ms, b.end_ms))
        .collect();
    let end = v.saturating_add(dur);
    widen_spans(&spans, frame_ms(fps))
        .iter()
        .any(|(a, b)| *a <= end && v <= *b)
}

fn span(a: u64, b: u64) -> String {
    format!("{}–{}", fmt_md_time(Some(a)), fmt_md_time(Some(b)))
}

fn run_info(m: &Manifest) -> String {
    let mut rows: Vec<(String, String)> = vec![];
    let mut add = |k: &str, v: String| rows.push((k.to_string(), v));
    add("codebaby 版本", m.codebaby_version.clone());
    add("运行 ID", m.run.id.clone());
    add("命令", m.run.command.clone());
    add("环境", m.run.env.clone());
    add("开始", iso_utc(m.run.started_wall_ms));
    add("结束", iso_utc(m.run.finished_wall_ms));
    add(
        "git",
        match &m.run.git {
            None => "—".into(),
            Some(g) => format!(
                "{} @ {}{}",
                g.commit.as_deref().unwrap_or("—"),
                g.branch.as_deref().unwrap_or("—"),
                if g.dirty == Some(true) {
                    "（有未提交改动）"
                } else {
                    ""
                }
            ),
        },
    );
    add(
        "结论",
        format!(
            "{} 通过 / {} 失败 / {} 跳过（共 {}）：{}{}",
            m.result.passed,
            m.result.failed,
            m.result.skipped,
            m.result.total,
            if m.result.run_passed {
                "通过"
            } else {
                "未通过"
            },
            if m.run.cancelled { "，已取消" } else { "" }
        ),
    );
    add("录屏模式", enum_str(&m.video.mode));
    add(
        "录屏文件",
        match (&m.video.file, &m.video.removed_reason) {
            (Some(f), _) => f.clone(),
            (None, Some(r)) => format!("无（{}）", enum_str(r)),
            (None, None) => "无".into(),
        },
    );
    if m.segments.is_empty() {
        add("录屏段", "无".into());
    }
    for s in &m.segments {
        let p = format!("段 {}", s.index);
        add(
            &format!("{p} 端 / 录制器"),
            format!("{} / {}", side_str(s.side), s.recorder),
        );
        add(
            &format!("{p} fps / 尺寸 / 编码器"),
            format!("{} / {}×{} / {}", s.fps, s.width, s.height, s.encoder),
        );
        match &s.capture {
            Some(SegmentCapture::ScreenWindow {
                screen,
                window_pt,
                content_origin_pt,
                crop_px,
            }) => {
                add(
                    &format!("{p} 屏幕设备 / 索引 / 缩放"),
                    format!(
                        "{} / {} / {}",
                        screen.name, screen.device_index, screen.scale
                    ),
                );
                add(
                    &format!("{p} 窗口点矩形"),
                    format!(
                        "x={} y={} w={} h={}（内容区原点 {},{}）",
                        window_pt.x,
                        window_pt.y,
                        window_pt.w,
                        window_pt.h,
                        content_origin_pt.x,
                        content_origin_pt.y
                    ),
                );
                add(
                    &format!("{p} 裁剪像素矩形"),
                    format!(
                        "x={} y={} w={} h={}",
                        crop_px.x, crop_px.y, crop_px.w, crop_px.h
                    ),
                );
            }
            Some(_) => add(&format!("{p} 录制几何"), "（本版本不认识的类型）".into()),
            None => add(&format!("{p} 录制几何"), "—".into()),
        }
        add(
            &format!("{p} 视频零点墙钟"),
            format!("{} ms（{}）", s.anchor_wall_ms, iso_utc(s.anchor_wall_ms)),
        );
        add(
            &format!("{p} 对齐误差"),
            match s.alignment.error_ms {
                Some(e) => format!("{} ± {e} ms", enum_str(&s.alignment.method)),
                None => format!("{}（误差未知）", enum_str(&s.alignment.method)),
            },
        );
    }
    let mut out = String::from("| 项 | 值 |\n|---|---|\n");
    for (k, v) in rows {
        out.push_str(&format!("| {} | {} |\n", cell(&k), cell(&v)));
    }
    out
}

fn render_case(events: &[TraceEvent], manifest: &Manifest, case_pos: usize) -> String {
    let TraceEvent::Case {
        case,
        side,
        file,
        name,
        status,
        duration_ms,
        video_ms,
        detail,
        request,
        response,
        recorded,
        ..
    } = &events[case_pos]
    else {
        return String::new();
    };
    let steps: Vec<&TraceEvent> = events
        .iter()
        .filter(|e| matches!(e, TraceEvent::Step { case: c, .. } if c == case))
        .collect();
    let mut starts = vec![];
    let mut ends = vec![];
    for s in &steps {
        if let TraceEvent::Step {
            video_ms: Some(v),
            duration_ms,
            ..
        } = s
        {
            starts.push(*v);
            ends.push(v + duration_ms);
        }
    }
    if let Some(v) = video_ms {
        starts.push(*v);
        ends.push(*v + duration_ms);
    }
    // 区间止点夹到所在段的段末，不越过视频时长
    let seg_end = events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Case {
                case: c, segment, ..
            }
            | TraceEvent::Step {
                case: c, segment, ..
            } if c == case => *segment,
            _ => None,
        })
        .next()
        .and_then(|i| manifest.segments.iter().find(|s| s.index == i))
        .map(|s| s.end_ms);
    let video = match (starts.iter().min(), ends.iter().max()) {
        (Some(a), Some(b)) if *recorded || !starts.is_empty() => {
            let b = seg_end.map_or(*b, |e| (*b).min(e));
            format!("视频 {}", span((*a).min(b), b))
        }
        _ => "未录屏".into(),
    };
    let mut out = format!(
        "### {}. [{}] {}（{}）— {}，{}，{}\n\n",
        case + 1,
        side_str(*side),
        one_line(name),
        one_line(file),
        status_mark(*status),
        fmt_dur(*duration_ms),
        video
    );
    if steps.is_empty() {
        if let Some(r) = request {
            let mut t = format!("{} {}", r.method, r.url);
            if let Some(b) = &r.body {
                t.push_str(&format!("\n\n{b}"));
            }
            out.push_str(&format!(
                "请求{}：\n\n{}\n",
                if r.truncated {
                    "（正文已截断）"
                } else {
                    ""
                },
                fenced(&t)
            ));
        }
        if let Some(r) = response {
            let mut t = format!(
                "{}{}",
                r.status,
                r.status_text
                    .as_deref()
                    .map(|s| format!(" {s}"))
                    .unwrap_or_default()
            );
            if let Some(b) = &r.body {
                t.push_str(&format!("\n\n{b}"));
            }
            out.push_str(&format!(
                "响应{}：\n\n{}\n",
                if r.truncated {
                    "（正文已截断）"
                } else {
                    ""
                },
                fenced(&t)
            ));
        }
    }
    if let Some(d) = detail {
        out.push_str("说明：\n\n");
        for line in d.lines() {
            out.push_str(&format!("> {line}\n"));
        }
        out.push('\n');
    }
    if !steps.is_empty() {
        out.push_str("| # | 视频时间 | 动作 | 步骤 | 结果 | 耗时 | 截图 | 关键帧 | 说明 |\n");
        out.push_str("|---|---|---|---|---|---|---|---|---|\n");
        for s in steps {
            if let TraceEvent::Step {
                step,
                action,
                title,
                status,
                duration_ms,
                video_ms,
                detail,
                screenshot,
                keyframes,
                occluded,
                masked,
                estimated,
                segment,
                ..
            } = s
            {
                let mut notes: Vec<String> = vec![];
                if let Some(d) = detail {
                    notes.push(d.clone());
                }
                if *estimated {
                    notes.push("估算".into());
                }
                if *occluded {
                    notes.push("遮挡".into());
                }
                if *masked {
                    notes.push("已打码".into());
                }
                if step_blacked(manifest, *segment, *video_ms, *duration_ms) {
                    notes.push("该步画面已部分或全部涂黑".into());
                }
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                    step,
                    fmt_md_time(*video_ms),
                    cell(action),
                    cell(title),
                    status_mark(*status),
                    fmt_dur(*duration_ms),
                    screenshot.as_deref().map_or("—".into(), cell),
                    if keyframes.is_empty() {
                        "—".into()
                    } else {
                        cell(&keyframes.join(", "))
                    },
                    if notes.is_empty() {
                        "—".into()
                    } else {
                        cell(&notes.join("；"))
                    },
                ));
            }
        }
        out.push('\n');
    }
    out
}

/// 对事件值树的每个字符串整体打码（先于任何截断、转义、渲染）
pub fn redact_events(
    events: &[TraceEvent],
    secret_values: &[String],
    secrets: &[String],
) -> Vec<TraceEvent> {
    events
        .iter()
        .map(|e| {
            let mut v = serde_json::to_value(e)
                .expect("内部不变式：TraceEvent 只含可序列化的基础类型，序列化不会失败");
            redact_value(&mut v, secret_values, secrets);
            // 打码只改字符串内容、不改结构与类型，反序列化回 TraceEvent 不会失败；
            // 若失败说明该不变式被破坏——此时宁可 panic 也不回退到未打码的原值或用占位事件顶替
            serde_json::from_value(v)
                .expect("内部不变式：打码只替换字符串内容，反序列化回 TraceEvent 不会失败")
        })
        .collect()
}

/// manifest 里会进 md 的字符串逐个打码
pub fn redact_manifest(m: &Manifest, secret_values: &[String], secrets: &[String]) -> Manifest {
    let (sv, sc) = (sorted_nonempty(secret_values), sorted_nonempty(secrets));
    let rd = |s: &mut String| *s = redact_with(s, &sv, &sc);
    let mut m = m.clone();
    rd(&mut m.codebaby_version);
    rd(&mut m.run.id);
    rd(&mut m.run.env);
    rd(&mut m.run.command);
    rd(&mut m.run.source);
    if let Some(g) = &mut m.run.git {
        g.commit.iter_mut().for_each(rd);
        g.branch.iter_mut().for_each(rd);
    }
    m.video.file.iter_mut().for_each(rd);
    for s in &mut m.segments {
        rd(&mut s.recorder);
        s.file.iter_mut().for_each(rd);
        rd(&mut s.encoder);
        if let Some(SegmentCapture::ScreenWindow { screen, .. }) = &mut s.capture {
            rd(&mut screen.name);
        }
    }
    for g in &mut m.gaps {
        rd(&mut g.reason);
    }
    for o in &mut m.occlusions {
        o.by.iter_mut().for_each(rd);
    }
    m.notes.iter_mut().for_each(rd);
    m
}

/// 渲染 `process.md`：只由 trace 事件与 manifest 决定，同一输入两次渲染字节相同。
/// 打码顺序（D15）：先对事件与 manifest 的原始字符串整体打码，再转义、渲染，最后对全文再打码兜底
pub fn render_markdown(
    events: &[TraceEvent],
    manifest: &Manifest,
    secret_values: &[String],
    secrets: &[String],
) -> String {
    let events = redact_events(events, secret_values, secrets);
    let manifest = redact_manifest(manifest, secret_values, secrets);
    redact_text(
        &render_markdown_raw(&events, &manifest),
        secret_values,
        secrets,
    )
}

fn render_markdown_raw(events: &[TraceEvent], manifest: &Manifest) -> String {
    let mut out = String::new();
    out.push_str("# codebaby 运行过程记录\n\n");
    out.push_str(
        "本文件由同目录的 `trace.jsonl`（唯一事实源）渲染，给人和 AI 读。\
         「视频时间」是该事件在 `process.mp4` 里的时间 `mm:ss.SSS`，`—` 表示该事件不在录屏范围内（未录屏的端、录制缺口、录制开始之前）。\
         只能看图的读者可结合 `keyframes/` 里的关键帧与下面的表格；结论以 `trace.jsonl` 为准，本文件不改变运行判定。\n\n",
    );
    out.push_str("## 运行信息\n\n");
    out.push_str(&run_info(manifest));
    out.push_str("\n## 用例与步骤\n\n");
    let mut any = false;
    for (i, e) in events.iter().enumerate() {
        if matches!(e, TraceEvent::Case { .. }) {
            any = true;
            out.push_str(&render_case(events, manifest, i));
        }
    }
    if !any {
        out.push_str("无用例。\n\n");
    }
    out.push_str("## 遮挡时段\n\n");
    if manifest.occlusions.is_empty() {
        out.push_str("无。\n");
    }
    for o in &manifest.occlusions {
        let by = if o.by.is_empty() {
            String::new()
        } else {
            format!("（{}）", o.by.join("、"))
        };
        out.push_str(&format!(
            "- 段 {} {}：{}{}\n",
            o.segment,
            span(o.start_ms, o.end_ms),
            occlusion_label(o.kind),
            by
        ));
    }
    if blackouts_shown(manifest) {
        out.push_str(
            "\n## 涂黑时段\n\n以下时段的画面已按隐私规则整帧涂黑，视频与关键帧里看不到内容；\
             表格里标注「该步画面已部分或全部涂黑」的步骤与这些时段有重叠。\n\n",
        );
        for b in &manifest.blackouts {
            out.push_str(&format!(
                "- 段 {} {}：{}\n",
                b.segment,
                span(b.start_ms, b.end_ms),
                blackout_label(b.reason)
            ));
        }
    }
    out.push_str("\n## 录制缺口\n\n");
    if manifest.gaps.is_empty() {
        out.push_str("无。\n");
    }
    for g in &manifest.gaps {
        let video = match (g.video_start_ms, g.video_end_ms) {
            (Some(a), Some(b)) => span(a, b),
            _ => "—".into(),
        };
        out.push_str(&format!(
            "- 段 {}，墙钟 {} – {}，视频 {}：\n\n{}\n",
            g.segment.map_or("—".into(), |s| s.to_string()),
            iso_utc(g.start_wall_ms),
            iso_utc(g.end_wall_ms),
            video,
            fenced(&g.reason)
        ));
    }
    out.push_str("\n## 打码区域与残余风险\n\n");
    if manifest.masks.is_empty() {
        out.push_str("本次运行没有登记需要在视频里打码的区域。\n");
    }
    for k in &manifest.masks {
        out.push_str(&format!(
            "- 段 {} 用例 {} 步骤 {}：视频 {}，区域 x={} y={} w={} h={}（输出像素）\n",
            k.segment,
            k.case + 1,
            k.step,
            span(k.start_ms, k.end_ms),
            k.rect_px.x,
            k.rect_px.y,
            k.rect_px.w,
            k.rect_px.h
        ));
    }
    out.push_str(
        "\n残余风险：录屏时填写的敏感输入框按圆点绘制，黑框按登记与逐步重测到的位置覆盖到用例结束；\
         页面在别处回显了该值、或下拉框选中项含敏感值（只有黑框）时，\
         视频里仍可能看见敏感内容。\n",
    );
    out.push_str("\n## 备注\n\n");
    if manifest.notes.is_empty() {
        out.push_str("无。\n");
    }
    for n in &manifest.notes {
        out.push_str(&format!("- {}\n", n.replace('\n', " ")));
    }
    out
}

fn vtt_text(s: &str) -> String {
    s.replace("-->", "")
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace(['\r', '\n'], " ")
}

/// 渲染 `steps.vtt`：每个录到的步骤一条 cue，止 = 起 + max(耗时, 500 ms)。
/// 先打码再转义，最后对全文再打码兜底（D15）
pub fn render_vtt(events: &[TraceEvent], secret_values: &[String], secrets: &[String]) -> String {
    let events = redact_events(events, secret_values, secrets);
    redact_text(&render_vtt_raw(&events), secret_values, secrets)
}

fn render_vtt_raw(events: &[TraceEvent]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for e in events {
        if let TraceEvent::Step {
            recorded: true,
            video_ms: Some(v),
            step,
            title,
            status,
            duration_ms,
            ..
        } = e
        {
            out.push_str(&format!(
                "{} --> {}\n#{} {} {}\n\n",
                fmt_vtt_time(*v),
                fmt_vtt_time(v + (*duration_ms).max(500)),
                step,
                vtt_text(title),
                status_mark(*status)
            ));
        }
    }
    out
}

// ───────────────────────── 文本打码 ─────────────────────────

fn sorted_nonempty(list: &[String]) -> Vec<String> {
    let mut v: Vec<String> = list.iter().filter(|s| !s.is_empty()).cloned().collect();
    v.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    v.dedup();
    v
}

fn redact_with(s: &str, secret_values: &[String], secrets: &[String]) -> String {
    let mut out = s.to_string();
    for v in secret_values {
        if out.contains(v.as_str()) {
            out = out.replace(v.as_str(), MASK);
        }
    }
    replace_secrets(&out, secrets)
}

/// 先把 secret 变量值整体替换为 `****`，再替换运行中收集到的凭据（R-8a08）
pub fn redact_text(s: &str, secret_values: &[String], secrets: &[String]) -> String {
    redact_with(
        s,
        &sorted_nonempty(secret_values),
        &sorted_nonempty(secrets),
    )
}

/// 对 JSON 值树里的每个字符串做 [`redact_text`]（键名不动）
pub fn redact_value(v: &mut Value, secret_values: &[String], secrets: &[String]) {
    let (sv, sc) = (sorted_nonempty(secret_values), sorted_nonempty(secrets));
    fn walk(v: &mut Value, sv: &[String], sc: &[String]) {
        match v {
            Value::String(s) => *s = redact_with(s, sv, sc),
            Value::Array(a) => a.iter_mut().for_each(|x| walk(x, sv, sc)),
            Value::Object(o) => o.values_mut().for_each(|x| walk(x, sv, sc)),
            _ => {}
        }
    }
    walk(v, &sv, &sc);
}

// ───────────────────────── 关键帧计划 ─────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFrame {
    pub frame: u64,
    pub video_ms: u64,
    /// `<video_ms 8 位>-c<用例>-s<步号>-start|end.jpg`
    pub name: String,
    /// 第一个引用该帧的 trace 事件序号
    pub seq: usize,
    /// 引用该帧的全部 trace 事件序号（含 `seq`，升序无重复）：同一帧只抽一个文件，但每个引用它的步骤都要列出它
    pub seqs: Vec<usize>,
}

/// 每个录到的步骤的开始 / 结束各一帧。帧号 = floor(video_ms × fps / 1000)，晚于段末的步骤不计划。
/// 同帧只抽一个文件（去重针对文件，不针对引用）：文件名取第一个引用者的，`seqs` 记下全部引用者；
/// 按帧号升序，超过 `limit` 时保留靠前的
pub fn plan_step_frames(
    events: &[TraceEvent],
    fps: u32,
    end_ms: u64,
    limit: usize,
) -> Vec<PlannedFrame> {
    let frame_of = |ms: u64| ms * u64::from(fps) / 1_000;
    let mut plan: Vec<PlannedFrame> = vec![];
    for (seq, e) in events.iter().enumerate() {
        let TraceEvent::Step {
            recorded: true,
            video_ms: Some(v),
            case,
            step,
            duration_ms,
            ..
        } = e
        else {
            continue;
        };
        if *v > end_ms {
            continue;
        }
        for (ms, tag) in [(*v, "start"), ((*v + duration_ms).min(end_ms), "end")] {
            plan.push(PlannedFrame {
                frame: frame_of(ms),
                video_ms: ms,
                name: format!("{ms:08}-c{case}-s{step}-{tag}.jpg"),
                seq,
                seqs: vec![seq],
            });
        }
    }
    plan.sort_by_key(|p| p.frame); // 稳定排序：同帧保持构造顺序
    let mut merged: Vec<PlannedFrame> = vec![];
    for p in plan {
        match merged.last_mut() {
            Some(last) if last.frame == p.frame => {
                for q in p.seqs {
                    if !last.seqs.contains(&q) {
                        last.seqs.push(q);
                    }
                }
            }
            _ => merged.push(p),
        }
    }
    merged.truncate(limit);
    merged
}

/// 计划展开成 `attach_keyframes` 的 `(事件序号, 文件名)`：共享同一帧的每个步骤都得到该文件
pub fn frame_refs(plan: &[PlannedFrame]) -> Vec<(usize, String)> {
    plan.iter()
        .flat_map(|p| p.seqs.iter().map(|q| (*q, p.name.clone())))
        .collect()
}

/// 把步骤帧与场景帧的相对路径（`keyframes/<名>`）挂到对应步骤；返回没挂到任何步骤的场景帧
pub fn attach_keyframes(
    events: &mut [TraceEvent],
    step_frames: &[(usize, String)],
    scene: &[(u64, String)],
) -> Vec<(u64, String)> {
    for (seq, name) in step_frames {
        if let Some(TraceEvent::Step { keyframes, .. }) = events.get_mut(*seq) {
            keyframes.push(format!("{KEYFRAME_DIR}/{name}"));
        }
    }
    let mut rest = vec![];
    for (ms, name) in scene {
        // 落在 [video_ms, video_ms + duration] 内的步骤里取开始最晚的一个
        let target = events
            .iter()
            .enumerate()
            .filter_map(|(i, e)| match e {
                TraceEvent::Step {
                    recorded: true,
                    video_ms: Some(v),
                    duration_ms,
                    ..
                } if *v <= *ms && *ms <= v + duration_ms => Some((*v, i)),
                _ => None,
            })
            .max_by_key(|(v, i)| (*v, *i))
            .map(|(_, i)| i);
        match target {
            Some(i) => {
                if let TraceEvent::Step { keyframes, .. } = &mut events[i] {
                    keyframes.push(format!("{KEYFRAME_DIR}/{name}"));
                }
            }
            None => rest.push((*ms, name.clone())),
        }
    }
    rest
}

// ───────────────────────── 区间换算 ─────────────────────────

/// 墙钟区间 → (段下标, 段内起, 段内止)：取第一个有重叠的段，夹到段内；都不重叠为 `None`
pub fn wall_to_video_span(
    start_wall_ms: u64,
    end_wall_ms: u64,
    segments: &[SegmentClock],
) -> Option<(usize, u64, u64)> {
    segments.iter().find_map(|s| {
        let seg_end = s.anchor_wall_ms + s.end_ms;
        if !overlaps(start_wall_ms, end_wall_ms, s.anchor_wall_ms, seg_end) {
            return None;
        }
        Some((
            s.index,
            start_wall_ms.max(s.anchor_wall_ms) - s.anchor_wall_ms,
            end_wall_ms.min(seg_end) - s.anchor_wall_ms,
        ))
    })
}

/// 缺口：与某段有重叠时换算出视频时间，否则（如 ffmpeg 根本没启动）`segment` 与视频时间都是 `None`
pub fn gaps_to_manifest(gaps: &[GapWall], segments: &[SegmentClock]) -> Vec<ManifestGap> {
    gaps.iter()
        .map(|g| {
            let span = wall_to_video_span(g.start_wall_ms, g.end_wall_ms, segments);
            ManifestGap {
                segment: span.map(|s| s.0),
                start_wall_ms: g.start_wall_ms,
                end_wall_ms: g.end_wall_ms,
                video_start_ms: span.map(|s| s.1),
                video_end_ms: span.map(|s| s.2),
                reason: g.reason.clone(),
            }
        })
        .collect()
}

/// 遮挡区间换算到段内毫秒；不在任何段内的区间（不在视频里）不输出
pub fn occlusions_to_manifest(
    occ: &[OcclusionWall],
    segments: &[SegmentClock],
) -> Vec<ManifestOcclusion> {
    occ.iter()
        .filter_map(|o| {
            let (segment, start_ms, end_ms) =
                wall_to_video_span(o.start_wall_ms, o.end_wall_ms, segments)?;
            Some(ManifestOcclusion {
                segment,
                start_ms,
                end_ms,
                kind: o.kind,
                // 不变式：只有 occluded 记遮挡者，not_frontmost / missing 的 by 为 []
                by: if o.kind == OcclusionKind::Occluded {
                    o.by.clone()
                } else {
                    vec![]
                },
            })
        })
        .collect()
}

/// 打码登记换算到段内毫秒；`case_index` 把用例键（`UiEvidence.dir`）映射成 `RunReport.results` 下标。
/// 键不在表里或不在任何段内的登记不输出（登记来自同一次运行，正常不会发生）
pub fn masks_to_manifest(
    masks: &[MaskWall],
    segments: &[SegmentClock],
    case_index: &BTreeMap<String, usize>,
) -> Vec<ManifestMask> {
    masks
        .iter()
        .filter_map(|m| {
            let case = *case_index.get(&m.case)?;
            let (segment, start_ms, end_ms) =
                wall_to_video_span(m.start_wall_ms, m.end_wall_ms, segments)?;
            Some(ManifestMask {
                segment,
                case,
                step: m.step,
                start_ms,
                end_ms,
                rect_px: m.rect_px,
            })
        })
        .collect()
}

/// 界面用例的证据目录 → 它在 `RunReport.results` 里的下标
pub fn case_index_by_dir(report: &RunReport) -> BTreeMap<String, usize> {
    report
        .results
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let ev = c.response.as_ref()?.evidence.as_ref()?;
            Some((ev.dir.clone(), i))
        })
        .collect()
}

// ───────────────────────── 整帧涂黑 ─────────────────────────

/// D2：一段的整帧涂黑区间（视频毫秒，闭区间）。
/// `outside_case` = 段内不在任何用例区间 `[steps_started_wall_ms, ended_wall_ms]` 的补集；
/// `occluded` / `missing` = 对应种类的遮挡区间（`not_frontmost` 不涂，画面仍是 Chrome）。
/// 每个区间两端各外扩 `pad_ms`（一帧 + 对齐误差），遮挡区间再各外扩一个采样周期（[`SAMPLE_PERIOD`]：
/// 采样记下的起止比遮挡者实际入画 / 离开最多晚一个周期），裁到段内 `[0, end_ms]`，同一原因内重叠或相接的合并；
/// 用例区间本身不收缩（补集按原始用例区间求，外扩只作用在涂黑区间上）。按起点排序
pub fn plan_blackouts(
    cases: &[CaseClock],
    occlusions: &[OcclusionWall],
    seg: &SegmentClock,
    pad_ms: u64,
) -> Vec<ManifestBlackout> {
    // 有符号的视频毫秒：墙钟早于零点为负，裁剪前不丢信息
    let end = i128::from(seg.end_ms);
    let to_v = |wall: u64| i128::from(wall) - i128::from(seg.anchor_wall_ms);
    let clip = |a: i128, b: i128| (b >= 0 && a <= end && a <= b).then(|| (a.max(0), b.min(end)));
    let widen = |spans: Vec<(i128, i128)>, pad: i128| -> Vec<(u64, u64)> {
        merge_spans(
            spans
                .into_iter()
                .filter_map(|(a, b)| clip(a - pad, b + pad))
                .collect(),
        )
        .into_iter()
        .map(|(a, b)| (a as u64, b as u64))
        .collect()
    };
    // 用例区间（裁到段内）的补集
    let inside = merge_spans(
        cases
            .iter()
            .filter_map(|c| clip(to_v(c.steps_started_wall_ms), to_v(c.ended_wall_ms)))
            .collect(),
    );
    let mut outside = vec![];
    let mut cursor = 0;
    for (a, b) in &inside {
        if *a > cursor {
            outside.push((cursor, *a));
        }
        cursor = cursor.max(*b);
    }
    if inside.is_empty() || cursor < end {
        outside.push((cursor, end));
    }
    let mut out: Vec<ManifestBlackout> = vec![];
    let mut push = |spans: Vec<(u64, u64)>, reason: BlackoutReason| {
        out.extend(
            spans
                .into_iter()
                .map(|(start_ms, end_ms)| ManifestBlackout {
                    segment: seg.index,
                    start_ms,
                    end_ms,
                    reason,
                }),
        );
    };
    push(
        widen(outside, i128::from(pad_ms)),
        BlackoutReason::OutsideCase,
    );
    let occ_pad = i128::from(pad_ms) + SAMPLE_PERIOD.as_millis() as i128;
    for (kind, reason) in [
        (OcclusionKind::Occluded, BlackoutReason::Occluded),
        (OcclusionKind::Missing, BlackoutReason::Missing),
    ] {
        let spans = occlusions
            .iter()
            .filter(|o| o.kind == kind)
            .map(|o| (to_v(o.start_wall_ms), to_v(o.end_wall_ms)))
            .collect();
        push(widen(spans, occ_pad), reason);
    }
    out.sort_by_key(|b| b.start_ms); // 稳定排序：同起点保持 outside_case → occluded → missing
    out
}

/// 按起点排序，重叠或相接（下一段起点 ≤ 当前段止点）的合并
fn merge_spans<T: Ord + Copy>(mut spans: Vec<(T, T)>) -> Vec<(T, T)> {
    spans.sort();
    let mut merged: Vec<(T, T)> = vec![];
    for (a, b) in spans {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
}

/// 全部涂黑区间的并集（不分原因，按起点排序、重叠或相接的合并）：ffmpeg 的 `enable` 与关键帧过滤用
pub fn blackout_union(blackouts: &[ManifestBlackout]) -> Vec<(u64, u64)> {
    merge_spans(blackouts.iter().map(|b| (b.start_ms, b.end_ms)).collect())
}

/// 一帧的毫秒数（向上取整）：打码 / 涂黑外扩、关键帧放宽、对齐误差共用同一口径（m-2）
pub fn frame_ms(fps: u32) -> u64 {
    1_000_u64.div_ceil(u64::from(fps.max(1)))
}

/// 区间两端各放宽 `by` 毫秒（起点不低于 0），再合并重叠或相接的：场景帧那一遍排除涂黑时刻用
pub fn widen_spans(spans: &[(u64, u64)], by: u64) -> Vec<(u64, u64)> {
    merge_spans(
        spans
            .iter()
            .map(|(a, b)| (a.saturating_sub(by), b.saturating_add(by)))
            .collect(),
    )
}

/// 视频时刻 `ms` 的帧可能被涂黑：落在任一涂黑区间两端各放宽一帧的范围内。
/// 放宽一帧是因为成片按 cfr 重采样，边界附近的输出帧可能取自区间内的输入帧
pub fn frame_blacked(ms: u64, spans: &[(u64, u64)], fps: u32) -> bool {
    let frame = frame_ms(fps);
    spans
        .iter()
        .any(|(a, b)| ms.saturating_add(frame) >= *a && ms <= b.saturating_add(frame))
}

/// AC4：去掉可能被涂黑的计划步骤帧（按帧号对应的时刻判断），其余保持顺序
pub fn drop_blacked_frames(
    plan: Vec<PlannedFrame>,
    spans: &[(u64, u64)],
    fps: u32,
) -> Vec<PlannedFrame> {
    let fps = fps.max(1);
    plan.into_iter()
        .filter(|p| !frame_blacked(p.frame * 1_000 / u64::from(fps), spans, fps))
        .collect()
}

// ───────────────────────── 写包前的几何钳制 ─────────────────────────

/// 非有限的几何值会被 serde_json 写成 null，使 manifest 不合规：写包前钳到 0（缩放钳到 1）并记一条 notes
pub fn sanitize_manifest(m: &mut Manifest) {
    let mut notes = vec![];
    for seg in &mut m.segments {
        let Some(SegmentCapture::ScreenWindow {
            screen,
            window_pt,
            content_origin_pt,
            ..
        }) = &mut seg.capture
        else {
            continue;
        };
        let mut bad = vec![];
        if !window_pt.is_finite() {
            *window_pt = PtRect {
                x: if window_pt.x.is_finite() {
                    window_pt.x
                } else {
                    0.0
                },
                y: if window_pt.y.is_finite() {
                    window_pt.y
                } else {
                    0.0
                },
                w: if window_pt.w.is_finite() {
                    window_pt.w
                } else {
                    0.0
                },
                h: if window_pt.h.is_finite() {
                    window_pt.h
                } else {
                    0.0
                },
            };
            bad.push("window_pt");
        }
        if !(content_origin_pt.x.is_finite() && content_origin_pt.y.is_finite()) {
            for v in [&mut content_origin_pt.x, &mut content_origin_pt.y] {
                if !v.is_finite() {
                    *v = 0.0;
                }
            }
            bad.push("content_origin_pt");
        }
        if !screen.scale.is_finite() {
            screen.scale = 1.0;
            bad.push("screen.scale");
        }
        if !bad.is_empty() {
            notes.push(format!(
                "段 {} 的录制几何含非有限数值（{}），已钳制为有限值（缩放为 1，其余为 0），画面坐标不可信",
                seg.index,
                bad.join("、")
            ));
        }
    }
    m.notes.extend(notes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Protocol;
    use crate::engine::ui::{StepRecord, UiEvidence, UiStepStatus};
    use crate::report::{CaseReport, TestReport};
    use crate::runner::{RequestSnapshot, ResponseSnapshot};
    use jsonschema::JSONSchema;

    const TRACE_SCHEMA: &str = include_str!("../../../../docs/schema/process-trace.schema.json");
    const ART: &str = ".codebaby/runs/20260101-000000";
    const WEB_A: &str = ".codebaby/runs/20260101-000000/web-登录";
    const WEB_B: &str = ".codebaby/runs/20260101-000000/web-退出";
    const AND: &str = ".codebaby/runs/20260101-000000/android-首页";

    fn seg() -> SegmentClock {
        SegmentClock {
            index: 0,
            anchor_wall_ms: 14_500,
            end_ms: 8_000,
        }
    }

    // ───── 时间换算与格式 ─────

    #[test]
    fn to_video_ms_closed_interval_boundaries() {
        let s = seg();
        assert_eq!(to_video_ms(14_499, &s), None); // 锚点前 1 ms
        assert_eq!(to_video_ms(14_500, &s), Some(0)); // 锚点
        assert_eq!(to_video_ms(22_500, &s), Some(8_000)); // 段末
        assert_eq!(to_video_ms(22_501, &s), None); // 段末后 1 ms
        assert_eq!(to_video_ms(0, &s), None);
    }

    #[test]
    fn md_and_vtt_time_formats() {
        assert_eq!(fmt_md_time(Some(0)), "00:00.000");
        assert_eq!(fmt_md_time(Some(61_005)), "01:01.005");
        assert_eq!(fmt_md_time(Some(3_600_000)), "60:00.000");
        assert_eq!(fmt_md_time(Some(6_000_000)), "100:00.000");
        assert_eq!(fmt_md_time(None), "—");
        assert_eq!(fmt_vtt_time(0), "00:00:00.000");
        assert_eq!(fmt_vtt_time(61_005), "00:01:01.005");
        assert_eq!(fmt_vtt_time(3_600_000), "01:00:00.000");
        assert_eq!(fmt_vtt_time(3_723_456), "01:02:03.456");
    }

    #[test]
    fn iso_utc_civil_dates() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc(1_797_300_003_456), "2026-12-15T02:00:03.456Z");
        // 闰日与年末
        assert_eq!(iso_utc(1_709_251_199_999), "2024-02-29T23:59:59.999Z");
        assert_eq!(iso_utc(1_709_251_200_000), "2024-03-01T00:00:00.000Z");
        assert_eq!(iso_utc(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    // ───── 夹具 ─────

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

    fn base_case(
        file: &str,
        name: &str,
        protocol: Protocol,
        finished: u64,
        dur: u64,
    ) -> CaseReport {
        CaseReport {
            file: file.into(),
            name: name.into(),
            description: String::new(),
            tags: vec![],
            method: "GET".into(),
            url: "http://127.0.0.1:9/x".into(),
            protocol,
            status: 200,
            status_text: String::new(),
            duration_ms: dur,
            skipped: false,
            passed: true,
            error: None,
            curl: None,
            request: None,
            response: None,
            tests: vec![],
            logs: vec![],
            finished_at_ms: finished,
        }
    }

    fn response(status: u16, body: &str, evidence: Option<UiEvidence>) -> ResponseSnapshot {
        ResponseSnapshot {
            status,
            headers: vec![],
            body: body.into(),
            stderr: String::new(),
            duration_ms: 1,
            truncated: false,
            size: body.len() as u64,
            protocol: Protocol::Http,
            frames: vec![],
            evidence,
            stream: None,
        }
    }

    fn ui_case(
        name: &str,
        protocol: Protocol,
        dir: &str,
        steps: Vec<StepRecord>,
        fin: u64,
        dur: u64,
    ) -> CaseReport {
        let mut c = base_case(
            &format!("collections/ui/{name}.json"),
            name,
            protocol,
            fin,
            dur,
        );
        c.response = Some(response(
            0,
            "",
            Some(UiEvidence {
                dir: dir.into(),
                steps,
                environment: vec![],
                artifacts: vec![],
            }),
        ));
        c
    }

    fn report(results: Vec<CaseReport>) -> RunReport {
        RunReport::from_cases(results, None)
    }

    /// HTTP + Web（有时钟）+ exec + Android（无时钟）+ Web（无时钟）
    fn mixed_report() -> RunReport {
        let mut http = base_case(
            "collections/api/01-login.json",
            "登录接口",
            Protocol::Http,
            11_000,
            200,
        );
        http.method = "POST".into();
        http.request = Some(RequestSnapshot {
            method: "POST".into(),
            url: "http://127.0.0.1:9/login".into(),
            headers: vec![],
            body: r#"{"user":"u1"}"#.into(),
            truncated: false,
            cwd: String::new(),
        });
        http.response = Some(response(200, r#"{"ok":true}"#, None));

        let mut s1 = step(1, "click", "点击 按钮「登录」", 1_000, 100);
        s1.screenshot = Some("01-click.jpg".into());
        let mut s3 = step(3, "expect", "断言 文本「欢迎」", 3_000, 100);
        s3.status = UiStepStatus::Failed;
        s3.detail = Some("找不到 | 文本\n欢迎".into());
        let web_a = ui_case(
            "web-a",
            Protocol::Web,
            WEB_A,
            vec![
                step(0, "open", "打开页面", 0, 100),
                s1,
                step(2, "fill", "填写 用户名", 2_000, 100),
                s3,
            ],
            20_000,
            6_000,
        );

        let mut ex = base_case(
            "collections/ex/01.json",
            "脚本",
            Protocol::Exec,
            21_000,
            100,
        );
        ex.method = "EXEC".into();
        ex.status = 0;
        ex.response = Some(response(0, "done", None));

        let android = ui_case(
            "and",
            Protocol::Android,
            AND,
            vec![
                step(0, "open", "启动应用", 0, 50),
                step(1, "tap", "点按 首页", 500, 50),
            ],
            21_500,
            900,
        );
        let web_b = ui_case(
            "web-b",
            Protocol::Web,
            WEB_B,
            vec![step(0, "open", "打开退出页", 0, 100)],
            22_000,
            1_000,
        );
        report(vec![http, web_a, ex, android, web_b])
    }

    fn clocks() -> BTreeMap<String, CaseClock> {
        BTreeMap::from([(
            WEB_A.to_string(),
            CaseClock {
                steps_started_wall_ms: 15_000,
                ended_wall_ms: 18_400,
            },
        )])
    }

    fn trace_with(
        r: &RunReport,
        gaps: &[GapWall],
        occ: &[OcclusionWall],
        masks: &[MaskWall],
    ) -> Vec<TraceEvent> {
        let clocks = clocks();
        build_trace(&TraceInput {
            report: r,
            artifacts_rel: ART,
            clocks: &clocks,
            segments: &[seg()],
            recorded_sides: &[Side::Web],
            secret_values: &[],
            secrets: &[],
            gaps,
            occlusions: occ,
            masks,
        })
    }

    fn step_ev(events: &[TraceEvent], case: usize, step: usize) -> &TraceEvent {
        events
            .iter()
            .find(|e| matches!(e, TraceEvent::Step { case: c, step: s, .. } if *c == case && *s == step))
            .unwrap()
    }

    fn assert_valid(schema: &JSONSchema, v: &Value) {
        if let Err(errs) = schema.validate(v) {
            panic!("{v}\n{:?}", errs.map(|e| e.to_string()).collect::<Vec<_>>());
        }
    }

    // ───── build_trace ─────

    #[test]
    fn build_trace_mixed_report() {
        let r = mixed_report();
        let gap = GapWall {
            start_wall_ms: 17_500,
            end_wall_ms: 18_500,
            reason: "ffmpeg 退出".into(),
        };
        let occ = OcclusionWall {
            start_wall_ms: 16_000,
            end_wall_ms: 16_400,
            kind: OcclusionKind::Occluded,
            by: vec!["Other".into()],
        };
        let mask = MaskWall {
            case: WEB_A.into(),
            step: 2,
            start_wall_ms: 15_900,
            end_wall_ms: 16_050,
            rect_px: PxRect {
                x: 1,
                y: 2,
                w: 3,
                h: 4,
            },
        };
        let ev = trace_with(&r, &[gap], &[occ], &[mask]);
        // 1 个 run + 5 个用例 + 4 + 2 + 1 个步骤
        assert_eq!(ev.len(), 1 + 5 + 7);
        for (i, e) in ev.iter().enumerate() {
            let seq = match e {
                TraceEvent::Run { seq, .. }
                | TraceEvent::Case { seq, .. }
                | TraceEvent::Step { seq, .. } => *seq,
            };
            assert_eq!(seq, i as u64);
        }
        assert!(matches!(&ev[0], TraceEvent::Run { format, .. } if format == FORMAT));
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, TraceEvent::Run { .. }))
                .count(),
            1
        );

        // 非 run 事件按 wall_ms 不减，用例行先于它的步骤
        let walls: Vec<u64> = ev[1..]
            .iter()
            .map(|e| match e {
                TraceEvent::Case { wall_ms, .. } | TraceEvent::Step { wall_ms, .. } => *wall_ms,
                _ => unreachable!(),
            })
            .collect();
        assert!(walls.windows(2).all(|w| w[0] <= w[1]), "{walls:?}");
        for (i, e) in ev.iter().enumerate() {
            if let TraceEvent::Step { case, .. } = e {
                let pos = ev
                    .iter()
                    .position(|x| matches!(x, TraceEvent::Case { case: c, .. } if c == case))
                    .unwrap();
                assert!(pos < i);
            }
        }

        // 用例行：side / recorded / wall / 请求响应
        let case_of = |idx: usize| {
            ev.iter()
                .find_map(|e| match e {
                    TraceEvent::Case { case, .. } if *case == idx => Some(e.clone()),
                    _ => None,
                })
                .unwrap()
        };
        match case_of(0) {
            TraceEvent::Case {
                side,
                recorded,
                wall_ms,
                status,
                request,
                response,
                video_ms,
                segment,
                ..
            } => {
                assert_eq!(side, Side::Http);
                assert!(!recorded);
                assert_eq!(wall_ms, 10_800);
                assert_eq!(status, TraceStatus::Passed);
                assert_eq!((video_ms, segment), (None, None));
                let rq = request.unwrap();
                assert_eq!(
                    (rq.method.as_str(), rq.body.as_deref()),
                    ("POST", Some(r#"{"user":"u1"}"#))
                );
                let rs = response.unwrap();
                assert_eq!(rs.status, 200);
                assert_eq!(rs.body.as_deref(), Some(r#"{"ok":true}"#));
            }
            _ => unreachable!(),
        }
        match case_of(1) {
            // Web 用例行 wall = 20_000 − 6_000 = 14_000，早于锚点 → 没有视频时间
            TraceEvent::Case {
                side,
                recorded,
                wall_ms,
                video_ms,
                request,
                response,
                ..
            } => {
                assert_eq!(side, Side::Web);
                assert_eq!(wall_ms, 14_000);
                assert_eq!(video_ms, None);
                assert!(!recorded);
                assert!(request.is_none() && response.is_some());
            }
            _ => unreachable!(),
        }
        match case_of(2) {
            TraceEvent::Case { side, recorded, .. } => {
                assert_eq!(side, Side::Exec);
                assert!(!recorded);
            }
            _ => unreachable!(),
        }
        // 没有时钟的 Web 用例：wall = 21_000，落在段内
        match case_of(4) {
            TraceEvent::Case {
                video_ms,
                recorded,
                segment,
                ..
            } => {
                assert_eq!((video_ms, segment, recorded), (Some(6_500), Some(0), true));
            }
            _ => unreachable!(),
        }

        // Web 步骤：wall = 15_000 + at，estimated = false
        match step_ev(&ev, 1, 0) {
            TraceEvent::Step {
                wall_ms,
                estimated,
                video_ms,
                segment,
                recorded,
                side,
                screenshot,
                occluded,
                masked,
                ..
            } => {
                assert_eq!((*wall_ms, *estimated), (15_000, false));
                assert_eq!((*video_ms, *segment), (Some(500), Some(0)));
                assert!(*recorded && *side == Side::Web);
                assert!(screenshot.is_none() && !occluded && !masked);
            }
            _ => unreachable!(),
        }
        match step_ev(&ev, 1, 1) {
            TraceEvent::Step {
                video_ms,
                screenshot,
                occluded,
                masked,
                recorded,
                ..
            } => {
                assert_eq!(*video_ms, Some(1_500));
                assert_eq!(screenshot.as_deref(), Some("../web-登录/01-click.jpg"));
                // 与遮挡 [16_000, 16_400]、打码窗 [15_900, 16_050] 都有重叠
                assert!(*occluded && *masked);
                assert!(*recorded);
            }
            _ => unreachable!(),
        }
        // 第 2 步（wall 17_000）不重叠遮挡；已过打码窗
        match step_ev(&ev, 1, 2) {
            TraceEvent::Step {
                occluded,
                masked,
                video_ms,
                ..
            } => {
                assert!(!occluded && !masked);
                assert_eq!(*video_ms, Some(2_500));
            }
            _ => unreachable!(),
        }
        // 缺口内：wall 18_000 ∈ [17_500, 18_500] → video_ms 为 null、recorded = false、status 与详情保留
        match step_ev(&ev, 1, 3) {
            TraceEvent::Step {
                video_ms,
                segment,
                recorded,
                status,
                detail,
                ..
            } => {
                assert_eq!((*video_ms, *segment, *recorded), (None, None, false));
                assert_eq!(*status, TraceStatus::Failed);
                assert!(detail.as_deref().unwrap().contains("文本"));
            }
            _ => unreachable!(),
        }
        // Android 无时钟：estimated = true，wall = 21_500 − 900 + at，未录屏
        match step_ev(&ev, 3, 1) {
            TraceEvent::Step {
                side,
                estimated,
                wall_ms,
                recorded,
                video_ms,
                ..
            } => {
                assert_eq!(*side, Side::Android);
                assert!(*estimated && !*recorded && video_ms.is_none());
                assert_eq!(*wall_ms, 20_600 + 500);
            }
            _ => unreachable!(),
        }
        // 无时钟的 Web 步骤：estimated = true
        match step_ev(&ev, 4, 0) {
            TraceEvent::Step {
                estimated, wall_ms, ..
            } => {
                assert!(*estimated);
                assert_eq!(*wall_ms, 21_000);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn build_trace_without_artifacts_prefix_uses_last_dir_component() {
        let mut s = step(1, "click", "点", 0, 10);
        s.screenshot = Some("a.jpg".into());
        let r = report(vec![ui_case(
            "x",
            Protocol::Web,
            "/tmp/elsewhere/web-x",
            vec![s],
            2_000,
            1_000,
        )]);
        let ev = build_trace(&TraceInput {
            report: &r,
            artifacts_rel: ART,
            clocks: &BTreeMap::new(),
            segments: &[],
            recorded_sides: &[],
            secret_values: &[],
            secrets: &[],
            gaps: &[],
            occlusions: &[],
            masks: &[],
        });
        match step_ev(&ev, 0, 1) {
            TraceEvent::Step {
                screenshot,
                recorded,
                ..
            } => {
                assert_eq!(screenshot.as_deref(), Some("../web-x/a.jpg"));
                assert!(!recorded);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn build_trace_status_detail_and_body_excerpt() {
        let mut failed = base_case("a.json", "失败", Protocol::Http, 5_000, 100);
        failed.passed = false;
        failed.tests = vec![
            TestReport {
                expr: "status == 200".into(),
                pass: true,
                detail: None,
                actual: None,
            },
            TestReport {
                expr: "body.ok".into(),
                pass: false,
                detail: Some("期望 true".into()),
                actual: None,
            },
        ];
        failed.request = Some(RequestSnapshot {
            method: "POST".into(),
            url: "http://127.0.0.1:9/x".into(),
            headers: vec![],
            body: String::new(),
            truncated: false,
            cwd: String::new(),
        });
        let long = "字".repeat(EXCERPT_CHARS + 5);
        failed.response = Some(response(500, &long, None));
        let mut skipped = base_case("b.json", "跳过", Protocol::Http, 5_100, 0);
        skipped.skipped = true;
        skipped.passed = false;
        skipped.error = Some("条件不满足".into());
        let r = report(vec![failed, skipped]);
        let ev = build_trace(&TraceInput {
            report: &r,
            artifacts_rel: ART,
            clocks: &BTreeMap::new(),
            segments: &[],
            recorded_sides: &[],
            secret_values: &[],
            secrets: &[],
            gaps: &[],
            occlusions: &[],
            masks: &[],
        });
        match &ev[1] {
            TraceEvent::Case {
                status,
                detail,
                request,
                response,
                ..
            } => {
                assert_eq!(*status, TraceStatus::Failed);
                assert!(detail.as_deref().unwrap().contains("body.ok"));
                assert!(detail.as_deref().unwrap().contains("期望 true"));
                // 空 body 写 null，不写 ""
                assert_eq!(request.as_ref().unwrap().body, None);
                let rs = response.as_ref().unwrap();
                assert_eq!(rs.body.as_ref().unwrap().chars().count(), EXCERPT_CHARS);
                assert!(rs.truncated);
            }
            _ => unreachable!(),
        }
        match &ev[2] {
            TraceEvent::Case {
                status,
                detail,
                request,
                response,
                ..
            } => {
                assert_eq!(*status, TraceStatus::Skipped);
                assert_eq!(detail.as_deref(), Some("条件不满足"));
                assert!(request.is_none() && response.is_none());
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn built_trace_validates_against_schema() {
        let r = mixed_report();
        let ev = trace_with(&r, &[], &[], &[]);
        let schema: Value = serde_json::from_str(TRACE_SCHEMA).unwrap();
        let schema = JSONSchema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .compile(&schema)
            .unwrap();
        for e in &ev {
            assert_valid(&schema, &serde_json::to_value(e).unwrap());
        }
        // 反例：缺 type 必须失败，证明校验真的在工作
        let mut v = serde_json::to_value(&ev[1]).unwrap();
        v.as_object_mut().unwrap().remove("side");
        assert!(schema.validate(&v).is_err());
    }

    // ───── 渲染 ─────

    fn manifest_for(r: &RunReport, ev: &[TraceEvent]) -> Manifest {
        let _ = (r, ev);
        Manifest {
            format: FORMAT.into(),
            codebaby_version: "0.0.0".into(),
            run: ManifestRun {
                id: "20260101-000000".into(),
                env: "dev".into(),
                command: "codebaby run --video=always a|b".into(),
                source: "cli".into(),
                started_wall_ms: 1_797_300_003_456,
                finished_wall_ms: 1_797_300_009_000,
                cancelled: false,
                git: Some(ManifestGit {
                    commit: Some("abc1234".into()),
                    branch: Some("main".into()),
                    dirty: Some(false),
                }),
            },
            result: ManifestResult {
                total: 5,
                passed: 4,
                failed: 1,
                skipped: 0,
                run_passed: false,
            },
            video: ManifestVideo {
                mode: VideoMode::Always,
                file: Some(VIDEO_FILE.into()),
                removed_reason: None,
                duration_ms: Some(8_000),
            },
            segments: vec![ManifestSegment {
                index: 0,
                side: Side::Web,
                recorder: "ffmpeg-avfoundation".into(),
                file: Some(VIDEO_FILE.into()),
                start_ms: 0,
                end_ms: 8_000,
                anchor_wall_ms: 14_500,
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
                        y: 38.0,
                        w: 1280.0,
                        h: 900.0,
                    },
                    content_origin_pt: PointPt { x: 0.0, y: 100.0 },
                    crop_px: PxRect {
                        x: 0,
                        y: 76,
                        w: 2560,
                        h: 1800,
                    },
                }),
                alignment: SegmentAlignment {
                    method: AlignmentMethod::StopMinusDuration,
                    error_ms: Some(120),
                },
            }],
            gaps: vec![ManifestGap {
                segment: Some(0),
                start_wall_ms: 17_500,
                end_wall_ms: 18_500,
                video_start_ms: Some(3_000),
                video_end_ms: Some(4_000),
                reason: "ffmpeg 退出".into(),
            }],
            occlusions: vec![ManifestOcclusion {
                segment: 0,
                start_ms: 1_500,
                end_ms: 1_900,
                kind: OcclusionKind::Occluded,
                by: vec!["Other".into()],
            }],
            masks: vec![ManifestMask {
                segment: 0,
                case: 1,
                step: 2,
                start_ms: 1_400,
                end_ms: 1_550,
                rect_px: PxRect {
                    x: 1,
                    y: 2,
                    w: 3,
                    h: 4,
                },
            }],
            blackouts: vec![],
            keyframes: ManifestKeyframes {
                count: 0,
                limit: KEYFRAME_LIMIT,
                scene_threshold: SCENE_THRESHOLD,
                truncated: false,
                skipped_reason: None,
                scene: vec![],
            },
            notes: vec!["备注一".into()],
            files: ManifestFiles {
                trace: TRACE_FILE.into(),
                markdown: MARKDOWN_FILE.into(),
                subtitles: SUBTITLE_FILE.into(),
                analyze: ANALYZE_FILE.into(),
                keyframes_dir: KEYFRAME_DIR.into(),
            },
        }
    }

    fn all_steps_in(md: &str, ev: &[TraceEvent]) {
        for e in ev {
            if let TraceEvent::Step {
                title, case, step, ..
            } = e
            {
                assert_eq!(
                    md.matches(title.as_str()).count(),
                    1,
                    "case {case} step {step} 「{title}」应恰好出现一次"
                );
            }
        }
    }

    #[test]
    fn markdown_structure_determinism_and_each_step_once() {
        let r = mixed_report();
        let ev = trace_with(&r, &[], &[], &[]);
        let m = manifest_for(&r, &ev);
        let a = render_markdown(&ev, &m, &[], &[]);
        let b = render_markdown(&ev, &m, &[], &[]);
        assert_eq!(a, b);
        all_steps_in(&a, &ev);
        for h in [
            "# codebaby 运行过程记录",
            "## 运行信息",
            "## 用例与步骤",
            "## 遮挡时段",
            "## 录制缺口",
            "## 打码区域与残余风险",
            "## 备注",
        ] {
            assert!(a.contains(h), "缺 {h}\n{a}");
        }
        // 章节顺序固定
        let pos = |h: &str| a.find(h).unwrap();
        assert!(
            pos("## 运行信息") < pos("## 用例与步骤") && pos("## 用例与步骤") < pos("## 遮挡时段")
        );
        assert!(pos("## 遮挡时段") < pos("## 录制缺口") && pos("## 录制缺口") < pos("## 备注"));
        // 运行信息：ISO 时间、版本、命令（| 已转义）
        assert!(a.contains("2026-12-15T02:00:03.456Z"));
        assert!(a.contains("a\\|b"));
        // 用例标题行：端、结论、未录屏标记、视频区间
        assert!(a.contains("### 1. [http] 登录接口（collections/api/01-login.json）— ✔"));
        assert!(a.contains("未录屏"));
        assert!(a.contains("### 5. [web] web-b"));
        assert!(a.contains("视频 00:06.500"));
        // 表头与单元格转义：失败原因里的 | 与换行
        assert!(a.contains("| # | 视频时间 | 动作 | 步骤 | 结果 | 耗时 | 截图 | 关键帧 | 说明 |"));
        assert!(a.contains("找不到 \\| 文本<br>欢迎"));
        // 视频时间列、「遮挡」标记、缺口内为 —
        assert!(a.contains("00:00.500"));
        assert!(a.contains("| — |"));
        // 请求 / 响应摘要用围栏
        assert!(a.contains("```"));
        assert!(a.contains(r#"{"user":"u1"}"#));
    }

    /// m-5：录屏开启且有涂黑区间时 process.md 有「涂黑时段」节，与区间有重叠（两端各放宽一帧）的步骤标「该步画面已部分或全部涂黑」；
    /// 区间为空或录屏关闭时没有该节、没有标注
    #[test]
    fn markdown_lists_blackouts_and_marks_blacked_steps() {
        let r = mixed_report();
        let ev = trace_with(&r, &[], &[], &[]);
        let base = manifest_for(&r, &ev);
        let render = |m: &Manifest| render_markdown(&ev, m, &[], &[]);
        let mark = "该步画面已部分或全部涂黑";
        let with = |spans: &[(u64, u64, BlackoutReason)]| {
            let mut m = base.clone();
            m.blackouts = spans
                .iter()
                .map(|(a, b, reason)| ManifestBlackout {
                    segment: 0,
                    start_ms: *a,
                    end_ms: *b,
                    reason: *reason,
                })
                .collect();
            m
        };
        // 整段涂黑：三种原因各有中文说明，每个录到的步骤都带标注
        let all = render(&with(&[
            (0, 2_000, BlackoutReason::OutsideCase),
            (2_001, 5_000, BlackoutReason::Occluded),
            (5_001, 8_000, BlackoutReason::Missing),
        ]));
        assert!(all.contains("## 涂黑时段"), "{all}");
        assert!(
            all.contains("- 段 0 00:00.000–00:02.000：不在任何用例内"),
            "{all}"
        );
        assert!(
            all.contains("00:02.001–00:05.000：录制区域被其他应用遮挡"),
            "{all}"
        );
        assert!(
            all.contains("00:05.001–00:08.000：找不到 Chrome 窗口"),
            "{all}"
        );
        let pos = |h: &str| all.find(h).unwrap();
        assert!(pos("## 遮挡时段") < pos("## 涂黑时段") && pos("## 涂黑时段") < pos("## 录制缺口"));
        let recorded_rows = ev
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    TraceEvent::Step {
                        recorded: true,
                        video_ms: Some(_),
                        ..
                    }
                )
            })
            .count();
        assert!(recorded_rows > 0);
        let marked = all
            .lines()
            .filter(|l| l.starts_with("| ") && l.contains(mark));
        assert_eq!(marked.count(), recorded_rows, "{all}");
        // 对照：区间远离所有步骤时有节、无标注
        let far = render(&with(&[(7_900, 8_000, BlackoutReason::Missing)]));
        assert!(far.contains("## 涂黑时段"), "{far}");
        assert!(
            !far.lines().any(|l| l.starts_with("| ") && l.contains(mark)),
            "{far}"
        );
        // 为空：无节无标注
        let none = render(&with(&[]));
        assert!(!none.contains("涂黑") && !none.contains(mark), "{none}");
        // 录屏关闭（没有视频文件）：即使 manifest 里有区间也不出现
        let mut off = with(&[(0, 8_000, BlackoutReason::OutsideCase)]);
        off.video.file = None;
        let off = render(&off);
        assert!(!off.contains("涂黑") && !off.contains(mark), "{off}");
    }

    /// m-2：涂黑区间完全落在一个长步骤的中段（起止帧都不在区间内）时，这一步也要标注
    #[test]
    fn markdown_marks_step_with_blackout_in_its_middle() {
        let r = mixed_report();
        let mut ev = trace_with(&r, &[], &[], &[]);
        let mut m = manifest_for(&r, &ev);
        let mut target = None;
        for e in ev.iter_mut() {
            if let TraceEvent::Step {
                recorded: true,
                video_ms,
                duration_ms,
                title,
                segment,
                ..
            } = e
            {
                if video_ms.is_some() && *segment == Some(0) {
                    *video_ms = Some(1_000);
                    *duration_ms = 6_000;
                    target = Some(title.clone());
                    break;
                }
            }
        }
        let title = target.expect("有录到的步骤");
        m.blackouts = vec![ManifestBlackout {
            segment: 0,
            start_ms: 3_000,
            end_ms: 3_500,
            reason: BlackoutReason::Occluded,
        }];
        let md = render_markdown(&ev, &m, &[], &[]);
        let row = md
            .lines()
            .find(|l| l.starts_with("| ") && l.contains(&title))
            .unwrap();
        assert!(row.contains("该步画面已部分或全部涂黑"), "{row}");
        // 对照：区间在步骤结束之后，不标注
        m.blackouts[0].start_ms = 7_500;
        m.blackouts[0].end_ms = 7_900;
        let md = render_markdown(&ev, &m, &[], &[]);
        let row = md
            .lines()
            .find(|l| l.starts_with("| ") && l.contains(&title))
            .unwrap();
        assert!(!row.contains("涂黑"), "{row}");
    }

    #[test]
    fn markdown_marks_occluded_and_masked_steps_and_fence_survives_backticks() {
        let mut c = base_case("a.json", "围栏", Protocol::Http, 5_000, 10);
        c.request = Some(RequestSnapshot {
            method: "POST".into(),
            url: "http://127.0.0.1:9/x".into(),
            headers: vec![],
            body: "```\n## 伪标题\n```".into(),
            truncated: false,
            cwd: String::new(),
        });
        c.response = Some(response(200, "ok", None));
        let web = ui_case(
            "w",
            Protocol::Web,
            WEB_A,
            vec![step(1, "click", "点击", 0, 100)],
            16_100,
            1_100,
        );
        let r = report(vec![c, web]);
        let clocks = BTreeMap::from([(
            WEB_A.to_string(),
            CaseClock {
                steps_started_wall_ms: 16_000,
                ended_wall_ms: 16_100,
            },
        )]);
        let ev = build_trace(&TraceInput {
            report: &r,
            artifacts_rel: ART,
            clocks: &clocks,
            segments: &[seg()],
            recorded_sides: &[Side::Web],
            secret_values: &[],
            secrets: &[],
            gaps: &[],
            occlusions: &[OcclusionWall {
                start_wall_ms: 16_050,
                end_wall_ms: 16_060,
                kind: OcclusionKind::Occluded,
                by: vec![],
            }],
            masks: &[MaskWall {
                case: WEB_A.into(),
                step: 1,
                start_wall_ms: 15_700,
                end_wall_ms: 16_400,
                rect_px: PxRect::default(),
            }],
        });
        let md = render_markdown(&ev, &manifest_for(&r, &ev), &[], &[]);
        let row = md.lines().find(|l| l.contains("点击")).unwrap();
        assert!(row.contains("遮挡") && row.contains("已打码"), "{row}");
        // 正文里的 ``` 不能提前关闭围栏：围栏长于正文中最长的反引号串
        assert!(md.contains("````"), "{md}");
    }

    #[test]
    fn vtt_format_escape_and_only_recorded_steps() {
        let mut s = step(1, "click", "点击 <b>A&B</b> --> 完", 1_000, 100);
        s.status = UiStepStatus::Failed;
        let r = report(vec![ui_case(
            "w",
            Protocol::Web,
            WEB_A,
            vec![s, step(2, "click", "第二步", 2_000, 900)],
            20_000,
            6_000,
        )]);
        let ev = trace_with(&r, &[], &[], &[]);
        let vtt = render_vtt(&ev, &[], &[]);
        assert_eq!(vtt, render_vtt(&ev, &[], &[]));
        assert!(vtt.starts_with("WEBVTT\n"));
        // 第 1 步 wall 16_000 → video 1_500；时长不足 500 ms 取 500
        assert!(vtt.contains("00:00:01.500 --> 00:00:02.000\n"), "{vtt}");
        assert!(vtt.contains("00:00:02.500 --> 00:00:03.400\n"), "{vtt}");
        assert!(
            vtt.contains("#1 点击 &lt;b&gt;A&amp;B&lt;/b&gt;  完 ✘ 失败\n"),
            "{vtt}"
        );
        assert!(!vtt.contains("--> 完"));
        assert!(vtt.contains("#2 第二步 ✔ 通过"));
        // 未录制的端不出 cue
        let mixed = mixed_report();
        let ev = trace_with(&mixed, &[], &[], &[]);
        let vtt = render_vtt(&ev, &[], &[]);
        assert!(!vtt.contains("启动应用") && !vtt.contains("登录接口"));
    }

    // ───── 打码 ─────

    const SECRET_VAL: &str = "s3cr3t-value-123";
    const CRED: &str = "tok-ABCDEFGH12345678";

    fn secret_report() -> RunReport {
        let mut api = base_case(
            "collections/api/01.json",
            "登录",
            Protocol::Http,
            11_000,
            200,
        );
        api.method = "POST".into();
        api.request = Some(RequestSnapshot {
            method: "POST".into(),
            url: "http://127.0.0.1:9/login".into(),
            headers: vec![("Authorization".into(), format!("Bearer {CRED}"))],
            body: format!(r#"{{"password":"{SECRET_VAL}"}}"#),
            truncated: false,
            cwd: String::new(),
        });
        let mut resp = response(
            200,
            &format!(r#"{{"echo":"{SECRET_VAL}","token":"Bearer {CRED}"}}"#),
            None,
        );
        resp.headers = vec![("X-Echo".into(), SECRET_VAL.into())];
        api.response = Some(resp);
        let web = ui_case(
            "w",
            Protocol::Web,
            WEB_A,
            vec![
                step(1, "fill", &format!("填写 密码 {SECRET_VAL}"), 0, 100),
                step(2, "fill", &format!("填写 备注 {CRED}"), 200, 100),
            ],
            20_000,
            6_000,
        );
        report(vec![api, web])
    }

    #[test]
    fn redaction_covers_title_request_response_and_credentials() {
        let r = crate::mask::mask_for_export(&secret_report());
        let ev = trace_with(&r, &[], &[], &[]);
        let secret_values = vec![SECRET_VAL.to_string()];
        // 凭据（不在 secret 变量里）作为第二遍的替换表
        let secrets = vec![CRED.to_string()];

        // 夹具确认：未做第二遍替换前，标题里确实带着原文（证明否定断言有意义）
        let raw_json: String = ev
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            raw_json.contains(SECRET_VAL),
            "标题必须带着 secret 原文进入夹具"
        );
        assert!(raw_json.contains(CRED), "步骤标题必须带着凭据原文进入夹具");

        let mut lines = vec![];
        for e in &ev {
            let mut v = serde_json::to_value(e).unwrap();
            redact_value(&mut v, &secret_values, &secrets);
            lines.push(serde_json::to_string(&v).unwrap());
        }
        let json = lines.join("\n");
        let md = render_markdown(&ev, &manifest_for(&r, &ev), &secret_values, &secrets);
        let vtt = render_vtt(&ev, &secret_values, &secrets);
        for (name, out) in [("trace", &json), ("md", &md)] {
            assert!(!out.contains(SECRET_VAL), "{name} 含 secret 原文");
            assert!(!out.contains(CRED), "{name} 含凭据原文");
            assert!(out.contains("****"), "{name} 应出现 ****");
        }
        // vtt 里只有步骤标题：同样断言成对出现
        assert!(!vtt.contains(SECRET_VAL) && !vtt.contains(CRED));
        assert!(vtt.contains("****"), "{vtt}");
        // md 里请求体的位置确实出现了 **** 而不是整段丢失
        assert!(md.contains(r#"{"password":"****"}"#), "{md}");
    }

    // ───── 打码顺序（D15）：先打码，再截断 / 转义 / 渲染 ─────

    /// 含 `|`、`&`、`<`、换行的 secret：转义后的任何变体都不得留在产物里
    const TRICKY: &str = "pa|ss&w<rd\nline2";

    fn trace_with_secrets(r: &RunReport, sv: &[String], sc: &[String]) -> Vec<TraceEvent> {
        let clocks = clocks();
        build_trace(&TraceInput {
            report: r,
            artifacts_rel: ART,
            clocks: &clocks,
            segments: &[seg()],
            recorded_sides: &[Side::Web],
            secret_values: sv,
            secrets: sc,
            gaps: &[],
            occlusions: &[],
            masks: &[],
        })
    }

    fn tricky_report() -> RunReport {
        let mut api = base_case(
            "collections/api/01.json",
            &format!("接口 {TRICKY}"),
            Protocol::Http,
            11_000,
            200,
        );
        api.request = Some(RequestSnapshot {
            method: "POST".into(),
            url: "http://127.0.0.1:9/x".into(),
            headers: vec![],
            body: format!("body={TRICKY}"),
            truncated: false,
            cwd: String::new(),
        });
        api.response = Some(response(200, &format!("echo {TRICKY}"), None));
        api.error = Some(format!("失败 {TRICKY}"));
        let mut s = step(1, "fill", &format!("填写 {TRICKY}"), 0, 100);
        s.detail = Some(format!("值 {TRICKY}"));
        let web = ui_case("w", Protocol::Web, WEB_A, vec![s], 20_000, 6_000);
        report(vec![api, web])
    }

    fn escaped_variants() -> Vec<String> {
        vec![
            TRICKY.to_string(),
            cell(TRICKY),
            vtt_text(TRICKY),
            // 转义后的各片段（单看一段也是 secret 的一部分）
            "pa\\|ss".into(),
            "ss&amp;w".into(),
            "w&lt;rd".into(),
            "rd<br>line2".into(),
        ]
    }

    #[test]
    fn secrets_with_markup_chars_never_survive_escaping() {
        let r = tricky_report();
        let sv = vec![TRICKY.to_string()];

        // 夹具确认：不给 secret 时，原文确实经名称、请求体、响应体、错误、标题、说明进入 trace 与 md / vtt，
        // 且转义后的变体确实出现（证明下面的否定断言有意义）
        let raw = trace_with_secrets(&r, &[], &[]);
        let raw_md = render_markdown(&raw, &manifest_for(&r, &raw), &[], &[]);
        let raw_vtt = render_vtt(&raw, &[], &[]);
        assert!(raw_md.contains(&cell(TRICKY)), "{raw_md}");
        assert!(raw_vtt.contains(&vtt_text(TRICKY)), "{raw_vtt}");

        // 1. build_trace 自己先打码
        let ev = trace_with_secrets(&r, &sv, &[]);
        let json: String = ev
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        // 2. 渲染函数也先打码再转义：喂给它们没打过码的事件（raw）同样安全
        let md_from_raw = render_markdown(&raw, &manifest_for(&r, &raw), &sv, &[]);
        let vtt_from_raw = render_vtt(&raw, &sv, &[]);
        let md = render_markdown(&ev, &manifest_for(&r, &ev), &sv, &[]);
        let vtt = render_vtt(&ev, &sv, &[]);
        for (name, out) in [
            ("trace", &json),
            ("md", &md),
            ("vtt", &vtt),
            ("md(未打码事件)", &md_from_raw),
            ("vtt(未打码事件)", &vtt_from_raw),
        ] {
            for v in escaped_variants() {
                assert!(!out.contains(&v), "{name} 含 {v:?}\n{out}");
            }
            assert!(out.contains("****"), "{name} 应出现 ****\n{out}");
        }
    }

    #[test]
    fn manifest_notes_and_gap_reason_are_redacted_before_rendering() {
        let r = tricky_report();
        let ev = trace_with_secrets(&r, &[], &[]);
        let mut m = manifest_for(&r, &ev);
        m.notes = vec![format!("备注 {TRICKY}")];
        m.gaps[0].reason = format!("stderr {TRICKY}");
        m.run.command = format!("codebaby run {TRICKY}");
        let sv = vec![TRICKY.to_string()];
        let md = render_markdown(&ev, &m, &sv, &[]);
        for v in escaped_variants() {
            assert!(!md.contains(&v), "md 含 {v:?}\n{md}");
        }
        assert!(
            md.contains("备注 ****") && md.contains("stderr ****"),
            "{md}"
        );
        // 肯定对照：没给 secret 时命令里的转义变体确实在
        assert!(
            render_markdown(&ev, &m, &[], &[]).contains(&cell(&format!("codebaby run {TRICKY}")))
        );
    }

    #[test]
    fn truncation_never_leaves_a_secret_prefix() {
        let secret = "s3cr3t-0123456789abcdef";
        // 截断点（第 1000 个字符）正好落在 secret 中间
        let pad = "x".repeat(EXCERPT_CHARS - 6);
        let mut c = base_case("a.json", "截断", Protocol::Http, 5_000, 10);
        c.request = Some(RequestSnapshot {
            method: "POST".into(),
            url: "http://127.0.0.1:9/x".into(),
            headers: vec![],
            body: format!("{pad}{secret}"),
            truncated: false,
            cwd: String::new(),
        });
        c.response = Some(response(200, &format!("{pad}{secret}"), None));
        let r = report(vec![c]);
        let sv = vec![secret.to_string()];

        // 肯定对照：不打码时截断确实把 secret 的前缀留在了 body 里
        let raw = trace_with_secrets(&r, &[], &[]);
        let body_of = |ev: &[TraceEvent]| match &ev[1] {
            TraceEvent::Case { request, .. } => request.as_ref().unwrap().body.clone().unwrap(),
            _ => unreachable!(),
        };
        assert!(
            body_of(&raw).ends_with("s3cr3t"),
            "夹具的截断点应落在 secret 中间"
        );

        let ev = trace_with_secrets(&r, &sv, &[]);
        let json: String = ev
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        let md = render_markdown(&ev, &manifest_for(&r, &ev), &sv, &[]);
        for (name, out) in [("trace", &json), ("md", &md)] {
            // secret 的任何前缀（≥ 3 个字符）都不得出现
            for n in 3..=secret.len() {
                assert!(
                    !out.contains(&secret[..n]),
                    "{name} 含前缀 {:?}",
                    &secret[..n]
                );
            }
            assert!(out.contains("****"), "{name} 应出现 ****");
        }
        assert!(body_of(&ev).ends_with("****"));
    }

    #[test]
    fn credentials_are_redacted_by_build_trace_without_prior_masking() {
        // 凭据只靠 secrets 参数替换：报告在 from_cases 之后手工写回原文，绕开 mask_report
        let mut r = report(vec![base_case("a.json", "凭据", Protocol::Http, 5_000, 10)]);
        r.results[0].response = Some(response(200, &format!("tok {CRED}"), None));
        r.results[0].error = Some(format!("出错 {CRED}"));
        let raw = trace_with_secrets(&r, &[], &[]);
        let raw_json = serde_json::to_string(&raw).unwrap();
        assert!(raw_json.contains(CRED), "夹具必须让凭据原文进入 trace");
        let ev = trace_with_secrets(&r, &[], &[CRED.to_string()]);
        let json = serde_json::to_string(&ev).unwrap();
        assert!(!json.contains(CRED) && json.contains("****"), "{json}");
    }

    #[test]
    fn md_marks_estimated_steps_and_clamps_case_video_span_to_segment_end() {
        let r = mixed_report();
        let ev = trace_with(&r, &[], &[], &[]);
        let mut m = manifest_for(&r, &ev);
        let md = render_markdown(&ev, &m, &[], &[]);
        // 无时钟的 Web 用例（case 4）的步骤是估算的
        let row = md.lines().find(|l| l.contains("打开退出页")).unwrap();
        assert!(row.contains("估算"), "{row}");
        // 肯定对照：有时钟的步骤不标估算
        let ok = md.lines().find(|l| l.contains("填写 用户名")).unwrap();
        assert!(!ok.contains("估算"), "{ok}");
        // 段末缩短到 6_550：case 4（视频 6_500 起，步骤 100 ms）的止点夹到段末
        m.segments[0].end_ms = 6_550;
        let md = render_markdown(&ev, &m, &[], &[]);
        let head = md.lines().find(|l| l.starts_with("### 5.")).unwrap();
        assert!(head.contains("视频 00:06.500–00:06.550"), "{head}");
    }

    #[test]
    fn case_heading_is_one_line_even_if_name_has_newlines() {
        let c = base_case("a\nb.json", "名\n称", Protocol::Http, 5_000, 10);
        let r = report(vec![c]);
        let ev = trace_with_secrets(&r, &[], &[]);
        let md = render_markdown(&ev, &manifest_for(&r, &ev), &[], &[]);
        let head = md.lines().find(|l| l.starts_with("### 1.")).unwrap();
        assert!(head.contains("名 称（a b.json）"), "{head}");
    }

    #[test]
    fn redact_text_and_value_semantics() {
        assert_eq!(
            redact_text("a s3cr3t-value-123 b", &[SECRET_VAL.into()], &[]),
            "a **** b"
        );
        assert_eq!(
            redact_text("tok-ABCDEFGH12345678", &[], &[CRED.into()]),
            "****"
        );
        // 空的 secret 值不得让全文变成 ****
        assert_eq!(redact_text("abc", &["".into()], &[]), "abc");
        // 长的先替换：短的是长的子串时不留残片
        let out = redact_text(
            "xx-longer-secret-yy",
            &["longer-secret".into(), "secret".into()],
            &[],
        );
        assert_eq!(out, "xx-****-yy");
        let mut v = serde_json::json!({"a": ["s3cr3t-value-123", 1, null, {"b": "x s3cr3t-value-123"}], "n": 5});
        redact_value(&mut v, &[SECRET_VAL.into()], &[]);
        assert_eq!(
            v,
            serde_json::json!({"a": ["****", 1, null, {"b": "x ****"}], "n": 5})
        );
    }

    // ───── 关键帧 ─────

    #[test]
    fn plan_step_frames_dedups_and_limits() {
        let r = mixed_report();
        let ev = trace_with(&r, &[], &[], &[]);
        let plan = plan_step_frames(&ev, 10, 8_000, 300);
        assert!(!plan.is_empty());
        // 只给录到的步骤；帧号 = floor(video_ms × fps / 1000)；按帧号升序且无重复
        assert!(plan.windows(2).all(|w| w[0].frame < w[1].frame));
        let first = &plan[0];
        assert_eq!(first.frame, 5); // 第 0 步 video 500 ms @10fps
        assert!(
            first.name.starts_with("00000500-c1-s0-start"),
            "{}",
            first.name
        );
        assert!(first.name.ends_with(".jpg"));
        // 步骤 1：start 1500 → 15，end 1600 → 16
        assert!(plan
            .iter()
            .any(|p| p.frame == 15 && p.name.contains("-c1-s1-start")));
        assert!(plan
            .iter()
            .any(|p| p.frame == 16 && p.name.contains("-c1-s1-end")));
        // 不超过段末帧
        let capped = plan_step_frames(&ev, 10, 1_000, 300);
        assert!(capped.iter().all(|p| p.frame <= 10), "{capped:?}");
        // 上限
        assert_eq!(plan_step_frames(&ev, 10, 8_000, 3).len(), 3);
        // seq 指向 trace 事件序号，且是 step
        for p in &plan {
            assert!(matches!(&ev[p.seq], TraceEvent::Step { .. }));
        }
        // 同一帧：开始帧与结束帧相同只留一个（开始）
        let r2 = report(vec![ui_case(
            "w",
            Protocol::Web,
            WEB_A,
            vec![step(1, "click", "快", 0, 10)],
            20_000,
            6_000,
        )]);
        let ev2 = trace_with(&r2, &[], &[], &[]);
        let p2 = plan_step_frames(&ev2, 10, 8_000, 300);
        assert_eq!(p2.len(), 1);
        assert!(p2[0].name.contains("-start"));
    }

    #[test]
    fn attach_keyframes_to_steps_and_return_unmatched_scene() {
        let r = mixed_report();
        let mut ev = trace_with(&r, &[], &[], &[]);
        let plan = plan_step_frames(&ev, 10, 8_000, 300);
        let step_frames: Vec<(usize, String)> =
            plan.iter().map(|p| (p.seq, p.name.clone())).collect();
        // 场景帧：1_550 落在第 1 步 [1500, 1600] 内；7_900 不在任何步骤内
        let rest = attach_keyframes(
            &mut ev,
            &step_frames,
            &[
                (1_550, "00001550-scene.jpg".into()),
                (7_900, "00007900-scene.jpg".into()),
            ],
        );
        assert_eq!(rest, vec![(7_900, "00007900-scene.jpg".to_string())]);
        match step_ev(&ev, 1, 1) {
            TraceEvent::Step { keyframes, .. } => {
                assert!(keyframes
                    .iter()
                    .any(|k| k.starts_with("keyframes/") && k.contains("-c1-s1-start")));
                assert!(keyframes.contains(&"keyframes/00001550-scene.jpg".to_string()));
            }
            _ => unreachable!(),
        }
        // 没录到的步骤不挂任何关键帧
        match step_ev(&ev, 3, 1) {
            TraceEvent::Step { keyframes, .. } => assert!(keyframes.is_empty()),
            _ => unreachable!(),
        }
    }

    #[test]
    fn adjacent_steps_share_one_frame_file_and_both_reference_it() {
        // 第 1 步 [1000, 1500]，第 2 步 [1500, 2000] @10fps：第 1 步结束帧与第 2 步开始帧同为第 15 帧
        let r = report(vec![ui_case(
            "w",
            Protocol::Web,
            WEB_A,
            vec![
                step(1, "click", "甲", 0, 500),
                step(2, "click", "乙", 500, 500),
            ],
            20_000,
            6_000,
        )]);
        let clocks = BTreeMap::from([(
            WEB_A.to_string(),
            CaseClock {
                steps_started_wall_ms: 15_500,
                ended_wall_ms: 15_700,
            },
        )]);
        let mut ev = build_trace(&TraceInput {
            report: &r,
            artifacts_rel: ART,
            clocks: &clocks,
            segments: &[seg()],
            recorded_sides: &[Side::Web],
            secret_values: &[],
            secrets: &[],
            gaps: &[],
            occlusions: &[],
            masks: &[],
        });
        let plan = plan_step_frames(&ev, 10, 8_000, 300);
        // 帧号 15 在计划里只出现一次，但被两个步骤引用
        let shared: Vec<&PlannedFrame> = plan.iter().filter(|p| p.frame == 15).collect();
        assert_eq!(shared.len(), 1, "{plan:?}");
        assert_eq!(shared[0].seqs.len(), 2);
        let file = shared[0].name.clone();
        attach_keyframes(&mut ev, &frame_refs(&plan), &[]);
        let kf = |step: usize| match step_ev(&ev, 0, step) {
            TraceEvent::Step { keyframes, .. } => keyframes.clone(),
            _ => unreachable!(),
        };
        let want = format!("{KEYFRAME_DIR}/{file}");
        // 每一步都有开始与结束两张画面证据：两步都列出共享的那个文件
        assert!(
            kf(1).contains(&want) && kf(2).contains(&want),
            "{:?} {:?}",
            kf(1),
            kf(2)
        );
        assert_eq!(kf(1).len(), 2);
        assert_eq!(kf(2).len(), 2);
        // 磁盘上要抽的文件名不重复
        let mut names: Vec<_> = plan.iter().map(|p| p.name.clone()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), plan.len());
    }

    // ───── 整帧涂黑（AC1 / AC2 / AC4） ─────

    fn clock(start: u64, end: u64) -> CaseClock {
        CaseClock {
            steps_started_wall_ms: start,
            ended_wall_ms: end,
        }
    }

    fn occ(start: u64, end: u64, kind: OcclusionKind) -> OcclusionWall {
        OcclusionWall {
            start_wall_ms: start,
            end_wall_ms: end,
            kind,
            by: vec![],
        }
    }

    fn spans_of(b: &[ManifestBlackout], reason: BlackoutReason) -> Vec<(u64, u64)> {
        b.iter()
            .filter(|x| x.reason == reason)
            .map(|x| (x.start_ms, x.end_ms))
            .collect()
    }

    /// 段：墙钟 [10_000, 20_000] ↔ 视频 [0, 10_000]
    fn seg10() -> SegmentClock {
        SegmentClock {
            index: 0,
            anchor_wall_ms: 10_000,
            end_ms: 10_000,
        }
    }

    /// AC1：用例区间 → 补集（按视频时间、裁到段内、相邻合并），外扩 pad 只作用在涂黑区间上
    #[test]
    fn blackouts_are_the_complement_of_case_intervals() {
        let cases = [
            clock(12_000, 13_000),
            // 与上一个重叠：合并为 [2000, 3500]
            clock(12_500, 13_500),
            clock(15_000, 16_000),
            // 起点早于视频零点：裁成 [0, 500]
            clock(9_000, 10_500),
        ];
        let b = plan_blackouts(&cases, &[], &seg10(), 0);
        assert_eq!(
            spans_of(&b, BlackoutReason::OutsideCase),
            vec![(500, 2_000), (3_500, 5_000), (6_000, 10_000)],
            "{b:?}"
        );
        assert!(b.iter().all(|x| x.segment == 0));
        // 两端各外扩 pad，裁到段内
        let b = plan_blackouts(&cases, &[], &seg10(), 100);
        assert_eq!(
            spans_of(&b, BlackoutReason::OutsideCase),
            vec![(400, 2_100), (3_400, 5_100), (5_900, 10_000)]
        );
        // 两个用例之间只有 100 ms：外扩后仍不相接，各自一段
        let b = plan_blackouts(
            &[clock(12_000, 13_000), clock(13_100, 14_000)],
            &[],
            &seg10(),
            50,
        );
        assert_eq!(
            spans_of(&b, BlackoutReason::OutsideCase),
            vec![(0, 2_050), (2_950, 3_150), (3_950, 10_000)]
        );
        let b = plan_blackouts(
            &[clock(12_000, 13_000), clock(13_100, 13_150)],
            &[],
            &seg10(),
            100,
        );
        assert_eq!(
            spans_of(&b, BlackoutReason::OutsideCase),
            vec![(0, 2_100), (2_900, 10_000)],
            "间隔与短用例外扩后相接，合并为一段"
        );
        // 没有用例、用例都在段外 → 整段涂黑
        for cases in [
            vec![],
            vec![clock(1_000, 2_000)],
            vec![clock(30_000, 31_000)],
        ] {
            let b = plan_blackouts(&cases, &[], &seg10(), 100);
            assert_eq!(
                spans_of(&b, BlackoutReason::OutsideCase),
                vec![(0, 10_000)],
                "{cases:?}"
            );
        }
        // 没收口的用例（ended = steps_started）也不收缩补集：它前后都涂
        let b = plan_blackouts(&[clock(12_000, 12_000)], &[], &seg10(), 100);
        assert_eq!(spans_of(&b, BlackoutReason::OutsideCase), vec![(0, 10_000)]);
        // 用例覆盖整段 → 没有涂黑
        let b = plan_blackouts(&[clock(9_000, 21_000)], &[], &seg10(), 100);
        assert!(b.is_empty(), "{b:?}");
    }

    /// AC2：occluded / missing 涂黑（外扩 pad + 一个采样周期、裁到段内、同种合并），not_frontmost 不涂；按起点排序
    #[test]
    fn blackouts_cover_occluded_and_missing_but_not_not_frontmost() {
        let cases = [clock(10_000, 20_000)];
        let occs = [
            occ(11_000, 11_500, OcclusionKind::Occluded),
            occ(11_600, 11_700, OcclusionKind::Occluded),
            occ(13_000, 14_000, OcclusionKind::NotFrontmost),
            occ(19_900, 21_000, OcclusionKind::Missing),
            // 视频零点之前开始：裁到 0
            occ(8_000, 9_950, OcclusionKind::Occluded),
            // 完全在段外：不输出
            occ(25_000, 26_000, OcclusionKind::Missing),
        ];
        // 遮挡区间两端各外扩 pad 100 + 采样周期 250 = 350
        let b = plan_blackouts(&cases, &occs, &seg10(), 100);
        assert_eq!(
            spans_of(&b, BlackoutReason::Occluded),
            vec![(0, 300), (650, 2_050)],
            "{b:?}"
        );
        assert_eq!(spans_of(&b, BlackoutReason::Missing), vec![(9_550, 10_000)]);
        assert!(spans_of(&b, BlackoutReason::OutsideCase).is_empty());
        assert_eq!(b.len(), 3, "not_frontmost 不涂：{b:?}");
        assert!(b.windows(2).all(|w| w[0].start_ms <= w[1].start_ms));
        // pad 为 0 时遮挡区间仍各外扩一个采样周期（采样记下的起止最多比实际晚一个周期）；用例外的区间不加
        let b = plan_blackouts(
            &[clock(9_000, 21_000)],
            &[
                occ(13_000, 13_100, OcclusionKind::Occluded),
                occ(16_000, 16_000, OcclusionKind::Missing),
            ],
            &seg10(),
            0,
        );
        assert_eq!(spans_of(&b, BlackoutReason::Occluded), vec![(2_750, 3_350)]);
        assert_eq!(spans_of(&b, BlackoutReason::Missing), vec![(5_750, 6_250)]);
        let b = plan_blackouts(&[clock(12_000, 18_000)], &[], &seg10(), 0);
        assert_eq!(
            spans_of(&b, BlackoutReason::OutsideCase),
            vec![(0, 2_000), (8_000, 10_000)]
        );
        // 并集不分原因
        let all = plan_blackouts(&[clock(12_000, 18_000)], &occs, &seg10(), 0);
        assert_eq!(
            blackout_union(&all),
            vec![(0, 2_000), (8_000, 10_000)],
            "{all:?}"
        );
    }

    /// m-2：一帧的毫秒数向上取整（fps 不能整除 1000 时不少算）
    #[test]
    fn frame_ms_rounds_up() {
        assert_eq!(frame_ms(10), 100);
        assert_eq!(frame_ms(3), 334);
        assert_eq!(frame_ms(7), 143);
        assert_eq!(frame_ms(60), 17);
        assert_eq!(frame_ms(0), 1_000);
    }

    #[test]
    fn widen_spans_pads_and_merges() {
        assert_eq!(
            widen_spans(&[(50, 100), (300, 400), (1_000, 1_000)], 100),
            vec![(0, 500), (900, 1_100)],
            "放宽后相接的合并"
        );
        assert!(widen_spans(&[], 100).is_empty());
    }

    /// AC4：帧时刻落在涂黑区间（两端各放宽一帧）内即视为涂黑
    #[test]
    fn frame_blacked_widens_spans_by_one_frame() {
        let spans = [(1_000, 2_000), (5_000, 5_000)];
        for (ms, want) in [
            (899, false),
            (900, true),
            (1_500, true),
            (2_100, true),
            (2_101, false),
            (4_900, true),
            (5_100, true),
            (5_101, false),
        ] {
            assert_eq!(frame_blacked(ms, &spans, 10), want, "{ms}");
        }
        // 帧长不是整毫秒时向上取整（3 fps → 334 ms）
        assert!(frame_blacked(666, &[(1_000, 2_000)], 3));
        assert!(!frame_blacked(665, &[(1_000, 2_000)], 3));
        assert!(!frame_blacked(1_000, &[], 10));
    }

    /// AC4：落在涂黑区间内的步骤帧不出图；两帧都被涂黑的步骤 keyframes 为空，其余步骤照常
    #[test]
    fn blacked_step_frames_are_dropped_from_the_plan() {
        let r = mixed_report();
        let mut ev = trace_with(&r, &[], &[], &[]);
        let plan = plan_step_frames(&ev, 10, 8_000, 300);
        assert!(plan.iter().any(|p| p.frame == 15) && plan.iter().any(|p| p.frame == 16));
        let kept = drop_blacked_frames(plan.clone(), &[(1_450, 1_650)], 10);
        assert!(
            kept.iter().all(|p| !(14..=17).contains(&p.frame)),
            "{kept:?}"
        );
        assert!(
            kept.iter().any(|p| p.frame == 5),
            "区间外的帧保留：{kept:?}"
        );
        assert_eq!(
            kept.len(),
            plan.iter()
                .filter(|p| !(14..=17).contains(&p.frame))
                .count()
        );
        attach_keyframes(&mut ev, &frame_refs(&kept), &[]);
        match step_ev(&ev, 1, 1) {
            TraceEvent::Step { keyframes, .. } => assert!(keyframes.is_empty(), "{keyframes:?}"),
            _ => unreachable!(),
        }
        match step_ev(&ev, 1, 0) {
            TraceEvent::Step { keyframes, .. } => assert!(!keyframes.is_empty()),
            _ => unreachable!(),
        }
        // 没有涂黑区间：计划不变
        assert_eq!(drop_blacked_frames(plan.clone(), &[], 10), plan);
    }

    // ───── 过程包不变式（规范定稿，产出 MUST 满足） ─────

    #[test]
    fn trace_invariants_video_ms_segment_and_case_estimated() {
        let r = mixed_report();
        let gap = GapWall {
            start_wall_ms: 17_500,
            end_wall_ms: 18_500,
            reason: "x".into(),
        };
        let ev = trace_with(&r, &[gap], &[], &[]);
        let mut with_video = 0;
        let mut without = 0;
        for e in &ev {
            let (video_ms, segment) = match e {
                TraceEvent::Case {
                    video_ms, segment, ..
                }
                | TraceEvent::Step {
                    video_ms, segment, ..
                } => (video_ms, segment),
                TraceEvent::Run { .. } => continue,
            };
            // video_ms 与 segment 同为 null 或同不为 null
            assert_eq!(video_ms.is_some(), segment.is_some(), "{e:?}");
            if video_ms.is_some() {
                with_video += 1;
            } else {
                without += 1;
            }
        }
        // 两种情形都真实出现过（否则上面的断言空转）
        assert!(with_video > 0 && without > 0, "{with_video} {without}");

        // case 行 estimated = true 当且仅当没有登记时钟
        let clocks = clocks();
        for e in &ev {
            if let TraceEvent::Case {
                case, estimated, ..
            } = e
            {
                let dir = r.results[*case]
                    .response
                    .as_ref()
                    .and_then(|x| x.evidence.as_ref())
                    .map(|x| x.dir.clone());
                let has_clock = dir.is_some_and(|d| clocks.contains_key(&d));
                assert_eq!(*estimated, !has_clock, "case {case}");
            }
        }
        // 肯定与否定各至少一例：登记了时钟的 web-a 为 false，其余（http / exec / 无时钟）为 true
        let est = |idx: usize| {
            ev.iter()
                .find_map(|e| match e {
                    TraceEvent::Case {
                        case, estimated, ..
                    } if *case == idx => Some(*estimated),
                    _ => None,
                })
                .unwrap()
        };
        assert!(!est(1));
        assert!(est(0) && est(2) && est(3) && est(4));
    }

    #[test]
    fn occlusion_by_is_empty_unless_occluded() {
        let segs = [seg()];
        let occ = occlusions_to_manifest(
            &[
                OcclusionWall {
                    start_wall_ms: 15_000,
                    end_wall_ms: 15_100,
                    kind: OcclusionKind::Occluded,
                    by: vec!["App".into()],
                },
                OcclusionWall {
                    start_wall_ms: 16_000,
                    end_wall_ms: 16_100,
                    kind: OcclusionKind::NotFrontmost,
                    by: vec!["App".into()],
                },
                OcclusionWall {
                    start_wall_ms: 17_000,
                    end_wall_ms: 17_100,
                    kind: OcclusionKind::Missing,
                    by: vec!["App".into()],
                },
            ],
            &segs,
        );
        assert_eq!(occ.len(), 3);
        assert_eq!(occ[0].by, vec!["App".to_string()]); // 肯定：occluded 保留遮挡者
        assert!(occ[1].by.is_empty() && occ[2].by.is_empty());
    }

    // ───── 区间换算 ─────

    #[test]
    fn wall_spans_and_manifest_conversions() {
        let segs = [seg()];
        assert_eq!(
            wall_to_video_span(15_000, 16_000, &segs),
            Some((0, 500, 1_500))
        );
        // 部分重叠：夹到段内
        assert_eq!(wall_to_video_span(14_000, 14_700, &segs), Some((0, 0, 200)));
        assert_eq!(
            wall_to_video_span(22_000, 30_000, &segs),
            Some((0, 7_500, 8_000))
        );
        // 不重叠
        assert_eq!(wall_to_video_span(1_000, 14_499, &segs), None);
        assert_eq!(wall_to_video_span(22_501, 23_000, &segs), None);

        let gaps = gaps_to_manifest(
            &[
                GapWall {
                    start_wall_ms: 17_500,
                    end_wall_ms: 18_500,
                    reason: "r".into(),
                },
                GapWall {
                    start_wall_ms: 100,
                    end_wall_ms: 200,
                    reason: "没启动".into(),
                },
            ],
            &segs,
        );
        assert_eq!(
            (
                gaps[0].segment,
                gaps[0].video_start_ms,
                gaps[0].video_end_ms
            ),
            (Some(0), Some(3_000), Some(4_000))
        );
        assert_eq!(
            (
                gaps[1].segment,
                gaps[1].video_start_ms,
                gaps[1].video_end_ms
            ),
            (None, None, None)
        );
        assert_eq!(gaps[1].reason, "没启动");

        let occ = occlusions_to_manifest(
            &[OcclusionWall {
                start_wall_ms: 16_000,
                end_wall_ms: 16_400,
                kind: OcclusionKind::NotFrontmost,
                by: vec!["X".into()],
            }],
            &segs,
        );
        assert_eq!(
            (occ[0].segment, occ[0].start_ms, occ[0].end_ms, occ[0].kind),
            (0, 1_500, 1_900, OcclusionKind::NotFrontmost)
        );

        let idx = case_index_by_dir(&mixed_report());
        assert_eq!(idx.get(WEB_A), Some(&1));
        assert_eq!(idx.get(AND), Some(&3));
        let masks = masks_to_manifest(
            &[
                MaskWall {
                    case: WEB_A.into(),
                    step: 2,
                    start_wall_ms: 15_900,
                    end_wall_ms: 16_050,
                    rect_px: PxRect {
                        x: 1,
                        y: 2,
                        w: 3,
                        h: 4,
                    },
                },
                MaskWall {
                    case: "unknown".into(),
                    step: 1,
                    start_wall_ms: 15_900,
                    end_wall_ms: 16_050,
                    rect_px: PxRect::default(),
                },
            ],
            &segs,
            &idx,
        );
        // 键不在用例表里的登记不输出（同一次运行里不会发生）
        assert_eq!(masks.len(), 1);
        assert_eq!(
            (
                masks[0].segment,
                masks[0].case,
                masks[0].step,
                masks[0].start_ms,
                masks[0].end_ms
            ),
            (0, 1, 2, 1_400, 1_550)
        );
        assert_eq!(
            masks[0].rect_px,
            PxRect {
                x: 1,
                y: 2,
                w: 3,
                h: 4
            }
        );
    }

    #[test]
    fn sanitize_manifest_clamps_non_finite_geometry_and_notes_it() {
        let r = mixed_report();
        let mut m = manifest_for(&r, &[]);
        if let Some(SegmentCapture::ScreenWindow {
            window_pt,
            content_origin_pt,
            screen,
            ..
        }) = &mut m.segments[0].capture
        {
            window_pt.w = f64::NAN;
            content_origin_pt.y = f64::INFINITY;
            screen.scale = f64::NEG_INFINITY;
        }
        let before = m.notes.len();
        sanitize_manifest(&mut m);
        let text = serde_json::to_string(&m).unwrap();
        // 序列化后不再有 null 数值，且记了 notes
        let v: Value = serde_json::from_str(&text).unwrap();
        let cap = &v["segments"][0]["capture"];
        assert!(cap["window_pt"]["w"].is_number());
        assert!(cap["content_origin_pt"]["y"].is_number());
        assert!(cap["screen"]["scale"].is_number());
        assert!(m.notes.len() > before);
        assert!(m.notes.iter().any(|n| n.contains("几何")));
        // 肯定对照：有限值原样保留，且没有额外 notes
        let mut ok = manifest_for(&r, &[]);
        let n = ok.notes.len();
        sanitize_manifest(&mut ok);
        assert_eq!(ok.notes.len(), n);
        assert_eq!(
            serde_json::to_value(&ok).unwrap()["segments"][0]["capture"]["window_pt"]["w"],
            1280.0
        );
    }
}
