//! 各协议的项目级操作（CLI 与 Desktop 用例编辑器共用）：
//! - gRPC：`grpc list / describe`，接口描述来源按 codebaby.json 的 grpc 配置
//! - Web / Android / Mac 桌面：`web snapshot` / `android snapshot` / `desktop snapshot` 列出界面元素与可直接粘贴的定位
//!
//! 地址里的 {{变量}} 按所选环境替换
use crate::engine::grpc::{self, MethodInfo, Source};
use anyhow::Result;
use std::path::Path;

/// 按环境替换地址里的变量（项目变量 + 环境变量 + 本机覆盖）
pub fn render(root: &Path, env: &str, raw: &str) -> Result<String> {
    let ctx = crate::runner::load_project_ctx(root, env)?;
    let mut v = crate::vars::Vars::new();
    v.push_str_layer(ctx.project.vars.plain());
    v.push_str_layer(ctx.env_vars.clone());
    let out = v.render(raw);
    if let Some(lo) = crate::runner::scan_leftover_placeholders(&out).first() {
        anyhow::bail!(
            "{raw} 里的变量 {lo} 在环境 {env} 中没有定义（codebaby vars set {lo} <值> -e {env}）"
        );
    }
    Ok(out)
}

/// 项目的接口描述来源（配置了 grpc.protos 用 .proto，否则服务端反射）
pub fn grpc_source(root: &Path) -> Result<Source> {
    Source::from_config(root, &project(root).grpc)
}

/// 项目在该环境下的代理规则（与运行用例时一致）
pub fn proxy(root: &Path, env: &str) -> Result<crate::engine::proxy::ProxyPolicy> {
    Ok(crate::runner::load_project_ctx(root, env)?.proxy)
}

/// 不分环境的操作（设备列表 / 界面快照）用缺省环境的代理规则；不在项目里时只看环境变量
pub fn default_proxy(root: Option<&Path>) -> Result<crate::engine::proxy::ProxyPolicy> {
    match root {
        Some(r) => proxy(r, &crate::session::resolve_env(&[r.to_path_buf()], None)),
        None => crate::engine::proxy::ProxyPolicy::resolve(None, |s| s.to_string()),
    }
}

pub(crate) fn project(root: &Path) -> crate::config::Project {
    crate::runner::discover::project_file(root)
        .and_then(|p| crate::config::load_strict(&p).ok())
        .unwrap_or_default()
}

/// 查询接口最多等 15 秒（编辑器里点「加载方法」不该卡太久）
fn timeout(root: &Path) -> u64 {
    project(root).timeout_ms.min(15_000)
}

/// 列出服务的全部方法
pub fn grpc_methods(
    root: &Path,
    env: &str,
    target: &str,
    insecure: bool,
) -> Result<Vec<MethodInfo>> {
    let source = grpc_source(root)?;
    let target = if matches!(source, Source::Reflection) {
        render(root, env, target)?
    } else {
        String::new()
    };
    grpc::list_methods(
        &target,
        insecure,
        timeout(root),
        &source,
        &proxy(root, env)?,
    )
}

/// 方法详情与请求骨架
pub fn grpc_describe(
    root: &Path,
    env: &str,
    target: &str,
    method: &str,
    insecure: bool,
) -> Result<MethodInfo> {
    let source = grpc_source(root)?;
    let target = if matches!(source, Source::Reflection) {
        render(root, env, target)?
    } else {
        String::new()
    };
    grpc::describe_method(
        &target,
        method,
        insecure,
        timeout(root),
        &source,
        &proxy(root, env)?,
    )
}

// ---------------------------------------------------------------------------------------------
// 界面快照：列出页面 / 界面上的元素和可直接粘贴的定位（CLI `web snapshot` / `android snapshot` / `desktop snapshot`、Desktop 步骤编辑器共用）
// ---------------------------------------------------------------------------------------------

