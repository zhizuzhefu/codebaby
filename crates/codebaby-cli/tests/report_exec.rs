//! exec 用例的打码与报告展示（AC13、AC14）
#![cfg(unix)]
mod common;

use common::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

const SECRET_VAR: &str = "exec-secret-0123456789";
const LIT_PASS: &str = "lit-pass-0123456789";
const OPT_PASS: &str = "opt-pass-0123456789";
const ENV_TOK: &str = "env-tok-0123456789";
const JSON_PW: &str = "json-pw-0123456789";
const JSON_TOK: &str = "json-tok-0123456789";
const STDOUT_FAIL_PW: &str = "stdout-fail-pw-0123456789";
const STDERR_FAIL_SEC: &str = "stderr-fail-sec-0123456789";

const S: [&str; 4] = [SECRET_VAR, LIT_PASS, OPT_PASS, ENV_TOK];
const F: [&str; 4] = [JSON_PW, JSON_TOK, STDOUT_FAIL_PW, STDERR_FAIL_SEC];

struct ExecFixture {
    root: TempDir,
    home: TempDir,
}

impl ExecFixture {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let d = root.path();
        std::fs::write(d.join("codebaby.json"), r#"{"version":1}"#).unwrap();
        std::fs::create_dir_all(d.join("envs")).unwrap();
        let env = serde_json::json!({"vars": {
            "who": "bob",
            "redisPass": {"value": SECRET_VAR, "secret": true}
        }});
        std::fs::write(d.join("envs/dev.json"), env.to_string()).unwrap();
        std::fs::create_dir_all(d.join("collections/ex")).unwrap();
        Self { root, home }
    }

    fn root(&self) -> PathBuf {
        self.root.path().canonicalize().unwrap()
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

fn assert_secrets_masked(label: &str, text: &str) {
    for secret in S {
        assert!(!text.contains(secret), "{label} 泄漏了 {secret}：{text}");
    }
    assert!(
        text.contains("****"),
        "{label} 必须包含 ****（R-214a）：{text}"
    );
}

fn assert_fields_masked(label: &str, text: &str) {
    for val in F {
        assert!(!text.contains(val), "{label} 泄漏了字段值 {val}：{text}");
    }
}

fn collect_resp_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(collect_resp_files(&p));
        } else if p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".resp.json"))
        {
            out.push(p);
        }
    }
    out
}

fn export(f: &ExecFixture, fmt: &str, name: &str) -> String {
    let out = f.root.path().join(name);
    let o = f.cli(&["export", "-f", fmt, "-o", out.to_str().unwrap()]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "export -f {fmt}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    std::fs::read_to_string(&out).unwrap()
}

fn find<'a>(r: &'a Value, suffix: &str) -> &'a Value {
    r["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["file"].as_str().is_some_and(|f| f.ends_with(suffix)))
        .unwrap_or_else(|| panic!("找不到 {suffix}：{r:#}"))
}

