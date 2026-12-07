//! exec 用例（本机命令）：脚手架、运行、断言、捕获
mod common;
use common::*;
use serde_json::{json, Value};
use tempfile::TempDir;

/// `case new --exec` 生成可直接运行的用例（validate 零问题由 exec_validate 覆盖）
#[test]
fn new_exec_case_cli() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    std::fs::write(d.join("codebaby.json"), r#"{"version":1}"#).unwrap();
    let out = run_cli(
        &[
            "case",
            "new",
            "collections/x",
            "查缓存",
            "--exec",
            "redis-cli GET k",
        ],
        d,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let file = d.join("collections/x/01-查缓存.json");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(
        doc,
        json!({
            "name": "查缓存",
            "exec": {"run": "redis-cli GET k", "timeout": "10s"},
            "expect": {"exitCode": 0}
        })
    );

    // 命令写空：报错、不落盘
    let out = run_cli(&["case", "new", "collections/x", "空", "--exec", "  "], d);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("写要执行的命令"));
    assert!(!d.join("collections/x/02-空.json").exists());

    // 与别的协议参数互斥
    let out = run_cli(
        &[
            "case",
            "new",
            "collections/x",
            "冲突",
            "--exec",
            "echo hi",
            "--vnc",
            "box",
        ],
        d,
    );
    assert_eq!(out.status.code(), Some(2));
}

/// 运行 exec 用例（命令是 POSIX shell，只在类 Unix 上跑）
#[cfg(unix)]
mod run {
    use super::common::*;
    use serde_json::Value;
    use std::path::PathBuf;
    use std::process::{Command, Output};
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    /// exec 夹具项目：根目录、`CODEBABY_HOME`、marker 所在的临时目录
    struct Fixture {
        root: TempDir,
        home: TempDir,
        scratch: TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let root = TempDir::new().unwrap();
            let home = TempDir::new().unwrap();
            let scratch = TempDir::new().unwrap();
            let d = root.path();
            std::fs::write(d.join("codebaby.json"), r#"{"version":1}"#).unwrap();
            std::fs::create_dir_all(d.join("envs")).unwrap();
            let marker = scratch.path().canonicalize().unwrap().join("marker");
            let env = serde_json::json!({"vars": {
                "who": "bob",
                "redisPass": {"value": "exec-secret-0123456789", "secret": true},
                "marker": marker.to_string_lossy(),
            }});
            std::fs::write(d.join("envs/dev.json"), env.to_string()).unwrap();
            std::fs::create_dir_all(d.join("collections/ex")).unwrap();
            Fixture {
                root,
                home,
                scratch,
            }
        }

        fn root(&self) -> PathBuf {
            self.root.path().canonicalize().unwrap()
        }

        fn marker(&self) -> PathBuf {
            self.scratch.path().canonicalize().unwrap().join("marker")
        }

        fn case(&self, name: &str, body: &str) {
            write_case(self.root.path(), &format!("ex/{name}"), body);
        }

        fn cli(&self, args: &[&str]) -> Output {
            Command::new(BIN)
                .args(args)
                .current_dir(self.root.path())
                .env("CODEBABY_HOME", self.home.path())
                .env_remove("NO_COLOR")
                .output()
                .expect("启动 codebaby 失败")
        }

        fn report(&self, args: &[&str]) -> (Value, Output) {
            let out = self.cli(args);
            let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
                panic!(
                    "报告不是 JSON：{e}\n{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            });
            (v, out)
        }
    }

    fn find<'a>(r: &'a Value, file_suffix: &str) -> &'a Value {
        r["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["file"].as_str().unwrap().ends_with(file_suffix))
            .unwrap_or_else(|| panic!("报告里没有 {file_suffix}：{r:#}"))
    }

