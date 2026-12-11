//! 查看类命令：gRPC / Web / Android / Mac 桌面快照、代理、升级

use super::*;

/// gRPC 用例：尽量取到请求骨架（反射 / .proto），取不到就写空消息并说明原因
pub(crate) fn new_grpc_case(
    dir: &str,
    name: &str,
    method: &str,
    target: Option<&str>,
    env: Option<&str>,
) -> anyhow::Result<PathBuf> {
    let target = target.unwrap_or("{{grpcTarget}}");
    let abs = std::fs::canonicalize(dir).unwrap_or_else(|_| PathBuf::from(dir));
    let template = match session::project_root(&abs)
        .or_else(|| session::project_root(std::path::Path::new(".")))
    {
        Some(root) => {
            let env = session::resolve_env(std::slice::from_ref(&root), env);
            match protocols::grpc_describe(&root, &env, target, method, false) {
                Ok(info) => Some(info.template),
                Err(e) => {
                    eprintln!("\x1b[33m!\x1b[0m 没取到请求消息骨架，先写空消息：{e:#}");
                    None
                }
            }
        }
        None => None,
    };
    scaffold::new_grpc_case(&PathBuf::from(dir), name, target, method, template)
}

/// `grpc list` / `grpc describe`：查看服务的方法与请求消息骨架（与 Desktop 用例编辑器「加载方法」同一实现）
pub(crate) fn cmd_grpc(action: GrpcCmd) -> u8 {
    let Some(root) = session::project_root(std::path::Path::new(".")) else {
        return err("未找到项目根（codebaby.json）");
    };
    match action {
        GrpcCmd::List {
            target,
            env,
            insecure,
            json,
        } => {
            let env = session::resolve_env(std::slice::from_ref(&root), env.as_deref());
            match protocols::grpc_methods(&root, &env, &target, insecure) {
                Ok(methods) if json => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&methods).unwrap_or_default()
                    );
                    0
                }
                Ok(methods) => {
                    let w = methods
                        .iter()
                        .map(|m| m.method.chars().count())
                        .max()
                        .unwrap_or(0);
                    for m in &methods {
                        println!(
                            "{:<w$}  \x1b[2m{} · {} → {}\x1b[0m",
                            m.method,
                            m.kind_label(),
                            m.input_type,
                            m.output_type
                        );
                    }
                    if methods.is_empty() {
                        println!("\x1b[2m没有方法\x1b[0m");
                    }
                    0
                }
                Err(e) => err(format!("{e:#}")),
            }
        }
        GrpcCmd::Describe {
            method,
            target,
            env,
            insecure,
            json,
        } => {
            let env = session::resolve_env(std::slice::from_ref(&root), env.as_deref());
            match protocols::grpc_describe(&root, &env, &target, &method, insecure) {
                Ok(info) if json => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&info).unwrap_or_default()
                    );
                    0
                }
                Ok(info) => {
                    println!(
                        "\x1b[1m{}\x1b[0m \x1b[2m{} · {} → {}\x1b[0m",
                        info.method,
                        info.kind_label(),
                        info.input_type,
                        info.output_type
                    );
                    let key = if info.client_streaming {
                        "messages"
                    } else {
                        "message"
                    };
                    let body = if info.client_streaming {
                        serde_json::json!([info.template])
                    } else {
                        info.template.clone()
                    };
                    println!(
                        "\x1b[2m── 请求消息骨架：粘贴进用例的 \"grpc\": {{ \"{key}\": … }}\x1b[0m"
                    );
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&body).unwrap_or_default()
                    );
                    0
                }
                Err(e) => err(format!("{e:#}")),
            }
        }
    }
}

pub(crate) fn print_snapshot(snap: &protocols::UiSnapshot, json: bool, next: &str) -> u8 {
    if json {
        println!("{}", serde_json::to_string_pretty(snap).unwrap_or_default());
        return 0;
    }
    let (dim, bold, reset) = ("\x1b[2m", "\x1b[1m", "\x1b[0m");
    println!("{bold}{}{reset} {dim}{}{reset}", snap.title, snap.location);
    let width = |s: &str| {
        s.chars()
            .map(|c| if c.is_ascii() { 1 } else { 2 })
            .sum::<usize>()
    };
    let labels: Vec<String> = snap
        .elements
        .iter()
        .map(|e| {
            format!(
                "{}「{}」",
                e.kind,
                e.name.chars().take(24).collect::<String>()
            )
        })
        .collect();
    let w = labels.iter().map(|l| width(l)).max().unwrap_or(10).min(44);
    for (e, label) in snap.elements.iter().zip(&labels) {
        let pad = w.saturating_sub(width(label));
        let states = if e.states.is_empty() {
            String::new()
        } else {
            format!(" {dim}[{}]{reset}", e.states.join(" "))
        };
        println!("  {label}{} {}{states}", " ".repeat(pad), e.locator);
    }
    if snap.elements.is_empty() {
        println!("{dim}  （没有找到可操作的元素）{reset}");
    }
    if let Some(s) = &snap.screenshot {
        println!("{dim}截图 {}{reset}", s.display());
    }
    println!("{dim}{next}{reset}");
    0
}

