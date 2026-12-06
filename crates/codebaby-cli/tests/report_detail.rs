//! 报告明细的采集：请求快照、断言实际值、响应体截断与二进制 / 文本响应
mod common;
use common::*;
use serde_json::{json, Value};
use tempfile::TempDir;

fn find<'a>(r: &'a Value, file_suffix: &str) -> &'a Value {
    r["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["file"].as_str().unwrap().ends_with(file_suffix))
        .unwrap_or_else(|| panic!("报告里没有 {file_suffix}：{r:#}"))
}

fn header<'a>(case: &'a Value, name: &str) -> Option<&'a str> {
    case["request"]["headers"]
        .as_array()?
        .iter()
        .find(|h| h[0].as_str().is_some_and(|k| k.eq_ignore_ascii_case(name)))
        .and_then(|h| h[1].as_str())
}

fn test_actual<'a>(case: &'a Value, expr: &str) -> &'a Value {
    case["tests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["expr"] == expr)
        .unwrap_or_else(|| panic!("没有断言 {expr}：{case:#}"))
}

#[test]
fn request_snapshot() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_api_fixture(d, spawn_detail_api());
    let r = report_json(&["run", "collections/api", "--report", "json"], d);

    let login = find(&r, "01-login.json");
    assert_eq!(login["request"]["method"], "POST");
    assert!(login["request"]["url"]
        .as_str()
        .unwrap()
        .ends_with("/login"));
    assert_eq!(header(login, "X-Case"), Some("detail"));
    let body: Value = serde_json::from_str(login["request"]["body"].as_str().unwrap()).unwrap();
    assert_eq!(body, json!({"name": "alice"}));
    assert!(login.get("curl").is_none(), "不带 -v 不输出 curl");

    let me = find(&r, "02-me.json");
    assert_eq!(
        header(me, "Authorization"),
        Some("Bearer tok-0123456789abcdef")
    );
    assert!(
        header(me, "Cookie").is_some_and(|c| c.contains("sid=sess-0123456789")),
        "{me:#}"
    );
    assert!(me["request"]["url"].as_str().unwrap().ends_with("/me"));
    assert!(me["request"].get("body").is_none());

    // 断言的实际值：通过与失败都有
    assert_eq!(test_actual(me, "status = 200")["actual"], "200");
    assert_eq!(test_actual(me, "body.data.uid = 42")["actual"], "42");
    assert_eq!(
        test_actual(me, "body.data.items[*].price > 0")["actual"],
        "[9.5,3]"
    );
    let ct = test_actual(me, "header Content-Type contains \"json\"");
    assert!(ct["actual"].as_str().unwrap().contains("json"), "{ct}");
    let fail = find(&r, "03-me-fail.json");
    let t = test_actual(fail, "body.data.uid = 43");
    assert_eq!(t["pass"], false);
    assert_eq!(t["detail"], "期望 43，实际 42");
    assert_eq!(t["actual"], "42");

    // 同一份内容进运行历史和 export -f json
    let runs = d.join(".codebaby/runs");
    let file = std::fs::read_dir(&runs)
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|x| x == "json"))
        .expect("运行历史");
    let hist: Value = serde_json::from_slice(&std::fs::read(file.path()).unwrap()).unwrap();
    assert_eq!(find(&hist, "02-me.json")["request"], me["request"]);
    let out = d.join("exported.json");
    assert_eq!(
        run_cli(&["export", "-f", "json", "-o", out.to_str().unwrap()], d)
            .status
            .code(),
        Some(0)
    );
    let exported: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(find(&exported, "02-me.json")["request"], me["request"]);
    assert_eq!(
        find(&exported, "03-me-fail.json")["tests"][0]["actual"],
        "42"
    );
}

