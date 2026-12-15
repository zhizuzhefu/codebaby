//! Web 驱动：一个用例 = 一个独立的浏览器上下文里的一个标签页（Chrome DevTools 协议）。
//!
//! - 按角色 + 名称 / 表单标签定位走浏览器自己的无障碍树（和读屏软件看到的一致）；
//!   文字 / 占位文字 / testId / CSS 走页面内脚本
//! - 点击用真实的鼠标事件（先滚动到可见、等位置稳定、确认没有被遮挡），输入用真实的输入事件
//! - 一路记下控制台、网络请求与主文档的 HTTP 状态，失败时连同页面结构一起留作现场
pub use super::cdp::find_browser;
use super::cdp::{Browser, Event};
use super::ui::{
    Actionable, Artifact, Element, PageInfo, Rect, ScrollTick, SecretPos, Shot, UiDriver,
};
use crate::config::Locator;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

/// 单条命令的等待上限（页面卡死时不至于一直挂着）
const CALL: Duration = Duration::from_secs(30);
const GROUP: &str = "rb";
/// 录屏时登记的 secret 元素句柄所在的对象组：整个用例期间不释放（查找用的 GROUP 每次查找都会释放）
const SECRET_GROUP: &str = "rb-secret";

/// 录屏时登记的一个 secret 元素（D14 ①②）：按登记时拿到的元素对象重测，不靠文档级查询，
/// 所以 Shadow DOM 里的元素也测得到
#[derive(Debug, Clone)]
struct SecretHandle {
    /// 元素本身的远程对象（[`SECRET_GROUP`]）
    object: String,
    /// 元素所在标签页的 session 与 targetId
    session: String,
    target: String,
    /// 登记时主文档的 loaderId：句柄失效时据此确认文档已被替换
    loader: String,
    /// 要求按圆点显示（fill）；select 只跟踪位置
    dots: bool,
    /// 在 iframe 里：坐标无法换算到窗口，位置无法跟踪
    in_frame: bool,
}

struct PageTab {
    id: String,
    seq: u64,
    alive: bool,
    is_main: bool,
    session: Option<String>,
}

struct ExecCtx {
    id: i64,
    session: String,
}

struct RawFrame {
    id: String,
    parent_id: Option<String>,
    name: String,
    url: String,
}

struct LiveFrame {
    id: String,
    parent_id: Option<String>,
    name: String,
    url: String,
    title: String,
    element_id: String,
    /// iframe 元素在父视口里的左上角。主框架没有
    origin: Option<(f64, f64)>,
}

/// 浏览器窗口外框（屏幕点）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// 页面里读到的窗口与内容区尺寸（`window.screenX` 等）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContentMetrics {
    pub screen_x: f64,
    pub screen_y: f64,
    pub outer_w: f64,
    pub outer_h: f64,
    pub inner_w: f64,
    pub inner_h: f64,
}

/// 视口模拟参数：非录屏模式按项目视口、设备像素比 1 模拟（既有行为）；录屏模式不模拟（None）
fn metrics_override(viewport: (u32, u32), native: bool) -> Option<Value> {
    (!native).then(|| {
        json!({ "width": viewport.0, "height": viewport.1, "deviceScaleFactor": 1, "mobile": false })
    })
}

/// 截图像素 / CSS 像素：非录屏模式模拟了设备像素比 1；录屏模式为屏幕的设备像素比（读不到按 1）
/// `Page.captureScreenshot` 的参数：录屏与非录屏模式相同、逐字不变。录屏模式 MUST NOT 带 `clip` / `scale`
/// 等任何缩放参数——真机实验（Task 10 批次 4）证明带 `clip.scale` 截图会让有头窗口闪出一帧按 1 倍重绘的画面
fn screenshot_params() -> Value {
    json!({ "format": "png" })
}

fn shot_scale(native: bool, dpr: Option<f64>) -> f64 {
    match dpr {
        Some(d) if native && d > 0.0 => d,
        _ => 1.0,
    }
}

/// 内容区左上角在屏幕上的位置：左右边框相等，其余的高度差都在顶部（标签栏 / 地址栏）
pub fn content_origin(m: &ContentMetrics) -> (f64, f64) {
    let border = (m.outer_w - m.inner_w) / 2.0;
    (
        m.screen_x + border,
        m.screen_y + m.outer_h - m.inner_h - border,
    )
}

/// `Browser.setWindowBounds` 的 bounds 参数（恢复为 normal 状态并给出位置与尺寸）
pub(super) fn window_rect(origin: (i32, i32), w: f64, h: f64) -> Value {
    json!({ "windowState": "normal", "left": origin.0, "top": origin.1, "width": w.round() as i64, "height": h.round() as i64 })
}

/// `fit_window` 的结果
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFit {
    /// 读回的窗口外框
    pub window: WindowBounds,
    pub content_origin: (f64, f64),
    /// 页面内容区（视口）的宽高：清除模拟后实测的 innerWidth / innerHeight（CSS px = 屏幕点）。
    /// 录屏只裁这一块，不含标签栏和地址栏
    pub content_size: (f64, f64),
    /// 读回的窗口小于目标（被屏幕限制）
    pub clamped: bool,
}

pub struct WebPage<'b> {
    b: &'b mut Browser,
    context: String,
    session: String,
    main_session: String,
    main_target: String,
    target: String,
    tabs: Vec<PageTab>,
    next_seq: u64,
    contexts: HashMap<String, ExecCtx>,
    /// 跨进程 iframe：在当前标签 session 上建的隔离世界（默认上下文不在这个 session 时）
    isolated: HashMap<String, i64>,
    /// 这一步要匹配的 iframe。None = 主文档
    step_frame: Option<String>,
    frame_wait: Option<String>,
    active_frame: Option<String>,
    frame_ctx: Option<i64>,
    frame_origins: Vec<(f64, f64)>,
    frame: String,
    pub viewport: (u32, u32),
    /// 录屏模式：不做视口 / 设备像素比模拟，窗口真实内容区即视口（见 [`WebPage::use_native_metrics`]）
    native_metrics: bool,
    /// 设备像素比（录屏模式下截图的 `Shot.scale`；第一次截图时读取）
    dpr: Option<f64>,
    /// 录屏模式下登记的 secret 元素（D14 ①②）：下标即标记号，由本页分配，fill / select 共用
    secrets: Vec<SecretHandle>,
    /// 打开页面的超时（项目 timeoutMs）
    nav_timeout: Duration,
    /// 最近一次查找结果（数组对象），元素 handle 是其中的下标
    found: Option<String>,
    /// 主文档正在加载
    loading: bool,
    /// 动作触发了跳转请求、还没开始加载
    nav_pending: bool,
    /// 主文档：HTTP 状态 / 响应头 / 地址
    pub doc_status: u16,
    pub doc_headers: Vec<(String, String)>,
    console: Vec<String>,
    network: Vec<String>,
    requests: std::collections::HashMap<String, String>,
    notes: Vec<String>,
    started: Instant,
    /// 为沿用登录态注入网页存储的脚本：第一次打开页面后撤掉，之后页面自己怎么改存储都不再干预
    storage_script: Option<String>,
}

impl<'b> WebPage<'b> {
    pub fn open(b: &'b mut Browser, viewport: (u32, u32), nav_timeout: Duration) -> Result<Self> {
        let ctx = b.cdp.call(
            None,
            "Target.createBrowserContext",
            json!({ "disposeOnDetach": true }),
            CALL,
        )?;
        let context = str_of(&ctx, "browserContextId")?;
        let t = b.cdp.call(
            None,
            "Target.createTarget",
            json!({ "url": "about:blank", "browserContextId": context }),
            CALL,
        )?;
        let target = str_of(&t, "targetId")?;
        let a = b.cdp.call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
            CALL,
        )?;
        let session = str_of(&a, "sessionId")?;
        let mut page = WebPage {
            b,
            context,
            session: session.clone(),
            main_session: session.clone(),
            main_target: target.clone(),
            target: target.clone(),
            tabs: vec![PageTab {
                id: target.clone(),
                seq: 0,
                alive: true,
                is_main: true,
                session: Some(session.clone()),
            }],
            next_seq: 1,
            contexts: HashMap::new(),
            isolated: HashMap::new(),
            step_frame: None,
            frame_wait: None,
            active_frame: None,
            frame_ctx: None,
            frame_origins: vec![],
            frame: String::new(),
            viewport,
            native_metrics: false,
            dpr: None,
            secrets: vec![],
            nav_timeout,
            found: None,
            loading: false,
            nav_pending: false,
            doc_status: 0,
            doc_headers: vec![],
            console: vec![],
            network: vec![],
            requests: Default::default(),
            notes: vec![],
            started: Instant::now(),
            storage_script: None,
        };
        for m in [
            "Page.enable",
            "Runtime.enable",
            "Network.enable",
            "Log.enable",
            "DOM.enable",
            "Accessibility.enable",
        ] {
            page.call(m, json!({}))?;
        }
        let tree = page.call("Page.getFrameTree", json!({}))?;
        page.frame = tree["frameTree"]["frame"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        page.apply_viewport()?;
        page.b.cdp.call(
            None,
            "Target.setDiscoverTargets",
            json!({ "discover": true }),
            CALL,
        )?;
        page.process();
        Ok(page)
    }

    pub fn context_id(&self) -> &str {
        &self.context
    }

    fn window_id(&mut self) -> Result<i64> {
        let t = self.main_target.clone();
        let r = self.b.cdp.call(
            None,
            "Browser.getWindowForTarget",
            json!({ "targetId": t }),
            CALL,
        )?;
        r["windowId"]
            .as_i64()
            .ok_or_else(|| anyhow!("Browser.getWindowForTarget 没有返回 windowId"))
    }

    fn set_window(&mut self, id: i64, bounds: Value) -> Result<()> {
        self.b.cdp.call(
            None,
            "Browser.setWindowBounds",
            json!({ "windowId": id, "bounds": bounds }),
            CALL,
        )?;
        Ok(())
    }

    fn read_window(&mut self, id: i64) -> Result<WindowBounds> {
        let r = self.b.cdp.call(
            None,
            "Browser.getWindowBounds",
            json!({ "windowId": id }),
            CALL,
        )?;
        let b = &r["bounds"];
        let n = |k: &str| b[k].as_i64().unwrap_or(0);
        Ok(WindowBounds {
            left: n("left") as i32,
            top: n("top") as i32,
            width: n("width").max(0) as u32,
            height: n("height").max(0) as u32,
        })
    }

    fn read_metrics(&mut self) -> Result<ContentMetrics> {
        // 先等渲染进程跑完两帧（上限 300 ms）：刚清除 / 改过模拟或窗口尺寸时直接读会读到旧值
        let v = self.eval(
            "new Promise(res => { const t = setTimeout(done, 300); function done() { clearTimeout(t); res({sx: window.screenX, sy: window.screenY, ow: window.outerWidth, oh: window.outerHeight, iw: window.innerWidth, ih: window.innerHeight}); } requestAnimationFrame(() => requestAnimationFrame(done)); })",
        )?;
        let f = |k: &str| v[k].as_f64().unwrap_or(0.0);
        Ok(ContentMetrics {
            screen_x: f("sx"),
            screen_y: f("sy"),
            outer_w: f("ow"),
            outer_h: f("oh"),
            inner_w: f("iw"),
            inner_h: f("ih"),
        })
    }

