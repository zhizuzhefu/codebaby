//! 原生全量远端 Runner 全链路离线端到端集成测试（Task 6）
mod common;

use common::*;
use rkvm::mock::{MockConfig, MockServer};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const SRV_TOKEN: &str = "srv-tok-secret-012345";
const WRONG_TOKEN: &str = "wrong-tok-secret-99999";
const PROXY_PASS: &str = "pxp-secret-678";
const API_SECRET: &str = "api-secret-xyz-98765";

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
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

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out.sort();
    out
}

fn dir_entries_names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn wait_work_dir_empty(work_dir: &Path, timeout: Duration) {
    let start = Instant::now();
    loop {
        let entries = dir_entries_names(work_dir);
        if entries.is_empty() {
            return;
        }
        assert!(
            start.elapsed() < timeout,
            "远端工作目录应在 {timeout:?} 内清空，仍残留: {entries:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn run_cli_env(args: &[&str], cwd: &Path, envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("NO_COLOR")
        .env_remove("CODEBABY_REMOTE_TOKEN")
        .env_remove("CODEBABY_SERVE_TOKEN")
        .env_remove("CODEBABY_SERVE_LISTEN")
        .env_remove("CODEBABY_PROXY")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("启动 codebaby 失败")
}

fn stdout_str(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr_str(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

struct ServeProc {
    child: Option<Child>,
    addr: String,
    port: u16,
    ready_line: String,
    stdout_buf: Arc<Mutex<Vec<u8>>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    out_join: Option<std::thread::JoinHandle<()>>,
    err_join: Option<std::thread::JoinHandle<()>>,
}

impl ServeProc {
    fn spawn(work_dir: &Path, extra_args: &[&str], envs: &[(&str, &str)]) -> Self {
        Self::spawn_with_shell_prefix("", work_dir, extra_args, envs)
    }

    fn spawn_with_shell_prefix(
        shell_prefix: &str,
        work_dir: &Path,
        extra_args: &[&str],
        envs: &[(&str, &str)],
    ) -> Self {
        let mut cmd = if shell_prefix.is_empty() {
            let mut c = Command::new(BIN);
            c.arg("serve")
                .arg("--listen")
                .arg("127.0.0.1:0")
                .arg("--work-dir")
                .arg(work_dir)
                .arg("--json")
                .args(extra_args);
            c
        } else {
            let mut c = Command::new("/bin/sh");
            c.arg("-c")
                .arg(format!("{shell_prefix} exec \"$0\" \"$@\""))
                .arg(BIN)
                .arg("serve")
                .arg("--listen")
                .arg("127.0.0.1:0")
                .arg("--work-dir")
                .arg(work_dir)
                .arg("--json")
                .args(extra_args);
            c
        };

        cmd.env_remove("NO_COLOR")
            .env_remove("CODEBABY_SERVE_TOKEN")
            .env_remove("CODEBABY_SERVE_LISTEN")
            .env_remove("CODEBABY_REMOTE_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in envs {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().expect("启动 codebaby serve 失败");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");

        let stdout_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::channel::<String>();

        let out_acc = stdout_buf.clone();
        let out_join = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut first = String::new();
            if reader.read_line(&mut first).is_ok() {
                {
                    let mut g = out_acc.lock().unwrap();
                    g.extend_from_slice(first.as_bytes());
                }
                let _ = tx.send(first);
            }
            let mut rest = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        rest.clear();
                        rest.extend_from_slice(&chunk[..n]);
                        out_acc.lock().unwrap().extend_from_slice(&rest);
                    }
                }
            }
        });

        let err_acc = stderr_buf.clone();
        let err_join = std::thread::spawn(move || {
            let mut reader = stderr;
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => err_acc.lock().unwrap().extend_from_slice(&chunk[..n]),
                }
            }
        });

        let ready_line = rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|e| {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "codebaby serve 未在 10s 内打印就绪 JSON ({e}); stderr={}",
                    String::from_utf8_lossy(&stderr_buf.lock().unwrap())
                );
            });

        let info: Value = serde_json::from_str(ready_line.trim()).unwrap_or_else(|e| {
            let _ = child.kill();
            let _ = child.wait();
            panic!("serve 就绪行不是合法 JSON ({e}): {ready_line}");
        });

        let addr = info["listenAddr"].as_str().expect("listenAddr").to_string();
        let port = info["port"].as_u64().expect("port") as u16;
        let _reported_wd = PathBuf::from(info["workDir"].as_str().expect("workDir"));

        Self {
            child: Some(child),
            addr,
            port,
            ready_line,
            stdout_buf,
            stderr_buf,
            out_join: Some(out_join),
            err_join: Some(err_join),
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("serve child active").id()
    }

    fn logs(&self) -> (String, String) {
        let out = String::from_utf8_lossy(&self.stdout_buf.lock().unwrap()).into_owned();
        let err = String::from_utf8_lossy(&self.stderr_buf.lock().unwrap()).into_owned();
        (out, err)
    }

    fn terminate_and_wait(&mut self, timeout: Duration) -> ExitStatus {
        let mut child = self.child.take().expect("serve already waited");
        send_sig(&child, "TERM");
        let start = Instant::now();
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if start.elapsed() >= timeout {
                let _ = child.kill();
                panic!("codebaby serve 未在 {timeout:?} 内退出");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if let Some(j) = self.out_join.take() {
            let _ = j.join();
        }
        if let Some(j) = self.err_join.take() {
            let _ = j.join();
        }
        status
    }
}

impl Drop for ServeProc {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            send_sig(&child, "TERM");
            let start = Instant::now();
            loop {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                if start.elapsed() > Duration::from_secs(2) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        if let Some(j) = self.out_join.take() {
            let _ = j.join();
        }
        if let Some(j) = self.err_join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(unix)]
fn send_sig(child: &Child, sig: &str) {
    let _ = Command::new("/bin/sh")
        .args(["-c", &format!("kill -{sig} {}", child.id())])
        .status();
}

#[cfg(not(unix))]
fn send_sig(child: &Child, _sig: &str) {
    let _ = child;
}

fn raw_http_request(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect remote serve");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    if !body.is_empty() {
        stream.write_all(body).unwrap();
    }
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("非法 HTTP 响应头: {head}"));
    (status, resp_body.to_string())
}

fn find_case<'a>(r: &'a Value, suffix: &str) -> &'a Value {
    r["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["file"].as_str().is_some_and(|f| f.ends_with(suffix)))
        .unwrap_or_else(|| panic!("报告中找不到 {suffix}: {r:#}"))
}

fn write_file(path: &Path, content: impl AsRef<[u8]>) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

// ============================================================================
// 场景 1：`serve` 鉴权、健康探测与 `doctor --remote`（AC3, AC10）
// ============================================================================

