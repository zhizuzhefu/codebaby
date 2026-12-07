//! vnc 子命令的 `--json`、退出码、密码不外泄、不开会话时不建会话目录（模拟 VNC 服务端）
mod common;
use common::*;
use rkvm::mock::{self, Event, MockConfig, MockServer};
use serde_json::{json, Value};
use std::process::Output;
use tempfile::TempDir;

const PASSWORD_ENV: &str = "CODEBABY_VNC_PASSWORD";

/// 项目目录 + 独立的 CODEBABY_HOME
struct Fixture {
    project: TempDir,
    home: TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let f = Fixture {
            project: TempDir::new().unwrap(),
            home: TempDir::new().unwrap(),
        };
        std::fs::write(f.project.path().join("codebaby.json"), r#"{"version":1}"#).unwrap();
        f
    }

    /// 项目里写 `vnc.hosts`
    fn with_hosts(self, hosts: Value) -> Fixture {
        std::fs::write(
            self.project.path().join("codebaby.json"),
            json!({"version": 1, "vnc": {"hosts": hosts}}).to_string(),
        )
        .unwrap();
        self
    }

    fn run(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut cmd = std::process::Command::new(BIN);
        cmd.arg("vnc")
            .args(args)
            .current_dir(self.project.path())
            .env("CODEBABY_HOME", self.home.path())
            .env_remove("NO_COLOR")
            .env_remove(PASSWORD_ENV);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("启动 codebaby 失败")
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// `--json` 的输出整体解析成对象；解析不了就带上原文报错
fn json_of(o: &Output) -> Value {
    let text = stdout(o);
    let v: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("stdout 不是 JSON（{e}）：{text}\nstderr：{}", stderr(o)));
    assert!(v.is_object(), "{text}");
    v
}

/// 最外层不能有重复键：serde_json 解析会吞掉重复键，这里按文本数一遍
fn top_level_keys(text: &str) -> Vec<String> {
    let mut keys = vec![];
    let (mut depth, mut in_str, mut esc) = (0i32, false, false);
    let mut cur = String::new();
    let mut tokens: Vec<(i32, String)> = vec![];
    for c in text.chars() {
        if in_str {
            if esc {
                esc = false;
                cur.push(c);
            } else if c == '\\' {
                esc = true;
                cur.push(c);
            } else if c == '"' {
                in_str = false;
                tokens.push((depth, std::mem::take(&mut cur)));
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            ':' => {
                // 冒号前最近的字符串是键
                if let Some((d, k)) = tokens.last() {
                    if *d == 1 {
                        keys.push(k.clone());
                    }
                }
            }
            _ => {}
        }
    }
    keys
}

fn assert_png(path: &str) {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("截图 {path} 读不了：{e}"));
    assert!(
        bytes.starts_with(&[0x89, b'P', b'N', b'G']),
        "{path} 不是 PNG"
    );
}

fn mac_mock() -> MockServer {
    MockServer::start(mock::mac())
}

/// 连一个刚关掉的本机端口
fn dead_addr() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap().to_string();
    drop(l);
    a
}

fn assert_error(o: &Output, code: i32, kind: &str) {
    assert_eq!(o.status.code(), Some(code), "{}\n{}", stdout(o), stderr(o));
    let v = json_of(o);
    assert_eq!(v["ok"], json!(false), "{v}");
    assert_eq!(v["error"]["kind"], json!(kind), "{v}");
    assert_eq!(v["error"]["code"], json!(code), "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "{v}"
    );
}

