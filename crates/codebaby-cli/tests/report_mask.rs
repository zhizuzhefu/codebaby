//! 报告与输出打码：凭据在所有落盘和输出里打码，导出时再按字段名给请求体 / 响应体打码
mod common;

use common::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const TOKEN: &str = "tok-0123456789abcdef";
const SESSION: &str = "sess-0123456789";

fn find<'a>(r: &'a Value, file_suffix: &str) -> &'a Value {
    r["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["file"].as_str().unwrap().ends_with(file_suffix))
        .unwrap_or_else(|| panic!("没有 {file_suffix}：{r:#}"))
}

fn has_pair(pairs: &Value, name: &str, value: &str) -> bool {
    pairs
        .as_array()
        .is_some_and(|a| a.iter().any(|p| p[0] == name && p[1] == value))
}

fn header<'a>(pairs: &'a Value, name: &str) -> Option<&'a str> {
    pairs
        .as_array()?
        .iter()
        .find(|p| p[0].as_str().is_some_and(|k| k.eq_ignore_ascii_case(name)))
        .and_then(|p| p[1].as_str())
}

fn test_of<'a>(case: &'a Value, expr: &str) -> &'a Value {
    case["tests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["expr"] == expr)
        .unwrap_or_else(|| panic!("没有断言 {expr}：{case:#}"))
}

fn export(d: &Path, args: &[&str], name: &str) -> String {
    let out = d.join(name);
    let mut all = vec!["export"];
    all.extend_from_slice(args);
    all.extend_from_slice(&["-o", out.to_str().unwrap()]);
    let o = run_cli(&all, d);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{all:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    std::fs::read_to_string(&out).unwrap()
}

fn history_files(d: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(d.join(".codebaby/runs"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "json"))
        .collect()
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, name) {
                return Some(f);
            }
        } else if p.file_name().is_some_and(|n| n == name) {
            return Some(p);
        }
    }
    None
}