#[test]
fn serve_auth_health_and_doctor_remote() {
    let tmp = TempDir::new().unwrap();
    let wd = tmp.path().join("srv-work");
    std::fs::create_dir_all(&wd).unwrap();

    // 1. 无 Token 且未传 --no-auth 时拒绝启动并返回非零退出码
    let no_tok = run_cli_env(&["serve", "--listen", "127.0.0.1:0"], tmp.path(), &[]);
    assert_ne!(
        no_tok.status.code(),
        Some(0),
        "无 Token 应拒绝启动: stdout={} stderr={}",
        stdout_str(&no_tok),
        stderr_str(&no_tok)
    );
    assert!(
        stderr_str(&no_tok).contains("Token") || stderr_str(&no_tok).contains("--no-auth"),
        "{}",
        stderr_str(&no_tok)
    );
    assert!(dir_entries_names(&wd).is_empty());

    // 2. 启动带 Token 的真实 serve 子进程
    let mut srv = ServeProc::spawn(&wd, &[], &[("CODEBABY_SERVE_TOKEN", SRV_TOKEN)]);
    assert!(!srv.ready_line.contains(SRV_TOKEN), "{}", srv.ready_line);
    let ready: Value = serde_json::from_str(srv.ready_line.trim()).unwrap();
    assert_eq!(ready["authRequired"], true);
    assert!(srv.port > 0);

    // 3. 缺失或错误 Bearer Token 调 GET /v1/health 与 POST /v1/jobs 均得 401，且不建工作目录
    let dummy_job = br#"{"protocol":1,"clientVersion":"0.1.0","kind":"run"}"#;
    for (method, path, body) in [
        ("GET", "/v1/health", &b""[..]),
        ("POST", "/v1/jobs", &dummy_job[..]),
    ] {
        let (st_missing, body_missing) = raw_http_request(
            &srv.addr,
            method,
            path,
            &[("X-Codebaby-Protocol", "1")],
            body,
        );
        assert_eq!(st_missing, 401, "{method} {path} missing: {body_missing}");
        assert!(!body_missing.contains(SRV_TOKEN));

        let auth = format!("Bearer {WRONG_TOKEN}");
        let (st_wrong, body_wrong) = raw_http_request(
            &srv.addr,
            method,
            path,
            &[("X-Codebaby-Protocol", "1"), ("Authorization", &auth)],
            body,
        );
        assert_eq!(st_wrong, 401, "{method} {path} wrong: {body_wrong}");
        assert!(!body_wrong.contains(SRV_TOKEN));
        assert!(!body_wrong.contains(WRONG_TOKEN));
    }
    // 防假阳性：未鉴权 POST /v1/jobs 绝不能创建任何工作目录
    assert!(
        dir_entries_names(&wd).is_empty(),
        "401 请求后 work-dir 必须为空: {:?}",
        dir_entries_names(&wd)
    );

    // 4. 合法 Token 请求 GET /v1/health 返回 200 及协议与能力结构
    let ok_auth = format!("Bearer {SRV_TOKEN}");
    let (st_ok, body_ok) = raw_http_request(
        &srv.addr,
        "GET",
        "/v1/health",
        &[("X-Codebaby-Protocol", "1"), ("Authorization", &ok_auth)],
        b"",
    );
    assert_eq!(st_ok, 200, "{body_ok}");
    let health: Value = serde_json::from_str(&body_ok).unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["protocol"], 1);
    assert!(health["version"].as_str().is_some_and(|v| !v.is_empty()));
    assert!(health["os"].as_str().is_some_and(|v| !v.is_empty()));
    assert!(health["arch"].as_str().is_some_and(|v| !v.is_empty()));
    assert_eq!(health["activeJobs"], 0);
    assert!(health["maxJobs"].as_u64().unwrap() >= 1);
    for cap in ["http", "grpc", "ws", "exec", "vnc"] {
        assert_eq!(health["capabilities"][cap], true, "{health}");
    }

    // 5. doctor --remote --json（合法 Token 退出 0；错误 Token 退出 2 且不泄露 Token；不可达端口退出 2）
    let doc_ok = run_cli_env(
        &["doctor", "--remote", &srv.addr, "--json"],
        tmp.path(),
        &[("CODEBABY_REMOTE_TOKEN", SRV_TOKEN)],
    );
    assert_eq!(
        doc_ok.status.code(),
        Some(0),
        "stdout={} stderr={}",
        stdout_str(&doc_ok),
        stderr_str(&doc_ok)
    );
    let doc_v: Value = serde_json::from_slice(&doc_ok.stdout).unwrap();
    assert_eq!(doc_v["ok"], true);
    assert_eq!(doc_v["remote"], srv.addr);
    assert_eq!(doc_v["protocol"], 1);
    assert!(doc_v["capabilities"]["http"].as_bool().unwrap());
    assert!(!stdout_str(&doc_ok).contains(SRV_TOKEN));

    let doc_bad = run_cli_env(
        &[
            "doctor",
            "--remote",
            &srv.addr,
            "--remote-token-env",
            "CB_TEST_DOC_BAD",
            "--json",
        ],
        tmp.path(),
        &[("CB_TEST_DOC_BAD", WRONG_TOKEN)],
    );
    assert_eq!(doc_bad.status.code(), Some(2), "{}", stdout_str(&doc_bad));
    let combined_bad = format!("{}{}", stdout_str(&doc_bad), stderr_str(&doc_bad));
    assert!(!combined_bad.contains(SRV_TOKEN), "{combined_bad}");
    assert!(!combined_bad.contains(WRONG_TOKEN), "{combined_bad}");

    let dead = format!("127.0.0.1:{}", closed_port());
    let doc_dead = run_cli_env(
        &["doctor", "--remote", &dead, "--json"],
        tmp.path(),
        &[("CODEBABY_REMOTE_TOKEN", SRV_TOKEN)],
    );
    assert_eq!(doc_dead.status.code(), Some(2));

    let status = srv.terminate_and_wait(Duration::from_secs(5));
    #[cfg(unix)]
    assert_eq!(status.code(), Some(143), "{status:?}");
    let (s_out, s_err) = srv.logs();
    assert!(!s_out.contains(SRV_TOKEN) && !s_err.contains(SRV_TOKEN));
    assert!(!s_out.contains(WRONG_TOKEN) && !s_err.contains(WRONG_TOKEN));
}

// ============================================================================
// 场景 2：混合测试全链路与精确依赖收集（AC5, AC7）
// ============================================================================

fn mixed_api_handler(raw: &[u8]) -> TestResponse {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body = if split + 4 <= raw.len() {
        &raw[split + 4..]
    } else {
        &[]
    };
    let first = head.lines().next().unwrap_or_default();
    let target = first.split_whitespace().nth(1).unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");

    let header_val = |name: &str| -> String {
        head.lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| v.trim().to_string())
            })
            .unwrap_or_default()
    };

    let json_resp = |st: u16, v: Value| {
        (
            st,
            "application/json".to_string(),
            vec![],
            v.to_string().into_bytes(),
        )
    };

    match path {
        "/api/login" if first.starts_with("POST ") => {
            json_resp(200, json!({"ok": true, "token": "wf-tok-999"}))
        }
        "/api/check" => {
            let auth = header_val("authorization");
            let root_col = header_val("x-root-col");
            let sub_col = header_val("x-sub-col");
            let local_hdr = header_val("x-local-var");
            json_resp(
                200,
                json!({
                    "ok": true,
                    "auth": auth,
                    "rootCol": root_col,
                    "subCol": sub_col,
                    "localVar": local_hdr
                }),
            )
        }
        "/api/user" => {
            let u = target
                .split_once("u=")
                .map(|(_, v)| v.split('&').next().unwrap_or(""))
                .unwrap_or("");
            json_resp(200, json!({"user": u}))
        }
        "/api/upload" if first.starts_with("POST ") => {
            let ct = header_val("content-type");
            let has_bytes = body
                .windows(b"avatar-bin-42".len())
                .any(|w| w == b"avatar-bin-42");
            json_resp(
                200,
                json!({
                    "uploaded": ct.starts_with("multipart/form-data") && has_bytes
                }),
            )
        }
        _ => json_resp(404, json!({"error": "not found"})),
    }
}