/// AC21：每个子命令都有 --json，字段与 D11 一致
#[test]
fn json_for_every_command() {
    let m = mac_mock();
    let f = Fixture::new();
    let host = m.addr.as_str();
    let run = |args: &[&str]| -> (Value, Output) {
        let mut a: Vec<&str> = args.to_vec();
        a.extend(["--json", "--no-session"]);
        // probe 没有 --no-session
        if args[0] == "probe" {
            a.pop();
        }
        let o = f.run(&a, &[]);
        assert_eq!(
            o.status.code(),
            Some(0),
            "{args:?}\n{}\n{}",
            stdout(&o),
            stderr(&o)
        );
        let v = json_of(&o);
        assert_eq!(v["ok"], json!(true), "{args:?} {v}");
        assert_eq!(v["command"], json!(args[0]), "{v}");
        assert_eq!(v["host"], json!(host), "{v}");
        assert_eq!(v["session"], json!(false), "{v}");
        assert!(v["elapsedMs"].is_number(), "{v}");
        (v, o)
    };

    let (v, _) = run(&["probe", host]);
    assert_eq!(v["probe"]["width"], json!(64), "{v}");
    assert_eq!(v["probe"]["height"], json!(48), "{v}");
    assert_png(v["screenshot"].as_str().unwrap());

    let (v, o) = run(&["snapshot", host, "--no-ocr"]);
    for k in ["location", "title", "elements", "screenshot"] {
        assert!(!v[k].is_null(), "snapshot 缺 {k}：{v}");
    }
    assert!(v["elements"].is_array(), "{v}");
    let keys = top_level_keys(&stdout(&o));
    let mut dedup = keys.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(keys.len(), dedup.len(), "有重复键：{keys:?}");
    assert!(keys.contains(&"screenshot".to_string()), "{keys:?}");

    let actions: [(&[&str], Option<Value>); 6] = [
        (
            &["click", host, "--at", "10,10"],
            Some(json!({"x": 10, "y": 10})),
        ),
        (
            &["move", host, "--at", "5,5"],
            Some(json!({"x": 5, "y": 5})),
        ),
        (&["type", host, "hi"], None),
        (&["press", host, "Enter"], None),
        (&["scroll", host, "down"], None),
        (&["drag", host, "--from", "1,1", "--to", "20,20"], None),
    ];
    for (args, point) in actions {
        let (v, o) = run(args);
        assert!(
            v["action"].as_str().is_some_and(|a| !a.is_empty()),
            "{args:?} 缺 action：{v}"
        );
        assert_png(v["screenshot"].as_str().unwrap());
        if let Some(p) = point {
            assert_eq!(v["point"], p, "{v}");
        }
        if args[0] == "type" {
            // 否定：输入的文字不回显
            assert!(!stdout(&o).contains("\"hi\""), "{}", stdout(&o));
            assert_eq!(v["action"], json!("输入 2 个字符"), "{v}");
        }
    }
    // 肯定：mock 确实收到了 h、i 的按键
    let keys = m.keys_down();
    assert!(
        keys.windows(2).any(|w| w == ['h' as u32, 'i' as u32]),
        "{keys:x?}"
    );

    let (v, _) = run(&["clipboard", host, "--set", "abc"]);
    assert_eq!(v["clipboard"], json!("abc"), "{v}");
    let (v, _) = run(&["clipboard", host]);
    assert_eq!(v["clipboard"], json!("abc"), "{v}");
}

