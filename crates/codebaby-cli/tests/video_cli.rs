//! 录屏命令行开关：解析、路径不被吞、远端拒绝（录屏语义本身不在这里测）
mod common;
use common::*;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    home: TempDir,
    scratch: TempDir,
}

impl Fixture {
    fn new(project: &str) -> Self {
        let f = Fixture {
            root: TempDir::new().unwrap(),
            home: TempDir::new().unwrap(),
            scratch: TempDir::new().unwrap(),
        };
        let d = f.root.path();
        std::fs::write(d.join("codebaby.json"), project).unwrap();
        std::fs::create_dir_all(d.join("collections")).unwrap();
        std::fs::create_dir_all(d.join("envs")).unwrap();
        std::fs::write(d.join("envs/dev.json"), r#"{"vars":{}}"#).unwrap();
        f
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.scratch.path().canonicalize().unwrap().join(name)
    }

    /// exec 用例：跑起来就写同名标记文件，用来区分「到底跑了哪几个」
    fn case(&self, name: &str) {
        let body = serde_json::json!({
            "name": name,
            "exec": {"run": format!("touch '{}'", self.marker(name).display()), "timeout": "10s"},
            "expect": {"exitCode": 0}
        });
        std::fs::write(
            self.root.path().join(format!("collections/{name}.json")),
            body.to_string(),
        )
        .unwrap();
    }

    /// 指向一个不存在的 ffmpeg：本文件的测试不碰宿主的 ffmpeg、屏幕录制权限，
    /// 开启录屏又不带 --dry-run 时前置检查必定失败（结果与宿主环境无关）
    fn cli(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .current_dir(self.root.path())
            .env("CODEBABY_HOME", self.home.path())
            .env("CODEBABY_FFMPEG", self.scratch.path().join("no-ffmpeg"))
            .env_remove("NO_COLOR")
            .output()
            .expect("启动 codebaby 失败")
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// 一个必定没人监听的本机端口
fn closed_addr() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    format!("127.0.0.1:{port}")
}

fn assert_ran_only(f: &Fixture, ran: &[&str], not_ran: &[&str]) {
    for n in ran {
        assert!(f.marker(n).exists(), "{n} 应该被运行");
    }
    for n in not_ran {
        assert!(!f.marker(n).exists(), "{n} 不应被运行");
    }
}

#[test]
fn video_flag_rejects_unknown_mode() {
    let f = Fixture::new(r#"{"version":1}"#);
    f.case("x");
    for args in [
        vec!["run", "--video=foo", "collections/x.json"],
        vec!["workflow", "k", "--video=foo"],
        vec!["verify", "--video=foo"],
    ] {
        let out = f.cli(&args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        // 报错点名取值与可选值，而不是泛泛的「未知参数」
        assert!(err.contains("--video"), "{args:?}: {err}");
        assert!(err.contains("always, failed, off"), "{args:?}: {err}");
        assert!(!err.contains("unexpected argument"), "{args:?}: {err}");
    }
    assert!(!f.marker("x").exists());
}

#[cfg(unix)]
#[test]
fn video_flag_does_not_swallow_paths() {
    // --video=off：两种位置都只跑 x，y 不跑，不改变运行行为
    for args in [
        ["run", "--video=off", "collections/x.json"],
        ["run", "collections/x.json", "--video=off"],
    ] {
        let f = Fixture::new(r#"{"version":1}"#);
        f.case("x");
        f.case("y");
        let out = f.cli(&args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert!(!stderr(&out).contains("unexpected argument"));
        assert_ran_only(&f, &["x"], &["y"]);
    }
    // 开启录屏（裸 --video / --video=failed）：路径不被当作 --video 的取值。
    // 不在宿主上真的录屏（最终审查 I2：结果不能取决于本机有没有 ffmpeg、屏幕录制权限、是不是 macOS）：
    // --dry-run 不做录屏前置检查，用它看选中了哪些用例；不带 --dry-run 时前置检查必定失败（ffmpeg 不存在）
    let video_on: [&[&str]; 3] = [
        &["run", "--video", "collections/x.json"],
        &["run", "collections/x.json", "--video"],
        &["run", "--video=failed", "collections/x.json"],
    ];
    for args in video_on {
        let f = Fixture::new(r#"{"version":1}"#);
        f.case("x");
        f.case("y");
        let dry: Vec<&str> = args.iter().copied().chain(["--dry-run"]).collect();
        let out = f.cli(&dry);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{dry:?}: {}", stderr(&out));
        assert!(text.contains("cases=1"), "{dry:?}: {text}");
        let (x, y) = (f.marker("x"), f.marker("y"));
        assert!(text.contains(&*x.to_string_lossy()), "{dry:?}: {text}");
        assert!(!text.contains(&*y.to_string_lossy()), "{dry:?}: {text}");
        assert_ran_only(&f, &[], &["x", "y"]);

        let out = f.cli(args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("无法录屏，运行未开始"), "{args:?}: {err}");
        assert!(!err.contains("unexpected argument"), "{args:?}: {err}");
        assert!(!err.contains("invalid value"), "{args:?}: {err}");
        assert_ran_only(&f, &[], &["x", "y"]);
    }
}

#[test]
fn remote_with_video_flag_is_rejected_before_connecting() {
    let f = Fixture::new(r#"{"version":1}"#);
    f.case("x");
    let addr = closed_addr();
    for args in [
        vec!["run", "--remote", addr.as_str(), "--video"],
        vec!["run", "--remote", addr.as_str(), "--video=failed"],
        vec!["workflow", "k", "--remote", addr.as_str(), "--video"],
        vec!["verify", "--remote", addr.as_str(), "--video=always"],
    ] {
        let out = f.cli(&args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("录屏"), "{args:?}: {err}");
        assert!(!err.contains("连接"), "{args:?}: {err}");
    }
}

#[test]
fn remote_with_configured_video_is_rejected_unless_overridden_off() {
    let f = Fixture::new(r#"{"version":1,"video":{"mode":"always"}}"#);
    f.case("x");
    let addr = closed_addr();
    let out = f.cli(&["run", "--remote", &addr]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("录屏"), "{err}");

    // workflow / verify 的配置路径同样拒绝
    for args in [
        vec!["workflow", "k", "--remote", addr.as_str()],
        vec!["verify", "--remote", addr.as_str()],
    ] {
        let out = f.cli(&args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("录屏"), "{args:?}: {err}");
        assert!(!err.contains("连接"), "{args:?}: {err}");
    }
    for args in [
        vec!["workflow", "k", "--remote", addr.as_str(), "--video=off"],
        vec!["verify", "--remote", addr.as_str(), "--video=off"],
    ] {
        let out = f.cli(&args);
        assert!(!stderr(&out).contains("录屏"), "{args:?}: {}", stderr(&out));
    }

    // --video=off 覆盖配置：不再被录屏检查拦下，走到远端路径（连不上，错误里不再是录屏拒绝）
    let out = f.cli(&["run", "--remote", &addr, "--video=off"]);
    let err = stderr(&out);
    assert!(!err.contains("录屏"), "{err}");
    assert!(!out.status.success(), "远端不可达应失败：{err}");
    assert!(!Path::new(&f.marker("x")).exists());
}

#[test]
fn remote_without_video_is_not_rejected() {
    // 对照：配置没有 video 时远端路径不受影响（肯定断言：不含录屏拒绝）
    let f = Fixture::new(r#"{"version":1}"#);
    let addr = closed_addr();
    let out = f.cli(&["run", "--remote", &addr]);
    assert!(!stderr(&out).contains("录屏"), "{}", stderr(&out));
}