    fn test_by_expr<'a>(c: &'a Value, expr: &str) -> &'a Value {
        c["tests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["expr"] == expr)
            .unwrap_or_else(|| panic!("没有断言 {expr}：{c:#}"))
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c2 in chars.by_ref() {
                    if c2 == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    fn text(out: &Output) -> String {
        strip_ansi(&String::from_utf8_lossy(&out.stdout))
    }

    #[test]
    fn runs_and_asserts_json_stdout() {
        let f = Fixture::new();
        f.case(
            "01-x.json",
            r#"{"exec":{"run":"printf '{\"n\":1,\"name\":\"{{who}}\"}'"},"expect":{"exitCode":0,"body":{"n":1,"name":"bob"}}}"#,
        );
        let (r, out) = f.report(&["run", "collections/ex", "--report", "json"]);
        assert_eq!(out.status.code(), Some(0), "{r:#}");
        let c = find(&r, "01-x.json");
        assert_eq!(c["protocol"], "exec");
        assert_eq!(c["method"], "EXEC");
        assert_eq!(c["status"], 0);
        assert_eq!(c["request"]["method"], "EXEC");
        let url = c["request"]["url"].as_str().unwrap();
        assert!(url.contains("bob") && !url.contains("{{who}}"), "{url}");
        assert_eq!(c["response"]["body"], "{\"n\":1,\"name\":\"bob\"}");
        let t = test_by_expr(c, "body.n = 1");
        assert_eq!(t["pass"], true);
        assert_eq!(t["actual"], "1");
    }

    #[test]
    fn exit_code_rules() {
        let f = Fixture::new();
        f.case("01-bare3.json", r#"{"exec":{"run":"exit 3"}}"#);
        f.case("02-bare0.json", r#"{"exec":{"run":"exit 0"}}"#);
        f.case(
            "03-want3.json",
            r#"{"exec":{"run":"exit 3"},"expect":{"exitCode":3}}"#,
        );
        f.case(
            "04-any.json",
            r#"{"exec":{"run":"exit 3"},"expect":{"exitCode":[0,3]}}"#,
        );
        let (r, _) = f.report(&["run", "collections/ex", "--report", "json"]);

        let c = find(&r, "01-bare3.json");
        assert_eq!(c["passed"], false);
        assert_eq!(c["status"], 3);
        let tests = c["tests"].as_array().unwrap();
        assert_eq!(tests.len(), 1, "{c:#}");
        assert_eq!(tests[0]["expr"], "exitCode = 0");
        assert_eq!(tests[0]["pass"], false);
        assert_eq!(tests[0]["detail"], "实际 3");
        assert_eq!(tests[0]["actual"], "3");

        let c = find(&r, "02-bare0.json");
        assert_eq!(c["passed"], true, "{c:#}");
        let tests = c["tests"].as_array().unwrap();
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0]["expr"], "exitCode = 0");
        assert_eq!(tests[0]["pass"], true);

        let c = find(&r, "03-want3.json");
        assert_eq!(c["passed"], true, "{c:#}");
        assert!(c["tests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["expr"] != "exitCode = 0"));

        let c = find(&r, "04-any.json");
        assert_eq!(c["passed"], true, "{c:#}");
        assert_eq!(test_by_expr(c, "exitCode ∈ [0, 3]")["pass"], true);

        // 终端状态列显示退出码
        let out = f.cli(&["run", "collections/ex"]);
        let t = text(&out);
        let line = t
            .lines()
            .find(|l| l.contains("bare3"))
            .unwrap_or_else(|| panic!("{t}"));
        let norm = line.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(norm.contains("exit 3 3 "), "{norm}");
        assert!(!norm.contains("完成") && !norm.contains(" - "), "{norm}");
    }

    #[test]
    fn stdout_stderr_assertions() {
        let f = Fixture::new();
        f.case(
            "01-ok.json",
            r#"{"exec":{"run":"echo hello; echo oops 1>&2"},"expect":{"stdout":"hello","stderr":{"contains":"oops"}}}"#,
        );
        f.case(
            "02-bad.json",
            r#"{"exec":{"run":"echo hello; echo oops 1>&2"},"expect":{"stdout":{"contains":"bye"}}}"#,
        );
        let (r, _) = f.report(&["run", "collections/ex", "--report", "json"]);
        let c = find(&r, "01-ok.json");
        assert_eq!(c["passed"], true, "{c:#}");
        assert_eq!(c["response"]["body"], "hello\n");
        assert_eq!(c["response"]["stderr"], "oops\n");
        let c = find(&r, "02-bad.json");
        assert_eq!(c["passed"], false);
        let t = test_by_expr(c, "stdout contains \"bye\"");
        assert_eq!(t["pass"], false);
        assert_eq!(t["actual"], "hello");
    }

    #[test]
    fn captures_feed_next_case() {
        let f = Fixture::new();
        f.case(
            "01-a.json",
            r#"{"exec":{"run":"printf '{\"id\":\"u-7\"}'; echo warn-1 1>&2"},"capture":{"id":"id","out":"exec:stdout","err":"exec:stderr","code":"exec:exitCode"}}"#,
        );
        f.case(
            "02-b.json",
            r#"{"exec":{"run":"echo '{{id}}|{{out}}|{{err}}|{{code}}'"},"expect":{"stdout":"u-7|{\"id\":\"u-7\"}|warn-1|0"}}"#,
        );
        f.case(
            "03-h.json",
            r#"{"exec":{"run":"echo hi"},"capture":{"h":"header:X"}}"#,
        );
        // post 脚本里 res.text() / res.status / res.stderr 是 stdout / 退出码 / stderr
        f.case(
            "04-post.json",
            r#"{"exec":{"run":"echo o; echo e-9 1>&2"},"post":"vars.p = res.stderr.trim() + '/' + res.status + '/' + res.text().trim()"}"#,
        );
        f.case(
            "05-use.json",
            r#"{"exec":{"run":"echo '{{p}}'"},"expect":{"stdout":"e-9/0/o"}}"#,
        );
        let (r, _) = f.report(&["run", "collections/ex", "--report", "json"]);
        assert_eq!(find(&r, "05-use.json")["passed"], true, "{r:#}");
        assert_eq!(find(&r, "01-a.json")["passed"], true, "{r:#}");
        assert_eq!(find(&r, "02-b.json")["passed"], true, "{r:#}");
        let c = find(&r, "03-h.json");
        assert_eq!(c["passed"], false);
        assert!(
            c["tests"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["pass"] == false
                    && t["detail"]
                        .as_str()
                        .unwrap_or("")
                        .contains("exec 用例没有响应头")),
            "{c:#}"
        );
    }

    #[test]
    fn timeout_kills_process_group() {
        let f = Fixture::new();
        f.case(
            "01-slow.json",
            r#"{"exec":{"run":"(sleep 2; touch '{{marker}}') & sleep 30","timeout":"300ms"}}"#,
        );
        let started = Instant::now();
        let (r, _) = f.report(&["run", "collections/ex", "--report", "json"]);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let c = find(&r, "01-slow.json");
        assert_eq!(c["passed"], false);
        let e = c["error"].as_str().unwrap();
        assert!(e.contains("没有结束"), "{e}");
        assert_eq!(e, "命令在 300ms 内没有结束，已结束整个进程组");
        assert!(c["response"].is_null(), "超时不写响应快照：{c:#}");
        std::thread::sleep(Duration::from_secs(3));
        assert!(!f.marker().exists(), "孙进程没有被结束");

        // 对照：同一形状、不超时，孙进程会创建 marker（证明 touch 写法有效）
        f.case(
            "01-slow.json",
            r#"{"exec":{"run":"(sleep 1; touch '{{marker}}') & sleep 2","timeout":"10s"}}"#,
        );
        let (r, _) = f.report(&["run", "collections/ex", "--report", "json"]);
        assert_eq!(find(&r, "01-slow.json")["passed"], true, "{r:#}");
        assert!(f.marker().exists(), "对照：不超时时 marker 应被创建");
    }

    #[test]
    fn timeout_error_carries_stderr_tail() {
        let f = Fixture::new();
        f.case(
            "01-slow.json",
            r#"{"exec":{"run":"echo waiting-for-db 1>&2; sleep 30","timeout":"300ms"}}"#,
        );
        let (r, _) = f.report(&["run", "collections/ex", "--report", "json"]);
        let c = find(&r, "01-slow.json");
        assert_eq!(
            c["error"],
            "命令在 300ms 内没有结束，已结束整个进程组\nstderr: waiting-for-db"
        );
    }

    #[test]
    fn output_is_capped() {
        let f = Fixture::new();
        f.case(
            "01-big.json",
            r#"{"exec":{"run":"head -c 2000000 /dev/zero | tr '\\0' a"}}"#,
        );
        let started = Instant::now();
        let (r, _) = f.report(&["run", "collections/ex", "--report", "json"]);
        assert!(started.elapsed() < Duration::from_secs(10));
        let c = find(&r, "01-big.json");
        assert_eq!(c["passed"], true, "{}", c["error"]);
        assert_eq!(c["response"]["size"], 2_000_000);
        assert_eq!(c["response"]["truncated"], true);
        assert_eq!(
            c["response"]["body"].as_str().unwrap().chars().count(),
            8000
        );
        assert!(
            c["logs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l.as_str().unwrap().contains("超过 1 MiB")),
            "{:#}",
            c["logs"]
        );
    }

    #[test]
    fn cwd_and_env() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.root.path().join("sub")).unwrap();
        f.case("01-root.json", r#"{"exec":{"run":"pwd -P"}}"#);
        f.case("02-sub.json", r#"{"exec":{"run":"pwd -P","cwd":"sub"}}"#);
        f.case(
            "03-env.json",
            r#"{"exec":{"run":"echo \"$GREETING:$HOME\"","env":{"GREETING":"hi {{who}}"}}}"#,
        );
        f.case(
            "04-nope.json",
            r#"{"exec":{"run":"touch '{{marker}}'","cwd":"nope"}}"#,
        );
        let (r, _) = f.report(&["run", "collections/ex", "--report", "json"]);
        let root = f.root();

        let c = find(&r, "01-root.json");
        assert_eq!(
            c["response"]["body"].as_str().unwrap().trim_end(),
            root.to_string_lossy()
        );
        assert_eq!(c["request"]["cwd"], root.to_string_lossy().as_ref());

        let c = find(&r, "02-sub.json");
        let body = c["response"]["body"].as_str().unwrap().trim_end();
        assert!(body.ends_with("/sub"), "{body}");
        assert_eq!(
            c["request"]["cwd"],
            root.join("sub").to_string_lossy().as_ref()
        );

        let c = find(&r, "03-env.json");
        let home = std::env::var("HOME").unwrap();
        assert_eq!(c["response"]["body"], format!("hi bob:{home}\n"));
        assert_eq!(c["request"]["headers"][0][0], "GREETING");
        assert_eq!(c["request"]["headers"][0][1], "hi bob");

        let c = find(&r, "04-nope.json");
        assert_eq!(c["passed"], false);
        let e = c["error"].as_str().unwrap();
        assert!(e.contains("工作目录不存在"), "{e}");
        assert!(!f.marker().exists());
    }

    #[test]
    fn dry_run_does_not_execute() {
        let f = Fixture::new();
        f.case("01-touch.json", r#"{"exec":{"run":"touch '{{marker}}'"}}"#);
        let marker = f.marker();
        let out = f.cli(&["run", "collections/ex", "--dry-run", "-v"]);
        assert!(!marker.exists(), "dry-run 执行了命令");
        let t = text(&out);
        assert!(t.contains("sh -c"), "{t}");
        assert!(t.contains(marker.to_string_lossy().as_ref()), "{t}");

        let (r, _) = f.report(&["run", "collections/ex", "--dry-run", "--report", "json"]);
        assert!(!marker.exists());
        let c = find(&r, "01-touch.json");
        assert_eq!(
            c["curl"],
            format!(
                "cd '{}' && sh -c 'touch '\\''{}'\\'''",
                f.root().display(),
                marker.display()
            )
        );
        assert!(c["error"].is_null(), "{c:#}");

        // 对照：去掉 --dry-run 真正执行，marker 被创建（证明 touch 写法有效）
        let out = f.cli(&["run", "collections/ex"]);
        assert!(out.status.success(), "{}", text(&out));
        assert!(marker.exists(), "对照：真正执行时 marker 应被创建");
    }

    /// 在 codebaby 自己的进程组里起 `run`（模拟终端前台进程组）
    fn spawn_run(f: &Fixture) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        Command::new(BIN)
            .args(["run", "collections/ex"])
            .current_dir(f.root.path())
            .env("CODEBABY_HOME", f.home.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap()
    }

    fn wait_with_deadline(
        child: &mut std::process::Child,
        max: Duration,
    ) -> std::process::ExitStatus {
        let started = Instant::now();
        loop {
            if let Some(st) = child.try_wait().unwrap() {
                return st;
            }
            if started.elapsed() > max {
                let _ = child.kill();
                panic!("codebaby {max:?} 内没有退出");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 终端 Ctrl-C（SIGINT 发给 codebaby 所在的前台进程组）：exec 命令在自己的进程组里收不到，
    /// 由 codebaby 取消运行、结束命令的整个进程组，命令的副作用不会发生
    #[test]
    fn interrupt_kills_command_group() {
        let f = Fixture::new();
        f.case(
            "01-slow.json",
            r#"{"exec":{"run":"sleep 4; touch '{{marker}}'","timeout":"30s"}}"#,
        );
        let mut child = spawn_run(&f);
        std::thread::sleep(Duration::from_secs(1));
        let pgid = child.id();
        let st = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("kill -INT -- -{pgid}"))
            .status()
            .unwrap();
        assert!(st.success());
        let st = wait_with_deadline(&mut child, Duration::from_secs(3));
        assert_eq!(st.code(), Some(130), "{st:?}");
        std::thread::sleep(Duration::from_secs(5));
        assert!(!f.marker().exists(), "Ctrl-C 后命令仍在运行");

        // 对照：不发信号时命令跑完，marker 被创建
        let mut child = spawn_run(&f);
        let st = wait_with_deadline(&mut child, Duration::from_secs(10));
        assert_eq!(st.code(), Some(0), "{st:?}");
        assert!(f.marker().exists(), "对照：不中断时 marker 应被创建");
    }

    #[test]
    fn leftover_var_blocks() {
        let f = Fixture::new();
        f.case(
            "01-left.json",
            r#"{"exec":{"run":"touch '{{marker}}'; echo {{nobody}}"}}"#,
        );
        let (r, _) = f.report(&["run", "collections/ex", "--report", "json"]);
        let c = find(&r, "01-left.json");
        assert_eq!(c["passed"], false);
        assert!(c["error"].as_str().unwrap().contains("nobody"), "{c:#}");
        assert!(!f.marker().exists());
    }

    /// stderr 进响应快照与 -o 文件，secret 变量值在两处都脱敏
    #[test]
    fn stderr_in_snapshot_and_output_file_is_redacted() {
        let f = Fixture::new();
        f.case(
            "01-s.json",
            r#"{"exec":{"run":"echo out-{{redisPass}}; echo err-{{redisPass}} 1>&2"}}"#,
        );
        let out_dir = f.scratch.path().join("out");
        let (r, _) = f.report(&[
            "run",
            "collections/ex",
            "--report",
            "json",
            "-o",
            out_dir.to_str().unwrap(),
        ]);
        let c = find(&r, "01-s.json");
        assert_eq!(c["response"]["stderr"], "err-****\n");
        assert_eq!(c["response"]["body"], "out-****\n");
        let file = out_dir.join("collections/ex/01-s.resp.json");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved["stderr"], "err-****\n");
        assert_eq!(saved["body"], "out-****\n");
        assert_eq!(saved["status"], 0);
        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(!raw.contains("exec-secret-0123456789"));
    }

    #[test]
    fn send_prints_streams() {
        let f = Fixture::new();
        f.case(
            "01-x.json",
            r#"{"exec":{"run":"echo out; echo err 1>&2; exit 2"}}"#,
        );
        let out = f.cli(&["send", "collections/ex/01-x.json"]);
        let t = text(&out);
        for want in ["标准输出", "out", "标准错误", "err", "状态 2"] {
            assert!(t.contains(want), "缺 {want}：{t}");
        }

        // 标准错误段与响应体同样经 secret 变量脱敏
        f.case(
            "02-s.json",
            r#"{"exec":{"run":"echo e={{redisPass}} 1>&2"}}"#,
        );
        let t = text(&f.cli(&["send", "collections/ex/02-s.json"]));
        assert!(t.contains("标准错误") && t.contains("e=****"), "{t}");
        assert!(!t.contains("exec-secret-0123456789"), "{t}");
    }
}