/// AC22：不带 --json 时文本输出与起点一致
#[test]
fn text_mode_unchanged() {
    let m = mac_mock();
    let f = Fixture::new();
    let o = f.run(&["click", &m.addr, "--at", "10,10", "--no-session"], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let text = strip_ansi(&stdout(&o));
    let mut lines = text.lines();
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("✔ 点击 (10, 10) @ (10, 10)"),
        "{text}"
    );
    assert!(lines.next().unwrap().contains("截图 "), "{text}");

    let o = f.run(&["probe", &m.addr], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(
        strip_ansi(&stdout(&o)).contains("分辨率   64×48"),
        "{}",
        stdout(&o)
    );

    // 剪贴板的文本模式
    let o = f.run(&["clipboard", &m.addr, "--set", "abc", "--no-session"], &[]);
    assert!(
        strip_ansi(&stdout(&o)).starts_with("✔ 已写入远端剪贴板（3 个字符，已读回确认）"),
        "{}",
        stdout(&o)
    );
    let o = f.run(&["clipboard", &m.addr, "--no-session"], &[]);
    assert_eq!(stdout(&o), "abc\n");
}

/// AC23：动作后读屏（OCR）；--no-ocr 跳过；文本模式不做
#[test]
fn screen_after_action() {
    let m = mac_mock();
    let f = Fixture::new();
    let o = f.run(
        &["click", &m.addr, "--at", "10,10", "--json", "--no-session"],
        &[],
    );
    assert_eq!(o.status.code(), Some(0), "{}\n{}", stdout(&o), stderr(&o));
    let v = json_of(&o);
    if cfg!(target_os = "macos") {
        assert!(v["screen"]["elements"].is_array(), "{v}");
        assert!(
            std::path::Path::new(v["screen"]["screenshot"].as_str().unwrap()).exists(),
            "{v}"
        );
        assert!(v.get("screenNote").is_none(), "{v}");
    } else {
        assert!(v.get("screen").is_none(), "{v}");
        assert!(v["screenNote"].as_str().unwrap().contains("OCR"), "{v}");
    }

    let o = f.run(
        &[
            "click",
            &m.addr,
            "--at",
            "10,10",
            "--json",
            "--no-session",
            "--no-ocr",
        ],
        &[],
    );
    let v = json_of(&o);
    assert!(
        v.get("screen").is_none() && v.get("screenNote").is_none(),
        "{v}"
    );

    // 文本模式不做 OCR，也不多出输出
    let o = f.run(&["click", &m.addr, "--at", "10,10", "--no-session"], &[]);
    assert_eq!(stdout(&o).lines().count(), 2, "{}", stdout(&o));
}

/// AC24：退出码表
#[test]
fn exit_codes() {
    let m = mac_mock();
    let f = Fixture::new().with_hosts(json!({
        "box": {"address": m.addr},
        "locked": {"address": m.addr, "passwordEnv": "CB_TEST_VNC_PW_UNSET"}
    }));
    let fx = &f;
    let j = |args: &[&str], envs: &[(&str, &str)]| {
        let mut a = args.to_vec();
        a.extend(["--json", "--no-session"]);
        fx.run(&a, envs)
    };

    // 0
    let o = j(&["press", &m.addr, "Enter"], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
    assert_eq!(json_of(&o)["ok"], json!(true));

    // 2 usage
    assert_error(&j(&["click", &m.addr], &[]), 2, "usage");
    assert_error(&j(&["scroll", &m.addr, "sideways"], &[]), 2, "usage");
    assert_error(&j(&["click", "nobox", "--at", "1,1"], &[]), 2, "usage");
    assert_error(
        &j(&["click", &m.addr, "--at", "1,1", "--timeout", "abc"], &[]),
        2,
        "usage",
    );

    // 3 connect
    let dead = dead_addr();
    assert_error(&j(&["press", &dead, "Enter"], &[]), 3, "connect");

    // 4 auth
    let locked = MockServer::start(MockConfig {
        password: Some("pw-0123456789".into()),
        ..Default::default()
    });
    assert_error(
        &j(
            &["press", &locked.addr, "Enter"],
            &[(PASSWORD_ENV, "wrong-0123456789")],
        ),
        4,
        "auth",
    );
    assert_error(&j(&["press", "locked", "Enter"], &[]), 4, "auth");

    // 5 notFound（需要 OCR，只有 macOS）
    if cfg!(target_os = "macos") {
        assert_error(
            &j(&["click", &m.addr, "--text", "不存在的文字"], &[]),
            5,
            "notFound",
        );
    }

    // 6 timeout：只 accept 不说话
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_addr = silent.local_addr().unwrap().to_string();
    let _hold = std::thread::spawn(move || {
        let mut held = vec![];
        for s in silent.incoming().flatten() {
            held.push(s);
        }
    });
    let t = std::time::Instant::now();
    let o = j(&["press", &silent_addr, "Enter", "--timeout", "1s"], &[]);
    assert!(
        t.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        t.elapsed()
    );
    assert_error(&o, 6, "timeout");

    // 不带 --json：同样的退出码，stderr 有「错误:」，stdout 为空
    let o = f.run(&["press", &dead, "Enter", "--no-session"], &[]);
    assert_eq!(o.status.code(), Some(3));
    assert!(strip_ansi(&stderr(&o)).contains("错误:"), "{}", stderr(&o));
    assert!(stdout(&o).is_empty(), "{}", stdout(&o));
    let o = f.run(&["click", &m.addr, "--no-session"], &[]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stdout(&o).is_empty(), "{}", stdout(&o));

    // clap 自己的用法错误（缺 host）仍是 2
    let o = f.run(&["click", "--no-session"], &[]);
    assert_eq!(o.status.code(), Some(2), "{}", stderr(&o));
}

/// AC25：密码不出现在任何输出里
#[test]
fn password_never_printed() {
    let m = MockServer::start(MockConfig {
        password: Some("pw-0123456789".into()),
        ..Default::default()
    });
    let f = Fixture::new();

    // 肯定：密码确实被用上了
    let o = f.run(
        &["press", &m.addr, "Enter", "--json", "--no-session"],
        &[(PASSWORD_ENV, "pw-0123456789")],
    );
    assert_eq!(o.status.code(), Some(0), "{}\n{}", stdout(&o), stderr(&o));
    assert_eq!(json_of(&o)["ok"], json!(true));
    assert!(
        m.events()
            .iter()
            .any(|e| matches!(e, Event::Key { down: true, .. })),
        "密码正确时按键应到达远端"
    );
    let all = format!("{}{}", stdout(&o), stderr(&o));
    assert!(!all.contains("pw-0123456789"), "{all}");

    // 错误密码：报认证失败，且两个密码都不出现
    for extra in [vec!["--json"], vec![]] {
        let mut args = vec!["press", &m.addr, "Enter", "--no-session"];
        args.extend(extra);
        let o = f.run(&args, &[(PASSWORD_ENV, "wrong-0123456789")]);
        let all = format!("{}{}", stdout(&o), stderr(&o));
        assert!(all.contains("认证失败"), "{all}");
        assert!(!all.contains("wrong-0123456789"), "{all}");
        assert!(!all.contains("pw-0123456789"), "{all}");
    }
}

/// AC33：不开会话时 vnc 子命令不在会话目录下创建任何文件
#[test]
fn no_session_dir_without_session() {
    let m = mac_mock();
    let f = Fixture::new();
    for args in [
        vec!["click", &m.addr, "--at", "1,1", "--json"],
        vec!["click", &m.addr, "--at", "1,1", "--no-session"],
        vec!["snapshot", &m.addr, "--no-ocr", "--json"],
    ] {
        let o = f.run(&args, &[]);
        assert_eq!(o.status.code(), Some(0), "{args:?}\n{}", stderr(&o));
    }
    let o = f.run(&["probe", &m.addr], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(
        !f.home.path().join("run").exists(),
        "不开会话不应建 run 目录"
    );
    // 肯定：命令确实连到了远端
    assert!(m.connections() >= 4, "{}", m.connections());
}

/// AC34：文档同步（guide vnc / cli.md / README.md）
#[test]
fn guide_documents_ai_usage() {
    let dir = TempDir::new().unwrap();
    let o = run_cli(&["guide", "vnc"], dir.path());
    assert!(o.status.success(), "{}", stderr(&o));
    let vnc = stdout(&o);

    assert!(
        vnc.contains("## 给 AI / 脚本调用"),
        "缺「给 AI / 脚本调用」小节"
    );

    // D11：VncOutput 全部字段 + ProbeInfo / SessionInfo 关键字段
    for field in [
        "ok",
        "command",
        "host",
        "session",
        "elapsedMs",
        "action",
        "point",
        "screenshot",
        "location",
        "title",
        "elements",
        "screen",
        "screenNote",
        "clipboard",
        "probe",
        "sessionInfo",
        "sessions",
        "notes",
        "error",
        "nativeBpp",
        "nativeDepth",
        "inputSource",
        "idleSecs",
        "startedAtMs",
        "reused",
    ] {
        assert!(
            vnc.contains(&format!("`{field}`")),
            "guide vnc 缺字段 `{field}`"
        );
    }

    // D12：退出码表遍历 VncErrorKind::ALL + Ruling 的 TCP 连接阶段超时归 6
    assert!(vnc.contains("| 退出码 | kind | 含义 |"), "缺退出码表头");
    assert!(vnc.contains("| 0 | — |"), "缺退出码 0 行");
    for kind in codebaby_core::vnc::VncErrorKind::ALL {
        let name = serde_json::to_value(kind).unwrap();
        let name = name.as_str().unwrap();
        let prefix = format!("| {} | `{name}` |", kind.exit_code());
        assert!(vnc.contains(&prefix), "guide vnc 缺退出码行：{prefix}");
    }
    assert!(
        vnc.contains("TCP 连接阶段超时归 6"),
        "退出码表需写明「TCP 连接阶段超时归 6」"
    );

    // 会话用法、参数、清理说明（Ruling：允许保留空 <key>.lock）
    for needle in [
        "vnc session start",
        "vnc session stop",
        "vnc session status",
        "--no-session",
        "--timeout",
        "--no-ocr",
        "--idle",
        "snapshot --json",
        "screen.elements",
        ".sock",
        ".json",
        ".lock",
        "避免会话竞争",
        "Windows",
        "macOS",
    ] {
        assert!(vnc.contains(needle), "guide vnc 缺：{needle}");
    }

    // cli.md
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cli_md = std::fs::read_to_string(root.join("docs/guide/cli.md")).unwrap();
    for needle in [
        "--json",
        "--timeout",
        "--no-session",
        "--no-ocr",
        "vnc session",
        "case new",
        "--exec",
        "guide exec",
    ] {
        assert!(cli_md.contains(needle), "cli.md 缺：{needle}");
    }

    // README.md
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    for needle in ["exec", "本机命令", "vnc", "--json", "会话"] {
        assert!(readme.contains(needle), "README.md 缺：{needle}");
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}
