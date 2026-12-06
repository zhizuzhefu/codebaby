//! HTML 报告的展示：导出的报告用真实浏览器打开，按 DOM 约定断言（本机没有 Chrome / Edge / Chromium 时跳过）
mod common;
use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// 一条浏览器断言：`css` 选出的元素要含 `has_text`（Some）或恰好有 `count` 个（Some）
struct Check {
    css: &'static str,
    has_text: Option<&'static str>,
    count: Option<u32>,
}

fn has(css: &'static str, text: &'static str) -> Check {
    Check {
        css,
        has_text: Some(text),
        count: None,
    }
}

fn count(css: &'static str, n: u32) -> Check {
    Check {
        css,
        has_text: None,
        count: Some(n),
    }
}

fn browser_available() -> bool {
    if codebaby_core::engine::cdp::find_browser(None).is_err() {
        eprintln!("跳过：本机没有 Chrome / Edge / Chromium");
        return false;
    }
    true
}

/// 在另一个临时项目里写一个 Web 用例：打开 `report` → 展开全部 → 逐条断言，并要求 `codebaby run` 退出码为 0
fn assert_in_browser(report: &Path, checks: &[Check]) {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    std::fs::write(d.join("codebaby.json"), r#"{"version":1}"#).unwrap();
    let mut steps = vec![json!({"click": {"css": "#f-open"}})];
    for c in checks {
        let mut e = json!({"css": c.css});
        if let Some(t) = c.has_text {
            e["hasText"] = json!(t);
        }
        if let Some(n) = c.count {
            e["count"] = json!(n);
        }
        steps.push(json!({"expect": e}));
    }
    let case = json!({"name": "报告页面", "web": {
        "url": format!("file://{}", report.display()), "timeoutMs": 3000, "steps": steps}});
    write_case(d, "web/01-report.json", &case.to_string());
    let out = run_cli(&["run", "--report", "json"], d);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(
        out.status.code(),
        Some(0),
        "{v:#}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = &v["results"][0];
    assert_eq!(r["passed"], true, "{r:#}");
    // 浏览器真的跑了：每条断言都在证据里留下一步（打开页面 + 展开全部 + N 条断言 + 结束画面）
    let n = r["response"]["evidence"]["steps"].as_array().unwrap().len();
    assert!(n >= checks.len() + 2, "浏览器没有执行全部断言：{r:#}");
    eprintln!("浏览器已执行 {} 条断言（证据 {n} 步）", checks.len());
}

fn latest_record(d: &Path) -> PathBuf {
    let mut files: Vec<PathBuf> = std::fs::read_dir(d.join(".codebaby/runs"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    files.pop().expect("没有运行记录")
}

fn export_html(d: &Path, id: &str) -> PathBuf {
    let out = d.join("out.html");
    let o = run_cli(&["export", id, "-o", out.to_str().unwrap()], d);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    out
}

fn record_id(path: &Path) -> String {
    path.file_stem().unwrap().to_string_lossy().to_string()
}

#[test]
fn api_case_details_render() {
    if !browser_available() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    let port = spawn_detail_api();
    write_api_fixture(d, port);
    write_case(
        d,
        "api/04-no-expect.json",
        r#"{"name":"只发请求","request":{"method":"GET","url":"{{baseUrl}}/me"}}"#,
    );
    write_case(
        d,
        "api/05-big.json",
        r#"{"name":"大响应","request":{"method":"GET","url":"{{baseUrl}}/big?n=20000"},"expect":{"status":200}}"#,
    );
    write_case(
        d,
        "api/06-text.json",
        r#"{"name":"文本响应","request":{"method":"GET","url":"{{baseUrl}}/text"},"expect":{"status":200}}"#,
    );
    write_case(
        d,
        "api/07-bin.json",
        r#"{"name":"二进制响应","request":{"method":"GET","url":"{{baseUrl}}/bin"},"expect":{"status":200}}"#,
    );
    write_case(
        d,
        "api/08-closed.json",
        &format!(
            r#"{{"name":"连不上","request":{{"method":"GET","url":"http://127.0.0.1:{}/x"}}}}"#,
            closed_port()
        ),
    );
    run_cli(&["run", "collections/api", "--report", "json"], d);

    // AC39（description 的展示）依赖 Task 6 的 CaseReport.description：本基线的运行记录会丢掉这个未知字段，
    // 待 Task 6 合入、rebase 之后补端到端断言（用例文件写 description，断言 `#c0 .desc` 与 `#c1 .desc` 数量为 0）
    let path = latest_record(d);
    let html = export_html(d, &record_id(&path));

    assert_in_browser(
        &html,
        &[
            count("#c1 .desc", 0),
            // AC13：检查项表，通过的显示实际值，失败的显示期望与实际
            has("#c1 table.checks", "body.data.uid = 42"),
            has("#c1 table.checks", "实际 42"),
            has("#c1 tr.check.pass", "实际 200"),
            has("#c2 tr.check.fail", "期望 43，实际 42"),
            count("#c2 tr.check.pass", 0),
            has(
                "#c3 .checks-empty",
                "没有检查项：只发出了请求，没有断言结果",
            ),
            // AC14：请求区、响应区、格式化的 JSON、截断提示、折叠的等价命令
            has("#c0 .req", "POST"),
            has("#c0 table.req-h", "X-Case"),
            has("#c0 table.req-h", "detail"),
            has("#c0 pre.req-body", "\"name\": \"alice\""),
            has("#c1 pre.resp-body", "\"uid\": 42"),
            has("#c0 table.resp-h", "X-Trace-Id"),
            has("#c0 .resp", "200"),
            has("#c4 .trunc", "只保存了前"),
            has("#c4 .trunc", "20010"),
            count("#c1 details.curl[open]", 0),
            // AC16：用户数据按文本转义；二进制响应只有占位文字
            has("#c5 pre.resp-body", "<b class=\"pwn\">x</b>"),
            count("b.pwn", 0),
            has("#c6 pre.resp-body", "二进制响应 16 字节"),
            // AC15：请求没发出去：错误、请求区、没有收到响应
            has("#c7 .req", "GET"),
            has("#c7 .no-resp", "没有收到响应"),
            count("#c0 .no-resp", 0),
            // 请求没发出去（有 error、无检查项）：不显示「只发出了请求」
            count("#c7 .checks-empty", 0),
        ],
    );
}

#[test]
fn frames_and_legacy_render() {
    if !browser_available() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_api_fixture(d, spawn_detail_api());
    run_cli(&["run", "collections/api", "--report", "json"], d);

    let path = latest_record(d);
    let mut rec: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let results = rec["results"].as_array_mut().unwrap();
    // 旧格式 http 用例：没有 request / actual / size
    let legacy = &mut results[1];
    legacy.as_object_mut().unwrap().remove("request");
    for t in legacy["tests"].as_array_mut().unwrap() {
        t.as_object_mut().unwrap().remove("actual");
    }
    legacy["response"].as_object_mut().unwrap().remove("size");
    assert!(legacy["file"].as_str().unwrap().ends_with("02-me.json"));
    results.push(json!({
        "file": "collections/ws/01-chat.json", "name": "聊天", "method": "WS",
        "url": "ws://127.0.0.1:9/chat", "protocol": "ws", "status": 101,
        "duration_ms": 5, "skipped": false, "passed": true,
        "request": {"method": "WS", "url": "ws://127.0.0.1:9/chat"},
        "response": {"status": 101, "headers": [], "body": "", "duration_ms": 5, "protocol": "ws",
            "frames": [
                {"sent": true, "kind": "text", "data": "hello-out", "atMs": 1},
                {"sent": false, "kind": "text", "data": "hello-in", "atMs": 3}
            ]},
        "tests": []
    }));
    results.push(json!({
        "file": "collections/api/09-skipped.json", "name": "被跳过", "method": "GET",
        "url": "http://127.0.0.1:9/skip", "status": 0, "duration_ms": 0,
        "skipped": true, "passed": false, "tests": []
    }));
    std::fs::write(&path, serde_json::to_vec_pretty(&rec).unwrap()).unwrap();
    let html = export_html(d, &record_id(&path));

    assert_in_browser(
        &html,
        &[
            // AC17：消息时间线，发出 → 收到 ←，都显示 kind 和内容
            has("#c3 .frames .frame.sent", "→"),
            has("#c3 .frames .frame.sent", "text"),
            has("#c3 .frames .frame.sent", "hello-out"),
            has("#c3 .frames .frame.recv", "←"),
            has("#c3 .frames .frame.recv", "hello-in"),
            // AC18：旧格式退回 table.api，仍显示检查项表
            has("#c1 table.api", "GET"),
            has("#c1 table.api", "/me"),
            count("#c1 .req", 0),
            has("#c1 table.checks", "body.data.uid = 42"),
            // 被跳过的用例没有「没有收到响应」
            count("#c4 .no-resp", 0),
            // 新格式的失败用例仍然默认展开（展开全部之后也在），工具栏照常
            has("#c2 tr.check.fail", "期望 43，实际 42"),
        ],
    );
}
