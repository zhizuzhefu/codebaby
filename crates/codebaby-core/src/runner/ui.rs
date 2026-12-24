//! 界面用例（Web / Android / Mac 桌面）的步骤循环：各驱动共用。
//!
//! 每一步：替换变量 → 自动等待目标（出现、可见、可用、位置稳定、没被遮挡）→ 操作 → 等界面稳定 → 截图留证。
//! 点击类截图在操作前拍并标出点击位置（红框 + 圆点），输入类在操作后拍并框出输入框，
//! 断言 / 等待通过时框出验证到的元素（绿框）；失败时另存现场（页面结构、控制台、网络 / logcat）。
use super::{discover, leftover_error, CaseResult, Exchanged, RunEvent, RunOptions, Runner};
use crate::config::ui::ScreenshotPolicy;
use crate::config::{
    CaptureSource, IfBlock, Locator, Protocol, Repeat, Scroll, ScrollBy, TestCase, TextExpect,
    TextNe, UiAction, UiKind, UiState, UiStep,
};
use crate::engine::cdp::{self, Browser};
use crate::engine::ui::{
    self as eui, Actionable, Element, Mark, MarkKind, StepRecord, UiDriver, UiEvidence,
    UiStepStatus,
};
use crate::script::{ReqData, RespData, TestOutcome};
use crate::vars::{VarVal, Vars};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 每一步等待的缺省超时
pub const DEFAULT_STEP_TIMEOUT_MS: u64 = 10_000;
/// `optional: true` 且未显式指定单步 timeout 时的短探测默认超时（避免无弹窗时空等完整用例级超时）
pub const DEFAULT_OPTIONAL_TIMEOUT_MS: u64 = 2_000;

fn effective_step_timeout_ms(step: &UiStep, default_timeout: u64) -> u64 {
    match step.timeout_ms {
        Some(ms) => ms.max(1),
        None if step.optional == Some(true) => {
            default_timeout.clamp(1, DEFAULT_OPTIONAL_TIMEOUT_MS)
        }
        None => default_timeout.max(1),
    }
}

/// 一次运行里共享的界面资源：浏览器只启动一次（每个用例一个独立上下文），APK 只装一次
#[derive(Default)]
pub struct UiResources {
    browser: Option<Browser>,
    installed: Vec<PathBuf>,
    /// 不在项目里运行时的证据目录（临时目录）
    fallback_dir: Option<PathBuf>,
}

/// 证据目录（`.codebaby/runs/<运行 ID>/`），由 session / workflow / verify 设置
#[derive(Debug, Clone)]
pub struct ArtifactsDir {
    /// 项目根：证据路径相对它记录
    pub root: PathBuf,
    /// 本次运行的证据目录（绝对路径）
    pub dir: PathBuf,
}

/// 打开页面 / 启动应用（步骤 0）
enum Open {
    Goto(String),
    Launch(bool),
    /// 接管设备当前的界面（Android attach）：不启动、不关闭
    Attach,
    /// 连上远程桌面（VNC）：参数是报告里显示的远端
    Connect(String),
}

/// 一步的执行结果
struct Done {
    /// 截图上的标记；None = 不截图（静候）
    marks: Option<Vec<Mark>>,
    /// 操作前已拍好的截图（点击类）
    shot: Option<String>,
    detail: Option<String>,
    skipped: bool,
    /// 断言通过（计入断言结果）
    asserted: bool,
    /// 替换步骤描述（填写密码框：不写出值）
    title: Option<String>,
}

/// 一步的失败：原因 + 失败截图上要标出的元素
struct Failed {
    why: String,
    marks: Vec<Mark>,
}

impl Failed {
    fn new(why: impl Into<String>) -> Self {
        Failed {
            why: why.into(),
            marks: vec![],
        }
    }
}

/// 等元素失败的原因
enum WaitErr {
    /// 超时没等到（optional 步骤据此跳过）
    Timeout(String, Option<Box<Element>>),
    /// 写法有误 / 匹配到多个等不会因为等待而改变的（附带要在截图上标出的元素）
    Fatal(String, Vec<eui::Rect>),
}

fn render_text_expect(t: &TextExpect, v: &Vars) -> TextExpect {
    match t {
        TextExpect::Is(s) => TextExpect::Is(v.render(s)),
        TextExpect::Ne(n) => TextExpect::Ne(TextNe {
            ne: v.render(&n.ne),
        }),
    }
}

fn render_locator(l: &Locator, v: &Vars) -> Locator {
    let r = |o: &Option<String>| o.as_ref().map(|s| v.render(s));
    Locator {
        role: r(&l.role),
        name: r(&l.name),
        label: r(&l.label),
        text: r(&l.text),
        placeholder: r(&l.placeholder),
        test_id: r(&l.test_id),
        css: r(&l.css),
        id: r(&l.id),
        desc: r(&l.desc),
        url: r(&l.url),
        title: r(&l.title),
        activity: r(&l.activity),
        value: l.value.as_ref().map(|t| render_text_expect(t, v)),
        clipboard: l.clipboard.as_ref().map(|t| render_text_expect(t, v)),
        has_text: r(&l.has_text),
        ocr: r(&l.ocr),
        row: r(&l.row),
        within: r(&l.within),
        attr: r(&l.attr),
        regex: l.regex.clone(),
        ..l.clone()
    }
}

/// 步骤的人话描述（变量已替换）：点击 按钮「登录」/ 填写 输入框「手机号」= 138…
pub fn describe_ui_step(s: &UiStep, kind: UiKind) -> String {
    let Some(a) = s.action() else {
        return "（每一步只能写一个动作）".into();
    };
    let target = s.locator().map(|l| l.describe()).unwrap_or_default();
    let clip = |t: &str| {
        let one = t.replace('\n', " ");
        if one.chars().count() > 40 {
            format!("{}…", one.chars().take(40).collect::<String>())
        } else {
            one
        }
    };
    let mut d = match a {
        UiAction::Goto => format!("打开 {}", s.goto.clone().unwrap_or_default()),
        UiAction::Click | UiAction::LongPress | UiAction::Hover => format!(
            "{} {target}",
            if kind == UiKind::Android && a == UiAction::Click {
                "点按"
            } else {
                a.label()
            }
        ),
        UiAction::Fill => format!(
            "填写 {target} = 「{}」",
            clip(s.value.as_deref().unwrap_or_default())
        ),
        UiAction::Select => format!(
            "在{} 选择「{}」",
            target.replacen("输入框", "下拉框", 1),
            s.value.clone().unwrap_or_default()
        ),
        UiAction::Type => format!(
            "输入「{}」",
            clip(s.type_text.as_deref().unwrap_or_default())
        ),
        UiAction::Press => format!("按键 {}", s.press.clone().unwrap_or_default()),
        UiAction::Swipe => format!(
            "向{}滑动",
            match s.swipe.as_deref().unwrap_or_default() {
                "up" => "上",
                "down" => "下",
                "left" => "左",
                "right" => "右",
                other => other,
            }
        ),
        UiAction::Scroll => {
            let dir = s
                .scroll
                .as_ref()
                .map(|sc| sc.direction().to_string())
                .unwrap_or_default();
            let zh = match dir.as_str() {
                "up" => "上",
                "down" => "下",
                "left" => "左",
                "right" => "右",
                other => other,
            };
            match s.scroll.as_ref() {
                Some(sc) if sc.until().is_some() => format!(
                    "向{zh}滚动，直到 {}",
                    sc.until()
                        .map(Locator::describe_condition)
                        .unwrap_or_default()
                ),
                Some(sc) if sc.until_more().is_some() => format!(
                    "向{zh}滚动，直到 {}变多",
                    sc.until_more().map(Locator::describe).unwrap_or_default()
                ),
                _ => format!("向{zh}滚动"),
            }
        }
        UiAction::Back => "返回".into(),
        UiAction::Tab => match s.tab.as_deref() {
            Some("main") => "回到原标签页".into(),
            Some("new") => "切到最新的新标签页".into(),
            Some(other) => format!("标签页 {other}"),
            None => "标签页".into(),
        },
        UiAction::Launch => match (kind, s.clear_data == Some(true)) {
            (UiKind::Desktop, _) => "重新启动应用".into(),
            (_, true) => "清除数据后启动应用".into(),
            _ => "启动应用".into(),
        },
        UiAction::Stop => "关闭应用".into(),
        UiAction::WaitFor | UiAction::Expect => format!(
            "{} {}",
            a.label(),
            s.locator()
                .map(|l| l.describe_condition())
                .unwrap_or_default()
        ),
        UiAction::Screenshot => format!("截图「{}」", s.screenshot.clone().unwrap_or_default()),
        UiAction::Wait => format!(
            "静候 {}",
            s.wait
                .map(|w| w.describe())
                .unwrap_or_else(|| "0 ms".into())
        ),
        UiAction::Repeat => {
            let r = s.repeat.clone().unwrap_or_default();
            let mut bound = vec![];
            if let Some(t) = r.times {
                bound.push(format!("最多 {t} 次"));
            }
            match r.for_ms {
                Some(crate::config::ui::FOREVER_MS) => bound.push("一直重复".into()),
                Some(ms) => bound.push(format!("最长 {ms} ms")),
                None => {}
            }
            if !r.cycle.is_empty() {
                let keys: Vec<String> = r
                    .cycle
                    .iter()
                    .map(|(k, v)| format!("{k}×{}", v.len()))
                    .collect();
                bound.push(format!("轮换 {}", keys.join("、")));
            }
            if let Some(u) = &r.until {
                bound.push(format!("直到{}", u.describe_condition()));
            }
            format!("重复（{}）{} 步", bound.join("，"), r.steps.len())
        }
        UiAction::If => {
            let b = s.if_.clone().unwrap_or_default();
            format!(
                "如果 {}（满足 {} 步 / 否则 {} 步）",
                b.when.describe_condition(),
                b.then.len(),
                b.else_.len()
            )
        }
        UiAction::Notify => {
            let m = s
                .notify
                .as_ref()
                .map(|n| n.message().to_string())
                .unwrap_or_default();
            format!("通知 {}", clip(&m))
        }
        UiAction::Break => "跳出循环".into(),
    };
    if s.optional == Some(true) {
        d.push_str("（可选）");
    }
    if !s.capture.is_empty() {
        d.push_str(&format!(
            "，捕获 {}",
            s.capture.keys().cloned().collect::<Vec<_>>().join("、")
        ));
    }
    d
}

fn file_slug(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    out.trim_matches('_').to_string()
}

/// 按定位找元素：`ocr` 对截图做文字识别（三端通用），其余读驱动自己的界面结构
fn find_all(d: &mut dyn UiDriver, loc: &Locator) -> anyhow::Result<Vec<Element>> {
    if loc.is_ocr() {
        crate::engine::ocr_match::find(d, loc)
    } else {
        d.find(loc)
    }
}

/// 这一步有没有用到屏幕文字识别（定位或捕获里写了 `ocr`）
fn uses_ocr(step: &UiStep) -> bool {
    step.locator().is_some_and(|l| l.is_ocr())
        || step
            .capture
            .values()
            .any(|c| matches!(c, CaptureSource::Element(l) if l.is_ocr()))
}

