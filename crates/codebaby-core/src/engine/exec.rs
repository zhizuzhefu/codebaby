//! exec 用例的执行引擎：用 shell 执行一整行命令，收集退出码、标准输出、标准错误。
//!
//! - 类 Unix：`/bin/sh -c <run>`，在新进程组里运行；超时 / 取消 / 后台孙进程拖住管道时结束整个进程组。
//! - Windows：`cmd /C <run>`，只结束 cmd 本身（没有 CI，只保证编译）。
//! - stdout / stderr 各一个读线程，每路最多保留 [`EXEC_OUTPUT_LIMIT`] 字节，超出的继续读掉丢弃，
//!   子进程不会因为管道写满而卡住。

use crate::runner::CancelToken;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 缺省超时（毫秒）
pub const EXEC_DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// 每路输出在内存里最多保留的字节数
pub const EXEC_OUTPUT_LIMIT: usize = 1_048_576;
/// 命令自己退出后，等读线程读到 EOF 的宽限（毫秒）；超过说明后台孙进程还拿着管道
pub const EXEC_DRAIN_GRACE_MS: u64 = 500;

/// 轮询子进程状态的间隔
const POLL: Duration = Duration::from_millis(5);

/// 一次要执行的命令（变量已替换）
#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub run: String,
    /// 工作目录（绝对路径，已确认存在）
    pub cwd: PathBuf,
    /// 追加 / 覆盖的环境变量（继承本进程的环境）
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
    pub cancel: Option<CancelToken>,
}

/// 执行结果
#[derive(Debug, Clone, Default)]
pub struct ExecOutput {
    /// 退出码；被信号结束时为 128 + 信号号
    pub exit: Option<i32>,
    /// 保留下来的标准输出（最多 EXEC_OUTPUT_LIMIT 字节）
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// 实际收到的总字节数
    pub stdout_total: u64,
    pub stderr_total: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// 超时被结束
    pub timed_out: bool,
    /// 被取消
    pub cancelled: bool,
    pub duration_ms: u64,
}

/// 一路输出的收集状态
#[derive(Default)]
struct Captured {
    data: Vec<u8>,
    total: u64,
    truncated: bool,
    done: bool,
}

#[derive(Default)]
struct Streams {
    out: Captured,
    err: Captured,
}

type Shared = Arc<(Mutex<Streams>, Condvar)>;

#[derive(Clone, Copy)]
enum Which {
    Out,
    Err,
}

fn slot(s: &mut Streams, which: Which) -> &mut Captured {
    match which {
        Which::Out => &mut s.out,
        Which::Err => &mut s.err,
    }
}

/// 读线程：读到 EOF 为止；超出上限的部分只计数不保留
fn spawn_reader<R: Read + Send + 'static>(mut r: R, shared: Shared, which: Which) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let (lock, _) = &*shared;
                    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let c = slot(&mut s, which);
                    c.total += n as u64;
                    let take = n.min(EXEC_OUTPUT_LIMIT - c.data.len());
                    c.data.extend_from_slice(&buf[..take]);
                    if take < n {
                        c.truncated = true;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let (lock, cvar) = &*shared;
        slot(&mut lock.lock().unwrap_or_else(|e| e.into_inner()), which).done = true;
        cvar.notify_all();
    });
}

