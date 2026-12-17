//! 录屏前置检查：收集事实（[`gather`]）与判定（[`problems`]，纯函数）分开，判定可表驱动单测。
//!
//! 有效模式不是 off 且不是 dry-run 时，在执行任何用例、发出 `runStarted` 之前检查（AC4 / D3）。
use super::ffmpeg::{self, FfmpegCaps};
use super::{FPS_RANGE, MAX_WIDTH_RANGE};
use crate::config::Project;
use std::path::{Path, PathBuf};

/// 前置检查依据的全部事实
#[derive(Debug, Clone, PartialEq)]
pub struct PreflightFacts {
    pub is_macos: bool,
    /// 配置了远程浏览器（`web.endpoint` 或 `CODEBABY_BROWSER_URL`）
    pub remote_browser: bool,
    /// `codebaby.json` 的 `web.headed`（未配置为 None）
    pub headed_config: Option<bool>,
    /// 找到了 `codebaby.json`
    pub in_project: bool,
    pub fps: u32,
    pub max_width: u32,
    /// ffmpeg 路径；找不到或无法运行时为人话原因
    pub ffmpeg: Result<PathBuf, String>,
    /// ffmpeg 能力；没有探测（找不到 ffmpeg、非 macOS）时为 None
    pub caps: Option<FfmpegCaps>,
    /// 屏幕录制权限；无法查询（非 macOS）时为 None
    pub permission: Option<bool>,
    /// 当前桌面常驻高 layer 遮挡窗口名单（仅 macOS 收集，供 doctor 提前告警，不阻断录屏）
    pub overlay_windows: Vec<String>,
}

