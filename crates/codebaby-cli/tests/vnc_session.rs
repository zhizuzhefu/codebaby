//! vnc 会话模式：复用一条连接、权限与凭据、起停与发现、空闲退出、崩溃残留、并发串行、起不来时报清楚（模拟 VNC 服务端）
#![cfg(unix)]
mod common;
use common::*;
use rkvm::mock::{Event, MockConfig, MockServer};
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const PASSWORD_ENV: &str = "CODEBABY_VNC_PASSWORD";
const PW: &str = "pw-0123456789";

/// 项目目录 + 独立的 CODEBABY_HOME（放在 /tmp 下，socket 路径短，不会回退到 /tmp/codebaby-<uid>）。
/// 结束时 `session stop --all`，再把记下的会话进程都杀掉
struct Fixture {
    project: TempDir,
    home: TempDir,
    pids: Mutex<Vec<u32>>,
}

impl Fixture {
    fn new() -> Fixture {
        let f = Fixture {
            project: TempDir::new().unwrap(),
            home: tempfile::Builder::new()
                .prefix("cbs")
                .tempdir_in("/tmp")
                .unwrap(),
            pids: Mutex::new(vec![]),
        };
        std::fs::write(f.project.path().join("codebaby.json"), r#"{"version":1}"#).unwrap();
        f
    }

    fn cmd(&self, args: &[&str], envs: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.arg("vnc")
            .args(args)
            .current_dir(self.project.path())
            .env("CODEBABY_HOME", self.home.path())
            .env_remove("NO_COLOR")
            .env_remove(PASSWORD_ENV);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd
    }

    fn run(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        self.cmd(args, envs).output().expect("启动 codebaby 失败")
    }

    /// `session start <host> --json`，成功时记下 pid 供收尾
    fn start(&self, host: &str, extra: &[&str], envs: &[(&str, &str)]) -> (Value, Output) {
        let mut a = vec!["session", "start", host, "--json"];
        if !extra.contains(&"--idle") {
            // 测试挂掉时会话进程最多再活两分钟
            a.extend(["--idle", "2m"]);
        }
        a.extend(extra);
        let o = self.run(&a, envs);
        let v = json_of(&o);
        if let Some(pid) = v["sessionInfo"]["pid"].as_u64() {
            self.pids.lock().unwrap().push(pid as u32);
        }
        (v, o)
    }

    fn dir(&self) -> PathBuf {
        self.home.path().join("run").join("vnc")
    }

    /// 会话目录下的文件名
    fn files(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn files_with(&self, ext: &str) -> Vec<String> {
        self.files()
            .into_iter()
            .filter(|n| n.ends_with(ext))
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.run(&["session", "stop", "--all"], &[]);
        for pid in self.pids.lock().unwrap().iter() {
            if alive(*pid) {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            }
        }
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn json_of(o: &Output) -> Value {
    let text = stdout(o);
    let v: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("stdout 不是 JSON（{e}）：{text}\nstderr：{}", stderr(o)));
    assert!(v.is_object(), "{text}");
    v
}

fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// 等到条件成立，超时返回 false
fn wait_until(within: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn pid_of(v: &Value) -> u32 {
    v["sessionInfo"]["pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("没有 sessionInfo.pid：{v}")) as u32
}

fn password_mock() -> MockServer {
    MockServer::start(MockConfig {
        password: Some(PW.into()),
        ..Default::default()
    })
}

fn click(f: &Fixture, host: &str, extra: &[&str], envs: &[(&str, &str)]) -> (Value, Output) {
    let mut a = vec!["click", host, "--at", "10,10", "--json", "--no-ocr"];
    a.extend(extra);
    let o = f.run(&a, envs);
    (json_of(&o), o)
}

/// mock 收到的左键按下次数（按钮位从 0 变 1）
fn left_presses(m: &MockServer) -> usize {
    let mut down = false;
    let mut n = 0;
    for e in m.events() {
        if let Event::Pointer { buttons, .. } = e {
            let now = buttons & 1 != 0;
            if now && !down {
                n += 1;
            }
            down = now;
        }
    }
    n
}

/// 系统里还有没有某个地址的会话进程（参数里有 `session serve` 和这个地址）
fn serve_running(addr: &str) -> bool {
    let o = Command::new("ps").args(["-axo", "args="]).output().unwrap();
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .any(|l| l.contains("session serve") && l.contains(addr))
}

#[test]
fn reuses_one_connection() {
    let m = password_mock();
    let f = Fixture::new();
    let (v, o) = f.start(&m.addr, &[], &[(PASSWORD_ENV, PW)]);
    assert_eq!(o.status.code(), Some(0), "{v}");
    assert_eq!(v["ok"], true);
    assert_eq!(v["command"], "session-start");
    let pid = pid_of(&v);
    assert!(alive(pid));
    let sock = v["sessionInfo"]["socket"].as_str().unwrap();
    assert!(Path::new(sock).exists(), "{sock}");
    // 不带密码环境变量：只能是会话进程在用它手里的连接
    for _ in 0..3 {
        let (v, o) = click(&f, &m.addr, &[], &[]);
        assert_eq!(o.status.code(), Some(0), "{v}");
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["session"], true, "{v}");
        assert_eq!(v["host"], m.addr.as_str());
        assert_eq!(v["point"], serde_json::json!({"x": 10, "y": 10}));
    }
    assert_eq!(m.connections(), 1);
    let (v, o) = click(&f, &m.addr, &["--no-session"], &[(PASSWORD_ENV, PW)]);
    assert_eq!(o.status.code(), Some(0), "{v}");
    assert_eq!(v["session"], false);
    assert_eq!(m.connections(), 2);
    let o = f.run(&["session", "stop", &m.addr], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(wait_until(Duration::from_secs(3), || !alive(pid)));
}

#[test]
fn socket_permissions_and_no_secret() {
    let m = password_mock();
    let f = Fixture::new();
    let (v, o) = f.start(&m.addr, &[], &[(PASSWORD_ENV, PW)]);
    assert_eq!(o.status.code(), Some(0), "{v}");
    let pid = pid_of(&v);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&f.dir()), 0o700);
    let sock = f.files_with(".sock");
    let meta = f.files_with(".json");
    assert_eq!((sock.len(), meta.len()), (1, 1), "{:?}", f.files());
    for name in sock.iter().chain(&meta).chain(&f.files_with(".lock")) {
        assert_eq!(mode(&f.dir().join(name)), 0o600, "{name}");
    }
    // 肯定：mock 要求密码，会话里的 click 成功 = 会话进程确实拿到了密码
    let (v, o) = click(&f, &m.addr, &[], &[]);
    assert_eq!(o.status.code(), Some(0), "{v}");
    assert_eq!(v["session"], true);
    // 否定：元数据、命令行、会话目录下所有文件都没有密码
    let meta_text = std::fs::read_to_string(f.dir().join(&meta[0])).unwrap();
    assert!(meta_text.contains(&m.addr), "{meta_text}");
    assert!(!meta_text.contains(PW), "{meta_text}");
    let ps = Command::new("ps")
        .args(["-o", "args=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let args = String::from_utf8_lossy(&ps.stdout);
    assert!(args.contains("session serve"), "{args}");
    assert!(!args.contains(PW), "{args}");
    for name in f.files() {
        let p = f.dir().join(&name);
        if name.ends_with(".sock") {
            continue;
        }
        let bytes = std::fs::read(&p).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(PW),
            "{name} 含密码"
        );
    }
    assert!(!stdout(&o).contains(PW));
}

#[test]
fn lifecycle() {
    let m = MockServer::start(MockConfig::default());
    let f = Fixture::new();
    let (v, _) = f.start(&m.addr, &[], &[]);
    assert_eq!(v["ok"], true, "{v}");
    let pid = pid_of(&v);
    assert_eq!(v["sessionInfo"]["reused"], false);
    let (v2, o) = f.start(&m.addr, &[], &[]);
    assert_eq!(o.status.code(), Some(0), "{v2}");
    assert_eq!(v2["sessionInfo"]["reused"], true);
    assert_eq!(pid_of(&v2), pid);
    // 文本模式：复用时说明是已有会话
    let o = f.run(&["session", "start", &m.addr], &[]);
    assert_eq!(o.status.code(), Some(0));
    let text = stdout(&o);
    assert!(
        text.starts_with("✔ 已有会话") && text.contains(&format!("pid {pid}")),
        "{text}"
    );
    // status
    let o = f.run(&["session", "status", "--json"], &[]);
    assert_eq!(o.status.code(), Some(0));
    let s = json_of(&o);
    assert_eq!(s["command"], "session-status");
    let list = s["sessions"].as_array().expect("sessions 数组");
    assert!(
        list.iter().any(|i| i["host"] == m.addr.as_str()
            && i["address"] == m.addr.as_str()
            && i["pid"] == pid),
        "{s}"
    );
    // 文本模式的 status 也列出来
    let o = f.run(&["session", "status", &m.addr], &[]);
    assert!(stdout(&o).contains(&pid.to_string()), "{}", stdout(&o));
    // stop
    let o = f.run(&["session", "stop", &m.addr, "--json"], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
    assert_eq!(json_of(&o)["sessionInfo"]["pid"], pid);
    assert!(wait_until(Duration::from_secs(3), || !alive(pid)));
    assert!(f.files_with(".sock").is_empty() && f.files_with(".json").is_empty());
    let (v, _) = click(&f, &m.addr, &[], &[]);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["session"], false);
    // 没有会话时 stop 也成功
    let o = f.run(&["session", "stop", &m.addr], &[]);
    assert_eq!(o.status.code(), Some(0));
    assert!(stdout(&o).contains("没有运行中的会话"), "{}", stdout(&o));
    let o = f.run(&["session", "stop", &m.addr, "--json"], &[]);
    assert_eq!(o.status.code(), Some(0));
    assert!(stdout(&o).contains("没有运行中的会话"));
}

#[test]
fn idle_exit() {
    let m = MockServer::start(MockConfig::default());
    let f = Fixture::new();
    let (v, _) = f.start(&m.addr, &["--idle", "1s"], &[]);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["sessionInfo"]["idleSecs"], 1);
    let pid = pid_of(&v);
    assert!(
        wait_until(Duration::from_secs(4), || !alive(pid)
            && f.files_with(".sock").is_empty()
            && f.files_with(".json").is_empty()),
        "{:?}",
        f.files()
    );
}

#[test]
fn stale_files_cleaned() {
    let m = MockServer::start(MockConfig::default());
    let f = Fixture::new();
    let (v, _) = f.start(&m.addr, &[], &[]);
    let pid = pid_of(&v);
    Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || !alive(pid)));
    // 残留还在
    assert_eq!(f.files_with(".sock").len(), 1);
    let (v, o) = click(&f, &m.addr, &[], &[]);
    assert_eq!(o.status.code(), Some(0), "{v}");
    assert_eq!(v["session"], false);
    assert!(f.files_with(".sock").is_empty() && f.files_with(".json").is_empty());
    let (v, o) = f.start(&m.addr, &[], &[]);
    assert_eq!(o.status.code(), Some(0), "{v}");
    let again = pid_of(&v);
    assert_ne!(again, pid);
    assert!(alive(again));
}

#[test]
fn concurrent_calls() {
    let m = MockServer::start(MockConfig::default());
    let f = Fixture::new();
    let (v, _) = f.start(&m.addr, &[], &[]);
    assert_eq!(v["ok"], true, "{v}");
    let outs: Vec<(Value, Output)> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..4)
            .map(|_| s.spawn(|| click(&f, &m.addr, &[], &[])))
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (v, o) in &outs {
        assert_eq!(o.status.code(), Some(0), "{v}");
        assert_eq!(v["session"], true, "{v}");
    }
    assert_eq!(m.connections(), 1);
    assert_eq!(left_presses(&m), 4);
}