/// 等到唯一的目标元素（need_action：还要可用、位置稳定、没被遮挡）
fn wait_element(
    d: &mut dyn UiDriver,
    loc: &Locator,
    deadline: Instant,
    need_action: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Element, WaitErr> {
    let desc = loc.describe();
    let poll = d.kind().poll();
    let mut why = String::new();
    let mut last: Option<Element>;
    // 屏幕文字没有「位置是否稳定」的信息：要连续两次识别在同一位置才操作
    let mut prev_visual: Option<eui::Rect> = None;
    loop {
        let els = find_all(d, loc).map_err(|e| WaitErr::Fatal(format!("{e:#}"), vec![]))?;
        if let Some(why) = d.frame_wait_reason() {
            if Instant::now() >= deadline || cancelled() {
                return Err(WaitErr::Timeout(why, None));
            }
            std::thread::sleep(poll);
            continue;
        }
        let total = els.len();
        let mut vis: Vec<Element> = els.into_iter().filter(|e| e.visible).collect();
        if let Some(t) = &loc.has_text {
            vis.retain(|e| eui::text_matches(&e.text, t, false));
        }
        last = None;
        let target = match loc.nth {
            Some(n) => match vis.get(n) {
                Some(e) => Some(e.clone()),
                None => {
                    why = format!("只找到 {} 个可见的{desc}，没有第 {} 个", vis.len(), n + 1);
                    None
                }
            },
            None => match vis.len() {
                0 => {
                    why = if total > 0 {
                        format!("找到了{desc}，但不可见")
                    } else {
                        format!("没有找到{desc}")
                    };
                    None
                }
                1 => Some(vis.remove(0)),
                k => {
                    let texts: Vec<String> = vis
                        .iter()
                        .take(5)
                        .map(|e| {
                            if e.text.is_empty() {
                                e.tag.clone()
                            } else {
                                format!(
                                    "「{}」",
                                    e.text
                                        .chars()
                                        .take(30)
                                        .collect::<String>()
                                        .replace('\n', " ")
                                )
                            }
                        })
                        .collect();
                    let rects = vis.iter().take(20).map(|e| e.rect).collect();
                    return Err(WaitErr::Fatal(format!("找到 {k} 个{desc}（{}{}）：加 \"nth\" 指定第几个（从 0 开始），或把名称写完整并加 \"exact\": true", texts.join("、"), if k > 5 { "…" } else { "" }), rects));
                }
            },
        };
        if target.is_none() {
            prev_visual = None;
        }
        if let Some(el) = target {
            if !need_action {
                return Ok(el);
            }
            if el.visual {
                let steady = prev_visual.is_some_and(|p| {
                    (p.x - el.rect.x).abs() <= 3.0 && (p.y - el.rect.y).abs() <= 3.0
                });
                if steady {
                    return Ok(el);
                }
                prev_visual = Some(el.rect);
                why = format!("{desc}的位置还在变化（动画中）");
                last = Some(el);
            } else if !el.enabled {
                why = format!("{desc}是禁用状态");
                last = Some(el);
            } else {
                match d
                    .actionable(&el)
                    .map_err(|e| WaitErr::Fatal(format!("{e:#}"), vec![]))?
                {
                    Actionable::Ok(el) => return Ok(el),
                    Actionable::NotYet(w) => {
                        why = format!("{desc}{w}");
                        last = Some(el);
                    }
                }
            }
        }
        if Instant::now() >= deadline || cancelled() {
            return Err(WaitErr::Timeout(why, last.map(Box::new)));
        }
        std::thread::sleep(poll);
    }
}

/// 条件检查一次：(是否满足, 不满足的原因, 验证到的元素位置)
fn check_once(
    d: &mut dyn UiDriver,
    loc: &Locator,
) -> anyhow::Result<(bool, String, Vec<eui::Rect>)> {
    let exact = loc.exact.unwrap_or(false);
    let mut problems: Vec<String> = vec![];
    let mut rects = vec![];
    if loc.url.is_some() || loc.title.is_some() || loc.activity.is_some() {
        let p = d.page()?;
        if let Some(u) = &loc.url {
            if !(if exact {
                p.location == *u
            } else {
                p.location.contains(u.as_str())
            }) {
                problems.push(format!("当前地址是 {}", p.location));
            }
        }
        if let Some(t) = &loc.title {
            if !eui::text_matches(&p.title, t, exact) {
                problems.push(format!("标题是「{}」", p.title));
            }
        }
        if let Some(a) = &loc.activity {
            if !p.title.contains(a.as_str()) {
                problems.push(format!(
                    "当前界面是 {}（{}）",
                    if p.title.is_empty() {
                        "未知"
                    } else {
                        &p.title
                    },
                    p.location
                ));
            }
        }
    }
    if let Some(want) = &loc.clipboard {
        match d.clipboard() {
            Ok(text) => {
                if !eui::text_expect_matches(&text, want, exact) {
                    problems.push(format!("剪贴板是「{text}」"));
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                // 不是 http(s)、或多个 iframe：不会自己变好。还没找到 iframe 则继续等
                let not_http = msg.contains("不是 http");
                let bad_iframe = msg.contains("iframe") && !msg.contains("没有找到 iframe");
                if not_http || bad_iframe {
                    return Err(anyhow::anyhow!(msg));
                }
                problems.push(msg);
            }
        }
    }
    if loc.has_target() {
        let desc = loc.describe();
        let mut find = loc.clone();
        find.has_text = None;
        let els = find_all(d, &find)?;
        if let Some(why) = d.frame_wait_reason() {
            problems.push(why);
        } else {
            let total = els.len();
            let vis: Vec<Element> = els.into_iter().filter(|e| e.visible).collect();
            let matching: Vec<Element> = match &loc.has_text {
                Some(t) => vis
                    .iter()
                    .filter(|e| eui::text_matches(&e.text, t, false))
                    .cloned()
                    .collect(),
                None => vis.clone(),
            };
            if let Some(n) = loc.count {
                if !n.matches(matching.len()) {
                    problems.push(format!("实际有 {} 个", matching.len()));
                }
                rects.extend(matching.iter().take(20).map(|e| e.rect));
            } else if loc.state == Some(UiState::Hidden) {
                if let Some(e) = matching.first() {
                    problems.push(format!("{desc}仍然可见"));
                    rects.push(e.rect);
                }
            } else {
                let target = match loc.nth {
                    Some(n) => matching.get(n).cloned(),
                    None => matching.first().cloned(),
                };
                match target {
                    None => problems.push(match (&loc.has_text, vis.first()) {
                        (Some(_), Some(e)) => format!(
                            "{desc}的文字是「{}」",
                            e.text.chars().take(80).collect::<String>()
                        ),
                        _ if total > 0 => format!("找到了{desc}，但不可见"),
                        _ if loc.nth.is_some() && !matching.is_empty() => {
                            format!("只找到 {} 个{desc}", matching.len())
                        }
                        _ => format!("没有找到{desc}"),
                    }),
                    Some(el) => {
                        let state_ok = match loc.state {
                            Some(UiState::Enabled) => el.enabled,
                            Some(UiState::Disabled) => !el.enabled,
                            Some(UiState::Checked) => el.checked == Some(true),
                            Some(UiState::Unchecked) => el.checked == Some(false),
                            _ => true,
                        };
                        if !state_ok {
                            let actual = match loc.state {
                                Some(UiState::Enabled | UiState::Disabled) => {
                                    if el.enabled { "可用" } else { "禁用" }.to_string()
                                }
                                _ => match el.checked {
                                    Some(true) => "已勾选".into(),
                                    Some(false) => "未勾选".into(),
                                    None => "不是可勾选的元素".into(),
                                },
                            };
                            problems.push(format!("{desc}实际{actual}"));
                        }
                        if let Some(want) = &loc.value {
                            let actual = el.value.clone().unwrap_or_else(|| el.text.clone());
                            if !eui::text_expect_matches(&actual, want, exact) {
                                problems.push(format!("{desc}的值是「{actual}」"));
                            }
                        }
                        if loc.nth.is_none() && loc.state.is_none() && loc.value.is_none() {
                            rects.extend(matching.iter().take(20).map(|e| e.rect));
                        } else {
                            rects.push(el.rect);
                        }
                    }
                }
            }
        }
    }
    Ok((problems.is_empty(), problems.join("；"), rects))
}

/// untilMore 用的可见命中个数：含 hasText，不含 nth。角色查找不走点击那道 200 上限。
fn visible_hits(d: &mut dyn UiDriver, loc: &Locator) -> anyhow::Result<usize> {
    let mut find = loc.clone();
    find.has_text = None;
    let els = if find.is_ocr() {
        find_all(d, &find)?
    } else {
        d.find_for_count(&find)?
    };
    let vis: Vec<Element> = els.into_iter().filter(|e| e.visible).collect();
    Ok(match &loc.has_text {
        Some(t) => vis
            .iter()
            .filter(|e| eui::text_matches(&e.text, t, false))
            .count(),
        None => vis.len(),
    })
}

/// 步骤执行栈的一层：顶层步骤、`if` 选中的分支，或 `repeat` 的一轮
struct Frame {
    steps: Vec<UiStep>,
    pos: usize,
    lp: Option<LoopState>,
}

/// `repeat` 的进度
pub(crate) struct LoopState {
    spec: Repeat,
    /// 当前是第几轮（从 1 开始）
    pub(crate) iter: u32,
    pub(crate) started: Instant,
    /// 本轮开始时 证据步骤 / 断言结果 的条数：下一轮开始前丢掉本轮留下的（只保留最后一轮），避免长时间监控时证据无限增长
    ev_mark: usize,
    out_mark: usize,
    /// 本轮里遇到了 `break`：不再判断 until / 次数，直接结束循环
    broke: bool,
}

/// 毫秒 → 「1 小时 02 分」「9 分 12 秒」「35 秒」
pub fn human_duration(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=59 => format!("{s} 秒"),
        60..=3599 => format!("{} 分 {:02} 秒", s / 60, s % 60),
        _ => format!("{} 小时 {:02} 分", s / 3600, s % 3600 / 60),
    }
}

/// 最外层循环的进度文字：「第 12 轮，已运行 9 分 12 秒（共 8 小时）」
pub(crate) fn loop_progress_text(lp: &LoopState) -> String {
    let elapsed = lp.started.elapsed().as_millis() as u64;
    let mut t = match lp.spec.effective_times() {
        Some(n) => format!("第 {}/{} 轮", lp.iter, n),
        None => format!("第 {} 轮", lp.iter),
    };
    t.push_str(&format!("，已运行 {}", human_duration(elapsed)));
    if let Some(ms) = lp
        .spec
        .for_ms
        .filter(|ms| *ms != crate::config::ui::FOREVER_MS)
    {
        t.push_str(&format!("（最长 {}）", human_duration(ms)));
    }
    t
}

/// 丢掉一轮循环留下的步骤记录、截图与断言结果。`notify`（通知）的记录保留：它们是「发生过什么」的证据
fn trim_iteration(
    ev: &mut UiEvidence,
    outcomes: &mut Vec<TestOutcome>,
    dir: &Path,
    ev_mark: usize,
    out_mark: usize,
) {
    let dropped: Vec<StepRecord> = ev.steps.drain(ev_mark.min(ev.steps.len())..).collect();
    for r in dropped {
        if r.action == "notify" {
            ev.steps.push(r);
        } else if let Some(f) = &r.screenshot {
            let _ = std::fs::remove_file(dir.join(f));
        }
    }
    outcomes.truncate(out_mark);
}

impl Runner {
    /// 本用例的证据目录：(绝对路径, 记录用的路径)
    fn evidence_dir(
        &self,
        dc: &discover::DiscoveredCase,
        name: &str,
        opts: &RunOptions,
    ) -> (PathBuf, String) {
        let (base, root) = match &opts.artifacts {
            Some(a) => (a.dir.clone(), Some(a.root.clone())),
            None => {
                let mut ui = self.ui.lock().unwrap_or_else(|e| e.into_inner());
                let d = ui
                    .fallback_dir
                    .get_or_insert_with(|| {
                        std::env::temp_dir().join("codebaby-evidence").join(format!(
                            "{}-{}",
                            crate::history::now_ms(),
                            std::process::id()
                        ))
                    })
                    .clone();
                (d, None)
            }
        };
        let stem = eui::case_dir_name(&dc.rel, name);
        let mut dir = base.join(&stem);
        let mut k = 2;
        while dir.exists() {
            dir = base.join(format!("{stem}-{k}"));
            k += 1;
        }
        let display = root
            .as_ref()
            .and_then(|r| dir.strip_prefix(r).ok())
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| dir.display().to_string());
        (dir, display)
    }

    /// Web：启动（或复用）浏览器 → 新建独立上下文 → 打开 url → 逐步执行
    #[allow(clippy::too_many_arguments)]
    pub(super) fn exchange_web(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        row: Option<&crate::config::DataRow>,
        vars: &Vars,
        env_view: &BTreeMap<String, VarVal>,
        result: &mut CaseResult,
        opts: &RunOptions,
    ) -> Option<Exchanged> {
        let spec = case.web.as_ref().expect("Web 用例");
        result.method = "WEB".into();
        let mut url = vars.render(&spec.url);
        if !case.pre.is_empty() {
            let req = ReqData {
                method: "GET".into(),
                url: url.clone(),
                headers: Default::default(),
                body: None,
            };
            if let Some(rd) = self.run_pre_script(dc, case, env_view, req, result)? {
                url = rd.url;
            }
            url = self.vars_for(&dc.chain).render(&url);
        }
        result.url = url.clone();
        if opts.dry_run {
            result.body_preview = Some(super::clip_preview(&describe_case(
                &spec.steps,
                &spec.on_fail,
                vars,
                UiKind::Web,
            )));
            self.redact_result(result);
            return None;
        }
        if let Some(e) = leftover_error(std::slice::from_ref(&url)) {
            result.error = Some(e);
            return None;
        }
        let cfg = self.ctx.project.web.clone();
        // 录屏只能录有界面的窗口（D7）
        let video = opts.video.clone();
        let headed = video.is_some()
            || opts.headed
            || cfg.headed.unwrap_or(false)
            || std::env::var("CODEBABY_HEADED").is_ok_and(|v| v == "1" || v == "true");
        let viewport = spec.viewport.or(cfg.viewport).unwrap_or_default();
        let nav_timeout = Duration::from_millis(self.ctx.project.timeout_ms.max(1000));
        let res = self.ui.clone();
        let mut guard = res.lock().unwrap_or_else(|e| e.into_inner());
        // 复用上一个用例的浏览器：进程还在、调试连接还通、界面模式 / 远程地址 / 代理相同
        let remote = cdp::endpoint(cfg.endpoint.as_deref()).map(|e| cdp::redact_url(&e));
        let reuse = guard.browser.as_mut().is_some_and(|b| {
            b.alive()
                && b.headed == headed
                && b.remote == remote
                && b.proxy == self.ctx.proxy
                && b.cdp
                    .call(
                        None,
                        "Browser.getVersion",
                        serde_json::json!({}),
                        Duration::from_secs(5),
                    )
                    .is_ok()
        });
        if !reuse {
            guard.browser = None;
            let launched =
                cdp::open_browser(&cfg, &self.ctx.proxy, headed, Duration::from_secs(30));
            match launched {
                Ok(b) => guard.browser = Some(b),
                Err(e) => {
                    result.error = Some(format!("{e:#}"));
                    // 有 Web 用例但没开起来：没有视频的原因是「没能开始」而不是「没有 Web 用例」
                    if let Some(v) = &video {
                        v.web_case_unopened(&format!("浏览器没能启动：{e:#}"));
                    }
                    return None;
                }
            }
        }
        let browser = guard.browser.as_mut().unwrap();
        // D8：用例之外的空白窗口放到录制区域，用例之间录到的是空白 Chrome 而不是其他应用
        if let Some(b) = video.as_ref().and_then(|v| v.idle_bounds()) {
            let _ = browser.place_idle_windows(b, &[]);
        }
        let browser_pid = browser.pid();
        let mut page = match crate::engine::web::WebPage::open(
            browser,
            (viewport.width, viewport.height),
            nav_timeout,
        ) {
            Ok(p) => p,
            Err(e) => {
                result.error = Some(format!("打开浏览器标签页失败：{e:#}"));
                if let Some(v) = &video {
                    v.web_case_unopened(&format!("打开浏览器标签页失败：{e:#}"));
                }
                return None;
            }
        };
        if self.ctx.project.cookies {
            let jar: Vec<crate::cookies::Cookie> = self.cookies.iter().cloned().collect();
            let _ = page.set_cookies(&jar);
            // 登录令牌在 localStorage / sessionStorage 里的应用：一并沿用
            let _ = page.inject_storage(&self.storage);
        }
        let (dir, display) = self.evidence_dir(dc, &result.name, opts);
        if let Some(v) = &video {
            // D7 / D2：固定窗口、带到前台，第一个 Web 用例时启动录制；失败只记缺口与提示
            let project_viewport = cfg.viewport.unwrap_or_default();
            let msg = match browser_pid {
                Some(pid) => v.web_case_open(
                    pid,
                    &mut page,
                    (project_viewport.width, project_viewport.height),
                    (viewport.width, viewport.height),
                    &result.name,
                ),
                None => v.window_failed("浏览器不是本机启动的进程，无法录屏"),
            };
            if let Some(m) = msg {
                self.notice(m);
            }
            v.case_begin(&display, crate::history::now_ms());
        }
        let video_key = display.clone();
        let policy = cfg.screenshots.unwrap_or_default();
        let step_timeout = spec.timeout_ms.unwrap_or(DEFAULT_STEP_TIMEOUT_MS);
        let (outcomes, evidence) = self.ui_steps(
            &mut page,
            dc,
            row,
            &crate::config::with_regions(&spec.steps, &case.regions),
            &crate::config::with_regions(&spec.on_fail, &case.regions),
            Open::Goto(url),
            step_timeout,
            &dir,
            display,
            policy,
            opts,
        );
        if let Some(v) = &video {
            v.case_end(&video_key, crate::history::now_ms());
        }
        if self.ctx.project.cookies {
            let now = crate::history::now_ms();
            for c in page.cookies() {
                if c.expires_at_ms.is_none_or(|t| t > now) {
                    self.cookies.insert(c);
                }
            }
            if let Some((origin, st)) = page.read_storage() {
                self.storage.insert(origin, st);
            }
        }
        let info = page.page().unwrap_or_default();
        let resp = RespData {
            status: page.doc_status,
            time_ms: page.elapsed_ms(),
            size: 0,
            headers: page.doc_headers.clone(),
            body: serde_json::json!({ "url": info.location, "title": info.title }).to_string(),
            stderr: String::new(),
            protocol: Protocol::Web,
            frames: vec![],
            evidence: Some(evidence),
            stream: None,
        };
        drop(page);
        // 用例窗口关掉后，留下的空白窗口仍停在录制区域（D8）
        if let Some(b) = video.as_ref().and_then(|v| v.idle_bounds()) {
            if let Some(browser) = guard.browser.as_mut() {
                let _ = browser.place_idle_windows(b, &[]);
            }
        }
        Some(Exchanged { resp, outcomes })
    }

    /// Android：选定设备 →（安装 APK）→ 启动应用 → 逐步执行
    #[allow(clippy::too_many_arguments)]
    pub(super) fn exchange_android(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        row: Option<&crate::config::DataRow>,
        vars: &Vars,
        env_view: &BTreeMap<String, VarVal>,
        result: &mut CaseResult,
        opts: &RunOptions,
    ) -> Option<Exchanged> {
        use crate::engine::android;
        let spec = case.android.as_ref().expect("Android 用例");
        result.method = "APP".into();
        let _ = env_view;
        let app = vars.render(&spec.app);
        let activity = spec.activity.as_ref().map(|a| vars.render(a));
        result.url = match &activity {
            Some(a) => format!("{app}/{a}"),
            None => app.clone(),
        };
        if opts.dry_run {
            result.body_preview = Some(super::clip_preview(&describe_case(
                &spec.steps,
                &spec.on_fail,
                vars,
                UiKind::Android,
            )));
            self.redact_result(result);
            return None;
        }
        if let Some(e) = leftover_error(&[app.clone(), activity.clone().unwrap_or_default()]) {
            result.error = Some(e);
            return None;
        }
        let cfg = self.ctx.project.android.clone();
        let started = Instant::now();
        let prepared = (|| -> anyhow::Result<android::Device> {
            let mut adb = android::Adb::from_config(&cfg, &self.ctx.proxy)?;
            let serial = adb.pick_serial(cfg.serial.as_deref())?;
            let launch_timeout = Duration::from_millis(self.ctx.project.timeout_ms.max(5000));
            let dev = android::Device::connect(
                adb,
                serial,
                app.clone(),
                activity.clone(),
                launch_timeout,
            )?;
            if let Some(apk) = &spec.apk {
                let p = vars.render(apk);
                let root =
                    discover::find_project_root(&dc.path).unwrap_or_else(|| PathBuf::from("."));
                let path = if Path::new(&p).is_absolute() {
                    PathBuf::from(&p)
                } else {
                    root.join(&p)
                };
                if !path.is_file() {
                    anyhow::bail!("APK 不存在：{}", path.display());
                }
                let mut ui = self.ui.lock().unwrap_or_else(|e| e.into_inner());
                if !ui.installed.contains(&path) {
                    self.emit(RunEvent::Log {
                        file: dc.rel.clone(),
                        line: format!("安装 {}", path.display()),
                    });
                    dev.install(&path)
                        .map_err(|e| anyhow::anyhow!("安装 APK 失败：{e:#}"))?;
                    ui.installed.push(path);
                }
            }
            Ok(dev)
        })();
        let mut dev = match prepared {
            Ok(d) => d,
            Err(e) => {
                result.error = Some(format!("{e:#}"));
                result.duration_ms = started.elapsed().as_millis() as u64;
                return None;
            }
        };
        let (dir, display) = self.evidence_dir(dc, &result.name, opts);
        let policy = cfg.screenshots.unwrap_or_default();
        let step_timeout = spec.timeout_ms.unwrap_or(DEFAULT_STEP_TIMEOUT_MS);
        let (outcomes, evidence) = self.ui_steps(
            &mut dev,
            dc,
            row,
            &crate::config::with_regions(&spec.steps, &case.regions),
            &crate::config::with_regions(&spec.on_fail, &case.regions),
            if spec.attach == Some(true) {
                Open::Attach
            } else {
                Open::Launch(spec.clear_data.unwrap_or(false))
            },
            step_timeout,
            &dir,
            display,
            policy,
            opts,
        );
        let info = dev.page().unwrap_or_default();
        let resp = RespData {
            status: 0,
            time_ms: started.elapsed().as_millis() as u64,
            size: 0,
            headers: vec![],
            body: serde_json::json!({ "package": info.location, "activity": info.title })
                .to_string(),
            stderr: String::new(),
            protocol: Protocol::Android,
            frames: vec![],
            evidence: Some(evidence),
            stream: None,
        };
        Some(Exchanged { resp, outcomes })
    }

    /// Mac 桌面：找到 agent-desktop → 启动（或接管）应用 → 逐步执行
    pub(super) fn exchange_desktop(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        row: Option<&crate::config::DataRow>,
        vars: &Vars,
        result: &mut CaseResult,
        opts: &RunOptions,
    ) -> Option<Exchanged> {
        use crate::engine::desktop;
        let spec = case.desktop.as_ref().expect("Mac 桌面用例");
        result.method = "MAC".into();
        let app = vars.render(&spec.app);
        let window = spec.window.as_ref().map(|w| vars.render(w));
        result.url = match &window {
            Some(w) => format!("{app} · {w}"),
            None => app.clone(),
        };
        if opts.dry_run {
            result.body_preview = Some(super::clip_preview(&describe_case(
                &spec.steps,
                &spec.on_fail,
                vars,
                UiKind::Desktop,
            )));
            self.redact_result(result);
            return None;
        }
        if let Some(e) = leftover_error(&[app.clone(), window.clone().unwrap_or_default()]) {
            result.error = Some(e);
            return None;
        }
        let cfg = self.ctx.project.desktop.clone();
        let started = Instant::now();
        let ad = match desktop::AgentDesktop::from_config(&cfg) {
            Ok(a) => a,
            Err(e) => {
                result.error = Some(format!("{e:#}"));
                return None;
            }
        };
        let launch_timeout = Duration::from_millis(self.ctx.project.timeout_ms.max(5000));
        let mut app_driver = desktop::App::new(ad, app, window, launch_timeout);
        let (dir, display) = self.evidence_dir(dc, &result.name, opts);
        let policy = cfg.screenshots.unwrap_or_default();
        let step_timeout = spec.timeout_ms.unwrap_or(DEFAULT_STEP_TIMEOUT_MS);
        let (outcomes, evidence) = self.ui_steps(
            &mut app_driver,
            dc,
            row,
            &crate::config::with_regions(&spec.steps, &case.regions),
            &crate::config::with_regions(&spec.on_fail, &case.regions),
            Open::Launch(spec.restart.unwrap_or(false)),
            step_timeout,
            &dir,
            display,
            policy,
            opts,
        );
        let info = app_driver.page().unwrap_or_default();
        let resp = RespData {
            status: 0,
            time_ms: started.elapsed().as_millis() as u64,
            size: 0,
            headers: vec![],
            body: serde_json::json!({ "app": info.location, "window": info.title }).to_string(),
            stderr: String::new(),
            protocol: Protocol::Desktop,
            frames: vec![],
            evidence: Some(evidence),
            stream: None,
        };
        Some(Exchanged { resp, outcomes })
    }

    /// 远程桌面（VNC）：解析远端 → 连接 → 逐步执行（按屏幕文字定位，键鼠操作）
    pub(super) fn exchange_vnc(
        &mut self,
        dc: &discover::DiscoveredCase,
        case: &TestCase,
        row: Option<&crate::config::DataRow>,
        vars: &Vars,
        result: &mut CaseResult,
        opts: &RunOptions,
    ) -> Option<Exchanged> {
        use crate::engine::rkvm;
        let spec = case.vnc.as_ref().expect("远程桌面用例");
        result.method = "VNC".into();
        let host = vars.render(&spec.host);
        let cfg = self.ctx.project.vnc.clone();
        let target = match rkvm::Target::resolve(&host, &cfg.hosts, &|s| vars.render(s)) {
            Ok(t) => t,
            Err(e) => {
                result.error = Some(format!("{e:#}"));
                return None;
            }
        };
        result.url = if target.address == host {
            host.clone()
        } else {
            format!("{host} · {}", target.address)
        };
        if opts.dry_run {
            result.body_preview = Some(super::clip_preview(&describe_case(
                &spec.steps,
                &spec.on_fail,
                vars,
                UiKind::Vnc,
            )));
            self.redact_result(result);
            return None;
        }
        let leftovers: Vec<String> = vec![target.address.clone()];
        if let Some(e) = leftover_error(&leftovers) {
            result.error = Some(e);
            return None;
        }
        let started = Instant::now();
        let connect_timeout = Duration::from_millis(self.ctx.project.timeout_ms.max(10_000));
        let mut remote =
            rkvm::Remote::new(target, connect_timeout).with_proxy(self.ctx.proxy.clone());
        let (dir, display) = self.evidence_dir(dc, &result.name, opts);
        let policy = cfg.screenshots.unwrap_or_default();
        let step_timeout = spec.timeout_ms.unwrap_or(DEFAULT_STEP_TIMEOUT_MS);
        let (outcomes, evidence) = self.ui_steps(
            &mut remote,
            dc,
            row,
            &crate::config::with_regions(&spec.steps, &case.regions),
            &crate::config::with_regions(&spec.on_fail, &case.regions),
            Open::Connect(host),
            step_timeout,
            &dir,
            display,
            policy,
            opts,
        );
        let info = remote.page().unwrap_or_default();
        let resp = RespData {
            status: 0,
            time_ms: started.elapsed().as_millis() as u64,
            size: 0,
            headers: vec![],
            body: serde_json::json!({ "host": info.location, "desktop": info.title }).to_string(),
            stderr: String::new(),
            protocol: Protocol::Vnc,
            frames: vec![],
            evidence: Some(evidence),
            stream: None,
        };
        Some(Exchanged { resp, outcomes })
    }

    /// 步骤循环（各驱动共用）
    #[allow(clippy::too_many_arguments)]
    fn ui_steps(
        &mut self,
        d: &mut dyn UiDriver,
        dc: &discover::DiscoveredCase,
        row: Option<&crate::config::DataRow>,
        steps: &[UiStep],
        on_fail: &[UiStep],
        open: Open,
        default_timeout: u64,
        dir: &Path,
        display: String,
        policy: ScreenshotPolicy,
        opts: &RunOptions,
    ) -> (Vec<TestOutcome>, UiEvidence) {
        let kind = d.kind();
        let started = Instant::now();
        crate::engine::ocr::set_languages(self.ctx.project.ocr.languages.clone());
        let mut ocr_failed = false;
        let mut ev = UiEvidence {
            dir: display,
            ..Default::default()
        };
        let mut outcomes: Vec<TestOutcome> = vec![];
        let _ = std::fs::create_dir_all(dir);
        let all_shots = policy == ScreenshotPolicy::Steps;
        let rel = dc.rel.clone();
        let cancel = opts.cancel.clone();
        let cancelled = move || cancel.as_ref().is_some_and(|c| c.is_cancelled());

        // 截图并标注，保存为 dir/name；失败不影响用例结论（记一条说明）。
        // reuse：本步只是看（断言 / 等待）、刚用屏幕文字识别截过图，就直接用那一张（不改变画面，省一次截图）
        let snap = |d: &mut dyn UiDriver,
                    name: &str,
                    marks: &[Mark],
                    reuse: bool|
         -> Result<String, String> {
            let reused = if reuse {
                crate::engine::ocr_match::take_fresh_shot(Duration::from_millis(1500))
            } else {
                None
            };
            let shot = match reused {
                Some(s) => s,
                None => d.screenshot().map_err(|e| format!("截图失败：{e:#}"))?,
            };
            let jpg = eui::annotate(&shot, marks).map_err(|e| format!("{e:#}"))?;
            crate::fsx::write(dir.join(name), &jpg).map_err(|e| format!("保存截图失败：{e:#}"))?;
            Ok(name.to_string())
        };

        // ---- 步骤 0：打开页面 / 启动应用 ----
        let (open_title, open_res) = match &open {
            Open::Goto(u) => (format!("打开 {u}"), d.goto(u)),
            Open::Attach => ("接管当前界面（不启动应用）".to_string(), d.attach()),
            Open::Connect(host) => (format!("连接远程桌面 {host}"), d.attach()),
            Open::Launch(clear) => {
                let title = match (kind, *clear) {
                    (UiKind::Desktop, true) => "重新启动应用",
                    (UiKind::Desktop, false) => "启动应用（已在运行则接管）",
                    (_, true) => "清除数据后启动应用",
                    _ => "启动应用",
                };
                (title.to_string(), d.launch(*clear))
            }
        };
        if open_res.is_ok() {
            d.settle(Duration::from_millis(default_timeout));
        }
        // 运行环境在打开之后读：桌面应用的版本、窗口要启动后才知道
        ev.environment = d.environment();
        let t_open = started.elapsed().as_millis() as u64;
        let open_failed = open_res.is_err();
        let shot = if all_shots || open_failed {
            snap(d, "00-open.jpg", &[], false).ok()
        } else {
            None
        };
        let mut rec = StepRecord {
            index: 0,
            action: "open".into(),
            title: open_title.clone(),
            status: if open_failed {
                UiStepStatus::Failed
            } else {
                UiStepStatus::Passed
            },
            at_ms: 0,
            duration_ms: t_open,
            screenshot: shot,
            detail: None,
            video_ms: None,
        };
        self.emit(RunEvent::Log {
            file: rel.clone(),
            line: self.redact_str(&format!(
                "{} #0 {open_title}  {t_open}ms",
                if open_failed { "✘" } else { "✔" }
            )),
        });
        if let Err(e) = open_res {
            let why = format!("{e:#}");
            rec.detail = Some(why.clone());
            self.emit_ui_step(&rel, &ev.dir, &rec);
            ev.steps.push(rec);
            outcomes.push(TestOutcome {
                expr: format!("#0 {open_title}"),
                pass: false,
                detail: Some(why),
                ..Default::default()
            });
            ev.artifacts = d.failure_scene(dir);
            return (outcomes, ev);
        }
        self.emit_ui_step(&rel, &ev.dir, &rec);
        ev.steps.push(rec);

        // ---- 逐步执行：用一个栈展开 repeat / if 的子步骤 ----
        let mut failed = false;
        let all_shots_base = all_shots;
        let project_root =
            discover::find_project_root(&dc.path).unwrap_or_else(|| PathBuf::from("."));
        let mut stack: Vec<Frame> = vec![Frame {
            steps: steps.to_vec(),
            pos: 0,
            lp: None,
        }];
        let mut n = 0usize;
        'run: loop {
            if cancelled() {
                break;
            }
            let Some(top) = stack.last_mut() else { break };
            // ---- 这一层的步骤用完了：循环要判断是否再来一轮 ----
            if top.pos >= top.steps.len() {
                let mut frame = stack.pop().expect("非空");
                let Some(mut lp) = frame.lp.take() else {
                    continue;
                };
                let name = lp.spec.var_name().to_string();
                let v = {
                    let mut v = self.vars_for(&dc.chain);
                    if let Some(row) = row {
                        v.push_layer(row.clone());
                    }
                    v
                };
                let mut stop: Option<String> = lp.broke.then(|| "遇到 break 提前结束".to_string());
                let mut until_err: Option<String> = None;
                if let (None, Some(u)) = (&stop, &lp.spec.until) {
                    d.bind_frame(None);
                    match check_once(d, &render_locator(u, &v)) {
                        Ok((true, _, _)) => stop = Some("满足 until 条件".into()),
                        Ok(_) => {}
                        Err(e) => until_err = Some(format!("判断 until 条件出错：{e:#}")),
                    }
                }
                if stop.is_none() && until_err.is_none() {
                    if lp.spec.effective_times().is_some_and(|t| lp.iter >= t) {
                        stop = Some(if lp.spec.times.is_some() {
                            format!("达到 times = {} 次", lp.iter)
                        } else {
                            format!("轮换的每个值都轮过了（共 {} 轮）", lp.iter)
                        });
                    } else if lp
                        .spec
                        .for_ms
                        .is_some_and(|ms| lp.started.elapsed().as_millis() as u64 >= ms)
                    {
                        stop = Some(format!("达到 forMs = {} ms", lp.spec.for_ms.unwrap_or(0)));
                    }
                }
                if stop.is_none() && until_err.is_none() && !cancelled() {
                    // 再来一轮：丢掉上一轮留下的证据
                    trim_iteration(&mut ev, &mut outcomes, dir, lp.ev_mark, lp.out_mark);
                    lp.iter += 1;
                    lp.ev_mark = ev.steps.len();
                    lp.out_mark = outcomes.len();
                    self.runtime_vars
                        .insert(name, VarVal::Str(lp.iter.to_string()));
                    for (k, val) in lp.spec.cycle_values(lp.iter) {
                        self.runtime_vars.insert(k, VarVal::Str(val));
                    }
                    if !stack.iter().any(|f| f.lp.is_some()) {
                        self.emit_loop_progress(&rel, &ev.dir, &lp);
                    }
                    frame.steps = lp.spec.steps.clone();
                    frame.pos = 0;
                    frame.lp = Some(lp);
                    stack.push(frame);
                    continue;
                }
                // 循环结束：记一条汇总（最后一轮的步骤记录保留在它前面）
                n += 1;
                let at = started.elapsed().as_millis() as u64;
                let why = stop
                    .clone()
                    .or(until_err.clone())
                    .unwrap_or_else(|| "已取消".into());
                let title = format!("重复结束：共 {} 次，{}", lp.iter, why);
                let shot = if all_shots_base {
                    snap(d, &format!("{n:02}-repeat.jpg"), &[], false).ok()
                } else {
                    None
                };
                let status = if until_err.is_some() {
                    UiStepStatus::Failed
                } else {
                    UiStepStatus::Passed
                };
                self.emit(RunEvent::Log {
                    file: rel.clone(),
                    line: self.redact_str(&format!(
                        "{} #{n} {title}",
                        if until_err.is_some() { "✘" } else { "✔" }
                    )),
                });
                let rec = StepRecord {
                    index: n,
                    action: "repeat".into(),
                    title,
                    status,
                    at_ms: at,
                    duration_ms: lp.started.elapsed().as_millis() as u64,
                    screenshot: shot,
                    detail: None,
                    video_ms: None,
                };
                self.emit_ui_step(&rel, &ev.dir, &rec);
                ev.steps.push(rec);
                if let Some(e) = until_err {
                    outcomes.push(TestOutcome {
                        expr: format!("#{n} 重复的 until 条件"),
                        pass: false,
                        detail: Some(e),
                        ..Default::default()
                    });
                    failed = true;
                    break 'run;
                }
                continue;
            }
            let raw = top.steps[top.pos].clone();
            top.pos += 1;
            // 循环里的步骤只在失败时留截图（每一轮都拍会让监控越跑越慢、证据越堆越多），结束时有一张汇总截图
            let in_loop = stack.iter().any(|f| f.lp.is_some());
            let all_shots = all_shots_base && !in_loop;
            let loop_depth = stack.iter().filter(|f| f.lp.is_some()).count();
            let mut next_frame: Option<Frame> = None;
            let mut do_break = false;
            n += 1;
            let raw = &raw;
            let v = {
                let mut v = self.vars_for(&dc.chain);
                if let Some(row) = row {
                    v.push_layer(row.clone());
                }
                v
            };
            let step = render_step(raw, &v);
            let step_ocr = uses_ocr(&step);
            // 只看不动（断言 / 等待）：证据截图可以直接用屏幕文字识别刚用的那一张
            let observe_only =
                step_ocr && matches!(step.action(), Some(UiAction::WaitFor | UiAction::Expect));
            if step_ocr {
                let _ = crate::engine::ocr_match::take_note();
            }
            d.bind_frame(step.frame.as_deref());
            let title = describe_ui_step(&step, kind);
            let at = started.elapsed().as_millis() as u64;
            let step_wall_ms = crate::history::now_ms();
            let timeout = Duration::from_millis(effective_step_timeout_ms(&step, default_timeout));
            let deadline = Instant::now() + timeout;
            let key = step.action().map(|a| a.key(kind)).unwrap_or("step");
            let shot_name = |suffix: &str| format!("{n:02}-{suffix}.jpg");

            let res: Result<Done, Failed> = (|| {
                let Some(action) = step.action() else {
                    return Err(Failed::new("每一步只能写一个动作"));
                };
                if !action.supported(kind) {
                    return Err(Failed::new(format!(
                        "{} 用例不支持 {}",
                        kind.label(),
                        action.key(kind)
                    )));
                }
                if let Some(e) = leftover_error(&step.texts()) {
                    return Err(Failed::new(e));
                }
                let optional = step.optional == Some(true);
                let wait_err = |e: WaitErr| -> Result<Done, Failed> {
                    match e {
                        WaitErr::Timeout(why, _) if optional => Ok(Done {
                            marks: Some(vec![]),
                            shot: None,
                            detail: Some(format!("跳过：{why}")),
                            skipped: true,
                            asserted: false,
                            title: None,
                        }),
                        WaitErr::Timeout(why, el) => Err(Failed {
                            why: format!("{} 秒内{why}", timeout.as_secs_f64()),
                            marks: el
                                .map(|e| {
                                    vec![Mark {
                                        rect: e.rect,
                                        kind: MarkKind::Failure,
                                        point: None,
                                    }]
                                })
                                .unwrap_or_default(),
                        }),
                        WaitErr::Fatal(why, rects) => Err(Failed {
                            why,
                            marks: rects
                                .into_iter()
                                .map(|r| Mark {
                                    rect: r,
                                    kind: MarkKind::Failure,
                                    point: None,
                                })
                                .collect(),
                        }),
                    }
                };
                let loc = step.locator().cloned().unwrap_or_default();
                match action {
                    UiAction::Click | UiAction::LongPress | UiAction::Hover => {
                        let el = match wait_element(d, &loc, deadline, true, &cancelled) {
                            Ok(el) => el,
                            Err(e) => return wait_err(e),
                        };
                        let point = el.rect.center();
                        // 操作前拍：标出点了哪里
                        let shot = if all_shots {
                            snap(
                                d,
                                &shot_name(key),
                                &[Mark {
                                    rect: el.rect,
                                    kind: MarkKind::Action,
                                    point: Some(point),
                                }],
                                false,
                            )
                            .ok()
                        } else {
                            None
                        };
                        let r = match action {
                            UiAction::Click => d.click(&el),
                            UiAction::LongPress => d.long_press(&el),
                            _ => d.hover(&el),
                        };
                        r.map_err(|e| Failed::new(format!("{e:#}")))?;
                        d.settle(timeout);
                        Ok(Done {
                            marks: None,
                            shot,
                            detail: None,
                            skipped: false,
                            asserted: false,
                            title: None,
                        })
                    }
                    UiAction::Fill | UiAction::Select => {
                        let el = match wait_element(d, &loc, deadline, true, &cancelled) {
                            Ok(el) => el,
                            Err(e) => return wait_err(e),
                        };
                        let value = step.value.clone().unwrap_or_default();
                        // D14：secret 目标先加保护（fill 按圆点显示）并登记视频打码区域，再填写 / 选择；
                        // fill 与 select 用同一个判定、同一套由页面驱动分配的标记号
                        if let (UiKind::Web, Some(v)) = (kind, &opts.video) {
                            let active_secrets = self.active_secret_values();
                            if let Some(dots) =
                                secret_protection(action, el.secret, &value, &active_secrets)
                            {
                                let protected = d.protect_secret(&el, dots);
                                v.secret(&ev.dir, n, el.rect, step_wall_ms, protected);
                            }
                        }
                        let mark = Mark {
                            rect: el.rect,
                            kind: MarkKind::Action,
                            point: None,
                        };
                        let mut title = None;
                        let detail = if action == UiAction::Fill {
                            d.fill(&el, &value).map_err(|e| Failed {
                                why: format!("{e:#}"),
                                marks: vec![mark],
                            })?;
                            if el.secret {
                                title = Some(format!("填写 {} = ••••••", loc.describe()));
                            }
                            None
                        } else {
                            let chosen = d.select(&el, &value).map_err(|e| Failed {
                                why: format!("{e:#}"),
                                marks: vec![mark],
                            })?;
                            Some(format!("选中「{chosen}」"))
                        };
                        d.settle(timeout);
                        Ok(Done {
                            marks: Some(vec![mark]),
                            shot: None,
                            detail,
                            skipped: false,
                            asserted: false,
                            title,
                        })
                    }
                    UiAction::WaitFor | UiAction::Expect => {
                        let mut last = String::new();
                        loop {
                            match check_once(d, &loc) {
                                Ok((true, _, rects)) => {
                                    let marks = rects
                                        .into_iter()
                                        .map(|r| Mark {
                                            rect: r,
                                            kind: MarkKind::Verified,
                                            point: None,
                                        })
                                        .collect();
                                    return Ok(Done {
                                        marks: Some(marks),
                                        shot: None,
                                        detail: None,
                                        skipped: false,
                                        asserted: true,
                                        title: None,
                                    });
                                }
                                Ok((false, why, rects)) => {
                                    last = why;
                                    if Instant::now() >= deadline || cancelled() {
                                        if optional {
                                            return Ok(Done {
                                                marks: Some(vec![]),
                                                shot: None,
                                                detail: Some(format!("跳过：{last}")),
                                                skipped: true,
                                                asserted: false,
                                                title: None,
                                            });
                                        }
                                        return Err(Failed {
                                            why: format!(
                                                "{} 秒内没有满足：{last}",
                                                timeout.as_secs_f64()
                                            ),
                                            marks: rects
                                                .into_iter()
                                                .map(|r| Mark {
                                                    rect: r,
                                                    kind: MarkKind::Failure,
                                                    point: None,
                                                })
                                                .collect(),
                                        });
                                    }
                                }
                                Err(e) => {
                                    return Err(Failed::new(format!(
                                        "{e:#}{}",
                                        if last.is_empty() {
                                            String::new()
                                        } else {
                                            format!("（之前：{last}）")
                                        }
                                    )))
                                }
                            }
                            std::thread::sleep(kind.poll());
                        }
                    }
                    UiAction::Goto => {
                        d.goto(step.goto.as_deref().unwrap_or_default())
                            .map_err(|e| Failed::new(format!("{e:#}")))?;
                        d.settle(timeout);
                        Ok(Done {
                            marks: Some(vec![]),
                            shot: None,
                            detail: None,
                            skipped: false,
                            asserted: false,
                            title: None,
                        })
                    }
                    UiAction::Wait => {
                        let w = step.wait.unwrap_or(crate::config::Wait::Ms(0));
                        let ms = w.pick();
                        let until = Instant::now() + Duration::from_millis(ms);
                        while Instant::now() < until && !cancelled() {
                            std::thread::sleep(
                                until
                                    .saturating_duration_since(Instant::now())
                                    .min(Duration::from_millis(100)),
                            );
                        }
                        let detail = matches!(w, crate::config::Wait::Range(_))
                            .then(|| format!("本次等了 {ms} ms"));
                        Ok(Done {
                            marks: None,
                            shot: None,
                            detail,
                            skipped: false,
                            asserted: false,
                            title: None,
                        })
                    }
                    UiAction::Notify => {
                        let n = step.notify.as_ref().expect("notify");
                        let hook = n.webhook().map(str::to_string).or_else(|| {
                            self.ctx
                                .project
                                .notify
                                .webhook
                                .as_ref()
                                .map(|h| v.render(h))
                        });
                        match self.notify_once(n.message(), hook.as_deref(), &project_root) {
                            Ok(detail) => Ok(Done {
                                marks: Some(vec![]),
                                shot: None,
                                detail: Some(detail),
                                skipped: false,
                                asserted: false,
                                title: None,
                            }),
                            Err(why) if optional => Ok(Done {
                                marks: Some(vec![]),
                                shot: None,
                                detail: Some(format!("跳过：{why}")),
                                skipped: true,
                                asserted: false,
                                title: None,
                            }),
                            Err(why) => Err(Failed::new(why)),
                        }
                    }
                    UiAction::If => {
                        let blk = step.if_.as_ref().expect("if");
                        let until =
                            Instant::now() + Duration::from_millis(step.timeout_ms.unwrap_or(0));
                        let (hit, rects) = loop {
                            match check_once(d, &blk.when) {
                                Ok((ok, _, rects)) => {
                                    if ok || Instant::now() >= until || cancelled() {
                                        break (ok, rects);
                                    }
                                }
                                Err(e) => return Err(Failed::new(format!("判断条件出错：{e:#}"))),
                            }
                            std::thread::sleep(kind.poll());
                        };
                        let branch = if hit { &blk.then } else { &blk.else_ };
                        let detail = format!(
                            "条件{}，执行 {} 里的 {} 步",
                            if hit { "满足" } else { "不满足" },
                            if hit { "then" } else { "else" },
                            branch.len()
                        );
                        next_frame = Some(Frame {
                            steps: branch.clone(),
                            pos: 0,
                            lp: None,
                        });
                        let marks = if hit {
                            rects
                                .into_iter()
                                .map(|r| Mark {
                                    rect: r,
                                    kind: MarkKind::Verified,
                                    point: None,
                                })
                                .collect()
                        } else {
                            vec![]
                        };
                        Ok(Done {
                            marks: Some(marks),
                            shot: None,
                            detail: Some(detail),
                            skipped: false,
                            asserted: false,
                            title: None,
                        })
                    }
                    UiAction::Break => {
                        if loop_depth == 0 {
                            return Err(Failed::new("break 只能写在 repeat 里面"));
                        }
                        do_break = true;
                        Ok(Done {
                            marks: None,
                            shot: None,
                            detail: Some("跳出循环".into()),
                            skipped: false,
                            asserted: false,
                            title: None,
                        })
                    }
                    UiAction::Repeat => {
                        let r = step.repeat.as_ref().expect("repeat");
                        if r.effective_times().is_none() && r.for_ms.is_none() {
                            return Err(Failed::new("repeat 要写 times（次数）、for（总时长，如 \"8h\" / \"forever\"）或 cycle（轮换取值），至少一个"));
                        }
                        if r.times == Some(0) {
                            return Err(Failed::new("repeat 的 times 至少是 1"));
                        }
                        if r.steps.is_empty() {
                            return Err(Failed::new("repeat 里没有步骤"));
                        }
                        if loop_depth >= Repeat::MAX_DEPTH {
                            return Err(Failed::new(format!(
                                "repeat 嵌套太深（最多 {} 层）",
                                Repeat::MAX_DEPTH
                            )));
                        }
                        next_frame = Some(Frame {
                            steps: r.steps.clone(),
                            pos: 0,
                            lp: Some(LoopState {
                                spec: r.clone(),
                                iter: 1,
                                started: Instant::now(),
                                ev_mark: 0,
                                out_mark: 0,
                                broke: false,
                            }),
                        });
                        Ok(Done {
                            marks: None,
                            shot: None,
                            detail: None,
                            skipped: false,
                            asserted: false,
                            title: None,
                        })
                    }
                    UiAction::Screenshot => Ok(Done {
                        marks: Some(vec![]),
                        shot: None,
                        detail: None,
                        skipped: false,
                        asserted: false,
                        title: None,
                    }),
                    UiAction::Tab => {
                        let which = step.tab.clone().unwrap_or_default();
                        let detail = d
                            .switch_tab(&which, timeout)
                            .map_err(|e| Failed::new(format!("{e:#}")))?;
                        d.settle(timeout);
                        Ok(Done {
                            marks: Some(vec![]),
                            shot: None,
                            detail: Some(detail),
                            skipped: false,
                            asserted: false,
                            title: None,
                        })
                    }
                    UiAction::Scroll => {
                        let scroll = step
                            .scroll
                            .clone()
                            .unwrap_or_else(|| Scroll::Direction(String::new()));
                        let dir = scroll.direction().to_string();
                        let until = scroll.until().cloned();
                        let until_more = scroll.until_more().cloned();
                        if until.is_some() && until_more.is_some() {
                            return Err(Failed::new("scroll 的 until 和 untilMore 不能同时写"));
                        }
                        let watch = until.is_some() || until_more.is_some();
                        let mut chase = if watch {
                            crate::engine::web::ScrollChase::until()
                        } else {
                            crate::engine::web::ScrollChase::direction_only()
                        };
                        let done = || {
                            Ok(Done {
                                marks: Some(vec![]),
                                shot: None,
                                detail: None,
                                skipped: false,
                                asserted: false,
                                title: None,
                            })
                        };
                        let iframe_miss = |e: anyhow::Error| -> Result<String, Failed> {
                            let msg = format!("{e:#}");
                            if msg.contains("没有找到 iframe") {
                                Ok(msg)
                            } else {
                                Err(Failed::new(msg))
                            }
                        };
                        if !watch {
                            loop {
                                match d.scroll_tick(&dir) {
                                    Ok((before, after)) => {
                                        chase
                                            .note(before, after)
                                            .map_err(|e| Failed::new(format!("{e:#}")))?;
                                        d.settle(timeout);
                                        return done();
                                    }
                                    Err(e) => {
                                        let why = iframe_miss(e)?;
                                        if Instant::now() >= deadline || cancelled() {
                                            return wait_err(WaitErr::Timeout(why, None));
                                        }
                                        std::thread::sleep(kind.poll());
                                    }
                                }
                            }
                        }
                        let start = match &until_more {
                            Some(loc) => Some(
                                visible_hits(d, loc).map_err(|e| Failed::new(format!("{e:#}")))?,
                            ),
                            None => None,
                        };
                        let mut last = String::new();
                        loop {
                            if let Some(loc) = &until {
                                match check_once(d, loc) {
                                    Ok((true, _, _)) => {
                                        d.settle(timeout);
                                        return done();
                                    }
                                    Ok((false, why, _)) => last = why,
                                    Err(e) => return Err(Failed::new(format!("{e:#}"))),
                                }
                            }
                            if let Some(loc) = &until_more {
                                let n = visible_hits(d, loc)
                                    .map_err(|e| Failed::new(format!("{e:#}")))?;
                                let base = start.unwrap_or(0);
                                if n > base {
                                    d.settle(timeout);
                                    return done();
                                }
                                last = format!("现在有 {n} 个，开始时 {base} 个");
                            }
                            if Instant::now() >= deadline || cancelled() {
                                let why = if last.is_empty() {
                                    "没有滚到条件".to_string()
                                } else {
                                    format!("没有滚到：{last}")
                                };
                                return wait_err(WaitErr::Timeout(why, None));
                            }
                            let (before, after) = match d.scroll_tick(&dir) {
                                Ok(ticks) => ticks,
                                Err(e) => {
                                    let why = iframe_miss(e)?;
                                    if Instant::now() >= deadline || cancelled() {
                                        return wait_err(WaitErr::Timeout(why, None));
                                    }
                                    std::thread::sleep(kind.poll());
                                    continue;
                                }
                            };
                            if let Err(e) = chase.note(before, after) {
                                return wait_err(WaitErr::Fatal(format!("{e:#}"), vec![]));
                            }
                            let pause_until = Instant::now() + kind.poll();
                            while Instant::now() < pause_until && !cancelled() {
                                std::thread::sleep(
                                    pause_until
                                        .saturating_duration_since(Instant::now())
                                        .min(Duration::from_millis(50)),
                                );
                            }
                        }
                    }
                    other => {
                        let r = match other {
                            UiAction::Type => {
                                d.type_text(step.type_text.as_deref().unwrap_or_default())
                            }
                            UiAction::Press => d.press(step.press.as_deref().unwrap_or_default()),
                            UiAction::Swipe => d.swipe(step.swipe.as_deref().unwrap_or_default()),
                            UiAction::Back => d.back(),
                            // 桌面应用的 launch 步骤 = 重新启动（先正常退出）
                            UiAction::Launch => {
                                d.launch(kind == UiKind::Desktop || step.clear_data == Some(true))
                            }
                            UiAction::Stop => d.stop(),
                            _ => unreachable!(),
                        };
                        r.map_err(|e| Failed::new(format!("{e:#}")))?;
                        d.settle(timeout);
                        Ok(Done {
                            marks: Some(vec![]),
                            shot: None,
                            detail: None,
                            skipped: false,
                            asserted: false,
                            title: None,
                        })
                    }
                }
            })();

            // ---- repeat 开始：不单独记一条（结束时记汇总）；校验没通过才走失败记录 ----
            if step.action() == Some(UiAction::Repeat) && res.is_ok() {
                if let Some(mut f) = next_frame.take() {
                    if let Some(lp) = f.lp.as_mut() {
                        lp.ev_mark = ev.steps.len();
                        lp.out_mark = outcomes.len();
                        self.runtime_vars
                            .insert(lp.spec.var_name().to_string(), VarVal::Str("1".into()));
                        for (k, val) in lp.spec.cycle_values(1) {
                            self.runtime_vars.insert(k, VarVal::Str(val));
                        }
                        if !stack.iter().any(|f| f.lp.is_some()) {
                            self.emit_loop_progress(&rel, &ev.dir, lp);
                        }
                    }
                    stack.push(f);
                }
                n -= 1;
                continue;
            }

            // ---- 屏幕文字识别的摘要：通过时记命中与置信度，失败时列出屏幕上识别到的文字 ----
            let res = if step_ocr {
                let note = crate::engine::ocr_match::take_note();
                match (res, note) {
                    (Ok(mut done), Some(nt)) => {
                        done.detail = Some(match done.detail {
                            Some(d) => format!("{d}；{nt}"),
                            None => nt,
                        });
                        Ok(done)
                    }
                    (Err(mut f), Some(nt)) => {
                        f.why = format!("{}（{nt}）", f.why);
                        Err(f)
                    }
                    (res, None) => res,
                }
            } else {
                res
            };

            // ---- 捕获 ----
            let res = match res {
                Ok(mut done) if !done.skipped && !step.capture.is_empty() => {
                    match self.ui_capture(d, &step, deadline, &cancelled) {
                        Ok(got) => {
                            let text = got
                                .iter()
                                .map(|(k, v)| format!("{k} = {}", super::clip_preview_short(v)))
                                .collect::<Vec<_>>()
                                .join("，");
                            for (k, val) in got {
                                self.runtime_vars.insert(k, VarVal::Str(val));
                            }
                            done.detail = Some(match done.detail {
                                Some(d) => format!("{d}；捕获 {text}"),
                                None => format!("捕获 {text}"),
                            });
                            Ok(done)
                        }
                        Err(f) => Err(f),
                    }
                }
                other => other,
            };

            let mut title = title;
            if let Ok(Done { title: Some(t), .. }) = &res {
                title = t.clone();
            }
            let mut notes = d.take_notes();
            let duration = started.elapsed().as_millis() as u64 - at;
            let (status, shot, detail) = match res {
                Ok(done) => {
                    let shot = match (done.shot, done.marks) {
                        (Some(s), _) => Some(s),
                        (None, Some(marks)) if all_shots || step.screenshot.is_some() => {
                            let name = match &step.screenshot {
                                Some(label) => format!("{n:02}-{}.jpg", {
                                    let s = file_slug(label);
                                    if s.is_empty() {
                                        "screenshot".to_string()
                                    } else {
                                        s
                                    }
                                }),
                                None => shot_name(key),
                            };
                            match snap(d, &name, &marks, observe_only) {
                                Ok(s) => Some(s),
                                Err(e) => {
                                    notes.push(e);
                                    None
                                }
                            }
                        }
                        _ => None,
                    };
                    if done.asserted {
                        outcomes.push(TestOutcome {
                            expr: format!("#{n} {title}"),
                            pass: true,
                            detail: None,
                            ..Default::default()
                        });
                    }
                    (
                        if done.skipped {
                            UiStepStatus::Skipped
                        } else {
                            UiStepStatus::Passed
                        },
                        shot,
                        done.detail,
                    )
                }
                Err(f) => {
                    let shot = snap(
                        d,
                        &shot_name(&format!("{key}-failed")),
                        &f.marks,
                        observe_only,
                    )
                    .ok();
                    outcomes.push(TestOutcome {
                        expr: format!("#{n} {title}"),
                        pass: false,
                        detail: Some(f.why.clone()),
                        ..Default::default()
                    });
                    failed = true;
                    ocr_failed = step_ocr;
                    (UiStepStatus::Failed, shot, Some(f.why))
                }
            };
            let detail = match (detail, notes.is_empty()) {
                (d, true) => d,
                (Some(d), false) => Some(format!("{d}；{}", notes.join("；"))),
                (None, false) => Some(notes.join("；")),
            };
            let mark = match status {
                UiStepStatus::Passed => "✔",
                UiStepStatus::Failed => "✘",
                UiStepStatus::Skipped => "⇣",
            };
            self.emit(RunEvent::Log {
                file: rel.clone(),
                line: self.redact_str(&format!("{mark} #{n} {title}  {duration}ms")),
            });
            let rec = StepRecord {
                index: n,
                action: key.to_string(),
                title,
                status,
                at_ms: at,
                duration_ms: duration,
                screenshot: shot,
                detail,
                video_ms: None,
            };
            // 循环里的步骤只写日志：实时面板每轮都追加会越跑越长；通知命令和失败照常推送
            if !in_loop || rec.action == "notify" || rec.status == UiStepStatus::Failed {
                self.emit_ui_step(&rel, &ev.dir, &rec);
            }
            // D14 ②：录屏时每步结束重测已登记的 secret 输入框位置（变了就追加打码区域，测不了就删视频）
            if let (UiKind::Web, Some(v)) = (kind, &opts.video) {
                v.track_secrets(&ev.dir, d.secret_rects(), crate::history::now_ms());
            }
            ev.steps.push(rec);
            if failed {
                // 失败时还在循环里：每个没走完的循环记一条，说明是第几轮挂的
                for f in stack.iter().rev() {
                    if let Some(lp) = &f.lp {
                        n += 1;
                        let title = format!("重复在第 {} 次中途失败", lp.iter);
                        let rec = StepRecord {
                            index: n,
                            action: "repeat".into(),
                            title,
                            status: UiStepStatus::Failed,
                            at_ms: started.elapsed().as_millis() as u64,
                            duration_ms: lp.started.elapsed().as_millis() as u64,
                            screenshot: None,
                            detail: None,
                            video_ms: None,
                        };
                        self.emit_ui_step(&rel, &ev.dir, &rec);
                        ev.steps.push(rec);
                    }
                }
                break;
            }
            if do_break {
                // 丢掉 if 分支等内层帧，把最近的循环标记为结束：下一轮判断时记汇总、不再开始新一轮
                while let Some(f) = stack.last_mut() {
                    if let Some(lp) = f.lp.as_mut() {
                        lp.broke = true;
                        f.pos = f.steps.len();
                        break;
                    }
                    stack.pop();
                }
            }
            if let Some(f) = next_frame.take() {
                stack.push(f);
            }
        }

        // ---- 结束画面 + 失败现场 ----
        let n = n + 1;
        let at = started.elapsed().as_millis() as u64;
        if !failed {
            let shot = snap(d, &format!("{n:02}-final.jpg"), &[], false).ok();
            let rec = StepRecord {
                index: n,
                action: "final".into(),
                title: "结束画面".into(),
                status: UiStepStatus::Passed,
                at_ms: at,
                duration_ms: 0,
                screenshot: shot,
                detail: None,
                video_ms: None,
            };
            self.emit_ui_step(&rel, &ev.dir, &rec);
            ev.steps.push(rec);
        } else {
            ev.artifacts = d.failure_scene(dir);
            // 屏幕文字识别的失败现场：识别到的全部文字、位置与置信度（对照着改定位）
            if ocr_failed {
                if let Some(frame) = crate::engine::ocr::take_last() {
                    let text = serde_json::to_string_pretty(&frame.to_json()).unwrap_or_default();
                    if crate::fsx::write(dir.join("ocr.json"), text.as_bytes()).is_ok() {
                        ev.artifacts.push(eui::Artifact {
                            label: "屏幕文字识别（OCR）".into(),
                            file: "ocr.json".into(),
                        });
                    }
                }
            }
        }
        // ---- 失败回调（onFail）：用例失败时运行通知命令；失败了也不改变用例的结论 ----
        if failed && !on_fail.is_empty() && !cancelled() {
            let why = outcomes
                .iter()
                .rev()
                .find(|o| !o.pass)
                .and_then(|o| o.detail.clone().or_else(|| Some(o.expr.clone())))
                .unwrap_or_else(|| "用例失败".into());
            let failed_step = ev
                .steps
                .iter()
                .rev()
                .find(|r| r.status == UiStepStatus::Failed && r.action != "repeat")
                .map(|r| r.title.clone())
                .unwrap_or_default();
            // 失败原因可能很长（带整屏识别结果）：通知里只留开头
            let why = if why.chars().count() > 200 {
                format!("{}…", why.chars().take(200).collect::<String>())
            } else {
                why
            };
            self.runtime_vars
                .insert("error".into(), VarVal::Str(self.redact_str(&why)));
            self.runtime_vars.insert(
                "failedStep".into(),
                VarVal::Str(self.redact_str(&failed_step)),
            );
            let v = {
                let mut v = self.vars_for(&dc.chain);
                if let Some(row) = row {
                    v.push_layer(row.clone());
                }
                v
            };
            let mut k = n;
            for st in on_fail {
                k += 1;
                let st = render_step(st, &v);
                let t0 = Instant::now();
                let (status, detail) = match st.notify.as_ref() {
                    Some(n) => {
                        let hook = n.webhook().map(str::to_string).or_else(|| {
                            self.ctx
                                .project
                                .notify
                                .webhook
                                .as_ref()
                                .map(|h| v.render(h))
                        });
                        match self.notify_once(n.message(), hook.as_deref(), &project_root) {
                            Ok(d) => (UiStepStatus::Passed, Some(d)),
                            Err(w) => (UiStepStatus::Failed, Some(w)),
                        }
                    }
                    None => (
                        UiStepStatus::Failed,
                        Some("失败回调里只能写 notify".to_string()),
                    ),
                };
                let title = format!("失败回调：{}", describe_ui_step(&st, kind));
                self.emit(RunEvent::Log {
                    file: rel.clone(),
                    line: self.redact_str(&format!(
                        "{} #{k} {title}",
                        if status == UiStepStatus::Passed {
                            "✔"
                        } else {
                            "✘"
                        }
                    )),
                });
                let rec = StepRecord {
                    index: k,
                    action: "notify".into(),
                    title,
                    status,
                    at_ms: started.elapsed().as_millis() as u64,
                    duration_ms: t0.elapsed().as_millis() as u64,
                    screenshot: None,
                    detail,
                    video_ms: None,
                };
                self.emit_ui_step(&rel, &ev.dir, &rec);
                ev.steps.push(rec);
            }
        }
        (outcomes, ev)
    }

    /// 发一条通知：弹本机通知、记日志、有 webhook 就 POST。内容里 secret 变量的值先脱敏
    fn notify_once(
        &self,
        message: &str,
        webhook: Option<&str>,
        project_root: &Path,
    ) -> Result<String, String> {
        let r = super::notify::send(
            &self.redact_str(message),
            webhook,
            project_root,
            &self.ctx.proxy,
        );
        match r.error {
            Some(e) if r.done.is_empty() => Err(e),
            Some(e) => Err(format!("{e}（已完成：{}）", r.done.join("、"))),
            None => Ok(format!("已通知：{}", r.done.join("、"))),
        }
    }

    /// 本步完成后的捕获：(变量名, 值)
    fn ui_capture(
        &mut self,
        d: &mut dyn UiDriver,
        step: &UiStep,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<(String, String)>, Failed> {
        let mut got = vec![];
        for (name, src) in &step.capture {
            let raw = match src {
                CaptureSource::Builtin(b) if b == "clipboard" => d
                    .clipboard()
                    .map_err(|e| Failed::new(format!("捕获 {name}：{e:#}")))?,
                CaptureSource::Builtin(b) => {
                    let p = d
                        .page()
                        .map_err(|e| Failed::new(format!("捕获 {name}：{e:#}")))?;
                    match b.as_str() {
                        "url" | "package" | "app" | "host" => p.location,
                        "title" | "activity" | "window" | "desktop" => p.title,
                        other => return Err(Failed::new(format!("捕获 {name}：不认识的来源 {other}（Web 写 url / title / \"clipboard\"，Android 写 activity，Mac 桌面写 window，远程桌面也可以写 \"clipboard\"（以及 desktop / host），或写一个元素定位）"))),
                    }
                }
                CaptureSource::Element(loc) => {
                    let el =
                        wait_element(d, loc, deadline, false, cancelled).map_err(|e| match e {
                            WaitErr::Timeout(w, _) | WaitErr::Fatal(w, _) => {
                                Failed::new(format!("捕获 {name}：{w}"))
                            }
                        })?;
                    match &loc.attr {
                        Some(a) => d
                            .attr(&el, a)
                            .map_err(|e| Failed::new(format!("捕获 {name}：{e:#}")))?
                            .ok_or_else(|| Failed::new(format!("捕获 {name}：元素没有属性 {a}")))?,
                        None => el
                            .value
                            .clone()
                            .filter(|v| !v.is_empty())
                            .unwrap_or(el.text.clone()),
                    }
                }
            };
            let regex = match src {
                CaptureSource::Element(l) => l.regex.clone(),
                _ => None,
            };
            let val = match regex {
                Some(re) => {
                    let re = regex::Regex::new(&re)
                        .map_err(|e| Failed::new(format!("捕获 {name}：正则写法有误：{e}")))?;
                    let caps = re.captures(&raw).ok_or_else(|| {
                        Failed::new(format!(
                            "捕获 {name}：「{}」里没有匹配正则的内容",
                            super::clip_preview_short(&raw)
                        ))
                    })?;
                    caps.get(1)
                        .or(caps.get(0))
                        .map(|m| m.as_str().to_string())
                        .unwrap_or_default()
                }
                None => raw,
            };
            got.push((name.clone(), val));
        }
        Ok(got)
    }
}

