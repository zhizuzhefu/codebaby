//! 纯文本导出：`export -f text` 的「用例明细」一节
mod common;
use common::*;
use tempfile::TempDir;

fn export_text(d: &std::path::Path) -> String {
    let out = run_cli(&["export", "-f", "text"], d);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let path = std::fs::read_dir(d)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "txt"))
        .unwrap_or_else(|| panic!("没有导出文本：{}", String::from_utf8_lossy(&out.stdout)));
    std::fs::read_to_string(path).unwrap()
}

/// 取「用例明细」一节（到下一节标题或文末）
fn detail_section(text: &str) -> &str {
    let start = text.find("用例明细").expect("没有用例明细");
    let rest = &text[start..];
    rest.find("\n失败详情").map_or(rest, |end| &rest[..end])
}

#[test]
fn text_export_lists_every_check() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    let port = spawn_detail_api();
    write_api_fixture(d, port);
    write_case(
        d,
        "api/01-login.json",
        r#"{"name":"登录","description":"登录后拿到 token",
           "request":{"method":"POST","url":"{{baseUrl}}/login","headers":{"X-Case":"detail"},"body":{"json":{"name":"alice"}}},
           "expect":{"status":200,"body":{"code":0,"data.uid":42,"data.token":{"type":"string"}}},"capture":{"token":"data.token"}}"#,
    );
    let down = closed_port();
    write_case(
        d,
        "api/04-down.json",
        &format!(
            r#"{{"name":"连不上","request":{{"method":"GET","url":"http://127.0.0.1:{down}/x"}},"expect":{{"status":200}}}}"#
        ),
    );
    write_case(
        d,
        "api/05-bare.json",
        r#"{"name":"没有检查项","request":{"method":"GET","url":"{{baseUrl}}/me"}}"#,
    );
    let _ = run_cli(&["run", "collections/api"], d);

    let text = export_text(d);
    let timeline = text.find("时间线").expect("时间线");
    let detail = text.find("用例明细").expect("用例明细");
    let failure = text.find("失败详情").expect("失败详情");
    assert!(timeline < detail && detail < failure, "{text}");
    let sec = detail_section(&text);

    assert!(
        sec.contains("✔ 登录（collections/api/01-login.json）"),
        "{sec}"
    );
    assert!(sec.contains("场景: 登录后拿到 token"), "{sec}");
    assert!(
        sec.contains(&format!("POST http://127.0.0.1:{port}/login → 200")),
        "{sec}"
    );
    assert!(sec.contains("✔ body.data.uid = 42（实际 42）"), "{sec}");
    let lines: Vec<&str> = sec.lines().collect();
    let i = lines
        .iter()
        .position(|l| l.contains("✘ body.data.uid = 43"))
        .unwrap_or_else(|| panic!("{sec}"));
    assert!(lines[i + 1].contains("↳ 期望 43，实际 42"), "{sec}");
    // 没写描述的用例没有「场景:」行
    assert_eq!(sec.matches("场景:").count(), 1, "{sec}");
    // 关闭端口：没有响应，有错误
    assert!(
        sec.contains(&format!("GET http://127.0.0.1:{down}/x → 没有收到响应")),
        "{sec}"
    );
    assert!(sec.contains("错误: "), "{sec}");
    assert!(sec.contains("（没有检查项）"), "{sec}");
    // 登录拿到的 token 出现在断言的实际值里（02-me 的请求头随后用到它）：导出时必须打码
    assert!(
        sec.contains("✔ body.data.token type \"string\"（实际 ****）"),
        "{sec}"
    );
    assert!(!text.contains("tok-0123456789abcdef"), "{text}");
}

/// 帮助文字和文档要写明 text 含「用例明细」、导出带全部检查项、凭据与字段名打码
#[test]
fn docs_describe_export_and_masking() {
    let dir = TempDir::new().unwrap();
    let out = run_cli(&["export", "--help"], dir.path());
    let help = String::from_utf8_lossy(&out.stdout)
        .split('\u{1b}')
        .map(|s| s.split_once('m').map_or(s, |(_, rest)| rest))
        .collect::<String>();
    assert!(help.contains("用例明细"), "{help}");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cli = std::fs::read_to_string(root.join("docs/guide/cli.md")).unwrap();
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    assert!(cli.contains("用例明细"), "cli.md 没写用例明细");
    assert!(cli.contains("全部检查项"), "cli.md 没写导出内容");
    assert!(
        cli.contains("打码") && cli.contains("字段名"),
        "cli.md 没写打码"
    );
    assert!(
        readme.contains("全部检查项") && readme.contains("打码"),
        "README 没写导出内容与打码"
    );
}
