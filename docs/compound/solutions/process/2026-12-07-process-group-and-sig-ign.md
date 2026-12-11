---
title: Unix 子进程设独立进程组时父进程必须转发中断且保留 SIG_IGN
date: 2026-12-07
tags: [process, signal, process-group, sig-ign, exec]
files: ["crates/codebaby-core/src/engine/exec.rs", "crates/codebaby-core/src/interrupt.rs", "crates/codebaby-cli/src/main.rs", "crates/codebaby-core/src/remote/server.rs"]
applies_when: ["Unix 子进程使用 process_group(0) 隔离", "在 CLI 或核心层安装 SIGINT/SIGTERM/SIGHUP 信号处理器", "超时或取消后清理子进程组", "SIGTERM 宽限期后回收独立进程组子进程"]
rules: [R-9076]
---

## 原以为 → 实际

- 原以为在 Unix 上对子进程设置 `process_group(0)` 就能通过 `kill(-pgid, SIGKILL)` 隔离清理孙进程。实际 `process_group(0)` 会让子进程脱离终端的前台进程组，终端按下 Ctrl-C 时 `SIGINT` 只发给前台进程组，`codebaby` 自身被默认处理杀掉后，子进程和孙进程收不到信号也失去了超时监控，变成孤儿继续执行完副作用（例如 `sleep` 后的写操作）。
- 原以为父进程直接用 `sigaction` 接管 `SIGINT`、`SIGTERM`、`SIGHUP` 就能解决 Ctrl-C 取消。实际这会覆盖从父 shell 继承的 `SIG_IGN`：例如 `nohup codebaby run` 依赖 `SIGHUP` 为 `SIG_IGN`，非交互脚本里 `codebaby run &` 会将 `SIGINT` 设为 `SIG_IGN`。盲目安装处理器会把本该忽略的信号当作中断取消任务。

## 做法

- **CLI 接管并转发取消**：在启动会运行独立进程组子进程的 CLI 入口（`run`、`workflow`、`verify`、`send`）安装中断处理器，触发共享 `CancelToken`，由执行引擎结束整个进程组；按 `128 + 信号号` 返回退出码，第二次收到信号直接 `_exit(128 + sig)`。
- **保留 `SIG_IGN` 与信号安全**：安装每个信号前先调用 `libc::sigaction(sig, null, &mut old)`，若 `old.sa_sigaction == libc::SIG_IGN` 则跳过不装。处理函数内只做原子写与 `write(2)` 写自管道 1 字节；自管道两端必须设 `FD_CLOEXEC`，防止内部 fd 泄露进子进程。
- **先杀进程组再回收**：Unix 上对已回收 pid 发 `kill(-pgid, SIGKILL)` 存在组号被复用的理论风险。收尾阶段先用 `waitid(P_PID, pid, WEXITED|WNOHANG|WNOWAIT)` 只探查退出状态、不回收僵尸，等所有 `kill(-pgid, SIGKILL)` 完成之后再 `child.wait()`。

## 证据

`.dev-ce-sdd/exec-vnc-cli/task-3-review.md`、`.dev-ce-sdd/exec-vnc-cli/task-3-report.md`；`crates/codebaby-core/src/engine/exec.rs`（`shell`、`kill_tree`、`has_exited`）与 `crates/codebaby-core/src/interrupt.rs`（`ignored`、`install`、`on_signal`）。

## 补充：SIGTERM 宽限期内直接子进程退出后仍须强杀进程组（2026-12-11）

- **原以为 → 实际**：原以为在 `SIGTERM` 宽限循环里检测到直接子进程退出即可直接 `return` 跳过 `kill_tree`。实际直接子进程退出时，同进程组中忽略 `SIGTERM` 的孙进程仍在运行；若随后 `child.wait()` 回收了直接子进程 PID，不仅漏杀孙进程，也失去利用原 `pgid` 清理整组的安全窗口。
- **做法**：在宽限等待循环里检测到 `has_exited(child)` 为 `true` 时只 `break` 跳出等待、不得提前 `return`，在 `child.wait()` 回收 PID 前始终无条件调用 `kill_tree(child)` 对整组发 `SIGKILL` 兜底。
- **证据**：`.dev-ce-sdd/remote-runner/task-3-report.md`、`crates/codebaby-core/src/remote/server.rs`（`terminate_worker_group` 与单测 `cancel_kills_sigterm_ignoring_grandchild_even_when_direct_worker_exits_early`）、提交 `b501488`。