    /// 窗口尺寸生效是异步的：轮询（≤ 1 s）直到 `done`，或读数连续不再变化
    fn settle(&mut self, done: impl Fn(&ContentMetrics) -> bool) -> Result<ContentMetrics> {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut last: Option<ContentMetrics> = None;
        let mut same = 0;
        loop {
            let m = self.read_metrics()?;
            if done(&m) || Instant::now() >= deadline {
                return Ok(m);
            }
            same = if last == Some(m) { same + 1 } else { 0 };
            if same >= 5 {
                return Ok(m);
            }
            last = Some(m);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// 套上项目视口模拟（与 `open` 一致）；录屏模式下不模拟（见 [`metrics_override`]）
    fn apply_viewport(&mut self) -> Result<()> {
        if let Some(params) = metrics_override(self.viewport, self.native_metrics) {
            self.call("Emulation.setDeviceMetricsOverride", params)?;
        }
        Ok(())
    }

    /// 录屏模式：清除视口模拟，此后本页（含之后打开的标签页）都不再模拟视口与设备像素比，
    /// 页面按窗口真实内容区与屏幕的设备像素比渲染，截图的 `Shot.scale` 为设备像素比。
    ///
    /// 原因（真机实验，Retina 屏）：`deviceScaleFactor: 1` 的模拟下，`Page.captureScreenshot` 会让有头窗口
    /// 显示一帧按 1 倍渲染的画面（整页缩到左上一半），录进视频后输入框跑出打码框；不模拟设备像素比时不再出现。
    /// 先置标志再清除：清除失败也不会在之后重新套上模拟
    pub fn use_native_metrics(&mut self) -> Result<()> {
        self.native_metrics = true;
        self.call("Emulation.clearDeviceMetricsOverride", json!({}))?;
        Ok(())
    }

    /// 撤销 [`Self::use_native_metrics`]：恢复项目视口模拟（录屏没能开始、本次运行不再录时用）。
    /// 已登记 secret 元素时不撤销（录屏模式已经开始生效）
    pub fn use_emulated_metrics(&mut self) -> Result<()> {
        if !self.native_metrics || !self.secrets.is_empty() {
            return Ok(());
        }
        self.native_metrics = false;
        self.dpr = None;
        self.apply_viewport()
    }

    /// 主文档当前的 loaderId（跨文档跳转后会变）：判断登记的 secret 元素所在文档是否已被替换
    fn loader_id(&mut self, session: &str) -> Result<String> {
        let t = self
            .b
            .cdp
            .call(Some(session), "Page.getFrameTree", json!({}), CALL)?;
        str_of(&t["frameTree"]["frame"], "loaderId")
    }

    /// 在登记的 secret 元素本身上执行函数（this = 元素）
    fn on_secret(&mut self, h: &SecretHandle, func: &str, args: Vec<Value>) -> Result<Value> {
        let args: Vec<Value> = args.into_iter().map(|v| json!({ "value": v })).collect();
        let r = self.b.cdp.call(
            Some(&h.session),
            "Runtime.callFunctionOn",
            json!({ "objectId": h.object, "functionDeclaration": func, "arguments": args, "returnByValue": true }),
            CALL,
        )?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("页面脚本出错：{}", exception_text(e));
        }
        Ok(r["result"].get("value").cloned().unwrap_or(Value::Null))
    }

    /// 登记元素的句柄失效时：它所在的标签页已关闭、或主文档已换成另一个文档（跨文档跳转）——
    /// 能确认这一点才算「不会再被绘制」，否则是测量失败
    fn secret_document_gone(&mut self, h: &SecretHandle) -> bool {
        if !self.tabs.iter().any(|t| t.id == h.target && t.alive) {
            return true;
        }
        let session = h.session.clone();
        matches!(self.loader_id(&session), Ok(l) if l != h.loader)
    }

    /// D14 ②：重测一个登记的 secret 元素。节点已移出文档、或句柄失效时，只有确认文档已被替换（跳转）
    /// 或标签页已关闭才是 [`SecretPos::Gone`]；句柄失效且确认不了时重试一次再报错
    fn measure_secret(&mut self, i: usize) -> Result<SecretPos> {
        let h = self.secrets[i].clone();
        if h.in_frame {
            bail!("iframe 里的敏感输入框无法换算到窗口坐标，位置无法跟踪");
        }
        let mut last = None;
        for attempt in 0..2 {
            if attempt > 0 {
                // 页面跳转的瞬间执行上下文可能短暂不可用：处理完事件、等一下再测一次
                let _ = self.b.cdp.pump(Duration::from_millis(100));
                self.process();
            }
            match self.on_secret(&h, SECRET_MEASURE_JS, vec![json!(h.dots)]) {
                Ok(v) => {
                    if v["gone"].as_bool() == Some(true) {
                        // 审查复审 N2：同一文档里节点被移出，多半是页面重建了输入框，新节点没有圆点保护 → 失败；
                        // 只有确认跳转了（文档已替换）或标签页已关闭才算离开
                        if self.secret_document_gone(&h) {
                            return Ok(SecretPos::Gone);
                        }
                        bail!("敏感输入框被页面移出了文档（可能重建了输入框，新节点没有圆点保护）");
                    }
                    if v["disc"].as_bool() != Some(true) {
                        bail!("页面去掉了敏感输入框的圆点显示");
                    }
                    let n = |k: &str| {
                        v[k].as_f64()
                            .ok_or_else(|| anyhow!("重测敏感输入框：页面返回的矩形无效"))
                    };
                    return Ok(SecretPos::At(Rect {
                        x: n("x")?,
                        y: n("y")?,
                        w: n("w")?,
                        h: n("h")?,
                    }));
                }
                Err(e) => {
                    if self.secret_document_gone(&h) {
                        return Ok(SecretPos::Gone);
                    }
                    last = Some(e);
                }
            }
        }
        Err(last
            .unwrap_or_else(|| anyhow!("未知错误"))
            .context("重测敏感输入框"))
    }

    /// 把窗口放到 `origin`，内容区（清除视口模拟后的 `innerWidth/innerHeight`）等于 `viewport`。
    /// 无论成败，返回前都会恢复项目视口模拟，不留「已清除」的脏状态；录屏模式（[`Self::use_native_metrics`]）下不恢复，
    /// 成功时 `viewport` 改为实测的内容区尺寸。
    pub fn fit_window(&mut self, viewport: (u32, u32), origin: (i32, i32)) -> Result<WindowFit> {
        let id = self.window_id()?;
        self.set_window(
            id,
            window_rect(origin, viewport.0 as f64, viewport.1 as f64 + 100.0),
        )?;
        // 先按近似边框设尺寸，清除模拟后才能量到真实的浏览器边框
        self.call("Emulation.clearDeviceMetricsOverride", json!({}))?;
        let fitted = self.fit_cleared(id, viewport, origin);
        let restored = self.apply_viewport();
        let (m, ow, oh) = fitted?;
        restored?;
        if self.native_metrics {
            self.viewport = (m.inner_w.round() as u32, m.inner_h.round() as u32);
        }
        let window = self.read_window(id)?;
        let clamped = (window.width as f64) < ow.round() || (window.height as f64) < oh.round();
        Ok(WindowFit {
            window,
            content_origin: content_origin(&m),
            content_size: (m.inner_w, m.inner_h),
            clamped,
        })
    }

    /// `fit_window` 里清除模拟之后的部分：量边框、按实测重设窗口、等 inner 到位
    fn fit_cleared(
        &mut self,
        id: i64,
        viewport: (u32, u32),
        origin: (i32, i32),
    ) -> Result<(ContentMetrics, f64, f64)> {
        let (vw, vh) = (viewport.0 as f64, viewport.1 as f64);
        let rw = |w: f64, h: f64| (w.round(), h.round());
        let mut want = rw(vw, vh + 100.0);
        let mut m = self.settle(|m| (m.outer_w, m.outer_h) == want)?;
        let mut ow = m.outer_w - m.inner_w + vw;
        let mut oh = m.outer_h - m.inner_h + vh;
        self.set_window(id, window_rect(origin, ow, oh))?;
        want = rw(ow, oh);
        m =
            self.settle(|m| (m.outer_w, m.outer_h) == want && (m.inner_w, m.inner_h) == (vw, vh))?;
        if (m.inner_w, m.inner_h) != (vw, vh) {
            // 实测边框与估计不同：按这次的量再设一次
            ow = m.outer_w - m.inner_w + vw;
            oh = m.outer_h - m.inner_h + vh;
            self.set_window(id, window_rect(origin, ow, oh))?;
            want = rw(ow, oh);
            m = self
                .settle(|m| (m.outer_w, m.outer_h) == want && (m.inner_w, m.inner_h) == (vw, vh))?;
        }
        Ok((m, ow, oh))
    }

    /// 把页面所在窗口带到前台
    pub fn bring_to_front(&mut self) -> Result<()> {
        self.call("Page.bringToFront", json!({}))?;
        Ok(())
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let s = self.session.clone();
        self.b.cdp.call(Some(&s), method, params, CALL)
    }

    /// 新标签页：和 open 一样打开协议并套上视口。鼠标事件仍发到这个标签的顶层 session
    fn enable_current(&mut self) -> Result<()> {
        for m in [
            "Page.enable",
            "Runtime.enable",
            "Network.enable",
            "Log.enable",
            "DOM.enable",
            "Accessibility.enable",
        ] {
            self.call(m, json!({}))?;
        }
        self.apply_viewport()
    }

    fn sync_root_frame(&mut self) -> Result<()> {
        let tree = self.call("Page.getFrameTree", json!({}))?;
        self.frame = tree["frameTree"]["frame"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        Ok(())
    }

    fn use_session(&mut self, id: &str, session: &str, enable: bool) -> Result<()> {
        let switched = self.session != session;
        self.session = session.to_string();
        self.target = id.to_string();
        if switched {
            self.loading = false;
            self.nav_pending = false;
            self.isolated.clear();
        }
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            t.session = Some(session.to_string());
        }
        if enable {
            self.enable_current()?;
        }
        self.sync_root_frame()
    }

    fn attach_target(&mut self, id: &str) -> Result<()> {
        if let Some(session) = self
            .tabs
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.session.clone())
        {
            return self.use_session(id, &session, false);
        }
        let a = self.b.cdp.call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": id, "flatten": true }),
            CALL,
        )?;
        let session = str_of(&a, "sessionId")?;
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            t.session = Some(session.clone());
        } else {
            let seq = self.next_seq;
            self.next_seq += 1;
            self.tabs.push(PageTab {
                id: id.to_string(),
                seq,
                alive: true,
                is_main: false,
                session: Some(session.clone()),
            });
        }
        self.use_session(id, &session, true)
    }

    fn tab_cands(&self) -> Vec<TabCand> {
        self.tabs
            .iter()
            .map(|t| TabCand {
                id: t.id.clone(),
                seq: t.seq,
                alive: t.alive,
                is_main: t.is_main,
            })
            .collect()
    }

    fn follow_tab(&mut self, which: &str, timeout: Duration) -> Result<String> {
        match which {
            "main" => {
                if self.target == self.main_target {
                    return Ok("仍在原标签页".into());
                }
                let session = self.main_session.clone();
                let id = self.main_target.clone();
                self.use_session(&id, &session, false)?;
                Ok("回到原标签页".into())
            }
            "new" => {
                let deadline = Instant::now() + timeout;
                loop {
                    self.process();
                    match select_new_tab(&self.tab_cands(), &self.target) {
                        TabChoice::Switch(id) => {
                            self.attach_target(&id)?;
                            return Ok("切到新标签页".into());
                        }
                        TabChoice::Wait | TabChoice::AlreadyLatest => {
                            if Instant::now() >= deadline {
                                bail!("没有新标签页");
                            }
                            self.b.cdp.pump(Duration::from_millis(50))?;
                        }
                    }
                }
            }
            other => bail!("tab 只接受 new / main，不认识 {other}"),
        }
    }

    fn bind_frame_query(&mut self, frame: Option<&str>) {
        self.step_frame = frame.map(str::to_string).filter(|s| !s.trim().is_empty());
        self.frame_wait = None;
        self.active_frame = None;
        self.frame_ctx = None;
        self.frame_origins.clear();
    }

    fn eval_params(&self, mut params: Value) -> Value {
        if let Some(id) = self.frame_ctx {
            if let Some(o) = params.as_object_mut() {
                o.insert("executionContextId".into(), json!(id));
            }
        }
        params
    }

    fn ax_params(&self) -> Value {
        ax_query(self.active_frame.as_deref())
    }

    fn offset_point(&self, x: f64, y: f64) -> (f64, f64) {
        viewport_point(&self.frame_origins, (x, y))
    }

    /// 默认上下文在当前标签 session 上就用它；否则在这个 session 里为该 frame 建隔离世界
    fn ensure_frame_ctx(&mut self, frame_id: &str) -> Result<Option<i64>> {
        if let Some(ctx) = self.contexts.get(frame_id) {
            if ctx.session == self.session {
                return Ok(Some(ctx.id));
            }
        }
        if let Some(id) = self.isolated.get(frame_id).copied() {
            return Ok(Some(id));
        }
        match self.call(
            "Page.createIsolatedWorld",
            json!({ "frameId": frame_id, "worldName": "codebaby" }),
        ) {
            Ok(v) => {
                let Some(id) = v["executionContextId"].as_i64() else {
                    return Ok(None);
                };
                self.isolated.insert(frame_id.to_string(), id);
                Ok(Some(id))
            }
            Err(_) => Ok(None),
        }
    }

    fn frame_title(&mut self, frame_id: &str) -> String {
        let Ok(Some(ctx)) = self.ensure_frame_ctx(frame_id) else {
            return String::new();
        };
        self.call(
            "Runtime.evaluate",
            json!({
                "expression": "document.title",
                "returnByValue": true,
                "executionContextId": ctx,
            }),
        )
        .ok()
        .and_then(|r| r["result"]["value"].as_str().map(str::to_string))
        .unwrap_or_default()
    }

    fn iframe_box(&mut self, frame_id: &str) -> Result<(String, Option<(f64, f64)>)> {
        let owner = self.call("DOM.getFrameOwner", json!({ "frameId": frame_id }))?;
        let backend = owner["backendNodeId"].as_i64().context("iframe 没有节点")?;
        let node = self.call(
            "DOM.resolveNode",
            json!({ "backendNodeId": backend, "objectGroup": "rb-frame" }),
        )?;
        let oid = node["object"]["objectId"]
            .as_str()
            .context("iframe 对不上页面元素")?
            .to_string();
        let r = self.call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": oid,
                "functionDeclaration": "function(){ const r = this.getBoundingClientRect(); return { id: this.id || '', x: r.x, y: r.y }; }",
                "returnByValue": true,
            }),
        )?;
        let v = &r["result"]["value"];
        Ok((
            v["id"].as_str().unwrap_or("").to_string(),
            Some((
                v["x"].as_f64().unwrap_or(0.0),
                v["y"].as_f64().unwrap_or(0.0),
            )),
        ))
    }

    fn collect_frames(&mut self) -> Result<Vec<LiveFrame>> {
        self.process();
        let tree = self.call("Page.getFrameTree", json!({}))?;
        let mut raw = vec![];
        flatten_frame_tree(&tree["frameTree"], &mut raw);
        let mut out = vec![];
        for f in raw {
            let (element_id, origin) = if f.parent_id.is_some() {
                self.iframe_box(&f.id)
                    .unwrap_or_else(|_| (String::new(), None))
            } else {
                (String::new(), None)
            };
            let title = if f.parent_id.is_some() {
                self.frame_title(&f.id)
            } else {
                String::new()
            };
            out.push(LiveFrame {
                id: f.id,
                parent_id: f.parent_id,
                name: f.name,
                url: f.url,
                title,
                element_id,
                origin,
            });
        }
        let _ = self.call(
            "Runtime.releaseObjectGroup",
            json!({ "objectGroup": "rb-frame" }),
        );
        Ok(out)
    }

    fn resolve_step_frame(&mut self) -> Result<()> {
        self.frame_wait = None;
        self.active_frame = None;
        self.frame_ctx = None;
        self.frame_origins.clear();
        let Some(query) = self.step_frame.clone() else {
            return Ok(());
        };
        let frames = self.collect_frames()?;
        let cands: Vec<FrameCand> = frames
            .iter()
            .map(|f| FrameCand {
                id: f.id.clone(),
                parent_id: f.parent_id.clone(),
                name: f.name.clone(),
                url: f.url.clone(),
                title: f.title.clone(),
                element_id: f.element_id.clone(),
            })
            .collect();
        match match_frames(&cands, &query)? {
            None => {
                self.frame_wait = Some(format!("没有找到 iframe「{query}」"));
                Ok(())
            }
            Some(id) => {
                let Some(ctx) = self.ensure_frame_ctx(&id)? else {
                    self.frame_wait = Some(format!("没有找到 iframe「{query}」"));
                    return Ok(());
                };
                match origins_of(&frames, &id) {
                    Ok(origins) => {
                        self.frame_origins = origins;
                        self.active_frame = Some(id);
                        self.frame_ctx = Some(ctx);
                        Ok(())
                    }
                    Err(_) => {
                        self.frame_wait = Some(format!("没有找到 iframe「{query}」"));
                        Ok(())
                    }
                }
            }
        }
    }

    /// 处理已到达的事件：主文档状态、加载进度、控制台、网络、对话框
    fn process(&mut self) {
        for ev in self.b.cdp.take_events() {
            // 目标发现在浏览器级（没有 session），不能因为不是当前标签就丢掉
            if ev.session.is_none() && ev.method.starts_with("Target.") {
                self.on_target(&ev);
                continue;
            }
            if ev.method == "Runtime.executionContextCreated"
                || ev.method == "Runtime.executionContextDestroyed"
            {
                self.note_context(&ev);
            }
            if ev.session.as_deref() != Some(self.session.as_str()) {
                continue;
            }
            self.on_event(ev);
        }
    }

    fn on_target(&mut self, ev: &Event) {
        let info = &ev.params["targetInfo"];
        let text = |v: &Value| v.as_str().unwrap_or("").to_string();
        match ev.method.as_str() {
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                if info["type"].as_str() != Some("page") {
                    return;
                }
                if info["browserContextId"].as_str() != Some(self.context.as_str()) {
                    return;
                }
                let id = text(&info["targetId"]);
                if id.is_empty() {
                    return;
                }
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                    t.alive = true;
                    return;
                }
                let seq = self.next_seq;
                self.next_seq += 1;
                self.tabs.push(PageTab {
                    is_main: id == self.main_target,
                    id,
                    seq,
                    alive: true,
                    session: None,
                });
            }
            "Target.targetDestroyed" => {
                let id = text(&ev.params["targetId"]);
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                    t.alive = false;
                }
            }
            _ => {}
        }
    }

    fn note_context(&mut self, ev: &Event) {
        match ev.method.as_str() {
            "Runtime.executionContextCreated" => {
                let ctx = &ev.params["context"];
                let aux = &ctx["auxData"];
                if aux["isDefault"].as_bool() != Some(true) {
                    return;
                }
                let (Some(id), Some(frame)) = (ctx["id"].as_i64(), aux["frameId"].as_str()) else {
                    return;
                };
                let session = ev.session.clone().unwrap_or_else(|| self.session.clone());
                self.contexts
                    .insert(frame.to_string(), ExecCtx { id, session });
            }
            "Runtime.executionContextDestroyed" => {
                if let Some(id) = ev.params["executionContextId"].as_i64() {
                    self.contexts.retain(|_, c| c.id != id);
                    self.isolated.retain(|_, c| *c != id);
                }
            }
            _ => {}
        }
    }

    fn on_event(&mut self, ev: Event) {
        let p = &ev.params;
        let t = self.started.elapsed().as_millis();
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        match ev.method.as_str() {
            "Page.frameStartedLoading" if s(&p["frameId"]) == self.frame => {
                self.loading = true;
                self.nav_pending = false;
            }
            "Page.frameRequestedNavigation" if s(&p["frameId"]) == self.frame => {
                self.nav_pending = true
            }
            "Page.frameStoppedLoading" if s(&p["frameId"]) == self.frame => self.loading = false,
            "Page.loadEventFired" => self.loading = false,
            "Page.frameNavigated" if p["frame"].get("parentId").is_none() => {
                self.frame = s(&p["frame"]["id"]);
            }
            "Page.javascriptDialogOpening" => {
                self.notes.push(format!(
                    "自动确认了{}「{}」",
                    dialog_label(&s(&p["type"])),
                    s(&p["message"])
                ));
            }
            "Page.windowOpen" => self.notes.push(format!(
                "页面打开了新窗口 {}（仍在原标签页继续）",
                s(&p["url"])
            )),
            "Network.requestWillBeSent" => {
                let id = s(&p["requestId"]);
                let line = format!("{} {}", s(&p["request"]["method"]), s(&p["request"]["url"]));
                self.requests.insert(id, line.clone());
                self.push_net(format!("{t:>6}ms → {line}"));
            }
            "Network.responseReceived" => {
                let r = &p["response"];
                let status = r["status"].as_u64().unwrap_or(0) as u16;
                if s(&p["type"]) == "Document" && s(&p["frameId"]) == self.frame {
                    self.doc_status = status;
                    self.doc_headers = r["headers"]
                        .as_object()
                        .map(|m| {
                            m.iter()
                                .map(|(k, v)| {
                                    (k.clone(), v.as_str().unwrap_or_default().to_string())
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                }
                self.push_net(format!("{t:>6}ms ← {status} {}", s(&r["url"])));
            }
            "Network.loadingFailed" => {
                let line = self
                    .requests
                    .get(&s(&p["requestId"]))
                    .cloned()
                    .unwrap_or_default();
                if p["canceled"].as_bool() != Some(true) {
                    self.push_net(format!("{t:>6}ms ✘ {line} {}", s(&p["errorText"])));
                }
            }
            "Runtime.consoleAPICalled" => {
                let args: Vec<String> = p["args"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|x| {
                                x.get("value")
                                    .map(|v| {
                                        v.as_str()
                                            .map(String::from)
                                            .unwrap_or_else(|| v.to_string())
                                    })
                                    .unwrap_or_else(|| s(&x["description"]))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.push_console(format!("{t:>6}ms [{}] {}", s(&p["type"]), args.join(" ")));
            }
            "Runtime.exceptionThrown" => {
                let d = &p["exceptionDetails"];
                let text = d["exception"]["description"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| s(&d["text"]));
                self.push_console(format!("{t:>6}ms [未捕获异常] {text}"));
            }
            "Log.entryAdded" => {
                let e = &p["entry"];
                self.push_console(format!(
                    "{t:>6}ms [{}] {} {}",
                    s(&e["level"]),
                    s(&e["text"]),
                    s(&e["url"])
                ));
            }
            "Inspector.targetCrashed" => self.notes.push("页面崩溃了".into()),
            _ => {}
        }
    }

    fn push_net(&mut self, line: String) {
        if self.network.len() < 2000 {
            self.network.push(line);
        }
    }

    fn push_console(&mut self, line: String) {
        if self.console.len() < 2000 {
            self.console.push(line);
        }
    }

    /// 在当前 frame 的执行上下文里取值（主文档不传 executionContextId）
    fn eval_in_frame(&mut self, expr: &str) -> Result<Value> {
        let r = self.call(
            "Runtime.evaluate",
            self.eval_params(json!({
                "expression": expr,
                "returnByValue": true,
                "awaitPromise": true,
            })),
        )?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("{}", exception_text(e));
        }
        Ok(r["result"].get("value").cloned().unwrap_or(Value::Null))
    }

    /// 页面里执行表达式，返回值（JSON）
    fn eval(&mut self, expr: &str) -> Result<Value> {
        let r = self.call(
            "Runtime.evaluate",
            json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
        )?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("页面脚本出错：{}", exception_text(e));
        }
        Ok(r["result"].get("value").cloned().unwrap_or(Value::Null))
    }

    /// 在最近一次找到的元素数组上调用函数（this = 数组，第一个参数 = 下标）
    fn on_found(&mut self, func: &str, args: Vec<Value>, await_promise: bool) -> Result<Value> {
        let arr = self
            .found
            .clone()
            .ok_or_else(|| anyhow!("元素已失效，需要重新查找"))?;
        let args: Vec<Value> = args.into_iter().map(|v| json!({ "value": v })).collect();
        let r = self.call(
            "Runtime.callFunctionOn",
            json!({ "objectId": arr, "functionDeclaration": func, "arguments": args, "returnByValue": true, "awaitPromise": await_promise }),
        )?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("页面脚本出错：{}", exception_text(e));
        }
        Ok(r["result"].get("value").cloned().unwrap_or(Value::Null))
    }

    /// 等主文档加载完成
    fn wait_loaded(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            self.process();
            if !self.loading {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("页面 {} 秒内没有加载完成", timeout.as_secs());
            }
            self.b.cdp.pump(Duration::from_millis(50))?;
        }
    }

    /// 动作开始前：清掉上一次的跳转状态
    fn begin_action(&mut self) {
        self.process();
        self.nav_pending = false;
    }

    fn mouse(&mut self, kind: &str, x: f64, y: f64, button: &str, clicks: u32) -> Result<()> {
        let buttons = if kind == "mousePressed" { 1 } else { 0 };
        self.call(
            "Input.dispatchMouseEvent",
            json!({ "type": kind, "x": x, "y": y, "button": button, "buttons": buttons, "clickCount": clicks }),
        )?;
        Ok(())
    }

    fn point_of(&self, el: &Element) -> (f64, f64) {
        let (x, y) = el.rect.center();
        (
            x.clamp(1.0, self.viewport.0 as f64 - 1.0),
            y.clamp(1.0, self.viewport.1 as f64 - 1.0),
        )
    }

    /// 浏览器上下文里的 Cookie（运行结束后带回会话：后面的 HTTP 用例能用浏览器里登录得到的 Cookie）
    pub fn cookies(&mut self) -> Vec<crate::cookies::Cookie> {
        let ctx = self.context.clone();
        let Ok(r) = self.b.cdp.call(
            None,
            "Storage.getCookies",
            json!({ "browserContextId": ctx }),
            CALL,
        ) else {
            return vec![];
        };
        r["cookies"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|c| {
                        let domain = c["domain"].as_str().unwrap_or_default();
                        let expires = c["expires"]
                            .as_f64()
                            .filter(|e| *e > 0.0)
                            .map(|e| (e * 1000.0) as u64);
                        crate::cookies::Cookie {
                            name: c["name"].as_str().unwrap_or_default().into(),
                            value: c["value"].as_str().unwrap_or_default().into(),
                            domain: domain.trim_start_matches('.').to_lowercase(),
                            host_only: !domain.starts_with('.'),
                            path: c["path"].as_str().unwrap_or("/").into(),
                            secure: c["secure"].as_bool().unwrap_or(false),
                            expires_at_ms: expires,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 把会话里已有的 Cookie（如前面 HTTP 登录用例拿到的）放进浏览器
    pub fn set_cookies(&mut self, cookies: &[crate::cookies::Cookie]) -> Result<()> {
        if cookies.is_empty() {
            return Ok(());
        }
        let list: Vec<Value> = cookies
            .iter()
            .map(|c| {
                let mut v =
                    json!({ "name": c.name, "value": c.value, "path": c.path, "secure": c.secure });
                if c.host_only {
                    v["url"] = json!(format!(
                        "{}://{}{}",
                        if c.secure { "https" } else { "http" },
                        c.domain,
                        c.path
                    ));
                } else {
                    v["domain"] = json!(format!(".{}", c.domain));
                }
                if let Some(e) = c.expires_at_ms {
                    v["expires"] = json!(e as f64 / 1000.0);
                }
                v
            })
            .collect();
        let ctx = self.context.clone();
        self.b.cdp.call(
            None,
            "Storage.setCookies",
            json!({ "cookies": list, "browserContextId": ctx }),
            CALL,
        )?;
        Ok(())
    }

    /// 把会话里已有的网页存储（localStorage / sessionStorage）放进页面：在页面自己的脚本启动前写入，
    /// 只写与当前站点（origin）匹配的那份，且只在第一次打开页面时生效（前端应用因此认为「已登录」）
    pub fn inject_storage(&mut self, storage: &crate::cookies::WebStorage) -> Result<()> {
        if storage.is_empty() {
            return Ok(());
        }
        let map: serde_json::Map<String, Value> = storage
            .iter()
            .map(|(origin, s)| {
                (
                    origin.clone(),
                    json!({ "local": s.local, "session": s.session }),
                )
            })
            .collect();
        let source = format!(
            "(()=>{{try{{const all={};const e=all[location.origin];if(!e)return;\
             for(const [k,v] of Object.entries(e.local||{{}}))localStorage.setItem(k,v);\
             for(const [k,v] of Object.entries(e.session||{{}}))sessionStorage.setItem(k,v);}}catch(_){{}}}})();",
            Value::Object(map)
        );
        let r = self.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": source }),
        )?;
        self.storage_script = r["identifier"].as_str().map(String::from);
        Ok(())
    }

    /// 页面当前站点的网页存储（用例结束时取走，给后面的用例沿用）；about:blank / 错误页没有，返回 None
    pub fn read_storage(&mut self) -> Option<(String, crate::cookies::OriginStorage)> {
        let expr = "(()=>{try{if(!['http:','https:','file:'].includes(location.protocol))return null;\
            return JSON.stringify({o:location.origin,l:Object.fromEntries(Object.entries(localStorage)),s:Object.fromEntries(Object.entries(sessionStorage))});}catch(_){return null;}})()";
        let text = self.eval(expr).ok()?;
        let v: Value = serde_json::from_str(text.as_str()?).ok()?;
        let pairs = |k: &str| -> std::collections::BTreeMap<String, String> {
            v[k].as_object()
                .map(|o| {
                    o.iter()
                        .filter_map(|(a, b)| Some((a.clone(), b.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default()
        };
        Some((
            v["o"].as_str()?.to_string(),
            crate::cookies::OriginStorage {
                local: pairs("l"),
                session: pairs("s"),
            },
        ))
    }

    /// 页面上用户看得到、能操作的元素（无障碍树）：(角色, 名称, 状态)
    pub fn ax_elements(&mut self) -> Result<Vec<(String, String, Vec<String>)>> {
        let tree = self.call("Accessibility.getFullAXTree", json!({}))?;
        let mut out = vec![];
        for n in tree["nodes"].as_array().into_iter().flatten() {
            if n["ignored"].as_bool().unwrap_or(false) {
                continue;
            }
            let role = n["role"]["value"].as_str().unwrap_or_default();
            if !SNAPSHOT_ROLES.contains(&role) {
                continue;
            }
            let name = n["name"]["value"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string();
            if name.is_empty()
                && matches!(
                    role,
                    "img"
                        | "image"
                        | "heading"
                        | "dialog"
                        | "alert"
                        | "status"
                        | "cell"
                        | "gridcell"
                )
            {
                continue;
            }
            let mut states = vec![];
            for p in n["properties"].as_array().into_iter().flatten() {
                let k = p["name"].as_str().unwrap_or_default();
                let on = p["value"]["value"] == json!(true) || p["value"]["value"] == json!("true");
                match k {
                    "disabled" if on => states.push("禁用".to_string()),
                    "checked" if on => states.push("已勾选".to_string()),
                    "expanded" if on => states.push("已展开".to_string()),
                    "focused" if on => states.push("焦点".to_string()),
                    "required" if on => states.push("必填".to_string()),
                    _ => {}
                }
            }
            out.push((role.to_string(), name, states));
        }
        Ok(out)
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// 无障碍树里按角色 / 名称（或表单标签）找节点。`limit` 只限制点击用的前若干个；计数传 None。
    fn find_ax(&mut self, loc: &Locator, limit: Option<usize>) -> Result<Vec<String>> {
        let tree = self.call("Accessibility.getFullAXTree", self.ax_params())?;
        let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
        let ids = collect_ax_ids(&nodes, loc, limit).map_err(anyhow::Error::msg)?;
        self.backends_to_objects(&ids)
    }

    fn backends_to_objects(&mut self, ids: &[i64]) -> Result<Vec<String>> {
        let mut objs = vec![];
        for id in ids {
            if let Ok(r) = self.call(
                "DOM.resolveNode",
                json!({ "backendNodeId": id, "objectGroup": GROUP }),
            ) {
                if let Some(o) = r["object"]["objectId"].as_str() {
                    objs.push(o.to_string());
                }
            }
        }
        Ok(objs)
    }

    /// text / placeholder / testId / css：在 within 选中的容器元素上查找。
    /// 目标是整页 `FIND_JS` 的命中，不是无障碍角色。
    fn find_dom_within(&mut self, loc: &Locator) -> Result<Option<String>> {
        let tree = self.call("Accessibility.getFullAXTree", self.ax_params())?;
        let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
        let hits = self.find_js_hit_backends(loc)?;
        let Some(backend) = ax_scope_backend(&nodes, loc, &hits).map_err(anyhow::Error::msg)?
        else {
            return Ok(None);
        };
        let resolved = self.call(
            "DOM.resolveNode",
            json!({ "backendNodeId": backend, "objectGroup": GROUP }),
        )?;
        let Some(oid) = resolved["object"]["objectId"].as_str() else {
            bail!(
                "包含「{}」的行对不上页面元素",
                loc.within.as_deref().unwrap_or_default()
            );
        };
        let decl = format!("function(a){{ return ({FIND_JS})(a, this); }}");
        let r = self.call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": oid,
                "functionDeclaration": decl,
                "arguments": [{"value": find_js_arg(loc)}],
                "objectGroup": GROUP,
                "returnByValue": false
            }),
        )?;
        self.find_js_array(&r, loc)
    }

    /// 整页 FIND_JS 命中元素的 backendDOMNodeId（用来判断容器子树里有没有真目标）
    fn find_js_hit_backends(&mut self, loc: &Locator) -> Result<Vec<i64>> {
        let expr = find_js_expr(&find_js_arg(loc).to_string(), "document");
        let r = self.call(
            "Runtime.evaluate",
            self.eval_params(
                json!({ "expression": expr, "objectGroup": GROUP, "returnByValue": false }),
            ),
        )?;
        let Some(arr) = self.find_js_array(&r, loc)? else {
            return Ok(vec![]);
        };
        let props = self.call(
            "Runtime.getProperties",
            json!({ "objectId": arr, "ownProperties": true }),
        )?;
        let mut ids = vec![];
        for p in props["result"].as_array().into_iter().flatten() {
            if p["name"].as_str().unwrap_or("").parse::<usize>().is_err() {
                continue;
            }
            let Some(oid) = p["value"]["objectId"].as_str() else {
                continue;
            };
            if ids.len() >= 200 {
                break;
            }
            let d = self.call("DOM.describeNode", json!({ "objectId": oid }))?;
            if let Some(b) = d["node"]["backendNodeId"].as_i64() {
                if !ids.contains(&b) {
                    ids.push(b);
                }
            }
        }
        Ok(ids)
    }

    fn find_js_array(&self, r: &Value, loc: &Locator) -> Result<Option<String>> {
        if let Some(e) = r.get("exceptionDetails") {
            let text = exception_text(e);
            if text.contains("对不上页面元素") {
                bail!(
                    "包含「{}」的行对不上页面元素",
                    loc.within.as_deref().unwrap_or_default()
                );
            }
            if loc.css.is_some() {
                bail!(
                    "CSS 选择器 `{}` 写法有误：{text}",
                    loc.css.as_deref().unwrap_or_default()
                );
            }
            bail!("查找元素出错：{text}");
        }
        if r["result"]["subtype"].as_str() == Some("null") {
            bail!(
                "包含「{}」的行对不上页面元素",
                loc.within.as_deref().unwrap_or_default()
            );
        }
        Ok(r["result"]["objectId"].as_str().map(String::from))
    }

    /// 收集可滚容器、按方向滚一截（scrollBy + 容器中心的滚轮），返回这一下前后的轴刻度
    fn scroll_tick_inner(&mut self, direction: &str) -> Result<(ScrollTick, ScrollTick)> {
        self.process();
        self.resolve_step_frame()?;
        if let Some(why) = self.frame_wait.clone() {
            bail!("{why}");
        }
        let listed = self.call(
            "Runtime.evaluate",
            self.eval_params(json!({
                "expression": SCROLL_LIST_EXPR,
                "objectGroup": SCROLL_GROUP,
                "returnByValue": false,
            })),
        )?;
        if let Some(e) = listed.get("exceptionDetails") {
            bail!("页面脚本出错：{}", exception_text(e));
        }
        let list_id = listed["result"]["objectId"]
            .as_str()
            .ok_or_else(|| anyhow!("页面没有返回滚动容器"))?
            .to_string();
        let metrics = self.call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": list_id,
                "functionDeclaration": SCROLL_METRICS_JS,
                "returnByValue": true,
            }),
        )?;
        if let Some(e) = metrics.get("exceptionDetails") {
            bail!("页面脚本出错：{}", exception_text(e));
        }
        let cands = scroller_cands(metrics["result"].get("value").unwrap_or(&Value::Null));
        let Some(ix) = pick_scroller(&cands, direction) else {
            bail!("页面上没有能滚动的区域");
        };
        let client = match direction {
            "left" | "right" => cands[ix].client_w,
            _ => cands[ix].client_h,
        };
        let (dx, dy) = scroll_delta(direction, client)?;
        let axis = if matches!(direction, "left" | "right") {
            "x"
        } else {
            "y"
        };
        let placed = self.scroll_call(&list_id, SCROLL_PLACE_JS, vec![json!(ix), json!(axis)])?;
        let before = tick_of(&placed["before"])?;
        let (x, y) = self.offset_point(
            placed["x"].as_f64().unwrap_or(1.0),
            placed["y"].as_f64().unwrap_or(1.0),
        );
        let (x, y) = self.clamp_viewport(x, y);
        // 滚轮先发完整的一截，让虚拟列表收到 wheel。scrollBy 只补没吃掉的差值。
        self.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": dx, "deltaY": dy }),
        )?;
        let mid = self.scroll_call(&list_id, SCROLL_READ_JS, vec![json!(ix), json!(axis)])?;
        let mid_tick = tick_of(&mid)?;
        let want = if axis == "x" { dx } else { dy };
        let gap = scroll_remainder(want, mid_tick.offset - before.offset);
        if gap != 0.0 {
            let (bx, by) = if axis == "x" { (gap, 0.0) } else { (0.0, gap) };
            let _ = self.scroll_call(
                &list_id,
                SCROLL_BY_JS,
                vec![json!(ix), json!(bx), json!(by), json!(axis)],
            )?;
        }
        let after = self.scroll_call(&list_id, SCROLL_READ_JS, vec![json!(ix), json!(axis)])?;
        Ok((before, tick_of(&after)?))
    }

    fn scroll_call(&mut self, list_id: &str, decl: &str, args: Vec<Value>) -> Result<Value> {
        let arguments: Vec<Value> = args.into_iter().map(|v| json!({ "value": v })).collect();
        let r = self.call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": list_id,
                "functionDeclaration": decl,
                "arguments": arguments,
                "returnByValue": true,
            }),
        )?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("页面脚本出错：{}", exception_text(e));
        }
        let v = r["result"].get("value").cloned().unwrap_or(Value::Null);
        if let Some(err) = v["err"].as_str() {
            bail!("{err}");
        }
        Ok(v)
    }

    fn clamp_viewport(&self, x: f64, y: f64) -> (f64, f64) {
        let max_x = (self.viewport.0 as f64 - 1.0).max(1.0);
        let max_y = (self.viewport.1 as f64 - 1.0).max(1.0);
        (x.clamp(1.0, max_x), y.clamp(1.0, max_y))
    }

    fn release_scrollers(&mut self) {
        let _ = self.call(
            "Runtime.releaseObjectGroup",
            json!({ "objectGroup": SCROLL_GROUP }),
        );
    }

    /// `role_limit`：点击只解析前 200 个角色命中；untilMore 计数传 None，第 201 个也算。
    fn gather(&mut self, loc: &Locator, role_limit: Option<usize>) -> Result<Vec<Element>> {
        self.process();
        self.resolve_step_frame()?;
        if self.frame_wait.is_some() {
            return Ok(vec![]);
        }
        let _ = self.call(
            "Runtime.releaseObjectGroup",
            json!({ "objectGroup": GROUP }),
        );
        self.found = None;
        let arr = if loc.role.is_some() || loc.label.is_some() {
            let objs = self.find_ax(loc, role_limit)?;
            if objs.is_empty() {
                return Ok(vec![]);
            }
            let args: Vec<Value> = objs.iter().map(|o| json!({ "objectId": o })).collect();
            let r = self.call(
                "Runtime.callFunctionOn",
                json!({ "objectId": objs[0], "functionDeclaration": "function(){ return Array.from(arguments); }", "arguments": args, "objectGroup": GROUP }),
            )?;
            r["result"]["objectId"].as_str().map(String::from)
        } else if loc.within.is_some() {
            self.find_dom_within(loc)?
        } else {
            let a = json!({ "text": loc.text, "placeholder": loc.placeholder, "testId": loc.test_id, "css": loc.css, "exact": loc.exact.unwrap_or(false) });
            let r = self.call(
                "Runtime.evaluate",
                self.eval_params(json!({
                    "expression": find_js_expr(&a.to_string(), "document"),
                    "objectGroup": GROUP,
                    "returnByValue": false,
                })),
            )?;
            if let Some(e) = r.get("exceptionDetails") {
                let text = exception_text(e);
                if loc.css.is_some() {
                    bail!(
                        "CSS 选择器 `{}` 写法有误：{text}",
                        loc.css.as_deref().unwrap_or_default()
                    );
                }
                bail!("查找元素出错：{text}");
            }
            r["result"]["objectId"].as_str().map(String::from)
        };
        let Some(arr) = arr else { return Ok(vec![]) };
        self.found = Some(arr);
        let infos = self.on_found(INFO_JS, vec![], false)?;
        let mut out = vec![];
        for (i, v) in infos
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
        {
            if v.is_null() {
                continue;
            }
            let f = |k: &str| v[k].as_f64().unwrap_or(0.0);
            let (x, y) = self.offset_point(f("x"), f("y"));
            out.push(Element {
                handle: i,
                rect: Rect {
                    x,
                    y,
                    w: f("w"),
                    h: f("h"),
                },
                visible: v["visible"].as_bool().unwrap_or(false),
                enabled: v["enabled"].as_bool().unwrap_or(true),
                checked: v["checked"].as_bool(),
                editable: v["editable"].as_bool().unwrap_or(false),
                readonly: v["readonly"].as_bool().unwrap_or(false),
                text: v["text"].as_str().unwrap_or_default().to_string(),
                value: v["value"].as_str().map(String::from),
                tag: v["tag"].as_str().unwrap_or_default().to_string(),
                secret: v["secret"].as_bool().unwrap_or(false),
                ..Default::default()
            });
        }
        Ok(out)
    }
}