#[test]
fn mixed_pipeline_http_exec_vnc_workflow_and_deps() {
    let api_port = spawn_server(mixed_api_handler);
    let vnc_mock = MockServer::start(MockConfig {
        width: 80,
        height: 60,
        ..Default::default()
    });

    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    let srv_wd = tmp.path().join("srv-work");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&srv_wd).unwrap();

    // 项目配置：defaultEnv=test, vnc.hosts.box, grpc.protos/importPaths, workflows(needs)
    write_file(
        &proj.join("codebaby.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "defaultEnv": "test",
            "timeoutMs": 5000,
            "vars": { "baseUrl": format!("http://127.0.0.1:{api_port}") },
            "grpc": {
                "protos": ["protos/echo.proto"],
                "importPaths": ["protos/inc"]
            },
            "vnc": {
                "hosts": {
                    "box": { "address": vnc_mock.addr, "keyboard": "pc" }
                }
            },
            "workflows": {
                "auth": {
                    "steps": [{ "run": "fixtures/auth-login.json" }]
                },
                "smoke": {
                    "needs": ["auth"],
                    "steps": [
                        { "run": "fixtures/02-after-login.json" },
                        { "run": "collections/sub" }
                    ]
                }
            }
        }))
        .unwrap(),
    );

    // 环境：dev / test / test.local（应上传）/ other.local（不应上传）
    write_file(&proj.join("envs/dev.json"), r#"{"vars":{}}"#);
    write_file(&proj.join("envs/test.json"), r#"{"vars":{}}"#);
    write_file(
        &proj.join("envs/test.local.json"),
        r#"{"vars":{"localOnlyVar":"from-test-local"}}"#,
    );
    write_file(
        &proj.join("envs/other.local.json"),
        r#"{"vars":{"shouldNotUpload":"secret-other"}}"#,
    );

    // gRPC .proto & importPaths
    write_file(
        &proj.join("protos/echo.proto"),
        "syntax = \"proto3\"; package demo; message Ping { string msg = 1; }\n",
    );
    write_file(
        &proj.join("protos/inc/common.proto"),
        "syntax = \"proto3\"; package demo; message Empty {}\n",
    );

    // 跨目录 CSV（../data/users.csv）与 multipart 上传附件与 android.apk
    write_file(
        &proj.join("data/users.csv"),
        "label,uname\nfirst,alice\nsecond,bob\n",
    );
    write_file(&proj.join("assets/avatar.png"), b"PNG-avatar-bin-42-end");
    write_file(&proj.join("assets/app.apk"), b"dummy-apk-bytes");
    write_file(&proj.join("subwork/helper.txt"), "ok-helper\n");

    // 本地残留状态与排除目录（绝不能被打包上传）
    write_file(&proj.join(".codebaby/runs/old.json"), r#"{"stale":true}"#);
    write_file(&proj.join(".git/HEAD"), "ref: refs/heads/main\n");
    write_file(&proj.join("target/junk.bin"), "junk");
    write_file(
        &proj.join("node_modules/pkg/index.js"),
        "module.exports={};",
    );

    // collections 外部的 workflow fixture 步骤
    write_file(
        &proj.join("fixtures/auth-login.json"),
        r#"{"name":"前置登录","request":{"method":"POST","url":"{{baseUrl}}/api/login"},"expect":{"status":200,"body":{"ok":true}},"capture":{"wfToken":"token"}}"#,
    );
    write_file(
        &proj.join("fixtures/02-after-login.json"),
        r#"{"name":"携带工作流Token","request":{"method":"GET","url":"{{baseUrl}}/api/check","headers":{"Authorization":"Bearer {{wfToken}}"}},"expect":{"status":200,"body":{"ok":true,"auth":"Bearer wf-tok-999"}}}"#,
    );

    // 多级 collection.json
    write_file(
        &proj.join("collections/collection.json"),
        r#"{"vars":{"rootVar":"root-v"},"headers":{"X-Root-Col":"root-col"}}"#,
    );
    write_file(
        &proj.join("collections/sub/collection.json"),
        r#"{"vars":{"subVar":"sub-v"},"headers":{"X-Sub-Col":"sub-col"}}"#,
    );

    // 混合用例：HTTP + multipart + 跨目录 CSV + exec + vnc Mock 截图
    write_file(
        &proj.join("collections/sub/01-http.json"),
        r#"{"name":"HTTP多级配置","request":{"method":"GET","url":"{{baseUrl}}/api/check","headers":{"X-Local-Var":"{{localOnlyVar}}"}},"expect":{"status":200,"body":{"rootCol":"root-col","subCol":"sub-col","localVar":"from-test-local"}}}"#,
    );
    write_file(
        &proj.join("collections/sub/02-upload.json"),
        r#"{"name":"Multipart上传","request":{"method":"POST","url":"{{baseUrl}}/api/upload","body":{"multipart":{"note":"hi","file":{"file":"../../assets/avatar.png","type":"image/png"}}}},"expect":{"status":200,"body":{"uploaded":true}}}"#,
    );
    write_file(
        &proj.join("collections/03-csv.json"),
        r#"{"name":"跨目录CSV","cases":{"file":"../data/users.csv"},"request":{"method":"GET","url":"{{baseUrl}}/api/user?u={{uname}}"},"expect":{"status":200,"body":{"user":"{{uname}}"}}}"#,
    );
    #[cfg(unix)]
    write_file(
        &proj.join("collections/sub/04-exec.json"),
        r#"{"name":"远端目录核查","exec":{"run":"test -f helper.txt && (cd .. && find . -maxdepth 4 | sort)","cwd":"subwork"},"expect":{"exitCode":0}}"#,
    );
    write_file(
        &proj.join("collections/sub/05-vnc.json"),
        r#"{"name":"VNC截图","vnc":{"host":"box","steps":[{"press":"Enter"},{"type":"ok"},{"expect":{"title":"mock"}},{"screenshot":"vnc-done"}]}}"#,
    );

    let srv = ServeProc::spawn(&srv_wd, &[], &[("CODEBABY_SERVE_TOKEN", SRV_TOKEN)]);
    let envs = [("CODEBABY_REMOTE_TOKEN", SRV_TOKEN)];

    // 1. 执行 workflow smoke（含 needs: ["auth"] 与 collections/ 外的 fixtures/）
    let wf_out = run_cli_env(
        &[
            "workflow", "smoke", "--remote", &srv.addr, "--report", "json",
        ],
        &proj,
        &envs,
    );
    assert_eq!(
        wf_out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        stdout_str(&wf_out),
        stderr_str(&wf_out)
    );
    let wf_json: Value = serde_json::from_slice(&wf_out.stdout).unwrap();
    assert_eq!(wf_json["failed"], 0, "{wf_json:#}");
    assert!(wf_json["passed"].as_u64().unwrap() >= 5, "{wf_json:#}");

    // `--no-needs` 跳过 `auth` 前置流程：因缺少 `wfToken` 而失败，证明 `--no-needs` 真实透传到远端
    let no_needs_out = run_cli_env(
        &["workflow", "smoke", "--no-needs", "--remote", &srv.addr],
        &proj,
        &envs,
    );
    assert_ne!(
        no_needs_out.status.code(),
        Some(0),
        "--no-needs 跳过 auth 后应失败"
    );

    // 核实服务端工作区收齐全部必需依赖且不含排除目录与 unrelated local env
    #[cfg(unix)]
    {
        let srv_wd_canon = std::fs::canonicalize(&srv_wd).unwrap();
        let proj_canon = std::fs::canonicalize(&proj).unwrap();
        let ex = find_case(&wf_json, "04-exec.json");
        let exec_cwd = ex["request"]["cwd"].as_str().expect("exec request.cwd");
        assert!(
            exec_cwd.starts_with(srv_wd_canon.to_string_lossy().as_ref()),
            "exec cwd 应指向远端临时目录 ({srv_wd_canon:?})，实际: {exec_cwd}"
        );
        assert!(
            !exec_cwd.starts_with(proj_canon.to_string_lossy().as_ref()),
            "exec cwd 不应为本机项目路径: {exec_cwd}"
        );
        let listing = ex["response"]["body"].as_str().unwrap();
        for must_have in [
            "./codebaby.json",
            "./envs/test.local.json",
            "./protos/echo.proto",
            "./protos/inc/common.proto",
            "./assets/avatar.png",
            "./collections/collection.json",
            "./collections/sub/collection.json",
            "./fixtures/auth-login.json",
            "./subwork/helper.txt",
        ] {
            assert!(
                listing.contains(must_have),
                "远端缺 {must_have}:\n{listing}"
            );
        }
        for must_exclude in [
            ".codebaby/runs/old.json",
            "envs/other.local.json",
            ".git",
            "target/",
            "node_modules",
        ] {
            assert!(
                !listing.contains(must_exclude),
                "远端不应包含 {must_exclude}:\n{listing}"
            );
        }
    }

    // 2. 全量 run collections（含 ../data/users.csv 数据驱动）
    let run_out = run_cli_env(
        &[
            "run",
            "collections",
            "--remote",
            &srv.addr,
            "--report",
            "json",
        ],
        &proj,
        &envs,
    );
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        stdout_str(&run_out),
        stderr_str(&run_out)
    );
    let run_json: Value = serde_json::from_slice(&run_out.stdout).unwrap();
    assert_eq!(run_json["failed"], 0, "{run_json:#}");
    assert!(
        run_json["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["file"].as_str().unwrap().ends_with("03-csv.json"))
            .count()
            == 2,
        "CSV 应展开 2 条用例: {run_json:#}"
    );
    // 验证 VNC Mock 确实收到按键
    assert!(!vnc_mock.keys_down().is_empty());

    // 从子目录执行相对用例（`cd collections/sub && codebaby run 01-http.json --remote ...`）同样能解析项目根并成功执行
    let sub_run = run_cli_env(
        &[
            "run",
            "01-http.json",
            "--remote",
            &srv.addr,
            "--report",
            "json",
        ],
        &proj.join("collections/sub"),
        &envs,
    );
    assert_eq!(
        sub_run.status.code(),
        Some(0),
        "子目录运行失败: stdout={} stderr={}",
        stdout_str(&sub_run),
        stderr_str(&sub_run)
    );
    let sub_json: Value = serde_json::from_slice(&sub_run.stdout).unwrap();
    assert_eq!(sub_json["passed"], 1, "{sub_json:#}");

    // 3. 验证 android.apk（相对收集 + 绝对跳过）在 --dry-run 下正常，不阻断
    write_file(
        &proj.join("collections/android-check/01-rel.json"),
        r#"{"android":{"app":"com.example.rel","apk":"assets/app.apk","steps":[{"expect":{"text":"ok"}}]}}"#,
    );
    write_file(
        &proj.join("collections/android-check/02-abs.json"),
        r#"{"android":{"app":"com.example.abs","apk":"/opt/nonexistent/app.apk","steps":[{"expect":{"text":"ok"}}]}}"#,
    );
    let dry_android = run_cli_env(
        &[
            "run",
            "collections/android-check",
            "--dry-run",
            "--remote",
            &srv.addr,
        ],
        &proj,
        &envs,
    );
    assert_eq!(
        dry_android.status.code(),
        Some(0),
        "{}",
        stderr_str(&dry_android)
    );

    // 4. 防假阳性：删去被引用的本地 multipart 附件或 cases.file 后跑远端执行，必须失败报错
    std::fs::remove_file(proj.join("assets/avatar.png")).unwrap();
    let missing_mp = run_cli_env(
        &[
            "run",
            "collections/sub/02-upload.json",
            "--remote",
            &srv.addr,
        ],
        &proj,
        &envs,
    );
    assert_ne!(
        missing_mp.status.code(),
        Some(0),
        "删去 multipart 附件后远端必须失败"
    );

    std::fs::remove_file(proj.join("data/users.csv")).unwrap();
    let missing_csv = run_cli_env(
        &["run", "collections/03-csv.json", "--remote", &srv.addr],
        &proj,
        &envs,
    );
    assert_ne!(
        missing_csv.status.code(),
        Some(0),
        "删去 cases.file 后远端必须失败"
    );

    // 5. `..` 逃逸项目根的相对依赖直接以退出码 2 报错拒绝
    write_file(
        &proj.join("collections/escape/01-bad.json"),
        r#"{"cases":{"file":"../../../outside.csv"},"request":{"method":"GET","url":"{{baseUrl}}/api/user"}}"#,
    );
    let esc_out = run_cli_env(
        &["run", "collections/escape", "--remote", &srv.addr],
        &proj,
        &envs,
    );
    assert_eq!(
        esc_out.status.code(),
        Some(2),
        "逃逸项目根应退出 2: {}",
        stderr_str(&esc_out)
    );

    wait_work_dir_empty(&srv_wd, Duration::from_secs(3));
}

// ============================================================================
// 场景 3：产物回拉、历史、export 与 `--failed` 重跑（AC8）
// ============================================================================

static FAIL_FLAG: AtomicBool = AtomicBool::new(true);

fn toggle_api_handler(raw: &[u8]) -> TestResponse {
    let first = String::from_utf8_lossy(raw)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let path = first
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    let json_resp = |st: u16, v: Value| {
        (
            st,
            "application/json".to_string(),
            vec![],
            v.to_string().into_bytes(),
        )
    };
    match path {
        "/login" => json_resp(200, json!({"token": "tok-rerunnable-1"})),
        "/use" => {
            if FAIL_FLAG.load(Ordering::SeqCst) {
                json_resp(500, json!({"ok": false}))
            } else {
                json_resp(200, json!({"ok": true}))
            }
        }
        "/independent" => json_resp(200, json!({"ok": true, "kind": "indep"})),
        _ => json_resp(404, json!({"ok": false})),
    }
}

#[test]
fn artifacts_history_export_and_failed_rerun() {
    let api_port = spawn_server(toggle_api_handler);
    let vnc_mock = MockServer::start(MockConfig {
        width: 80,
        height: 60,
        ..Default::default()
    });

    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    let srv_wd = tmp.path().join("srv-work");
    let abs_out_dir = tmp.path().join("pulled-out");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&srv_wd).unwrap();

    write_file(
        &proj.join("codebaby.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "vars": { "baseUrl": format!("http://127.0.0.1:{api_port}") },
            "vnc": { "hosts": { "box": { "address": vnc_mock.addr, "keyboard": "pc" } } }
        }))
        .unwrap(),
    );
    write_file(&proj.join("envs/dev.json"), r#"{"vars":{}}"#);
    write_file(
        &proj.join("collections/mix/01-http.json"),
        r#"{"name":"健康接口","request":{"method":"GET","url":"{{baseUrl}}/independent"},"expect":{"status":200,"body":{"ok":true}}}"#,
    );
    write_file(
        &proj.join("collections/mix/02-vnc.json"),
        r#"{"name":"桌面截图","vnc":{"host":"box","steps":[{"press":"Enter"},{"expect":{"title":"mock"}},{"screenshot":"shot1"}]}}"#,
    );

    // 预写入本机历史与 report.html，然后清空以防假阳性
    write_file(&proj.join(".codebaby/runs/stale-id.json"), "{}");
    write_file(&proj.join("report.html"), "stale");
    std::fs::remove_dir_all(proj.join(".codebaby/runs")).unwrap();
    std::fs::remove_file(proj.join("report.html")).unwrap();

    // 初始化 git 仓库使 meta.git 生效（同时验证 .git 不影响远端）
    let _ = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&proj)
        .status();
    let _ = Command::new("git")
        .args(["config", "user.name", "Test User"])
        .current_dir(&proj)
        .status();
    let _ = Command::new("git")
        .args(["config", "user.email", "test@example.com"])
        .current_dir(&proj)
        .status();
    let _ = Command::new("git")
        .args(["add", "codebaby.json", "envs", "collections"])
        .current_dir(&proj)
        .status();
    let _ = Command::new("git")
        .args(["commit", "-q", "-m", "init"])
        .current_dir(&proj)
        .status();

    let srv = ServeProc::spawn(&srv_wd, &[], &[("CODEBABY_SERVE_TOKEN", SRV_TOKEN)]);
    let envs = [("CODEBABY_REMOTE_TOKEN", SRV_TOKEN)];

    // 1. 远端执行 --report html -o <abs_dir>
    let out = run_cli_env(
        &[
            "run",
            "collections/mix",
            "--remote",
            &srv.addr,
            "--report",
            "html",
            "-o",
            abs_out_dir.to_str().unwrap(),
        ],
        &proj,
        &envs,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        stdout_str(&out),
        stderr_str(&out)
    );

    // 核实本机 .codebaby/runs/<id>.json、meta.remote、meta.git 与截图
    let runs_dir = proj.join(".codebaby/runs");
    let hist_jsons: Vec<_> = walk_files(&runs_dir)
        .into_iter()
        .filter(|p| {
            p.parent() == Some(runs_dir.as_path()) && p.extension().is_some_and(|e| e == "json")
        })
        .collect();
    assert_eq!(hist_jsons.len(), 1, "应拉回恰好 1 份历史: {hist_jsons:?}");
    let hist_path = &hist_jsons[0];
    let hist_id = hist_path
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let hist_raw = std::fs::read_to_string(hist_path).unwrap();
    assert!(!hist_raw.contains(SRV_TOKEN));
    let hist_val: Value = serde_json::from_str(&hist_raw).unwrap();
    assert_eq!(hist_val["meta"]["id"], hist_id);
    assert_eq!(hist_val["meta"]["remote"], srv.addr);
    assert!(
        hist_val["meta"]["git"]["commit"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "应写入本机 meta.git: {}",
        hist_val["meta"]
    );

    let shots: Vec<_> = walk_files(&runs_dir.join(&hist_id))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jpg"))
        .collect();
    assert!(
        !shots.is_empty(),
        "应回拉至少 1 张 .jpg 截图: {:?}",
        walk_files(&runs_dir)
    );

    // 核实 ./report.html 与 -o <abs_dir>/**/*.resp.json
    let html = std::fs::read_to_string(proj.join("report.html")).expect("本机 report.html 应生成");
    assert!(
        html.contains("data:image/jpeg;base64,"),
        "report.html 应内嵌截图 base64"
    );

    let resp_files: Vec<_> = walk_files(&abs_out_dir)
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".resp.json"))
        .collect();
    let http_resp = resp_files
        .iter()
        .find(|p| p.to_string_lossy().ends_with("01-http.resp.json"))
        .unwrap_or_else(|| panic!("应拉回 01-http.resp.json: {resp_files:?}"));
    let resp_val: Value =
        serde_json::from_str(&std::fs::read_to_string(http_resp).unwrap()).unwrap();
    assert_eq!(resp_val["status"], 200);
    assert!(resp_val["body"]
        .as_str()
        .unwrap()
        .contains("\"kind\":\"indep\""));

    // 2. 本地 codebaby export <id> 成功生成含截图报告
    let exported_html = tmp.path().join("exported.html");
    let exp = run_cli_env(
        &["export", &hist_id, "-o", exported_html.to_str().unwrap()],
        &proj,
        &[],
    );
    assert_eq!(exp.status.code(), Some(0), "{}", stderr_str(&exp));
    let exp_content = std::fs::read_to_string(&exported_html).unwrap();
    assert!(exp_content.contains("data:image/jpeg;base64,"));

    // 3. --no-history 与 --dry-run 不增加本机历史
    let count_histories = || {
        walk_files(&runs_dir)
            .into_iter()
            .filter(|p| {
                p.parent() == Some(runs_dir.as_path()) && p.extension().is_some_and(|e| e == "json")
            })
            .count()
    };
    let before = count_histories();
    let nh = run_cli_env(
        &[
            "run",
            "collections/mix",
            "--remote",
            &srv.addr,
            "--no-history",
        ],
        &proj,
        &envs,
    );
    assert_eq!(nh.status.code(), Some(0));
    assert_eq!(count_histories(), before, "--no-history 不应新增历史");

    let dr = run_cli_env(
        &["run", "collections/mix", "--remote", &srv.addr, "--dry-run"],
        &proj,
        &envs,
    );
    assert_eq!(dr.status.code(), Some(0));
    assert_eq!(count_histories(), before, "--dry-run 不应新增历史");

    // 4. --failed 重跑：造 1 个失败（依赖前置登录捕获）+ 1 个无关成功用例
    std::fs::remove_dir_all(&runs_dir).unwrap();
    write_file(
        &proj.join("collections/failflow/01-login.json"),
        r#"{"name":"登录","request":{"method":"POST","url":"{{baseUrl}}/login"},"expect":{"status":200},"capture":{"ftok":"token"}}"#,
    );
    write_file(
        &proj.join("collections/failflow/02-use.json"),
        r#"{"name":"需重跑","request":{"method":"GET","url":"{{baseUrl}}/use","headers":{"Authorization":"Bearer {{ftok}}"}},"expect":{"status":200,"body":{"ok":true}}}"#,
    );
    write_file(
        &proj.join("collections/failflow/03-ok.json"),
        r#"{"name":"无关成功","request":{"method":"GET","url":"{{baseUrl}}/independent"},"expect":{"status":200}}"#,
    );

    FAIL_FLAG.store(true, Ordering::SeqCst);
    let first_fail = run_cli_env(
        &["run", "collections/failflow", "--remote", &srv.addr],
        &proj,
        &envs,
    );
    assert_eq!(first_fail.status.code(), Some(1));

    // 修复服务端响应，再跑 --failed
    FAIL_FLAG.store(false, Ordering::SeqCst);
    let rerun = run_cli_env(
        &["run", "--failed", "--remote", &srv.addr, "--report", "json"],
        &proj,
        &envs,
    );
    assert_eq!(
        rerun.status.code(),
        Some(0),
        "stdout={} stderr={}",
        stdout_str(&rerun),
        stderr_str(&rerun)
    );
    let rerun_v: Value = serde_json::from_slice(&rerun.stdout).unwrap();
    let results = rerun_v["results"].as_array().unwrap();
    assert!(
        results.len() < 3 && results.len() == 2,
        "应仅重跑失败用例及其前置用例（严格小于全量 3 条），实际: {rerun_v:#}"
    );
    assert!(results
        .iter()
        .all(|c| !c["file"].as_str().unwrap().ends_with("03-ok.json")));

    // 此时已无最近失败用例，再跑 --failed 不连远端也返回 0
    let none_failed = run_cli_env(&["run", "--failed", "--remote", &srv.addr], &proj, &envs);
    assert_eq!(none_failed.status.code(), Some(0));

    wait_work_dir_empty(&srv_wd, Duration::from_secs(3));
}