pub(crate) fn cmd_web(action: WebCmd) -> u8 {
    match action {
        WebCmd::Snapshot {
            url,
            env,
            headed,
            ocr,
            json,
        } => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let root = session::project_root(&cwd);
            let env = session::resolve_env(std::slice::from_ref(&cwd), env.as_deref());
            match protocols::web_snapshot(root.as_deref(), &env, &url, headed, ocr) {
                Ok(s) => print_snapshot(&s, json, "定位粘贴进步骤：{\"click\": <定位>} / {\"fill\": <定位>, \"value\": \"…\"} / {\"expect\": <定位>}（codebaby guide web）"),
                Err(e) => err(format!("{e:#}")),
            }
        }
    }
}

pub(crate) fn cmd_upgrade(check: bool) -> u8 {
    use codebaby_core::update;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = session::project_root(&cwd);
    let proxy = match protocols::default_proxy(root.as_deref()) {
        Ok(p) => p,
        Err(e) => return fatal(format!("{e:#}")),
    };
    let rel = match update::latest(&proxy) {
        Ok(Some(r)) => r,
        Ok(None) => {
            println!(
                "当前 {}；仓库 {} 还没有发布版本",
                update::CURRENT,
                update::repo()
            );
            return 0;
        }
        Err(e) => return err(format!("{e:#}")),
    };
    if !rel.is_newer() {
        println!("\x1b[32m✓\x1b[0m 已是最新版本 {}", update::CURRENT);
        return 0;
    }
    println!(
        "有新版本 \x1b[1m{}\x1b[0m（当前 {}）  {}",
        rel.version,
        update::CURRENT,
        rel.page
    );
    if !rel.notes.is_empty() {
        for l in rel.notes.lines().take(12) {
            println!("  \x1b[2m{l}\x1b[0m");
        }
    }
    if check {
        return 1;
    }
    let Some(asset) = rel.cli_asset() else {
        return err(format!(
            "这个系统（{} {}）没有现成的命令行安装包：到 {} 下载，或用 cargo install 从源码安装",
            std::env::consts::OS,
            std::env::consts::ARCH,
            rel.page
        ));
    };
    if update::exe_in_app_bundle(&std::env::current_exe().unwrap_or_default()) {
        return upgrade_app_bundle(&rel, &proxy);
    }
    println!(
        "下载 {}（{:.1} MB）…",
        asset.name,
        asset.size as f64 / 1_048_576.0
    );
    let dir = std::env::temp_dir().join(format!("codebaby-download-{}", std::process::id()));
    let result = update::download(&rel, asset, &dir, &proxy)
        .and_then(|archive| update::install_cli(&archive, &rel.version));
    let _ = std::fs::remove_dir_all(&dir);
    match result {
        Ok(exe) => {
            println!(
                "\x1b[32m✓\x1b[0m 已升级到 {}：{}",
                rel.version,
                exe.display()
            );
            0
        }
        Err(e) => err(format!("{e:#}")),
    }
}