#[test]
fn start_failures() {
    // 错误密码：退出码 4，不留文件、不留进程
    let m = password_mock();
    let f = Fixture::new();
    let (v, o) = f.start(&m.addr, &[], &[(PASSWORD_ENV, "wrong-0123456789")]);
    assert_eq!(o.status.code(), Some(4), "{v}");
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["kind"], "auth");
    assert_eq!(v["error"]["code"], 4);
    assert!(v["error"]["message"].as_str().unwrap().contains("认证失败"));
    assert!(!stdout(&o).contains("wrong-0123456789"));
    // 只剩空的锁文件（保留它，免得并发启动时两个会话锁在不同 inode 上）
    assert!(
        f.files().iter().all(|n| n.ends_with(".lock")),
        "{:?}",
        f.files()
    );
    assert!(f.files_with(".sock").is_empty() && f.files_with(".json").is_empty());
    assert!(
        wait_until(Duration::from_secs(3), || !serve_running(&m.addr)),
        "还有会话进程"
    );
    // 连不上的端口：退出码 3
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let closed = format!("127.0.0.1:{port}");
    let (v, o) = f.start(&closed, &[], &[]);
    assert_eq!(o.status.code(), Some(3), "{v}");
    assert_eq!(v["error"]["kind"], "connect");
    // 只剩空的锁文件（保留它，免得并发启动时两个会话锁在不同 inode 上）
    assert!(
        f.files().iter().all(|n| n.ends_with(".lock")),
        "{:?}",
        f.files()
    );
    assert!(f.files_with(".sock").is_empty() && f.files_with(".json").is_empty());
    assert!(wait_until(Duration::from_secs(3), || !serve_running(
        &closed
    )));
    // 会话目录权限宽于 0700：退出码 7，不自动改
    let ok = MockServer::start(MockConfig::default());
    std::fs::create_dir_all(f.dir()).unwrap();
    std::fs::set_permissions(f.dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let (v, o) = f.start(&ok.addr, &[], &[]);
    assert_eq!(o.status.code(), Some(7), "{v}");
    assert_eq!(v["error"]["kind"], "session");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("755"),
        "{v}"
    );
    assert_eq!(
        std::fs::metadata(f.dir()).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(ok.connections(), 0);
    // 文本模式同样的退出码，错误到 stderr
    let o = f.run(&["session", "start", &ok.addr], &[]);
    assert_eq!(o.status.code(), Some(7));
    assert!(stderr(&o).contains("错误:"), "{}", stderr(&o));
    assert!(stdout(&o).is_empty());
}

