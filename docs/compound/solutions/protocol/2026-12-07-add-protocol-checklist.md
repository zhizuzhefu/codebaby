---
title: 新增协议必须检查非穷尽的状态推断、JSON 改写与桌面端共享写回
date: 2026-12-07
tags: [protocol, teach, report, desktop, case-form]
files: ["crates/codebaby-core/src/config/**", "crates/codebaby-core/src/report.rs", "crates/codebaby-core/src/teach.rs", "crates/codebaby-desktop/src/case_form.rs", "crates/codebaby-desktop/src/case_editor.rs", "crates/codebaby-desktop/src/workspace/bottom.rs"]
applies_when: ["新增或修改 Protocol 枚举变体", "扩展用例 JSON 字段或旧写法自动改写", "修改桌面端用例表单保存逻辑"]
rules: [R-d3bd]
---

## 原以为 → 实际

- 原以为新增协议只需补齐 `Protocol` 枚举的穷尽 `match` 臂与 `validate`/`expect` 检查，实际还有多处非穷尽逻辑不会触发编译报错：
  - **状态推断**：`crates/codebaby-core/src/report.rs` 用 `matches!(r.protocol, ...)` 决定是否填充 `status_text`；`crates/codebaby-desktop/src/workspace/bottom.rs` 的 `row_status` 仅列举部分协议，其余落入 `_ => r.status > 0`。对 `exec` 这类退出码 `0` 表示成功的协议，这会把成功用例误判为「没有响应」并在结果表标红。
  - **原始 JSON 改写**：`crates/codebaby-core/src/teach.rs` 不走 `Protocol` 枚举，而是直接检查原始 JSON 键并改写 `expectStatus` 与 `res.status === 0`。若不区分 `CaseKind`，`codebaby fmt --fix` 会把合法 `exec` 用例里的 `res.status === 0` 改写成非法的 `expect.status: 0`，导致 `validate` 失败。
  - **桌面端共享写回**：`crates/codebaby-desktop/src/case_form.rs` 的 `CaseForm::to_doc` 虽然在 `match self.protocol` 里对新协议写了空臂以「原样保留」，但紧随其后的共享块仍会按 `self.timeout != was.timeout`、`self.insecure != was.insecure` 改写请求对象（写入 `timeoutMs`/`insecure`），`status_value` 也不会自动拒绝无状态码协议，保存时直接破坏原协议对象。

## 做法

- 新增或调整 `Protocol` 变体时，按以下清单逐项核对（不能只依赖编译器穷尽 `match`）：
  1. `report.rs` 与桌面端 `bottom.rs`（`row_status`）：明确该协议以什么字段判定「已有响应」（`status > 0`、`status_text` 还是 `response.is_some()`），并为状态 `0` / 失败 / 超时补单测。
  2. `teach.rs`（`CaseKind::of`）：确认 `legacy_status`、`prefer_expect`、`prefer_capture` 对新协议的顶层键与 `res.status` / `res.headers` 是否适用，并跑通 `fmt --fix` → `validate` 闭环测试。
  3. `case_form.rs` 与 `case_editor.rs`：检查 `CaseForm::to_doc` 在 `match self.protocol` 之后的共享写回块（`timeout`、`insecure`、`retry` 等）和 `status_value`；round-trip 测试不能只改 `name`，必须覆盖修改高级设置与状态断言字段后的保存行为。

## 证据

`.dev-ce-sdd/exec-vnc-cli/task-1-review.md`、`.dev-ce-sdd/exec-vnc-cli/final-review.md`；`crates/codebaby-core/src/report.rs`、`crates/codebaby-desktop/src/workspace/bottom.rs`（`row_status`）、`crates/codebaby-core/src/teach.rs`（`CaseKind`）、`crates/codebaby-desktop/src/case_form.rs`（`to_doc`、`status_value`）与 `crates/codebaby-desktop/src/case_editor.rs`。