/// 命令行在 codebaby.app 里：与桌面端同一套自动更新（下载 → 校验 → 退出后原子替换）；命令行随 App 一起更新
pub(crate) fn upgrade_app_bundle(
    rel: &codebaby_core::update::Release,
    proxy: &codebaby_core::engine::proxy::ProxyPolicy,
) -> u8 {
    use codebaby_core::update_app as ua;
    if let Some(why) = ua::current_app().and_then(|a| ua::self_update_blocker(&a)) {
        return err(format!(
            "不能自动更新：{why}；或到 {} 手动下载 DMG",
            rel.page
        ));
    }
    println!("下载并校验 {}（签名 / 团队 / 公证 / 能运行）…", rel.version);
    let pending = match ua::stage(rel, proxy) {
        Ok(p) => p,
        Err(e) => return err(format!("{e:#}（当前版本没有任何改动）")),
    };
    // 本进程一退出（以及所有 codebaby 窗口都关掉后）更新程序就会替换；等得久一些，给用户时间退出 App
    if let Err(e) = ua::spawn_apply(&pending, false, 900) {
        return err(format!(
            "{e:#}（新版本已暂存，下次打开桌面端退出时会自动安装）"
        ));
    }
    println!("\x1b[32m✓\x1b[0m {} 已下载并校验。退出所有 codebaby 窗口后会自动替换（15 分钟内），失败会保留当前版本", pending.version);
    0
}

pub(crate) fn cmd_proxy(action: Option<ProxyCmd>) -> u8 {
    use codebaby_core::proxy_setting::{self as ps, Mode};
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let Some(root) = session::project_root(&cwd) else {
        return fatal("不在 codebaby 项目里（没有 codebaby.json）");
    };
    let current = match ps::read(&root) {
        Ok(c) => c,
        Err(e) => return fatal(format!("{e:#}")),
    };
    let next = match action {
        None => {
            let mode = Mode::of(current.as_ref());
            println!("\x1b[1m代理\x1b[0m  {}", mode.label());
            if let Some(c) = &current {
                if !c.url.is_empty() {
                    println!("  地址    {}", codebaby_core::engine::proxy::redact(&c.url));
                }
                if !c.no_proxy.is_empty() {
                    println!("  直连    {}", c.no_proxy.join(", "));
                }
            }
            if std::env::var(codebaby_core::engine::proxy::ENV_OVERRIDE)
                .is_ok_and(|v| !v.trim().is_empty())
            {
                println!("  \x1b[33m本次被 --proxy / --no-proxy / CODEBABY_PROXY 覆盖\x1b[0m");
            }
            let env = session::resolve_env(std::slice::from_ref(&root), None);
            return match protocols::proxy(&root, &env) {
                Ok(policy) => {
                    println!("  生效    {}（环境 {env}）", policy.describe());
                    if let codebaby_core::engine::proxy::ProxyPolicy::On(p) = &policy {
                        match codebaby_core::engine::proxy::probe(
                            p,
                            std::time::Duration::from_secs(5),
                        ) {
                            Ok(()) => println!("  \x1b[32m✓ 代理可连接\x1b[0m"),
                            Err(e) => return err(format!("{e:#}")),
                        }
                    }
                    println!("\x1b[2m本机地址（localhost / 127.0.0.1）始终直连；proxy set <地址> / on / off / unset 修改\x1b[0m");
                    0
                }
                Err(e) => err(format!("{e:#}")),
            };
        }
        Some(ProxyCmd::Set { url, bypass }) => {
            let no_proxy = match bypass {
                Some(b) => ps::parse_no_proxy(&b),
                None => current
                    .as_ref()
                    .map(|c| c.no_proxy.clone())
                    .unwrap_or_default(),
            };
            ps::build(Mode::On, &url, no_proxy)
        }
        Some(ProxyCmd::On) => match &current {
            Some(c) if !c.url.is_empty() => ps::build(Mode::On, &c.url, c.no_proxy.clone()),
            _ => Err(anyhow::anyhow!(
                "还没有设置代理地址：codebaby proxy set socks5://主机:端口"
            )),
        },
        Some(ProxyCmd::Off) => {
            let c = current
                .clone()
                .unwrap_or(codebaby_core::config::ProxyConfig {
                    enabled: false,
                    url: String::new(),
                    no_proxy: vec![],
                });
            ps::build(Mode::Off, &c.url, c.no_proxy)
        }
        Some(ProxyCmd::Unset) => Ok(None),
    };
    let next = match next {
        Ok(n) => n,
        Err(e) => return err(format!("{e:#}")),
    };
    if let Err(e) = ps::write(&root, next.as_ref()) {
        return fatal(format!("{e:#}"));
    }
    let mode = Mode::of(next.as_ref());
    match &next {
        Some(c) if mode == Mode::On => println!(
            "✓ 代理已启用：{}（codebaby.json）",
            codebaby_core::engine::proxy::redact(&c.url)
        ),
        _ => println!("✓ 代理：{}（codebaby.json）", mode.label()),
    }
    0
}

