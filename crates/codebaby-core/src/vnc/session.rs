//! VNC 会话模式（macOS / Linux）：常驻进程持有一条 VNC 连接，之后的 `codebaby vnc …` 子命令经 Unix socket 复用它。
//!
//! - 目录：`<codebaby_home>/run/vnc/`，路径过长或没有用户目录时改用 `/tmp/codebaby-<uid>/vnc/`；目录 0700，文件 0600，
//!   属主不是自己或权限更宽时报错，不自动改。
//! - 一个会话 = 一个键（项目根 + 环境 + 规范化地址 + 账号 / 密码的环境变量名），文件 `<键>.sock` / `<键>.json` / `<键>.lock`。
//! - 会话进程整个生命周期持有 `<键>.lock` 的独占锁：别人能拿到锁 = 没有存活会话，`.sock` / `.json` 是残留，可以删。
//! - 凭据只在会话进程的内存里：它继承 `session start` 那个进程的环境，按环境变量名读值；命令行、元数据、socket 往来都没有凭据。
//! - 协议：一个连接一个请求，请求和响应各一行 JSON；会话进程单线程 accept，并发调用天然串行。
use super::{run_on, tag, SessionInfo, VncErrorInfo, VncErrorKind, VncOutput, VncRequest};
use crate::engine::rkvm::Target;
use crate::protocols;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// socket 协议版本
pub const PROTOCOL_VERSION: u64 = 1;
/// socket 路径上限（字节）：macOS 的 `sun_path` 只有 104 字节
pub const SOCKET_PATH_LIMIT: usize = 100;
/// `--idle` 缺省值与允许范围（毫秒）
pub const IDLE_DEFAULT_MS: u64 = 600_000;
pub const IDLE_MIN_MS: u64 = 1_000;
pub const IDLE_MAX_MS: u64 = 86_400_000;
/// 会话进程空闲检查的轮询间隔
const POLL: Duration = Duration::from_millis(100);
/// 客户端等回复：会话超时之外再多给这么久（OCR、排队）
const REPLY_GRACE: Duration = Duration::from_secs(60);
/// `start` 等会话进程报告启动结果：会话超时之外再多给这么久
const START_GRACE: Duration = Duration::from_secs(10);
/// 会话进程等别人放开锁（客户端查残留时会短暂拿锁）
const LOCK_WAIT: Duration = Duration::from_secs(2);
/// `stop` 碰上正在启动的会话：最多等这么久（缺省连接超时 15s + START_GRACE）
const STOP_STARTUP_WAIT: Duration = Duration::from_secs(25);
/// 会话进程等请求那一行
const REQUEST_READ: Duration = Duration::from_secs(5);

/// 本进程的 uid
fn uid() -> u32 {
    // SAFETY: getuid 没有参数，总是成功
    unsafe { libc::getuid() }
}