// ============================================================================
// 场景 4：退出码矩阵、报告格式、参数转发与优先级/防递归（AC6, AC7）
// ============================================================================

fn ok_or_fail_handler(raw: &[u8]) -> TestResponse {
    let first = String::from_utf8_lossy(raw)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let path = first
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    match path {
        "/ok" => (
            200,
            "application/json".into(),
            vec![],
            br#"{"ok":true}"#.to_vec(),
        ),
        _ => (
            404,
            "application/json".into(),
            vec![],
            br#"{"ok":false}"#.to_vec(),
        ),
    }
}

#[test]
fn exit_codes_report_formats_and_target_precedence() {
    let api_port = spawn_server(ok_or_fail_handler);
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    let srv_wd = tmp.path().join("srv-work");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&srv_wd).unwrap();

    let dead_port = closed_port();
    let dead_addr = format!("127.0.0.1:{dead_port}");

    // 先测 codebaby.json 含未知字段 remote.extra 或明文 remote.token 时退出 2
    write_file(
        &proj.join("codebaby.json"),
        json!({
            "version": 1,
            "remote": { "address": dead_addr, "token": "plain-not-allowed" }
        })
        .to_string(),
    );
    write_file(&proj.join("envs/dev.json"), r#"{"vars":{}}"#);
    write_file(
        &proj.join("collections/m/01-ok.json"),
        r#"{"name":"成功项","tags":["smoke"],"request":{"method":"GET","url":"{{baseUrl}}/ok"},"expect":{"status":200,"body":{"ok":true}}}"#,
    );
    let bad_cfg = run_cli_env(&["run", "collections/m"], &proj, &[]);
    assert_eq!(bad_cfg.status.code(), Some(2), "{}", stderr_str(&bad_cfg));

    // 配置不可达默认 remote，校验 --local 与 --remote 覆盖以及 verify --plan 默认本地
    write_file(
        &proj.join("fixtures/w1.json"),
        r#"{"name":"流程独立检查","request":{"method":"GET","url":"{{baseUrl}}/ok"},"expect":{"status":200,"body":{"ok":true}}}"#,
    );
    write_file(
        &proj.join("codebaby.json"),
        json!({
            "version": 1,
            "vars": { "baseUrl": format!("http://127.0.0.1:{api_port}") },
            "remote": { "address": dead_addr },
            "workflows": {
                "w1": { "steps": [{ "run": "fixtures/w1.json" }] }
            }
        })
        .to_string(),
    );
    write_file(
        &proj.join("collections/m/02-fail.json"),
        r#"{"name":"失败项","tags":["slow"],"request":{"method":"GET","url":"{{baseUrl}}/ok"},"expect":{"status":201}}"#,
    );
    #[cfg(unix)]
    write_file(
        &proj.join("collections/m/03-exec.json"),
        r#"{"name":"远端位置","tags":["smoke"],"exec":{"run":"pwd -P"},"expect":{"exitCode":0}}"#,
    );

    // 1. 默认 remote 不可达时：--local 走本地；verify --plan 默认走本地
    let local_ok = run_cli_env(
        &["run", "collections/m", "--tag", "smoke", "--local"],
        &proj,
        &[],
    );
    assert_eq!(local_ok.status.code(), Some(0), "{}", stderr_str(&local_ok));

    let plan_local = run_cli_env(&["verify", "--plan"], &proj, &[]);
    assert_eq!(
        plan_local.status.code(),
        Some(0),
        "verify --plan 未显式传 --remote 应保持本地: {}",
        stderr_str(&plan_local)
    );

    // 2. 启动真实 serve，验证 --remote 覆盖坏端口、退出码 0/1/2、报告格式矩阵
    let srv = ServeProc::spawn(&srv_wd, &[], &[("CODEBABY_SERVE_TOKEN", SRV_TOKEN)]);
    let envs = [("CODEBABY_REMOTE_TOKEN", SRV_TOKEN)];

    // pass -> 0 + --report json + 过滤参数 + exec cwd 在远端
    let srv_wd_canon = std::fs::canonicalize(&srv_wd).unwrap();
    let pass_json = run_cli_env(
        &[
            "--no-proxy",
            "run",
            "collections/m",
            "--remote",
            &srv.addr,
            "-e",
            "dev",
            "--tag",
            "smoke",
            "--parallel",
            "2",
            "-v",
            "--report",
            "json",
        ],
        &proj,
        &envs,
    );
    assert_eq!(
        pass_json.status.code(),
        Some(0),
        "{}",
        stderr_str(&pass_json)
    );
    let pj: Value = serde_json::from_slice(&pass_json.stdout).unwrap();
    assert_eq!(pj["failed"], 0);
    #[cfg(unix)]
    {
        let ex = find_case(&pj, "03-exec.json");
        let cwd = ex["request"]["cwd"].as_str().unwrap();
        assert!(
            cwd.starts_with(srv_wd_canon.to_string_lossy().as_ref()),
            "exec request.cwd 应位于远端 work-dir: {cwd}"
        );
    }

    // fail -> 1（--name + --fail-fast）
    let fail_out = run_cli_env(
        &[
            "run",
            "collections/m",
            "--remote",
            &srv.addr,
            "--name",
            "失败项",
            "--fail-fast",
        ],
        &proj,
        &envs,
    );
    assert_eq!(fail_out.status.code(), Some(1), "{}", stdout_str(&fail_out));

    // --report junit
    let junit_out = run_cli_env(
        &[
            "run",
            "collections/m",
            "--remote",
            &srv.addr,
            "--tag",
            "smoke",
            "--report",
            "junit",
        ],
        &proj,
        &envs,
    );
    assert_eq!(junit_out.status.code(), Some(0));
    let jxml = stdout_str(&junit_out);
    assert!(
        jxml.contains("<testsuites") && jxml.contains("</testsuites>"),
        "{jxml}"
    );

    // --json-stream NDJSON
    let stream_out = run_cli_env(
        &[
            "run",
            "collections/m",
            "--remote",
            &srv.addr,
            "--tag",
            "smoke",
            "--json-stream",
        ],
        &proj,
        &envs,
    );
    assert_eq!(stream_out.status.code(), Some(0));
    let mut types = Vec::new();
    for line in stdout_str(&stream_out)
        .lines()
        .filter(|l| !l.trim().is_empty())
    {
        let v: Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("NDJSON 行解析失败 ({e}): {line}"));
        if let Some(t) = v["event"].as_str() {
            types.push(t.to_string());
        }
    }
    assert!(types.iter().any(|t| t == "runStarted"), "{types:?}");
    assert!(types.iter().any(|t| t == "caseFinished"), "{types:?}");
    assert!(types.iter().any(|t| t == "runFinished"), "{types:?}");

    // verify 校验错误（缺环境）-> 2；缺失必验用例 -> 2；显式 --plan --remote -> 0
    let verify_bad_env = run_cli_env(
        &["verify", "-e", "missing-env", "--remote", &srv.addr],
        &proj,
        &envs,
    );
    assert_eq!(verify_bad_env.status.code(), Some(2));

    let verify_missing_req = run_cli_env(
        &[
            "verify",
            "--remote",
            &srv.addr,
            "--workflow",
            "w1",
            "--require-case",
            "collections/m/not-exist.json",
        ],
        &proj,
        &envs,
    );
    assert_eq!(verify_missing_req.status.code(), Some(2));

    let verify_plan_remote = run_cli_env(
        &[
            "verify",
            "--plan",
            "--remote",
            &srv.addr,
            "--workflow",
            "w1",
            "--report",
            "json",
        ],
        &proj,
        &envs,
    );
    assert_eq!(verify_plan_remote.status.code(), Some(0));
    let plan_v: Value = serde_json::from_slice(&verify_plan_remote.stdout).unwrap();
    assert!(plan_v["stages"].is_array(), "{plan_v:#}");

    // 3. codebaby.json 配有效默认远端：不传 --remote 自动走远端，且远端 worker 带 --local 不递归
    write_file(
        &proj.join("codebaby.json"),
        json!({
            "version": 1,
            "vars": { "baseUrl": format!("http://127.0.0.1:{api_port}") },
            "remote": { "address": srv.addr }
        })
        .to_string(),
    );
    let auto_remote = run_cli_env(
        &["run", "collections/m", "--tag", "smoke", "--report", "json"],
        &proj,
        &envs,
    );
    assert_eq!(
        auto_remote.status.code(),
        Some(0),
        "{}",
        stderr_str(&auto_remote)
    );
    let ar: Value = serde_json::from_slice(&auto_remote.stdout).unwrap();
    let run_id = ar["meta"]["id"].as_str().unwrap();
    let pulled_hist: Value = serde_json::from_str(
        &std::fs::read_to_string(proj.join(format!(".codebaby/runs/{run_id}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(pulled_hist["meta"]["remote"], srv.addr, "{pulled_hist:#}");
    #[cfg(unix)]
    {
        let ex = find_case(&ar, "03-exec.json");
        assert!(ex["request"]["cwd"]
            .as_str()
            .unwrap()
            .starts_with(srv_wd_canon.to_string_lossy().as_ref()));
    }

    // 4. clap 互斥与裸主机默认端口 17420 检查
    let conflict = run_cli_env(&["run", "--remote", &srv.addr, "--local"], &proj, &envs);
    assert_eq!(conflict.status.code(), Some(2));
    let wf_list_remote = run_cli_env(&["workflow", "list", "--remote", &srv.addr], &proj, &envs);
    assert_eq!(wf_list_remote.status.code(), Some(2));
    let wf_no_name = run_cli_env(&["workflow", "--remote", &srv.addr], &proj, &envs);
    assert_eq!(wf_no_name.status.code(), Some(2));

    let bare_host = run_cli_env(&["doctor", "--remote", "test-host"], &proj, &envs);
    assert_eq!(bare_host.status.code(), Some(2));
    assert!(
        stderr_str(&bare_host).contains("test-host:17420"),
        "裸主机应补默认端口 17420: {}",
        stderr_str(&bare_host)
    );

    wait_work_dir_empty(&srv_wd, Duration::from_secs(3));
}

// ============================================================================
// 场景 5：并发限制 `--max-jobs 1`、客户端 SIGTERM 取消与 SIG_IGN SIGHUP（AC9, R-9076）
// ============================================================================

#[cfg(unix)]
#[test]
fn concurrency_limit_sigterm_cancel_and_sighup_sig_ign() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    let srv_wd = tmp.path().join("srv-work");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&srv_wd).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();

    let started_flag = scratch.canonicalize().unwrap().join("started.flag");
    let delayed_marker = scratch.canonicalize().unwrap().join("delayed-5s.marker");

    write_file(&proj.join("codebaby.json"), r#"{"version":1}"#);
    write_file(
        &proj.join("envs/dev.json"),
        json!({
            "vars": {
                "startedFlag": started_flag.to_string_lossy(),
                "delayedMarker": delayed_marker.to_string_lossy()
            }
        })
        .to_string(),
    );
    write_file(
        &proj.join("collections/busy/01-hold.json"),
        r#"{"exec":{"run":"touch '{{startedFlag}}'; sleep 2","timeout":"20s"}}"#,
    );
    write_file(
        &proj.join("collections/slow/01-slow.json"),
        r#"{"exec":{"run":"touch '{{startedFlag}}'; sleep 5; touch '{{delayedMarker}}'","timeout":"30s"}}"#,
    );

    // 启动带 trap '' HUP（SIGHUP=SIG_IGN）与 --max-jobs 1 的 serve
    let mut srv = ServeProc::spawn_with_shell_prefix(
        "trap '' HUP;",
        &srv_wd,
        &["--max-jobs", "1"],
        &[("CODEBABY_SERVE_TOKEN", SRV_TOKEN)],
    );
    let envs = [("CODEBABY_REMOTE_TOKEN", SRV_TOKEN)];

    // 1. --max-jobs 1：第 1 个任务运行中时，第 2 个任务收到 HTTP 503 且退出码为 2
    let _ = std::fs::remove_file(&started_flag);
    let mut job1 = Command::new(BIN)
        .args(["run", "collections/busy", "--remote", &srv.addr])
        .current_dir(&proj)
        .env("CODEBABY_REMOTE_TOKEN", SRV_TOKEN)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let t0 = Instant::now();
    while !started_flag.exists() {
        assert!(t0.elapsed() < Duration::from_secs(10), "job1 未开始");
        std::thread::sleep(Duration::from_millis(20));
    }

    let job2 = run_cli_env(
        &["run", "collections/busy", "--remote", &srv.addr],
        &proj,
        &envs,
    );
    assert_eq!(job2.status.code(), Some(2), "{}", stderr_str(&job2));
    assert!(
        stderr_str(&job2).contains("503") || stderr_str(&job2).contains("并发"),
        "{}",
        stderr_str(&job2)
    );
    let st1 = job1.wait().unwrap();
    assert_eq!(st1.code(), Some(0));
    wait_work_dir_empty(&srv_wd, Duration::from_secs(3));

    // 2. 向本机 CLI 客户端发 SIGTERM：2s 内退出 143，远端进程组被杀，5s 延时标记文件永不生成
    let _ = std::fs::remove_file(&started_flag);
    let _ = std::fs::remove_file(&delayed_marker);
    let mut slow_client = Command::new(BIN)
        .args(["run", "collections/slow", "--remote", &srv.addr])
        .current_dir(&proj)
        .env("CODEBABY_REMOTE_TOKEN", SRV_TOKEN)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let t_start = Instant::now();
    while !started_flag.exists() {
        assert!(t_start.elapsed() < Duration::from_secs(10), "slow 未开始");
        std::thread::sleep(Duration::from_millis(20));
    }
    let started_elapsed = Instant::now();
    send_sig(&slow_client, "TERM");

    let client_status = loop {
        if let Some(st) = slow_client.try_wait().unwrap() {
            break st;
        }
        assert!(
            started_elapsed.elapsed() < Duration::from_secs(2),
            "客户端收到 SIGTERM 后未在 2s 内退出"
        );
        std::thread::sleep(Duration::from_millis(15));
    };
    assert_eq!(client_status.code(), Some(143), "{client_status:?}");
    wait_work_dir_empty(&srv_wd, Duration::from_secs(3));

    // 等过 5s 延时窗口，验证远端后台子进程确已被杀死而非跑完
    let wait_rem = Duration::from_millis(5300).saturating_sub(started_elapsed.elapsed());
    if !wait_rem.is_zero() {
        std::thread::sleep(wait_rem);
    }
    assert!(
        !delayed_marker.exists(),
        "客户端 SIGTERM 后远端延时标记文件不应生成"
    );

    // 3. SIG_IGN 下的 SIGHUP 保留：发送 SIGHUP 后 serve 继续健康响应
    let hup_st = Command::new("/bin/sh")
        .args(["-c", &format!("kill -HUP {}", srv.pid())])
        .status()
        .unwrap();
    assert!(hup_st.success());
    std::thread::sleep(Duration::from_millis(150));

    let doc_after_hup = run_cli_env(&["doctor", "--remote", &srv.addr, "--json"], &proj, &envs);
    assert_eq!(
        doc_after_hup.status.code(),
        Some(0),
        "SIG_IGN 下 SIGHUP 后 serve 应保持健康: {}",
        stderr_str(&doc_after_hup)
    );

    // 4. 再发 SIGTERM：平稳退出 143 并清空全部临时工作区
    let srv_status = srv.terminate_and_wait(Duration::from_secs(5));
    assert_eq!(srv_status.code(), Some(143), "{srv_status:?}");
    wait_work_dir_empty(&srv_wd, Duration::from_secs(2));
}

// ============================================================================
// 场景 6：全链路凭据脱敏（R-8a08 & R-214a）
// ============================================================================

fn redaction_echo_handler(raw: &[u8]) -> TestResponse {
    let text = String::from_utf8_lossy(raw);
    let auth = text
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("authorization")
                .then(|| v.trim().to_string())
        })
        .unwrap_or_default();
    let body = json!({
        "echoAuth": auth,
        "secretEcho": API_SECRET,
        "status": "fail-expect"
    });
    (
        200,
        "application/json".into(),
        vec![],
        body.to_string().into_bytes(),
    )
}

#[test]
fn full_chain_redaction_positive_and_negative() {
    let api_port = spawn_server(redaction_echo_handler);
    let proxy_port = closed_port();
    let proxy_arg = format!("http://pxu:{PROXY_PASS}@127.0.0.1:{proxy_port}");

    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    let srv_wd = tmp.path().join("srv-work");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&srv_wd).unwrap();

    write_file(
        &proj.join("codebaby.json"),
        json!({
            "version": 1,
            "vars": { "baseUrl": format!("http://127.0.0.1:{api_port}") }
        })
        .to_string(),
    );
    write_file(
        &proj.join("envs/dev.json"),
        json!({
            "vars": {
                "apiSecret": { "value": API_SECRET, "secret": true }
            }
        })
        .to_string(),
    );
    write_file(
        &proj.join("collections/sec/01-secret.json"),
        r#"{
            "name": "脱敏核查",
            "request": {
                "method": "GET",
                "url": "{{baseUrl}}/echo",
                "headers": { "Authorization": "Bearer {{apiSecret}}" }
            },
            "expect": {
                "status": 200,
                "body": { "secretEcho": "wrong-expected-value" }
            }
        }"#,
    );

    let mut srv = ServeProc::spawn(&srv_wd, &[], &[("CODEBABY_SERVE_TOKEN", SRV_TOKEN)]);
    let envs = [("CODEBABY_REMOTE_TOKEN", SRV_TOKEN)];

    // Run 1: --report json -o <out_dir> + --proxy http://pxu:<secret>@127.0.0.1:<port>
    let out_json = run_cli_env(
        &[
            "--proxy",
            &proxy_arg,
            "run",
            "collections/sec",
            "--remote",
            &srv.addr,
            "--report",
            "json",
            "-o",
            out_dir.to_str().unwrap(),
        ],
        &proj,
        &envs,
    );
    assert_eq!(
        out_json.status.code(),
        Some(1),
        "预期断言失败返回 1: stdout={} stderr={}",
        stdout_str(&out_json),
        stderr_str(&out_json)
    );
    let report_json_str = stdout_str(&out_json);
    let report_val: Value = serde_json::from_str(&report_json_str).unwrap();
    let case_val = find_case(&report_val, "01-secret.json");
    let failed_test = case_val["tests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["pass"] == false)
        .unwrap_or_else(|| panic!("应有失败断言: {case_val:#}"));
    let detail = failed_test["detail"].as_str().unwrap();
    assert!(
        detail.contains("****"),
        "R-214a 肯定断言：tests[].detail 应出现脱敏标记 `****`: {detail}"
    );
    assert!(
        report_json_str.contains("****"),
        "R-214a 肯定断言：--report json 应出现 `****`"
    );

    // Run 2: --report html + --proxy
    let out_html = run_cli_env(
        &[
            "--proxy",
            &proxy_arg,
            "run",
            "collections/sec",
            "--remote",
            &srv.addr,
            "--report",
            "html",
        ],
        &proj,
        &envs,
    );
    assert_eq!(out_html.status.code(), Some(1));

    let resp_files: Vec<_> = walk_files(&out_dir)
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".resp.json"))
        .collect();
    assert_eq!(resp_files.len(), 1);
    let resp_raw = std::fs::read_to_string(&resp_files[0]).unwrap();
    assert!(
        resp_raw.contains("****"),
        "R-214a 肯定断言：-o *.resp.json 应出现 `****`: {resp_raw}"
    );

    let runs_dir = proj.join(".codebaby/runs");
    let hist_files: Vec<_> = walk_files(&runs_dir)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    assert!(!hist_files.is_empty());
    let mut all_hist_text = String::new();
    for hf in &hist_files {
        let s = std::fs::read_to_string(hf).unwrap();
        assert!(
            s.contains("****"),
            "R-214a 肯定断言：{} 应出现 `****`",
            hf.display()
        );
        all_hist_text.push_str(&s);
    }

    let html_raw = std::fs::read_to_string(proj.join("report.html")).unwrap();
    assert!(
        html_raw.contains("****"),
        "R-214a 肯定断言：report.html 应出现 `****`"
    );

    let _ = srv.terminate_and_wait(Duration::from_secs(5));
    let (srv_stdout, srv_stderr) = srv.logs();

    // 否定断言：三类敏感凭据在所有输出文件与两端标准流中均绝不能出现
    let surfaces = [
        ("--report json stdout", report_json_str),
        ("--report json stderr", stderr_str(&out_json)),
        ("--report html stdout", strip_ansi(&stdout_str(&out_html))),
        ("--report html stderr", stderr_str(&out_html)),
        ("-o *.resp.json", resp_raw),
        (".codebaby/runs/*.json", all_hist_text),
        ("report.html", html_raw),
        ("serve stdout", srv_stdout),
        ("serve stderr", srv_stderr),
    ];
    for (surface, content) in surfaces {
        for secret in [SRV_TOKEN, PROXY_PASS, API_SECRET] {
            assert!(
                !content.contains(secret),
                "凭据 `{secret}` 泄露到 {surface}: {content}"
            );
        }
    }
}