pub(crate) fn cmd_android(action: AndroidCmd) -> u8 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = session::project_root(&cwd);
    match action {
        AndroidCmd::Devices => match protocols::android_devices(root.as_deref()) {
            Ok(protocols::AndroidDevices { list, problem, via }) => {
                if let Some(v) = &via {
                    eprintln!("\x1b[2m连接：{v}\x1b[0m");
                }
                if let Some(p) = &problem {
                    eprintln!("\x1b[31m{p}\x1b[0m");
                }
                if list.is_empty() {
                    if problem.is_some() {
                        return 1;
                    }
                    return err("没有连接 Android 设备：连接手机并打开 USB 调试，或启动模拟器；远程模拟器 / 云手机用 ANDROID_SERIAL 或 android.serial 写 主机:端口");
                }
                for (id, state) in list {
                    let note = match state.as_str() {
                        "device" => "\x1b[32m可用\x1b[0m",
                        "unauthorized" => "\x1b[33m未授权：在设备上允许调试\x1b[0m",
                        "offline" => "\x1b[31m离线\x1b[0m",
                        _ => state.as_str(),
                    };
                    let remote = if codebaby_core::engine::android::is_network_serial(&id) { "  （网络）" } else { "" };
                    println!("{id}  {note}{remote}");
                }
                u8::from(problem.is_some())
            }
            Err(e) => err(format!("{e:#}")),
        },
        AndroidCmd::Snapshot { ocr, json } => match protocols::android_snapshot(root.as_deref(), ocr) {
            Ok(s) => print_snapshot(&s, json, "定位粘贴进步骤：{\"tap\": <定位>} / {\"fill\": <定位>, \"value\": \"…\"} / {\"expect\": <定位>}（codebaby guide android）"),
            Err(e) => err(format!("{e:#}")),
        },
    }
}

pub(crate) fn cmd_desktop(action: DesktopCmd) -> u8 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = session::project_root(&cwd);
    match action {
        DesktopCmd::Apps => match protocols::desktop_apps(root.as_deref()) {
            Ok(apps) => {
                for (name, bundle) in apps {
                    println!("{name}  \x1b[2m{bundle}\x1b[0m");
                }
                0
            }
            Err(e) => err(format!("{e:#}")),
        },
        DesktopCmd::Snapshot { app, window, ocr, json } => match protocols::desktop_snapshot(root.as_deref(), &app, window.as_deref(), ocr) {
            Ok(s) => print_snapshot(&s, json, "定位粘贴进步骤：{\"click\": <定位>} / {\"fill\": <定位>, \"value\": \"…\"} / {\"expect\": <定位>}（codebaby guide desktop）"),
            Err(e) => err(format!("{e:#}")),
        },
    }
}

/// `--timeout` 缺省值（与起点写死的 15 秒相同）
const VNC_DEFAULT_TIMEOUT_MS: u64 = 15_000;