/// 元素在截图上的位置（帧缓冲像素，已除以截图缩放）；只有 OCR 识别出来的元素有
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SnapRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// 快照里的一个元素
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SnapElement {
    /// 中文角色名：按钮 / 链接 / 输入框…
    pub kind: String,
    pub name: String,
    /// 可直接粘贴进步骤的定位
    pub locator: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<SnapRect>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UiSnapshot {
    /// Web：地址；Android：包名；Mac 桌面：应用名称
    pub location: String,
    /// Web：标题；Android：Activity；Mac 桌面：窗口标题
    pub title: String,
    pub elements: Vec<SnapElement>,
    /// 截图（PNG）
    pub screenshot: Option<std::path::PathBuf>,
}

/// 快照的截图。`ocr` 时顺带识别屏幕文字：追加「文字(OCR)」元素和可直接粘贴的 `ocr` 定位，截图上框出识别到的每一行
/// （界面结构里没有文字的页面——微信小程序、自绘控件——靠它写步骤）
fn snapshot_shot(
    root: Option<&Path>,
    project: &crate::config::Project,
    d: &mut dyn crate::engine::ui::UiDriver,
    ocr: bool,
    elements: &mut Vec<SnapElement>,
) -> Result<Option<std::path::PathBuf>> {
    use crate::engine::{ocr as eocr, ocr_match, ui as eui};
    let file = |ext: &str| {
        let dir = snapshot_dir(root);
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("snapshot-{}.{ext}", crate::history::now_ms()))
    };
    if !ocr {
        return Ok(d.screenshot().ok().and_then(|s| {
            let f = file("png");
            crate::fsx::write(&f, &s.bytes).ok().map(|_| f)
        }));
    }
    eocr::set_languages(project.ocr.languages.clone());
    let shot = d.screenshot_for_ocr()?;
    let frame = eocr::recognize(&shot.bytes, None, &eocr::languages())?;
    let scale = if shot.scale > 0.0 { shot.scale } else { 1.0 };
    let min = ocr_match::DEFAULT_MIN_CONFIDENCE;
    let mut marks = vec![];
    for (i, l) in frame
        .lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.confidence >= min)
    {
        let q = ocr_match::Search {
            text: &l.text,
            exact: false,
            fuzzy: 0,
            min_confidence: min,
            row: None,
        };
        let hits = ocr_match::search(&frame, &q);
        // 同样的文字在屏幕上出现多次：按阅读顺序加 nth，写进步骤能定位到这一处
        let nth = if hits.len() > 1 {
            hits.iter().position(|h| h.line == i)
        } else {
            None
        };
        elements.push(ocr_element(l, scale, nth));
        marks.push(eui::Mark {
            rect: eui::Rect {
                x: l.rect.x / scale,
                y: l.rect.y / scale,
                w: l.rect.w / scale,
                h: l.rect.h / scale,
            },
            kind: eui::MarkKind::Verified,
            point: None,
        });
    }
    let jpg = eui::annotate(&shot, &marks)?;
    let f = file("jpg");
    crate::fsx::write(&f, &jpg)?;
    Ok(Some(f))
}

/// OCR 识别出的一行文字 → 快照元素（含可直接粘贴的 `ocr` 定位；`rect` 是帧缓冲像素，已除以截图 scale）
pub fn ocr_element(line: &crate::engine::ocr::Line, scale: f64, nth: Option<usize>) -> SnapElement {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let mut loc = serde_json::json!({ "ocr": line.text });
    if let Some(k) = nth {
        loc["nth"] = serde_json::json!(k);
    }
    SnapElement {
        kind: "文字(OCR)".into(),
        name: line.text.clone(),
        locator: loc,
        states: vec![format!("置信度 {:.2}", line.confidence)],
        rect: Some(SnapRect {
            x: line.rect.x / scale,
            y: line.rect.y / scale,
            w: line.rect.w / scale,
            h: line.rect.h / scale,
        }),
    }
}

fn snapshot_dir(root: Option<&Path>) -> std::path::PathBuf {
    match root {
        Some(r) => crate::history::scratch_dir(r),
        None => std::env::temp_dir().join("codebaby-evidence"),
    }
}

