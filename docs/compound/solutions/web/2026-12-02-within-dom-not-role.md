---
title: Web 行内容器的文字和选择器目标不在无障碍角色上
date: 2026-12-02
tags: [web, within, locator, accessibility, testid, placeholder, css]
files: ["crates/codebaby-core/src/engine/web.rs"]
applies_when: ["改 Web 的 within 容器", "用 text、placeholder、testId 或 css 定位", "把无障碍节点当成页面查找根"]
rules: [R-343a]
---

## 原以为 → 实际

原以为 Web 的文字、占位文字、testId、css 可以像角色和名称那样，用无障碍角色代替目标来选容器。实际这四类匹配只在页面脚本里。无障碍树上的文字节点要先升到父元素，才能当查找根。`querySelectorAll` 不包含调用它的那个根元素自己。

## 做法

选容器时，目标是整页页面脚本已经命中的元素，不是角色。包住文字的 generic 不是目标，否则最小容器会缩到文字上，同级按钮不在这个根里，查找会一直空到超时。占位文字的无障碍名称经常是标签，不是 placeholder。没有 backend 的容器先跳过，一个都不剩才报对不上页面元素。

查找根从无障碍节点解出来之后：既不是元素也不是文档时，改用父元素；仍然没有元素就当对不上。css、testId、placeholder 在 `querySelectorAll` 的结果之外，根元素自己满足同一条条件时要算进去。不写 within 时根仍是文档，不要把文档自己算进结果。角色和名称继续走无障碍树，不要套这套。

## 没走通的路

把非文字的无障碍节点全部当成目标，免得容器缩成文字节点。文字外包一层 generic 时，最小容器缩到这一层，同级带 testId 的按钮找不到。把解出来的节点原样当查找根：文字节点没有子元素和 `querySelectorAll`，容器自己就是按钮时选择器也漏掉根。

## 证据

`crates/codebaby-core/src/engine/web.rs`：`find_dom_within` 把整页脚本命中的 backend 交给 `ax_scope_backend`，不按角色筛目标。页面脚本在节点类型不是元素或文档时取 `parentElement`；css 用根的 `matches`，testId 和 placeholder 用同一谓词把根插进结果。测试 `within_dom_scope_is_row_not_generic_around_text`、`within_text_node_promotes_to_parent_and_root_matches_itself`。审查记录 `.dev-ce-sdd/web-locator-scroll-frame/task-1-review.md`。
