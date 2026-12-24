//! HTTP 流式调试 CLI 集成测试：实时输出、视图切换、非流式回落、`--suggest`、脱敏与两段式 Ctrl-C
mod common;
use common::{write_case, write_project, BIN};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// 剥离 ANSI 转义序列，方便断言纯文本
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for ch in chars.by_ref() {
                if ch.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 读完一个 HTTP 请求头（按 \r\n\r\n 结束）
fn read_request_head(stream: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    while let Ok(n) = stream.read(&mut tmp) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// 启动自定义流式测试服务：每次连接执行 `handler`
fn spawn_stream_server<F>(handler: F) -> u16
where
    F: Fn(std::net::TcpStream, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handler = std::sync::Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let h = handler.clone();
            std::thread::spawn(move || {
                let mut s = stream;
                let req = read_request_head(&mut s);
                h(s, req);
            });
        }
    });
    port
}

fn cli_cmd(cwd: &std::path::Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(args).current_dir(cwd).env_remove("NO_COLOR");
    cmd
}

#[test]
fn raw_and_stream_view_conflict_and_reject_invalid_view() {
    let dir = TempDir::new().unwrap();
    write_project(dir.path(), 1, "");
    write_case(
        dir.path(),
        "01-a.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/sse"}}"#,
    );
    let out = cli_cmd(
        dir.path(),
        &[
            "send",
            "collections/01-a.json",
            "--raw",
            "--stream-view",
            "events",
        ],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("unexpected argument"), "{err}");
    assert!(
        err.contains("cannot be used with")
            && err.contains("--raw")
            && err.contains("--stream-view"),
        "{err}"
    );

    let out = cli_cmd(
        dir.path(),
        &["send", "collections/01-a.json", "--stream-view", "invalid"],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("invalid") && err.contains("events"), "{err}");
}