#[test]
fn bad_idle_is_usage() {
    let m = MockServer::start(MockConfig::default());
    let f = Fixture::new();
    let o = f.run(
        &["session", "start", &m.addr, "--idle", "25h", "--json"],
        &[],
    );
    assert_eq!(o.status.code(), Some(2));
    assert_eq!(json_of(&o)["error"]["kind"], "usage");
    assert_eq!(m.connections(), 0);
    // 没写 host 也没写 --all
    let o = f.run(&["session", "stop", "--json"], &[]);
    assert_eq!(o.status.code(), Some(2));
}

/// 文本模式里「截图 …」那一行的路径（去掉颜色）
fn shot_line(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        l.split_once("截图 ")
            .map(|(_, p)| p.replace("\x1b[0m", "").trim().to_string())
    })
}

#[test]
fn text_mode_through_session() {
    let m = MockServer::start(MockConfig::default());
    let f = Fixture::new();
    let (v, _) = f.start(&m.addr, &[], &[]);
    assert_eq!(v["ok"], true, "{v}");
    // 经会话、不带 --json 的 snapshot：与直连一样打印截图路径
    let o = f.run(&["snapshot", &m.addr, "--no-ocr"], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let text = stdout(&o);
    let shot = shot_line(&text).unwrap_or_else(|| panic!("没有截图行：{text}"));
    assert!(Path::new(&shot).exists(), "{shot}");
    // 文本模式 click：✔ 行与直连一致
    let o = f.run(&["click", &m.addr, "--at", "10,10"], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let text = stdout(&o);
    assert!(
        text.lines()
            .next()
            .is_some_and(|l| l.starts_with("✔ 点击 (10, 10) @ (10, 10)")),
        "{text}"
    );
    assert!(
        shot_line(&text).is_some_and(|p| Path::new(&p).exists()),
        "{text}"
    );
    // 确实都经了会话：只有会话那一条连接
    assert_eq!(m.connections(), 1);
}

#[test]
fn concurrent_starts_share_one_session() {
    let m = MockServer::start(MockConfig::default());
    let f = Fixture::new();
    let outs: Vec<(Value, Output)> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..3)
            .map(|_| s.spawn(|| f.start(&m.addr, &[], &[])))
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut pids = vec![];
    for (v, o) in &outs {
        assert_eq!(o.status.code(), Some(0), "{v}");
        pids.push(pid_of(v));
    }
    pids.dedup();
    assert_eq!(pids.len(), 1, "{pids:?}");
    let fresh = outs
        .iter()
        .filter(|(v, _)| v["sessionInfo"]["reused"] == false)
        .count();
    assert_eq!(fresh, 1);
    assert_eq!(m.connections(), 1);
}