#[test]
fn snapshot_limits() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(d, spawn_detail_api(), "");
    write_case(
        d,
        "big/01-small.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/big?n=5000"},"expect":{"status":200}}"#,
    );
    write_case(
        d,
        "big/02-large.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/big?n=20000"},"expect":{"status":200}}"#,
    );
    write_case(
        d,
        "big/03-large-fail.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/big?n=20000"},"expect":{"status":201}}"#,
    );
    let r = report_json(&["run", "collections/big", "--report", "json"], d);

    let small = &find(&r, "01-small.json")["response"];
    let body: Value = serde_json::from_str(small["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["pad"].as_str().unwrap().len(), 5000);
    assert!(small.get("truncated").is_none(), "{small}");
    assert_eq!(small["size"], 5010);

    let large = &find(&r, "02-large.json")["response"];
    assert_eq!(large["body"].as_str().unwrap().chars().count(), 8000);
    assert_eq!(large["truncated"], true);
    assert_eq!(large["size"], 20010);

    let failed = &find(&r, "03-large-fail.json")["response"];
    assert_eq!(failed["body"].as_str().unwrap().chars().count(), 16000);
    assert_eq!(failed["truncated"], true);
    assert_eq!(failed["size"], 20010);
}

#[test]
fn transport_error_keeps_request() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(d, closed_port(), "");
    write_case(
        d,
        "down/01-down.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/me?x=1","headers":{"X-Probe":"p1"}},"expect":{"status":200}}"#,
    );
    let r = report_json(&["run", "collections/down", "--report", "json"], d);
    let c = find(&r, "01-down.json");
    assert_eq!(c["passed"], false);
    assert!(!c["error"].as_str().unwrap_or("").is_empty(), "{c:#}");
    assert!(c.get("response").is_none(), "{c:#}");
    assert_eq!(c["request"]["method"], "GET");
    assert!(c["request"]["url"].as_str().unwrap().ends_with("/me?x=1"));
    assert_eq!(header(c, "X-Probe"), Some("p1"));
}

#[test]
fn binary_and_text_bodies() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(d, spawn_detail_api(), "");
    write_case(
        d,
        "mix/01-bin.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/bin"},"expect":{"status":200}}"#,
    );
    write_case(
        d,
        "mix/02-text.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/text"},"expect":{"status":200,"body":{"code":0}}}"#,
    );
    let out = run_cli(&["run", "collections/mix", "--report", "json"], d);
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    let r: Value = serde_json::from_str(&raw).unwrap();

    let bin = &find(&r, "01-bin.json")["response"];
    assert!(
        bin["body"].as_str().unwrap().contains("二进制响应 16 字节"),
        "{bin}"
    );
    assert_eq!(bin["size"], 16);
    assert!(!raw.contains("PNG"), "报告里不应有原始字节");

    let text = find(&r, "02-text.json");
    assert_eq!(text["response"]["body"], r#"pong <b class="pwn">x</b>"#);
    let t = test_actual(text, "body.code = 0");
    assert_eq!(t["pass"], false);
    assert!(
        t["detail"].as_str().unwrap().starts_with("响应体不是 JSON"),
        "{t}"
    );
    assert!(t.get("actual").is_none(), "{t}");
}