/// 步骤里的文字替换变量
fn render_step(s: &UiStep, v: &Vars) -> UiStep {
    let r = |o: &Option<String>| o.as_ref().map(|x| v.render(x));
    let rl = |o: &Option<Locator>| o.as_ref().map(|l| render_locator(l, v));
    UiStep {
        goto: r(&s.goto),
        click: rl(&s.click),
        tap: rl(&s.tap),
        long_press: rl(&s.long_press),
        hover: rl(&s.hover),
        fill: rl(&s.fill),
        select: rl(&s.select),
        type_text: r(&s.type_text),
        press: r(&s.press),
        swipe: r(&s.swipe),
        scroll: s.scroll.as_ref().map(|sc| match sc {
            Scroll::Direction(d) => Scroll::Direction(v.render(d)),
            Scroll::By(b) => Scroll::By(ScrollBy {
                direction: v.render(&b.direction),
                until: b.until.as_ref().map(|l| render_locator(l, v)),
                until_more: b.until_more.as_ref().map(|l| render_locator(l, v)),
            }),
        }),
        wait_for: rl(&s.wait_for),
        expect: rl(&s.expect),
        screenshot: r(&s.screenshot),
        value: r(&s.value),
        notify: s.notify.as_ref().map(|n| match n {
            crate::config::Notify::Text(t) => crate::config::Notify::Text(v.render(t)),
            crate::config::Notify::Spec(sp) => {
                crate::config::Notify::Spec(crate::config::NotifySpec {
                    message: v.render(&sp.message),
                    webhook: sp.webhook.as_ref().map(|w| v.render(w)),
                })
            }
        }),
        if_: s.if_.as_ref().map(|b| IfBlock {
            when: render_locator(&b.when, v),
            then: b.then.clone(),
            else_: b.else_.clone(),
        }),
        capture: s
            .capture
            .iter()
            .map(|(k, c)| {
                (
                    k.clone(),
                    match c {
                        CaptureSource::Element(l) => {
                            CaptureSource::Element(Box::new(render_locator(l, v)))
                        }
                        other => other.clone(),
                    },
                )
            })
            .collect(),
        frame: r(&s.frame),
        ..s.clone()
    }
}