/// FNV-1a 64 位（自己实现：跨 Rust 版本稳定，不用 `DefaultHasher`）
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 会话键：项目根（canonicalize）、环境名、规范化的 `主机:端口`、账号 / 密码的环境变量名，FNV-1a 取 16 位小写十六进制
pub fn key_for(root: Option<&Path>, env: &str, target: &Target) -> String {
    let root = root
        .map(|r| {
            fs::canonicalize(r)
                .unwrap_or_else(|_| r.to_path_buf())
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| "-".into());
    let addr = rkvm::parse_addr(&target.address)
        .map(|(h, p)| format!("{h}:{p}"))
        .unwrap_or_else(|_| target.address.trim().to_string());
    let text = format!(
        "{root}\n{env}\n{addr}\n{}\n{}",
        target.username_env.as_deref().unwrap_or("-"),
        target.password_env.as_deref().unwrap_or("-"),
    );
    format!("{:016x}", fnv1a64(text.as_bytes()))
}

fn is_key(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// 最长的那个文件名（键 16 位 + `.sock`），用来算 socket 路径长度
const LONGEST_NAME: &str = "0123456789abcdef.sock";

fn fits(dir: &Path) -> bool {
    dir.join(LONGEST_NAME).as_os_str().len() < SOCKET_PATH_LIMIT
}

/// [`session_dir`] 的可测版本：用户目录与 uid 由参数注入
pub fn session_dir_from(home: Option<&Path>, uid: u32) -> Result<PathBuf> {
    if let Some(h) = home {
        let d = h.join("run").join("vnc");
        if fits(&d) {
            return Ok(d);
        }
    }
    let d = PathBuf::from(format!("/tmp/codebaby-{uid}")).join("vnc");
    if fits(&d) {
        return Ok(d);
    }
    Err(tag(
        VncErrorKind::Session,
        format!(
            "会话 socket 路径过长（上限 {SOCKET_PATH_LIMIT} 字节）：{}",
            d.display()
        ),
    ))
}

/// 会话目录（只算路径，不创建）
pub fn session_dir() -> Result<PathBuf> {
    session_dir_from(crate::scaffold::codebaby_home().as_deref(), uid())
}

/// 要检查属主与权限的目录：会话目录本身；在 `/tmp` 下时连同 `/tmp/codebaby-<uid>`（别人可能抢先建好）
fn guarded(dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![dir.to_path_buf()];
    if let Some(p) = dir.parent() {
        if p.parent() == Some(Path::new("/tmp")) {
            v.push(p.to_path_buf());
        }
    }
    v
}

/// 目录必须是自己的、不是符号链接、没有 group / other 权限位。不自动改别人的目录
pub fn check_dir(dir: &Path) -> Result<()> {
    for d in guarded(dir) {
        let m = fs::symlink_metadata(&d).map_err(|e| {
            tag(
                VncErrorKind::Session,
                format!("会话目录 {} 读不了：{e}", d.display()),
            )
        })?;
        if !m.is_dir() {
            return Err(tag(
                VncErrorKind::Session,
                format!(
                    "会话目录 {} 不是目录（可能是符号链接），不安全",
                    d.display()
                ),
            ));
        }
        if m.uid() != uid() {
            return Err(tag(
                VncErrorKind::Session,
                format!(
                    "会话目录 {} 不属于当前用户（属主 uid {}），不安全：删掉它或换一个 CODEBABY_HOME",
                    d.display(),
                    m.uid()
                ),
            ));
        }
        let mode = m.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(tag(
                VncErrorKind::Session,
                format!(
                    "会话目录 {} 的权限是 {mode:o}，宽于 700，不安全：chmod 700 {}",
                    d.display(),
                    d.display()
                ),
            ));
        }
    }
    Ok(())
}

/// 逐级以 0700 创建会话目录，再检查属主与权限
pub fn ensure_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| {
            tag(
                VncErrorKind::Session,
                format!("建会话目录 {} 失败：{e}", dir.display()),
            )
        })?;
    check_dir(dir)
}

/// 一个会话的三个文件
struct Files {
    sock: PathBuf,
    meta: PathBuf,
    lock: PathBuf,
}

fn files(dir: &Path, key: &str) -> Files {
    Files {
        sock: dir.join(format!("{key}.sock")),
        meta: dir.join(format!("{key}.json")),
        lock: dir.join(format!("{key}.lock")),
    }
}

/// 元数据文件（不含任何凭据）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    pid: u32,
    host: String,
    address: String,
    env: String,
    root: String,
    idle_secs: u64,
    timeout_ms: u64,
    started_at_ms: u64,
    version: u64,
}

fn read_meta(f: &Files) -> Option<Meta> {
    serde_json::from_slice(&fs::read(&f.meta).ok()?).ok()
}

fn info_of(f: &Files, key: &str, m: &Meta, reused: Option<bool>) -> SessionInfo {
    SessionInfo {
        key: key.into(),
        pid: m.pid,
        socket: f.sock.display().to_string(),
        host: m.host.clone(),
        address: m.address.clone(),
        env: m.env.clone(),
        idle_secs: m.idle_secs,
        started_at_ms: m.started_at_ms,
        reused,
    }
}

fn remove_leftovers(f: &Files) {
    let _ = fs::remove_file(&f.sock);
    let _ = fs::remove_file(&f.meta);
}

/// 有会话进程持有锁（含正在启动的）
fn is_alive(f: &Files) -> bool {
    let Ok(lock) = File::open(&f.lock) else {
        return false;
    };
    match lock.try_lock() {
        Ok(()) => {
            let _ = lock.unlock();
            false
        }
        Err(_) => true,
    }
}

