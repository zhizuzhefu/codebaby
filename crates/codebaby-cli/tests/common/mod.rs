//! 集成测试共用的辅助：运行二进制、测试内 HTTP 服务、报告明细夹具项目
#![allow(dead_code)]
use std::path::Path;
use std::process::Command;

pub const BIN: &str = env!("CARGO_BIN_EXE_codebaby");

pub fn run_cli(args: &[&str], cwd: &Path) -> std::process::Output {
    Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env_remove("NO_COLOR")
        .output()
        .expect("启动 codebaby 失败")
}

/// 测试响应：(状态码, Content-Type, 额外响应头, 响应体)
pub type TestResponse = (u16, String, Vec<(String, String)>, Vec<u8>);

/// 测试内 HTTP 响应器：读完一个请求（头 + Content-Length 体），交给 handler 生成响应
pub fn spawn_server(handler: fn(&[u8]) -> TestResponse) -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + len {
                        break;
                    }
                }
            }
            let (status, ctype, headers, body) = handler(&buf);
            let mut head = format!("HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
            for (k, v) in headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            let _ = s.write_all(head.as_bytes());
            // HEAD 的响应只有头（Content-Length 仍是正文长度），与真实服务一致
            if !buf.starts_with(b"HEAD ") {
                let _ = s.write_all(&body);
            }
        }
    });
    port
}

/// 报告明细用的测试接口：/login /me /big?n= /text /bin，其余 404
pub fn detail_api(raw: &[u8]) -> TestResponse {
    let text = String::from_utf8_lossy(raw).to_string();
    let first = text.lines().next().unwrap_or_default().to_string();
    let target = first.split_whitespace().nth(1).unwrap_or("/").to_string();
    let auth = text
        .lines()
        .find_map(|l| {
            l.strip_prefix("Authorization: ")
                .or_else(|| l.strip_prefix("authorization: "))
        })
        .unwrap_or("")
        .trim()
        .to_string();
    let json = |status: u16, v: serde_json::Value, headers: Vec<(String, String)>| {
        (
            status,
            "application/json".to_string(),
            headers,
            v.to_string().into_bytes(),
        )
    };
    let path = target.split('?').next().unwrap_or("/");
    match path {
        "/login" if first.starts_with("POST ") => json(
            200,
            serde_json::json!({"code": 0, "data": {"token": "tok-0123456789abcdef", "uid": 42}}),
            vec![
                (
                    "Set-Cookie".into(),
                    "sid=sess-0123456789; Path=/; HttpOnly".into(),
                ),
                ("X-Trace-Id".into(), "tr-7".into()),
            ],
        ),
        "/me" => json(
            200,
            serde_json::json!({"code": 0, "data": {"uid": 42, "auth": auth, "items": [{"id": 1, "price": 9.5}, {"id": 2, "price": 3}]}}),
            vec![],
        ),
        "/big" => {
            let n: usize = target
                .split_once("n=")
                .and_then(|(_, v)| v.split('&').next())
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            json(200, serde_json::json!({"pad": "x".repeat(n)}), vec![])
        }
        "/text" => (
            200,
            "text/plain".into(),
            vec![],
            br#"pong <b class="pwn">x</b>"#.to_vec(),
        ),
        "/bin" => {
            let mut b = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
            b.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x80, 0x01, 0x02, 0x03, 0x04]);
            (200, "image/png".into(), vec![], b)
        }
        _ => json(404, serde_json::json!({"code": 404}), vec![]),
    }
}

pub fn spawn_detail_api() -> u16 {
    spawn_server(detail_api)
}

/// 一个已关闭的本地端口（连接必然被拒绝）
pub fn closed_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// 往 `collections/<rel>` 写一个用例文件
pub fn write_case(root: &Path, rel: &str, body: &str) {
    let path = root.join("collections").join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

/// API 夹具项目：`codebaby.json` 的 baseUrl 指向 `port`，`collections/api/` 有登录、查询、查询失败三个用例
pub fn write_api_fixture(root: &Path, port: u16) {
    write_project(root, port, "");
    write_case(
        root,
        "api/01-login.json",
        r#"{"name":"登录","request":{"method":"POST","url":"{{baseUrl}}/login","headers":{"X-Case":"detail"},"body":{"json":{"name":"alice"}}},
           "expect":{"status":200,"body":{"code":0}},"capture":{"token":"data.token"}}"#,
    );
    write_case(
        root,
        "api/02-me.json",
        r#"{"name":"查询","request":{"method":"GET","url":"{{baseUrl}}/me","headers":{"Authorization":"Bearer {{token}}"}},
           "expect":{"status":200,"headers":{"Content-Type":{"contains":"json"}},"body":{"data.uid":42,"data.items[*].price":{"gt":0}}}}"#,
    );
    write_case(
        root,
        "api/03-me-fail.json",
        r#"{"name":"查询失败","request":{"method":"GET","url":"{{baseUrl}}/me"},
           "expect":{"body":{"data.uid":43}}}"#,
    );
}

/// 最小项目：baseUrl 指向 127.0.0.1:port；`extra_vars` 是追加在 vars 里的 JSON 片段（以逗号开头，可为空）
pub fn write_project(root: &Path, port: u16, extra_vars: &str) {
    std::fs::create_dir_all(root.join("collections")).unwrap();
    std::fs::write(
        root.join("codebaby.json"),
        format!(
            r#"{{"version":1,"timeoutMs":5000,"vars":{{"baseUrl":"http://127.0.0.1:{port}"{extra_vars}}}}}"#
        ),
    )
    .unwrap();
}

/// `run … --report json` 的标准输出解析成 JSON
pub fn report_json(args: &[&str], cwd: &Path) -> serde_json::Value {
    let out = run_cli(args, cwd);
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "报告不是 JSON：{e}\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}