/// 打开页面，列出可操作的元素与推荐定位（角色 + 名称；同名多个时加 nth；输入框用标签）
pub fn web_snapshot(
    root: Option<&Path>,
    env: &str,
    url: &str,
    headed: bool,
    ocr: bool,
) -> Result<UiSnapshot> {
    use crate::engine::ui::UiDriver;
    let project = root.map(project).unwrap_or_default();
    let url = match root {
        Some(r) if url.contains("{{") => render(r, env, url)?,
        _ => url.to_string(),
    };
    let proxy = match root {
        Some(r) => proxy(r, env)?,
        None => default_proxy(None)?,
    };
    let mut b = crate::engine::cdp::open_browser(
        &project.web,
        &proxy,
        headed || project.web.headed.unwrap_or(false),
        std::time::Duration::from_secs(30),
    )?;
    let vp = project.web.viewport.unwrap_or_default();
    let mut page = crate::engine::web::WebPage::open(
        &mut b,
        (vp.width, vp.height),
        std::time::Duration::from_millis(project.timeout_ms.max(1000)),
    )?;
    page.goto(&url)?;
    page.settle(std::time::Duration::from_secs(5));
    let info = page.page()?;
    let raw = page.ax_elements()?;
    let mut seen: std::collections::HashMap<(String, String), usize> = Default::default();
    let totals = raw.iter().fold(
        std::collections::HashMap::<(String, String), usize>::new(),
        |mut m, (r, n, _)| {
            *m.entry((r.clone(), n.clone())).or_default() += 1;
            m
        },
    );
    let form = ["textbox", "searchbox", "combobox", "spinbutton"];
    let mut elements: Vec<SnapElement> = raw
        .into_iter()
        .map(|(role, name, states)| {
            let key = (role.clone(), name.clone());
            let i = *seen.entry(key.clone()).and_modify(|x| *x += 1).or_insert(0);
            let many = totals.get(&key).copied().unwrap_or(1) > 1;
            let role_key = if role == "PopUpButton" {
                "combobox".to_string()
            } else {
                role.clone()
            };
            let mut loc = if form.contains(&role_key.as_str()) && !name.is_empty() {
                serde_json::json!({ "label": name })
            } else if name.is_empty() {
                serde_json::json!({ "role": role_key })
            } else {
                serde_json::json!({ "role": role_key, "name": name })
            };
            if many || name.is_empty() {
                loc["nth"] = serde_json::json!(i);
            }
            SnapElement {
                kind: crate::config::ui::role_label(&role_key).to_string(),
                name,
                locator: loc,
                states,
                rect: None,
            }
        })
        .collect();
    let shot = snapshot_shot(root, &project, &mut page, ocr, &mut elements)?;
    Ok(UiSnapshot {
        location: info.location,
        title: info.title,
        elements,
        screenshot: shot,
    })
}

/// adb 能看到的设备
pub struct AndroidDevices {
    /// (序列号, 状态：device / offline / unauthorized …)
    pub list: Vec<(String, String)>,
    /// 指定的网络设备没能连上的原因
    pub problem: Option<String>,
    /// 连接方式（远程 adb server / 经代理）
    pub via: Option<String>,
}

/// adb 能看到的设备与状态；指定了网络设备（ANDROID_SERIAL / android.serial 为 主机:端口）时先连接
pub fn android_devices(root: Option<&Path>) -> Result<AndroidDevices> {
    use crate::engine::android;
    let project = root.map(project).unwrap_or_default();
    let mut adb = android::Adb::from_config(&project.android, &default_proxy(root)?)?;
    let want = std::env::var("ANDROID_SERIAL")
        .ok()
        .filter(|s| !s.is_empty())
        .or(project.android.serial.clone());
    let problem = match want.filter(|w| android::is_network_serial(w)) {
        Some(w) => adb
            .actual_serial(&w)
            .and_then(|actual| adb.ensure_connected(&actual))
            .err()
            .map(|e| format!("{e:#}")),
        None => None,
    };
    Ok(AndroidDevices {
        list: adb.devices()?,
        problem,
        via: adb.via.clone(),
    })
}