pub(crate) fn cmd_vnc(action: VncCmd) -> u8 {
    use codebaby_core::vnc::{self, VncOutput, VncRequest};
    use protocols::VncAct;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = session::project_root(&cwd);
    // 子命令 → (命令名, host, 公共参数, 请求；None = probe, 不经会话)。probe 的目的就是探测一次新连接，不走会话
    let (command, host, common, req, no_session) = match action {
        VncCmd::Session { action } => return cmd_vnc_session(action),
        VncCmd::Probe { host, common } => ("probe", host, common, None, true),
        VncCmd::Snapshot {
            host,
            no_ocr,
            no_session,
            common,
        } => (
            "snapshot",
            host,
            common,
            Some(VncRequest::Snapshot { ocr: !no_ocr }),
            no_session,
        ),
        VncCmd::Click {
            host,
            text,
            nth,
            at,
            right,
            double,
            no_ocr,
            no_session,
            common,
        } => {
            let act = VncAct::Click {
                text,
                nth,
                at,
                button: if right { 3 } else { 1 },
                count: if double { 2 } else { 1 },
            };
            let ocr = common.json && !no_ocr;
            (
                "click",
                host,
                common,
                Some(VncRequest::Act { act, ocr }),
                no_session,
            )
        }
        VncCmd::Move {
            host,
            text,
            nth,
            at,
            no_ocr,
            no_session,
            common,
        } => {
            let ocr = common.json && !no_ocr;
            (
                "move",
                host,
                common,
                Some(VncRequest::Act {
                    act: VncAct::Move { text, nth, at },
                    ocr,
                }),
                no_session,
            )
        }
        VncCmd::Type {
            host,
            text,
            no_ocr,
            no_session,
            common,
        } => {
            let ocr = common.json && !no_ocr;
            (
                "type",
                host,
                common,
                Some(VncRequest::Act {
                    act: VncAct::Type(text),
                    ocr,
                }),
                no_session,
            )
        }
        VncCmd::Press {
            host,
            key,
            no_ocr,
            no_session,
            common,
        } => {
            let ocr = common.json && !no_ocr;
            (
                "press",
                host,
                common,
                Some(VncRequest::Act {
                    act: VncAct::Press(key),
                    ocr,
                }),
                no_session,
            )
        }
        VncCmd::Scroll {
            host,
            direction,
            distance,
            notches,
            at,
            no_ocr,
            no_session,
            common,
        } => {
            let ocr = common.json && !no_ocr;
            (
                "scroll",
                host,
                common,
                Some(VncRequest::Act {
                    act: VncAct::Scroll {
                        direction,
                        distance,
                        notches,
                        at,
                    },
                    ocr,
                }),
                no_session,
            )
        }
        VncCmd::Clipboard {
            host,
            set,
            no_session,
            common,
        } => (
            "clipboard",
            host,
            common,
            Some(VncRequest::Clipboard { set }),
            no_session,
        ),
        VncCmd::Drag {
            host,
            from,
            to,
            no_ocr,
            no_session,
            common,
        } => {
            let ocr = common.json && !no_ocr;
            (
                "drag",
                host,
                common,
                Some(VncRequest::Act {
                    act: VncAct::Drag { from, to },
                    ocr,
                }),
                no_session,
            )
        }
    };
    let out = match vnc_timeout(common.timeout.as_deref()) {
        Err(e) => VncOutput::failed(command, &host, false, std::time::Instant::now(), &e),
        Ok(timeout) => {
            let env = session::resolve_env(std::slice::from_ref(&cwd), common.env.as_deref());
            match &req {
                None => vnc::probe_output(root.as_deref(), &env, &host, timeout),
                Some(req) => {
                    // 有存活会话就经会话执行；没有（或连不上）就清理残留后直连，不报错
                    if !no_session {
                        if let Some(v) =
                            vnc_session_call(root.as_deref(), &env, &host, command, req)
                        {
                            return print_vnc_value(v, common.json);
                        }
                    }
                    vnc::run_direct(root.as_deref(), &env, &host, timeout, command, req)
                }
            }
        }
    };
    print_vnc(&out, common.json)
}

/// `--timeout` → 时长（缺省 15s），写错是用法错误
fn vnc_timeout(t: Option<&str>) -> anyhow::Result<std::time::Duration> {
    let ms = match t {
        None => VNC_DEFAULT_TIMEOUT_MS,
        Some(t) => config::ui::parse_duration_ms(t).map_err(|e| {
            anyhow::Error::new(codebaby_core::vnc::VncError::new(
                codebaby_core::vnc::VncErrorKind::Usage,
                format!("--timeout {t}：{e}"),
            ))
        })?,
    };
    Ok(std::time::Duration::from_millis(ms))
}

#[cfg(unix)]
fn vnc_session_call(
    root: Option<&std::path::Path>,
    env: &str,
    host: &str,
    command: &str,
    req: &codebaby_core::vnc::VncRequest,
) -> Option<serde_json::Value> {
    codebaby_core::vnc::session::try_call(root, env, host, command, req)
}

/// Windows 不支持会话：不尝试发现
#[cfg(not(unix))]
fn vnc_session_call(
    _root: Option<&std::path::Path>,
    _env: &str,
    _host: &str,
    _command: &str,
    _req: &codebaby_core::vnc::VncRequest,
) -> Option<serde_json::Value> {
    None
}

/// 打印会话回来的结果：`--json` 原样输出，否则渲染成文本。退出码取 `error.code`
fn print_vnc_value(v: serde_json::Value, json: bool) -> u8 {
    use codebaby_core::vnc::{VncErrorKind, VncOutput};
    let code = match v["error"]["code"].as_u64() {
        Some(c) => c as u8,
        None if v["ok"] == true => 0,
        None => VncErrorKind::Failed.exit_code(),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return code;
    }
    match serde_json::from_value::<VncOutput>(v) {
        Ok(out) => print_vnc(&out, false),
        Err(e) => {
            eprintln!("\x1b[31m错误: 会话的回复看不懂：{e}\x1b[0m");
            VncErrorKind::Session.exit_code()
        }
    }
}