#[test]
fn grpc_ws_request_snapshot() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    std::fs::write(
        d.join("codebaby.json"),
        r#"{"version":1,"defaultEnv":"dev","grpc":{"reflection":true}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(d.join("envs")).unwrap();
    std::fs::write(
        d.join("envs/dev.json"),
        r#"{"vars":{"grpcTarget":"127.0.0.1:9","wsBase":"ws://127.0.0.1:9","token":"t"}}"#,
    )
    .unwrap();
    write_case(
        d,
        "rpc/01-unary.json",
        r#"{"grpc":{"method":"shop.v1.OrderService/GetOrder","target":"{{grpcTarget}}","message":{"id":1},"metadata":{"Authorization":"Bearer {{token}}"}}}"#,
    );
    write_case(
        d,
        "rpc/02-stream.json",
        r#"{"grpc":{"method":"shop.v1.OrderService/Upload","target":"{{grpcTarget}}","messages":[{"id":1},{"id":2}]}}"#,
    );
    write_case(
        d,
        "rpc/03-ws.json",
        r#"{"ws":{"url":"{{wsBase}}/chat","query":{"room":"7"},"headers":{"X-Tok":"{{token}}"},"steps":[{"send":{"type":"join"}}]}}"#,
    );
    let r = report_json(
        &["run", "collections/rpc", "--dry-run", "--report", "json"],
        d,
    );

    let unary = find(&r, "01-unary.json");
    assert_eq!(unary["request"]["method"], "GRPC");
    assert_eq!(
        unary["request"]["url"],
        "127.0.0.1:9/shop.v1.OrderService/GetOrder"
    );
    assert_eq!(header(unary, "authorization"), Some("Bearer t"));
    assert_eq!(
        unary["request"]["headers"][0][0], "authorization",
        "键全小写"
    );
    assert_eq!(unary["request"]["body"], r#"{"id":1}"#);

    let stream = find(&r, "02-stream.json");
    assert_eq!(stream["request"]["body"], r#"[{"id":1},{"id":2}]"#);

    let ws = find(&r, "03-ws.json");
    assert_eq!(ws["request"]["method"], "WS");
    assert_eq!(ws["request"]["url"], "ws://127.0.0.1:9/chat?room=7");
    assert_eq!(header(ws, "X-Tok"), Some("t"));
    assert!(ws["request"].get("body").is_none(), "{ws:#}");
}

#[test]
fn secret_redacted_in_request() {
    const SECRET: &str = "codebaby-secret-42";
    for port in [spawn_detail_api(), closed_port()] {
        let dir = TempDir::new().unwrap();
        let d = dir.path();
        write_project(
            d,
            port,
            r#","secretKey":{"value":"codebaby-secret-42","secret":true}"#,
        );
        write_case(
            d,
            "sec/01-secret.json",
            r#"{"request":{"method":"POST","url":"{{baseUrl}}/login?k={{secretKey}}","headers":{"X-Key":"{{secretKey}}"},"body":{"json":{"key":"{{secretKey}}"}}},"expect":{"status":200}}"#,
        );
        let out = run_cli(&["run", "collections/sec", "--report", "json", "-v"], d);
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(!text.contains(SECRET), "{text}");
        let r: Value = serde_json::from_str(&text).unwrap();
        let req = &find(&r, "01-secret.json")["request"];
        assert!(
            req["url"].as_str().unwrap().ends_with("/login?k=****"),
            "{req}"
        );
        assert_eq!(header(find(&r, "01-secret.json"), "X-Key"), Some("****"));
        assert!(req["body"].as_str().unwrap().contains("****"), "{req}");
        // 历史文件同样不含明文
        let runs = d.join(".codebaby/runs");
        for e in std::fs::read_dir(&runs).unwrap().flatten() {
            if e.path().is_file() {
                assert!(!std::fs::read_to_string(e.path()).unwrap().contains(SECRET));
            }
        }
    }
}

/// 把运行记录里新增的字段删掉，模拟旧版本写下的记录
fn strip_new_fields(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.remove("request");
            m.remove("actual");
            m.remove("size");
            m.values_mut().for_each(strip_new_fields);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_new_fields),
        _ => {}
    }
}

#[test]
fn legacy_record_exports() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_api_fixture(d, spawn_detail_api());
    run_cli(&["run", "collections/api", "--report", "json"], d);
    let runs = d.join(".codebaby/runs");
    let src = std::fs::read_dir(&runs)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_file() && p.extension().is_some_and(|x| x == "json"))
        .unwrap();
    let mut rec: Value = serde_json::from_slice(&std::fs::read(&src).unwrap()).unwrap();
    std::fs::remove_file(&src).unwrap();
    strip_new_fields(&mut rec);
    rec["meta"]["id"] = json!("1700000000000-cli-1");
    std::fs::write(
        runs.join("1700000000000-cli-1.json"),
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .unwrap();
    assert!(!serde_json::to_string(&rec)
        .unwrap()
        .contains("\"request\":{"));

    let h = run_cli(&["history", "--json"], d);
    assert_eq!(h.status.code(), Some(0));
    let hist: Value = serde_json::from_slice(&h.stdout).unwrap();
    assert_eq!(hist[0]["meta"]["id"], "1700000000000-cli-1");
    for (fmt, name) in [("html", "o.html"), ("json", "o.json"), ("text", "o.txt")] {
        let out = d.join(name);
        let o = run_cli(
            &[
                "export",
                "1700000000000-cli-1",
                "-f",
                fmt,
                "-o",
                out.to_str().unwrap(),
            ],
            d,
        );
        assert_eq!(
            o.status.code(),
            Some(0),
            "{fmt}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(std::fs::metadata(&out).unwrap().len() > 0, "{fmt}");
    }
    let exported: Value =
        serde_json::from_slice(&std::fs::read(d.join("o.json")).unwrap()).unwrap();
    assert_eq!(exported["$schema"], "codebaby/run@1");
    assert!(find(&exported, "02-me.json").get("request").is_none());
}
