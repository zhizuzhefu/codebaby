//! exec 用例的校验：`codebaby validate --report json` 对每种写错的用法给出点名字段的消息
mod common;
use common::*;
use tempfile::TempDir;

/// 写一个用例、只校验它，返回 (退出码, 全部 issue 的消息)
fn validate_one(root: &std::path::Path, body: &str) -> (Option<i32>, Vec<String>) {
    let rel = "collections/exec/09-case.json";
    std::fs::create_dir_all(root.join("collections/exec")).unwrap();
    std::fs::write(root.join(rel), body).unwrap();
    let out = run_cli(&["validate", rel, "--report", "json"], root);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
    let msgs = v["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            format!(
                "{}: {}",
                i["rule"].as_str().unwrap(),
                i["message"].as_str().unwrap()
            )
        })
        .collect();
    (out.status.code(), msgs)
}

#[test]
fn validate_messages() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    assert!(run_cli(&["init"], d).status.success());

    // 合法的 exec 用例：零问题，退出码 0
    let ok = r#"{"exec":{"run":"echo hi","timeout":"5s","cwd":"sub","env":{"A_B":"1"}},"expect":{"exitCode":0,"stdout":"hi"},"capture":{"x":"exec:stdout"}}"#;
    let (code, msgs) = validate_one(d, ok);
    assert!(msgs.is_empty(), "{msgs:?}");
    assert_eq!(code, Some(0));

    // 每一种写错各报恰好一条，消息含约定的文字，退出码 2；
    // 同一夹具里先断言合法写法零问题（肯定），再断言这一条错误出现
    let http = |expect: &str| {
        format!(r#"{{"request":{{"method":"GET","url":"{{{{baseUrl}}}}/x"}},"expect":{expect}}}"#)
    };
    let cases: Vec<(String, &str)> = vec![
        (r#"{"exec":{"run":""}}"#.into(), "exec.run 不能为空"),
        (r#"{"exec":{"run":"   "}}"#.into(), "exec.run 不能为空"),
        (
            r#"{"exec":{"run":"x","timeout":"5 秒"}}"#.into(),
            "exec.timeout",
        ),
        (
            r#"{"exec":{"run":"x","env":{"1A":"v"}}}"#.into(),
            "exec.env 的变量名",
        ),
        (
            r#"{"exec":{"run":"x","env":{"A-B":"v"}}}"#.into(),
            "exec.env 的变量名",
        ),
        (
            r#"{"exec":{"run":"x"},"expect":{"status":200}}"#.into(),
            "exec 用例没有状态码和响应头",
        ),
        (
            r#"{"exec":{"run":"x"},"expect":{"headers":{"a":"b"}}}"#.into(),
            "exec 用例没有状态码和响应头",
        ),
        (
            r#"{"exec":{"run":"x"},"expectStatus":200}"#.into(),
            "exec 用例没有状态码和响应头",
        ),
        (http(r#"{"exitCode":0}"#), "只能用在 exec 用例"),
        (http(r#"{"stdout":"x"}"#), "只能用在 exec 用例"),
        (http(r#"{"stderr":"x"}"#), "只能用在 exec 用例"),
        (
            r#"{"exec":{"run":"x"},"pre":"req.url = 1"}"#.into(),
            "exec 用例不支持 pre 脚本",
        ),
        (
            r#"{"exec":{"run":"x"},"capture":{"h":"header:X-Id"}}"#.into(),
            "exec 用例没有响应头",
        ),
        (
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/x"},"capture":{"o":"exec:stdout"}}"#
                .into(),
            "只能用在 exec 用例",
        ),
        (
            r#"{"exec":{"run":"x"},"request":{"method":"GET","url":"{{baseUrl}}/x"}}"#.into(),
            "exec",
        ),
        (r#"{"exec":{"run":"echo {{nobody}}"}}"#.into(), "nobody"),
    ];
    for (body, want) in &cases {
        let (code, msgs) = validate_one(d, body);
        let hits = msgs.iter().filter(|m| m.contains(want)).count();
        assert_eq!(hits, 1, "{body}\n应恰好一条含「{want}」：{msgs:?}");
        assert_eq!(msgs.len(), 1, "{body}\n不该有别的问题：{msgs:?}");
        // 未定义变量是警告，其余是错误
        let expect_code = if *want == "nobody" { Some(0) } else { Some(2) };
        assert_eq!(code, expect_code, "{body}: {msgs:?}");
    }
}

#[test]
fn fmt_fix_keeps_exec_case_valid() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    assert!(run_cli(&["init"], d).status.success());

    let rel = "collections/exec/01-fmt.json";
    std::fs::create_dir_all(d.join("collections/exec")).unwrap();
    std::fs::write(
        d.join(rel),
        r#"{"name":"t","exec":{"run":"echo ok"},"tests":["res.status === 0"]}"#,
    )
    .unwrap();

    let fix = run_cli(&["fmt", rel, "--fix"], d);
    assert!(
        fix.status.success(),
        "fmt --fix 失败：{}",
        String::from_utf8_lossy(&fix.stderr)
    );

    let (code, msgs) = validate_one_existing(d, rel);
    assert_eq!(code, Some(0), "fmt --fix 后 validate 应通过：{msgs:?}");
    assert!(msgs.is_empty(), "fmt --fix 后不应产生问题：{msgs:?}");
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.join(rel)).unwrap()).unwrap();
    assert!(
        after.pointer("/expect/status").is_none(),
        "不能把 exec 改写成非法的 expect.status：{after}"
    );
    assert_eq!(
        after.pointer("/expect/exitCode"),
        Some(&serde_json::json!(0))
    );
}

fn validate_one_existing(root: &std::path::Path, rel: &str) -> (Option<i32>, Vec<String>) {
    let out = run_cli(&["validate", rel, "--report", "json"], root);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
    let msgs = v["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            format!(
                "{}: {}",
                i["rule"].as_str().unwrap(),
                i["message"].as_str().unwrap()
            )
        })
        .collect();
    (out.status.code(), msgs)
}
