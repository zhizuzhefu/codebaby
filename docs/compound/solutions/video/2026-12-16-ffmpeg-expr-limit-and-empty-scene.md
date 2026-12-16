---
title: ffmpeg 表达式 100 项上限、场景帧排除涂黑后可能无帧、取消时限夹具
date: 2026-12-16
tags: [video, ffmpeg, blackout, select, drawbox, scene]
files: ["crates/codebaby-core/src/video/ffmpeg.rs", "crates/codebaby-core/src/video/session.rs"]
applies_when: ["改涂黑 drawbox/enable 或关键帧 select 表达式", "改场景帧抽取", "改被取消时的后处理时限"]
rules: [R-535e]
---

## 原以为 → 实际

- enable / select 表达式只受命令行长度限制 → ffmpeg 8.1.1 单个表达式超过 100 项即初始化失败（exit 244）。涂黑按 50 项分块到多个 drawbox；select 每 50 项用括号成组，再用 `+` 连接（9.0.2 上也验证过）。步骤帧 select 同样受限（0.7.0 起约 50 步以上整体抽取失败）。
- 场景帧事后丢掉涂黑区间内的即可 → 涂黑边界是最强的场景变化，会先占掉配额与最小间隔，须在 select 阶段就排除。
- 排除后仍会有帧 → 可能一帧都选不出，ffmpeg 报 "Nothing was written into output file" 并 exit 234，应按「无帧」处理。输入截断时报同样的错，所以只在场景帧那一遍容忍（run_scene_frames_log_tracked），步骤帧那一遍与其他调用用严格的 run_to_completion_log_tracked，仍按失败。
- 取消后 1.5 s 内处理完是产品时限；bash 假 ffmpeg 在高负载的共享编译机上启动就可能超时，测试偶发失败 → 时限做成会话字段（cancel_mask_timeout），夹具放宽，另有测试锁住产品默认值（cancel_mask_budget_defaults_to_the_product_grace）。

## 证据

- .dev-ce-sdd/video-blackout/final-review.md（C-1、I-1）、final-fix-report.md（release-fix 6f01032）；ffmpeg.rs 的 EXPR_TERMS_LIMIT 与 NOTHING_WRITTEN。