/// 等两路都读到 EOF，最多等到 deadline；返回是否都读完了
fn wait_drained(shared: &Shared, deadline: Instant) -> bool {
    let (lock, cvar) = &**shared;
    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if s.out.done && s.err.done {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        s = cvar
            .wait_timeout(s, deadline - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

#[cfg(unix)]
fn shell(run: &str) -> Command {
    use std::os::unix::process::CommandExt;
    let mut c = Command::new("/bin/sh");
    c.arg("-c").arg(run);
    // 新进程组：超时时连同 shell 起的孙进程一起结束
    c.process_group(0);
    c
}

#[cfg(windows)]
fn shell(run: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut c = Command::new("cmd");
    // cmd 自己解析命令行，不能按 C 运行库规则再加引号转义，所以原样传入
    c.arg("/C").raw_arg(run);
    c
}

/// 向整个进程组（Unix）或子进程（非 Unix）发送指定信号
pub(crate) fn signal_tree(child: &mut Child, sig: i32) {
    #[cfg(unix)]
    {
        let pgid = child.id() as libc::pid_t;
        // SAFETY: 只发信号，不涉及内存；pgid 是本函数或服务端以 process_group(0) 起的进程组
        unsafe {
            libc::kill(-pgid, sig);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = sig;
        let _ = child.kill();
    }
}

/// 结束整个进程组（Unix）/ 命令本身（Windows）
pub(crate) fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        // process_group(0) 后进程组号就是子进程 pid；run() 在发信号之后才回收子进程，
        // 所以这里的 pid 还没被回收，进程组号不会被别的进程复用
        let pgid = child.id() as libc::pid_t;
        // SAFETY: 只发信号，不涉及内存；pgid 是本函数起的进程组
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}

/// 子进程是否已退出（Unix 用 WNOWAIT 只查看不回收：在 wait 之前 pid 与进程组号都不会被复用）
#[cfg(unix)]
pub(crate) fn has_exited(child: &mut Child) -> std::io::Result<bool> {
    let pid = child.id() as libc::id_t;
    loop {
        // SAFETY: info 是零初始化的 siginfo_t，waitid 只写入它
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        // WNOHANG 且没有状态变化时 si_pid 为 0
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let got = unsafe { info.si_pid() };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let got = info.si_pid;
        return Ok(got != 0);
    }
}

#[cfg(not(unix))]
pub(crate) fn has_exited(child: &mut Child) -> std::io::Result<bool> {
    Ok(child.try_wait()?.is_some())
}

pub(crate) fn exit_code(status: &ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.code().or_else(|| status.signal().map(|s| 128 + s))
    }
    #[cfg(not(unix))]
    {
        status.code()
    }
}

/// 执行命令，直到它结束、超时或被取消
pub fn run(req: &ExecRequest) -> std::io::Result<ExecOutput> {
    let mut cmd = shell(&req.run);
    cmd.current_dir(&req.cwd)
        .envs(req.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = cmd.spawn()?;
    let shared: Shared = Arc::new((Mutex::new(Streams::default()), Condvar::new()));
    if let Some(o) = child.stdout.take() {
        spawn_reader(o, shared.clone(), Which::Out);
    } else {
        slot(&mut shared.0.lock().unwrap(), Which::Out).done = true;
    }
    if let Some(e) = child.stderr.take() {
        spawn_reader(e, shared.clone(), Which::Err);
    } else {
        slot(&mut shared.0.lock().unwrap(), Which::Err).done = true;
    }

    let deadline = started.checked_add(req.timeout);
    let (mut timed_out, mut cancelled) = (false, false);
    // 子进程退出后先不回收（僵尸进程仍占着 pid），收尾阶段对 -pgid 发信号才不会落到被复用的进程组上
    loop {
        match has_exited(&mut child) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => {
                kill_tree(&mut child);
                let _ = child.wait();
                return Err(e);
            }
        }
        if req.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            cancelled = true;
        } else if deadline.is_some_and(|d| Instant::now() >= d) {
            timed_out = true;
        }
        if cancelled || timed_out {
            kill_tree(&mut child);
            break;
        }
        std::thread::sleep(POLL);
    }

    // 命令结束后管道还没关：后台孙进程拿着它，结束整个进程组再收尾
    let grace = Duration::from_millis(EXEC_DRAIN_GRACE_MS);
    if !wait_drained(&shared, Instant::now() + grace) {
        kill_tree(&mut child);
        // 逃出进程组的进程仍拿着管道时不再等，读线程随管道关闭自行退出
        wait_drained(&shared, Instant::now() + grace);
    }
    // 到这里才回收子进程
    let status = child.wait()?;
    let duration_ms = started.elapsed().as_millis() as u64;

    let (lock, _) = &*shared;
    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
    let out = std::mem::take(&mut s.out);
    let err = std::mem::take(&mut s.err);
    Ok(ExecOutput {
        exit: exit_code(&status),
        stdout: out.data,
        stderr: err.data,
        stdout_total: out.total,
        stderr_total: err.total,
        stdout_truncated: out.truncated,
        stderr_truncated: err.truncated,
        timed_out,
        cancelled,
        duration_ms,
    })
}

/// POSIX 单引号转义：总是加引号，内部 `'` 写成 `'\''`
#[cfg(not(windows))]
fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 报告里的「等价命令」：在终端里粘贴就能得到同样的执行
/// （Unix：`cd '<cwd>' && K='v' sh -c '<run>'`；Windows：`cd /d "<cwd>" && cmd /C <run>`）
pub fn equivalent_command(run: &str, cwd: &Path, env: &[(String, String)]) -> String {
    #[cfg(windows)]
    {
        let _ = env;
        format!("cd /d \"{}\" && cmd /C {run}", cwd.display())
    }
    #[cfg(not(windows))]
    {
        let mut s = format!("cd {} && ", q(&cwd.to_string_lossy()));
        for (k, v) in env {
            s.push_str(&format!("{k}={} ", q(v)));
        }
        s.push_str(&format!("sh -c {}", q(run)));
        s
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn req(run: &str, timeout: Duration) -> ExecRequest {
        ExecRequest {
            run: run.into(),
            cwd: std::env::temp_dir(),
            env: vec![],
            timeout,
            cancel: None,
        }
    }

    #[test]
    fn captures_exit_stdout_stderr() {
        let out = run(&req(
            "echo hi; echo oops 1>&2; exit 3",
            Duration::from_secs(10),
        ))
        .unwrap();
        assert_eq!(out.exit, Some(3));
        assert_eq!(out.stdout, b"hi\n");
        assert_eq!(out.stderr, b"oops\n");
        assert_eq!((out.stdout_total, out.stderr_total), (3, 5));
        assert!(!out.timed_out && !out.cancelled);
        assert!(!out.stdout_truncated && !out.stderr_truncated);
    }

    #[test]
    fn background_child_does_not_hang() {
        let started = Instant::now();
        let out = run(&req("sleep 30 & echo hi", Duration::from_secs(10))).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(out.exit, Some(0));
        assert_eq!(out.stdout, b"hi\n");
        assert!(!out.timed_out);
    }

    #[test]
    fn output_is_capped_at_limit() {
        let out = run(&req(
            "head -c 2000000 /dev/zero | tr '\\0' a",
            Duration::from_secs(10),
        ))
        .unwrap();
        assert_eq!(out.exit, Some(0));
        assert_eq!(out.stdout.len(), EXEC_OUTPUT_LIMIT);
        assert_eq!(EXEC_OUTPUT_LIMIT, 1_048_576);
        assert_eq!(out.stdout_total, 2_000_000);
        assert!(out.stdout_truncated);
        assert!(out.stdout.iter().all(|b| *b == b'a'));
    }

    #[test]
    fn timeout_kills_whole_group() {
        let dir = tempfile::TempDir::new().unwrap();
        let marker = dir.path().join("m");
        let started = Instant::now();
        let out = run(&ExecRequest {
            run: format!("(sleep 1; touch '{}') & sleep 30", marker.display()),
            ..req("", Duration::from_millis(200))
        })
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(out.timed_out);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!marker.exists(), "孙进程没有被结束");

        // 对照：同一形状的命令不超时，孙进程确实会创建 marker（证明上面的 touch 写法有效）
        let out = run(&ExecRequest {
            run: format!("(sleep 0.2; touch '{}') & sleep 1", marker.display()),
            ..req("", Duration::from_secs(5))
        })
        .unwrap();
        assert!(!out.timed_out);
        assert_eq!(out.exit, Some(0));
        assert!(marker.exists(), "对照：不超时时 marker 应被创建");
    }

    /// 后台进程拿着管道、命令先退出：收尾时结束进程组，退出码取命令自己的
    #[test]
    fn drain_kill_keeps_command_exit_code() {
        let out = run(&req("sleep 30 & exit 4", Duration::from_secs(10))).unwrap();
        assert_eq!(out.exit, Some(4));
        assert!(!out.timed_out && !out.cancelled);
    }

    #[test]
    fn cancel_kills_group() {
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            c2.cancel();
        });
        let started = Instant::now();
        let out = run(&ExecRequest {
            cancel: Some(cancel),
            ..req("sleep 30", Duration::from_secs(30))
        })
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(out.cancelled && !out.timed_out);
    }

    #[test]
    fn signal_exit_is_128_plus_signal() {
        let out = run(&req("kill -TERM $$", Duration::from_secs(10))).unwrap();
        assert_eq!(out.exit, Some(128 + libc::SIGTERM));
    }

    #[test]
    fn cwd_and_env_are_applied() {
        let dir = tempfile::TempDir::new().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let out = run(&ExecRequest {
            run: "pwd -P; echo \"$CB_X\"".into(),
            cwd: cwd.clone(),
            env: vec![("CB_X".into(), "v 1".into())],
            timeout: Duration::from_secs(10),
            cancel: None,
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("{}\nv 1\n", cwd.display())
        );
    }

    #[test]
    fn spawn_failure_is_io_error() {
        let r = run(&ExecRequest {
            cwd: PathBuf::from("/definitely/not/here"),
            ..req("echo hi", Duration::from_secs(10))
        });
        assert!(r.is_err());
    }

    #[test]
    fn equivalent_command_quotes() {
        assert_eq!(
            equivalent_command(
                "echo 'a b'",
                Path::new("/tmp/x y"),
                &[("A".into(), "it's".into()), ("B".into(), "plain".into())]
            ),
            "cd '/tmp/x y' && A='it'\\''s' B='plain' sh -c 'echo '\\''a b'\\'''"
        );
        assert_eq!(
            equivalent_command("touch '/t/m'", Path::new("/p"), &[]),
            "cd '/p' && sh -c 'touch '\\''/t/m'\\'''"
        );
    }
}