#[test]
fn all_exits_mask_exec_secrets_and_fields() {
    let f = ExecFixture::new();
    f.case(
        "01-secret.json",
        r#"{"exec":{"run":"echo pass={{redisPass}}; echo err={{redisPass}} 1>&2"},"expect":{"stdout":{"contains":"nomatch"}}}"#,
    );
    f.case(
        "02-literal.json",
        r#"{"exec":{"run":": redis-cli -a lit-pass-0123456789; : --password=opt-pass-0123456789; echo \"$API_TOKEN lit-pass-0123456789 opt-pass-0123456789\"; echo lit-pass-0123456789 1>&2","env":{"API_TOKEN":"env-tok-0123456789"}}}"#,
    );
    f.case(
        "03-json.json",
        r#"{"exec":{"run":"printf '{\"password\":\"json-pw-0123456789\",\"n\":1}'; printf '{\"token\":\"json-tok-0123456789\"}' 1>&2"},"expect":{"body":{"n":1}}}"#,
    );
    f.case(
        "04-stdout-fail.json",
        r#"{"exec":{"run":"printf '{\"password\":\"stdout-fail-pw-0123456789\",\"n\":1}'; printf '{\"secret\":\"stderr-fail-sec-0123456789\"}' 1>&2"},"expect":{"stdout":{"contains":"nomatch"},"stderr":{"contains":"nomatch"}}}"#,
    );
    f.case(
        "05-timeout.json",
        r#"{"exec":{"run":"echo err={{redisPass}} 1>&2; sleep 5","timeout":"100ms"}}"#,
    );

    // 1. 终端 run -v
    let term_out = strip_ansi(&String::from_utf8_lossy(
        &f.cli(&["run", "collections/ex", "-v"]).stdout,
    ));
    assert_secrets_masked("term -v", &term_out);
    assert!(
        term_out.contains("$ ")
            && (term_out.contains("--password=****") || term_out.contains("-a ****")),
        "term -v 应展示脱敏后的命令行：{term_out}"
    );
    assert!(
        term_out.contains("err=****"),
        "term -v 超时错误应脱敏：{term_out}"
    );

    // 2. dry-run -v
    let dry_out = strip_ansi(&String::from_utf8_lossy(
        &f.cli(&["run", "collections/ex", "--dry-run", "-v"]).stdout,
    ));
    assert_secrets_masked("dry-run -v", &dry_out);
    assert!(
        dry_out.contains("--password=****") || dry_out.contains("-a ****"),
        "dry-run -v 应出现脱敏命令行：{dry_out}"
    );

    // 3. -o <dir>
    let resp_dir = f.root.path().join("resp");
    let _ = f.cli(&["run", "collections/ex", "-o", resp_dir.to_str().unwrap()]);
    let resp_files = collect_resp_files(&resp_dir);
    assert_eq!(
        resp_files.len(),
        4,
        "01..04 均产出 resp.json：{resp_files:?}"
    );
    for p in &resp_files {
        let text = std::fs::read_to_string(p).unwrap();
        for secret in S {
            assert!(
                !text.contains(secret),
                "-o {} 泄漏了 {secret}：{text}",
                p.display()
            );
        }
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with("01-") || name.starts_with("02-") {
            assert_secrets_masked(&format!("-o {}", p.display()), &text);
        }
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert!(
            doc.get("stderr").is_some(),
            "{} 缺少 stderr 字段：{text}",
            p.display()
        );
        if name.starts_with("02-") {
            assert!(
                doc["body"].as_str().unwrap().contains("****")
                    && doc["stderr"].as_str().unwrap().contains("****"),
                "02-literal -o 应脱敏 body 与 stderr：{text}"
            );
        }
    }

    // 4. .codebaby/runs/*.json
    let runs_dir = f.root.path().join(".codebaby/runs");
    let run_files: Vec<PathBuf> = std::fs::read_dir(&runs_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    assert!(!run_files.is_empty());
    for p in &run_files {
        let text = std::fs::read_to_string(p).unwrap();
        assert_secrets_masked(&format!("history file {}", p.display()), &text);
    }

    // 5. history --json
    let hist_out = String::from_utf8_lossy(&f.cli(&["history", "--json"]).stdout).to_string();
    assert_secrets_masked("history --json", &hist_out);

    // 6. --json-stream
    let stream_out =
        String::from_utf8_lossy(&f.cli(&["run", "collections/ex", "--json-stream"]).stdout)
            .to_string();
    assert_secrets_masked("--json-stream", &stream_out);
    assert_fields_masked("--json-stream", &stream_out);
    let stream_events: Vec<Value> = stream_out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let ev04 = stream_events
        .iter()
        .find(|e| {
            e["event"] == "caseFinished"
                && e["result"]["file"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("04-stdout-fail.json"))
        })
        .expect("04-stdout-fail caseFinished");
    assert_eq!(
        ev04["result"]["tests"][1]["actual"].as_str(),
        Some(r#"{"password":"****","n":1}"#)
    );
    assert!(ev04["result"]["tests"][1]["detail"]
        .as_str()
        .is_some_and(|d| d.contains("****")));
    assert_eq!(
        ev04["result"]["tests"][2]["actual"].as_str(),
        Some(r#"{"secret":"****"}"#)
    );
    assert!(ev04["result"]["tests"][2]["detail"]
        .as_str()
        .is_some_and(|d| d.contains("****")));

    // 7. --report json
    let rjson_out = String::from_utf8_lossy(
        &f.cli(&["run", "collections/ex", "--report", "json", "-v"])
            .stdout,
    )
    .to_string();
    assert_secrets_masked("--report json", &rjson_out);
    assert!(
        rjson_out.contains("--password=****") || rjson_out.contains("-a ****"),
        "--report json 命令行应打码：{rjson_out}"
    );

    // 8. --report junit
    let junit_out = String::from_utf8_lossy(
        &f.cli(&["run", "collections/ex", "--report", "junit"])
            .stdout,
    )
    .to_string();
    assert!(junit_out.contains("<testsuites"), "{junit_out}");
    assert_secrets_masked("--report junit", &junit_out);

    // 9. --report html
    let _ = f.cli(&["run", "collections/ex", "--report", "html"]);
    let report_html = std::fs::read_to_string(f.root.path().join("report.html")).unwrap();
    assert_secrets_masked("report.html", &report_html);
    assert_fields_masked("report.html", &report_html);
    assert!(
        report_html.contains(r#"\"password\":\"****\""#),
        "report.html 应含打码后的 password 字段"
    );

    // 10. export -f html / json / text
    let ex_html = export(&f, "html", "out.html");
    let ex_json = export(&f, "json", "out.json");
    let ex_text = export(&f, "text", "out.txt");
    for (name, content) in [
        ("export html", &ex_html),
        ("export json", &ex_json),
        ("export text", &ex_text),
    ] {
        assert_secrets_masked(name, content);
        assert_fields_masked(name, content);
    }
    assert!(
        ex_html.contains(r#"\"password\":\"****\""#),
        "export html 应含打码后的 password 字段"
    );
    let doc: Value = serde_json::from_str(&ex_json).unwrap();
    let c02 = find(&doc, "02-literal.json");
    let c02_curl = c02["curl"].as_str().unwrap_or("");
    assert!(
        c02_curl.contains("--password=****") || c02_curl.contains("-a ****"),
        "export json 02-literal curl 应打码：{c02:#}"
    );
    let c03 = find(&doc, "03-json.json");
    assert!(
        c03["response"]["body"]
            .as_str()
            .unwrap()
            .contains(r#""password":"****""#),
        "{c03:#}"
    );
    assert!(
        c03["response"]["stderr"]
            .as_str()
            .unwrap()
            .contains(r#""token":"****""#),
        "{c03:#}"
    );
    let c04 = find(&doc, "04-stdout-fail.json");
    assert_eq!(
        c04["tests"][1]["actual"].as_str(),
        Some(r#"{"password":"****","n":1}"#)
    );
    assert!(c04["tests"][1]["detail"]
        .as_str()
        .is_some_and(|d| d.contains("****")));
    assert_eq!(
        c04["tests"][2]["actual"].as_str(),
        Some(r#"{"secret":"****"}"#)
    );
    assert!(c04["tests"][2]["detail"]
        .as_str()
        .is_some_and(|d| d.contains("****")));
}

#[test]
fn exec_details_in_exports() {
    let f = ExecFixture::new();
    f.case(
        "01-echo.json",
        r#"{"exec":{"run":"echo out-1; echo err-1 1>&2; exit 3"}}"#,
    );
    let _ = f.cli(&["run", "collections/ex"]);

    let text = export(&f, "text", "ex.txt");
    for want in [
        "命令",
        "echo out-1",
        "退出码 3",
        "标准输出",
        "out-1",
        "标准错误",
        "err-1",
    ] {
        assert!(text.contains(want), "export -f text 缺少 {want}：\n{text}");
    }

    let html = export(&f, "html", "ex.html");
    for want in [
        "标准输出",
        "标准错误",
        "退出码",
        "out-1",
        "err-1",
        "工作目录",
    ] {
        assert!(html.contains(want), "export -f html 缺少 {want}");
    }
    assert!(
        html.contains("r.protocol === 'exec'"),
        "report.html 缺少 exec 的 bad 判定"
    );

    let json_raw = export(&f, "json", "ex.json");
    let json: Value = serde_json::from_str(&json_raw).unwrap();
    let c = find(&json, "01-echo.json");
    assert_eq!(c["response"]["stderr"], "err-1\n");
    assert_eq!(
        c["request"]["cwd"].as_str(),
        Some(f.root().to_str().unwrap())
    );
}
