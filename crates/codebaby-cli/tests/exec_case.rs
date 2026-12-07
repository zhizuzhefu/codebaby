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