#[test]
fn exported_reports_mask_credentials() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_api_fixture(d, spawn_detail_api());
    let o = run_cli(&["run", "collections/api", "--report", "html"], d);
    assert_eq!(o.status.code(), Some(1), "03-me-fail 必失败");
    let report_html = std::fs::read_to_string(d.join("report.html")).unwrap();
    let html = export(d, &["-f", "html"], "o.html");
    let json = export(d, &["-f", "json"], "o.json");
    let text = export(d, &["-f", "text"], "o.txt");
    for (name, body) in [
        ("export html", &html),
        ("export json", &json),
        ("export text", &text),
        ("report.html", &report_html),
    ] {
        assert!(!body.contains(TOKEN), "{name} 含 token：{body}");
        assert!(!body.contains(SESSION), "{name} 含 session：{body}");
    }

    let r: Value = serde_json::from_str(&json).unwrap();
    let login = find(&r, "01-login.json");
    let me = find(&r, "02-me.json");
    assert!(
        has_pair(&me["request"]["headers"], "Authorization", "Bearer ****"),
        "{me:#}"
    );
    assert!(
        has_pair(
            &login["response"]["headers"],
            "Set-Cookie",
            "sid=****; Path=/; HttpOnly"
        ),
        "{login:#}"
    );
    // 01-login 响应体里的 token、02-me 回显的 Authorization 都被全报告替换
    let login_body = login["response"]["body"].as_str().unwrap();
    assert!(login_body.contains(r#""token":"****""#), "{login_body}");
    let me_body = me["response"]["body"].as_str().unwrap();
    assert!(me_body.contains(r#""auth":"Bearer ****""#), "{me_body}");

    // AC10：不过度打码
    assert!(has_pair(&login["request"]["headers"], "X-Case", "detail"));
    assert!(
        has_pair(&login["response"]["headers"], "X-Trace-Id", "tr-7"),
        "{login:#}"
    );
    assert!(
        header(&me["response"]["headers"], "Content-Type").is_some_and(|v| v.contains("json")),
        "{me:#}"
    );
    assert!(me_body.contains(r#""uid":42"#), "{me_body}");
    assert!(login_body.contains(r#""uid":42"#), "{login_body}");
    let uid = test_of(me, "body.data.uid = 42");
    assert_eq!(uid["actual"], "42");
    assert_eq!(uid["pass"], true);
    for body in [&html, &report_html] {
        assert!(body.contains("body.data.uid = 42"));
    }
}

#[test]
fn stdout_and_history_are_masked() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_api_fixture(d, spawn_detail_api());
    let out = run_cli(&["run", "collections/api", "--report", "json", "-v"], d);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!stdout.contains(TOKEN), "{stdout}");
    assert!(!stdout.contains(SESSION), "{stdout}");
    let r: Value = serde_json::from_str(&stdout).unwrap();
    let me = &r["results"][1];
    assert!(me["file"].as_str().unwrap().ends_with("02-me.json"));
    assert!(
        has_pair(&me["request"]["headers"], "Authorization", "Bearer ****"),
        "{me:#}"
    );
    let curl = me["curl"].as_str().unwrap();
    assert!(curl.contains("Authorization: Bearer ****"), "{curl}");
    // 基础层不做字段名打码：响应体里的 token 是被全报告密值替换掉的，结构原样
    let login_body = r["results"][0]["response"]["body"].as_str().unwrap();
    assert_eq!(login_body, r#"{"code":0,"data":{"token":"****","uid":42}}"#);

    let junit = run_cli(&["run", "collections/api", "--report", "junit"], d);
    let junit = String::from_utf8_lossy(&junit.stdout).to_string();
    assert!(junit.contains("<testsuites"), "{junit}");
    assert!(
        !junit.contains(TOKEN) && !junit.contains(SESSION),
        "{junit}"
    );

    let files = history_files(d);
    assert_eq!(files.len(), 2);
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(!text.contains(TOKEN), "{}: {text}", f.display());
        assert!(!text.contains(SESSION), "{}: {text}", f.display());
    }
}

#[test]
fn streams_and_files_are_masked() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_api_fixture(d, spawn_detail_api());

    let out = run_cli(&["run", "collections/api", "--json-stream"], d);
    let stream = String::from_utf8_lossy(&out.stdout).to_string();
    let events: Vec<Value> = stream
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let finished = |suffix: &str| {
        events
            .iter()
            .find(|e| {
                e["event"] == "caseFinished"
                    && e["result"]["file"]
                        .as_str()
                        .is_some_and(|f| f.ends_with(suffix))
            })
            .unwrap_or_else(|| panic!("没有 {suffix} 的 caseFinished：{stream}"))
    };
    let me = &finished("02-me.json")["result"];
    assert!(
        has_pair(&me["request"]["headers"], "Authorization", "Bearer ****"),
        "{me:#}"
    );
    let login = &finished("01-login.json")["result"];
    assert!(
        has_pair(
            &login["response"]["headers"],
            "Set-Cookie",
            "sid=****; Path=/; HttpOnly"
        ),
        "{login:#}"
    );
    // 每一行都不含 token：01-login 的 caseFinished 发出时还没有请求头用过它，靠字段名打码（data.token）盖住
    for line in stream.lines() {
        assert!(!line.contains(TOKEN), "{line}");
        assert!(!line.contains(SESSION), "{line}");
    }
    assert!(
        login["response"]["body"]
            .as_str()
            .unwrap()
            .contains(r#""token":"****""#),
        "{login:#}"
    );
    assert!(stream
        .lines()
        .any(|l| l.contains("\"runFinished\"") && l.contains("Bearer ****")));

    let resp_dir = d.join("resp");
    run_cli(
        &["run", "collections/api", "-o", resp_dir.to_str().unwrap()],
        d,
    );
    let login_file = find_file(&resp_dir, "01-login.resp.json").expect("01-login.resp.json");
    let login: Value = serde_json::from_slice(&std::fs::read(&login_file).unwrap()).unwrap();
    assert!(
        has_pair(
            &login["headers"],
            "Set-Cookie",
            "sid=****; Path=/; HttpOnly"
        ),
        "{login:#}"
    );
    assert!(
        has_pair(&login["headers"], "X-Trace-Id", "tr-7"),
        "{login:#}"
    );
    // 02-me 的响应体回显了本用例的 Authorization：用本用例请求头里的密值替换
    let me_file = find_file(&resp_dir, "02-me.resp.json").expect("02-me.resp.json");
    let me_text = std::fs::read_to_string(&me_file).unwrap();
    assert!(!me_text.contains(TOKEN), "{me_text}");
    assert!(me_text.contains("Bearer ****"), "{me_text}");

    let out = run_cli(&["run", "collections/api", "-v"], d);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains("Bearer ****"), "{stdout}");
    assert!(!stdout.contains(TOKEN), "{stdout}");
    assert!(!stdout.contains(SESSION), "{stdout}");
}

#[test]
fn output_files_mask_secret_variable_echoed_in_body() {
    const SECRET: &str = "codebaby-secret-42";
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(
        d,
        spawn_detail_api(),
        r#","secretKey":{"value":"codebaby-secret-42","secret":true}"#,
    );
    write_case(
        d,
        "sec/01-echo.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/me","headers":{"Authorization":"Bearer {{secretKey}}"}},"expect":{"status":200}}"#,
    );
    let resp_dir = d.join("resp");
    run_cli(
        &["run", "collections/sec", "-o", resp_dir.to_str().unwrap()],
        d,
    );
    let file = find_file(&resp_dir, "01-echo.resp.json").expect("01-echo.resp.json");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains(SECRET), "{text}");
    assert!(text.contains("Bearer ****"), "{text}");
}

/// 旧版本写下的、没打码的历史记录：没有 request，curl 和 URL 里是原文凭据，响应体回显了 token
fn write_legacy_record(d: &Path) {
    write_project(d, 9, "");
    let runs = d.join(".codebaby/runs");
    std::fs::create_dir_all(&runs).unwrap();
    let rec = serde_json::json!({
        "$schema": "codebaby/run@1",
        "meta": {"id": "1700000000000-cli-1", "source": "cli", "command": "codebaby run", "env": "dev",
                 "startedAtMs": 1700000000000u64, "finishedAtMs": 1700000000100u64},
        "total": 1, "passed": 1, "failed": 0, "skipped": 0,
        "results": [{
            "file": "collections/api/02-me.json", "name": "查询", "tags": [],
            "method": "GET", "url": "http://127.0.0.1:9/me?access_token=abcdefgh123&page=2",
            "status": 200, "duration_ms": 3, "skipped": false, "passed": true,
            "curl": format!("curl -sS -X GET 'http://127.0.0.1:9/me?access_token=abcdefgh123&page=2' -H 'Authorization: Bearer {TOKEN}'"),
            "response": {"status": 200, "headers": [["Content-Type", "application/json"]],
                         "body": format!("{{\"auth\":\"Bearer {TOKEN}\",\"uid\":42}}"), "duration_ms": 3},
            "tests": [{"expr": "status = 200", "pass": true}]
        }]
    });
    std::fs::write(
        runs.join("1700000000000-cli-1.json"),
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .unwrap();
}

#[test]
fn legacy_history_is_masked_on_export() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_legacy_record(d);
    let json = export(d, &["1700000000000-cli-1", "-f", "json"], "o.json");
    assert!(!json.contains(TOKEN), "{json}");
    assert!(!json.contains("abcdefgh123"), "{json}");
    let r: Value = serde_json::from_str(&json).unwrap();
    let c = &r["results"][0];
    let curl = c["curl"].as_str().unwrap();
    assert!(curl.contains("-H 'Authorization: Bearer ****'"), "{curl}");
    assert!(curl.contains("access_token=****&page=2"), "{curl}");
    assert_eq!(c["url"], "http://127.0.0.1:9/me?access_token=****&page=2");
    assert_eq!(c["response"]["body"], r#"{"auth":"Bearer ****","uid":42}"#);
    // 默认的「最新结果」导出同样打码
    let latest = export(d, &["-f", "text"], "o.txt");
    assert!(!latest.contains(TOKEN), "{latest}");
}

/// 登录接口：请求体带密码，响应体带 accessToken 等敏感字段
fn signin_api(raw: &[u8]) -> TestResponse {
    let text = String::from_utf8_lossy(raw);
    if text.starts_with("POST /signin ") {
        (
            200,
            "application/json".into(),
            vec![],
            br#"{"data":{"accessToken":"at-0123456789abcdef","tokenType":"Bearer","expires_in":3600,"profile":{"password":"p@ss-word"},"items":[{"secret":"s3cr3t-value"}]}}"#.to_vec(),
        )
    } else {
        (
            404,
            "application/json".into(),
            vec![],
            br#"{"code":404}"#.to_vec(),
        )
    }
}

#[test]
fn field_names_masked_only_on_export() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(d, spawn_server(signin_api), "");
    write_case(
        d,
        "auth/01-signin.json",
        r#"{"name":"登录","request":{"method":"POST","url":"{{baseUrl}}/signin","body":{"json":{"username":"u1","password":"pw-123456"}}},
           "post":"log('登录返回 ' + JSON.stringify(res.json()))",
           "expect":{"status":200,"body":{"data.accessToken":{"type":"string"},"data.tokenType":"Bearer"}}}"#,
    );
    let out = run_cli(&["run", "collections/auth", "--report", "json"], d);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // 标准输出的 JSON 不做字段名打码：token 没被用在任何请求头里，原样保留
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains("at-0123456789abcdef"), "{stdout}");
    for f in history_files(d) {
        let t = std::fs::read_to_string(&f).unwrap();
        assert!(t.contains("at-0123456789abcdef"), "历史不做字段名打码");
    }

    // 事件流同样做字段名打码：caseFinished（请求体、响应体、断言、日志）、log、runFinished
    let stream = run_cli(&["run", "collections/auth", "--json-stream"], d);
    let stream = String::from_utf8_lossy(&stream.stdout).to_string();
    let events: Vec<Value> = stream
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let of = |kind: &str| -> Vec<&Value> { events.iter().filter(|e| e["event"] == kind).collect() };
    let masked_body = r#"{"data":{"accessToken":"****","tokenType":"Bearer","expires_in":3600,"profile":{"password":"****"},"items":[{"secret":"****"}]}}"#;
    let masked_log = format!("登录返回 {masked_body}");
    let finished = &of("caseFinished")[0]["result"];
    // 未打码部分逐字节不变
    assert_eq!(finished["response"]["body"], masked_body, "{finished:#}");
    assert_eq!(
        finished["request"]["body"],
        r#"{"username":"u1","password":"****"}"#
    );
    assert_eq!(finished["logs"][0], masked_log.as_str());
    assert_eq!(
        test_of(finished, r#"body.data.accessToken type "string""#)["actual"],
        "****"
    );
    assert_eq!(of("log")[0]["line"], masked_log.as_str());
    let run_finished = &of("runFinished")[0]["report"]["results"][0];
    assert_eq!(run_finished["response"]["body"], masked_body);
    assert_eq!(run_finished["logs"][0], masked_log.as_str());
    for s in [
        "at-0123456789abcdef",
        "p@ss-word",
        "s3cr3t-value",
        "pw-123456",
    ] {
        assert!(!stream.contains(s), "事件流含 {s}：{stream}");
    }

    let json = export(d, &["-f", "json"], "o.json");
    let r: Value = serde_json::from_str(&json).unwrap();
    let c = find(&r, "01-signin.json");
    let req_body = c["request"]["body"].as_str().unwrap();
    assert!(req_body.contains(r#""password":"****""#), "{req_body}");
    assert!(req_body.contains(r#""username":"u1""#), "{req_body}");
    let body = c["response"]["body"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(body).unwrap();
    assert_eq!(parsed["data"]["accessToken"], "****");
    assert_eq!(parsed["data"]["profile"]["password"], "****");
    assert_eq!(parsed["data"]["items"][0]["secret"], "****");
    assert_eq!(parsed["data"]["tokenType"], "Bearer");
    assert_eq!(parsed["data"]["expires_in"], 3600);
    // 未打码的部分逐字节不变
    assert_eq!(
        body,
        r#"{"data":{"accessToken":"****","tokenType":"Bearer","expires_in":3600,"profile":{"password":"****"},"items":[{"secret":"****"}]}}"#
    );
    let t = test_of(c, r#"body.data.accessToken type "string""#);
    assert_eq!(t["pass"], true);
    assert_eq!(t["actual"], "****");
    assert_eq!(
        test_of(c, r#"body.data.tokenType = "Bearer""#)["actual"],
        r#""Bearer""#
    );

    let html = export(d, &["-f", "html"], "o.html");
    let text = export(d, &["-f", "text"], "o.txt");
    run_cli(&["run", "collections/auth", "--report", "html"], d);
    let report_html = std::fs::read_to_string(d.join("report.html")).unwrap();
    for (name, body) in [
        ("json", &json),
        ("html", &html),
        ("text", &text),
        ("report.html", &report_html),
    ] {
        for s in [
            "at-0123456789abcdef",
            "p@ss-word",
            "s3cr3t-value",
            "pw-123456",
        ] {
            assert!(!body.contains(s), "{name} 含 {s}");
        }
    }
}

#[test]
fn history_json_masks_legacy_records() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_legacy_record(d);
    let out = run_cli(&["history", "--json"], d);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!text.contains(TOKEN), "{text}");
    assert!(!text.contains("abcdefgh123"), "{text}");
    let h: Value = serde_json::from_str(&text).unwrap();
    let c = &h[0]["results"][0];
    assert!(
        c["curl"]
            .as_str()
            .unwrap()
            .contains("-H 'Authorization: Bearer ****'"),
        "{c:#}"
    );
    assert_eq!(c["url"], "http://127.0.0.1:9/me?access_token=****&page=2");
    // 只做凭据打码，不做字段名打码；其余字段原样
    assert_eq!(c["response"]["body"], r#"{"auth":"Bearer ****","uid":42}"#);
    assert_eq!(h[0]["meta"]["id"], "1700000000000-cli-1");
    assert_eq!(c["tests"][0]["expr"], "status = 200");
}

/// 任意请求都回 200 `{"ok":true}`
fn ok_api(_raw: &[u8]) -> TestResponse {
    (
        200,
        "application/json".into(),
        vec![],
        br#"{"ok":true}"#.to_vec(),
    )
}

#[test]
fn websocat_messages_masked_in_stream() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(d, 9, r#","wsBase":"ws://127.0.0.1:9""#);
    write_case(
        d,
        "ws/01-auth.json",
        r#"{"ws":{"url":"{{wsBase}}/chat","steps":[{"send":{"type":"auth","token":"tk-0123456789"}}]}}"#,
    );
    let out = run_cli(&["run", "collections/ws", "--dry-run", "--json-stream"], d);
    let stream = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!stream.contains("tk-0123456789"), "{stream}");
    let finished: Value = stream
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|e| e["event"] == "caseFinished")
        .unwrap();
    let curl = finished["result"]["curl"].as_str().unwrap();
    assert!(
        curl.starts_with(r#"printf '%s\n' '{"type":"auth","token":"****"}' | websocat"#),
        "{curl}"
    );
}

#[test]
fn multipart_password_masked_on_export() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(d, spawn_server(ok_api), "");
    write_case(
        d,
        "mp/01-upload.json",
        r#"{"request":{"method":"POST","url":"{{baseUrl}}/upload","body":{"multipart":{"user":"u1","password":"pw-123456"}}},"expect":{"status":200}}"#,
    );
    let out = run_cli(&["run", "collections/mp", "--report", "json"], d);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = export(d, &["-f", "json"], "o.json");
    let r: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        find(&r, "01-upload.json")["request"]["body"],
        "password=****\nuser=u1",
        "multipart 字段按名字排序，每行「名=值」"
    );
    let html = export(d, &["-f", "html"], "o.html");
    for (name, body) in [("json", &json), ("html", &html)] {
        assert!(!body.contains("pw-123456"), "{name} 含密码");
    }
}

#[test]
fn request_body_urls_keep_history_json_intact() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(d, spawn_server(ok_api), "");
    write_case(
        d,
        "cb/01-hook.json",
        r#"{"request":{"method":"POST","url":"{{baseUrl}}/hook","body":{"text":"{\"cb\":\"https://a/b?token=abcdefgh1\",\"n\":1}"}},"expect":{"status":200}}"#,
    );
    let out = run_cli(&["run", "collections/cb", "--report", "json", "-v"], d);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let masked = r#"{"cb":"https://a/b?token=****","n":1}"#;
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    let c = find(&r, "01-hook.json");
    // 只有 URL 参数值被替换，JSON 结构逐字节不变（stdout 与历史）
    assert_eq!(c["request"]["body"], masked, "{c:#}");
    assert!(c["curl"].as_str().unwrap().contains(masked), "{c:#}");
    let hist = std::fs::read_to_string(&history_files(d)[0]).unwrap();
    let hist: Value = serde_json::from_str(&hist).unwrap();
    assert_eq!(find(&hist, "01-hook.json")["request"]["body"], masked);
}

#[test]
fn terminal_output_is_masked() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_api_fixture(d, spawn_detail_api());
    // 带敏感查询参数、请求体里也带 token、失败检查的 detail 回显 token
    write_case(
        d,
        "api/04-echo.json",
        r#"{"name":"回显","request":{"method":"POST","url":"{{baseUrl}}/me?access_token=abcdefgh123&page=2","headers":{"Authorization":"Bearer {{token}}"},"body":{"json":{"t":"{{token}}"}}},
           "expect":{"body":{"data.auth":"x"}}}"#,
    );
    for args in [
        &["run", "collections/api"][..],
        &["run", "collections/api", "-v"][..],
    ] {
        let out = run_cli(args, d);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(!stdout.contains(TOKEN), "{args:?}: {stdout}");
        assert!(!stdout.contains(SESSION), "{args:?}: {stdout}");
        assert!(!stdout.contains("abcdefgh123"), "{args:?}: {stdout}");
        assert!(stdout.contains("access_token=****"), "{args:?}: {stdout}");
        assert!(
            stdout.contains("实际 \"Bearer ****\""),
            "{args:?}: {stdout}"
        );
    }
    let out = run_cli(&["run", "collections/api", "-v"], d);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains(r#"--data-raw '{"t":"****"}'"#), "{stdout}");
}

#[test]
fn verbose_body_preview_and_logs_are_masked() {
    // [log] 行：01-login 的脚本日志打印了 token，02-me 的请求头随后用到它
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_api_fixture(d, spawn_detail_api());
    write_case(
        d,
        "api/01-login.json",
        r#"{"name":"登录","request":{"method":"POST","url":"{{baseUrl}}/login","body":{"json":{"name":"alice"}}},
           "post":"log('拿到 ' + res.json().data.token)",
           "expect":{"status":200},"capture":{"token":"data.token"}}"#,
    );
    let out = run_cli(&["run", "collections/api", "-v"], d);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains("[log] 拿到 ****"), "{stdout}");
    assert!(!stdout.contains(TOKEN), "{stdout}");

    // body: 预览（dry-run）：01 的请求体带着 02 请求头里用到的 token
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(d, 9, &format!(r#","apiTok":"{TOKEN}""#));
    write_case(
        d,
        "dry/01-body.json",
        r#"{"request":{"method":"POST","url":"{{baseUrl}}/a","body":{"json":{"t":"{{apiTok}}","n":1}}}}"#,
    );
    write_case(
        d,
        "dry/02-header.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/b","headers":{"Authorization":"Bearer {{apiTok}}"}}}"#,
    );
    let out = run_cli(&["run", "collections/dry", "--dry-run", "-v"], d);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains(r#"body: {"t":"****","n":1}"#), "{stdout}");
    assert!(!stdout.contains(TOKEN), "{stdout}");
}
