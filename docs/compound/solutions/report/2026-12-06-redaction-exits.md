---
title: 报告导出的凭据打码要覆盖所有出口，并用会带出敏感值的夹具证明
date: 2026-12-06
tags: [report, redaction, mask, export, tests]
files: ["crates/codebaby-core/src/mask.rs", "crates/codebaby-core/src/report.rs", "crates/codebaby-core/src/export.rs", "crates/codebaby-core/src/report.html", "crates/codebaby-core/src/runner/**", "crates/codebaby-core/src/engine/ws.rs", "crates/codebaby-core/src/engine/exec.rs", "crates/codebaby-cli/src/term.rs", "crates/codebaby-cli/tests/report_*.rs"]
applies_when: ["新增或改动报告、导出、终端输出、-o 落盘、history 的内容", "新增请求类型或命令编译格式", "扩展断言字段或截断后的 JSON 文本打码", "写「输出不含 token」类断言"]
rules: [R-8a08, R-214a]
---

## 原以为 → 实际

- 请求体只出现在 curl 的 `--data-raw`/`-d`/`-F` 后。实际 websocat 命令把要发送的消息作为 printf 参数放在命令开头；multipart 在 `RequestSnapshot.body` 里是逐行「名=值」，且 multipart 的 Content-Type 由 libcurl 发送时才加，快照头里没有。
- `-o` 落盘按「本用例请求头里的密值」替换就够。实际请求快照构造时已做 secret 脱敏（头值为 `****`），这里收集不到 secret 原文；落盘前要先 `redact_str`（runner/mod.rs 写 `-o` 文件处），再做请求凭据替换。
- `RunReport::new` 可以边构造边打码。实际要先构造未打码的全部用例（`CaseReport::unmasked`），再统一 `mask_report`，否则跨用例收集密值时 token 已被抹掉。
- 规划把 term.rs 限定为「只改 curl 那一行」。实际 URL 列、error、detail、`-v` 的 body 预览和脚本日志行都会带出凭据。
- 「输出不含 token」的否定断言能挡住漏打码。实际夹具里没有路径带出 token 时它永不失败。

## 做法

- 打码统一走 `crates/codebaby-core/src/mask.rs`，不在出口处各写各的。新增任何会把请求/响应/变量内容送到终端、文件、history、HTML 的出口，先列出该出口所有字段，逐个确认过了 mask。
- 先构造一条会带出敏感值的路径（例如登录拿到的 token 出现在断言实际值里），断言 `****` 出现，再断言原文不出现。参照 `crates/codebaby-cli/tests/report_text.rs` 的 token 断言（提交 db9120b）。

## 没走通的路

按已知命令格式（curl 参数）打码，漏掉 websocat 与 multipart；规划阶段按「改一行」估范围，审查才补出 URL、error、detail、-v 等出口（提交 98607d8、0373b91、765ab96、55cce06 依次补漏）。

## 证据

`.dev-ce-sdd/report-detail-export/final-review.md` 及各 task-*-review.md；`crates/codebaby-core/src/runner/mod.rs` 写 `-o` 处；`crates/codebaby-core/src/report.rs` 的 `new`/`unmasked`。

## 补充：exec 的流输出、断言 detail 截断与命令内联 JSON（2026-12-07）

- **原以为** 扩展打码只需在基础层补新字段（`stderr` / shell 命令） → **实际** 还有四处隐蔽漏口：
  1. `mask_body_check` 只匹配 `expr` 以 `body` 开头的断言；新增 `stdout ` / `stderr ` 断言后，`actual` 和 `detail` 里的 JSON 字段名（如 `"password"`）不会被打码，必须在 `mask_case_fields` 并入专门的 `mask_stream_check`。
  2. `Runner::redact_result` 原先只脱敏了 `t.expr` 与 `t.detail`，漏了 `t.actual`；失败的 `stdout`/`stderr` 断言会把 `secret: true` 变量从 `tests[].actual` 泄漏到报告和历史。
  3. 断言 `detail` 里的文本经过 `serde_json` 转义并在 120 字符处截断为 `…`（可能落在末尾 lone `\` 上），多运算符又会用 `；` 拼接多段 `实际 "…`。若分两遍正则先配闭合引号串、再配截断串，闭合正则会跨 `…` 吞掉下一段的 `"`；必须用单遍正则（`detail_json_str_re`）同时匹配 `(实际 |期望 )"…([，；]|$)` 截断串与完整 `"…"` 串，先解转义再调 `mask_fields_in_text`，最后重新 JSON 转义。
  4. `exec` 用例的 `c.url`、`request.url` 和 `c.curl`（`sh -c '...'`）常直接携带内联 JSON，`mask_fields_in_command` 只认 curl 参数，导出层 `mask_case_fields` 必须对 `Protocol::Exec` 的这三处单独调 `mask_json_fields`。
- **证据**：`.dev-ce-sdd/exec-vnc-cli/task-4-review.md`、`.dev-ce-sdd/exec-vnc-cli/task-9-report.md`、`.dev-ce-sdd/exec-vnc-cli/task-9-review.md`；`crates/codebaby-core/src/mask.rs`（`mask_body_check`、`detail_json_str_re`、`mask_stream_check`、`mask_case_fields`）与 `crates/codebaby-core/src/runner/mod.rs`（`redact_result`）。