impl Drop for WebPage<'_> {
    fn drop(&mut self) {
        let ctx = self.context.clone();
        let _ = self.b.cdp.call(
            None,
            "Target.disposeBrowserContext",
            json!({ "browserContextId": ctx }),
            Duration::from_secs(5),
        );
    }
}

/// 快照列出的角色：能操作的控件 + 标题 / 图片 / 提示等定位锚点
const SNAPSHOT_ROLES: [&str; 24] = [
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "option",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "tab",
    "switch",
    "slider",
    "spinbutton",
    "heading",
    "img",
    "image",
    "dialog",
    "alertdialog",
    "alert",
    "status",
    "PopUpButton",
];

/// 表单控件的角色（label 定位只在这些里找）
const FORM_ROLES: [&str; 11] = [
    "textbox",
    "searchbox",
    "combobox",
    "checkbox",
    "radio",
    "spinbutton",
    "slider",
    "switch",
    "listbox",
    "textarea",
    "PopUpButton",
];

fn role_matches(actual: &str, want: &str) -> bool {
    let want = want.to_ascii_lowercase();
    let actual = actual.to_ascii_lowercase();
    actual == want
        || matches!(
            (want.as_str(), actual.as_str()),
            ("img", "image")
                | ("image", "img")
                | ("textbox", "searchbox")
                | ("combobox", "popupbutton")
                | ("cell", "gridcell")
        )
}

fn ax_node_matches(role: &str, name: &str, loc: &Locator) -> bool {
    let exact = loc.exact.unwrap_or(false);
    if let Some(want) = &loc.role {
        role_matches(role, want)
            && loc
                .name
                .as_ref()
                .is_none_or(|w| super::ui::text_matches(name, w, exact))
    } else if let Some(label) = &loc.label {
        FORM_ROLES.contains(&role) && super::ui::text_matches(name, label, exact)
    } else {
        false
    }
}

struct FlatAx {
    parent: Option<usize>,
    name: String,
    ignored: bool,
    backend: Option<i64>,
    role: String,
    blob: String,
}

fn flatten_ax(nodes: &[Value]) -> Vec<FlatAx> {
    use std::collections::{HashMap, HashSet};
    let by_id: HashMap<&str, &Value> = nodes
        .iter()
        .filter_map(|n| n["nodeId"].as_str().map(|id| (id, n)))
        .collect();
    let mut out = vec![];
    fn walk(
        id: &str,
        parent: Option<usize>,
        by_id: &HashMap<&str, &Value>,
        seen: &mut HashSet<String>,
        out: &mut Vec<FlatAx>,
    ) {
        if !seen.insert(id.to_string()) {
            return;
        }
        let Some(n) = by_id.get(id) else { return };
        let idx = out.len();
        let ignored = n["ignored"].as_bool().unwrap_or(false);
        let name = n["name"]["value"].as_str().unwrap_or_default().to_string();
        out.push(FlatAx {
            parent,
            name,
            ignored,
            backend: n["backendDOMNodeId"].as_i64(),
            role: n["role"]["value"].as_str().unwrap_or_default().to_string(),
            blob: String::new(),
        });
        for c in n["childIds"].as_array().into_iter().flatten() {
            if let Some(c) = c.as_str() {
                walk(c, Some(idx), by_id, seen, out);
            }
        }
    }
    let mut seen = HashSet::new();
    if let Some(root) = nodes.first().and_then(|n| n["nodeId"].as_str()) {
        walk(root, None, &by_id, &mut seen, &mut out);
    }
    let parents: Vec<Option<usize>> = out.iter().map(|n| n.parent).collect();
    let frags: Vec<String> = out
        .iter()
        .map(|n| {
            if n.ignored || n.name.split_whitespace().next().is_none() {
                String::new()
            } else {
                n.name.clone()
            }
        })
        .collect();
    let blobs = super::ui::subtree_blobs(&frags, &parents);
    for (n, blob) in out.iter_mut().zip(blobs) {
        n.blob = blob;
    }
    out
}