/// `vnc session start|stop|status|serve`
#[cfg(unix)]
fn cmd_vnc_session(action: VncSessionCmd) -> u8 {
    use codebaby_core::vnc::{self, session as vs, VncOutput};
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = session::project_root(&cwd);
    let root = root.as_deref();
    let env_of = |e: Option<&str>| session::resolve_env(std::slice::from_ref(&cwd), e);
    let now = std::time::Instant::now;
    match action {
        VncSessionCmd::Start { host, common, idle } => {
            let env = env_of(common.env.as_deref());
            let out = match vnc_timeout(common.timeout.as_deref())
                .and_then(|t| Ok((t, vs::parse_idle(idle.as_deref())?)))
            {
                Ok((timeout, idle_ms)) => vs::start(root, &env, &host, timeout, idle_ms),
                Err(e) => VncOutput::failed("session-start", &host, false, now(), &e),
            };
            print_vnc(&out, common.json)
        }
        VncSessionCmd::Stop { host, all, common } => {
            let env = env_of(common.env.as_deref());
            print_vnc(&vs::stop(root, &env, host.as_deref(), all), common.json)
        }
        VncSessionCmd::Status { host, common } => {
            let env = env_of(common.env.as_deref());
            print_vnc(&vs::status(root, &env, host.as_deref()), common.json)
        }
        VncSessionCmd::Serve {
            host,
            key,
            common,
            idle,
        } => {
            let env = env_of(common.env.as_deref());
            match vnc_timeout(common.timeout.as_deref())
                .and_then(|t| Ok((t, vs::parse_idle(idle.as_deref())?)))
            {
                Ok((timeout, idle_ms)) => vs::serve(root, &env, &host, &key, timeout, idle_ms),
                Err(e) => vnc::classify(&e).exit_code(),
            }
        }
    }
}

/// Windows：会话模式不支持（D19）
#[cfg(not(unix))]
fn cmd_vnc_session(action: VncSessionCmd) -> u8 {
    use codebaby_core::vnc::{tag, VncErrorKind, VncOutput};
    let (command, host, json) = match &action {
        VncSessionCmd::Start { host, common, .. } => ("session-start", host.clone(), common.json),
        VncSessionCmd::Stop { host, common, .. } => (
            "session-stop",
            host.clone().unwrap_or_default(),
            common.json,
        ),
        VncSessionCmd::Status { host, common } => (
            "session-status",
            host.clone().unwrap_or_default(),
            common.json,
        ),
        VncSessionCmd::Serve { host, common, .. } => ("session-serve", host.clone(), common.json),
    };
    let e = tag(VncErrorKind::Session, "会话模式只支持 macOS / Linux");
    print_vnc(
        &VncOutput::failed(command, &host, false, std::time::Instant::now(), &e),
        json,
    )
}

