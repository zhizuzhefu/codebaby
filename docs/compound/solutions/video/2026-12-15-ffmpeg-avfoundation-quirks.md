---
title: avfoundation 录屏的设备序号、启动延迟、Ctrl-C 与后台 SIGINT
date: 2026-12-15
tags: [video, ffmpeg, avfoundation, sigint, moov, rawvideo, bash]
files: ["crates/codebaby-core/src/video/ffmpeg.rs", "crates/codebaby-core/src/video/session.rs", "crates/codebaby-core/src/video/mp4.rs", "crates/codebaby-core/src/interrupt.rs", "docs/schema/process-manifest.schema.json"]
applies_when: ["改 ffmpeg 录屏参数或设备选择", "做录像与事件的时间对齐", "判断录像是否完整或处理 Ctrl-C 收尾", "写真机批次脚本"]
rules: [R-4ba4]
---

## 原以为 → 实际

- 「Capture screen 0」的设备号不是 0，而是 -list_devices 里的序号（有摄像头时靠后），-i 用 "<序号>:none"。
- 录 3 s 的成片只有 2.1–2.5 s（启动延迟），故以「停止时刻 − 成片时长」为锚点；即使如此仍有 300–450 ms 系统性差值，需画面实测定锚。
- 终端 Ctrl-C 会让同进程组的 ffmpeg 正常写完 moov，所以 ffmpeg 退出不等于不完整；真实停录时刻 = 零点 + 时长。二次信号 _exit 时 ffmpeg 已写出未打码文件，须在信号处理器内用 async-signal-safe 的 unlink 兜底，且全局标志登记新路径时要复位。
- 批次脚本用 & 起的后台项被非交互 bash 设为忽略 SIGINT，codebaby 按 R-9076 保留忽略，中断测试因此「超时」；脚本要 set -m。
- 去掉设备像素比模拟后 debug 下单张截图从 0.17 s 增到 1.16 s，拉长视频尾部；批次里单项卡死会使 ffmpeg 帧数暴增（rawvideo 输出到 frames=9733333），每项须有硬性墙钟超时。

## 做法

- 完整性以 mvhd 可解析为准；批次脚本每项加超时并先离线干跑；pgrep 按相对路径命令行匹配，不按绝对路径。

## 没走通的路

- 收紧 progress 周期压对齐误差；用启动时刻对齐。
