//! 环境自检：`codebaby doctor` 与 Desktop「环境自检」共用。
use crate::config::{load_strict, EnvFile, Project};
use crate::runner::discover;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CheckLevel {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub level: CheckLevel,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub root: Option<PathBuf>,
    pub checks: Vec<Check>,
}

impl DoctorReport {
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|c| c.level != CheckLevel::Error)
    }
}

/// `env`：检查 baseUrl 可达性所用的环境（缺省 defaultEnv）
pub fn run(start: &Path, env: Option<&str>) -> DoctorReport {
    let mut checks = vec![Check {
        level: CheckLevel::Ok,
        message: format!(
            "HTTP 引擎 libcurl {}（静态链接，无需系统 curl）",
            crate::engine::libcurl_version()
        ),
    }];
    let push =
        |checks: &mut Vec<Check>, level, message: String| checks.push(Check { level, message });

    let root = discover::find_project_root(start);
    match &root {
        None => push(
            &mut checks,
            CheckLevel::Warn,
            "当前不在项目内（无 codebaby.json）".into(),
        ),
        Some(root) => {
            push(
                &mut checks,
                CheckLevel::Ok,
                format!("项目根: {}", root.display()),
            );
            match discover::project_file(root).map(|pf| load_strict::<Project>(&pf)) {
                Some(Ok(p)) => {
                    push(
                        &mut checks,
                        CheckLevel::Ok,
                        format!(
                            "项目配置 ok（defaultEnv={} workflows={}）",
                            p.default_env,
                            p.workflows.len()
                        ),
                    );
                    if !root
                        .join("envs")
                        .join(format!("{}.json", p.default_env))
                        .exists()
                    {
                        push(
                            &mut checks,
                            CheckLevel::Warn,
                            format!(
                                "默认环境 {} 没有对应的 envs/{}.json",
                                p.default_env, p.default_env
                            ),
                        );
                    }
                    check_video(&p, root, &mut checks);
                }
                Some(Err(e)) => push(
                    &mut checks,
                    CheckLevel::Error,
                    format!("项目配置解析失败: {e:#}"),
                ),
                None => {}
            }
            let envs_dir = root.join("envs");
            if envs_dir.is_dir() {
                let names = crate::config::list_envs(root);
                let mut locals = vec![];
                for env in &names {
                    for (p, local) in [
                        (crate::config::env_path(root, env), false),
                        (crate::config::local_env_path(root, env), true),
                    ] {
                        if !p.exists() {
                            continue;
                        }
                        match load_strict::<EnvFile>(&p) {
                            Ok(_) if local => locals.push(env.clone()),
                            Ok(_) => {}
                            Err(err) => push(
                                &mut checks,
                                CheckLevel::Error,
                                format!("环境文件 {} 解析失败: {err:#}", p.display()),
                            ),
                        }
                    }
                }
                push(
                    &mut checks,
                    CheckLevel::Ok,
                    format!("环境文件 {} 个（{}）", names.len(), names.join(", ")),
                );
                if !locals.is_empty() {
                    let ignored = crate::scaffold::local_env_ignored(root);
                    push(
                        &mut checks,
                        if ignored {
                            CheckLevel::Ok
                        } else {
                            CheckLevel::Warn
                        },
                        format!(
                            "本机覆盖 {}{}",
                            locals
                                .iter()
                                .map(|e| format!("envs/{e}.local.json"))
                                .collect::<Vec<_>>()
                                .join(", "),
                            if ignored {
                                "（已 gitignore）"
                            } else {
                                "——未被 .gitignore 忽略，密钥可能入库"
                            }
                        ),
                    );
                }
            } else {
                push(&mut checks, CheckLevel::Warn, "无 envs/ 目录".into());
            }
            let proxy = check_proxy(root, env, &mut checks);
            match discover::discover(&[root.join("collections")]) {
                Ok(cases) => {
                    push(
                        &mut checks,
                        CheckLevel::Ok,
                        format!("用例 {} 个", cases.len()),
                    );
                    check_ui(root, &cases, &proxy, &mut checks);
                }
                Err(e) => push(
                    &mut checks,
                    CheckLevel::Warn,
                    format!("collections/ 不可读: {e:#}"),
                ),
            }
            check_base_url(root, env, &proxy, &mut checks);
            use crate::guide::AgentEntryStatus as A;
            match crate::guide::agent_entry_status(root) {
                A::Current => push(&mut checks, CheckLevel::Ok, "AI 入口（AGENTS.md / .claude/rules/codebaby.md）与已安装版本一致".into()),
                A::Outdated => push(
                    &mut checks,
                    CheckLevel::Warn,
                    "AI 入口是旧版 codebaby 生成的模板，与已安装版本不一致：codebaby guide --init --update 更新".into(),
                ),
                A::Missing => push(&mut checks, CheckLevel::Warn, "没有 AI 入口：AI 编码助手不知道这里的约定（codebaby guide --init 生成）".into()),
                A::Custom => push(&mut checks, CheckLevel::Ok, "AI 入口由你维护（不检查）".into()),
            }
            if crate::guide::find_git_root(root).is_some()
                && !crate::scaffold::state_dir_ignored(root)
            {
                push(
                    &mut checks,
                    CheckLevel::Warn,
                    ".codebaby/ 未被 .gitignore 忽略：运行历史与截图可能被提交进 Git".into(),
                );
            }
            let runs = crate::history::list_paths(root).len();
            let dir = crate::history::runs_dir(root);
            let size = dir_size(&dir) + dir_size(&crate::history::scratch_dir(root));
            let dir = dir.strip_prefix(root).unwrap_or(&dir).display();
            let size = if size >= 1 << 20 {
                format!("，含截图证据共 {:.1} MB", size as f64 / (1 << 20) as f64)
            } else {
                String::new()
            };
            push(
                &mut checks,
                CheckLevel::Ok,
                format!("运行历史 {runs} 条（{dir}/{size}）"),
            );
        }
    }
    DoctorReport { root, checks }
}