/// 读取设备当前界面，列出元素与推荐定位（id 唯一用 id，否则文字 / 描述）
pub fn android_snapshot(root: Option<&Path>, ocr: bool) -> Result<UiSnapshot> {
    use crate::engine::android;
    use crate::engine::ui::UiDriver;
    let project = root.map(project).unwrap_or_default();
    let mut adb = android::Adb::from_config(&project.android, &default_proxy(root)?)?;
    let serial = adb.pick_serial(project.android.serial.as_deref())?;
    let mut dev = android::Device::connect(
        adb,
        serial,
        String::new(),
        None,
        std::time::Duration::from_secs(10),
    )?;
    let info = dev.page()?;
    let nodes = dev.nodes()?;
    let count = |f: &dyn Fn(&android::Node) -> bool| nodes.iter().filter(|n| f(n)).count();
    let mut elements = vec![];
    for n in nodes.iter().filter(|n| {
        n.visible
            && (n.clickable
                || !n.text.is_empty()
                || !n.desc.is_empty()
                || n.class.contains("EditText"))
    }) {
        let short_id = n.id.rsplit('/').next().unwrap_or_default().to_string();
        let loc = if !short_id.is_empty() && count(&|x| x.id == n.id) == 1 {
            serde_json::json!({ "id": short_id })
        } else if !n.text.is_empty() && count(&|x| x.text == n.text) == 1 {
            serde_json::json!({ "text": n.text })
        } else if !n.desc.is_empty() && count(&|x| x.desc == n.desc) == 1 {
            serde_json::json!({ "desc": n.desc })
        } else if !short_id.is_empty() && !n.text.is_empty() {
            serde_json::json!({ "id": short_id, "text": n.text })
        } else {
            continue;
        };
        let class = n.class.rsplit('.').next().unwrap_or_default();
        let kind = if class.contains("EditText") {
            "输入框"
        } else if class.contains("CheckBox") {
            "复选框"
        } else if class.contains("Switch") {
            "开关"
        } else if class.contains("Button") {
            "按钮"
        } else if class.contains("Image") {
            "图片"
        } else if n.clickable {
            "可点击"
        } else {
            "文字"
        };
        let mut states = vec![];
        if !n.enabled {
            states.push("禁用".into());
        }
        if n.checkable && n.checked {
            states.push("已勾选".into());
        }
        let name = if !n.text.is_empty() {
            n.text.clone()
        } else if !n.desc.is_empty() {
            n.desc.clone()
        } else {
            n.hint.clone()
        };
        elements.push(SnapElement {
            kind: kind.into(),
            name,
            locator: loc,
            states,
            rect: None,
        });
    }
    let shot = snapshot_shot(root, &project, &mut dev, ocr, &mut elements)?;
    Ok(UiSnapshot {
        location: info.location,
        title: info.title,
        elements,
        screenshot: shot,
    })
}

/// 正在运行、有界面的 Mac 应用：(名称, bundle ID)
pub fn desktop_apps(root: Option<&Path>) -> Result<Vec<(String, String)>> {
    use crate::engine::desktop;
    let project = root.map(project).unwrap_or_default();
    let ad = desktop::AgentDesktop::from_config(&project.desktop)?;
    let data = ad.call(&["list-apps"], std::time::Duration::from_secs(15))?;
    let mut out: Vec<(String, String)> = data
        .get("apps")
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .filter(|a| a.get("presentation").and_then(|p| p.as_str()) == Some("foreground"))
        .filter_map(|a| {
            Some((
                a.get("name")?.as_str()?.to_string(),
                a.get("bundle_id")
                    .and_then(|b| b.as_str())
                    .unwrap_or_default()
                    .to_string(),
            ))
        })
        .collect();
    out.sort();
    Ok(out)
}

/// 读取正在运行的 Mac 应用当前窗口，列出元素与推荐定位（角色 + 名称；同名多个时加 nth；其次 AXIdentifier）
pub fn desktop_snapshot(
    root: Option<&Path>,
    app: &str,
    window: Option<&str>,
    ocr: bool,
) -> Result<UiSnapshot> {
    use crate::engine::desktop;
    use crate::engine::ui::UiDriver;
    let project = root.map(project).unwrap_or_default();
    let ad = desktop::AgentDesktop::from_config(&project.desktop)?;
    let mut a = desktop::App::new(
        ad,
        app.to_string(),
        window.map(String::from),
        std::time::Duration::from_secs(10),
    );
    a.attach()?;
    let info = a.page()?;
    let nodes = a.nodes()?;
    let key = |n: &desktop::Node| (n.role.clone(), n.name.clone());
    let totals = nodes.iter().fold(
        std::collections::HashMap::<(String, String), usize>::new(),
        |mut m, n| {
            *m.entry(key(n)).or_default() += 1;
            m
        },
    );
    let skip = [
        "window",
        "group",
        "scrollarea",
        "scrollbar",
        "ruler",
        "rulermarker",
        "splitter",
        "handle",
        "unknown",
        "toolbar",
        "column",
        "outline",
        "image",
    ];
    let mut seen: std::collections::HashMap<(String, String), usize> = Default::default();
    let mut elements = vec![];
    for n in nodes.iter().filter(|n| {
        !skip.contains(&n.role.as_str()) && !n.has_state("hidden") && !n.rect.is_empty()
    }) {
        let text_only = n.ref_id.is_none();
        let shown = if n.role == "statictext" {
            n.value
                .clone()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| n.name.clone())
        } else {
            n.name.clone()
        };
        if text_only && (n.role != "statictext" || shown.is_empty()) {
            continue;
        }
        let k = key(n);
        let i = *seen.entry(k.clone()).and_modify(|x| *x += 1).or_insert(0);
        let many = totals.get(&k).copied().unwrap_or(1) > 1;
        let mut loc = if n.role == "statictext" {
            serde_json::json!({ "text": shown })
        } else if !n.name.is_empty() {
            serde_json::json!({ "role": n.role, "name": n.name })
        } else if !n.native_id.is_empty() {
            serde_json::json!({ "id": n.native_id })
        } else {
            serde_json::json!({ "role": n.role })
        };
        if (many || (n.name.is_empty() && n.native_id.is_empty()))
            && n.role != "statictext"
            && loc.get("id").is_none()
        {
            loc["nth"] = serde_json::json!(i);
        }
        let mut states = vec![];
        for (s, label) in [
            ("disabled", "禁用"),
            ("checked", "已勾选"),
            ("offscreen", "不在可见范围"),
            ("readonly", "只读"),
            ("selected", "已选中"),
        ] {
            if n.has_state(s) {
                states.push(label.to_string());
            }
        }
        elements.push(SnapElement {
            kind: crate::config::ui::role_label(&n.role).to_string(),
            name: shown,
            locator: loc,
            states,
            rect: None,
        });
    }
    let shot = snapshot_shot(root, &project, &mut a, ocr, &mut elements)?;
    Ok(UiSnapshot {
        location: info.location,
        title: info.title,
        elements,
        screenshot: shot,
    })
}