#[test]
fn send_streams_incrementally_before_process_exit() {
    let port = spawn_stream_server(|mut s, _| {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nX-Stream-Id: st-1\r\nConnection: close\r\n\r\n";
        let _ = s.write_all(head.as_bytes());
        let _ = s.flush();
        let _ = s.write_all(b"event: delta\nid: e1\ndata: first-chunk\n\n");
        let _ = s.flush();
        std::thread::sleep(Duration::from_millis(450));
        let _ = s.write_all(b"event: delta\nid: e2\ndata: second-chunk\n\n");
        let _ = s.flush();
        std::thread::sleep(Duration::from_millis(450));
        let _ = s.write_all(b"event: delta\nid: e3\ndata: third-chunk\n\n");
        let _ = s.flush();
    });

    let dir = TempDir::new().unwrap();
    write_project(dir.path(), port, "");
    write_case(
        dir.path(),
        "01-sse.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/sse"}}"#,
    );

    let mut child = cli_cmd(dir.path(), &["send", "collections/01-sse.json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut header_at: Option<Instant> = None;
    let mut first_frame_at: Option<Instant> = None;
    let mut lines = Vec::new();
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 0 {
        let clean = strip_ansi(&line);
        if header_at.is_none() && clean.contains("TTFB") {
            header_at = Some(Instant::now());
        }
        if first_frame_at.is_none() && clean.contains("first-chunk") {
            first_frame_at = Some(Instant::now());
        }
        lines.push(clean);
        line.clear();
    }
    let status = child.wait().unwrap();
    let exited_at = Instant::now();
    assert!(status.success(), "exit={status:?}\n{}", lines.join(""));

    let t_head = header_at.expect("应实时输出包含 TTFB 的状态行");
    let t_first = first_frame_at.expect("应实时输出第 1 帧");
    let head_lead = exited_at.saturating_duration_since(t_head);
    let first_lead = exited_at.saturating_duration_since(t_first);
    assert!(
        head_lead >= Duration::from_millis(250),
        "状态/TTFB 应早于进程退出 ≥ 250ms，实际 {head_lead:?}\n{}",
        lines.join("")
    );
    assert!(
        first_lead >= Duration::from_millis(250),
        "第 1 帧应早于进程退出 ≥ 250ms，实际 {first_lead:?}\n{}",
        lines.join("")
    );

    let full = lines.join("");
    assert!(full.contains("── 流结束：eof · 3 事件 · TTFB "), "{full}");
    assert!(full.contains("X-Stream-Id: st-1"), "{full}");
    assert_eq!(
        full.matches("X-Stream-Id").count(),
        1,
        "流结束后不应重复打印响应头:\n{full}"
    );
    assert!(
        !full.contains("── 响应体"),
        "流结束后不应重复打印完整响应体:\n{full}"
    );
}

#[test]
fn send_stream_views_and_defaults() {
    let port = spawn_stream_server(|mut s, _| {
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = s.write_all(head.as_bytes());
        let _ = s.write_all(b":keepalive\n\n");
        let _ = s.write_all(b"event: delta\nid: 1\ndata: {\"text\":\"Hello \"}\n\n");
        let _ = s.write_all(b"event: delta\nid: 2\ndata: {\"text\":\"World\"}\n\n");
        let _ = s.flush();
    });

    let dir = TempDir::new().unwrap();
    write_project(dir.path(), port, "");
    // 带 request.stream.concat 的用例：未传 --stream-view 默认 concat
    write_case(
        dir.path(),
        "01-concat.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/sse","stream":{"concat":"text"}}}"#,
    );
    // 不带 concat 的用例：未传 --stream-view 默认 events
    write_case(
        dir.path(),
        "02-events.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/sse"}}"#,
    );

    // 1. 默认 concat
    let out = cli_cmd(dir.path(), &["send", "collections/01-concat.json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(
        text.contains("Hello World"),
        "默认应按 concat 拼接:\n{text}"
    );
    assert!(
        !text.contains("keepalive"),
        "concat 视图应跳过心跳:\n{text}"
    );
    assert!(text.contains("── 流结束：eof · 2 事件 · TTFB "), "{text}");

    // 2. 显式 --stream-view events 覆盖默认 concat
    let out = cli_cmd(
        dir.path(),
        &[
            "send",
            "collections/01-concat.json",
            "--stream-view",
            "events",
        ],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    let text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(
        text.contains("[delta]") && text.contains(r#"{"text":"Hello "}"#),
        "{text}"
    );
    assert!(
        text.contains("[comment]") && text.contains("keepalive"),
        "{text}"
    );

    // 3. 默认 events（无 concat）
    let out = cli_cmd(dir.path(), &["send", "collections/02-events.json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(
        text.contains("[delta]") && text.contains(r#"{"text":"World"}"#),
        "{text}"
    );

    // 4. --stream-view concat（无 concat 路径时直接拼接整段 data）
    let out = cli_cmd(
        dir.path(),
        &[
            "send",
            "collections/02-events.json",
            "--stream-view",
            "concat",
        ],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    let text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(
        text.contains(r#"{"text":"Hello "}{"text":"World"}"#),
        "{text}"
    );

    // 5. --stream-view raw 与 --raw
    for extra in [vec!["--stream-view", "raw"], vec!["--raw"]] {
        let mut args = vec!["send", "collections/01-concat.json"];
        args.extend(extra);
        let out = cli_cmd(dir.path(), &args).output().unwrap();
        assert!(out.status.success());
        let text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
        assert!(text.contains(r#"{"text":"Hello "}"#), "{text}");
        assert!(text.contains(r#"{"text":"World"}"#), "{text}");
        assert!(text.contains("── 流结束：eof · 2 事件 · TTFB "), "{text}");
    }
}

#[test]
fn non_stream_json_and_401_sse_fallback_have_no_stream_footer() {
    let port = spawn_stream_server(|mut s, req| {
        if req.contains("GET /json ") {
            let body = r#"{"ok":true,"msg":"plain"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        } else {
            let body = "data: unauthorized\n\n";
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let dir = TempDir::new().unwrap();
    write_project(dir.path(), port, "");
    write_case(
        dir.path(),
        "01-json.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/json"}}"#,
    );
    write_case(
        dir.path(),
        "02-401.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/err"}}"#,
    );

    let out = cli_cmd(dir.path(), &["send", "collections/01-json.json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(!text.contains("── 流结束："), "{text}");
    assert!(text.contains("── 响应体"), "{text}");
    assert!(text.contains("\"plain\""), "{text}");

    let out = cli_cmd(dir.path(), &["send", "collections/02-401.json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(!text.contains("── 流结束："), "{text}");
    assert!(text.contains("── 响应体"), "{text}");
    assert!(text.contains("unauthorized"), "{text}");
}

#[test]
fn send_suggest_outputs_stream_expect_and_capture() {
    let port = spawn_stream_server(|mut s, _| {
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = s.write_all(head.as_bytes());
        let _ = s.write_all(b"event: delta\nid: evt-1\ndata: {\"delta\":\"Hi \"}\n\n");
        let _ = s.write_all(b"event: delta\nid: evt-2\ndata: {\"delta\":\"there\"}\n\n");
        let _ = s.flush();
    });

    let dir = TempDir::new().unwrap();
    write_project(dir.path(), port, "");
    write_case(
        dir.path(),
        "01-sse.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/sse","stream":{"concat":"delta"}}}"#,
    );

    let out = cli_cmd(
        dir.path(),
        &["send", "collections/01-sse.json", "--suggest"],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    let text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(text.contains(r#""stopReason": "eof""#), "{text}");
    assert!(text.contains(r#""events": 2"#), "{text}");
    assert!(text.contains(r#""ttfbMs""#), "{text}");
    assert!(
        text.contains(r#""concat": {"contains": "Hi there"}"#),
        "{text}"
    );
    assert!(text.contains(r#""streamText": "stream:concat""#), "{text}");
    assert!(
        text.contains(r#""lastEventId": "stream:[-1].id""#),
        "{text}"
    );
}

#[test]
fn json_stream_redacts_while_send_interactive_keeps_non_secret_fields() {
    let field_token = "tok-field-9876543210";
    let cookie_secret = "sid=sess-secret-11223344; Path=/";
    let env_secret = "env-secret-value-55667788";

    let port = spawn_stream_server(move |mut s, _| {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nSet-Cookie: {cookie_secret}\r\nConnection: close\r\n\r\n"
        );
        let _ = s.write_all(head.as_bytes());
        let frame = format!(
            "event: auth\ndata: {{\"token\":\"{field_token}\",\"note\":\"{env_secret}\"}}\n\n"
        );
        let _ = s.write_all(frame.as_bytes());
        let _ = s.flush();
    });

    let dir = TempDir::new().unwrap();
    write_project(dir.path(), port, "");
    std::fs::create_dir_all(dir.path().join("envs")).unwrap();
    std::fs::write(
        dir.path().join("envs/dev.json"),
        serde_json::json!({
            "vars": {
                "apiKey": { "value": env_secret, "secret": true }
            }
        })
        .to_string(),
    )
    .unwrap();
    write_case(
        dir.path(),
        "01-sec.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/sse","headers":{"Authorization":"Bearer {{apiKey}}"}}}"#,
    );

    // 1. --json-stream：同时打码 secret: 变量、Set-Cookie 与 JSON "token" 字段（R-214a 肯定 + 否定双断言）
    let out = cli_cmd(
        dir.path(),
        &[
            "run",
            "collections/01-sec.json",
            "--json-stream",
            "--no-history",
        ],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    let stream_out = String::from_utf8_lossy(&out.stdout);
    assert!(stream_out.contains("streamStarted"), "{stream_out}");
    assert!(stream_out.contains("streamFrame"), "{stream_out}");
    assert!(
        stream_out.contains("****"),
        "肯定断言：应出现脱敏标记:\n{stream_out}"
    );
    assert!(
        !stream_out.contains(field_token),
        "否定断言：--json-stream 不应泄露 JSON token:\n{stream_out}"
    );
    assert!(
        !stream_out.contains("sess-secret-11223344"),
        "否定断言：--json-stream 不应泄露 Set-Cookie:\n{stream_out}"
    );
    assert!(
        !stream_out.contains(env_secret),
        "否定断言：--json-stream 不应泄露 secret: 变量:\n{stream_out}"
    );

    // 2. codebaby send 交互终端：不做字段名打码（JSON "token" 原文保留），但 secret: 变量仍替换为 ****
    let out = cli_cmd(dir.path(), &["send", "collections/01-sec.json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let send_out = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(
        send_out.contains(field_token),
        "send 交互终端不应按字段名打码 token:\n{send_out}"
    );
    assert!(
        send_out.contains("****"),
        "肯定断言：send 仍应替换 secret: 变量:\n{send_out}"
    );
    assert!(
        !send_out.contains(env_secret),
        "否定断言：send 不应泄露 secret: 变量:\n{send_out}"
    );
}

#[cfg(unix)]
#[test]
fn send_sigint_gracefully_stops_stream_saves_body_and_prints_suggest() {
    let port = spawn_stream_server(|mut s, _| {
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = s.write_all(head.as_bytes());
        let _ = s.flush();
        for i in 1..=100 {
            let msg = format!("event: tick\nid: id-{i}\ndata: frame-{i}\n\n");
            if s.write_all(msg.as_bytes()).is_err() || s.flush().is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });

    let dir = TempDir::new().unwrap();
    write_project(dir.path(), port, "");
    write_case(
        dir.path(),
        "01-inf.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/inf"}}"#,
    );
    let saved = dir.path().join("saved-stream.txt");
    let saved_str = saved.to_str().unwrap().to_string();

    let mut child = cli_cmd(
        dir.path(),
        &[
            "send",
            "collections/01-inf.json",
            "--save-body",
            &saved_str,
            "--suggest",
        ],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut sent_sigint = false;
    let mut sigint_at = Instant::now();

    while reader.read_line(&mut line).unwrap() > 0 {
        let clean = strip_ansi(&line);
        if !sent_sigint && clean.contains("frame-1") {
            sent_sigint = true;
            sigint_at = Instant::now();
            let _ = Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status();
        }
        lines.push(clean);
        line.clear();
    }
    let status = child.wait().unwrap();
    let elapsed = sigint_at.elapsed();
    assert!(sent_sigint, "应收到第 1 帧后发送 SIGINT");
    assert!(
        elapsed < Duration::from_secs(2),
        "SIGINT 后应在 2s 内退出，实际 {elapsed:?}"
    );
    assert_eq!(status.code(), Some(130), "退出码应为 130: {status:?}");

    let full = lines.join("");
    assert!(
        full.contains("── 流结束：cancelled · "),
        "应打印 cancelled 统计尾行:\n{full}"
    );
    assert!(
        full.contains(r#""stopReason": "cancelled""#),
        "应继续执行 --suggest:\n{full}"
    );
    assert!(
        full.contains("stream:[-1].id"),
        "应输出 capture 建议:\n{full}"
    );
    assert!(saved.exists(), "--save-body 文件应存在");
    let body_content = std::fs::read_to_string(&saved).unwrap();
    assert!(
        body_content.contains("frame-1"),
        "--save-body 应包含已收帧:\n{body_content}"
    );
}

#[cfg(unix)]
#[test]
fn send_preserves_sig_ign_for_sigint() {
    let port = spawn_stream_server(|mut s, _| {
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = s.write_all(head.as_bytes());
        let _ = s.write_all(b"data: part-1\n\n");
        let _ = s.flush();
        std::thread::sleep(Duration::from_millis(600));
        let _ = s.write_all(b"data: part-2\n\n");
        let _ = s.flush();
    });

    let dir = TempDir::new().unwrap();
    write_project(dir.path(), port, "");
    write_case(
        dir.path(),
        "01-ign.json",
        r#"{"request":{"method":"GET","url":"{{baseUrl}}/sse"}}"#,
    );

    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            &format!("trap '' INT; exec '{}' send collections/01-ign.json", BIN),
        ])
        .current_dir(dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut sent = false;
    while reader.read_line(&mut line).unwrap() > 0 {
        let clean = strip_ansi(&line);
        if !sent && clean.contains("part-1") {
            sent = true;
            let _ = Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status();
        }
        lines.push(clean);
        line.clear();
    }
    let status = child.wait().unwrap();
    let full = lines.join("");
    assert!(sent, "应收到 part-1 后发 SIGINT");
    assert_eq!(
        status.code(),
        Some(0),
        "SIG_IGN 下 SIGINT 不应取消运行:\n{full}"
    );
    assert!(full.contains("part-2"), "应完整收到后续帧:\n{full}");
    assert!(full.contains("── 流结束：eof · 2 事件"), "{full}");
}