fn ax_role_target(n: &FlatAx, loc: &Locator) -> bool {
    !n.ignored && n.backend.is_some() && ax_node_matches(&n.role, &n.name, loc)
}

fn within_nodes(flat: &[FlatAx], target: &[bool]) -> Vec<super::ui::WithinNode> {
    flat.iter()
        .zip(target.iter())
        .map(|(n, &is_target)| super::ui::WithinNode {
            parent: n.parent,
            blob: n.blob.clone(),
            target: is_target,
            eligible: !n.ignored,
        })
        .collect()
}

#[cfg(test)]
fn until_more_ax_ids(nodes: &[Value], loc: &Locator) -> Result<Vec<i64>, String> {
    collect_ax_ids(nodes, loc, None)
}

/// 与 find_ax 相同的过滤。不写 within 时按节点数组原顺序；写了则只留容器子树里的目标。
/// `limit` 是点击交回的个数上限；`None` 表示 untilMore 计数，不截断。
fn collect_ax_ids(
    nodes: &[Value],
    loc: &Locator,
    limit: Option<usize>,
) -> Result<Vec<i64>, String> {
    if loc.within.is_none() {
        return Ok(legacy_ax_ids_limited(nodes, loc, limit));
    }
    let flat = flatten_ax(nodes);
    let target: Vec<bool> = flat.iter().map(|n| ax_role_target(n, loc)).collect();
    let shaped = within_nodes(&flat, &target);
    let containers = super::ui::minimal_containers(
        &shaped,
        loc.within.as_deref().unwrap_or(""),
        loc.within_nth,
    )?;
    let Some(&c) = containers.first() else {
        return Ok(vec![]);
    };
    let parents: Vec<Option<usize>> = flat.iter().map(|n| n.parent).collect();
    let end = super::ui::subtree_end(&parents, c);
    let mut ids = vec![];
    for i in c..end {
        if target[i] {
            if let Some(b) = flat[i].backend {
                if !ids.contains(&b) {
                    ids.push(b);
                }
            }
        }
    }
    Ok(ids)
}

/// text / placeholder / testId / css 的容器。`hits` 是整页 FIND_JS 命中的 backendDOMNodeId。
/// 没有真实命中返回 Ok(None)。最小容器都没有 backend 才报「对不上页面元素」；有的先跳过再数个数。
fn ax_scope_backend(nodes: &[Value], loc: &Locator, hits: &[i64]) -> Result<Option<i64>, String> {
    use std::collections::HashSet;
    let within = loc.within.as_deref().unwrap_or("");
    let flat = flatten_ax(nodes);
    let hitset: HashSet<i64> = hits.iter().copied().collect();
    let target: Vec<bool> = flat
        .iter()
        .map(|n| !n.ignored && n.backend.is_some_and(|b| hitset.contains(&b)))
        .collect();
    let shaped = within_nodes(&flat, &target);
    let all = super::ui::minimal_container_indexes(&shaped, within);
    let kept: Vec<usize> = all
        .iter()
        .copied()
        .filter(|&i| flat[i].backend.is_some())
        .collect();
    if !all.is_empty() && kept.is_empty() {
        return Err(format!("包含「{within}」的行对不上页面元素"));
    }
    let picked = super::ui::select_within_containers(&shaped, &kept, within, loc.within_nth)?;
    Ok(picked.first().and_then(|&i| flat[i].backend))
}

fn find_js_arg(loc: &Locator) -> Value {
    json!({
        "text": loc.text,
        "placeholder": loc.placeholder,
        "testId": loc.test_id,
        "css": loc.css,
        "exact": loc.exact.unwrap_or(false)
    })
}

fn legacy_ax_ids_limited(nodes: &[Value], loc: &Locator, limit: Option<usize>) -> Vec<i64> {
    let mut ids: Vec<i64> = vec![];
    for n in nodes {
        if limit.is_some_and(|n| ids.len() >= n) {
            break;
        }
        if n["ignored"].as_bool().unwrap_or(false) {
            continue;
        }
        let Some(backend) = n["backendDOMNodeId"].as_i64() else {
            continue;
        };
        let role = n["role"]["value"].as_str().unwrap_or_default();
        let name = n["name"]["value"].as_str().unwrap_or_default();
        if ax_node_matches(role, name, loc) && !ids.contains(&backend) {
            ids.push(backend);
        }
    }
    ids
}

fn dialog_label(kind: &str) -> &'static str {
    match kind {
        "confirm" => "确认框",
        "prompt" => "输入框",
        "beforeunload" => "离开页面提示",
        _ => "提示框",
    }
}

fn str_of(v: &Value, key: &str) -> Result<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| anyhow!("浏览器没有返回 {key}"))
}

fn exception_text(e: &Value) -> String {
    e["exception"]["description"]
        .as_str()
        .map(|d| d.lines().next().unwrap_or(d).to_string())
        .unwrap_or_else(|| e["text"].as_str().unwrap_or("未知错误").to_string())
}

/// 页面内的查找：文字 / 占位文字 / testId / CSS（含 Shadow DOM）。
/// 第二个参数是查找根：不写 within 时传 document，写了则传容器元素。
const FIND_JS: &str = r#"function(a, root){
  let scope = root || document;
  if (scope.nodeType !== 1 && scope.nodeType !== 9) scope = scope.parentElement || null;
  if (!scope) return null;
  const norm = s => (s == null ? '' : String(s)).replace(/\s+/g, ' ').trim();
  const has = (s, w) => norm(s).toLowerCase().includes(norm(w).toLowerCase());
  const m = (s, w) => a.exact ? norm(s) === norm(w) : has(s, w);
  const all = (base, sel) => {
    const out = [...base.querySelectorAll(sel)];
    for (const el of base.querySelectorAll('*')) if (el.shadowRoot) out.push(...all(el.shadowRoot, sel));
    return out;
  };
  const withSelf = (out, ok) => {
    if (scope.nodeType === 1 && ok(scope) && !out.includes(scope)) out.unshift(scope);
    return out;
  };
  if (a.css) return withSelf(all(scope, a.css), e => e.matches(a.css));
  if (a.testId) {
    const hit = e => e.getAttribute('data-testid') === a.testId || e.getAttribute('data-test-id') === a.testId || e.getAttribute('data-test') === a.testId;
    return withSelf(all(scope, '[data-testid],[data-test-id],[data-test]').filter(hit), hit);
  }
  if (a.placeholder) {
    const hit = e => e.hasAttribute('placeholder') && m(e.getAttribute('placeholder'), a.placeholder);
    return withSelf(all(scope, '[placeholder]').filter(hit), hit);
  }
  const skip = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'HEAD', 'TITLE', 'META', 'svg']);
  const own = el => (el.tagName === 'INPUT' && /^(button|submit|reset)$/i.test(el.type)) ? el.value : el.textContent;
  const out = [];
  const walk = el => {
    let found = false;
    const kids = [...el.children, ...(el.shadowRoot ? el.shadowRoot.children : [])];
    for (const c of kids) if (!skip.has(c.tagName) && has(own(c), a.text)) found = walk(c) || found;
    if (!found && m(own(el), a.text)) { out.push(el); return true; }
    return found;
  };
  const start = scope.body || scope;
  if (start && has(start.textContent, a.text)) walk(start);
  for (const b of all(scope, 'input[type=button],input[type=submit],input[type=reset]')) if (m(b.value, a.text) && !out.includes(b)) out.push(b);
  return out;
}"#;

fn find_js_expr(arg_json: &str, root_expr: &str) -> String {
    format!("({FIND_JS})({arg_json}, {root_expr})")
}

/// 取下标为 i 的元素（无障碍树里可能是文字节点：取其父元素）
const EL: &str = "const E = i => { const e = this[i]; return e && e.nodeType === 1 ? e : (e && e.parentElement); };";

const INFO_JS: &str = r#"function(){ const arr = this;
  const desc = el => { if (!el) return ''; let s = '<' + el.tagName.toLowerCase(); if (el.id) s += ' id="' + el.id + '"';
    const c = (el.getAttribute('class') || '').trim(); if (c) s += ' class="' + c.slice(0, 60) + '"'; return s + '>'; };
  return Array.from(arr).map(n => {
    const el = n && n.nodeType === 1 ? n : (n && n.parentElement);
    if (!el) return null;
    const r = el.getBoundingClientRect(); const st = getComputedStyle(el);
    const visible = r.width > 0 && r.height > 0 && st.visibility !== 'hidden' && st.display !== 'none';
    const enabled = !(el.disabled || el.closest('fieldset[disabled]') || el.getAttribute('aria-disabled') === 'true');
    let checked = null;
    if (el.tagName === 'INPUT' && /^(checkbox|radio)$/i.test(el.type)) checked = el.checked;
    else if (el.hasAttribute('aria-checked')) checked = el.getAttribute('aria-checked') === 'true';
    else if (el.hasAttribute('aria-pressed')) checked = el.getAttribute('aria-pressed') === 'true';
    const isInput = /^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName);
    const value = el.tagName === 'SELECT' ? (el.selectedOptions[0] ? el.selectedOptions[0].text.trim() : '') : (isInput ? el.value : null);
    const editable = (el.tagName === 'INPUT' && !/^(button|submit|reset|checkbox|radio|file|image|hidden|range|color)$/i.test(el.type)) || el.tagName === 'TEXTAREA' || el.isContentEditable;
    const text = (el.tagName === 'INPUT' ? (/^(button|submit|reset)$/i.test(el.type) ? el.value : '') : (el.innerText || el.textContent || '')).trim().slice(0, 500);
    const secret = el.tagName === 'INPUT' && el.type === 'password';
    return { x: r.x, y: r.y, w: r.width, h: r.height, visible, enabled, checked, value: secret ? null : value, editable, readonly: !!el.readOnly, text, tag: desc(el), secret };
  });
}"#;

const ACTIONABLE_JS: &str = r#"function(i){ EL
  const el = E(i);
  if (!el || !el.isConnected) return { gone: true };
  el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
  const desc = el => { if (!el) return '空白处'; let s = '<' + el.tagName.toLowerCase(); if (el.id) s += ' id="' + el.id + '"';
    const c = (el.getAttribute('class') || '').trim(); if (c) s += ' class="' + c.slice(0, 60) + '"'; return s + '>'; };
  return new Promise(res => requestAnimationFrame(() => { const a = el.getBoundingClientRect(); requestAnimationFrame(() => {
    const b = el.getBoundingClientRect();
    const stable = a.x === b.x && a.y === b.y && a.width === b.width && a.height === b.height;
    const x = Math.min(Math.max(b.x + b.width / 2, 1), innerWidth - 1), y = Math.min(Math.max(b.y + b.height / 2, 1), innerHeight - 1);
    let hit = document.elementFromPoint(x, y);
    while (hit && hit.shadowRoot) { const h = hit.shadowRoot.elementFromPoint(x, y); if (!h || h === hit) break; hit = h; }
    const ok = !!hit && (hit === el || el.contains(hit) || (hit.tagName === 'LABEL' && hit.control === el) || (el.tagName === 'LABEL' && el.control === hit)
      || (el.getRootNode() instanceof ShadowRoot && el.getRootNode().host.contains(hit)));
    res({ x: b.x, y: b.y, w: b.width, h: b.height, stable, ok, hit: ok ? '' : desc(hit) });
  }); }));
}"#;

/// 取下标为 i 的元素本身（作为远程对象留给 secret 登记用）
const SECRET_EL_JS: &str = "function(i){ EL return E(i); }";

/// D14 ①：在元素自身上用 CSSOM 设内联 `-webkit-text-security: disc !important`（`dots` 为真时），
/// 再读回计算样式确认生效。CSSOM 不受 CSP 的 style-src 限制，也不依赖样式表能否匹配到 Shadow DOM 里的元素。
/// 返回 `{disc, top}`：`top` = 元素在顶层文档（iframe 里的无法换算到窗口坐标）
const SECRET_PROTECT_JS: &str = r#"function(dots){
  if (dots) this.style.setProperty('-webkit-text-security', 'disc', 'important');
  const v = (this.ownerDocument && this.ownerDocument.defaultView) || window;
  const cs = v.getComputedStyle(this);
  const disc = (cs.getPropertyValue('-webkit-text-security') || cs.webkitTextSecurity) === 'disc';
  return { disc, top: v === v.top, connected: this.isConnected };
}"#;

/// D14 ②：登记的 secret 元素当前的视口矩形；已移出文档为 `{gone: true}`（调用方再确认是否跳转）；`disc` = 圆点保护仍然生效（不要求时恒真）
const SECRET_MEASURE_JS: &str = r#"function(dots){
  if (!this.isConnected) return { gone: true };
  const r = this.getBoundingClientRect();
  const v = (this.ownerDocument && this.ownerDocument.defaultView) || window;
  const cs = v.getComputedStyle(this);
  const disc = !dots || (cs.getPropertyValue('-webkit-text-security') || cs.webkitTextSecurity) === 'disc';
  return { x: r.x, y: r.y, w: r.width, h: r.height, disc };
}"#;

/// 诊断：页面滚动位置、窗口外框与内容区尺寸（屏幕点）
const STEP_GEOMETRY_JS: &str = "({scrollX: window.scrollX, scrollY: window.scrollY, screenX: window.screenX, screenY: window.screenY, outerWidth: window.outerWidth, outerHeight: window.outerHeight, innerWidth: window.innerWidth, innerHeight: window.innerHeight})";

const FOCUS_SELECT_JS: &str = r#"function(i){ EL
  const el = E(i); el.focus();
  if (el.isContentEditable) { const s = getSelection(); s.selectAllChildren(el); }
  else if (el.select) { try { el.select(); } catch (e) {} }
  return document.activeElement === el || el.contains(document.activeElement);
}"#;

const VALUE_JS: &str =
    r#"function(i){ EL const el = E(i); return el.isContentEditable ? el.innerText : el.value; }"#;

const SET_VALUE_JS: &str = r#"function(i, v){ EL
  const el = E(i);
  const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, v);
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
}"#;

const SELECT_JS: &str = r#"function(i, v){ EL
  const el = E(i);
  if (el.tagName !== 'SELECT') return { err: '不是下拉框（' + el.tagName.toLowerCase() + '），点击打开后再点选项' };
  const opts = [...el.options]; const t = o => o.text.replace(/\s+/g, ' ').trim();
  const o = opts.find(o => o.value === v) || opts.find(o => t(o) === v) || opts.find(o => t(o).toLowerCase().includes(v.toLowerCase()));
  if (!o) return { err: '没有选项「' + v + '」，可选：' + opts.map(t).join('、') };
  if (o.disabled) return { err: '选项「' + t(o) + '」是禁用的' };
  el.focus(); el.value = o.value; o.selected = true;
  el.dispatchEvent(new Event('input', { bubbles: true })); el.dispatchEvent(new Event('change', { bubbles: true }));
  return { ok: t(o) };
}"#;

const ATTR_JS: &str = r#"function(i, n){ EL
  const el = E(i); const v = el.getAttribute(n);
  if (v != null) return v;
  if (n in el && el[n] != null && typeof el[n] !== 'object' && typeof el[n] !== 'function') return String(el[n]);
  return null;
}"#;

fn with_el(js: &str) -> String {
    js.replacen("EL", EL, 1)
}

/// 按键写法：Enter / Tab / Escape / ArrowDown / Control+a / Shift+Tab …
pub(crate) fn key_event(spec: &str) -> Result<(u32, String, String, u32, Option<String>)> {
    let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    let (mods, key) = parts.split_at(parts.len() - 1);
    let mut modifiers = 0;
    for m in mods {
        modifiers |= match m.to_ascii_lowercase().as_str() {
            "alt" | "option" => 1,
            "control" | "ctrl" => 2,
            "meta" | "cmd" | "command" => 4,
            "shift" => 8,
            other => bail!("不认识的修饰键 {other}（Control / Shift / Alt / Meta）"),
        };
    }
    let key = key[0];
    let named: Option<(&str, u32, Option<&str>)> = match key.to_ascii_lowercase().as_str() {
        "enter" => Some(("Enter", 13, Some("\r"))),
        "tab" => Some(("Tab", 9, None)),
        "escape" | "esc" => Some(("Escape", 27, None)),
        "backspace" => Some(("Backspace", 8, None)),
        "delete" => Some(("Delete", 46, None)),
        "space" => Some((" ", 32, Some(" "))),
        "arrowup" | "up" => Some(("ArrowUp", 38, None)),
        "arrowdown" | "down" => Some(("ArrowDown", 40, None)),
        "arrowleft" | "left" => Some(("ArrowLeft", 37, None)),
        "arrowright" | "right" => Some(("ArrowRight", 39, None)),
        "home" => Some(("Home", 36, None)),
        "end" => Some(("End", 35, None)),
        "pageup" => Some(("PageUp", 33, None)),
        "pagedown" => Some(("PageDown", 34, None)),
        _ => None,
    };
    if let Some((k, code, text)) = named {
        let c = if k == " " {
            "Space".to_string()
        } else {
            k.to_string()
        };
        return Ok((
            modifiers,
            k.to_string(),
            c,
            code,
            text.filter(|_| modifiers & 0b0111 == 0).map(String::from),
        ));
    }
    if let Some(n) = key
        .strip_prefix(['F', 'f'])
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| (1..=12).contains(n))
    {
        return Ok((modifiers, format!("F{n}"), format!("F{n}"), 111 + n, None));
    }
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let upper = c.to_ascii_uppercase();
        let code = if c.is_ascii_alphabetic() {
            format!("Key{upper}")
        } else if c.is_ascii_digit() {
            format!("Digit{c}")
        } else {
            String::new()
        };
        let key_code = if c.is_ascii_alphanumeric() {
            upper as u32
        } else {
            0
        };
        let text = (modifiers & 0b0111 == 0).then(|| {
            if modifiers & 8 != 0 {
                upper.to_string()
            } else {
                c.to_string()
            }
        });
        return Ok((modifiers, c.to_string(), code, key_code, text));
    }
    bail!("不认识的按键 {key}（Enter / Tab / Escape / Backspace / ArrowDown / Control+a …）")
}