// ---------------------------------------------------------------------------------------------
// 远程桌面（VNC）：探测 / 快照 / 单步操作（CLI `vnc probe|snapshot|click|type|press|scroll` 共用）
// ---------------------------------------------------------------------------------------------

/// 解析远端：codebaby.json `vnc.hosts` 里的名字或 `主机[:端口]`；账号密码里的变量按项目 + 环境替换
pub fn vnc_target(
    root: Option<&Path>,
    env: &str,
    host: &str,
) -> Result<crate::engine::rkvm::Target> {
    let project = root.map(project).unwrap_or_default();
    let plain = crate::vars::Vars::new();
    let r = |s: &str| match root {
        Some(r) => render(r, env, s).unwrap_or_else(|_| plain.render(s)),
        None => plain.render(s),
    };
    let t = crate::engine::rkvm::Target::resolve(&r(host), &project.vnc.hosts, &r)?;
    if let Some(lo) = crate::runner::scan_leftover_placeholders(&t.address)
        .into_iter()
        .next()
    {
        return Err(crate::vnc::tag(
            crate::vnc::VncErrorKind::Usage,
            format!("远程桌面 {host} 的地址里变量 {lo} 没有值"),
        ));
    }
    Ok(t)
}

/// 项目的代理规则（不在项目里时跟随系统），VNC 与 HTTP / 浏览器 / adb 走同一条
fn vnc_proxy(root: Option<&Path>, env: &str) -> Result<crate::engine::proxy::ProxyPolicy> {
    match root {
        Some(r) => proxy(r, env),
        None => default_proxy(None),
    }
}

/// 连上并报告服务端信息，截一张整屏图存到临时目录
pub fn vnc_probe(
    root: Option<&Path>,
    env: &str,
    host: &str,
) -> Result<(
    crate::engine::rkvm::Target,
    crate::engine::rkvm::Probe,
    std::path::PathBuf,
)> {
    vnc_probe_with(root, env, host, VNC_TIMEOUT)
}

/// 起点写死的连接超时
const VNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// 同 [`vnc_probe`]，超时由调用方指定
pub fn vnc_probe_with(
    root: Option<&Path>,
    env: &str,
    host: &str,
    timeout: std::time::Duration,
) -> Result<(
    crate::engine::rkvm::Target,
    crate::engine::rkvm::Probe,
    std::path::PathBuf,
)> {
    let t = vnc_target(root, env, host)?;
    let p = crate::engine::rkvm::probe(&t, &vnc_proxy(root, env)?, timeout)?;
    let dir = snapshot_dir(root);
    let _ = std::fs::create_dir_all(&dir);
    let f = dir.join(format!("vnc-{}.png", crate::history::now_ms()));
    crate::fsx::write(&f, &p.png)?;
    Ok((t, p, f))
}