#[cfg(test)]
thread_local! {
    /// 本线程调用 [`gather`] 的次数（测试证明录屏关闭时不做任何检查）
    pub(crate) static GATHER_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 收集事实：找不到 ffmpeg 时不再探测；非 macOS 不探测 avfoundation、不查权限
pub fn gather(project: Option<&Project>, root: Option<&Path>) -> PreflightFacts {
    #[cfg(test)]
    GATHER_CALLS.with(|c| c.set(c.get() + 1));
    let video = project.map(|p| p.video).unwrap_or_default();
    let is_macos = cfg!(target_os = "macos");
    let mut located = ffmpeg::locate();
    let mut caps = None;
    if is_macos {
        if let Ok(path) = &located {
            match ffmpeg::probe(path) {
                Ok(c) => caps = Some(c),
                Err(e) => located = Err(format!("ffmpeg 无法运行（{e:#}）")),
            }
        }
    }
    let overlay_windows = if is_macos {
        super::screen::persistent_overlay_owners(
            &super::screen::window_list(),
            super::screen::main_display(),
        )
    } else {
        vec![]
    };
    PreflightFacts {
        is_macos,
        remote_browser: crate::engine::cdp::endpoint(
            project.and_then(|p| p.web.endpoint.as_deref()),
        )
        .is_some(),
        headed_config: project.and_then(|p| p.web.headed),
        in_project: project.is_some() && root.is_some(),
        fps: video.fps,
        max_width: video.max_width,
        ffmpeg: located,
        caps,
        permission: super::screen::screen_capture_allowed(),
        overlay_windows,
    }
}

/// 不满足的条件，每条一句；顺序固定，空 = 可以录
pub fn problems(f: &PreflightFacts) -> Vec<String> {
    let mut out = vec![];
    if !f.is_macos {
        out.push("录屏目前只支持 macOS".to_string());
    }
    if f.remote_browser {
        out.push(
            "配置了远程浏览器（web.endpoint / CODEBABY_BROWSER_URL），录屏只能录本机有界面的 Chrome"
                .to_string(),
        );
    }
    if f.headed_config == Some(false) {
        out.push("codebaby.json 的 web.headed 为 false，录屏需要有界面的浏览器".to_string());
    }
    if !f.in_project {
        out.push("录屏需要在项目内运行（找不到 codebaby.json）".to_string());
    }
    if !FPS_RANGE.contains(&f.fps) {
        out.push(format!("video.fps 须在 1–60（当前 {}）", f.fps));
    }
    if !MAX_WIDTH_RANGE.contains(&f.max_width) {
        out.push(format!(
            "video.maxWidth 须在 320–3840（当前 {}）",
            f.max_width
        ));
    }
    match &f.ffmpeg {
        Err(why) => out.push(format!(
            "{why}：用 brew install ffmpeg 安装，或用 {} 指定 ffmpeg 路径",
            super::FFMPEG_ENV
        )),
        Ok(_) => {
            if let Some(caps) = &f.caps {
                if ffmpeg::pick_screen(caps).is_none() {
                    out.push("ffmpeg 没有列出可录制的屏幕（Capture screen 0）".to_string());
                }
                if ffmpeg::pick_encoder(caps).is_none() {
                    out.push("ffmpeg 没有 h264_videotoolbox 或 libx264 编码器".to_string());
                }
            }
        }
    }
    if f.permission == Some(false) {
        out.push(
            "没有屏幕录制权限：系统设置 → 隐私与安全性 → 屏幕录制，给运行 codebaby 的程序（终端 / codebaby.app）打开后重启该程序"
                .to_string(),
        );
    }
    out
}

/// 报错全文：首行「无法录屏，运行未开始：」，每条以「- 」开头，末行指向说明与 `--video=off`
pub fn error_text(problems: &[String]) -> String {
    let mut s = String::from("无法录屏，运行未开始：\n");
    for p in problems {
        s.push_str("- ");
        s.push_str(p);
        s.push('\n');
    }
    s.push_str("（录屏说明：codebaby guide video；不想录屏可加 --video=off）");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(screens: &[(u32, &str)], encoders: &[&str]) -> FfmpegCaps {
        FfmpegCaps {
            version: "ffmpeg version 8.1.1".into(),
            encoders: encoders.iter().map(|s| s.to_string()).collect(),
            screens: screens.iter().map(|(i, n)| (*i, n.to_string())).collect(),
        }
    }

    fn ok() -> PreflightFacts {
        PreflightFacts {
            is_macos: true,
            remote_browser: false,
            headed_config: None,
            in_project: true,
            fps: 10,
            max_width: 1280,
            ffmpeg: Ok(PathBuf::from("ffmpeg")),
            caps: Some(caps(&[(2, "Capture screen 0")], &["h264_videotoolbox"])),
            permission: Some(true),
            overlay_windows: vec![],
        }
    }

    #[test]
    fn all_satisfied_has_no_problem() {
        assert!(problems(&ok()).is_empty());
        // headed 显式 true、只有 libx264、编号不是 0 的屏幕都可以录
        let mut f = ok();
        f.headed_config = Some(true);
        f.caps = Some(caps(&[(1, "Capture screen 1")], &["libx264"]));
        assert!(problems(&f).is_empty());
        // 边界值
        for (fps, w) in [(1, 320), (60, 3840)] {
            let mut f = ok();
            f.fps = fps;
            f.max_width = w;
            assert!(problems(&f).is_empty(), "fps={fps} maxWidth={w}");
        }
    }

    #[test]
    fn each_single_fault_yields_exactly_its_own_problem() {
        type Case = (&'static str, fn(&mut PreflightFacts), &'static str);
        let table: Vec<Case> = vec![
            ("非 macOS", |f| f.is_macos = false, "只支持 macOS"),
            (
                "远程浏览器",
                |f| f.remote_browser = true,
                "配置了远程浏览器（web.endpoint / CODEBABY_BROWSER_URL）",
            ),
            (
                "headed=false",
                |f| f.headed_config = Some(false),
                "web.headed 为 false",
            ),
            (
                "不在项目内",
                |f| f.in_project = false,
                "找不到 codebaby.json",
            ),
            ("fps=0", |f| f.fps = 0, "video.fps 须在 1–60"),
            ("fps=61", |f| f.fps = 61, "video.fps 须在 1–60"),
            (
                "maxWidth=100",
                |f| f.max_width = 100,
                "video.maxWidth 须在 320–3840",
            ),
            (
                "maxWidth=3841",
                |f| f.max_width = 3841,
                "video.maxWidth 须在 320–3840",
            ),
            (
                "找不到 ffmpeg",
                |f| {
                    f.ffmpeg = Err("找不到 ffmpeg（CODEBABY_FFMPEG=/nope）".into());
                    f.caps = None;
                },
                "找不到 ffmpeg（CODEBABY_FFMPEG=/nope）：用 brew install ffmpeg",
            ),
            (
                "只有摄像头",
                |f| f.caps = Some(caps(&[], &["h264_videotoolbox"])),
                "ffmpeg 没有列出可录制的屏幕（Capture screen 0）",
            ),
            (
                "没有编码器",
                |f| f.caps = Some(caps(&[(2, "Capture screen 0")], &["mpeg4"])),
                "ffmpeg 没有 h264_videotoolbox 或 libx264 编码器",
            ),
            (
                "没有权限",
                |f| f.permission = Some(false),
                "没有屏幕录制权限：系统设置 → 隐私与安全性 → 屏幕录制",
            ),
        ];
        for (label, apply, want) in table {
            let mut f = ok();
            apply(&mut f);
            let got = problems(&f);
            assert_eq!(got.len(), 1, "{label}: {got:?}");
            assert!(got[0].contains(want), "{label}: {got:?}");
        }
        // 无法查询权限（非 macOS 的情形由 is_macos 报）不额外报错
        let mut f = ok();
        f.permission = None;
        assert!(problems(&f).is_empty());
    }

    #[test]
    fn many_faults_are_all_listed_in_stable_order() {
        let mut f = ok();
        f.permission = Some(false);
        f.ffmpeg = Err("找不到 ffmpeg".into());
        f.caps = None;
        f.headed_config = Some(false);
        f.remote_browser = true;
        let got = problems(&f);
        assert_eq!(got.len(), 4, "{got:?}");
        assert!(got[0].contains("远程浏览器"));
        assert!(got[1].contains("web.headed"));
        assert!(got[2].starts_with("找不到 ffmpeg"));
        assert!(got[3].contains("屏幕录制权限"));
        assert_eq!(problems(&f), got, "同一输入两次结果相同");
    }

    #[test]
    fn error_text_has_fixed_head_bullets_and_tail() {
        let t = error_text(&["a".into(), "b".into()]);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "无法录屏，运行未开始：");
        assert_eq!(&lines[1..3], &["- a", "- b"]);
        assert_eq!(
            lines[3],
            "（录屏说明：codebaby guide video；不想录屏可加 --video=off）"
        );
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn gather_reads_project_config_and_skips_probe_without_ffmpeg() {
        let mut p = Project::default();
        p.video.fps = 0;
        p.video.max_width = 100;
        p.web.headed = Some(false);
        let f = gather(Some(&p), Some(Path::new(".")));
        assert_eq!((f.fps, f.max_width), (0, 100));
        assert_eq!(f.headed_config, Some(false));
        assert!(f.in_project);
        let f = gather(None, None);
        assert!(!f.in_project);
        assert_eq!((f.fps, f.max_width), (10, 1280));
        if f.ffmpeg.is_err() {
            assert!(f.caps.is_none(), "找不到 ffmpeg 时不再探测");
        }
    }
}