/// 步骤清单（dry-run 预览）
pub fn describe_steps(steps: &[UiStep], vars: &Vars, kind: UiKind) -> String {
    let mut lines = vec![];
    describe_into(steps, vars, kind, 0, &mut lines);
    lines.join("\n")
}

/// 步骤清单 + 用例失败时的回调（dry-run 预览）
pub fn describe_case(steps: &[UiStep], on_fail: &[UiStep], vars: &Vars, kind: UiKind) -> String {
    let mut lines = vec![];
    describe_into(steps, vars, kind, 0, &mut lines);
    if !on_fail.is_empty() {
        lines.push("失败时：".into());
        describe_into(on_fail, vars, kind, 1, &mut lines);
    }
    lines.join("\n")
}

fn describe_into(steps: &[UiStep], vars: &Vars, kind: UiKind, depth: usize, out: &mut Vec<String>) {
    let pad = "  ".repeat(depth);
    for (i, s) in steps.iter().enumerate() {
        out.push(format!(
            "{pad}#{} {}",
            i + 1,
            describe_ui_step(&render_step(s, vars), kind)
        ));
        if let Some(r) = &s.repeat {
            describe_into(&r.steps, vars, kind, depth + 1, out);
        }
        if let Some(b) = &s.if_ {
            describe_into(&b.then, vars, kind, depth + 1, out);
            if !b.else_.is_empty() {
                out.push(format!("{pad}  否则"));
                describe_into(&b.else_, vars, kind, depth + 1, out);
            }
        }
    }
}