/// 解析目标、按项目代理规则连上远端并认证（会话进程与直连命令共用）
pub fn vnc_remote(
    root: Option<&Path>,
    env: &str,
    host: &str,
    timeout: std::time::Duration,
) -> Result<crate::engine::rkvm::Remote> {
    use crate::engine::ui::UiDriver;
    let project = root.map(project).unwrap_or_default();
    crate::engine::ocr::set_languages(project.ocr.languages.clone());
    let t = vnc_target(root, env, host)?;
    let mut r = crate::engine::rkvm::Remote::new(t, timeout).with_proxy(vnc_proxy(root, env)?);
    r.attach()?;
    Ok(r)
}

/// 远端屏幕快照：整屏截图 + （ocr 时）识别到的文字与可直接粘贴的 `ocr` 定位
pub fn vnc_snapshot(root: Option<&Path>, env: &str, host: &str, ocr: bool) -> Result<UiSnapshot> {
    let mut r = vnc_remote(root, env, host, VNC_TIMEOUT)?;
    vnc_snapshot_on(&mut r, root, ocr)
}

/// 在已连上的远端上取快照
pub fn vnc_snapshot_on(
    r: &mut crate::engine::rkvm::Remote,
    root: Option<&Path>,
    ocr: bool,
) -> Result<UiSnapshot> {
    use crate::engine::ui::UiDriver;
    let project = root.map(project).unwrap_or_default();
    r.settle(std::time::Duration::from_secs(3));
    let info = r.page()?;
    let mut elements = vec![];
    let shot = snapshot_shot(root, &project, r, ocr, &mut elements)?;
    Ok(UiSnapshot {
        location: info.location,
        title: info.title,
        elements,
        screenshot: shot,
    })
}

/// 动作之后读屏：OCR 一次，返回 (屏幕文字快照, 缺省原因)。OCR 不可用（非 macOS）或识别失败时快照为 None、原因写明，不报错
pub fn vnc_screen_on(
    r: &mut crate::engine::rkvm::Remote,
    root: Option<&Path>,
    project: &crate::config::Project,
) -> (Option<UiSnapshot>, Option<String>) {
    use crate::engine::ui::UiDriver;
    let mut go = || -> Result<UiSnapshot> {
        let info = r.page()?;
        let mut elements = vec![];
        let shot = snapshot_shot(root, project, r, true, &mut elements)?;
        Ok(UiSnapshot {
            location: info.location,
            title: info.title,
            elements,
            screenshot: shot,
        })
    };
    match go() {
        Ok(s) => (Some(s), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    }
}

/// 单步操作远端（软件 KVM）：点击屏幕文字或坐标、输入、按键、滚动
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VncAct {
    /// 点击：屏幕文字（OCR，可加 nth）或坐标（帧缓冲像素）；button 1 左 / 3 右，count 2 = 双击
    Click {
        text: Option<String>,
        nth: Option<usize>,
        at: Option<(u16, u16)>,
        button: u8,
        count: u32,
    },
    /// 移动鼠标（悬停）
    Move {
        text: Option<String>,
        nth: Option<usize>,
        at: Option<(u16, u16)>,
    },
    Type(String),
    Press(String),
    /// 滚动：手指方向 up / down / left / right。
    /// macOS 屏幕共享按距离（点）滚，缺省屏幕的三分之一；其他服务端按滚轮格数，缺省 5 格。写了 notches 就一律发滚轮格
    Scroll {
        direction: String,
        distance: Option<u32>,
        notches: Option<u32>,
        at: Option<(u16, u16)>,
    },
    /// 从 from 拖到 to（帧缓冲像素）
    Drag {
        from: (u16, u16),
        to: (u16, u16),
    },
}

/// 读远端剪贴板文本；`set` 有值时先写入再读回确认
pub fn vnc_clipboard(
    root: Option<&Path>,
    env: &str,
    host: &str,
    set: Option<&str>,
) -> Result<String> {
    let mut r = vnc_remote(root, env, host, VNC_TIMEOUT)?;
    vnc_clipboard_on(&mut r, set)
}

/// 在已连上的远端上读 / 写剪贴板
pub fn vnc_clipboard_on(r: &mut crate::engine::rkvm::Remote, set: Option<&str>) -> Result<String> {
    use crate::engine::ui::UiDriver;
    if let Some(text) = set {
        r.connect()?.set_clipboard(text)?;
        // 远端写剪贴板要一点时间，读回来确认
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            std::thread::sleep(std::time::Duration::from_millis(150));
            let got = r.clipboard();
            if got.as_deref().ok() == Some(text) {
                return Ok(text.to_string());
            }
            if std::time::Instant::now() >= deadline {
                return got.and_then(|g| {
                    anyhow::bail!(
                        "写入后读回的剪贴板与写入的不一致（读回 {} 个字符）",
                        g.chars().count()
                    )
                });
            }
        }
    }
    r.clipboard()
}

