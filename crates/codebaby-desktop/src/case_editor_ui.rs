//! 用例编辑器里 Web / Android / Mac 桌面的界面（与其他协议同一个编辑器、同一套断言 / 高级页，只有请求部分不同）：
//! - 地址栏：Web 写要打开的页面，Android 写应用包名，Mac 桌面写应用名称；右侧「读取元素」打开页面 / 读设备当前界面 / 读应用窗口，列出元素与推荐定位
//! - 步骤：一行一步（动作 + 目标 + 值），目标可从读取到的元素里点选；每行下方用人话复述这一步
//! - Android 另有「应用」页：Activity / APK / 启动前清除数据；Mac 桌面的「应用」页：窗口标题 / 启动前先退出
use super::CaseEditor;
use crate::case_form::{ui_has_text, ui_kind, ui_targets_locator, UiStepForm};
use codebaby_core::config::{UiAction, UiKind};
use codebaby_core::protocols::SnapElement;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    switch::Switch,
    tab::{Tab, TabBar},
    v_flex, ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, AppContext as _, Context, Entity, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, StatefulInteractiveElement as _,
    Styled as _, Window,
};
use serde_json::Value;

/// 步骤里的一行
pub(super) struct UiRow {
    pub action: UiAction,
    pub target: Entity<InputState>,
    pub value: Entity<InputState>,
    pub capture: Entity<InputState>,
    pub timeout: Entity<InputState>,
    pub optional: bool,
    pub clear_data: bool,
    pub frame: String,
    pub raw: Option<Value>,
}

fn target_placeholder(a: UiAction, kind: UiKind) -> &'static str {
    let android = kind == UiKind::Android;
    if kind == UiKind::Desktop {
        match a {
            UiAction::Click => return "要点的元素：{\"role\": \"button\", \"name\": \"保存\"}；直接写文字 = 按文字找；读不到文字的界面：{\"ocr\": \"保存\"}",
            UiAction::Fill => return "输入框：{\"role\": \"textfield\"} / {\"label\": \"名称\"}",
            UiAction::Select => return "下拉框：{\"role\": \"combobox\", \"name\": \"字体\"}",
            UiAction::WaitFor | UiAction::Expect => return "条件：{\"role\": \"button\", \"name\": \"保存\"} / {\"title\": \"设置\"}（窗口标题） / {\"text\": \"已保存\", \"state\": \"hidden\"}",
            UiAction::Press => return "按键：Enter / Escape / Meta+s（⌘S） / Control+a",
            _ => {}
        }
    }
    match a {
        UiAction::Click | UiAction::LongPress | UiAction::Hover if android => "要点的元素：{\"id\": \"login\"} / {\"text\": \"登录\"}；直接写文字 = 按文字找；读不到文字的界面（小程序）：{\"ocr\": \"登录\"}",
        UiAction::Click | UiAction::LongPress | UiAction::Hover => "要点的元素：{\"role\": \"button\", \"name\": \"登录\"}；直接写文字 = 按文字找；读不到文字的界面：{\"ocr\": \"登录\"}",
        UiAction::Fill if android => "输入框：{\"id\": \"phone\"} / {\"label\": \"手机号\"}",
        UiAction::Fill => "输入框：{\"label\": \"手机号\"} / {\"placeholder\": \"请输入手机号\"}",
        UiAction::Select => "下拉框：{\"label\": \"城市\"}",
        UiAction::WaitFor | UiAction::Expect if android => "条件：{\"text\": \"我的订单\"} / {\"activity\": \"MainActivity\"} / {\"ocr\": \"已约满\", \"state\": \"hidden\"}（屏幕文字）",
        UiAction::WaitFor | UiAction::Expect => "条件：{\"url\": \"/orders\"} / {\"role\": \"heading\", \"name\": \"我的订单\"} / {\"text\": \"加载中\", \"state\": \"hidden\"}",
        UiAction::Goto => "地址：/settings 或完整地址；支持 {{变量}}",
        UiAction::Type => "要输入的文字（输入到当前焦点）",
        UiAction::Press if android => "按键：Back / Home / Enter / Backspace / KEYCODE_*",
        UiAction::Press => "按键：Enter / Tab / Escape / ArrowDown / Control+a",
        UiAction::Swipe => "手指移动的方向：up / down / left / right",
        UiAction::Scroll => "方向：up / down / left / right（手指移动的方向）。滚到出现：{\"direction\": \"down\", \"until\": {\"text\": \"七年级数学\"}}；变多写 untilMore",
        UiAction::Tab => "new 跟上最新的新标签页；main 回到本用例最初的标签页（不是浏览器后退）",
        UiAction::Screenshot => "这张截图的名字，如 下单成功",
        UiAction::Wait => "静候毫秒数，或随机区间 {\"min\": 3000, \"max\": 8000}（尽量用「等待」）",
        UiAction::Repeat => "重复：{\"times\": 10, \"forMs\": 60000, \"until\": 条件, \"steps\": [步骤…]}（times / forMs 至少写一个；guide control）",
        UiAction::If => "条件分支：{\"when\": 条件, \"then\": [步骤…], \"else\": [步骤…]}（guide control）",
        UiAction::Notify => "通知文字，如 {{date}} 有号；要发 webhook：{\"message\": \"…\", \"webhook\": \"https://…\"}",
        UiAction::Back | UiAction::Launch | UiAction::Stop | UiAction::Break => "",
    }
}