/// 录屏（`video.mode` 不是 off）时做与运行前相同的前置检查；off 时不检查、不加任何项（AC15）
fn check_video(project: &Project, root: &Path, checks: &mut Vec<Check>) {
    check_video_with(project, root, crate::video::preflight::gather, checks);
}

/// `gather` 可替换：测试里不探测本机真实的 ffmpeg 与屏幕
fn check_video_with(
    project: &Project,
    root: &Path,
    gather: impl Fn(Option<&Project>, Option<&Path>) -> crate::video::preflight::PreflightFacts,
    checks: &mut Vec<Check>,
) {
    if project.video.mode == crate::video::VideoMode::Off {
        return;
    }
    let facts = gather(Some(project), Some(root));
    checks.extend(video_checks(&facts));
}

/// 前置检查结果 → 检查项：每个问题一条 error；全部满足时一条 ok（ffmpeg 版本、编码器、屏幕设备、权限）
fn video_checks(f: &crate::video::preflight::PreflightFacts) -> Vec<Check> {
    use crate::video::ffmpeg::{pick_encoder, pick_screen, Encoder};
    let problems = crate::video::preflight::problems(f);
    if !problems.is_empty() {
        return problems
            .into_iter()
            .map(|p| Check {
                level: CheckLevel::Error,
                message: format!("录屏：{p}"),
            })
            .collect();
    }
    let ready = f.caps.as_ref().and_then(|caps| {
        let encoder = match pick_encoder(caps)? {
            Encoder::VideoToolbox => "h264_videotoolbox",
            Encoder::X264 => "libx264",
        };
        let (index, name) = pick_screen(caps)?;
        Some(format!(
            "录屏就绪：{}，编码器 {encoder}，屏幕 {name}（索引 {index}），已授权屏幕录制",
            caps.version
        ))
    });
    let mut out = vec![match ready {
        Some(message) => Check {
            level: CheckLevel::Ok,
            message,
        },
        // problems 为空时 macOS 上一定探测过 ffmpeg；走到这里说明探测结果缺失，不能报「就绪」
        None => Check {
            level: CheckLevel::Error,
            message: "录屏：没有取得 ffmpeg 能力信息，无法确认能否录屏".into(),
        },
    }];
    if !f.overlay_windows.is_empty() {
        out.push(Check {
            level: CheckLevel::Warn,
            message: format!(
                "录屏：当前桌面存在常驻高 layer 遮挡窗口（{}），录屏前建议先关闭，以免遮挡画面",
                f.overlay_windows.join("、")
            ),
        });
    }
    out
}