/// 一步操作的结果
#[derive(Debug, Clone)]
pub struct VncActed {
    /// 动作说明（与文本模式 `✔` 后的文字相同）
    pub what: String,
    /// click / move 实际操作的帧缓冲坐标
    pub point: Option<(u16, u16)>,
    /// 动作后整屏截图（PNG）
    pub screenshot: std::path::PathBuf,
}

/// 执行一步，等画面稳定后截图；返回 (说明, 截图路径)
pub fn vnc_act(
    root: Option<&Path>,
    env: &str,
    host: &str,
    act: VncAct,
) -> Result<(String, std::path::PathBuf)> {
    let mut r = vnc_remote(root, env, host, VNC_TIMEOUT)?;
    let done = vnc_act_on(&mut r, root, act)?;
    Ok((done.what, done.screenshot))
}

/// 在已连上的远端上执行一步，等画面稳定后截图
pub fn vnc_act_on(
    r: &mut crate::engine::rkvm::Remote,
    root: Option<&Path>,
    act: VncAct,
) -> Result<VncActed> {
    use crate::engine::ui::UiDriver;
    use crate::vnc::{tag, VncErrorKind};
    let mut point = None;
    // 按文字找：截图识别，取第 nth 个
    let locate = |r: &mut crate::engine::rkvm::Remote,
                  text: &str,
                  nth: Option<usize>|
     -> Result<(u16, u16, String)> {
        let loc = crate::config::Locator {
            ocr: Some(text.to_string()),
            ..Default::default()
        };
        let found = crate::engine::ocr_match::find(r, &loc)?;
        let note = crate::engine::ocr_match::take_note().unwrap_or_default();
        let visible: Vec<_> = found.into_iter().filter(|e| e.visible).collect();
        let el = match (visible.len(), nth) {
            (0, _) => {
                return Err(tag(
                    VncErrorKind::NotFound,
                    format!("屏幕上没找到「{text}」：{note}"),
                ))
            }
            (_, Some(i)) => visible.get(i).cloned().ok_or_else(|| {
                tag(
                    VncErrorKind::NotFound,
                    format!(
                        "「{text}」只找到 {} 处，没有第 {i} 个（从 0 开始）",
                        visible.len()
                    ),
                )
            })?,
            (1, None) => visible[0].clone(),
            (n, None) => {
                return Err(tag(
                    VncErrorKind::NotFound,
                    format!("「{text}」找到 {n} 处：加 --nth 指定第几个（从 0 开始，按阅读顺序）"),
                ))
            }
        };
        let (x, y) = el.rect.center();
        Ok((x.round() as u16, y.round() as u16, el.tag))
    };
    let target_of = |r: &mut crate::engine::rkvm::Remote,
                     text: &Option<String>,
                     nth: Option<usize>,
                     at: Option<(u16, u16)>|
     -> Result<(u16, u16, String)> {
        match (text, at) {
            (Some(t), _) => locate(r, t, nth),
            (None, Some((x, y))) => Ok((x, y, format!("({x}, {y})"))),
            (None, None) => Err(tag(
                VncErrorKind::Usage,
                "写要操作的屏幕文字（--text）或坐标（--at x,y）",
            )),
        }
    };
    let what = match act {
        VncAct::Click {
            text,
            nth,
            at,
            button,
            count,
        } => {
            let (x, y, tag) = target_of(r, &text, nth, at)?;
            let btn = if button == 3 {
                rkvm::button::RIGHT
            } else if button == 2 {
                rkvm::button::MIDDLE
            } else {
                rkvm::button::LEFT
            };
            r.connect()?.click(x, y, btn, count)?;
            point = Some((x, y));
            format!(
                "{}{} {tag} @ ({x}, {y})",
                if button == 3 { "右键" } else { "" },
                if count >= 2 { "双击" } else { "点击" }
            )
        }
        VncAct::Move { text, nth, at } => {
            let (x, y, tag) = target_of(r, &text, nth, at)?;
            r.connect()?.pointer(x, y, 0)?;
            point = Some((x, y));
            format!("移动到 {tag} @ ({x}, {y})")
        }
        VncAct::Type(text) => {
            r.type_text(&text)?;
            format!("输入 {} 个字符", text.chars().count())
        }
        VncAct::Press(key) => {
            r.press(&key)?;
            format!("按键 {key}")
        }
        VncAct::Scroll {
            direction,
            distance,
            notches,
            at,
        } => {
            let (btn, sx, sy) = match direction.as_str() {
                "up" => (rkvm::button::WHEEL_DOWN, 0, 1),
                "down" => (rkvm::button::WHEEL_UP, 0, -1),
                "left" => (rkvm::button::WHEEL_RIGHT, 1, 0),
                "right" => (rkvm::button::WHEEL_LEFT, -1, 0),
                other => {
                    return Err(tag(
                        VncErrorKind::Usage,
                        format!(
                            "滚动方向写 up / down / left / right（手指移动的方向），不认识 {other}"
                        ),
                    ))
                }
            };
            let kb = r.keyboard();
            let c = r.connect()?;
            let (w, h) = c.size();
            let (x, y) = at.unwrap_or((w / 2, h / 2));
            let dir = match direction.as_str() {
                "up" => "上",
                "down" => "下",
                "left" => "左",
                _ => "右",
            };
            if notches.is_none() && c.scrolls_by_points() {
                let d = distance
                    .unwrap_or(if sx != 0 { w as u32 / 3 } else { h as u32 / 3 })
                    .max(1) as i32;
                c.scroll_points(x, y, sx * d, sy * d)?;
                format!("在 ({x}, {y}) 手指向{dir}滚动 {d} 点")
            } else {
                if distance.is_some() {
                    anyhow::bail!("这台远端不支持按距离滚动（只有 macOS 屏幕共享支持）：改用 --notches 写滚轮格数");
                }
                let n = notches
                    .unwrap_or_else(|| crate::engine::rkvm::default_notches(kb))
                    .max(1);
                c.scroll(x, y, btn, n)?;
                format!("在 ({x}, {y}) 手指向{dir}滚动 {n} 格")
            }
        }
        VncAct::Drag { from, to } => {
            r.connect()?.drag(from, to, rkvm::button::LEFT, 12)?;
            format!("从 ({}, {}) 拖到 ({}, {})", from.0, from.1, to.0, to.1)
        }
    };
    r.settle(std::time::Duration::from_secs(3));
    let png = r.png()?;
    let dir = snapshot_dir(root);
    let _ = std::fs::create_dir_all(&dir);
    let f = dir.join(format!("vnc-{}.png", crate::history::now_ms()));
    crate::fsx::write(&f, &png)?;
    Ok(VncActed {
        what,
        point,
        screenshot: f,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ocr::Line;
    use crate::engine::ui::Rect;

    #[test]
    fn ocr_element_has_rect() {
        let line = Line {
            text: "登录".into(),
            rect: Rect {
                x: 40.0,
                y: 20.0,
                w: 100.0,
                h: 30.0,
            },
            confidence: 0.9,
            glyphs: vec![],
        };
        // 截图是 2 倍图：rect 要除以 scale，换回帧缓冲像素
        let el = ocr_element(&line, 2.0, Some(1));
        let v = serde_json::to_value(&el).unwrap();
        assert_eq!(
            v["rect"],
            serde_json::json!({ "x": 20.0, "y": 10.0, "w": 50.0, "h": 15.0 })
        );
        assert_eq!(v["locator"], serde_json::json!({ "ocr": "登录", "nth": 1 }));
        assert_eq!(v["kind"], "文字(OCR)");
        // scale 缺省按 1；没有 nth 就不写
        let el = ocr_element(&line, 0.0, None);
        assert_eq!(
            el.rect,
            Some(SnapRect {
                x: 40.0,
                y: 20.0,
                w: 100.0,
                h: 30.0
            })
        );
        assert!(el.locator.get("nth").is_none());
        // 非 OCR 元素没有 rect 键
        let plain = SnapElement {
            kind: "按钮".into(),
            name: "确定".into(),
            locator: serde_json::json!({ "text": "确定" }),
            states: vec![],
            rect: None,
        };
        assert!(serde_json::to_value(&plain).unwrap().get("rect").is_none());
    }
}