/// 没有存活会话时删掉 `.sock` / `.json` 残留（拿着锁删，免得和正在启动的会话抢）。返回是否清理了
fn clean_if_stale(f: &Files) -> bool {
    let Ok(lock) = File::open(&f.lock) else {
        // 没有锁文件 = 从没有会话进程拿过锁，剩下的都是残留
        remove_leftovers(f);
        return true;
    };
    match lock.try_lock() {
        Ok(()) => {
            remove_leftovers(f);
            let _ = lock.unlock();
            true
        }
        Err(_) => false,
    }
}

/// 发一个请求、读一行回复
fn exchange(mut s: UnixStream, req: &Value, wait: Duration) -> std::io::Result<Value> {
    s.set_read_timeout(Some(wait))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut buf = String::new();
    if BufReader::new(&s).read_line(&mut buf)? == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "会话进程没有回复就断开了",
        ));
    }
    Ok(serde_json::from_str(&buf)?)
}

fn request(sock: &Path, req: &Value, wait: Duration) -> std::io::Result<Value> {
    exchange(UnixStream::connect(sock)?, req, wait)
}

fn ping(f: &Files) -> bool {
    request(
        &f.sock,
        &json!({"v": PROTOCOL_VERSION, "op": "ping"}),
        Duration::from_secs(5),
    )
    .is_ok_and(|v| v["ok"] == true)
}

/// 经会话执行一条命令：有存活会话就返回它的结果（`session: true`）；没有就清理残留后返回 None（调用方直连）。
/// 不创建任何文件或目录
pub fn try_call(
    root: Option<&Path>,
    env: &str,
    host: &str,
    command: &str,
    req: &VncRequest,
) -> Option<Value> {
    // 目标解析不了（用法错误）就交给直连报错
    let target = protocols::vnc_target(root, env, host).ok()?;
    let dir = session_dir().ok()?;
    // 目录不存在或不安全：不经会话
    check_dir(&dir).ok()?;
    let f = files(&dir, &key_for(root, env, &target));
    if !f.sock.exists() && !f.meta.exists() {
        return None;
    }
    let s = match UnixStream::connect(&f.sock) {
        Ok(s) => s,
        Err(_) => {
            clean_if_stale(&f);
            return None;
        }
    };
    let timeout = read_meta(&f)
        .map(|m| Duration::from_millis(m.timeout_ms))
        .unwrap_or(Duration::from_secs(15));
    let started = Instant::now();
    let body = json!({
        "v": PROTOCOL_VERSION,
        "op": "run",
        "command": command,
        "host": host,
        "request": req,
    });
    match exchange(s, &body, timeout + REPLY_GRACE) {
        // 会话正好在退出：本次请求没有执行，改为直连
        Ok(v) if v[CLOSING] == true => None,
        Ok(v) => Some(v),
        Err(e) => {
            let e = anyhow::Error::new(e).context(super::VncError::new(
                VncErrorKind::Session,
                "经会话执行失败：会话进程中途退出或没有回复（codebaby vnc session status 查看；加 --no-session 直连）",
            ));
            let out = VncOutput::failed(command, host, true, started, &e);
            Some(serde_json::to_value(out).unwrap_or(Value::Null))
        }
    }
}

/// `--idle` 的人话时长 → 毫秒（缺省 10m，范围 1s–24h）
pub fn parse_idle(text: Option<&str>) -> Result<u64> {
    let Some(t) = text else {
        return Ok(IDLE_DEFAULT_MS);
    };
    let ms = crate::config::ui::parse_duration_ms(t)
        .map_err(|e| tag(VncErrorKind::Usage, format!("--idle {t}：{e}")))?;
    if !(IDLE_MIN_MS..=IDLE_MAX_MS).contains(&ms) {
        return Err(tag(
            VncErrorKind::Usage,
            format!("--idle {t}：要在 1s 到 24h 之间"),
        ));
    }
    Ok(ms)
}

/// `session start`：已有存活会话就直接返回（`reused: true`）；否则清理残留、起会话进程，等它连上并认证后返回
pub fn start(
    root: Option<&Path>,
    env: &str,
    host: &str,
    timeout: Duration,
    idle_ms: u64,
) -> VncOutput {
    let started = Instant::now();
    match start_inner(root, env, host, timeout, idle_ms) {
        Ok(info) => {
            let mut o = VncOutput::new("session-start", host);
            o.ok = true;
            o.session_info = Some(info);
            o.elapsed_ms = started.elapsed().as_millis() as u64;
            o
        }
        Err(e) => VncOutput::failed("session-start", host, false, started, &e),
    }
}