/// 录屏打码（D14）：fill / select 的目标是密码框，或填入 / 选择的值含任一 secret 变量值时要加保护。
/// 返回 Some(是否按圆点显示)：fill 为真；select 的选中项不是文本输入，只跟踪位置。不是 secret 目标为 None
fn secret_protection(
    action: UiAction,
    el_secret: bool,
    value: &str,
    secrets: &[String],
) -> Option<bool> {
    let has_secret = secrets
        .iter()
        .any(|s| !s.is_empty() && value.contains(s.as_str()));
    (el_secret || has_secret).then_some(action == UiAction::Fill)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(index: usize, action: &str, shot: Option<&str>) -> StepRecord {
        StepRecord {
            index,
            action: action.into(),
            title: String::new(),
            status: UiStepStatus::Passed,
            at_ms: 0,
            duration_ms: 0,
            screenshot: shot.map(String::from),
            detail: None,
            video_ms: None,
        }
    }

    #[test]
    fn loop_progress_and_duration_read_naturally() {
        assert_eq!(human_duration(35_000), "35 秒");
        assert_eq!(human_duration(552_000), "9 分 12 秒");
        assert_eq!(human_duration(3_720_000), "1 小时 02 分");
        let lp = |times: Option<u32>, for_ms: Option<u64>| LoopState {
            spec: Repeat {
                times,
                for_ms,
                ..Default::default()
            },
            iter: 12,
            started: Instant::now(),
            ev_mark: 0,
            out_mark: 0,
            broke: false,
        };
        assert_eq!(
            loop_progress_text(&lp(Some(20), None)),
            "第 12/20 轮，已运行 0 秒"
        );
        assert_eq!(
            loop_progress_text(&lp(None, Some(28_800_000))),
            "第 12 轮，已运行 0 秒（最长 8 小时 00 分）"
        );
    }

    #[test]
    fn trimming_an_iteration_drops_records_and_shots_but_keeps_notify() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["02-tap.jpg", "03-final.jpg", "01-keep.jpg"] {
            std::fs::write(dir.path().join(f), b"x").unwrap();
        }
        let mut ev = UiEvidence {
            steps: vec![
                rec(0, "open", None),
                rec(1, "tap", Some("01-keep.jpg")),
                rec(2, "tap", Some("02-tap.jpg")),
                rec(3, "notify", None),
                rec(4, "expect", Some("03-final.jpg")),
            ],
            ..Default::default()
        };
        let mut outcomes = vec![
            TestOutcome {
                expr: "前".into(),
                pass: true,
                detail: None,
                ..Default::default()
            },
            TestOutcome {
                expr: "本轮".into(),
                pass: true,
                detail: None,
                ..Default::default()
            },
        ];
        // 本轮从第 2 条记录、第 1 条断言开始
        trim_iteration(&mut ev, &mut outcomes, dir.path(), 2, 1);
        assert_eq!(
            ev.steps.iter().map(|s| s.index).collect::<Vec<_>>(),
            [0, 1, 3],
            "只丢本轮的，notify 保留"
        );
        assert_eq!(outcomes.len(), 1);
        assert!(
            dir.path().join("01-keep.jpg").exists()
                && !dir.path().join("02-tap.jpg").exists()
                && !dir.path().join("03-final.jpg").exists()
        );
    }

    #[test]
    fn render_locator_substitutes_within() {
        let mut v = Vars::new();
        v.push_str_layer([("task".into(), "数学周练".into())]);
        let l: Locator =
            serde_json::from_str(r#"{"role":"button","name":"催收","within":"任务 {{task}}"}"#)
                .unwrap();
        let out = render_locator(&l, &v);
        assert_eq!(out.within.as_deref(), Some("任务 数学周练"));
        assert_eq!(out.name.as_deref(), Some("催收"));
        assert!(l.texts().iter().any(|t| t.contains("{{task}}")));
    }

    /// 审查 I1：fill 与 select 用同一个判定（密码框，或值含任一非空 secret 值）；fill 要求按圆点显示，
    /// select 只跟踪位置；不是 secret 目标时不加保护
    #[test]
    fn fill_and_select_share_one_secret_condition() {
        let secrets = vec!["PIN-424242".to_string(), String::new()];
        for (action, dots) in [(UiAction::Fill, true), (UiAction::Select, false)] {
            assert_eq!(
                secret_protection(action, false, "x PIN-424242 y", &secrets),
                Some(dots)
            );
            assert_eq!(
                secret_protection(action, true, "plain", &secrets),
                Some(dots)
            );
            assert_eq!(secret_protection(action, false, "plain", &secrets), None);
            // 空 secret 值不算命中
            assert_eq!(secret_protection(action, false, "", &secrets), None);
        }
    }

    struct ClipStub {
        els: Vec<Element>,
        clip: Result<String, String>,
    }

    impl UiDriver for ClipStub {
        fn kind(&self) -> UiKind {
            UiKind::Web
        }
        fn find(&mut self, _: &Locator) -> anyhow::Result<Vec<Element>> {
            Ok(self.els.clone())
        }
        fn page(&mut self) -> anyhow::Result<eui::PageInfo> {
            Ok(eui::PageInfo::default())
        }
        fn actionable(&mut self, el: &Element) -> anyhow::Result<eui::Actionable> {
            Ok(eui::Actionable::Ok(el.clone()))
        }
        fn click(&mut self, _: &Element) -> anyhow::Result<()> {
            Ok(())
        }
        fn long_press(&mut self, _: &Element) -> anyhow::Result<()> {
            Ok(())
        }
        fn hover(&mut self, _: &Element) -> anyhow::Result<()> {
            Ok(())
        }
        fn fill(&mut self, _: &Element, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn select(&mut self, _: &Element, _: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }
        fn type_text(&mut self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn press(&mut self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn swipe(&mut self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn back(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn goto(&mut self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn launch(&mut self, _: bool) -> anyhow::Result<()> {
            Ok(())
        }
        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn settle(&mut self, _: Duration) {}
        fn screenshot(&mut self) -> anyhow::Result<eui::Shot> {
            anyhow::bail!("no shot")
        }
        fn attr(&mut self, _: &Element, _: &str) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        fn clipboard(&mut self) -> anyhow::Result<String> {
            self.clip.clone().map_err(|e| anyhow::anyhow!(e))
        }
        fn failure_scene(&mut self, _: &Path) -> Vec<eui::Artifact> {
            vec![]
        }
        fn environment(&mut self) -> Vec<(String, String)> {
            vec![]
        }
    }

    #[test]
    fn text_expect_element_text_when_value_missing() {
        let mut d = ClipStub {
            els: vec![Element {
                visible: true,
                text: "新文案".into(),
                value: None,
                ..Default::default()
            }],
            clip: Ok(String::new()),
        };
        let loc: Locator =
            serde_json::from_str(r#"{"text":"文案","value":{"ne":"旧文案"}}"#).unwrap();
        let (ok, why, _) = check_once(&mut d, &loc).unwrap();
        assert!(ok, "{why}");
    }

    #[test]
    fn clipboard_expect() {
        let mut v = Vars::new();
        v.push_str_layer([("old".into(), "A-1".into())]);
        let loc: Locator = serde_json::from_str(r#"{"clipboard":{"ne":"{{old}}"}}"#).unwrap();
        assert!(loc.texts().iter().any(|t| t.contains("{{old}}")));
        match render_locator(&loc, &v).clipboard.unwrap() {
            TextExpect::Ne(n) => assert_eq!(n.ne, "A-1"),
            other => panic!("{other:?}"),
        }
        let mut d = ClipStub {
            els: vec![],
            clip: Ok("A-1".into()),
        };
        let same: Locator = serde_json::from_str(r#"{"clipboard":"A-1"}"#).unwrap();
        let (ok, why, _) = check_once(&mut d, &same).unwrap();
        assert!(ok, "{why}");
        let differ: Locator = serde_json::from_str(r#"{"clipboard":{"ne":"A-1"}}"#).unwrap();
        let (ok, why, _) = check_once(&mut d, &differ).unwrap();
        assert!(!ok, "{why}");
        d.clip = Err("当前页面不是 http(s)，不能读剪贴板".into());
        let err = check_once(&mut d, &same).unwrap_err();
        assert!(format!("{err:#}").contains("http"), "{err:#}");
        d.clip = Err("找到 2 个 iframe 符合「pay」：把 frame 写得更具体".into());
        let err = check_once(&mut d, &same).unwrap_err();
        assert!(format!("{err:#}").contains("iframe"), "{err:#}");
        d.clip = Err("没有找到 iframe「pay」".into());
        let (ok, why, _) = check_once(&mut d, &same).unwrap();
        assert!(!ok && why.contains("没有找到 iframe"), "{why}");
        d.clip = Err("读不到剪贴板：denied".into());
        let (ok, why, _) = check_once(&mut d, &same).unwrap();
        assert!(!ok && why.contains("读不到剪贴板"), "{why}");
        d.clip = Err("读不到剪贴板：NotAllowedError at https://teacher.example".into());
        let (ok, why, _) = check_once(&mut d, &same).unwrap();
        assert!(!ok && why.contains("读不到剪贴板"), "{why}");
    }

    #[test]
    fn render_step_substitutes_frame() {
        let mut v = Vars::new();
        v.push_str_layer([("panel".into(), "收银台".into())]);
        let s: UiStep =
            serde_json::from_str(r#"{"click":{"text":"支付"},"frame":"{{panel}}"}"#).unwrap();
        assert!(s.texts().iter().any(|t| t.contains("{{panel}}")));
        let out = render_step(&s, &v);
        assert_eq!(out.frame.as_deref(), Some("收银台"));
        assert_eq!(out.tab, None);
    }

    #[test]
    fn scroll_until_renders_locators_and_description() {
        let mut v = Vars::new();
        v.push_str_layer([("grade".into(), "七年级".into())]);
        let s: UiStep = serde_json::from_str(
            r#"{"scroll":{"direction":"down","until":{"text":"{{grade}}数学"},"untilMore":{"role":"row","hasText":"{{grade}}"}}}"#,
        )
        .unwrap();
        assert!(s.texts().iter().any(|t| t.contains("{{grade}}")));
        assert_eq!(s.all_locators().len(), 2);
        let out = render_step(&s, &v);
        match out.scroll.unwrap() {
            Scroll::By(b) => {
                assert_eq!(b.until.unwrap().text.as_deref(), Some("七年级数学"));
                assert_eq!(b.until_more.unwrap().has_text.as_deref(), Some("七年级"));
            }
            Scroll::Direction(d) => panic!("应是对象，得到 {d}"),
        }
        let plain: UiStep = serde_json::from_str(r#"{"scroll":"up"}"#).unwrap();
        assert_eq!(describe_ui_step(&plain, UiKind::Web), "向上滚动");
        let until: UiStep = serde_json::from_str(
            r#"{"scroll":{"direction":"down","until":{"text":"七年级数学"}}}"#,
        )
        .unwrap();
        assert_eq!(
            describe_ui_step(&until, UiKind::Web),
            "向下滚动，直到 文字「七年级数学」可见"
        );
        let more: UiStep =
            serde_json::from_str(r#"{"scroll":{"direction":"down","untilMore":{"text":"行"}}}"#)
                .unwrap();
        assert_eq!(
            describe_ui_step(&more, UiKind::Web),
            "向下滚动，直到 文字「行」变多"
        );
    }

    #[test]
    fn optional_step_uses_short_default_timeout_unless_explicit() {
        let plain: UiStep = serde_json::from_str(r#"{"click":{"text":"确定"}}"#).unwrap();
        assert_eq!(effective_step_timeout_ms(&plain, 15_000), 15_000);

        let opt: UiStep =
            serde_json::from_str(r#"{"click":{"text":"取消"},"optional":true}"#).unwrap();
        assert_eq!(
            effective_step_timeout_ms(&opt, 15_000),
            DEFAULT_OPTIONAL_TIMEOUT_MS
        );
        // 用例级默认超时本身更短时不拉长
        assert_eq!(effective_step_timeout_ms(&opt, 500), 500);

        let opt_explicit: UiStep =
            serde_json::from_str(r#"{"click":{"text":"取消"},"optional":true,"timeoutMs":8000}"#)
                .unwrap();
        assert_eq!(effective_step_timeout_ms(&opt_explicit, 15_000), 8_000);
    }
}
