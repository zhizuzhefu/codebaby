//! 终端中断（Ctrl-C / SIGTERM / SIGHUP）转成运行取消。
//!
//! exec 用例的命令跑在自己的进程组里，收不到终端发给前台进程组的 SIGINT；
//! 所以由 codebaby 接住信号、触发 [`CancelToken`]，再由引擎结束整个进程组。
//! - 第一次信号：取消（正在跑的命令被结束，之后的用例不再执行），`on_first(退出码)` 在后台线程里被调用一次；
//! - 第二次信号：删掉来不及打码的原始录像、通知正在录屏的 ffmpeg 收尾，然后立即退出。
//!
//! 退出码按 shell 惯例为 128 + 信号号（SIGINT 130、SIGTERM 143、SIGHUP 129）。
//! 启动时已被忽略的信号（`nohup` 忽略 SIGHUP、脚本里 `cmd &` 忽略 SIGINT）保持忽略，不接管。

use crate::runner::CancelToken;

#[cfg(unix)]
mod imp {
    use super::*;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::OnceLock;

    static TOKEN: OnceLock<CancelToken> = OnceLock::new();
    /// 自管道写端：信号处理里只做原子操作和 write(2)，都是异步信号安全的
    static PIPE_W: AtomicI32 = AtomicI32::new(-1);
    /// 第一次收到的信号号（0 = 没收到）
    static FIRED: AtomicI32 = AtomicI32::new(0);

    extern "C" fn on_signal(sig: libc::c_int) {
        let Some(token) = TOKEN.get() else { return };
        if FIRED
            .compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // 来不及打码的原始录像不能留下（只做原子读与 unlink，异步信号安全）
            crate::video::session::unlink_unmasked_if_pending();
            // 正在录屏的 ffmpeg 可能收不到这次信号（信号只发给了 codebaby）：通知它收尾，不留孤儿（kill(2) 异步信号安全）
            crate::video::ffmpeg::interrupt_recording();
            // SAFETY: _exit 是异步信号安全的
            unsafe { libc::_exit(128 + sig) };
        }
        token.cancel();
        let fd = PIPE_W.load(Ordering::SeqCst);
        if fd >= 0 {
            let b = 1u8;
            // SAFETY: write 是异步信号安全的；写失败无所谓
            unsafe { libc::write(fd, &b as *const u8 as *const libc::c_void, 1) };
        }
    }

    /// 信号当前是否被忽略（SIG_IGN）
    fn ignored(sig: libc::c_int) -> bool {
        // SAFETY: 只查询，不修改处理方式
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(sig, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
        }
    }

    pub fn install(on_first: Box<dyn Fn(u8) + Send + 'static>) -> Option<CancelToken> {
        if let Some(t) = TOKEN.get() {
            return Some(t.clone());
        }
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds 是两个 c_int 的数组
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        // 两端都设 CLOEXEC：不能泄进 exec 用例起的子进程
        for fd in fds {
            // SAFETY: fd 是刚创建的管道端
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let token = TOKEN.get_or_init(CancelToken::new).clone();
        PIPE_W.store(fds[1], Ordering::SeqCst);
        let read_fd = fds[0];
        std::thread::spawn(move || {
            let mut b = 0u8;
            loop {
                // SAFETY: 读一个字节到栈上的 b
                let n = unsafe { libc::read(read_fd, &mut b as *mut u8 as *mut libc::c_void, 1) };
                if n == 1 {
                    on_first(exit_code().unwrap_or(130));
                    return;
                }
                if n < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                }
                return;
            }
        });
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if ignored(sig) {
                continue;
            }
            // SAFETY: 安装只做异步信号安全操作的处理函数
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
                sa.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
        }
        Some(token)
    }

    pub fn exit_code() -> Option<u8> {
        match FIRED.load(Ordering::SeqCst) {
            0 => None,
            sig => Some((128 + sig) as u8),
        }
    }
}

/// 安装中断处理（进程内只装一次，之后返回同一个令牌）。`on_first` 收到退出码（128 + 信号号）。
/// 非 Unix 平台返回 None：Windows 上 cmd 与 codebaby 在同一个控制台，Ctrl-C 会直接送到命令
pub fn install(on_first: impl Fn(u8) + Send + 'static) -> Option<CancelToken> {
    #[cfg(unix)]
    {
        imp::install(Box::new(on_first))
    }
    #[cfg(not(unix))]
    {
        let _ = on_first;
        None
    }
}

/// 被信号中断时的退出码（128 + 信号号）；没收到信号为 None
pub fn exit_code() -> Option<u8> {
    #[cfg(unix)]
    {
        imp::exit_code()
    }
    #[cfg(not(unix))]
    {
        None
    }
}