fn session_err(message: impl Into<String>) -> anyhow::Error {
    tag(VncErrorKind::Session, message)
}

fn start_inner(
    root: Option<&Path>,
    env: &str,
    host: &str,
    timeout: Duration,
    idle_ms: u64,
) -> Result<SessionInfo> {
    let target = protocols::vnc_target(root, env, host)?;
    let key = key_for(root, env, &target);
    let dir = session_dir()?;
    ensure_dir(&dir)?;
    let f = files(&dir, &key);
    // 两个 start 同时发起：后起的会话进程拿不到锁而失败，此时回头等先起的那个，按复用返回（只回头一次）
    let mut retried = false;
    loop {
        if let Some(info) = wait_existing(&f, &key, host, timeout)? {
            return Ok(info);
        }
        clean_if_stale(&f);
        match spawn(env, host, &key, timeout, idle_ms) {
            Ok(()) => break,
            Err(_) if !retried && is_alive(&f) => retried = true,
            Err(e) => return Err(e),
        }
    }
    let m = read_meta(&f).ok_or_else(|| session_err("会话进程已启动，但没写元数据文件"))?;
    Ok(info_of(&f, &key, &m, Some(false)))
}

/// 已有会话（含另一个正在启动的）：等它能应答后按复用返回；没有存活会话返回 None
fn wait_existing(
    f: &Files,
    key: &str,
    host: &str,
    timeout: Duration,
) -> Result<Option<SessionInfo>> {
    let deadline = Instant::now() + timeout + START_GRACE;
    while is_alive(f) {
        if ping(f) {
            if let Some(m) = read_meta(f) {
                return Ok(Some(info_of(f, key, &m, Some(true))));
            }
        }
        if Instant::now() >= deadline {
            return Err(session_err(format!(
                "已有会话进程在运行但没有应答：codebaby vnc session stop {host} 后再启动"
            )));
        }
        std::thread::sleep(POLL);
    }
    Ok(None)
}

/// 起会话进程（隐藏子命令 `vnc session serve`），读它 stdout 的那一行启动结果
fn spawn(env: &str, host: &str, key: &str, timeout: Duration, idle_ms: u64) -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe()
        .map_err(|e| session_err(format!("找不到 codebaby 程序本身：{e}")))?;
    // 与调用者同一个工作目录：会话进程据此找到同一个项目根
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut cmd = Command::new(exe);
    // 参数里没有任何凭据：会话进程继承本进程的环境，连接时按环境变量名读值
    cmd.args(["vnc", "session", "serve", "--key", key, "-e", env])
        .arg("--idle")
        .arg(format!("{idle_ms}ms"))
        .arg("--timeout")
        .arg(format!("{}ms", timeout.as_millis()))
        .arg("--")
        .arg(host)
        .current_dir(cwd)
        .process_group(0)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| session_err(format!("起会话进程失败：{e}")))?;
    let out = child.stdout.take().expect("stdout 是管道");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let r = BufReader::new(out).read_line(&mut line).map(|_| line);
        let _ = tx.send(r);
    });
    let wait = timeout + START_GRACE;
    let line = match rx.recv_timeout(wait) {
        Ok(Ok(line)) if !line.trim().is_empty() => line,
        Ok(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(session_err("会话进程没有报告启动结果就退出了"));
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(session_err(format!(
                "会话进程 {} 秒内没有报告启动结果，已结束它",
                wait.as_secs()
            )));
        }
    };
    let v: Value = serde_json::from_str(line.trim()).map_err(|e| {
        let _ = child.kill();
        let _ = child.wait();
        session_err(format!("会话进程的启动结果看不懂：{e}"))
    })?;
    if v["ok"] == true {
        // 不等它：会话进程常驻，本进程退出后由 init 收养
        return Ok(());
    }
    let _ = child.wait();
    let info: VncErrorInfo = serde_json::from_value(v["error"].clone())
        .map_err(|_| session_err("会话进程启动失败，但没有说明原因"))?;
    Err(tag(info.kind, info.message))
}