/// 目录总大小（字节）
fn dir_size(dir: &Path) -> u64 {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// 有界面用例时：Web 要有浏览器，Android 要有 adb 和一台可用设备，Mac 桌面要有 agent-desktop 和辅助功能权限
fn check_ui(
    root: &Path,
    cases: &[discover::DiscoveredCase],
    proxy: &crate::engine::proxy::ProxyPolicy,
    checks: &mut Vec<Check>,
) {
    use crate::config::{Protocol, TestCase};
    let protocols: Vec<Protocol> = cases
        .iter()
        .filter_map(|c| load_strict::<TestCase>(&c.path).ok())
        .map(|c| c.protocol())
        .collect();
    let web = protocols.iter().filter(|p| **p == Protocol::Web).count();
    let android = protocols
        .iter()
        .filter(|p| **p == Protocol::Android)
        .count();
    let desktop = protocols
        .iter()
        .filter(|p| **p == Protocol::Desktop)
        .count();
    let project = discover::project_file(root)
        .and_then(|p| load_strict::<Project>(&p).ok())
        .unwrap_or_default();
    if let (true, Some(ep)) = (
        web > 0,
        crate::engine::cdp::endpoint(project.web.endpoint.as_deref()),
    ) {
        let shown = crate::engine::cdp::redact_url(&ep);
        let c = match crate::engine::cdp::Browser::connect_remote(
            &ep,
            proxy,
            false,
            std::time::Duration::from_secs(10),
        ) {
            Ok(b) => Check {
                level: CheckLevel::Ok,
                message: format!(
                    "远程浏览器 {shown}：{}（{web} 个 Web 用例）",
                    b.product.replace('/', " ")
                ),
            },
            Err(e) => Check {
                level: CheckLevel::Error,
                message: format!("{web} 个 Web 用例无法运行：{e:#}"),
            },
        };
        checks.push(c);
    } else if web > 0 {
        let c = match crate::engine::cdp::find_browser(project.web.browser.as_deref()) {
            Ok(p) => {
                let version = std::process::Command::new(&p)
                    .arg("--version")
                    .output()
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .filter(|v| !v.is_empty());
                Check {
                    level: CheckLevel::Ok,
                    message: format!(
                        "浏览器 {}（{web} 个 Web 用例）",
                        version.unwrap_or_else(|| p.display().to_string())
                    ),
                }
            }
            Err(e) => Check {
                level: CheckLevel::Error,
                message: format!("{web} 个 Web 用例无法运行：{e:#}"),
            },
        };
        checks.push(c);
    }
    if android > 0 {
        use crate::engine::android;
        let c = match android::Adb::from_config(&project.android, proxy)
            .and_then(|mut adb| adb.pick_serial(project.android.serial.as_deref()))
        {
            Ok(serial) => Check {
                level: CheckLevel::Ok,
                message: format!("Android 设备 {serial}（{android} 个 Android 用例）"),
            },
            Err(e) => Check {
                level: CheckLevel::Warn,
                message: format!("{android} 个 Android 用例暂时无法运行：{e:#}"),
            },
        };
        checks.push(c);
    }
    if desktop > 0 {
        checks.extend(check_desktop(&project.desktop, desktop));
    }
    checks.extend(check_vnc(cases, &project, proxy));
    checks.extend(check_ocr(cases, &project));
}

/// 用到屏幕文字识别（`ocr` 定位）的用例：识别引擎要可用、要的语言要支持；Mac 桌面按文字点击还要允许真实鼠标
fn check_ocr(cases: &[discover::DiscoveredCase], project: &Project) -> Vec<Check> {
    use crate::config::{TestCase, UiAction, UiStep};
    let loaded: Vec<TestCase> = cases
        .iter()
        .filter_map(|c| load_strict::<TestCase>(&c.path).ok())
        .collect();
    let steps_of = |c: &TestCase| -> Vec<UiStep> {
        c.web
            .as_ref()
            .map(|s| s.steps.clone())
            .or_else(|| c.android.as_ref().map(|s| s.steps.clone()))
            .or_else(|| c.desktop.as_ref().map(|s| s.steps.clone()))
            .or_else(|| c.vnc.as_ref().map(|s| s.steps.clone()))
            .unwrap_or_default()
    };
    let step_ocr = |s: &UiStep| s.all_locators().iter().any(|l| l.is_ocr());
    let using: Vec<&TestCase> = loaded
        .iter()
        .filter(|c| {
            crate::config::flatten_steps(&steps_of(c))
                .into_iter()
                .any(step_ocr)
        })
        .collect();
    if using.is_empty() {
        return vec![];
    }
    let n = using.len();
    let mut out = vec![];
    match crate::engine::ocr::engine().and_then(|e| e.languages().map(|l| (e.name(), l))) {
        Ok((name, supported)) => {
            let want: Vec<String> = if project.ocr.languages.is_empty() {
                crate::engine::ocr::DEFAULT_LANGUAGES
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                project.ocr.languages.clone()
            };
            let missing: Vec<&String> = want.iter().filter(|w| !supported.contains(w)).collect();
            if missing.is_empty() {
                out.push(Check {
                    level: CheckLevel::Ok,
                    message: format!(
                        "屏幕文字识别（OCR）：{name}，识别 {}（{n} 个用例使用）",
                        want.join(" / ")
                    ),
                });
            } else {
                let miss = missing
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ");
                out.push(Check { level: CheckLevel::Error, message: format!("{n} 个用例用到屏幕文字识别，但 {name} 不支持识别语言 {miss}（支持：{}）：改 codebaby.json 的 ocr.languages；中文需要 macOS 13 及以上", supported.join(" / ")) });
            }
        }
        Err(e) => out.push(Check {
            level: CheckLevel::Error,
            message: format!("{n} 个用例用到屏幕文字识别（ocr），无法运行：{e:#}"),
        }),
    }
    let acts = [
        UiAction::Click,
        UiAction::LongPress,
        UiAction::Hover,
        UiAction::Fill,
        UiAction::Select,
    ];
    let desktop_click = using.iter().filter(|c| c.desktop.is_some()).any(|c| {
        c.desktop.as_ref().is_some_and(|d| {
            crate::config::flatten_steps(&d.steps).into_iter().any(|s| {
                s.locator().is_some_and(|l| l.is_ocr())
                    && s.action().is_some_and(|a| acts.contains(&a))
            })
        })
    });
    if desktop_click && project.desktop.headed != Some(true) {
        out.push(Check { level: CheckLevel::Warn, message: "Mac 桌面用例按屏幕文字点击 / 填写，需要真实鼠标：codebaby.json 写 \"desktop\": { \"headed\": true }（运行时会移动鼠标、把窗口带到最前，期间不要动鼠标）".into() });
    }
    out
}

/// Mac 桌面：agent-desktop 要装好，辅助功能权限（截图还要屏幕录制权限）要给运行 codebaby 的程序
fn check_desktop(cfg: &crate::config::ui::DesktopConfig, n: usize) -> Vec<Check> {
    use crate::engine::desktop;
    if !cfg!(target_os = "macos") {
        return vec![Check {
            level: CheckLevel::Error,
            message: format!("{n} 个 Mac 桌面用例只能在 macOS 上运行"),
        }];
    }
    let ad = match desktop::AgentDesktop::from_config(cfg) {
        Ok(a) => a,
        Err(e) => {
            return vec![Check {
                level: CheckLevel::Error,
                message: format!("{n} 个 Mac 桌面用例无法运行：{e:#}"),
            }]
        }
    };
    let version = std::process::Command::new(&ad.path)
        .arg("--version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|v| !v.is_empty());
    let mut out = vec![Check {
        level: CheckLevel::Ok,
        message: format!(
            "{}（{n} 个 Mac 桌面用例）",
            version.unwrap_or_else(|| ad.path.display().to_string())
        ),
    }];
    match ad.call(&["permissions"], std::time::Duration::from_secs(10)) {
        Ok(p) => {
            let state = |k: &str| {
                p.pointer(&format!("/{k}/state"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string()
            };
            let (ax, rec) = (state("accessibility"), state("screen_recording"));
            if ax != "granted" {
                out.push(Check { level: CheckLevel::Error, message: "没有辅助功能权限：系统设置 → 隐私与安全性 → 辅助功能，给运行 codebaby 的程序（终端 / codebaby.app）打开；agent-desktop permissions --guide 会带你操作".into() });
            }
            if rec != "granted" {
                out.push(Check { level: CheckLevel::Warn, message: "没有屏幕录制权限：用例能跑，但截图会失败（系统设置 → 隐私与安全性 → 屏幕录制）".into() });
            }
            if ax == "granted" && rec == "granted" {
                out.push(Check {
                    level: CheckLevel::Ok,
                    message: "辅助功能与屏幕录制权限已授权".into(),
                });
            }
        }
        Err(e) => out.push(Check {
            level: CheckLevel::Warn,
            message: format!("读取 agent-desktop 权限失败：{e:#}"),
        }),
    }
    out
}

/// 远程桌面：用例用到的每台远端都连一次（握手 + 认证 + 第一帧），报出分辨率与认证方式
fn check_vnc(
    cases: &[discover::DiscoveredCase],
    project: &Project,
    proxy: &crate::engine::proxy::ProxyPolicy,
) -> Vec<Check> {
    use crate::config::TestCase;
    use crate::engine::rkvm;
    let mut hosts: Vec<(String, usize)> = vec![];
    for c in cases
        .iter()
        .filter_map(|c| load_strict::<TestCase>(&c.path).ok())
    {
        if let Some(v) = &c.vnc {
            match hosts.iter_mut().find(|(h, _)| *h == v.host) {
                Some((_, n)) => *n += 1,
                None => hosts.push((v.host.clone(), 1)),
            }
        }
    }
    let vars = crate::vars::Vars::new();
    let mut out = vec![];
    for (host, n) in hosts {
        if host.contains("{{") && !host.contains("{{%") {
            out.push(Check {
                level: CheckLevel::Warn,
                message: format!(
                    "远程桌面 {host} 含变量，运行时才知道连哪台，跳过检查（{n} 个用例）"
                ),
            });
            continue;
        }
        let target = match rkvm::Target::resolve(&vars.render(&host), &project.vnc.hosts, &|s| {
            vars.render(s)
        }) {
            Ok(t) => t,
            Err(e) => {
                out.push(Check {
                    level: CheckLevel::Error,
                    message: format!("{n} 个远程桌面用例无法运行：{e:#}"),
                });
                continue;
            }
        };
        match rkvm::probe(&target, proxy, std::time::Duration::from_secs(10)) {
            Ok(p) => out.push(Check {
                level: CheckLevel::Ok,
                message: format!(
                    "远程桌面 {}（{}，{}）：{}，{}×{}，{}，连接 {} ms（{n} 个用例）",
                    target.name,
                    p.info.addr,
                    p.via,
                    if p.info.name.is_empty() {
                        "-".into()
                    } else {
                        p.info.name.clone()
                    },
                    p.info.width,
                    p.info.height,
                    p.info.security.label(),
                    p.connect_ms
                ),
            }),
            Err(e) => out.push(Check {
                level: CheckLevel::Error,
                message: format!("{n} 个远程桌面用例无法运行：{e:#}"),
            }),
        }
    }
    out
}

/// 代理：说明当前规则；启用时确认代理本身连得上、账号密码对
fn check_proxy(
    root: &Path,
    env: Option<&str>,
    checks: &mut Vec<Check>,
) -> crate::engine::proxy::ProxyPolicy {
    use crate::engine::proxy::ProxyPolicy;
    let env = env
        .map(String::from)
        .unwrap_or_else(|| crate::session::resolve_env(&[root.to_path_buf()], None));
    let policy = match crate::runner::load_project_ctx(root, &env) {
        Ok(ctx) => ctx.proxy,
        Err(e) => {
            checks.push(Check {
                level: CheckLevel::Error,
                message: format!("代理配置有误：{e:#}"),
            });
            return ProxyPolicy::Off;
        }
    };
    let from =
        if std::env::var(crate::engine::proxy::ENV_OVERRIDE).is_ok_and(|v| !v.trim().is_empty()) {
            "（CODEBABY_PROXY）"
        } else {
            ""
        };
    let c = match &policy {
        ProxyPolicy::On(p) => {
            match crate::engine::proxy::probe(p, std::time::Duration::from_secs(5)) {
                Ok(()) => Check {
                    level: CheckLevel::Ok,
                    message: format!("代理 {}{from}：可连接，所有对外连接经它", policy.describe()),
                },
                Err(e) => Check {
                    level: CheckLevel::Error,
                    message: format!("代理 {}{from} 不可用：{e:#}", p.display()),
                },
            }
        }
        other => Check {
            level: CheckLevel::Ok,
            message: format!("代理：{}{from}", other.describe()),
        },
    };
    checks.push(c);
    policy
}

/// 当前环境的 baseUrl 是否可达（被测服务由使用者自行启动）
fn check_base_url(
    root: &Path,
    env: Option<&str>,
    proxy: &crate::engine::proxy::ProxyPolicy,
    checks: &mut Vec<Check>,
) {
    let env = env
        .map(String::from)
        .unwrap_or_else(|| crate::session::resolve_env(&[root.to_path_buf()], None));
    let base = crate::config::load_env(root, &env)
        .ok()
        .flatten()
        .and_then(|e| e.vars.get("baseUrl").map(|v| v.value.clone()));
    let Some(base) = base.filter(|b| b.starts_with("http") && !b.contains("{{")) else {
        return;
    };
    let req = crate::engine::ResolvedRequest {
        method: "GET".into(),
        url: base.clone(),
        timeout_ms: 2_000,
        proxy: proxy.clone(),
        ..Default::default()
    };
    use crate::engine::Transport;
    let (level, message) = match crate::engine::CurlTransport::new().execute(&req) {
        Ok(r) if r.status > 0 => (CheckLevel::Ok, format!("baseUrl {base} 可达（环境 {env}，HTTP {}）", r.status)),
        _ => (CheckLevel::Warn, format!("baseUrl {base} 不可达（环境 {env}）：被测服务没启动，或地址不对（改地址：codebaby vars set baseUrl http://主机:端口 -e {env}）")),
    };
    checks.push(Check { level, message });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::ffmpeg::FfmpegCaps;
    use crate::video::preflight::PreflightFacts;

    fn ready_facts() -> PreflightFacts {
        PreflightFacts {
            is_macos: true,
            remote_browser: false,
            headed_config: None,
            in_project: true,
            fps: 10,
            max_width: 1280,
            ffmpeg: Ok(PathBuf::from("ffmpeg")),
            caps: Some(FfmpegCaps {
                version: "ffmpeg version 8.1.1 Copyright (c) 2000-2026 the FFmpeg developers"
                    .into(),
                encoders: vec!["libx264".into(), "h264_videotoolbox".into()],
                screens: vec![
                    (0, "FaceTime HD Camera".into()),
                    (2, "Capture screen 0".into()),
                ],
            }),
            permission: Some(true),
            overlay_windows: vec![],
        }
    }

    #[test]
    fn video_checks_warns_on_persistent_overlay_windows() {
        let mut f = ready_facts();
        f.overlay_windows = vec!["UserNotificationCenter".into()];
        let checks = video_checks(&f);
        assert_eq!(checks.len(), 2, "{checks:?}");
        assert_eq!(checks[0].level, CheckLevel::Ok);
        assert_eq!(checks[1].level, CheckLevel::Warn);
        assert!(
            checks[1].message.contains("UserNotificationCenter")
                && checks[1].message.contains("关闭"),
            "{}",
            checks[1].message
        );
    }

    #[test]
    fn video_checks_ready_is_one_ok_with_details() {
        let checks = video_checks(&ready_facts());
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].level, CheckLevel::Ok);
        assert_eq!(
            checks[0].message,
            "录屏就绪：ffmpeg version 8.1.1 Copyright (c) 2000-2026 the FFmpeg developers，编码器 h264_videotoolbox，屏幕 Capture screen 0（索引 2），已授权屏幕录制"
        );
        // 只有 libx264 时报 libx264
        let mut f = ready_facts();
        f.caps.as_mut().unwrap().encoders = vec!["libx264".into()];
        assert!(video_checks(&f)[0].message.contains("编码器 libx264，"));
    }

    #[test]
    fn video_checks_one_error_per_problem() {
        let mut f = ready_facts();
        f.headed_config = Some(false);
        f.remote_browser = true;
        f.ffmpeg = Err("找不到 ffmpeg（CODEBABY_FFMPEG=/nonexistent）".into());
        f.caps = None;
        f.permission = Some(false);
        let expected = crate::video::preflight::problems(&f);
        assert_eq!(expected.len(), 4, "{expected:?}");
        let checks = video_checks(&f);
        assert_eq!(checks.len(), expected.len(), "{checks:?}");
        for (c, p) in checks.iter().zip(&expected) {
            assert_eq!(c.level, CheckLevel::Error);
            assert!(c.message.starts_with("录屏"), "{}", c.message);
            assert!(c.message.ends_with(p.as_str()), "{} / {p}", c.message);
        }
        assert!(checks.iter().any(|c| c.message.contains("ffmpeg")));
        assert!(checks.iter().all(|c| !c.message.contains("录屏就绪")));
    }

    #[test]
    fn video_off_adds_no_video_check() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("codebaby.json"), r#"{"version":1}"#).unwrap();
        let off = run(dir.path(), None);
        assert!(
            off.checks.iter().all(|c| !c.message.contains("录屏")),
            "{:?}",
            off.checks
        );
        // 对照：开启时会收集事实并给出检查项。事实用桩，不探测本机真实的 ffmpeg 与屏幕（测试封闭）
        let stub =
            |p: Option<&Project>, _: Option<&Path>| crate::video::preflight::PreflightFacts {
                is_macos: true,
                remote_browser: false,
                headed_config: None,
                in_project: true,
                fps: p.map(|p| p.video.fps).unwrap_or_default(),
                max_width: p.map(|p| p.video.max_width).unwrap_or_default(),
                ffmpeg: Err("找不到 ffmpeg（测试桩）".into()),
                caps: None,
                permission: Some(true),
                overlay_windows: vec![],
            };
        let mut checks = vec![];
        let off_project: Project = serde_json::from_str(r#"{"version":1}"#).unwrap();
        check_video_with(&off_project, dir.path(), stub, &mut checks);
        assert!(checks.is_empty(), "{checks:?}");
        let on_project: Project =
            serde_json::from_str(r#"{"version":1,"video":{"mode":"always","fps":61}}"#).unwrap();
        check_video_with(&on_project, dir.path(), stub, &mut checks);
        for want in ["video.fps", "测试桩"] {
            assert!(
                checks
                    .iter()
                    .any(|c| c.level == CheckLevel::Error && c.message.contains(want)),
                "{want}: {checks:?}"
            );
        }
    }
}
