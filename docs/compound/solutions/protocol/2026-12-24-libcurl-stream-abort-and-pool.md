---
title: libcurl（curl 0.4.50）流式主动中止须靠回调返回值，且被中止句柄不可放回连接池
date: 2026-12-24
tags: [curl, libcurl, http, stream, abort, connection-pool]
files: ["crates/codebaby-core/src/engine/curl.rs", "crates/codebaby-core/src/engine/stream.rs"]
applies_when: ["在 libcurl 传输回调中实现流式提前终止、空闲超时或取消令牌", "维护线程局部复用的 libcurl Easy 句柄池"]
rules: []
---

## 原以为 → 实际

- 原以为 `curl` crate 的 `write_function` 可以通过返回 `Err(WriteError::Abort)` 主动中止传输。实际 `curl 0.4.50` 的 `WriteError` 只有 `Pause` 一个变体，没有 `Abort`。
- 原以为触发提前停流后，只要 `easy.reset()` 就能把句柄放回线程局部 `EASY` 缓存复用。实际被回调主动中止或出错的句柄连接状态不可靠，复用会污染后续请求，必须直接丢弃。

## 做法

- **回调主动中止**：
  - 在 `write_function` 命中停止条件（如 `until`、`maxEvents`、`CancelToken`）时，记录 `stop_reason` 与 `aborted_by_callback = true` 并返回 `Ok(0)`，让 libcurl 以写回调错误立即中断当前传输。
  - 需要响应无数据时的取消或空闲超时（`idleTimeoutMs`）时，先开启 `easy.progress(true)`，并在 `progress_function` 中返回 `false` 触发中止。
- **句柄池隔离**：`perform_with` 返回 `(Result<Response, PerformErr>, bool)` 表示句柄是否可复用；仅在正常完成且 `!aborted_by_callback` 时返回 `true`，`perform_once` 才将其放回线程局部 `EASY` 缓存，其余路径一律丢弃重建。

## 证据

`.dev-ce-sdd/http-stream-debug/SPEC.md`、`.dev-ce-sdd/http-stream-debug/task-1-report.md`；`Cargo.lock`（`curl 0.4.50`）；`crates/codebaby-core/src/engine/curl.rs`（`EASY`、`perform_once`、`perform_with` 中的 `write_function`、`progress_function` 及 `reusable` 返回值）；提交 `c7db7c2`。