/// `session stop`：`host` 指定一个，`all` 停止会话目录里的全部。没有会话时成功并提示「没有运行中的会话」
pub fn stop(root: Option<&Path>, env: &str, host: Option<&str>, all: bool) -> VncOutput {
    let started = Instant::now();
    let label = host.unwrap_or_default();
    let mut o = VncOutput::new("session-stop", label);
    let r = (|| -> Result<()> {
        let dir = session_dir()?;
        let keys = match (host, all) {
            (Some(h), _) => {
                let t = protocols::vnc_target(root, env, h)?;
                vec![key_for(root, env, &t)]
            }
            (None, true) => keys_in(&dir),
            (None, false) => {
                return Err(tag(
                    VncErrorKind::Usage,
                    "写要停止的 host，或 --all 停止全部会话",
                ))
            }
        };
        let mut stopped = vec![];
        if dir.exists() {
            check_dir(&dir)?;
            for key in keys {
                if let Some(info) = stop_key(&files(&dir, &key), &key)? {
                    stopped.push(info);
                }
            }
        }
        if stopped.is_empty() {
            o.notes.push("没有运行中的会话".into());
        } else if all {
            o.sessions = stopped;
        } else {
            o.session_info = stopped.pop();
        }
        Ok(())
    })();
    match r {
        Ok(()) => {
            o.ok = true;
            o.elapsed_ms = started.elapsed().as_millis() as u64;
            o
        }
        Err(e) => VncOutput::failed("session-stop", label, false, started, &e),
    }
}

/// 会话目录里出现过的键（来自 `.sock` / `.json` / `.lock` 的文件名）
fn keys_in(dir: &Path) -> Vec<String> {
    let mut keys = BTreeSet::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some((stem, ext)) = name.rsplit_once('.') {
            if matches!(ext, "sock" | "json" | "lock") && is_key(stem) {
                keys.insert(stem.to_string());
            }
        }
    }
    keys.into_iter().collect()
}

