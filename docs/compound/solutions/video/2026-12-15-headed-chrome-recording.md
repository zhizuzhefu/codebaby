---
title: 有头 Chrome 录屏的截图闪帧、打码保护与窗口选择
date: 2026-12-15
tags: [video, chrome, cdp, screenshot, redaction, shadow-dom, csp, user-data-dir]
files: ["crates/codebaby-core/src/engine/web.rs", "crates/codebaby-core/src/engine/cdp.rs", "crates/codebaby-core/src/video/session.rs", "crates/codebaby-core/src/video/screen.rs", "docs/schema/process-manifest.schema.json"]
applies_when: ["改录屏模式下的 Web 截图参数或视口模拟", "改录像打码或页面内保护", "在多个 Chrome 窗口里挑录制目标", "并行启动本机浏览器"]
rules: [R-9a30, R-6e9f]
---

## 原以为 → 实际

- 原以为 CDP 截图不影响有头窗口。实际截图瞬间窗口按 1 倍重绘一帧、布局移位，基于元素坐标的打码框失效。设备像素比模拟（deviceScaleFactor:1）和 clip.scale 都会触发，只有「不模拟 + 截图参数不带缩放」才不闪。
- 原以为在 ownerDocument 注入 style 即可隐藏明文。实际定位器穿透 Shadow DOM，文档级样式进不了 shadow root，严格 CSP 还拦截脚本插入的 style。
- 原以为按尺寸最接近录制区域能挑到目标窗口。实际空闲 about:blank 窗口与录制区域重合，总被选中；manifest 里 occlusions 区间只有 kind=occluded 才是遮挡者画面。
- 原以为 pid 加亚秒时间使 user-data-dir 唯一。实际 macOS SystemTime 只有微秒精度，并行启动撞 SingletonLock，需加进程内计数。
- 原以为打码按登记位置静态覆盖即可。实际页面可无滚动无跳转整体位移，需源头不渲染明文加位置跟踪。
- 原以为 finish_video 无打码区域即改名成片是安全的。实际 track_failed 的判定晚于改名，正常写包也会留下未打码录像。

## 做法

- 截图参数固定为 format=png；录屏模式清除视口模拟并读真实设备像素比。
- 保护按页面根（含 shadow）逐元素处理，并为 Plain、Shadow、严格 CSP 三种页面各留肯定对照测试。
- 泄漏扫描须排除遮挡区间，遮挡者与泄漏分开统计；真机批次中遮挡视为环境无效并打印遮挡者。

## 没走通的路

- clip.scale 取 1 倍图；按窗口尺寸挑目标；文档级 style 保护。
