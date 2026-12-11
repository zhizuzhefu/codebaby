---
title: 整段文本中的 URL 凭据须按 UTF-8 字符边界分段抽取后再调 proxy::redact
date: 2026-12-11
tags: [redaction, proxy, url, utf8, remote]
files: ["crates/codebaby-core/src/engine/proxy.rs", "crates/codebaby-core/src/remote/client.rs"]
applies_when: ["脱敏包含 URL 的错误消息、命令文本或日志", "在 Rust 中按分隔符定位并切片含中文标点等非 ASCII 字符的文本"]
rules: [R-9112, R-214a]
---

## 原以为 → 实际

- 原以为 `engine::proxy::redact` 可以直接用来脱敏整段错误消息或日志文本。实际 `proxy::redact` 假设整串是单个 URL（内部用 `split_once("://")` 取首个协议分隔符、再用 `rsplit_once('@')` 取最后一个 `@`）；直接传入含正文或多个地址的字符串，会把第一个 `://` 到最后一个 `@` 之间的正常信息一并吞掉，或多段 URL 漏脱敏。
- 原以为找到 `://` 后向前按字节偏移回退即可切出 URL 起点。实际当 `http://user:pass@host` 紧邻中文标点（如全角冒号 `：`）时，按字节下标或 `+ 1` 回退会落在多字节 UTF-8 字符内部，触发切片边界 panic。

## 做法

- **分段抽取后再调单 URL 脱敏**：先在文本中逐个定位 `://` 片段并截取单个 URL，再对片段调用 `proxy::redact`（`crates/codebaby-core/src/remote/client.rs` 的 `redact_embedded_urls`）。
- **按字符边界计算切片下标**：向前回退定位 scheme 起点时使用 `prefix.char_indices().rfind(...)` 配合 `i + c.len_utf8()`，向后定位 URL 终点时用 `char` 谓词（包含空白及常见中英文闭合标点），确保切片下标始终落在 UTF-8 字符边界。
- **测试夹具覆盖非 ASCII 邻接**：按 `R-214a` 构造「中文标点紧邻带账号密码 URL」的错误文本夹具，同时断言 `***` 出现、账号密码原文消失且不 panic。

## 证据

`.dev-ce-sdd/remote-runner/task-4-report.md`、`crates/codebaby-core/src/engine/proxy.rs`（`redact`）、`crates/codebaby-core/src/remote/client.rs`（`redact_embedded_urls` 与单测 `redacts_credentialed_urls_adjacent_to_multibyte_utf8_without_panic`）、提交 `4721974`。
