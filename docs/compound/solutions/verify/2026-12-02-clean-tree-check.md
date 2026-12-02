---
title: 脏工作区的测试通过不能证明该提交能编译
date: 2026-12-02
tags: [git, cargo, worktree, compile]
files: ["crates/**/*.rs"]
applies_when: ["工作区有未提交改动", "用测试通过宣称某个提交能编译", "部分暂存"]
rules: [R-da23]
---

## 原以为 → 实际

原以为报告里测试通过，就说明那个提交能编译。实际工作区里没提交的改动会补上被这次提交削掉的括号和 match 臂。脏树上的测试是绿的，这个提交自己的树编不过。

## 做法

宣称某个提交能编译或测试通过之前，在不含工作区其它改动的树上跑：把 `git archive` 的该提交解开再 `cargo check`，或在 `git worktree` 的 detached HEAD 上跑。审查 diff 时，函数的收尾括号和 match 的每一臂都要在提交后的文件里，不要假设工作区里还有下半截。

## 没走通的路

用实现者工作区上的测试次数代替对该提交的检查。那次报告写了两百多个测试通过，但提交本身多了一个 `}`，trait 被切断，capture 的 match 只剩半截，上一提交里已有的分支也被削掉。能编的是工作区里还留着函数头和那些臂的脏树。

## 证据

`.dev-ce-sdd/web-locator-scroll-frame/task-3-review.md`：`git archive 464a85d` 之后 `cargo check -p codebaby-core --offline --lib` 编不过。`git archive 7e0100d` 再跑是 Finished，没有 error。修复只补上闭合和被削掉的臂，没有新逻辑。
