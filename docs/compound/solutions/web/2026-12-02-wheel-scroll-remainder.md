---
title: 滚轮和 scrollBy 发同一段位移时净滚动量会叠成大约两倍
date: 2026-12-02
tags: [web, scroll, mouse-wheel, scrollby]
files: ["crates/codebaby-core/src/engine/web.rs"]
applies_when: ["改 Web 滚动", "同时发滚轮和 scrollBy", "虚拟列表要收到滚轮"]
rules: [R-40d3]
---

## 原以为 → 实际

原以为滚轮事件和 `scrollBy` 发同一段位移，只是同一次滚动的两种通知。实际页面不拦截滚轮时，浏览器还会按这段滚轮再滚大约同样多，净位移大约是两倍。两段符号相同，是相加不是抵消。

## 做法

滚轮仍发完整的一截，让虚拟列表收到 wheel。发出之后再读该轴刻度。`scrollBy` 只补滚轮没吃掉的差值，使净变化等于这一截；差不到 0.5px 就不再补；滚多了就反向补回去。卡住与否看补完之后的刻度，不看滚轮中间值。只改位移纯函数、不改这条顺序，单测仍是绿的，真页面看不出来。

## 没走通的路

两件事都发完整的一截。不拦截滚轮的页面净滚大约两倍，虚拟列表可能在下次检查前把多滚出来的行回收掉。只发滚轮、不补差值，则拦住滚轮的页面这一截不会动。只 `scrollBy`、不发滚轮，虚拟列表收不到 wheel，还不在页面里的行出不来。

## 证据

决策 6 修订为净位移只有一截（`.dev-ce-sdd/web-locator-scroll-frame/SPEC.md`）。`crates/codebaby-core/src/engine/web.rs` 的 `scroll_tick_inner` 先发完整滚轮，再用 `scroll_remainder` 决定 `scrollBy`。测试 `scroll_remainder_fills_only_the_gap`。审查 `.dev-ce-sdd/web-locator-scroll-frame/task-2-review.md`：同一段位移既 `scrollBy` 又发给滚轮时，页面不拦截则净位移大约两倍，而只锁纯函数的测试仍然通过。
