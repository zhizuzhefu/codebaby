//! 用例描述 description：从用例文件进入 --report json、运行历史和 export -f json
mod common;
use common::*;
use serde_json::Value;
use tempfile::TempDir;

fn find<'a>(r: &'a Value, file_suffix: &str) -> &'a Value {
    r["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["file"].as_str().unwrap().ends_with(file_suffix))
        .unwrap_or_else(|| panic!("报告里没有 {file_suffix}：{r:#}"))
}

#[test]
fn description_reaches_report_history_and_export() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_api_fixture(d, spawn_detail_api());
    // 01-login 写描述，02-me 不写
    write_case(
        d,
        "api/01-login.json",
        r#"{"name":"登录","description":"登录后拿到 token","request":{"method":"POST","url":"{{baseUrl}}/login"},
           "expect":{"status":200,"body":{"code":0}},"capture":{"token":"data.token"}}"#,
    );
    let check = |r: &Value, who: &str| {
        assert_eq!(
            find(r, "01-login.json")["description"],
            "登录后拿到 token",
            "{who}"
        );
        // 没写描述的用例不输出这个键
        assert!(
            find(r, "02-me.json").get("description").is_none(),
            "{who}：{r:#}"
        );
    };

    let r = report_json(&["run", "collections/api", "--report", "json"], d);
    check(&r, "--report json");

    let runs = d.join(".codebaby/runs");
    let file = std::fs::read_dir(&runs)
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|x| x == "json"))
        .expect("运行历史");
    let hist: Value = serde_json::from_slice(&std::fs::read(file.path()).unwrap()).unwrap();
    check(&hist, "历史");

    let out = d.join("exported.json");
    assert_eq!(
        run_cli(&["export", "-f", "json", "-o", out.to_str().unwrap()], d)
            .status
            .code(),
        Some(0)
    );
    let exported: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    check(&exported, "export -f json");
}

#[test]
fn data_driven_rows_share_the_description() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    write_project(d, spawn_detail_api(), "");
    write_case(
        d,
        "api/01-rows.json",
        r#"{"name":"批量","description":"每行都登录","request":{"method":"POST","url":"{{baseUrl}}/login"},
           "expect":{"status":200},"cases":[{"label":"a"},{"label":"b"}]}"#,
    );
    let r = report_json(&["run", "collections/api", "--report", "json"], d);
    let rows: Vec<&Value> = r["results"].as_array().unwrap().iter().collect();
    assert!(rows.len() >= 2, "{r:#}");
    assert!(
        rows.iter().all(|c| c["description"] == "每行都登录"),
        "{r:#}"
    );
}
