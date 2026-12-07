//! 终端中断（Ctrl-C / SIGTERM / SIGHUP）转成运行取消。
//!
//! exec 用例的命令跑在自己的进程组里，收不到终端发给前台进程组的 SIGINT；
//! 所以由 codebaby 接住信号、触发 [`CancelToken`]，再由引擎结束整个进程组。
//! 第一次信号：取消（正在跑的命令被结束，之后的用例不再执行），`on_first` 在后台线程里被调用一次；
//! 第二次信号：立即以 130 退出。

use crate::runner::CancelToken;

/// 中断后进程的退出码（shell 惯例 128 + SIGINT）
pub const INTERRUPTED_EXIT_CODE: u8 = 130;

#[cfg(unix)]
mod imp {
    use super::*;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::OnceLock;

    static TOKEN: OnceLock<CancelToken> = OnceLock::new();
    /// 自管道写端：信号处理里只做原子写和 write(2)，都是异步信号安全的
    static PIPE_W: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn on_signal(_sig: libc::c_int) {
        let Some(token) = TOKEN.get() else { return };
        if token.is_cancelled() {
            // SAFETY: _exit 是异步信号安全的
            unsafe { libc::_exit(INTERRUPTED_EXIT_CODE as libc::c_int) };
        }
        token.cancel();
        let fd = PIPE_W.load(Ordering::SeqCst);
        if fd >= 0 {
            let b = 1u8;
            // SAFETY: write 是异步信号安全的；写失败无所谓
            unsafe { libc::write(fd, &b as *const u8 as *const libc::c_void, 1) };
        }
    }

    pub fn install(on_first: Box<dyn Fn() + Send + 'static>) -> Option<CancelToken> {
        if let Some(t) = TOKEN.get() {
            return Some(t.clone());
        }
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds 是两个 c_int 的数组
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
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
                    on_first();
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

    pub fn fired() -> bool {
        TOKEN.get().is_some_and(|t| t.is_cancelled())
    }
}

/// 安装中断处理（进程内只装一次，之后返回同一个令牌）。非 Unix 平台返回 None：
/// Windows 上 cmd 与 codebaby 在同一个控制台，Ctrl-C 会直接送到命令
pub fn install(on_first: impl Fn() + Send + 'static) -> Option<CancelToken> {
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

/// 收到过中断信号
pub fn fired() -> bool {
    #[cfg(unix)]
    {
        imp::fired()
    }
    #[cfg(not(unix))]
    {
        false
    }
}