/// 秒数 → `10m` / `1h` / `90s` 这类写法
fn human_secs(s: u64) -> String {
    if s > 0 && s.is_multiple_of(3600) {
        format!("{}h", s / 3600)
    } else if s > 0 && s.is_multiple_of(60) {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

/// 打印一条 vnc 命令的结果，返回退出码。`--json` 输出 `VncOutput`；文本模式与改造前一致，错误到 stderr
fn print_vnc(out: &codebaby_core::vnc::VncOutput, json: bool) -> u8 {
    let code = out.exit_code();
    if json {
        println!("{}", serde_json::to_string_pretty(out).unwrap_or_default());
        return code;
    }
    if let Some(e) = &out.error {
        eprintln!("\x1b[31m错误: {}\x1b[0m", e.message);
        return code;
    }
    let (dim, bold, reset) = ("\x1b[2m", "\x1b[1m", "\x1b[0m");
    match out.command.as_str() {
        "probe" => {
            let Some(p) = &out.probe else { return code };
            println!(
                "{bold}{}{reset} {dim}{}{reset}",
                if p.name.is_empty() {
                    "（无桌面名称）"
                } else {
                    &p.name
                },
                p.address
            );
            println!("  服务端   RFB {} → {}", p.server_version, p.dialect);
            println!(
                "  认证     {}{dim}（服务端提供：{}）{reset}",
                p.security,
                p.offered.join("、")
            );
            println!(
                "  分辨率   {}×{}{dim}（原生像素 {} 位 / 色深 {}）{reset}",
                p.width, p.height, p.native_bpp, p.native_depth
            );
            println!(
                "  键盘     {}",
                if p.keyboard == "mac" {
                    "mac（⌘ = Meta）"
                } else {
                    "pc"
                }
            );
            println!("  连接方式 {}", p.via);
            println!(
                "  连接用时 {} ms{dim}（首屏 {:.1} MB，画面编码 {}）{reset}",
                p.connect_ms,
                p.bytes as f64 / 1048576.0,
                p.encodings
            );
            if let Some(src) = &p.input_source {
                println!("  输入法   {src}");
            }
            if let Some(shot) = out.shot() {
                println!("{dim}截图 {}{reset}", shot.display());
            }
        }
        "snapshot" => {
            if let Some(s) = &out.snapshot {
                // 经会话的结果是 JSON 回读的：平铺的截图落在顶层 screenshot，用 shot() 取回
                let mut s = s.clone();
                s.screenshot = out.shot().map(std::path::Path::to_path_buf);
                return print_snapshot(&s, false, "定位粘贴进步骤：{\"click\": <定位>} / {\"expect\": <定位>} / {\"waitFor\": <定位>}（codebaby guide vnc）");
            }
        }
        "session-start" => {
            if let Some(i) = &out.session_info {
                if i.reused == Some(true) {
                    println!("✔ 已有会话 {}（pid {}），直接复用", i.host, i.pid);
                } else {
                    println!(
                        "✔ 会话已启动 {}（pid {}，空闲 {} 后自动退出）",
                        i.host,
                        i.pid,
                        human_secs(i.idle_secs)
                    );
                }
                println!("{dim}socket {}{reset}", i.socket);
            }
        }
        "session-stop" | "session-status" => {
            let stopped = out.command == "session-stop";
            for i in out.session_info.iter().chain(&out.sessions) {
                if stopped {
                    println!("✔ 已停止会话 {}（pid {}）", i.host, i.pid);
                } else {
                    println!(
                        "{bold}{}{reset}  {}  pid {}  环境 {}{dim}（空闲 {} 后自动退出）{reset}",
                        i.host,
                        i.address,
                        i.pid,
                        i.env,
                        human_secs(i.idle_secs)
                    );
                }
            }
            for n in &out.notes {
                println!("{n}");
            }
        }
        "clipboard" => {
            if let Some(what) = &out.action {
                println!("✔ {what}");
            } else if let Some(text) = &out.clipboard {
                print!("{text}");
                if !text.ends_with('\n') {
                    println!();
                }
            }
        }
        _ => {
            if let Some(what) = &out.action {
                println!("✔ {what}");
            }
            if let Some(shot) = out.shot() {
                println!("{dim}截图 {}{reset}", shot.display());
            }
        }
    }
    code
}

pub(crate) struct ServeCliArgs {
    pub(crate) listen: Option<String>,
    pub(crate) token: Option<String>,
    pub(crate) token_env: Option<String>,
    pub(crate) no_auth: bool,
    pub(crate) work_dir: Option<PathBuf>,
    pub(crate) max_jobs: usize,
    pub(crate) max_bundle_mb: u64,
    pub(crate) json: bool,
}

pub(crate) fn resolve_serve_listen(cli_listen: Option<&str>) -> anyhow::Result<String> {
    if let Some(addr) = cli_listen {
        let trimmed = addr.trim();
        if trimmed.is_empty() {
            anyhow::bail!("--listen 不能为空");
        }
        return Ok(trimmed.to_string());
    }
    if let Ok(env_addr) = std::env::var(codebaby_core::remote::ENV_SERVE_LISTEN) {
        let trimmed = env_addr.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    Ok(format!("127.0.0.1:{}", codebaby_core::remote::DEFAULT_PORT))
}

pub(crate) fn resolve_serve_token(
    cli_token: Option<&str>,
    cli_token_env: Option<&str>,
    no_auth: bool,
) -> anyhow::Result<Option<String>> {
    if no_auth {
        return Ok(None);
    }
    if let Some(tok) = cli_token {
        if tok.is_empty() {
            anyhow::bail!("--token 不能为空");
        }
        return Ok(Some(tok.to_string()));
    }
    if let Some(var) = cli_token_env {
        let var = var.trim();
        if var.is_empty() {
            anyhow::bail!("--token-env 不能为空");
        }
        let val = std::env::var(var)
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("环境变量 `{var}` 未设置或为空，无法读取服务端认证 Token")
            })?;
        return Ok(Some(val));
    }
    Ok(std::env::var(codebaby_core::remote::ENV_SERVE_TOKEN)
        .ok()
        .filter(|v| !v.is_empty()))
}

pub(crate) fn cmd_serve(a: ServeCliArgs) -> u8 {
    use codebaby_core::remote::server::{serve, ServeConfig, ServeInfo};
    let listen = match resolve_serve_listen(a.listen.as_deref()) {
        Ok(l) => l,
        Err(e) => return fatal(format!("{e:#}")),
    };
    let token = match resolve_serve_token(a.token.as_deref(), a.token_env.as_deref(), a.no_auth) {
        Ok(t) => t,
        Err(e) => return fatal(format!("{e:#}")),
    };
    let cfg = ServeConfig {
        listen,
        token,
        no_auth: a.no_auth,
        work_dir: a.work_dir,
        max_jobs: a.max_jobs,
        max_bundle_mb: a.max_bundle_mb,
        worker_exe: None,
    };
    let cancel = interrupt_cancel();
    let json = a.json;
    let on_ready = move |info: &ServeInfo| {
        if json {
            println!("{}", serde_json::to_string(info).unwrap_or_default());
        } else {
            println!(
                "\x1b[32m✔\x1b[0m codebaby serve 监听 http://{}  workDir={}  maxJobs={}  maxBundle={}MB  auth={}",
                info.listen_addr,
                info.work_dir.display(),
                info.max_jobs,
                info.max_bundle_mb,
                if info.auth_required { "token" } else { "disabled" }
            );
        }
        let _ = std::io::Write::flush(&mut std::io::stdout());
    };
    match serve(cfg, on_ready, cancel) {
        Ok(()) => 0,
        Err(e) => fatal(format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn serve_listen_and_token_precedence() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_listen = std::env::var_os(codebaby_core::remote::ENV_SERVE_LISTEN);
        let old_token = std::env::var_os(codebaby_core::remote::ENV_SERVE_TOKEN);

        std::env::remove_var(codebaby_core::remote::ENV_SERVE_LISTEN);
        std::env::remove_var(codebaby_core::remote::ENV_SERVE_TOKEN);

        assert_eq!(resolve_serve_listen(None).unwrap(), "127.0.0.1:17420");
        std::env::set_var(codebaby_core::remote::ENV_SERVE_LISTEN, "127.0.0.1:19999");
        assert_eq!(resolve_serve_listen(None).unwrap(), "127.0.0.1:19999");
        assert_eq!(
            resolve_serve_listen(Some("127.0.0.1:0")).unwrap(),
            "127.0.0.1:0"
        );

        assert_eq!(resolve_serve_token(None, None, false).unwrap(), None);
        std::env::set_var(codebaby_core::remote::ENV_SERVE_TOKEN, "env-tok");
        assert_eq!(
            resolve_serve_token(None, None, false).unwrap().as_deref(),
            Some("env-tok")
        );
        std::env::set_var("CODEBABY_TEST_SERVE_TOK_CUSTOM", "custom-tok");
        assert_eq!(
            resolve_serve_token(None, Some("CODEBABY_TEST_SERVE_TOK_CUSTOM"), false)
                .unwrap()
                .as_deref(),
            Some("custom-tok")
        );
        assert_eq!(
            resolve_serve_token(
                Some("cli-tok"),
                Some("CODEBABY_TEST_SERVE_TOK_CUSTOM"),
                false
            )
            .unwrap()
            .as_deref(),
            Some("cli-tok")
        );
        assert_eq!(
            resolve_serve_token(Some("cli-tok"), None, true).unwrap(),
            None
        );
        assert!(resolve_serve_token(None, Some("CODEBABY_TEST_SERVE_TOK_MISSING"), false).is_err());

        std::env::remove_var("CODEBABY_TEST_SERVE_TOK_CUSTOM");
        match old_listen {
            Some(v) => std::env::set_var(codebaby_core::remote::ENV_SERVE_LISTEN, v),
            None => std::env::remove_var(codebaby_core::remote::ENV_SERVE_LISTEN),
        }
        match old_token {
            Some(v) => std::env::set_var(codebaby_core::remote::ENV_SERVE_TOKEN, v),
            None => std::env::remove_var(codebaby_core::remote::ENV_SERVE_TOKEN),
        }
    }
}