impl UiDriver for WebPage<'_> {
    fn kind(&self) -> crate::config::UiKind {
        crate::config::UiKind::Web
    }

    fn find(&mut self, loc: &Locator) -> Result<Vec<Element>> {
        self.gather(loc, Some(200))
    }

    fn find_for_count(&mut self, loc: &Locator) -> Result<Vec<Element>> {
        self.gather(loc, None)
    }

    fn page(&mut self) -> Result<PageInfo> {
        self.process();
        let v = self.eval("({ url: location.href, title: document.title })")?;
        Ok(PageInfo {
            location: v["url"].as_str().unwrap_or_default().into(),
            title: v["title"].as_str().unwrap_or_default().into(),
        })
    }

    fn clipboard(&mut self) -> Result<String> {
        self.resolve_step_frame()?;
        if let Some(why) = self.frame_wait.clone() {
            bail!("{why}");
        }
        let href = self
            .eval_in_frame("location.href")
            .map_err(|e| anyhow!("读不到剪贴板：{e:#}"))?;
        let url = href.as_str().unwrap_or("");
        let Some(origin) = super::ui::clipboard_origin(url) else {
            bail!("当前页面不是 http(s)，不能读剪贴板（{url}）");
        };
        let ctx = self.context.clone();
        self.b
            .cdp
            .call(
                None,
                "Browser.grantPermissions",
                json!({
                    "permissions": ["clipboardReadWrite"],
                    "origin": origin,
                    "browserContextId": ctx,
                }),
                CALL,
            )
            .map_err(|e| anyhow!("读不到剪贴板：{e:#}"))?;
        let r = self
            .call(
                "Runtime.evaluate",
                self.eval_params(json!({
                    "expression": "navigator.clipboard.readText()",
                    "awaitPromise": true,
                    "returnByValue": true,
                })),
            )
            .map_err(|e| anyhow!("读不到剪贴板：{e:#}"))?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("读不到剪贴板：{}", exception_text(e));
        }
        r["result"]["value"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("读不到剪贴板：浏览器没有返回文本"))
    }

    fn actionable(&mut self, el: &Element) -> Result<Actionable> {
        // 屏幕文字（OCR）没有对应的页面节点：只有坐标，位置稳定由步骤循环连续两次识别保证
        if el.visual {
            return Ok(Actionable::Ok(el.clone()));
        }
        let v = self.on_found(&with_el(ACTIONABLE_JS), vec![json!(el.handle)], true)?;
        if v["gone"].as_bool() == Some(true) {
            return Ok(Actionable::NotYet("元素已从页面移除".into()));
        }
        let mut el = el.clone();
        let (x, y) = self.offset_point(
            v["x"].as_f64().unwrap_or(0.0),
            v["y"].as_f64().unwrap_or(0.0),
        );
        el.rect = Rect {
            x,
            y,
            w: v["w"].as_f64().unwrap_or(0.0),
            h: v["h"].as_f64().unwrap_or(0.0),
        };
        if v["stable"].as_bool() != Some(true) {
            return Ok(Actionable::NotYet("位置还在变化（动画中）".into()));
        }
        if v["ok"].as_bool() != Some(true) {
            return Ok(Actionable::NotYet(format!(
                "被 {} 遮挡",
                v["hit"].as_str().unwrap_or("其他元素")
            )));
        }
        Ok(Actionable::Ok(el))
    }

    fn click(&mut self, el: &Element) -> Result<()> {
        self.begin_action();
        let (x, y) = self.point_of(el);
        self.mouse("mouseMoved", x, y, "none", 0)?;
        self.mouse("mousePressed", x, y, "left", 1)?;
        self.mouse("mouseReleased", x, y, "left", 1)
    }

    fn long_press(&mut self, el: &Element) -> Result<()> {
        self.begin_action();
        let (x, y) = self.point_of(el);
        self.mouse("mouseMoved", x, y, "none", 0)?;
        self.mouse("mousePressed", x, y, "left", 1)?;
        std::thread::sleep(Duration::from_millis(800));
        self.mouse("mouseReleased", x, y, "left", 1)
    }

    fn hover(&mut self, el: &Element) -> Result<()> {
        self.begin_action();
        let (x, y) = self.point_of(el);
        self.mouse("mouseMoved", x, y, "none", 0)
    }

    fn fill(&mut self, el: &Element, value: &str) -> Result<()> {
        if el.visual {
            // 屏幕上的字没有页面节点：点进去，全选，再输入（空值 = 删掉）
            self.click(el)?;
            for t in ["rawKeyDown", "keyUp"] {
                self.call("Input.dispatchKeyEvent", json!({ "type": t, "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65, "commands": ["selectAll"] }))?;
            }
            if value.is_empty() {
                let (m, k, c, code, _) = key_event("Backspace")?;
                for t in ["rawKeyDown", "keyUp"] {
                    self.call("Input.dispatchKeyEvent", json!({ "type": t, "modifiers": m, "key": k, "code": c, "windowsVirtualKeyCode": code }))?;
                }
            } else {
                self.call("Input.insertText", json!({ "text": value }))?;
            }
            return Ok(());
        }
        if !el.editable {
            bail!("{} 不是输入框，无法填写", el.tag);
        }
        if el.readonly {
            bail!("输入框是只读的");
        }
        self.begin_action();
        self.on_found(&with_el(FOCUS_SELECT_JS), vec![json!(el.handle)], false)?;
        if value.is_empty() {
            let (m, k, c, code, _) = key_event("Backspace")?;
            for t in ["rawKeyDown", "keyUp"] {
                self.call("Input.dispatchKeyEvent", json!({ "type": t, "modifiers": m, "key": k, "code": c, "windowsVirtualKeyCode": code }))?;
            }
        } else {
            self.call("Input.insertText", json!({ "text": value }))?;
        }
        // 日期 / 数字等特殊输入框不接受文本输入：直接设值并触发 input / change
        let now = self.on_found(&with_el(VALUE_JS), vec![json!(el.handle)], false)?;
        if now.as_str().map(|s| s.trim_end_matches('\n')) != Some(value) {
            self.on_found(
                &with_el(SET_VALUE_JS),
                vec![json!(el.handle), json!(value)],
                false,
            )?;
        }
        Ok(())
    }

    fn select(&mut self, el: &Element, value: &str) -> Result<String> {
        if el.visual {
            bail!("按屏幕文字（ocr）定位的元素不能 select：点开下拉框后，对选项文字再写一步 click");
        }
        self.begin_action();
        let r = self.on_found(
            &with_el(SELECT_JS),
            vec![json!(el.handle), json!(value)],
            false,
        )?;
        if let Some(e) = r["err"].as_str() {
            bail!("{e}");
        }
        Ok(r["ok"].as_str().unwrap_or(value).to_string())
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        self.begin_action();
        self.call("Input.insertText", json!({ "text": text }))?;
        Ok(())
    }

    fn press(&mut self, key: &str) -> Result<()> {
        let (modifiers, k, code, vk, text) = key_event(key)?;
        self.begin_action();
        let mut down = json!({ "type": if text.is_some() { "keyDown" } else { "rawKeyDown" }, "modifiers": modifiers, "key": k, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk });
        if let Some(t) = &text {
            down["text"] = json!(t);
            down["unmodifiedText"] = json!(t);
        }
        self.call("Input.dispatchKeyEvent", down)?;
        self.call("Input.dispatchKeyEvent", json!({ "type": "keyUp", "modifiers": modifiers, "key": k, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk }))?;
        Ok(())
    }

    fn swipe(&mut self, _direction: &str) -> Result<()> {
        bail!("Web 用例不支持 swipe（Android 专用）")
    }

    fn bind_frame(&mut self, frame: Option<&str>) {
        self.bind_frame_query(frame);
    }

    fn frame_wait_reason(&self) -> Option<String> {
        self.frame_wait.clone()
    }

    fn switch_tab(&mut self, which: &str, timeout: Duration) -> Result<String> {
        self.follow_tab(which, timeout)
    }

    fn scroll_tick(&mut self, direction: &str) -> Result<(ScrollTick, ScrollTick)> {
        self.release_scrollers();
        let result = self.scroll_tick_inner(direction);
        self.release_scrollers();
        result
    }

    fn back(&mut self) -> Result<()> {
        let h = self.call("Page.getNavigationHistory", json!({}))?;
        let i = h["currentIndex"].as_i64().unwrap_or(0);
        if i <= 0 {
            bail!("已经是第一页，无法返回");
        }
        let id = h["entries"][(i - 1) as usize]["id"].clone();
        self.begin_action();
        self.loading = true;
        self.call("Page.navigateToHistoryEntry", json!({ "entryId": id }))?;
        Ok(())
    }

    fn goto(&mut self, url: &str) -> Result<()> {
        let target = if url.contains("://") || url.starts_with("about:") || url.starts_with("data:")
        {
            url.to_string()
        } else {
            let base = self.page().map(|p| p.location).unwrap_or_default();
            if base.is_empty() || base.starts_with("about:") {
                bail!("{url} 是相对地址，但当前还没有打开任何页面：写完整地址");
            }
            self.eval(&format!("new URL({}, location.href).href", json!(url)))?
                .as_str()
                .unwrap_or(url)
                .to_string()
        };
        self.begin_action();
        self.doc_status = 0;
        self.doc_headers.clear();
        self.loading = true;
        let r = self.call("Page.navigate", json!({ "url": target }))?;
        if let Some(e) = r
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
        {
            self.loading = false;
            let remote = if self.b.remote.is_some() {
                remote_hint(&target)
            } else {
                ""
            };
            bail!("打开 {target} 失败：{e}{}{remote}", explain_net_error(e));
        }
        if r.get("loaderId").is_none() {
            // 同一文档内跳转（只改了 #hash）：没有加载过程
            self.loading = false;
        }
        let t = self.nav_timeout;
        let loaded = self
            .wait_loaded(t)
            .with_context(|| format!("打开 {target}"));
        if let Some(id) = self.storage_script.take() {
            let _ = self.call(
                "Page.removeScriptToEvaluateOnNewDocument",
                json!({ "identifier": id }),
            );
        }
        loaded
    }

    fn launch(&mut self, _clear: bool) -> Result<()> {
        bail!("Web 用例不支持 launch（Android 专用）")
    }

    fn stop(&mut self) -> Result<()> {
        bail!("Web 用例不支持 stop（Android 专用）")
    }

    fn settle(&mut self, timeout: Duration) {
        // 动作可能触发跳转：等加载完成（请求了跳转却迟迟没开始加载的，如下载文件，2 秒后不再等）
        let _ = self.b.cdp.pump(Duration::from_millis(120));
        self.process();
        let started = Instant::now();
        while (self.loading || self.nav_pending) && started.elapsed() < timeout {
            if self.nav_pending && !self.loading && started.elapsed() > Duration::from_secs(2) {
                break;
            }
            if self.b.cdp.pump(Duration::from_millis(50)).is_err() {
                break;
            }
            self.process();
        }
        self.loading = false;
        self.nav_pending = false;
        let _ = self.call(
            "Runtime.evaluate",
            json!({ "expression": "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))", "awaitPromise": true, "timeout": 1000 }),
        );
        self.process();
    }

    fn protect_secret(&mut self, el: &Element, dots: bool) -> Result<usize> {
        // 非录屏模式不碰页面（行为与不录屏时逐字相同）
        if !self.native_metrics {
            bail!("不在录屏模式");
        }
        if el.visual {
            bail!("按屏幕文字（ocr）定位的输入框没有页面节点，无法按圆点显示、也无法跟踪位置");
        }
        let arr = self
            .found
            .clone()
            .ok_or_else(|| anyhow!("元素已失效，需要重新查找"))?;
        let r = self.call(
            "Runtime.callFunctionOn",
            json!({ "objectId": arr, "functionDeclaration": with_el(SECRET_EL_JS), "arguments": [{ "value": el.handle }], "objectGroup": SECRET_GROUP, "returnByValue": false }),
        )?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("页面脚本出错：{}", exception_text(e));
        }
        let object = str_of(&r["result"], "objectId").context("取不到输入框节点")?;
        let session = self.session.clone();
        let loader = self.loader_id(&session)?;
        let mut h = SecretHandle {
            object,
            session,
            target: self.target.clone(),
            loader,
            dots,
            in_frame: false,
        };
        let v = self.on_secret(&h, SECRET_PROTECT_JS, vec![json!(dots)])?;
        if dots && v["disc"].as_bool() != Some(true) {
            bail!("没能让输入框按圆点显示（读回的计算样式不是 disc）");
        }
        h.in_frame = v["top"].as_bool() != Some(true);
        self.secrets.push(h);
        Ok(self.secrets.len() - 1)
    }

    fn secret_rects(&mut self) -> Option<Result<Vec<(usize, SecretPos)>>> {
        if self.native_metrics && std::env::var_os("CODEBABY_VIDEO_GEOMETRY_LOG").is_some() {
            // 诊断：每步记一次页面滚动位置与窗口几何（只在设了几何日志时多一次页面求值）
            let v = self.eval(STEP_GEOMETRY_JS).unwrap_or(Value::Null);
            crate::video::session::geometry_log(json!({
                "event": "step", "wall_ms": crate::history::now_ms(), "page": v,
            }));
        }
        if self.secrets.is_empty() {
            return None;
        }
        Some(
            (0..self.secrets.len())
                .map(|i| Ok((i, self.measure_secret(i)?)))
                .collect(),
        )
    }

    fn screenshot(&mut self) -> Result<Shot> {
        if self.native_metrics && self.dpr.is_none() {
            self.dpr = self.eval("window.devicePixelRatio")?.as_f64();
        }
        // 录屏模式也不带任何缩放参数（见 screenshot_params）：拿原生设备像素比的图，Shot.scale 为设备像素比
        let r = self.call("Page.captureScreenshot", screenshot_params())?;
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(r["data"].as_str().unwrap_or_default())
            .context("截图数据无效")?;
        Ok(Shot {
            bytes,
            scale: shot_scale(self.native_metrics, self.dpr),
        })
    }

    fn attr(&mut self, el: &Element, name: &str) -> Result<Option<String>> {
        if el.visual {
            return Ok(None);
        }
        let v = self.on_found(
            &with_el(ATTR_JS),
            vec![json!(el.handle), json!(name)],
            false,
        )?;
        Ok(v.as_str().map(String::from))
    }

    fn failure_scene(&mut self, dir: &Path) -> Vec<Artifact> {
        self.process();
        let mut out = vec![];
        let mut save = |label: &str, file: &str, content: String| {
            if !content.is_empty() && crate::fsx::write(dir.join(file), content.as_bytes()).is_ok()
            {
                out.push(Artifact {
                    label: label.into(),
                    file: file.into(),
                });
            }
        };
        let html = self
            .eval("document.documentElement ? document.documentElement.outerHTML : ''")
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        save(
            "页面 HTML",
            "page.html",
            html.chars().take(2_000_000).collect(),
        );
        let outline = self
            .call("Accessibility.getFullAXTree", json!({}))
            .map(|t| ax_outline(&t))
            .unwrap_or_default();
        save("无障碍树", "accessibility.txt", outline);
        save("控制台", "console.txt", self.console.join("\n"));
        save("网络请求", "network.txt", self.network.join("\n"));
        out
    }

    fn environment(&mut self) -> Vec<(String, String)> {
        let mut env = vec![
            ("浏览器".into(), self.b.product.replace('/', " ")),
            ("模式".into(), self.b.mode()),
            (
                "视口".into(),
                format!("{}×{}", self.viewport.0, self.viewport.1),
            ),
            ("User-Agent".into(), self.b.user_agent.clone()),
            (
                "系统".into(),
                format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            ),
        ];
        if let Some(p) = self.b.proxy_note() {
            env.insert(2, ("代理".into(), p));
        }
        env
    }

    fn take_notes(&mut self) -> Vec<String> {
        self.process();
        std::mem::take(&mut self.notes)
    }
}

fn explain_net_error(e: &str) -> &'static str {
    match e {
        "net::ERR_CONNECTION_REFUSED" => "（服务没有启动，或端口不对）",
        "net::ERR_NAME_NOT_RESOLVED" => "（域名解析失败）",
        "net::ERR_CERT_AUTHORITY_INVALID"
        | "net::ERR_CERT_COMMON_NAME_INVALID"
        | "net::ERR_CERT_DATE_INVALID" => "（证书不受信任）",
        "net::ERR_CONNECTION_TIMED_OUT" | "net::ERR_TIMED_OUT" => "（连接超时）",
        _ => "",
    }
}

/// 远程浏览器访问不到本机地址：给出改法
fn remote_hint(target: &str) -> &'static str {
    let host = target
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(target)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
    let host = if host.starts_with('[') {
        host.split(']')
            .next()
            .unwrap_or(host)
            .trim_start_matches('[')
    } else {
        host.split(':').next().unwrap_or(host)
    };
    if target.starts_with("file:") {
        "。远程浏览器打不开本机文件：把页面放到它能访问的地址上"
    } else if host == "localhost" || host == "::1" || host.starts_with("127.") || host == "0.0.0.0"
    {
        "。远程浏览器里的 localhost 是远程那台机器：改用本机的局域网地址（浏览器在本机 Docker 里时用 host.docker.internal）"
    } else {
        ""
    }
}

/// 无障碍树的缩进文本：`button "登录"`，只列有意义的节点
pub fn ax_outline(tree: &Value) -> String {
    let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
    let by_id: std::collections::HashMap<&str, &Value> = nodes
        .iter()
        .filter_map(|n| n["nodeId"].as_str().map(|id| (id, n)))
        .collect();
    let mut out = String::new();
    fn walk(
        id: &str,
        depth: usize,
        by_id: &std::collections::HashMap<&str, &Value>,
        out: &mut String,
    ) {
        let Some(n) = by_id.get(id) else { return };
        let role = n["role"]["value"].as_str().unwrap_or_default();
        let name = n["name"]["value"].as_str().unwrap_or_default();
        let ignored = n["ignored"].as_bool().unwrap_or(false);
        let shown = !ignored
            && !matches!(
                role,
                "generic" | "none" | "InlineTextBox" | "LineBreak" | ""
            )
            && !(role == "StaticText" && name.trim().is_empty());
        let next = if shown {
            let mut line = format!("{}{role}", "  ".repeat(depth));
            if !name.is_empty() {
                line.push_str(&format!(
                    " \"{}\"",
                    name.chars()
                        .take(120)
                        .collect::<String>()
                        .replace('\n', " ")
                ));
            }
            for p in n["properties"].as_array().into_iter().flatten() {
                let k = p["name"].as_str().unwrap_or_default();
                if matches!(
                    k,
                    "disabled"
                        | "checked"
                        | "expanded"
                        | "selected"
                        | "focused"
                        | "required"
                        | "invalid"
                ) && p["value"]["value"] != json!(false)
                {
                    line.push_str(&format!(" [{k}]"));
                }
            }
            out.push_str(&line);
            out.push('\n');
            depth + 1
        } else {
            depth
        };
        for c in n["childIds"].as_array().into_iter().flatten() {
            if let Some(c) = c.as_str() {
                walk(c, next, by_id, out);
            }
        }
    }
    if let Some(root) = nodes.first().and_then(|n| n["nodeId"].as_str()) {
        walk(root, 0, &by_id, &mut out);
    }
    out
}

const SCROLL_GROUP: &str = "rb-scroll";

/// 主文档里可滚的元素。文档滚动根始终算一个，其余要在某个方向上真的溢出来。
const SCROLL_LIST_EXPR: &str = r#"(function(){
  const view = document.scrollingElement || document.documentElement;
  const seen = new Set();
  const els = [];
  const consider = (el, isDoc) => {
    if (!el || seen.has(el)) return;
    if (!(el.clientWidth > 0 && el.clientHeight > 0)) return;
    const overflow = el.scrollHeight - el.clientHeight > 1 || el.scrollWidth - el.clientWidth > 1;
    if (!isDoc && !overflow) return;
    seen.add(el);
    els.push(el);
  };
  consider(view, true);
  for (const el of document.querySelectorAll('*')) consider(el, el === view);
  return els;
})()"#;