impl CaseEditor {
    fn ui_row(&mut self, f: &UiStepForm, window: &mut Window, cx: &mut Context<Self>) -> UiRow {
        let kind = ui_kind(self.protocol);
        let target = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(target_placeholder(f.action, kind))
                .default_value(f.target.clone())
        });
        let value_hint = if f.action == UiAction::Select {
            "选项文字或值"
        } else {
            "要填的内容；支持 {{变量}}"
        };
        let value = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(value_hint)
                .default_value(f.value.clone())
        });
        let capture = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("捕获（可选）")
                .default_value(f.capture.clone())
        });
        let timeout = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("超时 ms")
                .default_value(f.timeout.clone())
        });
        for input in [&target, &value, &capture, &timeout] {
            self._ui_subs.push(cx.subscribe_in(
                input,
                window,
                |this, _, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::Change) {
                        this.refresh_dirty(cx);
                        cx.notify();
                    }
                },
            ));
        }
        UiRow {
            action: f.action,
            target,
            value,
            capture,
            timeout,
            optional: f.optional,
            clear_data: f.clear_data,
            frame: f.frame.clone(),
            raw: f.raw.clone(),
        }
    }

    pub(super) fn set_ui_steps(
        &mut self,
        steps: &[UiStepForm],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._ui_subs.clear();
        self.ui_steps = steps.iter().map(|f| self.ui_row(f, window, cx)).collect();
    }

    pub(super) fn current_ui_steps(&self, cx: &gpui_kit::App) -> Vec<UiStepForm> {
        let input = |e: &Entity<InputState>| e.read(cx).value().to_string();
        self.ui_steps
            .iter()
            .map(|r| UiStepForm {
                action: r.action,
                target: input(&r.target),
                value: input(&r.value),
                capture: input(&r.capture),
                timeout: input(&r.timeout),
                optional: r.optional,
                clear_data: r.clear_data,
                frame: r.frame.clone(),
                raw: r.raw.clone(),
            })
            .collect()
    }

    fn edit_ui_steps(
        &mut self,
        f: impl FnOnce(&mut Vec<UiStepForm>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut steps = self.current_ui_steps(cx);
        f(&mut steps);
        self.set_ui_steps(&steps, window, cx);
        self.refresh_dirty(cx);
        cx.notify();
    }

    fn set_ui_action(
        &mut self,
        ix: usize,
        a: UiAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_ui_steps(
            |s| {
                if let Some(st) = s.get_mut(ix) {
                    if st.action != a {
                        // 都以元素为目标（点击 ↔ 断言 …）时保留目标
                        let keep = ui_targets_locator(st.action) && ui_targets_locator(a);
                        let mut n = UiStepForm::new(a);
                        if keep {
                            n.target = st.target.clone();
                        }
                        n.capture = st.capture.clone();
                        n.timeout = st.timeout.clone();
                        *st = n;
                    }
                }
            },
            window,
            cx,
        );
    }

    fn move_ui_step(&mut self, ix: usize, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_ui_steps(
            |s| {
                let to = if up {
                    ix.checked_sub(1)
                } else {
                    Some(ix + 1).filter(|t| *t < s.len())
                };
                if let Some(to) = to {
                    s.swap(ix, to);
                }
            },
            window,
            cx,
        );
    }

    fn remove_ui_step(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_ui_steps(
            |s| {
                if ix < s.len() {
                    s.remove(ix);
                }
            },
            window,
            cx,
        );
    }

    fn toggle_ui_flag(
        &mut self,
        ix: usize,
        clear_data: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_ui_steps(
            |s| {
                if let Some(st) = s.get_mut(ix) {
                    if clear_data {
                        st.clear_data = !st.clear_data;
                    } else {
                        st.optional = !st.optional;
                    }
                }
            },
            window,
            cx,
        );
    }

    /// 选中读取到的元素：填进这一步的目标
    fn pick_element(
        &mut self,
        ix: usize,
        locator: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(r) = self.ui_steps.get(ix) {
            let text = serde_json::to_string(&locator).unwrap_or_default();
            r.target.update(cx, |st, cx| st.set_value(text, window, cx));
            self.refresh_dirty(cx);
            cx.notify();
        }
    }

    /// 后台读取元素：Web 打开地址栏的页面（变量按当前环境替换），Android 读设备当前界面，Mac 桌面读应用窗口；与 `codebaby web / android / desktop snapshot` 同一实现。
    /// `ocr` = 同时识别屏幕上的文字（等价 `--ocr`），界面结构里没有文字的页面（微信小程序、自绘控件）靠它拿到可选用的文字定位
    pub(super) fn load_ui_snapshot(&mut self, ocr: bool, cx: &mut Context<Self>) {
        let root = self
            .path
            .as_deref()
            .and_then(codebaby_core::runner::discover::find_project_root);
        let env = if self.env.is_empty() {
            "dev".to_string()
        } else {
            self.env.clone()
        };
        let url = self.ui_target.read(cx).value().to_string();
        let kind = ui_kind(self.protocol);
        let window_title = self.ui_window.read(cx).value().trim().to_string();
        self.ui_snapshot_loading = true;
        let task = cx.background_spawn(async move {
            let snap = match kind {
                UiKind::Android => codebaby_core::protocols::android_snapshot(root.as_deref(), ocr),
                UiKind::Desktop => codebaby_core::protocols::desktop_snapshot(
                    root.as_deref(),
                    url.trim(),
                    Some(window_title.as_str()).filter(|w| !w.is_empty()),
                    ocr,
                ),
                UiKind::Web => {
                    codebaby_core::protocols::web_snapshot(root.as_deref(), &env, &url, false, ocr)
                }
                // 远程桌面没有界面结构：只能识别屏幕文字
                UiKind::Vnc => {
                    codebaby_core::protocols::vnc_snapshot(root.as_deref(), &env, url.trim(), true)
                }
            };
            snap.map(|s| s.elements).map_err(|e| format!("{e:#}"))
        });
        self._ui_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |e, cx| {
                e.ui_snapshot_loading = false;
                e.ui_snapshot = Some(res);
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 地址栏右侧：读取元素
    pub(super) fn render_snapshot_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let kind = ui_kind(self.protocol);
        let n = self
            .ui_snapshot
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map(|e| e.len());
        let label = if self.ui_snapshot_loading {
            "读取中…".to_string()
        } else {
            match n {
                Some(n) => format!("元素 {n}"),
                None => "读取元素".to_string(),
            }
        };
        let tip = match kind {
            UiKind::Android => "读取设备当前界面的元素与推荐定位，步骤里点「元素」即可选用（等价命令：codebaby android snapshot）",
            UiKind::Desktop => "读取这个应用（需已在运行）窗口里的元素与推荐定位，步骤里点「元素」即可选用（等价命令：codebaby desktop snapshot <应用>）",
            UiKind::Web => "打开这个页面，读取按钮 / 链接 / 输入框与推荐定位，步骤里点「元素」即可选用（等价命令：codebaby web snapshot <地址>）",
            UiKind::Vnc => "连上远端，截整屏并识别屏幕上的文字，给每一行一个 ocr 定位，步骤里点「元素」即可选用（等价命令：codebaby vnc snapshot <远端>）",
        };
        Button::new("ui-snapshot")
            .small()
            .outline()
            .icon(IconName::Search)
            .label(label)
            .tooltip(tip)
            .disabled(self.ui_snapshot_loading)
            .on_click(cx.listener(|this, _, _, cx| this.load_ui_snapshot(false, cx)))
            .into_any_element()
    }

    /// 读取元素旁边：连同屏幕上的文字一起识别（OCR）
    pub(super) fn render_ocr_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let cmd = match ui_kind(self.protocol) {
            UiKind::Android => "codebaby android snapshot --ocr",
            UiKind::Desktop => "codebaby desktop snapshot <应用> --ocr",
            UiKind::Web => "codebaby web snapshot <地址> --ocr",
            UiKind::Vnc => "codebaby vnc snapshot <远端>",
        };
        Button::new("ui-snapshot-ocr")
            .small()
            .outline()
            .icon(IconName::Eye)
            .label("识别文字")
            .tooltip(format!("读取元素，并识别屏幕上的文字（OCR），给每一行文字一个可直接用的 ocr 定位——界面结构里没有文字的页面（微信小程序、自绘控件）用它（等价命令：{cmd}）"))
            .disabled(self.ui_snapshot_loading)
            .on_click(cx.listener(|this, _, _, cx| this.load_ui_snapshot(true, cx)))
            .into_any_element()
    }

    pub(super) fn render_ui_parts(&self, cx: &mut Context<Self>) -> AnyElement {
        let kind = ui_kind(self.protocol);
        let android = kind == UiKind::Android;
        let desktop = kind == UiKind::Desktop;
        let theme = cx.theme();
        let (muted, success, warning) = (theme.muted_foreground, theme.success, theme.warning);
        let n = self.ui_steps.len();
        let tabs = TabBar::new("ui-parts")
            .underline()
            .small()
            .selected_index(if android || desktop { self.ui_tab } else { 0 })
            .child(Tab::new().label("步骤").when(n > 0, |t| {
                t.suffix(div().text_xs().text_color(success).child(format!("{n}")))
            }))
            .when(android || desktop, |t| t.child(Tab::new().label("应用")))
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.ui_tab = *ix;
                cx.notify();
            }));
        let body = if desktop && self.ui_tab == 1 {
            let hint = |t: &'static str| div().text_xs().text_color(muted).child(t);
            v_flex()
                .gap_3()
                .child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .child("窗口标题"),
                        )
                        .child(Input::new(&self.ui_window).small())
                        .child(hint(
                            "应用有多个窗口时，写标题里的一段文字；缺省取唯一可见的窗口",
                        )),
                )
                .child(
                    Switch::new("ui-restart")
                        .small()
                        .label("开始前先退出应用再重新启动（缺省接管已在运行的应用）")
                        .checked(self.ui_restart)
                        .on_change(cx.listener(|this, v: &bool, _, cx| {
                            this.ui_restart = *v;
                            this.refresh_dirty(cx);
                            cx.notify();
                        })),
                )
                .into_any_element()
        } else if android && self.ui_tab == 1 {
            let hint = |t: &'static str| div().text_xs().text_color(muted).child(t);
            v_flex()
                .gap_3()
                .child(v_flex().gap_1().child(div().text_xs().font_weight(FontWeight::MEDIUM).child("启动的 Activity")).child(Input::new(&self.ui_activity).small()).child(hint("缺省用应用的启动入口")))
                .child(v_flex().gap_1().child(div().text_xs().font_weight(FontWeight::MEDIUM).child("先安装 APK")).child(Input::new(&self.ui_apk).small()).child(hint("相对项目根或绝对路径；一次运行内只装一次")))
                .child(
                    Switch::new("ui-clear-data")
                        .small()
                        .label("启动前清除应用数据（相当于全新安装）")
                        .checked(self.ui_clear_data)
                        .on_change(cx.listener(|this, v: &bool, _, cx| {
                            this.ui_clear_data = *v;
                            this.refresh_dirty(cx);
                            cx.notify();
                        })),
                )
                .child(
                    Switch::new("ui-attach")
                        .small()
                        .label("接管当前界面（不启动、不关闭应用，从设备现在停着的页面开始；不能和上面三项同时用）")
                        .checked(self.ui_attach)
                        .on_change(cx.listener(|this, v: &bool, _, cx| {
                            this.ui_attach = *v;
                            this.refresh_dirty(cx);
                            cx.notify();
                        })),
                )
                .into_any_element()
        } else {
            self.render_ui_steps(cx)
        };
        let snapshot_error = match &self.ui_snapshot {
            Some(Err(e)) => Some(
                div()
                    .text_xs()
                    .text_color(warning)
                    .child(format!("读取元素失败：{e}")),
            ),
            _ => None,
        };
        v_flex()
            .gap_2()
            .child(tabs)
            .children(snapshot_error)
            .child(body)
            .into_any_element()
    }

    fn render_ui_steps(&self, cx: &mut Context<Self>) -> AnyElement {
        let kind = ui_kind(self.protocol);
        let android = kind == UiKind::Android;
        let theme = cx.theme();
        let (muted, border, radius, danger) = (
            theme.muted_foreground,
            theme.border,
            theme.radius,
            theme.danger,
        );
        let row_border = theme.table_row_border;
        let mono = theme.mono_font_family.clone();
        let view = cx.entity().downgrade();
        let n = self.ui_steps.len();
        let actions: Vec<UiAction> = kind.actions().to_vec();
        let elements: Vec<SnapElement> = self
            .ui_snapshot
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .cloned()
            .unwrap_or_default();
        let forms = self.current_ui_steps(cx);
        let rows = self.ui_steps.iter().zip(forms).enumerate().map(|(ix, (r, form))| {
            let current = r.action;
            let (v1, v2) = (view.clone(), view.clone());
            let acts = actions.clone();
            let els = elements.clone();
            // 人话复述这一步（写错时显示原因）
            let (summary, bad) = match form.to_value(ix + 1, kind).and_then(|v| serde_json::from_value::<codebaby_core::config::UiStep>(v).map_err(|e| e.to_string())) {
                Ok(step) => (codebaby_core::runner::ui::describe_ui_step(&step, kind), false),
                Err(e) => (e, true),
            };
            let line1 = h_flex()
                .gap_2()
                .child(div().w(px(22.)).text_xs().font_family(mono.clone()).text_color(muted).child(format!("{}", ix + 1)))
                .child(
                    Button::new(("ui-action", ix))
                        .small()
                        .outline()
                        .w(px(84.))
                        .label(if android && current == UiAction::Click { "点按" } else { current.label() })
                        .dropdown_menu(move |menu, _, _| {
                            let mut menu = menu;
                            for a in &acts {
                                let (v, a) = (v1.clone(), *a);
                                let label = if android && a == UiAction::Click { "点按" } else { a.label() };
                                menu = menu.item(PopupMenuItem::new(label).checked(a == current).on_click(move |_, window, cx| {
                                    let _ = v.update(cx, |e, cx| e.set_ui_action(ix, a, window, cx));
                                }));
                            }
                            menu
                        }),
                )
                .when(ui_targets_locator(current) || ui_has_text(current), |this| this.child(div().flex_1().min_w_0().child(Input::new(&r.target).small())))
                .when(!ui_targets_locator(current) && !ui_has_text(current), |this| this.child(div().flex_1()))
                .when(ui_targets_locator(current), |this| {
                    let tip = if els.is_empty() { "先点地址栏右侧「读取元素」".to_string() } else { format!("从读取到的 {} 个元素里选", els.len()) };
                    this.child(
                        Button::new(("ui-pick", ix)).small().ghost().label("元素").tooltip(tip).disabled(els.is_empty()).dropdown_menu(move |menu, _, _| {
                            let mut menu = menu.max_h(px(420.));
                            for e in &els {
                                let (v, loc) = (v2.clone(), e.locator.clone());
                                let name: String = e.name.chars().take(30).collect();
                                let state = if e.states.is_empty() { String::new() } else { format!("  [{}]", e.states.join(" ")) };
                                menu = menu.item(PopupMenuItem::new(format!("{}「{name}」{state}", e.kind)).on_click(move |_, window, cx| {
                                    let _ = v.update(cx, |ed, cx| ed.pick_element(ix, loc.clone(), window, cx));
                                }));
                            }
                            menu
                        }),
                    )
                })
                .when(matches!(current, UiAction::Fill | UiAction::Select), |this| this.child(div().w(px(160.)).child(Input::new(&r.value).small())))
                .when(current == UiAction::Launch && kind != UiKind::Desktop, |this| {
                    this.child(Button::new(("ui-clear", ix)).xsmall().ghost().label("清除数据").selected(r.clear_data).tooltip("启动前清除应用数据").on_click(cx.listener(move |this, _, window, cx| this.toggle_ui_flag(ix, true, window, cx))))
                })
                .when(ui_targets_locator(current) || current == UiAction::Notify, |this| {
                    this.child(
                        Button::new(("ui-optional", ix))
                            .xsmall()
                            .ghost()
                            .label("可选")
                            .selected(r.optional)
                            .tooltip(if current == UiAction::Notify { "通知发送失败（如 webhook 连不上）时跳过这一步而不失败" } else { "找不到目标时跳过这一步而不失败（如可能出现的弹窗）" })
                            .on_click(cx.listener(move |this, _, window, cx| this.toggle_ui_flag(ix, false, window, cx))),
                    )
                })
                .child(
                    h_flex()
                        .child(Button::new(("ui-up", ix)).xsmall().ghost().icon(IconName::ArrowUp).disabled(ix == 0).on_click(cx.listener(move |this, _, window, cx| this.move_ui_step(ix, true, window, cx))))
                        .child(Button::new(("ui-down", ix)).xsmall().ghost().icon(IconName::ArrowDown).disabled(ix + 1 == n).on_click(cx.listener(move |this, _, window, cx| this.move_ui_step(ix, false, window, cx))))
                        .child(Button::new(("ui-del", ix)).xsmall().ghost().icon(IconName::Close).on_click(cx.listener(move |this, _, window, cx| this.remove_ui_step(ix, window, cx)))),
                );
            let line2 = h_flex()
                .gap_2()
                .pl(px(30.))
                .child(div().flex_1().min_w_0().text_xs().text_color(if bad { danger } else { muted }).overflow_hidden().text_ellipsis().whitespace_nowrap().child(summary))
                .child(
                    div()
                        .id(("ui-capture", ix))
                        .w(px(220.))
                        .child(Input::new(&r.capture).xsmall())
                        .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("本步完成后取值存为变量：{\"orderNo\": {\"testId\": \"order-no\"}} / {\"page\": \"url\"}").build(window, cx)),
                )
                .when(current != UiAction::Wait, |this| this.child(div().w(px(70.)).child(Input::new(&r.timeout).xsmall())));
            v_flex().id(("ui-step", ix)).gap_1().py_1().border_b_1().border_color(row_border).child(line1).child(line2)
        });
        let add = |a: UiAction, cx: &mut Context<Self>| {
            let label = if android && a == UiAction::Click {
                "点按"
            } else {
                a.label()
            };
            Button::new(("ui-add", a as usize))
                .xsmall()
                .outline()
                .icon(IconName::Plus)
                .label(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.edit_ui_steps(|s| s.push(UiStepForm::new(a)), window, cx);
                }))
        };
        let quick: Vec<UiAction> = match kind {
            UiKind::Android => vec![
                UiAction::Click,
                UiAction::Fill,
                UiAction::Expect,
                UiAction::WaitFor,
                UiAction::Swipe,
                UiAction::Back,
                UiAction::Press,
                UiAction::Screenshot,
            ],
            UiKind::Desktop => vec![
                UiAction::Click,
                UiAction::Fill,
                UiAction::Expect,
                UiAction::WaitFor,
                UiAction::Select,
                UiAction::Type,
                UiAction::Press,
                UiAction::Screenshot,
            ],
            UiKind::Web => vec![
                UiAction::Click,
                UiAction::Fill,
                UiAction::Expect,
                UiAction::WaitFor,
                UiAction::Select,
                UiAction::Press,
                UiAction::Goto,
                UiAction::Screenshot,
            ],
            UiKind::Vnc => vec![
                UiAction::Click,
                UiAction::Fill,
                UiAction::Expect,
                UiAction::WaitFor,
                UiAction::Type,
                UiAction::Press,
                UiAction::Swipe,
                UiAction::Screenshot,
            ],
        };
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_xs().font_weight(FontWeight::MEDIUM).child("操作步骤"))
                    .child(div().text_xs().text_color(muted).child(match kind {
                        UiKind::Android => "启动应用后按顺序执行；每一步自动等待目标出现、自动截图留证；任一步失败即停止并保存现场",
                        UiKind::Desktop => "启动（或接管）应用后按顺序执行；每一步自动等待目标出现、可操作，自动截图留证；任一步失败即停止并保存现场",
                        UiKind::Web => "打开页面后按顺序执行；每一步自动等待目标出现、可点击，自动截图留证；任一步失败即停止并保存现场",
                        UiKind::Vnc => "连上远端后按顺序执行；按屏幕上看到的文字（ocr）定位，键鼠操作，每一步自动截图留证；任一步失败即停止并保存现场",
                    })),
            )
            .child(if self.ui_steps.is_empty() {
                div()
                    .h(px(72.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(radius)
                    .border_1()
                    .border_dashed()
                    .border_color(border)
                    .text_sm()
                    .text_color(muted)
                    .child(match kind {
                        UiKind::Web => "没有步骤：只验证页面能打开（留下打开后的截图）",
                        UiKind::Vnc => "没有步骤：只验证能连上远端（留下整屏截图）",
                        _ => "没有步骤：只验证应用能启动（留下启动后的截图）",
                    })
                    .into_any_element()
            } else {
                v_flex().children(rows).into_any_element()
            })
            .child(h_flex().gap_1().flex_wrap().children(quick.into_iter().map(|a| add(a, cx))).child({
                let more: Vec<UiAction> = actions.iter().copied().filter(|a| !matches!(a, UiAction::Click | UiAction::Fill | UiAction::Expect | UiAction::WaitFor | UiAction::Screenshot)).collect();
                let v = view.clone();
                Button::new("ui-add-more").xsmall().ghost().icon(IconName::ChevronDown).label("更多").dropdown_menu(move |menu, _, _| {
                    let mut menu = menu;
                    for a in &more {
                        let (v, a) = (v.clone(), *a);
                        menu = menu.item(PopupMenuItem::new(a.label()).on_click(move |_, window, cx| {
                            let _ = v.update(cx, |e, cx| e.edit_ui_steps(|s| s.push(UiStepForm::new(a)), window, cx));
                        }));
                    }
                    menu
                })
            }))
            .into_any_element()
    }
}