fn kill(pid: u32, sig: libc::c_int) {
    if pid > 1 {
        // SAFETY: 只是给一个进程发信号
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

fn wait_released(f: &Files, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while is_alive(f) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// 停一个会话：请它自己退出；没应答就 SIGTERM，还不退就 SIGKILL。返回停掉的会话（没有存活会话为 None）
fn stop_key(f: &Files, key: &str) -> Result<Option<SessionInfo>> {
    if !is_alive(f) {
        clean_if_stale(f);
        return Ok(None);
    }
    // 会话还在启动（持锁、还没写元数据）：等它写出元数据（拿到 pid）或启动失败放锁
    let startup = Instant::now() + STOP_STARTUP_WAIT;
    let mut meta = read_meta(f);
    while meta.is_none() {
        if !is_alive(f) {
            clean_if_stale(f);
            return Ok(None);
        }
        if Instant::now() >= startup {
            return Err(session_err(
                "会话正在启动，还没有就绪：稍后再 codebaby vnc session stop",
            ));
        }
        std::thread::sleep(POLL);
        meta = read_meta(f);
    }
    let asked = request(
        &f.sock,
        &json!({"v": PROTOCOL_VERSION, "op": "stop"}),
        Duration::from_secs(10),
    )
    .is_ok();
    let pid = meta.as_ref().map(|m| m.pid).unwrap_or(0);
    if !asked {
        kill(pid, libc::SIGTERM);
    }
    if !wait_released(f, Duration::from_secs(5)) {
        kill(pid, libc::SIGKILL);
        if !wait_released(f, Duration::from_secs(2)) {
            return Err(session_err(format!(
                "会话进程{}没有退出",
                if pid > 0 {
                    format!(" {pid} ")
                } else {
                    String::new()
                }
            )));
        }
    }
    clean_if_stale(f);
    Ok(meta.map(|m| info_of(f, key, &m, None)))
}

/// `session status`：列出存活会话（`host` 只看这一个），顺带清理残留
pub fn status(root: Option<&Path>, env: &str, host: Option<&str>) -> VncOutput {
    let started = Instant::now();
    let label = host.unwrap_or_default();
    let mut o = VncOutput::new("session-status", label);
    let r = (|| -> Result<()> {
        let only = match host {
            Some(h) => Some(key_for(root, env, &protocols::vnc_target(root, env, h)?)),
            None => None,
        };
        let dir = session_dir()?;
        if dir.exists() {
            check_dir(&dir)?;
            for key in keys_in(&dir) {
                if only.as_ref().is_some_and(|k| *k != key) {
                    continue;
                }
                let f = files(&dir, &key);
                if !is_alive(&f) {
                    clean_if_stale(&f);
                    continue;
                }
                if let Some(m) = read_meta(&f) {
                    o.sessions.push(info_of(&f, &key, &m, None));
                }
            }
        }
        if o.sessions.is_empty() {
            o.notes.push("没有运行中的会话".into());
        }
        Ok(())
    })();
    match r {
        Ok(()) => {
            o.ok = true;
            o.elapsed_ms = started.elapsed().as_millis() as u64;
            o
        }
        Err(e) => VncOutput::failed("session-status", label, false, started, &e),
    }
}

/// 会话进程起来后手里的东西
struct Serving {
    listener: UnixListener,
    remote: crate::engine::rkvm::Remote,
    files: Files,
    _lock: File,
}

/// 会话进程本身（隐藏子命令 `vnc session serve`）：拿锁、连远端并认证、bind、写元数据，
/// 往 stdout 报一行启动结果后关闭 stdout，然后单线程服务请求直到空闲超时或收到 stop。返回进程退出码
pub fn serve(
    root: Option<&Path>,
    env: &str,
    host: &str,
    key: &str,
    timeout: Duration,
    idle_ms: u64,
) -> u8 {
    let mut s = match setup(root, env, host, key, timeout, idle_ms) {
        Ok(s) => s,
        Err(e) => {
            let kind = super::classify(&e);
            let line = json!({
                "ok": false,
                "error": {"kind": kind, "code": kind.exit_code(), "message": format!("{e:#}")},
            });
            report(&line);
            return kind.exit_code();
        }
    };
    report(&json!({"ok": true, "pid": std::process::id()}));
    detach_stdout();
    serve_loop(&mut s, root, Duration::from_millis(idle_ms));
    // 先删 socket（之后的调用连不上、直接直连），再把已经排进 backlog 的连接逐个回「正在退出」，
    // 客户端据此改为直连（这些请求还没执行，安全）
    let _ = fs::remove_file(&s.files.sock);
    drain_closing(&s.listener);
    remove_leftovers(&s.files);
    0
}

/// 「会话正在退出」的回复：客户端看到它就改为直连
const CLOSING: &str = "closing";

fn drain_closing(listener: &UnixListener) {
    while let Ok((stream, _)) = listener.accept() {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
        let mut w = &stream;
        let _ = writeln!(w, "{}", json!({"ok": false, CLOSING: true}));
    }
}

fn report(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

/// 关闭 stdout（换成 /dev/null）：`start` 读到这一行后就不再等
fn detach_stdout() {
    use std::os::fd::AsRawFd;
    let _ = std::io::stdout().flush();
    if let Ok(null) = OpenOptions::new().write(true).open("/dev/null") {
        // SAFETY: 把 fd 1 换成 /dev/null，null 在调用期间有效
        unsafe {
            libc::dup2(null.as_raw_fd(), 1);
        }
    }
}

fn setup(
    root: Option<&Path>,
    env: &str,
    host: &str,
    key: &str,
    timeout: Duration,
    idle_ms: u64,
) -> Result<Serving> {
    if !is_key(key) {
        return Err(session_err(format!("会话键不对：{key}")));
    }
    let dir = session_dir()?;
    ensure_dir(&dir)?;
    let f = files(&dir, key);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&f.lock)
        .map_err(|e| session_err(format!("建锁文件 {} 失败：{e}", f.lock.display())))?;
    // 客户端查残留时会短暂拿锁，等一会儿
    let deadline = Instant::now() + LOCK_WAIT;
    while lock.try_lock().is_err() {
        if Instant::now() >= deadline {
            return Err(session_err(format!(
                "{host} 已有会话在运行（codebaby vnc session status）"
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // 拿到锁 = 没有别的会话，剩下的是残留
    remove_leftovers(&f);
    let fail = |e: anyhow::Error| {
        // 起不来：删 sock / json；锁文件保留（与正常退出一致）——删掉它，并发的启动者可能锁在旧 inode 上，
        // 第三个启动者又锁在新文件上，就会有两个会话
        remove_leftovers(&f);
        e
    };
    let target = protocols::vnc_target(root, env, host).map_err(fail)?;
    let remote = protocols::vnc_remote(root, env, host, timeout).map_err(fail)?;
    // socket 一创建就是 0600（目录本来就是 0700）
    // SAFETY: umask 只改本进程的文件创建掩码
    let old = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(&f.sock);
    unsafe {
        libc::umask(old);
    }
    let listener = bound
        .with_context(|| format!("监听会话 socket {} 失败", f.sock.display()))
        .map_err(|e| fail(tag_session(e)))?;
    let _ = fs::set_permissions(&f.sock, fs::Permissions::from_mode(0o600));
    let meta = Meta {
        pid: std::process::id(),
        host: host.into(),
        address: target.address.clone(),
        env: env.into(),
        root: root
            .map(|r| r.display().to_string())
            .unwrap_or_else(|| "-".into()),
        idle_secs: idle_ms / 1000,
        timeout_ms: timeout.as_millis() as u64,
        started_at_ms: crate::history::now_ms(),
        version: PROTOCOL_VERSION,
    };
    let written = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&f.meta)
        .and_then(|mut w| {
            w.write_all(serde_json::to_string_pretty(&meta)?.as_bytes())?;
            w.set_permissions(fs::Permissions::from_mode(0o600))
        });
    if let Err(e) = written {
        return Err(fail(session_err(format!(
            "写会话元数据 {} 失败：{e}",
            f.meta.display()
        ))));
    }
    listener
        .set_nonblocking(true)
        .map_err(|e| fail(session_err(format!("会话 socket 设置失败：{e}"))))?;
    Ok(Serving {
        listener,
        remote,
        files: f,
        _lock: lock,
    })
}

fn tag_session(e: anyhow::Error) -> anyhow::Error {
    e.context(super::VncError::new(VncErrorKind::Session, "会话起不来"))
}

fn serve_loop(s: &mut Serving, root: Option<&Path>, idle: Duration) {
    let mut last = Instant::now();
    loop {
        match s.listener.accept() {
            Ok((stream, _)) => {
                let stop = handle(stream, &mut s.remote, root);
                last = Instant::now();
                if stop {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if last.elapsed() >= idle {
                    break;
                }
                std::thread::sleep(POLL);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

#[derive(Deserialize)]
struct Request {
    v: u64,
    op: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    request: Option<VncRequest>,
}

/// 处理一个连接上的一个请求。返回是否要退出
fn handle(
    stream: UnixStream,
    remote: &mut crate::engine::rkvm::Remote,
    root: Option<&Path>,
) -> bool {
    // macOS 上 accept 出来的连接会继承监听端的非阻塞
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(REQUEST_READ));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
        return false;
    }
    let pid = std::process::id();
    let bad = |message: String| {
        let k = VncErrorKind::Session;
        json!({"ok": false, "error": {"kind": k, "code": k.exit_code(), "message": message}})
    };
    let (reply, stop) = match serde_json::from_str::<Request>(&line) {
        Err(e) => (bad(format!("会话请求看不懂：{e}")), false),
        Ok(r) if r.v != PROTOCOL_VERSION => (
            bad(format!(
                "会话协议版本不一致（会话 v{PROTOCOL_VERSION}，请求 v{}）：先 codebaby vnc session stop 再启动",
                r.v
            )),
            false,
        ),
        Ok(r) => match r.op.as_str() {
            "ping" => (json!({"ok": true, "pid": pid}), false),
            "stop" => (json!({"ok": true, "pid": pid}), true),
            "run" => match &r.request {
                Some(req) => {
                    let mut o = run_on(remote, root, &r.command, &r.host, req);
                    o.session = true;
                    (serde_json::to_value(o).unwrap_or(Value::Null), false)
                }
                None => (bad("会话请求缺 request".into()), false),
            },
            other => (bad(format!("不认识的会话请求：{other}")), false),
        },
    };
    let mut w = &stream;
    let _ = writeln!(w, "{reply}");
    let _ = w.flush();
    stop
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(address: &str, user: Option<&str>, pass: Option<&str>) -> Target {
        Target {
            name: address.into(),
            address: address.into(),
            username_env: user.map(Into::into),
            password_env: pass.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn fnv1a64_known_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn key_for_is_stable_and_normalized() {
        let t = target(
            "127.0.0.1:5901",
            Some("CODEBABY_VNC_USER"),
            Some("CODEBABY_VNC_PASSWORD"),
        );
        let k = key_for(None, "dev", &t);
        // 固定输入的精确值：换 Rust 版本、换机器都不能变
        assert_eq!(k, "1d2b6ac0d17b89db");
        assert!(is_key(&k));
        // 地址写法不同、规范化后相同 → 同一个键
        let a = key_for(None, "dev", &target("127.0.0.1", None, None));
        let b = key_for(None, "dev", &target("127.0.0.1:5900", None, None));
        let c = key_for(None, "dev", &target("vnc://127.0.0.1:5900", None, None));
        assert_eq!(a, b);
        assert_eq!(b, c);
        // 环境、密码变量名、项目根不同 → 不同的键
        assert_ne!(a, key_for(None, "test", &target("127.0.0.1", None, None)));
        assert_ne!(
            a,
            key_for(None, "dev", &target("127.0.0.1", None, Some("OTHER_PW")))
        );
        let dir = tempfile::TempDir::new().unwrap();
        assert_ne!(
            a,
            key_for(Some(dir.path()), "dev", &target("127.0.0.1", None, None))
        );
    }

    #[test]
    fn long_home_falls_back_to_tmp() {
        let short = session_dir_from(Some(Path::new("/h/.codebaby")), 501).unwrap();
        assert_eq!(short, PathBuf::from("/h/.codebaby/run/vnc"));
        let long = format!("/{}", "x".repeat(120));
        let d = session_dir_from(Some(Path::new(&long)), 501).unwrap();
        assert_eq!(d, PathBuf::from("/tmp/codebaby-501/vnc"));
        assert_eq!(
            session_dir_from(None, 501).unwrap(),
            PathBuf::from("/tmp/codebaby-501/vnc")
        );
        // 刚好够不够：socket 路径 < 100 字节
        assert!(d.join(LONGEST_NAME).as_os_str().len() < SOCKET_PATH_LIMIT);
    }

    #[test]
    fn dir_permissions_are_checked() {
        let base = tempfile::TempDir::new().unwrap();
        let d = base.path().join("run").join("vnc");
        ensure_dir(&d).unwrap();
        let mode = fs::metadata(&d).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        let e = check_dir(&d).unwrap_err();
        assert_eq!(super::super::classify(&e), VncErrorKind::Session);
        assert!(format!("{e}").contains("755"), "{e}");
        // 不自动改回去
        assert!(ensure_dir(&d).is_err());
        assert_eq!(fs::metadata(&d).unwrap().mode() & 0o777, 0o755);
        // 符号链接不算
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&d, &link).unwrap();
        assert!(check_dir(&link).is_err());
        assert!(check_dir(&d).is_ok());
    }

    #[test]
    fn idle_range() {
        assert_eq!(parse_idle(None).unwrap(), 600_000);
        assert_eq!(parse_idle(Some("1s")).unwrap(), 1_000);
        assert_eq!(parse_idle(Some("24h")).unwrap(), 86_400_000);
        for bad in ["500ms", "25h", "abc", "forever"] {
            let e = parse_idle(Some(bad)).unwrap_err();
            assert_eq!(super::super::classify(&e), VncErrorKind::Usage, "{bad}");
        }
    }

    #[test]
    fn queued_calls_at_exit_get_closing() {
        let base = tempfile::TempDir::new().unwrap();
        let sock = base.path().join("s.sock");
        let l = UnixListener::bind(&sock).unwrap();
        l.set_nonblocking(true).unwrap();
        // 已经排进 backlog、还没被 accept 的调用
        let c = UnixStream::connect(&sock).unwrap();
        let t = std::thread::spawn(move || {
            exchange(c, &json!({"v": 1, "op": "ping"}), Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(100));
        drain_closing(&l);
        let v = t.join().unwrap().unwrap();
        assert_eq!(v[CLOSING], true, "{v}");
    }

    #[test]
    fn stale_files_without_lock_holder_are_cleaned() {
        let base = tempfile::TempDir::new().unwrap();
        let f = files(base.path(), "0123456789abcdef");
        fs::write(&f.sock, "").unwrap();
        fs::write(&f.meta, "{}").unwrap();
        fs::write(&f.lock, "").unwrap();
        // 有人持有锁：不是残留
        let held = File::open(&f.lock).unwrap();
        held.lock().unwrap();
        assert!(is_alive(&f));
        assert!(!clean_if_stale(&f));
        assert!(f.sock.exists() && f.meta.exists());
        drop(held);
        assert!(!is_alive(&f));
        assert!(clean_if_stale(&f));
        assert!(!f.sock.exists() && !f.meta.exists());
    }
}