const SCROLL_METRICS_JS: &str = r#"function(){
  const view = document.scrollingElement || document.documentElement;
  return this.map(el => {
    const r = el.getBoundingClientRect();
    const x1 = Math.max(r.left, 0), y1 = Math.max(r.top, 0);
    const x2 = Math.min(r.right, innerWidth), y2 = Math.min(r.bottom, innerHeight);
    return {
      area: Math.max(0, x2 - x1) * Math.max(0, y2 - y1),
      clientW: el.clientWidth,
      clientH: el.clientHeight,
      scrollW: el.scrollWidth,
      scrollH: el.scrollHeight,
      scrollLeft: el.scrollLeft,
      scrollTop: el.scrollTop,
      document: el === view
    };
  });
}"#;

/// 只读滚动前的轴和容器中心，先不 scrollBy。
const SCROLL_PLACE_JS: &str = r#"function(i, axis){
  const el = this[i];
  if (!el) return { err: '滚动容器已经不在了' };
  const before = axis === 'x'
    ? { offset: el.scrollLeft, extent: el.scrollWidth }
    : { offset: el.scrollTop, extent: el.scrollHeight };
  const r = el.getBoundingClientRect();
  const x1 = Math.max(r.left, 1), y1 = Math.max(r.top, 1);
  const x2 = Math.min(r.right, innerWidth - 1), y2 = Math.min(r.bottom, innerHeight - 1);
  let x, y;
  if (x2 > x1 && y2 > y1) { x = (x1 + x2) / 2; y = (y1 + y2) / 2; }
  else {
    x = Math.min(Math.max(r.left + r.width / 2, 1), innerWidth - 1);
    y = Math.min(Math.max(r.top + r.height / 2, 1), innerHeight - 1);
  }
  return { before, x, y };
}"#;

const SCROLL_BY_JS: &str = r#"function(i, dx, dy, axis){
  const el = this[i];
  if (!el) return { err: '滚动容器已经不在了' };
  const read = () => axis === 'x'
    ? { offset: el.scrollLeft, extent: el.scrollWidth }
    : { offset: el.scrollTop, extent: el.scrollHeight };
  const before = read();
  el.scrollBy({ left: dx, top: dy, behavior: 'instant' });
  const r = el.getBoundingClientRect();
  const x1 = Math.max(r.left, 1), y1 = Math.max(r.top, 1);
  const x2 = Math.min(r.right, innerWidth - 1), y2 = Math.min(r.bottom, innerHeight - 1);
  let x, y;
  if (x2 > x1 && y2 > y1) { x = (x1 + x2) / 2; y = (y1 + y2) / 2; }
  else {
    x = Math.min(Math.max(r.left + r.width / 2, 1), innerWidth - 1);
    y = Math.min(Math.max(r.top + r.height / 2, 1), innerHeight - 1);
  }
  return { before, x, y };
}"#;

const SCROLL_READ_JS: &str = r#"function(i, axis){
  const el = this[i];
  if (!el) return { err: '滚动容器已经不在了' };
  return axis === 'x'
    ? { offset: el.scrollLeft, extent: el.scrollWidth }
    : { offset: el.scrollTop, extent: el.scrollHeight };
}"#;

/// 一个可滚容器的度量。`area` 是可见客户区面积。
#[derive(Debug, Clone, Copy)]
pub struct ScrollerCand {
    pub area: f64,
    pub client_w: f64,
    pub client_h: f64,
    pub scroll_w: f64,
    pub scroll_h: f64,
    pub scroll_left: f64,
    pub scroll_top: f64,
    pub document: bool,
}

/// `(dScrollLeft, dScrollTop)`。位移是客户边的 70%，至少 40 CSS 像素；`client <= 0` 时按 40。
/// up / left 为正（scrollTop / scrollLeft 增大），down / right 为负。
pub fn scroll_delta(direction: &str, client: f64) -> Result<(f64, f64)> {
    let client = if client <= 0.0 { 40.0 } else { client };
    let mag = (client * 0.7).max(40.0);
    match direction {
        "up" => Ok((0.0, mag)),
        "down" => Ok((0.0, -mag)),
        "left" => Ok((mag, 0.0)),
        "right" => Ok((-mag, 0.0)),
        other => bail!("scroll 写 up / down / left / right（手指移动的方向），不认识 {other}"),
    }
}

/// 滚轮已经让该轴走过 `wheeled`。还要 `scrollBy` 的量，使净变化等于 `want`（差不到 0.5px 就不再补）。
pub fn scroll_remainder(want: f64, wheeled: f64) -> f64 {
    let gap = want - wheeled;
    if gap.abs() < 0.5 {
        0.0
    } else {
        gap
    }
}

/// 偏移和可滚总长度的差都小于 0.5px，这一下等于没滚。
pub fn scroll_stuck(before: ScrollTick, after: ScrollTick) -> bool {
    (before.offset - after.offset).abs() < 0.5 && (before.extent - after.extent).abs() < 0.5
}

fn can_move(c: &ScrollerCand, direction: &str) -> bool {
    match direction {
        "up" => c.scroll_h - c.client_h - c.scroll_top > 1.0,
        "down" => c.scroll_top > 1.0,
        "left" => c.scroll_w - c.client_w - c.scroll_left > 1.0,
        "right" => c.scroll_left > 1.0,
        _ => false,
    }
}

fn eligible(c: &ScrollerCand) -> bool {
    c.client_w > 0.0
        && c.client_h > 0.0
        && (c.document || c.scroll_h - c.client_h > 1.0 || c.scroll_w - c.client_w > 1.0)
}

/// 还能往这个方向滚的里面，可见面积最大的那个；都滚不动就仍取面积最大的。
pub fn pick_scroller(cands: &[ScrollerCand], direction: &str) -> Option<usize> {
    let eligible: Vec<usize> = cands
        .iter()
        .enumerate()
        .filter(|(_, c)| eligible(c))
        .map(|(i, _)| i)
        .collect();
    if eligible.is_empty() {
        return None;
    }
    let movable: Vec<usize> = eligible
        .iter()
        .copied()
        .filter(|&i| can_move(&cands[i], direction))
        .collect();
    let pool: &[usize] = if movable.is_empty() {
        &eligible
    } else {
        &movable
    };
    pool.iter().copied().reduce(|best, i| {
        if cands[i].area > cands[best].area {
            i
        } else {
            best
        }
    })
}

fn scroller_cands(v: &Value) -> Vec<ScrollerCand> {
    let Some(arr) = v.as_array() else {
        return vec![];
    };
    arr.iter()
        .map(|item| ScrollerCand {
            area: item["area"].as_f64().unwrap_or(0.0),
            client_w: item["clientW"].as_f64().unwrap_or(0.0),
            client_h: item["clientH"].as_f64().unwrap_or(0.0),
            scroll_w: item["scrollW"].as_f64().unwrap_or(0.0),
            scroll_h: item["scrollH"].as_f64().unwrap_or(0.0),
            scroll_left: item["scrollLeft"].as_f64().unwrap_or(0.0),
            scroll_top: item["scrollTop"].as_f64().unwrap_or(0.0),
            document: item["document"].as_bool().unwrap_or(false),
        })
        .collect()
}

/// 本用例里的一个标签页候选。`seq` 是创建顺序，越大越新。主标签不是「新标签」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabCand {
    pub id: String,
    pub seq: u64,
    pub alive: bool,
    pub is_main: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabChoice {
    Switch(String),
    Wait,
    AlreadyLatest,
}

/// 切到创建顺序最新、仍活着、且不是主标签的那个。没有则等；当前已是最新则继续等更新的。
pub fn select_new_tab(tabs: &[TabCand], current: &str) -> TabChoice {
    let mut newest: Option<&TabCand> = None;
    for t in tabs {
        if !t.alive || t.is_main {
            continue;
        }
        if newest.map(|n| t.seq > n.seq).unwrap_or(true) {
            newest = Some(t);
        }
    }
    match newest {
        None => TabChoice::Wait,
        Some(t) if t.id == current => TabChoice::AlreadyLatest,
        Some(t) => TabChoice::Switch(t.id.clone()),
    }
}

/// iframe 的 name / 元素 id / 文档标题 / url。主框架（没有 parent）不参与。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameCand {
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub url: String,
    pub title: String,
    pub element_id: String,
}

/// 命中一个返回 frame id；零个 `Ok(None)`；多个立即失败，文案含 `iframe`。
pub fn match_frames(frames: &[FrameCand], query: &str) -> Result<Option<String>> {
    let hits: Vec<&FrameCand> = frames
        .iter()
        .filter(|f| {
            f.parent_id.is_some()
                && (super::ui::text_matches(&f.name, query, false)
                    || super::ui::text_matches(&f.element_id, query, false)
                    || super::ui::text_matches(&f.title, query, false)
                    || super::ui::text_matches(&f.url, query, false))
        })
        .collect();
    match hits.len() {
        0 => Ok(None),
        1 => Ok(Some(hits[0].id.clone())),
        n => bail!("找到 {n} 个 iframe 符合「{query}」：把 frame 写得更具体"),
    }
}

/// 从外到内每一级 iframe 在父视口的左上角，再加上元素在所在框架视口里的点。
pub fn viewport_point(origins: &[(f64, f64)], point: (f64, f64)) -> (f64, f64) {
    let (ox, oy) = origins
        .iter()
        .fold((0.0, 0.0), |(x, y), (a, b)| (x + a, y + b));
    (ox + point.0, oy + point.1)
}

/// 主文档不传 `frameId`；指定了 iframe 才带。
pub fn ax_query(frame_id: Option<&str>) -> Value {
    match frame_id {
        Some(id) => json!({ "frameId": id }),
        None => json!({}),
    }
}

fn flatten_frame_tree(node: &Value, out: &mut Vec<RawFrame>) {
    let frame = &node["frame"];
    let id = frame["id"].as_str().unwrap_or("").to_string();
    if id.is_empty() {
        return;
    }
    out.push(RawFrame {
        id: id.clone(),
        parent_id: frame["parentId"].as_str().map(str::to_string),
        name: frame["name"].as_str().unwrap_or("").to_string(),
        url: frame["url"].as_str().unwrap_or("").to_string(),
    });
    for child in node["childFrames"].as_array().into_iter().flatten() {
        flatten_frame_tree(child, out);
    }
}

/// 从外到内。任何一级没有左上角就失败，调用方改成「没有找到 iframe」再等。
fn origins_of(frames: &[LiveFrame], id: &str) -> Result<Vec<(f64, f64)>> {
    let mut chain = vec![];
    let mut cur = id.to_string();
    for _ in 0..16 {
        let Some(f) = frames.iter().find(|f| f.id == cur) else {
            break;
        };
        if f.parent_id.is_none() {
            break;
        }
        let Some(origin) = f.origin else {
            bail!("iframe 的位置读不到");
        };
        chain.push(origin);
        cur = f.parent_id.clone().unwrap_or_default();
    }
    chain.reverse();
    Ok(chain)
}

fn tick_of(v: &Value) -> Result<ScrollTick> {
    Ok(ScrollTick {
        offset: v["offset"].as_f64().context("滚动刻度没有 offset")?,
        extent: v["extent"].as_f64().context("滚动刻度没有 extent")?,
    })
}

/// until / untilMore 的卡住计数。只写方向时不累计。
#[derive(Debug)]
pub struct ScrollChase {
    run: u32,
    watch: bool,
}

impl ScrollChase {
    pub fn direction_only() -> Self {
        Self {
            run: 0,
            watch: false,
        }
    }

    pub fn until() -> Self {
        Self {
            run: 0,
            watch: true,
        }
    }

    /// 连续两次轴和总长度都没变 → `已经滚到底`
    pub fn note(&mut self, before: ScrollTick, after: ScrollTick) -> Result<()> {
        if !self.watch {
            return Ok(());
        }
        if scroll_stuck(before, after) {
            self.run += 1;
            if self.run >= 2 {
                bail!("已经滚到底");
            }
        } else {
            self.run = 0;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// 真机：有头 Chrome。`cargo test -p codebaby-core --lib fit_window -- --ignored`
    #[test]
    #[ignore = "需要本机 Chrome 和图形界面"]
    fn fit_window_places_headed_window() {
        use super::super::cdp::Browser;
        use super::super::proxy::ProxyPolicy;
        let Ok(path) = find_browser(None) else {
            eprintln!("跳过：没有找到 Chrome");
            return;
        };
        let mut b = Browser::launch(&path, &ProxyPolicy::Off, true, Duration::from_secs(30))
            .expect("启动有头 Chrome");
        assert!(b.pid().is_some());
        let mut page = WebPage::open(&mut b, (1280, 800), Duration::from_secs(30)).unwrap();
        let fit = page.fit_window((800, 600), (0, 0)).unwrap();
        assert!(fit.window.width >= 800, "{fit:?}");
        page.call("Emulation.clearDeviceMetricsOverride", json!({}))
            .unwrap();
        let m = page.read_metrics().unwrap();
        assert_eq!((m.inner_w, m.inner_h), (800.0, 600.0), "{m:?}");
        assert!(!fit.clamped, "{fit:?}");
        let (ox, oy) = fit.content_origin;
        assert!(ox >= fit.window.left as f64, "{fit:?}");
        // 内容区在外框内、标签栏 / 地址栏之下
        assert!(oy > fit.window.top as f64, "{fit:?}");
        // 内容区原点与实测几何一致：外框宽 - 内容宽 = 两侧边框；顶部偏移 = 外框高 - 内容高 - 边框
        assert_eq!(content_origin(&m), fit.content_origin, "{m:?} {fit:?}");
        assert_eq!(fit.content_size, (800.0, 600.0), "{fit:?}");
        assert_eq!(
            fit.content_origin.1 - fit.window.top as f64,
            m.outer_h - m.inner_h - (m.outer_w - m.inner_w) / 2.0,
            "{m:?}"
        );
        // 说明：fit_window 清除模拟后任一步失败也会恢复项目视口模拟（错误路径需真机故障注入，这里不覆盖）
        let again = page.fit_window((800, 600), (0, 0)).unwrap();
        assert_eq!(fit, again);
        page.bring_to_front().unwrap();
    }

    /// 非录屏模式的视口模拟与此前逐字相同（设备像素比 1）；录屏模式不模拟
    #[test]
    fn metrics_override_only_outside_recording() {
        assert_eq!(
            metrics_override((1280, 800), false),
            Some(json!({ "width": 1280, "height": 800, "deviceScaleFactor": 1, "mobile": false }))
        );
        assert_eq!(metrics_override((1280, 800), true), None);
    }

    /// 无头 Chrome（不碰屏幕）；本机没有 Chrome 时跳过
    fn headless_browser() -> Option<crate::engine::cdp::Browser> {
        use crate::engine::cdp::Browser;
        use crate::engine::proxy::ProxyPolicy;
        let Ok(path) = find_browser(None) else {
            eprintln!("跳过：没有找到 Chrome");
            return None;
        };
        Some(
            Browser::launch(&path, &ProxyPolicy::Off, false, Duration::from_secs(30))
                .expect("启动无头 Chrome"),
        )
    }

    /// 测试页三种形态：输入框直接在文档里、在 open Shadow DOM 里、页面带严格 CSP（style-src 只放行带 nonce 的样式）
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Shape {
        Plain,
        Shadow,
        Csp,
    }

    /// 黄底橙字的大号文本框 #pin（光标透明、无外框，截图只随文字变）与一个下拉框 #sel
    fn secret_page(shape: Shape) -> String {
        let css = "input,select{position:absolute;left:20px;font:32px monospace;color:#ff8000;background:#ffff00;caret-color:transparent;border:0;outline:none;width:420px;height:60px;padding:0 10px}#pin{top:20px}#sel{top:120px}";
        let fields = "<input id=pin><select id=sel><option>普通</option><option>PIN-424242</option></select>";
        let html = match shape {
            Shape::Plain => format!("<html><head><style>{css}</style></head><body>{fields}</body></html>"),
            Shape::Shadow => format!(
                "<html><body><div id=host></div><script>document.getElementById('host').attachShadow({{mode:'open'}}).innerHTML = \"<style>{css}</style>{fields}\";</script></body></html>"
            ),
            Shape::Csp => format!(
                "<html><head><meta http-equiv=\"Content-Security-Policy\" content=\"style-src 'nonce-t1'\"><style nonce=t1>{css}</style></head><body>{fields}</body></html>"
            ),
        };
        format!(
            "data:text/html;charset=utf-8,{}",
            html.replace('%', "%25").replace('#', "%23")
        )
    }

    /// 页面里按形态取到元素的表达式
    fn el_expr(id: &str) -> String {
        format!("(document.getElementById('host') ? document.getElementById('host').shadowRoot : document).getElementById('{id}')")
    }

    fn css_id(id: &str) -> Locator {
        Locator {
            css: Some(format!("#{id}")),
            ..Default::default()
        }
    }

    fn find_one(page: &mut WebPage, id: &str) -> Element {
        let mut els = page.find(&css_id(id)).unwrap();
        assert_eq!(els.len(), 1, "#{id}");
        els.remove(0)
    }

    fn text_security(page: &mut WebPage, id: &str) -> String {
        page.eval(&format!(
            "getComputedStyle({}).getPropertyValue('-webkit-text-security')",
            el_expr(id)
        ))
        .unwrap()
        .as_str()
        .unwrap_or_default()
        .to_string()
    }

    /// 输入框区域的截图像素（RGB）
    fn shot_of(page: &mut WebPage, el: &Element) -> Vec<u8> {
        let shot = page.screenshot().unwrap();
        let img = image::load_from_memory(&shot.bytes).unwrap().to_rgb8();
        let k = shot.scale;
        let (x, y) = ((el.rect.x * k) as u32, (el.rect.y * k) as u32);
        let (w, h) = ((el.rect.w * k) as u32, (el.rect.h * k) as u32);
        image::imageops::crop_imm(&img, x, y, w, h)
            .to_image()
            .into_raw()
    }

    /// 橙色文字像素个数（与黄底、白底都区分得开）
    fn orange_px(rgb: &[u8]) -> usize {
        rgb.chunks(3)
            .filter(|p| p[0] > 200 && (90..=190).contains(&p[1]) && p[2] < 90)
            .count()
    }

    const PIN: &str = "PIN-424242";
    const DUMMY: &str = "QXZ-919191";

    /// 审查 C1 / I2：三种页面上，录屏模式填写 secret 后计算样式为 disc，截图里输入框区域与填入内容无关
    /// （填 PIN 与填等长的另一串，像素完全相同）——明文没有绘制；对照：非录屏模式两张截图不同（明文可见，
    /// 判据确实能看出字形），且页面上没有任何保护痕迹（行为与不录屏时一致）。重测能穿透 Shadow DOM 拿到位置
    #[test]
    fn recording_protection_hides_plaintext_on_plain_shadow_and_csp_pages() {
        let Some(mut b) = headless_browser() else {
            return;
        };
        for shape in [Shape::Plain, Shape::Shadow, Shape::Csp] {
            let url = secret_page(shape);
            // 非录屏模式（对照）：不加保护、不碰页面，明文按字形绘制
            let (plain_pin, plain_dummy) = {
                let mut page = WebPage::open(&mut b, (1280, 800), Duration::from_secs(30)).unwrap();
                page.goto(&url).unwrap();
                let styles = page
                    .eval("document.querySelectorAll('style').length")
                    .unwrap();
                let el = find_one(&mut page, "pin");
                let err = page.protect_secret(&el, true).unwrap_err();
                assert!(
                    format!("{err:#}").contains("不在录屏模式"),
                    "{shape:?} {err:#}"
                );
                assert!(page.secret_rects().is_none(), "{shape:?}");
                page.fill(&el, PIN).unwrap();
                assert_eq!(text_security(&mut page, "pin"), "none", "{shape:?}");
                assert_eq!(
                    page.eval(&format!("{}.getAttribute('style')", el_expr("pin")))
                        .unwrap(),
                    Value::Null,
                    "{shape:?}"
                );
                assert_eq!(
                    page.eval("document.querySelectorAll('style').length")
                        .unwrap(),
                    styles,
                    "{shape:?}"
                );
                let a = shot_of(&mut page, &el);
                let el = find_one(&mut page, "pin");
                page.fill(&el, DUMMY).unwrap();
                (a, shot_of(&mut page, &el))
            };
            assert!(orange_px(&plain_pin) > 200, "{shape:?}：截图里应有橙色文字");
            assert_ne!(
                plain_pin, plain_dummy,
                "{shape:?}：明文时截图随内容变化（判据有效）"
            );

            // 录屏模式：先保护再填写
            let mut page = WebPage::open(&mut b, (1280, 800), Duration::from_secs(30)).unwrap();
            page.goto(&url).unwrap();
            page.use_native_metrics().unwrap();
            if shape != Shape::Plain {
                // 肯定对照：旧做法（文档级注入 <style>）在这两种页面上不生效
                let old = page
                    .eval(&format!(
                        "(() => {{ const s = document.createElement('style'); s.textContent = '#pin{{-webkit-text-security:disc}}'; document.head.appendChild(s); const v = getComputedStyle({}).getPropertyValue('-webkit-text-security'); s.remove(); return v; }})()",
                        el_expr("pin")
                    ))
                    .unwrap();
                assert_eq!(old, json!("none"), "{shape:?}：文档级样式本应进不去");
            }
            let el = find_one(&mut page, "pin");
            assert_eq!(page.protect_secret(&el, true).unwrap(), 0, "{shape:?}");
            page.fill(&el, PIN).unwrap();
            assert_eq!(text_security(&mut page, "pin"), "disc", "{shape:?}");
            let rec_pin = shot_of(&mut page, &el);
            let el = find_one(&mut page, "pin");
            page.fill(&el, DUMMY).unwrap();
            let rec_dummy = shot_of(&mut page, &el);
            assert!(
                orange_px(&rec_pin) > 50,
                "{shape:?}：圆点应可见（截图确实拍到了输入框内容）"
            );
            assert_eq!(
                rec_pin, rec_dummy,
                "{shape:?}：录屏模式截图不随内容变化（明文没有绘制）"
            );
            assert_ne!(rec_pin, plain_pin, "{shape:?}");
            // select 同一套标记：只跟踪位置，不改样式
            let sel = find_one(&mut page, "sel");
            assert_eq!(page.protect_secret(&sel, false).unwrap(), 1, "{shape:?}");
            assert_eq!(text_security(&mut page, "sel"), "none", "{shape:?}");
            let rects = page.secret_rects().unwrap().unwrap();
            assert_eq!(rects.len(), 2, "{shape:?}");
            for ((id, pos), want) in rects.into_iter().zip([el.rect, sel.rect]) {
                let SecretPos::At(r) = pos else {
                    panic!("{shape:?} #{id}: {pos:?}")
                };
                assert!(
                    (r.x - want.x).abs() < 1.0 && (r.y - want.y).abs() < 1.0,
                    "{shape:?} #{id}: {r:?} vs {want:?}"
                );
            }
        }
    }

    /// D14 ②③（审查 C1 / m4 / 复审 N2）：同一文档里节点被移出 → 重测报错（页面可能重建了输入框）；
    /// 填写后跳转 → Gone（不判失败）；页面去掉了圆点保护 → 重测报错；
    /// 页面让 CSSOM 写入失效（模拟保护失败）→ 登记报错（调用方按 mask_failed 处理）
    #[test]
    fn secret_tracking_distinguishes_gone_from_lost_protection() {
        let Some(mut b) = headless_browser() else {
            return;
        };
        let url = secret_page(Shape::Plain);
        let mut page = WebPage::open(&mut b, (1280, 800), Duration::from_secs(30)).unwrap();
        page.goto(&url).unwrap();
        page.use_native_metrics().unwrap();
        let el = find_one(&mut page, "pin");
        page.protect_secret(&el, true).unwrap();
        page.fill(&el, PIN).unwrap();
        // 页面脚本去掉了保护：重测报错
        page.eval(&format!(
            "{}.style.removeProperty('-webkit-text-security')",
            el_expr("pin")
        ))
        .unwrap();
        let err = page.secret_rects().unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("圆点"), "{err:#}");
        // 同一文档里节点被移出（例如页面重建输入框）：重测报错，不当作离开页面
        page.eval(&format!(
            "{}.style.setProperty('-webkit-text-security','disc','important'); {}.remove()",
            el_expr("pin"),
            el_expr("pin")
        ))
        .unwrap();
        let err = page.secret_rects().unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("移出了文档"), "{err:#}");

        // 填写后跳转到另一个文档：句柄失效但能确认文档已替换 → Gone
        page.goto(&url).unwrap();
        let el = find_one(&mut page, "pin");
        assert_eq!(page.protect_secret(&el, true).unwrap(), 1);
        page.fill(&el, PIN).unwrap();
        page.goto(&secret_page(Shape::Csp)).unwrap();
        assert_eq!(
            page.secret_rects().unwrap().unwrap(),
            vec![(0, SecretPos::Gone), (1, SecretPos::Gone)]
        );

        // 模拟保护失败：页面让 CSSOM 写入失效，读回的计算样式不是 disc → 登记报错，不分配标记号
        page.goto(&url).unwrap();
        page.eval("CSSStyleDeclaration.prototype.setProperty = function(){}")
            .unwrap();
        let el = find_one(&mut page, "pin");
        let err = page.protect_secret(&el, true).unwrap_err();
        assert!(format!("{err:#}").contains("圆点"), "{err:#}");
        assert_eq!(page.secrets.len(), 2);
    }

    /// 审查 m9：录屏没能开始时撤销录屏模式，恢复项目视口模拟（与不录屏时一致）
    #[test]
    fn emulated_metrics_restore_project_viewport() {
        let Some(mut b) = headless_browser() else {
            return;
        };
        let mut page = WebPage::open(&mut b, (1234, 567), Duration::from_secs(30)).unwrap();
        // 视口变化要等一两帧才反映到 innerWidth：最多等 2 秒
        let size_is = |p: &mut WebPage, want: bool| {
            for _ in 0..40 {
                let v = p
                    .eval("new Promise(r => requestAnimationFrame(() => r([innerWidth, innerHeight])))")
                    .unwrap();
                if (v == json!([1234, 567])) == want {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        };
        assert!(size_is(&mut page, true));
        page.use_native_metrics().unwrap();
        assert!(size_is(&mut page, false), "录屏模式不模拟视口");
        page.use_emulated_metrics().unwrap();
        assert!(size_is(&mut page, true), "恢复项目视口模拟");
    }

    /// 截图请求参数：两种模式相同、逐字不变，录屏模式不带任何缩放参数
    #[test]
    fn screenshot_params_have_no_scaling_in_any_mode() {
        let p = screenshot_params();
        // 非录屏模式与此前逐字相同；录屏模式用的是同一个参数，没有 clip / scale / captureBeyondViewport 等
        assert_eq!(p, json!({ "format": "png" }));
        let text = p.to_string();
        for k in ["clip", "scale", "captureBeyondViewport", "fromSurface"] {
            assert!(!text.contains(k), "{k}");
        }
    }

    /// 截图坐标倍数：非录屏恒为 1（模拟了设备像素比 1）；录屏为设备像素比，读不到或非正按 1
    #[test]
    fn shot_scale_follows_device_pixel_ratio_only_when_native() {
        assert_eq!(shot_scale(false, None), 1.0);
        assert_eq!(shot_scale(false, Some(2.0)), 1.0);
        assert_eq!(shot_scale(true, Some(2.0)), 2.0);
        assert_eq!(shot_scale(true, Some(1.5)), 1.5);
        assert_eq!(shot_scale(true, None), 1.0);
        assert_eq!(shot_scale(true, Some(0.0)), 1.0);
    }

    /// 真机（Task 10 修复轮根因实验的回归版）：有头窗口在 20 次截图期间以 30 fps 录屏（只取 64×44 灰度，
    /// 不落盘），统计「只持续一帧的闪烁」。默认模式（模拟设备像素比 1）应能复现闪烁——这是判据有效的肯定对照；
    /// 录屏模式（`use_native_metrics`，截图不带任何缩放参数）必须为 0。
    /// `cargo test --release -p codebaby-core --lib native_screenshots -- --ignored --nocapture`
    #[test]
    #[ignore = "真机：需要 macOS、屏幕录制权限、Chrome、ffmpeg"]
    fn native_screenshots_do_not_flash_recorded_window() {
        use super::super::cdp::Browser;
        use super::super::proxy::ProxyPolicy;
        use crate::video::{ffmpeg, screen, PtRect};
        use std::io::{Read, Write};
        let skip = |why: &str| eprintln!("跳过：{why}");
        let Ok(path) = find_browser(None) else {
            return skip("没有找到 Chrome");
        };
        let Ok(ff) = ffmpeg::locate() else {
            return skip("找不到 ffmpeg");
        };
        let Some((device, _)) = ffmpeg::probe(&ff)
            .ok()
            .and_then(|c| ffmpeg::pick_screen(&c))
        else {
            return skip("ffmpeg 没有可录制的屏幕");
        };
        let Some(display) = screen::main_display() else {
            return skip("读不到主显示器");
        };
        if screen::screen_capture_allowed() != Some(true) {
            return skip("没有屏幕录制权限");
        }
        /// 测试结束（含 panic）时强杀录屏的 ffmpeg
        struct Kill(u32);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &self.0.to_string()])
                    .status();
            }
        }
        const W: usize = 64;
        const H: usize = 44;
        let html = "<html><body style='margin:0;background:%23fff'><div style='position:absolute;left:640px;top:400px;width:600px;height:360px;background:%23ff00ff'></div><div style='position:absolute;left:20px;top:20px;width:300px;height:200px;background:%2300ff00'></div></body></html>";
        let mut flashes = vec![];
        for native in [false, true] {
            let mut b = Browser::launch(&path, &ProxyPolicy::Off, true, Duration::from_secs(30))
                .expect("启动有头 Chrome");
            let mut page = WebPage::open(&mut b, (1280, 800), Duration::from_secs(30)).unwrap();
            page.goto(&format!("data:text/html,{html}")).unwrap();
            if native {
                page.use_native_metrics().unwrap();
            }
            let fit = page.fit_window((1280, 800), (0, 0)).unwrap();
            page.bring_to_front().unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let w = fit.window;
            let crop = screen::crop_px(
                PtRect {
                    x: w.left as f64,
                    y: w.top as f64,
                    w: w.width as f64,
                    h: w.height as f64,
                },
                &display,
            )
            .expect("窗口在主显示器内");
            let mut child = std::process::Command::new(&ff)
                .args(["-hide_banner", "-loglevel", "error", "-f", "avfoundation"])
                .args(["-capture_cursor", "0", "-framerate", "30", "-i"])
                .arg(format!("{device}:none"))
                .arg("-vf")
                .arg(format!(
                    "crop={}:{}:{}:{},scale={W}:{H},format=gray",
                    crop.w, crop.h, crop.x, crop.y
                ))
                // 输出必须定帧率并限时：rawvideo 没有时间戳，不定 -r 时按输入时间基（微秒）补帧，帧数暴增
                .args(["-r", "30", "-t", "20", "-f", "rawvideo", "-"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("启动 ffmpeg");
            let _kill = Kill(child.id());
            let mut out = child.stdout.take().unwrap();
            let reader = std::thread::spawn(move || {
                let mut buf = vec![];
                let _ = out.read_to_end(&mut buf);
                buf
            });
            std::thread::sleep(Duration::from_millis(1500));
            let mut sizes = vec![];
            for _ in 0..20 {
                page.bring_to_front().unwrap();
                let shot = page.screenshot().unwrap();
                let img = image::load_from_memory(&shot.bytes).unwrap();
                sizes.push((img.width(), img.height(), shot.scale));
                std::thread::sleep(Duration::from_millis(300));
            }
            std::thread::sleep(Duration::from_millis(500));
            child.stdin.as_mut().unwrap().write_all(b"q").unwrap();
            child.wait().unwrap();
            let raw = reader.join().unwrap();
            let frames: Vec<&[u8]> = raw
                .as_chunks::<{ W * H }>()
                .0
                .iter()
                .map(|c| c.as_slice())
                .collect();
            let d = |a: &[u8], b: &[u8]| {
                a.iter()
                    .zip(b)
                    .map(|(x, y)| x.abs_diff(*y) as f64)
                    .sum::<f64>()
                    / (W * H) as f64
            };
            let n = (1..frames.len().saturating_sub(1))
                .filter(|&k| {
                    d(frames[k], frames[k - 1]) > 8.0
                        && d(frames[k], frames[k + 1]) > 8.0
                        && d(frames[k - 1], frames[k + 1]) < 3.0
                })
                .count();
            println!(
                "FLASH native={native} frames={} one_frame_flashes={n} shot={:?}",
                frames.len(),
                sizes[0]
            );
            flashes.push((n, sizes));
        }
        assert!(
            flashes[0].0 > 0,
            "对照失败：默认模式没有复现闪烁，判据可能失效"
        );
        assert_eq!(flashes[1].0, 0, "录屏模式仍有闪烁");
        // 录屏模式的截图是原生设备像素比的图，尺寸 = 视口 × 坐标倍数
        let native_sizes = &flashes[1].1;
        assert!(
            native_sizes
                .iter()
                .all(|s| s.0 as f64 == 1280.0 * s.2 && s.1 as f64 == 800.0 * s.2),
            "{native_sizes:?}"
        );
    }

    #[test]
    fn content_origin_without_border() {
        let m = ContentMetrics {
            screen_x: 0.0,
            screen_y: 0.0,
            outer_w: 800.0,
            outer_h: 700.0,
            inner_w: 800.0,
            inner_h: 600.0,
        };
        assert_eq!(content_origin(&m), (0.0, 100.0));
    }

    #[test]
    fn content_origin_with_border() {
        let m = ContentMetrics {
            screen_x: 10.0,
            screen_y: 25.0,
            outer_w: 816.0,
            outer_h: 700.0,
            inner_w: 800.0,
            inner_h: 600.0,
        };
        // 边框 8：x = 10 + 8，y = 25 + 700 - 600 - 8
        assert_eq!(content_origin(&m), (18.0, 117.0));
    }

    use super::*;

    #[test]
    fn keys_parse() {
        let (m, k, c, code, text) = key_event("Enter").unwrap();
        assert_eq!(
            (m, k.as_str(), c.as_str(), code, text.as_deref()),
            (0, "Enter", "Enter", 13, Some("\r"))
        );
        let (m, k, c, code, text) = key_event("Control+a").unwrap();
        assert_eq!(
            (m, k.as_str(), c.as_str(), code, text),
            (2, "a", "KeyA", 65, None)
        );
        assert_eq!(key_event("Shift+Tab").unwrap().0, 8);
        assert!(key_event("Hyper+x").is_err());
        assert!(key_event("Foo").is_err());
    }

    #[test]
    fn outline_lists_meaningful_nodes() {
        let tree = json!({ "nodes": [
            { "nodeId": "1", "role": { "value": "RootWebArea" }, "name": { "value": "登录" }, "childIds": ["2"] },
            { "nodeId": "2", "role": { "value": "generic" }, "childIds": ["3", "4"] },
            { "nodeId": "3", "role": { "value": "button" }, "name": { "value": "登录" }, "properties": [{ "name": "disabled", "value": { "value": true } }] },
            { "nodeId": "4", "role": { "value": "textbox" }, "name": { "value": "手机号" } }
        ]});
        assert_eq!(
            ax_outline(&tree),
            "RootWebArea \"登录\"\n  button \"登录\" [disabled]\n  textbox \"手机号\"\n"
        );
    }

    fn ax_rows() -> Value {
        json!({ "nodes": [
            { "nodeId": "root", "role": { "value": "RootWebArea" }, "name": { "value": "" }, "childIds": ["list"], "backendDOMNodeId": 1 },
            { "nodeId": "list", "role": { "value": "list" }, "name": { "value": "" }, "childIds": ["row1", "row2"], "backendDOMNodeId": 2 },
            { "nodeId": "row1", "role": { "value": "row" }, "name": { "value": "" }, "childIds": ["t1", "b1", "b1b", "ign"], "backendDOMNodeId": 3 },
            { "nodeId": "t1", "role": { "value": "StaticText" }, "name": { "value": "数学周练" }, "childIds": [], "backendDOMNodeId": 4 },
            { "nodeId": "b1", "role": { "value": "button" }, "name": { "value": "催收" }, "childIds": [], "backendDOMNodeId": 5 },
            { "nodeId": "b1b", "role": { "value": "button" }, "name": { "value": "催收" }, "childIds": [], "backendDOMNodeId": 6 },
            { "nodeId": "ign", "ignored": true, "role": { "value": "button" }, "name": { "value": "催收" }, "childIds": [], "backendDOMNodeId": 99 },
            { "nodeId": "row2", "role": { "value": "row" }, "name": { "value": "" }, "childIds": ["t2", "b2"], "backendDOMNodeId": 7 },
            { "nodeId": "t2", "role": { "value": "StaticText" }, "name": { "value": "语文周练" }, "childIds": [], "backendDOMNodeId": 8 },
            { "nodeId": "b2", "role": { "value": "button" }, "name": { "value": "催收" }, "childIds": [], "backendDOMNodeId": 9 }
        ]})
    }

    #[test]
    fn within_ax_hits_button_on_the_matching_row() {
        let nodes = ax_rows()["nodes"].as_array().cloned().unwrap();
        let loc = |j: &str| serde_json::from_str::<Locator>(j).unwrap();
        assert_eq!(
            collect_ax_ids(
                &nodes,
                &loc(r#"{"role":"button","name":"催收","within":"数学周练"}"#),
                Some(200),
            )
            .unwrap(),
            vec![5, 6]
        );
        assert_eq!(
            collect_ax_ids(
                &nodes,
                &loc(r#"{"role":"button","name":"催收"}"#),
                Some(200),
            )
            .unwrap(),
            vec![5, 6, 9],
            "不写 within 时仍按树数组顺序返回全部按钮，ignored 不算"
        );
        let err = collect_ax_ids(
            &nodes,
            &loc(r#"{"role":"button","name":"催收","within":"周练"}"#),
            Some(200),
        )
        .unwrap_err();
        assert!(
            err.contains("withinNth") && err.contains("从 0 开始"),
            "{err}"
        );
        assert_eq!(
            ax_scope_backend(
                &nodes,
                &loc(r#"{"text":"催收","within":"数学周练"}"#),
                &[5, 6]
            )
            .unwrap(),
            Some(3)
        );
        let mut bare = nodes.clone();
        bare[2].as_object_mut().unwrap().remove("backendDOMNodeId");
        let err = ax_scope_backend(
            &bare,
            &loc(r#"{"text":"催收","within":"数学周练"}"#),
            &[5, 6],
        )
        .unwrap_err();
        assert!(err.contains("对不上页面元素"), "{err}");
    }

    #[test]
    fn within_find_js_takes_root_not_document() {
        assert!(
            FIND_JS.starts_with("function(a, root)"),
            "查找函数要接收根节点，而不是写死 document：{FIND_JS}"
        );
        assert!(!FIND_JS.contains("document.body"));
        assert!(!FIND_JS.contains("all(document"));
        let expr = find_js_expr(r#"{"text":"催收","exact":false}"#, "rootNode");
        assert!(
            expr.contains("function(a, root)") && expr.contains("rootNode"),
            "{expr}"
        );
    }

    fn ax_generic_row() -> Vec<Value> {
        json!({ "nodes": [
            { "nodeId": "row", "role": { "value": "row" }, "name": { "value": "" }, "childIds": ["wrap", "btn"], "backendDOMNodeId": 10 },
            { "nodeId": "wrap", "role": { "value": "generic" }, "name": { "value": "" }, "childIds": ["t"], "backendDOMNodeId": 11 },
            { "nodeId": "t", "role": { "value": "StaticText" }, "name": { "value": "数学周练" }, "childIds": [], "backendDOMNodeId": 12 },
            { "nodeId": "btn", "role": { "value": "button" }, "name": { "value": "" }, "childIds": [], "backendDOMNodeId": 13 }
        ]})["nodes"]
            .as_array()
            .cloned()
            .unwrap()
    }

    #[test]
    fn within_dom_scope_is_row_not_generic_around_text() {
        let nodes = ax_generic_row();
        let loc =
            serde_json::from_str::<Locator>(r#"{"testId":"collect","within":"数学周练"}"#).unwrap();
        // 13 是 FIND_JS 命中的按钮；11 只是包住文字的 generic，不能当目标
        assert_eq!(ax_scope_backend(&nodes, &loc, &[13]).unwrap(), Some(10));
    }

    fn ax_two_rows_partial_backend() -> Vec<Value> {
        json!({ "nodes": [
            { "nodeId": "list", "role": { "value": "list" }, "name": { "value": "" }, "childIds": ["r1", "r2"], "backendDOMNodeId": 1 },
            { "nodeId": "r1", "role": { "value": "row" }, "name": { "value": "" }, "childIds": ["t1", "b1"] },
            { "nodeId": "t1", "role": { "value": "StaticText" }, "name": { "value": "数学周练" }, "childIds": [], "backendDOMNodeId": 21 },
            { "nodeId": "b1", "role": { "value": "button" }, "name": { "value": "催收" }, "childIds": [], "backendDOMNodeId": 22 },
            { "nodeId": "r2", "role": { "value": "row" }, "name": { "value": "" }, "childIds": ["t2", "b2"], "backendDOMNodeId": 30 },
            { "nodeId": "t2", "role": { "value": "StaticText" }, "name": { "value": "数学周练" }, "childIds": [], "backendDOMNodeId": 31 },
            { "nodeId": "b2", "role": { "value": "button" }, "name": { "value": "催收" }, "childIds": [], "backendDOMNodeId": 32 }
        ]})["nodes"]
            .as_array()
            .cloned()
            .unwrap()
    }

    #[test]
    fn within_dom_skips_container_without_backend_before_counting() {
        let nodes = ax_two_rows_partial_backend();
        let loc =
            serde_json::from_str::<Locator>(r#"{"testId":"collect","within":"数学周练"}"#).unwrap();
        assert_eq!(
            ax_scope_backend(&nodes, &loc, &[22, 32]).unwrap(),
            Some(30),
            "没有 backend 的行先跳过，剩下一个就不用 withinNth"
        );
        let mut both_missing = nodes.clone();
        both_missing[4]
            .as_object_mut()
            .unwrap()
            .remove("backendDOMNodeId");
        let err = ax_scope_backend(&both_missing, &loc, &[22, 32]).unwrap_err();
        assert!(err.contains("对不上页面元素"), "{err}");
        assert!(
            ax_scope_backend(&nodes, &loc, &[]).unwrap().is_none(),
            "FIND_JS 没有命中时返回空，不报对不上"
        );
    }

    /// 与 FIND_JS 同一条规则：元素用自己，文字节点用父元素。
    fn promote_dom_root(
        node_type: i64,
        backend: i64,
        parent_backend: Option<i64>,
    ) -> Result<i64, String> {
        if node_type == 1 || node_type == 9 {
            Ok(backend)
        } else if let Some(parent) = parent_backend {
            Ok(parent)
        } else {
            Err("对不上页面元素".into())
        }
    }

    #[test]
    fn within_text_node_promotes_to_parent_and_root_matches_itself() {
        assert_eq!(promote_dom_root(3, 12, Some(11)).unwrap(), 11);
        assert_eq!(promote_dom_root(1, 13, None).unwrap(), 13);
        let err = promote_dom_root(3, 12, None).unwrap_err();
        assert!(err.contains("对不上页面元素"), "{err}");
        assert!(
            FIND_JS.contains("parentElement") && FIND_JS.contains("nodeType"),
            "文字节点要先抬到父元素"
        );
        assert!(
            FIND_JS.contains(".matches("),
            "querySelectorAll 不含根自己，css / testId / placeholder 要把根算进去"
        );
    }

    fn near(got: f64, want: f64) -> bool {
        (got - want).abs() < 1e-9
    }

    #[test]
    fn scroll_delta_is_seventy_percent_at_least_forty() {
        let (dx, dy) = scroll_delta("up", 100.0).unwrap();
        assert!(dx == 0.0 && near(dy, 70.0), "{dx},{dy}");
        let (dx, dy) = scroll_delta("down", 100.0).unwrap();
        assert!(dx == 0.0 && near(dy, -70.0), "{dx},{dy}");
        let (dx, dy) = scroll_delta("left", 100.0).unwrap();
        assert!(near(dx, 70.0) && dy == 0.0, "{dx},{dy}");
        let (dx, dy) = scroll_delta("right", 100.0).unwrap();
        assert!(near(dx, -70.0) && dy == 0.0, "{dx},{dy}");
        // 50 * 0.7 = 35，至少 40
        assert!(near(scroll_delta("up", 50.0).unwrap().1, 40.0));
        // client <= 0 按 40，70% 仍不足 40
        assert!(near(scroll_delta("left", 0.0).unwrap().0, 40.0));
        assert!(near(scroll_delta("left", -8.0).unwrap().0, 40.0));
        assert!(near(scroll_delta("down", 200.0).unwrap().1, -140.0));
        let err = scroll_delta("sideways", 100.0).unwrap_err().to_string();
        assert!(err.contains("手指移动的方向"), "{err}");
    }

    #[allow(clippy::too_many_arguments)]
    fn cand(
        area: f64,
        cw: f64,
        ch: f64,
        sw: f64,
        sh: f64,
        sl: f64,
        st: f64,
        doc: bool,
    ) -> ScrollerCand {
        ScrollerCand {
            area,
            client_w: cw,
            client_h: ch,
            scroll_w: sw,
            scroll_h: sh,
            scroll_left: sl,
            scroll_top: st,
            document: doc,
        }
    }

    #[test]
    fn pick_scroller_prefers_movable_then_largest_area() {
        let small = cand(100.0, 100.0, 100.0, 100.0, 800.0, 0.0, 0.0, false);
        let big = cand(400.0, 200.0, 200.0, 200.0, 900.0, 0.0, 0.0, false);
        assert_eq!(
            pick_scroller(&[small, big], "up"),
            Some(1),
            "都能往上滚时取可见面积最大的"
        );
        // 大的已经到底（scrollTop 顶满），小的还能往上
        let big_end = cand(400.0, 200.0, 200.0, 200.0, 900.0, 0.0, 700.0, false);
        assert_eq!(pick_scroller(&[small, big_end], "up"), Some(0));
        let doc = cand(1000.0, 800.0, 600.0, 800.0, 600.0, 0.0, 0.0, true);
        let tiny_end = cand(50.0, 40.0, 40.0, 40.0, 200.0, 0.0, 160.0, false);
        assert_eq!(
            pick_scroller(&[tiny_end, doc], "up"),
            Some(1),
            "都滚不动时仍取面积最大的，通常是文档"
        );
        let fat = cand(9999.0, 500.0, 500.0, 500.0, 500.0, 0.0, 0.0, false);
        assert_eq!(
            pick_scroller(&[fat, doc], "down"),
            Some(1),
            "没溢出的非文档元素不是候选"
        );
        let mid = cand(300.0, 100.0, 100.0, 100.0, 500.0, 0.0, 50.0, false);
        let at_top = cand(800.0, 200.0, 200.0, 200.0, 800.0, 0.0, 0.0, false);
        assert_eq!(pick_scroller(&[at_top, mid], "down"), Some(1));
        let wide = cand(200.0, 100.0, 80.0, 400.0, 80.0, 0.0, 0.0, false);
        assert_eq!(pick_scroller(&[doc, wide], "left"), Some(1));
        let wide_mid = cand(200.0, 100.0, 80.0, 400.0, 80.0, 40.0, 0.0, false);
        let wide_left = cand(900.0, 100.0, 80.0, 400.0, 80.0, 0.0, 0.0, false);
        assert_eq!(pick_scroller(&[wide_left, wide_mid], "right"), Some(1));
        let zero = cand(5000.0, 0.0, 100.0, 0.0, 500.0, 0.0, 0.0, true);
        assert_eq!(pick_scroller(&[zero], "up"), None);
    }

    #[test]
    fn scroll_stuck_needs_both_offset_and_extent() {
        let base = ScrollTick {
            offset: 10.0,
            extent: 200.0,
        };
        assert!(scroll_stuck(
            base,
            ScrollTick {
                offset: 10.49,
                extent: 200.49
            }
        ));
        assert!(!scroll_stuck(
            base,
            ScrollTick {
                offset: 10.5,
                extent: 200.0
            }
        ));
        assert!(!scroll_stuck(
            base,
            ScrollTick {
                offset: 10.0,
                extent: 200.5
            }
        ));
    }

    fn moved(n: f64) -> (ScrollTick, ScrollTick) {
        (
            ScrollTick {
                offset: n,
                extent: 400.0,
            },
            ScrollTick {
                offset: n + 70.0,
                extent: 400.0,
            },
        )
    }

    fn stuck_pair() -> (ScrollTick, ScrollTick) {
        (
            ScrollTick {
                offset: 80.0,
                extent: 400.0,
            },
            ScrollTick {
                offset: 80.2,
                extent: 400.1,
            },
        )
    }

    /// 条件在滚动前看。`watch` 为 false 时只滚一次，卡住也成功。
    fn chase<C, T>(watch: bool, mut met: C, mut tick: T, max_scrolls: usize) -> Result<usize>
    where
        C: FnMut() -> bool,
        T: FnMut() -> (ScrollTick, ScrollTick),
    {
        if !watch {
            let (b, a) = tick();
            ScrollChase::direction_only().note(b, a)?;
            return Ok(1);
        }
        let mut chase = ScrollChase::until();
        let mut n = 0;
        loop {
            if met() {
                return Ok(n);
            }
            if n >= max_scrolls {
                bail!("没有滚到条件");
            }
            let (b, a) = tick();
            n += 1;
            chase.note(b, a)?;
        }
    }

    #[test]
    fn scroll_until() {
        let mut phase = 0;
        let n = chase(
            true,
            || {
                let ok = phase >= 2;
                phase += 1;
                ok
            },
            || moved(0.0),
            8,
        )
        .unwrap();
        assert_eq!(n, 2, "条件在第二次滚动之后才变真");
        let n = chase(true, || true, || panic!("条件先满足不该滚"), 4).unwrap();
        assert_eq!(n, 0);

        let mut counts = [2usize, 2, 3].into_iter();
        let n = chase(true, || counts.next().unwrap() > 2, || moved(1.0), 8).unwrap();
        assert_eq!(n, 2, "untilMore 从 2 变成 3");

        let err = chase(true, || false, stuck_pair, 8)
            .unwrap_err()
            .to_string();
        assert!(err.contains("已经滚到底"), "{err}");

        // 中间动过一次，连续计数清掉，要再连续两次才失败
        let mut ticks = vec![stuck_pair(), moved(1.0), stuck_pair(), stuck_pair()].into_iter();
        let err = chase(true, || false, || ticks.next().unwrap(), 8)
            .unwrap_err()
            .to_string();
        assert!(err.contains("已经滚到底"), "{err}");

        let n = chase(false, || false, stuck_pair, 4).unwrap();
        assert_eq!(n, 1, "只写方向时卡在底部也成功");
    }

    #[test]
    fn select_new_tab_skips_main_and_dead() {
        let t = |id: &str, seq, alive, is_main| TabCand {
            id: id.into(),
            seq,
            alive,
            is_main,
        };
        assert_eq!(select_new_tab(&[], "m"), TabChoice::Wait);
        assert_eq!(
            select_new_tab(&[t("m", 0, true, true)], "m"),
            TabChoice::Wait,
            "主标签不是候选"
        );
        let two = [
            t("m", 0, true, true),
            t("a", 1, true, false),
            t("b", 2, true, false),
        ];
        assert_eq!(
            select_new_tab(&two, "m"),
            TabChoice::Switch("b".into()),
            "有两个时取最新"
        );
        assert_eq!(select_new_tab(&two, "b"), TabChoice::AlreadyLatest);
        let dead_latest = [
            t("m", 0, true, true),
            t("a", 1, true, false),
            t("b", 2, false, false),
        ];
        assert_eq!(
            select_new_tab(&dead_latest, "m"),
            TabChoice::Switch("a".into()),
            "dead 目标跳过"
        );
        assert_eq!(
            select_new_tab(&[t("m", 0, true, true), t("a", 1, false, false)], "m"),
            TabChoice::Wait
        );
    }

    #[test]
    fn match_frames_name_id_title_url() {
        let fr = |id: &str, parent: Option<&str>, name: &str, url: &str, title: &str, eid: &str| {
            FrameCand {
                id: id.into(),
                parent_id: parent.map(str::to_string),
                name: name.into(),
                url: url.into(),
                title: title.into(),
                element_id: eid.into(),
            }
        };
        let frames = vec![
            fr("main", None, "", "https://shop.example/", "商店", ""),
            fr(
                "f1",
                Some("main"),
                "pay",
                "https://pay.example/checkout",
                "收银台",
                "pay-box",
            ),
            fr(
                "f2",
                Some("main"),
                "ad",
                "https://cdn.example/banner",
                "广告",
                "slot",
            ),
        ];
        assert_eq!(match_frames(&frames, "PAY").unwrap().as_deref(), Some("f1"));
        assert_eq!(
            match_frames(&frames, "pay-box").unwrap().as_deref(),
            Some("f1")
        );
        assert_eq!(
            match_frames(&frames, "收银台").unwrap().as_deref(),
            Some("f1")
        );
        assert_eq!(
            match_frames(&frames, "cdn.example").unwrap().as_deref(),
            Some("f2")
        );
        assert_eq!(match_frames(&frames, "商店").unwrap(), None, "主框架不参与");
        assert_eq!(match_frames(&frames, "没有这个").unwrap(), None);
        let dup = vec![
            fr("main", None, "", "https://a/", "A", ""),
            fr("a", Some("main"), "box", "https://a/1", "一", "x"),
            fr("b", Some("main"), "box", "https://b/2", "二", "y"),
        ];
        let err = match_frames(&dup, "box").unwrap_err().to_string();
        assert!(err.contains("iframe"), "{err}");
    }

    #[test]
    fn viewport_point_adds_nested_origins() {
        assert_eq!(
            viewport_point(&[(10.0, 20.0), (3.0, 4.0)], (5.0, 6.0)),
            (18.0, 30.0)
        );
        assert_eq!(viewport_point(&[], (5.0, 6.0)), (5.0, 6.0));
    }

    #[test]
    fn ax_query_omits_frame_id_on_main_document() {
        assert!(ax_query(None).get("frameId").is_none());
        assert_eq!(ax_query(Some("abc"))["frameId"], "abc");
    }

    #[test]
    fn scroll_remainder_fills_only_the_gap() {
        // 滚轮已经吃掉这一截：不要再 scrollBy 同样的量
        assert!(scroll_remainder(70.0, 70.0).abs() < 0.5);
        assert!(scroll_remainder(-70.0, -70.0).abs() < 0.5);
        // 差不到 0.5px 也不补
        assert!(scroll_remainder(70.0, 70.4).abs() < 0.5);
        // 滚轮被拦住：补满这一截
        assert!((scroll_remainder(70.0, 0.0) - 70.0).abs() < 1e-9);
        assert!((scroll_remainder(-40.0, 0.0) - (-40.0)).abs() < 1e-9);
        // 只补没吃掉的差值，不是两段相加
        assert!((scroll_remainder(70.0, 30.0) - 40.0).abs() < 1e-9);
        assert!((scroll_remainder(70.0, 140.0) - (-70.0)).abs() < 1e-9);
    }

    fn ax_role_rows(n: usize) -> Vec<Value> {
        let mut child_ids = vec![];
        let mut nodes = vec![json!({
            "nodeId": "root",
            "role": { "value": "RootWebArea" },
            "name": { "value": "" },
            "childIds": [],
            "backendDOMNodeId": 1
        })];
        for i in 0..n {
            let id = format!("r{i}");
            child_ids.push(id.clone());
            nodes.push(json!({
                "nodeId": id,
                "role": { "value": "row" },
                "name": { "value": format!("行{i}") },
                "childIds": [],
                "backendDOMNodeId": (i as i64) + 2
            }));
        }
        nodes[0]["childIds"] = Value::Array(child_ids.into_iter().map(Value::String).collect());
        // 被忽略的行不算可见命中
        nodes.push(json!({
            "nodeId": "ign",
            "ignored": true,
            "role": { "value": "row" },
            "name": { "value": "忽略" },
            "childIds": [],
            "backendDOMNodeId": 9999
        }));
        nodes
    }

    #[test]
    fn until_more_role_count_includes_the_201st() {
        let loc = serde_json::from_str::<Locator>(r#"{"role":"row"}"#).unwrap();
        let at_200 = until_more_ax_ids(&ax_role_rows(200), &loc).unwrap();
        let at_201 = until_more_ax_ids(&ax_role_rows(201), &loc).unwrap();
        assert_eq!(at_200.len(), 200, "200 个可见行就是 200");
        assert_eq!(at_201.len(), 201, "第 201 个可见行也要让个数变大");
        assert_eq!(
            legacy_ax_ids_limited(&ax_role_rows(201), &loc, Some(200)).len(),
            200,
            "点击结果仍只交回前 200 个"
        );
    }
}
