//! 录屏端到端：缺省关闭不碰 ffmpeg、前置检查在运行开始前失败、`--video=off` 覆盖配置、doctor，
//! 以及真机录屏（`#[ignore]`：需要 macOS、屏幕录制权限、Chrome、ffmpeg / ffprobe）。
//!
//! 真机测试只在本机跑：录到的是屏幕画面，所有产物都在 TempDir 里，测试结束（含失败）即删除。
mod common;
use codebaby_core::video::package;
use common::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    home: TempDir,
    scratch: TempDir,
}

impl Fixture {
    fn new(project: &str) -> Self {
        let f = Fixture {
            root: TempDir::new().unwrap(),
            home: TempDir::new().unwrap(),
            scratch: TempDir::new().unwrap(),
        };
        let d = f.root.path();
        std::fs::write(d.join("codebaby.json"), project).unwrap();
        std::fs::create_dir_all(d.join("collections")).unwrap();
        std::fs::create_dir_all(d.join("envs")).unwrap();
        std::fs::write(d.join("envs/dev.json"), r#"{"vars":{}}"#).unwrap();
        f
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.scratch.path().canonicalize().unwrap().join(name)
    }

    /// exec 用例：跑起来就写同名标记文件
    fn exec_case(&self, name: &str) {
        let body = serde_json::json!({
            "name": name,
            "exec": {"run": format!("touch '{}'", self.marker(name).display()), "timeout": "10s"},
            "expect": {"exitCode": 0}
        });
        std::fs::write(
            self.root.path().join(format!("collections/{name}.json")),
            body.to_string(),
        )
        .unwrap();
    }

    /// 假 ffmpeg：只要被调用（任何参数）就写标记文件 `ffmpeg-called`，然后以 1 退出
    #[cfg(unix)]
    fn fake_ffmpeg(&self) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = self
            .scratch
            .path()
            .canonicalize()
            .unwrap()
            .join("fake-ffmpeg");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n",
                self.marker("ffmpeg-called").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn cli(&self, args: &[&str], ffmpeg: &Path) -> Output {
        self.cli_with(args, ffmpeg, &[])
    }

    fn cli_with(&self, args: &[&str], ffmpeg: &Path, envs: &[(&str, &Path)]) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .current_dir(self.root.path())
            .env("CODEBABY_HOME", self.home.path())
            .env("CODEBABY_FFMPEG", ffmpeg)
            .env_remove("CODEBABY_BROWSER_URL")
            .env_remove("NO_COLOR");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("启动 codebaby 失败")
    }

    fn runs_dir(&self) -> PathBuf {
        self.root.path().join(".codebaby/runs")
    }

    /// `.codebaby/runs/*.json`（历史记录文件）
    fn history_files(&self) -> Vec<PathBuf> {
        let Ok(rd) = std::fs::read_dir(self.runs_dir()) else {
            return vec![];
        };
        rd.flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect()
    }

    /// 所有运行证据目录下的 `process/`
    fn process_dirs(&self) -> Vec<PathBuf> {
        let mut out = vec![];
        for base in [self.runs_dir(), self.root.path().join(".codebaby/scratch")] {
            if let Ok(rd) = std::fs::read_dir(base) {
                for e in rd.flatten() {
                    let p = e.path().join("process");
                    if p.exists() {
                        out.push(p);
                    }
                }
            }
        }
        out
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// AC1：没有 video 配置、没有 --video 时不做前置检查、不启动 ffmpeg、不建 process/，输出里没有 videoMs
#[cfg(unix)]
#[test]
fn video_off_by_default_never_touches_ffmpeg() {
    let f = Fixture::new(r#"{"version":1}"#);
    f.exec_case("x");
    let ffmpeg = f.fake_ffmpeg();
    let called = f.marker("ffmpeg-called");

    let out = f.cli(&["run", "--report", "json"], &ffmpeg);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(f.marker("x").exists(), "用例应该被运行");
    assert!(!stdout(&out).contains("videoMs"), "{}", stdout(&out));
    let out = f.cli(&["run", "--json-stream"], &ffmpeg);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("runStarted"), "{}", stdout(&out));
    assert!(!stdout(&out).contains("videoMs"), "{}", stdout(&out));

    assert!(!called.exists(), "录屏关闭时不得调用 ffmpeg");
    assert!(f.process_dirs().is_empty(), "{:?}", f.process_dirs());
    let history = f.history_files();
    assert_eq!(history.len(), 2, "{history:?}");
    for h in &history {
        let text = std::fs::read_to_string(h).unwrap();
        assert!(!text.contains("videoMs"), "{}", h.display());
    }

    // 对照（防假阳性）：同一个假 ffmpeg 在录屏开启时确实会被前置检查调用，标记文件能抓住它
    #[cfg(target_os = "macos")]
    {
        let out = f.cli(&["run", "--video"], &ffmpeg);
        assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
        assert!(called.exists(), "开启录屏时前置检查应调用 ffmpeg");
    }
}

/// AC4：前置检查失败 → 退出 2、逐条列出原因、没有执行任何用例、没有 runStarted、不写历史；--dry-run 不检查
#[cfg(unix)]
#[test]
fn preflight_failure_exits_2_before_any_case() {
    let f = Fixture::new(r#"{"version":1,"web":{"headed":false,"endpoint":"http://127.0.0.1:9"}}"#);
    f.exec_case("ran");
    let missing = f.scratch.path().join("no-such-ffmpeg");

    for args in [
        vec!["run", "--video"],
        vec!["run", "--video", "--json-stream"],
    ] {
        let out = f.cli(&args, &missing);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("无法录屏，运行未开始："), "{err}");
        assert!(err.contains("web.headed 为 false"), "{err}");
        assert!(
            err.contains("配置了远程浏览器（web.endpoint / CODEBABY_BROWSER_URL）"),
            "{err}"
        );
        assert!(err.contains("找不到 ffmpeg（CODEBABY_FFMPEG="), "{err}");
        assert!(err.contains("--video=off"), "{err}");
        assert!(!stdout(&out).contains("runStarted"), "{}", stdout(&out));
    }
    assert!(!f.marker("ran").exists(), "前置检查必须在任何用例之前");
    assert!(f.history_files().is_empty(), "{:?}", f.history_files());
    assert!(f.process_dirs().is_empty());

    // --dry-run 不做检查：假 ffmpeg 不被调用
    let ffmpeg = f.fake_ffmpeg();
    let out = f.cli(&["run", "--video", "--dry-run"], &ffmpeg);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!f.marker("ffmpeg-called").exists());
    assert!(!f.marker("ran").exists());
}

/// AC3 / AC1：codebaby.json 开启录屏，命令行 --video=off 覆盖：不检查、不碰 ffmpeg、照常运行
#[cfg(unix)]
#[test]
fn video_off_flag_overrides_config() {
    let f = Fixture::new(r#"{"version":1,"video":{"mode":"always"}}"#);
    f.exec_case("x");
    let ffmpeg = f.fake_ffmpeg();
    let called = f.marker("ffmpeg-called");

    let out = f.cli(&["run", "--video=off", "--report", "json"], &ffmpeg);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(f.marker("x").exists());
    assert!(!called.exists(), "--video=off 时不得调用 ffmpeg");
    assert!(f.process_dirs().is_empty());
    assert!(!stdout(&out).contains("videoMs"));

    // 对照：不加 --video=off 时按配置开启，前置检查拦下（假 ffmpeg 无法运行）
    std::fs::remove_file(f.marker("x")).unwrap();
    let out = f.cli(&["run"], &ffmpeg);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("无法录屏，运行未开始："));
    assert!(!f.marker("x").exists());
    #[cfg(target_os = "macos")]
    assert!(called.exists());
}

/// AC15：开启录屏时 doctor 给出录屏相关的 error 项并以非 0 退出；关闭时没有任何录屏项
#[test]
fn doctor_reports_video_problems_only_when_enabled() {
    let parse = |o: &Output| -> Vec<(String, String)> {
        let v: Value = serde_json::from_slice(&o.stdout)
            .unwrap_or_else(|e| panic!("doctor --json 不是 JSON：{e}\n{}", stdout(o)));
        v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["level"].as_str().unwrap().to_string(),
                    c["message"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let f = Fixture::new(r#"{"version":1,"video":{"mode":"always"}}"#);
    let missing = f.scratch.path().join("no-such-ffmpeg");
    let out = f.cli(&["doctor", "--json"], &missing);
    let checks = parse(&out);
    assert_ne!(out.status.code(), Some(0), "{checks:?}");
    assert!(
        checks
            .iter()
            .any(|(l, m)| l == "error" && m.contains("录屏") && m.contains("ffmpeg")),
        "{checks:?}"
    );
    assert!(!checks.iter().any(|(_, m)| m.contains("录屏就绪")));

    for project in [
        r#"{"version":1}"#,
        r#"{"version":1,"video":{"mode":"off"}}"#,
    ] {
        let f = Fixture::new(project);
        let out = f.cli(&["doctor", "--json"], &missing);
        let checks = parse(&out);
        assert!(!checks.is_empty(), "{project}");
        assert!(
            checks.iter().all(|(_, m)| !m.contains("录屏")),
            "{project}: {checks:?}"
        );
    }
}

// ───────────────────────── 真机（#[ignore]） ─────────────────────────

/// 真机测试要用的外部工具
struct RealTools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
}

/// 真机前提：macOS、ffmpeg / ffprobe、Chrome、屏幕录制权限；缺一项打印原因并返回 None
fn real_tools() -> Option<RealTools> {
    let skip = |why: &str| {
        println!("跳过真机录屏测试：{why}");
        None
    };
    if !cfg!(target_os = "macos") {
        return skip("录屏只支持 macOS");
    }
    let ffmpeg = match codebaby_core::video::ffmpeg::locate() {
        Ok(p) => p,
        Err(e) => return skip(&e),
    };
    let ffprobe = ffmpeg.with_file_name("ffprobe");
    if !ffprobe.is_file() {
        return skip("ffmpeg 旁边没有 ffprobe");
    }
    if let Err(e) = codebaby_core::engine::cdp::find_browser(None) {
        return skip(&format!("找不到 Chrome：{e:#}"));
    }
    if codebaby_core::video::screen::screen_capture_allowed() != Some(true) {
        return skip("没有屏幕录制权限");
    }
    Some(RealTools { ffmpeg, ffprobe })
}

/// 测试结束（含 panic）时结束遗留的录屏 ffmpeg 与 Chrome：ffmpeg 的命令行里是相对项目根的
/// `./.codebaby/runs/<运行 ID>/process/…`，按运行 ID 匹配；`extra` 是另外要结束的命令行片段
struct KillGuard {
    root: PathBuf,
    extra: Vec<String>,
}

impl KillGuard {
    fn new(root: &Path) -> Self {
        KillGuard {
            root: root.to_path_buf(),
            extra: vec![],
        }
    }
}

impl Drop for KillGuard {
    fn drop(&mut self) {
        let mut patterns = self.extra.clone();
        for base in ["runs", "scratch"] {
            if let Ok(rd) = std::fs::read_dir(self.root.join(".codebaby").join(base)) {
                for e in rd.flatten().filter(|e| e.path().is_dir()) {
                    patterns.push(format!("{base}/{}/", e.file_name().to_string_lossy()));
                }
            }
        }
        for p in patterns {
            let _ = Command::new("pkill").args(["-9", "-f", &p]).status();
        }
    }
}

/// 命令行匹配 `pattern` 的进程（`pgrep -fl`）
fn pgrep(pattern: &str) -> String {
    let out = Command::new("pgrep")
        .args(["-fl", pattern])
        .output()
        .expect("pgrep");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn ffprobe_json(tools: &RealTools, path: &Path) -> Value {
    let out = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .arg("stream=codec_name,pix_fmt,avg_frame_rate,width,height:format=duration")
        .args(["-of", "json"])
        .arg(path)
        .output()
        .expect("ffprobe");
    assert!(out.status.success(), "{}", stderr(&out));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn probe_size(tools: &RealTools, path: &Path) -> (usize, usize) {
    let v = ffprobe_json(tools, path);
    let s = &v["streams"][0];
    (
        s["width"].as_u64().unwrap() as usize,
        s["height"].as_u64().unwrap() as usize,
    )
}

/// 解码成 RGB24；`vf` 为空时原尺寸
fn decode_rgb(tools: &RealTools, path: &Path, vf: &str) -> Vec<u8> {
    let mut cmd = Command::new(&tools.ffmpeg);
    cmd.args(["-v", "error", "-i"]).arg(path);
    if !vf.is_empty() {
        cmd.args(["-vf", vf]);
    }
    let out = cmd
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .expect("ffmpeg 解码");
    assert!(out.status.success(), "{}", stderr(&out));
    out.stdout
}

/// 逐帧流式解码（原尺寸 RGB24，不整段读进内存），对每帧调用 `f(帧号, 像素)`；返回帧数
fn scan_frames(
    tools: &RealTools,
    video: &Path,
    size: (usize, usize),
    mut f: impl FnMut(u64, &[u8]),
) -> u64 {
    use std::io::Read;
    let mut child = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(video)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("ffmpeg 解码");
    let mut out = child.stdout.take().unwrap();
    let mut buf = vec![0u8; size.0 * size.1 * 3];
    let mut n = 0;
    while out.read_exact(&mut buf).is_ok() {
        f(n, &buf);
        n += 1;
    }
    assert!(child.wait().unwrap().success());
    n
}

/// 成片第 n 帧（帧号 = ⌊video_ms × fps / 1000⌋，与关键帧抽取同一口径），原尺寸 RGB24
fn frame_at(tools: &RealTools, video: &Path, n: u64, size: (usize, usize)) -> Vec<u8> {
    let px = decode_rgb(tools, video, &format!("select=eq(n\\,{n})"));
    let len = size.0 * size.1 * 3;
    assert!(px.len() >= len, "第 {n} 帧不存在（{} 字节）", px.len());
    px[..len].to_vec()
}

type Rgb = (u8, u8, u8);

fn count(px: &[u8], pred: impl Fn(Rgb) -> bool) -> usize {
    px.as_chunks::<3>()
        .0
        .iter()
        .filter(|[r, g, b]| pred((*r, *g, *b)))
        .count()
}

// 颜色判定留出显示器色彩管理的余量（#FF00FF 在屏幕上约为 (232,0,240)）
fn is_magenta((r, g, b): Rgb) -> bool {
    r > 180 && g < 80 && b > 180
}
fn is_yellow((r, g, b): Rgb) -> bool {
    r > 200 && g > 200 && b < 80
}
fn is_green((r, g, b): Rgb) -> bool {
    r < 80 && g > 180 && b < 80
}
/// 输入框里的橙色文字（含与黄色背景混合的抗锯齿边缘）
fn is_orange((r, g, b): Rgb) -> bool {
    r > 200 && (90..=170).contains(&g) && b < 70
}

/// 计时色块的三种颜色（页面脚本 COLORS 的同序）
const CLOCK_COLORS: [&str; 3] = ["red", "blue", "cyan"];

fn clock_color(px: &[u8]) -> Option<usize> {
    let preds: [fn(Rgb) -> bool; 3] = [
        |(r, g, b)| r > 180 && g < 80 && b < 80,
        |(r, g, b)| r < 80 && g < 80 && b > 180,
        |(r, g, b)| r < 80 && g > 180 && b > 180,
    ];
    let counts: Vec<usize> = preds.iter().map(|p| count(px, p)).collect();
    let (i, n) = counts.iter().enumerate().max_by_key(|(_, n)| **n).unwrap();
    // 320 宽的缩小帧里色块约 2900 像素；没画出来（Chrome 截图瞬间的半帧）时为 None
    (*n >= 1000 && counts.iter().filter(|c| **c >= 1000).count() == 1).then_some(i)
}

/// 矩形区域（输出像素）RGB 全通道的均值与标准差
fn region_stats(px: &[u8], width: usize, r: &Value) -> (f64, f64) {
    let (x, y, w, h) = (
        r["x"].as_u64().unwrap() as usize,
        r["y"].as_u64().unwrap() as usize,
        r["w"].as_u64().unwrap() as usize,
        r["h"].as_u64().unwrap() as usize,
    );
    let mut vals = vec![];
    for row in y..y + h {
        let start = (row * width + x) * 3;
        vals.extend(px[start..start + w * 3].iter().map(|v| *v as f64));
    }
    let mean = vals.iter().sum::<f64>() / vals.len() as f64;
    let var = vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / vals.len() as f64;
    (mean, var.sqrt())
}

/// 逐帧泄漏扫描的结果。只统计没有被遮挡的帧：帧时间（帧号 × 帧长）落在任一 `kind = "occluded"` 的
/// `manifest.occlusions` 区间内的帧，画面里是遮挡者而不是被测页面，不计入泄漏，单独计数为 `occluded_frames`。
/// `not_frontmost`（Chrome 不在最前但没被盖住）与 `missing`（找不到窗口）照常计入（审查复审 N3）。
/// 区间起点前推一个采样周期（`SAMPLE_PERIOD`，250 ms）：遮挡是按周期采样的，区间起点是第一个看到遮挡的样本，
/// 遮挡者可能在上一个样本之后的任一时刻就已出现（批次 7：第 26 帧 2600 ms 已是遮挡者画面，记录的起点为 2720 ms）；
/// 止点已含一个周期（screen::merge_samples），不再外扩
#[derive(Debug, Default)]
struct LeakScan {
    frames: u64,
    occluded_frames: u64,
    /// 以下都只统计有效（未遮挡）帧
    max_orange: usize,
    max_yellow: usize,
    masked_frames: u64,
    worst_mask: (f64, f64),
    leaks: Vec<String>,
    leak_frames: Vec<u64>,
}

/// 泄漏判据（有效帧）：任何一帧都没有输入框里的橙色明文；每条打码登记的时间窗内该帧打码矩形近乎纯黑；
/// 所有打码都生效的时段里黄色输入框不可见。`masks` 为空时只做橙色检查
fn leak_scan(
    tools: &RealTools,
    video: &Path,
    size: (usize, usize),
    fps: u64,
    masks: &[Value],
    occlusions: &[Value],
) -> LeakScan {
    let frame_ms = 1000 / fps.max(1);
    let ms_of = |m: &Value, k: &str| m[k].as_u64().unwrap_or(0);
    let lead = codebaby_core::video::SAMPLE_PERIOD.as_millis() as u64;
    let occluded = |t: u64| {
        occlusions.iter().any(|o| {
            o["kind"] == "occluded" && t + lead >= ms_of(o, "start_ms") && t <= ms_of(o, "end_ms")
        })
    };
    let mask_start = masks.iter().map(|m| ms_of(m, "start_ms")).max();
    let mask_end = masks.iter().map(|m| ms_of(m, "end_ms")).min();
    let mut r = LeakScan::default();
    r.frames = scan_frames(tools, video, size, |n, px| {
        let t = n * frame_ms;
        if occluded(t) {
            r.occluded_frames += 1;
            return;
        }
        let leak = |r: &mut LeakScan, why: String| {
            r.leaks.push(why);
            if r.leak_frames.last() != Some(&n) {
                r.leak_frames.push(n);
            }
        };
        let orange = count(px, is_orange);
        r.max_orange = r.max_orange.max(orange);
        if orange > 10 {
            leak(&mut r, format!("第 {n} 帧橙色明文像素 {orange}"));
        }
        for m in masks {
            if t >= ms_of(m, "start_ms") && t <= ms_of(m, "end_ms") {
                let (mean, sd) = region_stats(px, size.0, &m["rect_px"]);
                r.worst_mask = (r.worst_mask.0.max(mean), r.worst_mask.1.max(sd));
                r.masked_frames += 1;
                if mean >= 20.0 || sd >= 10.0 {
                    leak(
                        &mut r,
                        format!("第 {n} 帧打码区域 均值 {mean:.1} 标准差 {sd:.1}"),
                    );
                }
            }
        }
        if let (Some(a), Some(b)) = (mask_start, mask_end) {
            if t >= a && t <= b {
                let yellow = count(px, is_yellow);
                r.max_yellow = r.max_yellow.max(yellow);
                if yellow > 50 {
                    leak(&mut r, format!("第 {n} 帧露出黄色输入框 {yellow}"));
                }
            }
        }
    });
    r
}

fn md_time(ms: u64) -> String {
    format!(
        "{:02}:{:02}.{:03}",
        ms / 60_000,
        ms / 1_000 % 60,
        ms % 1_000
    )
}

fn vtt_time(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1_000 % 60,
        ms % 1_000
    )
}

/// 关键帧文件名（规范第 8 节）：`<video_ms 至少 8 位>-c<case>-s<step>-start|end[-N].jpg` 或 `<video_ms>-scene[-N].jpg`
#[derive(Debug, PartialEq)]
enum FrameName {
    Step {
        ms: u64,
        case: u64,
        step: u64,
        end: bool,
    },
    Scene {
        ms: u64,
    },
}

fn parse_frame_name(name: &str) -> Option<FrameName> {
    let stem = name.strip_suffix(".jpg")?;
    let (digits, rest) = stem.split_once('-')?;
    if digits.len() < 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms: u64 = digits.parse().ok()?;
    // 去掉重名后缀 -N
    let strip_dup = |s: &str| -> Option<String> {
        match s.rsplit_once('-') {
            Some((head, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
                Some(head.to_string())
            }
            _ => Some(s.to_string()),
        }
    };
    let rest = strip_dup(rest)?;
    if rest == "scene" {
        return Some(FrameName::Scene { ms });
    }
    let rest = rest.strip_prefix('c')?;
    let (case, rest) = rest.split_once("-s")?;
    let (step, kind) = rest.split_once('-')?;
    let num = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    Some(FrameName::Step {
        ms,
        case: num(case)?,
        step: num(step)?,
        end: match kind {
            "start" => false,
            "end" => true,
            _ => return None,
        },
    })
}

/// 离线干跑：真机 e2e 里所有「用 ffmpeg 读原始帧」的代码先在离线视频上跑通——帧数恰好等于源视频帧数
/// （不补帧、不卡死）、耗时在预算内。源视频与真机成片同参数：1280×886、10 fps、H.264、13 s（lavfi testsrc，
/// 不碰屏幕）。没有 ffmpeg / ffprobe 时跳过
#[test]
fn frame_readers_run_offline_within_budget() {
    use std::time::{Duration, Instant};
    let Ok(ffmpeg) = codebaby_core::video::ffmpeg::locate() else {
        println!("跳过：找不到 ffmpeg");
        return;
    };
    let ffprobe = ffmpeg.with_file_name("ffprobe");
    if !ffprobe.is_file() {
        println!("跳过：ffmpeg 旁边没有 ffprobe");
        return;
    }
    let tools = RealTools { ffmpeg, ffprobe };
    let dir = TempDir::new().unwrap();
    let video = dir.path().join("offline.mp4");
    let st = Command::new(&tools.ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=1280x886:rate=10",
        ])
        .args(["-t", "13", "-pix_fmt", "yuv420p", "-y"])
        .arg(&video)
        .status()
        .unwrap();
    assert!(st.success());
    let (w, h) = probe_size(&tools, &video);
    assert_eq!((w, h), (1280, 886));
    let budget = Duration::from_secs(30);
    let mut timings = vec![];
    let mut timed = |what: &'static str, f: &mut dyn FnMut()| {
        let t = Instant::now();
        f();
        let e = t.elapsed();
        assert!(e < budget, "{what} 用了 {e:?}，超过预算 {budget:?}");
        timings.push((what, e));
    };
    // 全片逐帧流式扫描（泄漏扫描用）：恰好 130 帧
    let mut frames = 0;
    timed("scan_frames 原尺寸", &mut || {
        frames = scan_frames(&tools, &video, (w, h), |_, px| {
            std::hint::black_box(count(px, is_orange));
        })
    });
    assert_eq!(frames, 130);
    // 缩小帧整段解码（计时色块用）：恰好 130 帧
    let (sw, sh) = (320usize, (h * 320 / w) / 2 * 2);
    let mut small = vec![];
    timed("decode_rgb 320 宽", &mut || {
        small = decode_rgb(&tools, &video, &format!("scale={sw}:{sh}"))
    });
    assert_eq!(small.len(), 130 * sw * sh * 3);
    // 按帧号取单帧：只输出 1 帧
    let mut one = vec![];
    timed("decode_rgb select 单帧", &mut || {
        one = decode_rgb(&tools, &video, "select=eq(n\\,65)")
    });
    assert_eq!(one.len(), w * h * 3, "select 输出的帧数不是 1");
    timed("frame_at", &mut || {
        std::hint::black_box(frame_at(&tools, &video, 129, (w, h)));
    });
    // 关键帧 jpg 解码：恰好 1 帧
    let jpg = dir.path().join("00006500-scene.jpg");
    let st = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&video)
        .args(["-vf", "select=eq(n\\,65)", "-frames:v", "1", "-y"])
        .arg(&jpg)
        .status()
        .unwrap();
    assert!(st.success());
    let mut jpx = vec![];
    timed("decode_rgb jpg", &mut || jpx = decode_rgb(&tools, &jpg, ""));
    assert_eq!(jpx.len(), w * h * 3);
    println!("OFFLINE frames={frames} timings={timings:?}");
}

/// 离线：泄漏扫描只统计没有被遮挡的帧。合成视频（lavfi，不碰屏幕，黑底 320×240、10 fps、3 s）里两段橙色色块：
/// 帧 5–10（0.5–1.0 s）落在遮挡区间 [500, 1000] 内 → 不计入泄漏，计为遮挡帧（区间起点前推一个采样周期，
/// 帧 3–10 共 8 帧）；帧 20–22（2.0–2.2 s）在区间外 → 计入泄漏。
/// 对照：不给遮挡区间、或区间是 not_frontmost / missing 时两段都计入（判据确实能抓到区间内的橙色）。
/// 没有 ffmpeg / ffprobe 时跳过
#[test]
fn leak_scan_ignores_occluded_frames_only() {
    let Ok(ffmpeg) = codebaby_core::video::ffmpeg::locate() else {
        println!("跳过：找不到 ffmpeg");
        return;
    };
    let ffprobe = ffmpeg.with_file_name("ffprobe");
    if !ffprobe.is_file() {
        println!("跳过：ffmpeg 旁边没有 ffprobe");
        return;
    }
    let tools = RealTools { ffmpeg, ffprobe };
    let dir = TempDir::new().unwrap();
    let video = dir.path().join("synthetic.mp4");
    let orange = |a: &str, b: &str| {
        format!("drawbox=x=20:y=20:w=80:h=40:color=0xFF8000@1:t=fill:enable='between(t,{a},{b})'")
    };
    let st = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg(format!(
            "color=c=black:s=320x240:r=10:d=3,{},{}",
            orange("0.45", "1.05"),
            orange("1.95", "2.25")
        ))
        .args(["-pix_fmt", "yuv420p", "-y"])
        .arg(&video)
        .status()
        .unwrap();
    assert!(st.success());
    let size = probe_size(&tools, &video);
    assert_eq!(size, (320, 240));
    // 打码区域在一直是黑的位置：时间窗内每帧都检查，且不该报
    let masks = vec![
        serde_json::json!({"start_ms": 0, "end_ms": 3000, "rect_px": {"x": 200, "y": 150, "w": 60, "h": 40}}),
    ];
    let occlusions = vec![
        serde_json::json!({"segment": 0, "start_ms": 500, "end_ms": 1000, "kind": "occluded", "by": ["其他应用"]}),
    ];

    let s = leak_scan(&tools, &video, size, 10, &masks, &occlusions);
    assert_eq!(s.frames, 30);
    // 帧 3–10（250–1000 ms）按遮挡处理：区间内的橙色不计入泄漏
    assert_eq!(s.occluded_frames, 8, "{s:?}");
    assert_eq!(s.leak_frames, vec![20, 21, 22], "{s:?}");
    assert!(s.leaks.iter().all(|l| l.contains("橙色")), "{s:?}");
    assert_eq!(s.masked_frames, 22, "{s:?}");

    // 对照：同一视频不给遮挡区间，或区间的 kind 不是 occluded（not_frontmost / missing）→ 区间内的橙色也计入
    let other = |kind: &str| {
        vec![
            serde_json::json!({"segment": 0, "start_ms": 500, "end_ms": 1000, "kind": kind, "by": []}),
        ]
    };
    for occ in [vec![], other("not_frontmost"), other("missing")] {
        let s = leak_scan(&tools, &video, size, 10, &masks, &occ);
        assert_eq!(s.occluded_frames, 0, "{occ:?}");
        assert_eq!(
            s.leak_frames,
            vec![5, 6, 7, 8, 9, 10, 20, 21, 22],
            "{occ:?} {s:?}"
        );
    }
}

/// 离线（AC1 / AC2 / D1 / D4）：真实 ffmpeg 按 codebaby 的涂黑计划与打码参数重编码一段合成白画面
/// （lavfi，不碰屏幕，320×240、10 fps、3 s）。用例区间覆盖 [0, 2600] ms，occluded [500, 1000]、
/// not_frontmost [1500, 2000]、missing [2300, 2400]，外扩 100 ms（遮挡区间再加采样周期 250 ms）：
/// 涂黑区间内的帧均值 ≈ 0；区间外（含 not_frontmost 时段）保持白色；时长、帧率、尺寸不变。
/// 没有 ffmpeg / ffprobe 时跳过
#[test]
fn blackout_reencode_blacks_only_planned_spans() {
    use codebaby_core::video::ffmpeg::{self, Encoder};
    use codebaby_core::video::package::{self, SegmentClock};
    use codebaby_core::video::{CaseClock, OcclusionKind, OcclusionWall};
    let Ok(ff) = ffmpeg::locate() else {
        println!("跳过：找不到 ffmpeg");
        return;
    };
    let ffprobe = ff.with_file_name("ffprobe");
    if !ffprobe.is_file() {
        println!("跳过：ffmpeg 旁边没有 ffprobe");
        return;
    }
    let tools = RealTools {
        ffmpeg: ff.clone(),
        ffprobe,
    };
    let encoders = Command::new(&ff)
        .args(["-hide_banner", "-encoders"])
        .output()
        .unwrap();
    let encoders = ffmpeg::parse_encoders(&String::from_utf8_lossy(&encoders.stdout));
    let encoder = if encoders.iter().any(|e| e == "libx264") {
        Encoder::X264
    } else if encoders.iter().any(|e| e == "h264_videotoolbox") {
        Encoder::VideoToolbox
    } else {
        println!("跳过：ffmpeg 没有 libx264 / h264_videotoolbox");
        return;
    };
    let dir = TempDir::new().unwrap();
    let raw = dir.path().join("raw.mp4");
    let st = Command::new(&ff)
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg("color=c=white:s=320x240:r=10:d=3")
        .args(["-pix_fmt", "yuv420p", "-y"])
        .arg(&raw)
        .status()
        .unwrap();
    assert!(st.success());

    const A: u64 = 1_000_000;
    let seg = SegmentClock {
        index: 0,
        anchor_wall_ms: A,
        end_ms: 3_000,
    };
    let occ = |s: u64, e: u64, kind| OcclusionWall {
        start_wall_ms: A + s,
        end_wall_ms: A + e,
        kind,
        by: vec![],
    };
    let blackouts = package::plan_blackouts(
        &[CaseClock {
            steps_started_wall_ms: A,
            ended_wall_ms: A + 2_600,
        }],
        &[
            occ(500, 1_000, OcclusionKind::Occluded),
            occ(1_500, 2_000, OcclusionKind::NotFrontmost),
            occ(2_300, 2_400, OcclusionKind::Missing),
        ],
        &seg,
        100,
    );
    let spans = package::blackout_union(&blackouts);
    assert_eq!(spans, vec![(150, 1_350), (1_950, 3_000)], "{blackouts:?}");
    let out = dir.path().join("process.mp4");
    let args = ffmpeg::mask_args(
        &raw,
        &out,
        &[],
        &ffmpeg::time_span_exprs(&spans, 3_000),
        encoder,
        10,
    );
    let st = Command::new(&ff).args(&args).status().unwrap();
    assert!(st.success(), "{args:?}");

    // D4：尺寸、帧率、帧数不变
    let probe = ffprobe_json(&tools, &out);
    assert_eq!(probe["streams"][0]["avg_frame_rate"], "10/1");
    let size = probe_size(&tools, &out);
    assert_eq!(size, (320, 240));
    let mut means = vec![];
    let frames = scan_frames(&tools, &out, size, |_, px| {
        means.push(px.iter().map(|v| *v as f64).sum::<f64>() / px.len() as f64);
    });
    assert_eq!(frames, 30);
    let mut black = 0;
    let mut kept = 0;
    for (n, mean) in means.iter().enumerate() {
        let t = n as u64 * 100;
        // 边界各让一帧（cfr 重采样时边界帧可能取自相邻输入帧）
        let inside = spans.iter().any(|(a, b)| t > *a && t + 100 <= *b);
        let outside = spans.iter().all(|(a, b)| t + 100 < *a || t > b + 100);
        if inside {
            assert!(*mean < 5.0, "第 {n} 帧（{t} ms）应已涂黑，均值 {mean:.1}");
            black += 1;
        } else if outside {
            assert!(
                *mean > 200.0,
                "第 {n} 帧（{t} ms）应保持原样，均值 {mean:.1}"
            );
            kept += 1;
        }
    }
    // 肯定对照：两类帧都真实存在（not_frontmost 时段 1500–2000 ms 在「保持原样」里）
    assert!(
        black >= 18 && kept >= 5,
        "black={black} kept={kept} {means:?}"
    );
    assert!(means[17] > 200.0, "not_frontmost 时段不涂黑");

    // I-1：场景帧那一遍。对照：不排除时，涂黑边界本身被选成场景帧；排除涂黑时刻（两端各放宽一帧）后，
    // 选出的帧都不在涂黑区间里（真实 ffmpeg 接受分块的 select='not(…)'）
    let scene_times = |exclude: &[String]| -> Vec<u64> {
        let kdir = TempDir::new().unwrap();
        let args = ffmpeg::scene_frame_args(
            &out,
            codebaby_core::video::SCENE_THRESHOLD,
            codebaby_core::video::SCENE_MIN_GAP_MS,
            101,
            (64, 48),
            &kdir.path().join("s-%04d.jpg"),
            exclude,
        );
        // 排除后可能一帧都选不中：ffmpeg 以非零退出，抽帧专用的运行函数按没有输出处理
        let slot = std::sync::atomic::AtomicI32::new(0);
        let log = ffmpeg::run_scene_frames_log_tracked(
            &ff,
            &args,
            std::time::Duration::from_secs(60),
            &slot,
        )
        .unwrap_or_else(|e| panic!("{e:#} {args:?}"));
        ffmpeg::parse_showinfo_times(&log)
    };
    let raw_times = scene_times(&[]);
    assert!(
        raw_times
            .iter()
            .any(|ms| package::frame_blacked(*ms, &spans, 10)),
        "对照：不排除时应选出涂黑边界 {raw_times:?}"
    );
    let exclude =
        ffmpeg::time_span_exprs(&package::widen_spans(&spans, package::frame_ms(10)), 3_000);
    let kept_times = scene_times(&exclude);
    assert!(
        kept_times
            .iter()
            .all(|ms| !package::frame_blacked(*ms, &spans, 10)),
        "排除后仍选出涂黑帧 {kept_times:?}"
    );
}

/// 离线（C-1 / m-6）：120 个互不相接的涂黑区间（每 300 ms 一段 [50, 150]），按块写成多个整帧 drawbox，
/// 真实 ffmpeg 能跑成功（单个 enable 超过 100 项时 ffmpeg 8.1.1 初始化失败）；逐个区间抽查：区间内的帧为黑，
/// 区间之间的帧保持原样。合成白画面 64×48、10 fps、36 s，不碰屏幕。没有 ffmpeg 时跳过
#[test]
fn blackout_reencode_handles_many_spans() {
    use codebaby_core::video::ffmpeg::{self, Encoder};
    use codebaby_core::video::EXPR_TERMS_LIMIT;
    let Ok(ff) = ffmpeg::locate() else {
        println!("跳过：找不到 ffmpeg");
        return;
    };
    let ffprobe = ff.with_file_name("ffprobe");
    if !ffprobe.is_file() {
        println!("跳过：ffmpeg 旁边没有 ffprobe");
        return;
    }
    let tools = RealTools {
        ffmpeg: ff.clone(),
        ffprobe,
    };
    let encoders = Command::new(&ff)
        .args(["-hide_banner", "-encoders"])
        .output()
        .unwrap();
    let encoders = ffmpeg::parse_encoders(&String::from_utf8_lossy(&encoders.stdout));
    let encoder = if encoders.iter().any(|e| e == "libx264") {
        Encoder::X264
    } else if encoders.iter().any(|e| e == "h264_videotoolbox") {
        Encoder::VideoToolbox
    } else {
        println!("跳过：ffmpeg 没有 libx264 / h264_videotoolbox");
        return;
    };
    let dir = TempDir::new().unwrap();
    let raw = dir.path().join("raw.mp4");
    let st = Command::new(&ff)
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg("color=c=white:s=64x48:r=10:d=36")
        .args(["-pix_fmt", "yuv420p", "-y"])
        .arg(&raw)
        .status()
        .unwrap();
    assert!(st.success());
    let spans: Vec<(u64, u64)> = (0..120).map(|i| (i * 300 + 50, i * 300 + 150)).collect();
    let exprs = ffmpeg::time_span_exprs(&spans, 36_000);
    assert!(exprs.len() >= 3, "{}", exprs.len());
    assert!(exprs
        .iter()
        .all(|e| e.split('+').count() <= EXPR_TERMS_LIMIT));
    let out = dir.path().join("process.mp4");
    let args = ffmpeg::mask_args(&raw, &out, &[], &exprs, encoder, 10);
    let o = Command::new(&ff).args(&args).output().unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    let size = probe_size(&tools, &out);
    let mut means = vec![];
    let frames = scan_frames(&tools, &out, size, |_, px| means.push(frame_mean(px)));
    assert_eq!(frames, 360);
    for i in 0..120usize {
        // 帧 3i + 1（300i + 100 ms）在区间内，帧 3i + 2（300i + 200 ms）在区间之间
        let (inside, between) = (means[3 * i + 1], means[3 * i + 2]);
        assert!(inside < 5.0, "区间 {i} 内的帧应为黑，均值 {inside:.1}");
        assert!(
            between > 200.0,
            "区间 {i} 之后的帧应保持原样，均值 {between:.1}"
        );
    }
}

/// 离线：步骤帧那一遍计划 120 帧（超过 ffmpeg 8.1.1 单个表达式 100 项的上限），真实 ffmpeg 一遍全部抽出，
/// 输出顺序与计划一一对应：第 i 个输出文件的 showinfo 时间 = 第 i 个计划帧号 × 帧长。
/// 合成白画面 64×48、10 fps、40 s（lavfi，不碰屏幕）。没有 ffmpeg 时跳过
#[test]
fn step_frames_extract_many_planned_frames() {
    use codebaby_core::video::ffmpeg;
    let Ok(ff) = ffmpeg::locate() else {
        println!("跳过：找不到 ffmpeg");
        return;
    };
    let dir = TempDir::new().unwrap();
    let video = dir.path().join("v.mp4");
    let st = Command::new(&ff)
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg("color=c=white:s=64x48:r=10:d=40")
        .args(["-pix_fmt", "yuv420p", "-y"])
        .arg(&video)
        .status()
        .unwrap();
    assert!(st.success());
    let frames: Vec<u64> = (0..120).map(|i| i * 3).collect();
    let pattern = dir.path().join(".step-%04d.jpg");
    let args = ffmpeg::step_frame_args(&video, &frames, (64, 48), &pattern);
    let slot = std::sync::atomic::AtomicI32::new(0);
    let log = ffmpeg::run_to_completion_log_tracked(
        &ff,
        &args,
        std::time::Duration::from_secs(60),
        &slot,
    )
    .unwrap_or_else(|e| panic!("{e:#}"));
    let files = (1..)
        .map(|i| dir.path().join(format!(".step-{i:04}.jpg")))
        .take_while(|p| p.exists())
        .count();
    assert_eq!(files, 120, "计划 120 帧，抽出 {files} 个文件");
    let times = ffmpeg::parse_showinfo_times(&log);
    let want: Vec<u64> = frames.iter().map(|n| n * 100).collect();
    assert_eq!(times, want, "输出顺序与计划帧号一一对应");
    // 计划上限 KEYFRAME_LIMIT（300）帧同样一遍抽完
    let dir300 = TempDir::new().unwrap();
    let frames: Vec<u64> = (0..codebaby_core::video::KEYFRAME_LIMIT as u64).collect();
    let args = ffmpeg::step_frame_args(
        &video,
        &frames,
        (64, 48),
        &dir300.path().join(".step-%04d.jpg"),
    );
    let log = ffmpeg::run_to_completion_log_tracked(
        &ff,
        &args,
        std::time::Duration::from_secs(60),
        &slot,
    )
    .unwrap_or_else(|e| panic!("{e:#}"));
    let times = ffmpeg::parse_showinfo_times(&log);
    assert_eq!(times, frames.iter().map(|n| n * 100).collect::<Vec<_>>());
}

#[test]
fn keyframe_names_follow_the_contract() {
    assert_eq!(
        parse_frame_name("00004689-c0-s1-end.jpg"),
        Some(FrameName::Step {
            ms: 4689,
            case: 0,
            step: 1,
            end: true
        })
    );
    assert_eq!(
        parse_frame_name("123456789-c2-s10-start-2.jpg"),
        Some(FrameName::Step {
            ms: 123_456_789,
            case: 2,
            step: 10,
            end: false
        })
    );
    assert_eq!(
        parse_frame_name("00005400-scene.jpg"),
        Some(FrameName::Scene { ms: 5400 })
    );
    assert_eq!(
        parse_frame_name("00005400-scene-3.jpg"),
        Some(FrameName::Scene { ms: 5400 })
    );
    for bad in [
        "5400-scene.jpg",
        "00005400-scene.png",
        "00005400-c0-s1-middle.jpg",
        "0000540a-scene.jpg",
        "00005400-c-s1-end.jpg",
    ] {
        assert_eq!(parse_frame_name(bad), None, "{bad}");
    }
}

fn schema(name: &str) -> jsonschema::JSONSchema {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/schema")
        .join(name);
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    jsonschema::JSONSchema::compile(&v).unwrap()
}

fn assert_valid(s: &jsonschema::JSONSchema, v: &Value, what: &str) {
    if let Err(errors) = s.validate(v) {
        let msgs: Vec<String> = errors
            .map(|e| format!("{} at {}", e, e.instance_path))
            .collect();
        panic!("{what} 不符合 schema：{msgs:#?}");
    }
}

/// 两段文本逐字节相同；不同时只显示第一处差异附近（不整段打印产物内容）
fn assert_same(what: &str, rendered: &str, on_disk: &str) {
    if rendered == on_disk {
        return;
    }
    // 按字符（不按字节）定位第一处差异，避免切到多字节字符中间
    let at = rendered
        .chars()
        .zip(on_disk.chars())
        .position(|(a, b)| a != b)
        .unwrap_or(rendered.chars().count().min(on_disk.chars().count()));
    let near = |s: &str| -> String { s.chars().skip(at.saturating_sub(40)).take(80).collect() };
    panic!(
        "{what} 与按 trace + manifest 重新渲染的结果不一致（第 {at} 个字符起）：\n重新渲染：{:?}\n包内文件：{:?}",
        near(rendered),
        near(on_disk)
    );
}

/// 过程包一致性检查（规范第 10 节 1–9 项）。返回 (manifest, trace 各行)
///
/// `text_carries_secret`：这个场景里 secret 是否本来就会走到文本出口（例如填进普通文本框时，步骤标题带填写值）。
/// 为 true 时要求 trace / md / vtt 出现打码标记 `****`（R-214a 的肯定断言）；
/// 为 false 时（例如 secret 只填进密码框，步骤标题不带值）文本出口里本来就没有 secret，
/// 不能要求 `****`，调用方须在同一夹具里另给肯定断言，证明 secret 确实参与了这次运行。
fn check_package(dir: &Path, secrets: &[&str], text_carries_secret: bool) -> (Value, Vec<Value>) {
    use codebaby_core::video::{package, Manifest, TraceEvent};
    let manifest_text = std::fs::read_to_string(dir.join("manifest.json")).unwrap();
    let manifest: Value = serde_json::from_str(&manifest_text).unwrap();
    let trace_text = std::fs::read_to_string(dir.join("trace.jsonl")).unwrap();
    let trace: Vec<Value> = trace_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    // 1. schema 与 format
    assert_valid(
        &schema("process-manifest.schema.json"),
        &manifest,
        "manifest.json",
    );
    let trace_schema = schema("process-trace.schema.json");
    for (i, e) in trace.iter().enumerate() {
        assert_valid(&trace_schema, e, &format!("trace.jsonl 第 {} 行", i + 1));
    }
    assert_eq!(manifest["format"], "codebaby.process/1");
    assert_eq!(trace[0]["format"], "codebaby.process/1");

    // 2. seq、只有首行是 run、run_id、wall_ms 非递减
    let mut last_wall = 0;
    for (i, e) in trace.iter().enumerate() {
        assert_eq!(e["seq"].as_u64(), Some(i as u64), "{e}");
        assert_eq!(e["type"] == "run", i == 0, "{e}");
        if i > 0 {
            let w = e["wall_ms"].as_u64().unwrap();
            assert!(w >= last_wall, "wall_ms 递减：{e}");
            last_wall = w;
        }
    }
    assert_eq!(trace[0]["run_id"], manifest["run"]["id"]);

    // 3. video_ms 与段
    let segments = manifest["segments"].as_array().unwrap();
    for e in &trace[1..] {
        match e["video_ms"].as_u64() {
            Some(v) => {
                let seg = &segments[e["segment"].as_u64().expect("segment 非 null") as usize];
                let anchor = seg["anchor_wall_ms"].as_u64().unwrap();
                assert_eq!(v, e["wall_ms"].as_u64().unwrap() - anchor, "{e}");
                assert!(
                    v >= seg["start_ms"].as_u64().unwrap() && v <= seg["end_ms"].as_u64().unwrap(),
                    "{e}"
                );
            }
            None => {
                assert!(e["segment"].is_null(), "{e}");
                assert_eq!(e["recorded"], false, "{e}");
            }
        }
    }

    // 4. 同一用例内 step 的 video_ms 按 step 升序单调不减
    let mut by_case: std::collections::BTreeMap<u64, Vec<(u64, u64)>> = Default::default();
    for e in trace.iter().filter(|e| e["type"] == "step") {
        if let Some(v) = e["video_ms"].as_u64() {
            by_case
                .entry(e["case"].as_u64().unwrap())
                .or_default()
                .push((e["step"].as_u64().unwrap(), v));
        }
    }
    for steps in by_case.values_mut() {
        steps.sort();
        assert!(steps.windows(2).all(|w| w[0].1 <= w[1].1), "{steps:?}");
    }

    // 5. 视频文件与删除原因恰有一个为 null；没有 .recording.mp4
    let video = &manifest["video"];
    assert_ne!(
        video["file"].is_null(),
        video["removed_reason"].is_null(),
        "{video}"
    );
    if let Some(file) = video["file"].as_str() {
        assert!(dir.join(file).is_file(), "{file}");
    }
    assert!(!dir.join(".recording.mp4").exists());

    // 6. 关键帧：文件存在、计数、文件名契约、前缀时间
    let kf_dir = dir.join("keyframes");
    let on_disk: Vec<String> = std::fs::read_dir(&kf_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let kf = &manifest["keyframes"];
    assert_eq!(kf["count"].as_u64(), Some(on_disk.len() as u64));
    assert!(on_disk.len() as u64 <= kf["limit"].as_u64().unwrap());
    for name in &on_disk {
        assert!(
            parse_frame_name(name).is_some(),
            "关键帧文件名不合契约：{name}"
        );
    }
    let step_row = |case: u64, step: u64| {
        trace
            .iter()
            .find(|e| e["type"] == "step" && e["case"] == case && e["step"] == step)
            .unwrap_or_else(|| panic!("没有 c{case}-s{step} 对应的 step 行"))
    };
    for e in trace.iter().filter(|e| e["type"] == "step") {
        for k in e["keyframes"].as_array().unwrap() {
            let rel = k.as_str().unwrap();
            assert!(dir.join(rel).is_file(), "{rel}");
            let name = rel.strip_prefix("keyframes/").unwrap();
            if let Some(FrameName::Step {
                ms,
                case,
                step,
                end,
            }) = parse_frame_name(name)
            {
                let row = step_row(case, step);
                let v = row["video_ms"].as_u64().unwrap();
                let seg = &segments[row["segment"].as_u64().unwrap() as usize];
                let want = if end {
                    (v + row["duration_ms"].as_u64().unwrap()).min(seg["end_ms"].as_u64().unwrap())
                } else {
                    v
                };
                assert_eq!(ms, want, "{name}");
            }
        }
    }
    for s in kf["scene"].as_array().unwrap() {
        let rel = s["file"].as_str().unwrap();
        assert!(dir.join(rel).is_file(), "{rel}");
        let name = rel.strip_prefix("keyframes/").unwrap();
        assert_eq!(
            parse_frame_name(name),
            Some(FrameName::Scene {
                ms: s["video_ms"].as_u64().unwrap()
            })
        );
    }

    // 7. masks 对应的 step 行 masked = true
    for m in manifest["masks"].as_array().unwrap() {
        let row = step_row(m["case"].as_u64().unwrap(), m["step"].as_u64().unwrap());
        assert_eq!(row["masked"], true, "{m}");
    }

    // 8. 文本产物里没有 secret 原文（否定），且 trace / md / vtt 里有 ****（肯定，证明 secret 确实走到了这些出口）
    let md = std::fs::read_to_string(dir.join("process.md")).unwrap();
    let vtt = std::fs::read_to_string(dir.join("steps.vtt")).unwrap();
    let analyze = std::fs::read_to_string(dir.join("ANALYZE.md")).unwrap();
    for (name, text) in [
        ("trace.jsonl", &trace_text),
        ("process.md", &md),
        ("steps.vtt", &vtt),
        ("manifest.json", &manifest_text),
        ("ANALYZE.md", &analyze),
    ] {
        for s in secrets {
            assert!(!text.contains(s), "{name} 含 secret 原文");
        }
    }
    if !secrets.is_empty() && text_carries_secret {
        for (name, text) in [
            ("trace.jsonl", &trace_text),
            ("process.md", &md),
            ("steps.vtt", &vtt),
        ] {
            assert!(text.contains("****"), "{name} 没有打码标记 ****");
        }
    }

    // 9. ANALYZE.md 与内置模板逐字节相同；process.md / steps.vtt 可由 trace + manifest 逐字节重新渲染
    assert_eq!(analyze, codebaby_core::video::analyze::TEMPLATE);
    let events: Vec<TraceEvent> = trace_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let m: Manifest = serde_json::from_str(&manifest_text).unwrap();
    assert_same(
        "process.md",
        &package::render_markdown(&events, &m, &[], &[]),
        &md,
    );
    assert_same("steps.vtt", &package::render_vtt(&events, &[], &[]), &vtt);
    (manifest, trace)
}

/// 找到唯一一次运行的 `process/` 目录
fn only_process_dir(f: &Fixture) -> PathBuf {
    let dirs = f.process_dirs();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    dirs.into_iter().next().unwrap()
}

/// 报告 JSON 里第一个 Web 用例的 StepRecord 列表
fn report_steps(report: &Value) -> Vec<Value> {
    report["results"][0]["response"]["evidence"]["steps"]
        .as_array()
        .expect("报告里没有步骤证据")
        .clone()
}

const PIN: &str = "PIN-PLAIN-424242";
const PWD: &str = "PWD-PLAIN-777777";
/// 录制期间被遮挡超过录制时长的这个比例，判为环境无效（不计功能失败；泄漏扫描照常硬断言）
const OCCLUSION_LIMIT: f64 = 0.2;
/// 计时色块切换周期（ms）。须大于 2 ×（一帧 + 对齐误差），色块中段的帧才有可断言的颜色
const CLOCK_PERIOD_MS: u64 = 2000;
/// 测试页点击「保存」后横幅显示的毫秒数（页面脚本的定时）
const BANNER_SHOW_MS: u64 = 1500;

/// 测试页（视口 1280×800 内的固定布局，CSS px）：
/// - 品红大色块 1180×300（AC6）；纯黄背景的 PIN 文本框与密码框（AC10）；输入框文字是粗体橙色（#FF8000），
///   页面别处没有橙色，成片里出现橙色像素即明文露出；
/// - 按钮「保存」点击后显示 1.5 s 的全宽绿色横幅「已保存」（AC7）；
/// - 计时色块：按墙钟 `⌊Date.now() / 周期⌋ mod 3` 取红 / 蓝 / 青，切换时刻由页面脚本记下；
///   PIN 框获得焦点时冻结（之后颜色不变），记下冻结时刻。记录写在 `switch-log` 里：
///   `<首次切换墙钟>+<距上次的毫秒>…!<冻结距上次的毫秒>`，由最后一步 `capture` 读回
fn recording_page() -> String {
    format!(
        r##"<!doctype html><html><head><meta charset="utf-8"><title>video e2e</title>
<style>
html,body{{margin:0;background:#fff;font-family:sans-serif}}
#banner{{display:none;position:fixed;left:0;top:0;width:100%;height:110px;background:#00ff00;color:#000;font-size:40px;line-height:110px;text-align:center}}
#clock{{position:absolute;left:420px;top:150px;width:240px;height:200px}}
.field{{position:absolute;left:30px;width:320px;height:56px;font-size:28px;font-weight:bold;color:#ff8000;background:#ffff00;border:0;padding:0 8px}}
label{{position:absolute;left:30px;font-size:18px}}
#save{{position:absolute;left:30px;top:370px;width:160px;height:44px;font-size:20px}}
#block{{position:absolute;left:30px;top:440px;width:1180px;height:300px;background:#ff00ff}}
#log{{position:absolute;left:30px;top:760px;font-size:12px;color:#888}}
</style></head><body>
<div id="banner">已保存</div>
<label for="pin" style="top:128px">PIN</label><input id="pin" class="field" style="top:155px">
<label for="pwd" style="top:228px">密码</label><input id="pwd" type="password" class="field" style="top:255px">
<button id="save">保存</button>
<div id="clock"></div>
<div id="block"></div>
<div id="log" data-testid="switch-log"></div>
<script>
var P={CLOCK_PERIOD_MS},COLORS=['#ff0000','#0000ff','#00ffff'],idx=-1,last=0,frozen=false,out='';
var clock=document.getElementById('clock'),log=document.getElementById('log');
function tick(){{if(frozen)return;var now=Date.now(),i=Math.floor(now/P)%3;if(i!==idx){{clock.style.background=COLORS[i];if(idx>=0){{out+=out?'+'+(now-last):String(now);last=now;log.textContent=out;}}idx=i;}}requestAnimationFrame(tick);}}
tick();
document.getElementById('pin').addEventListener('focus',function(){{if(frozen)return;frozen=true;var now=Date.now();out+='!'+(now-last);log.textContent=out;}});
document.getElementById('save').addEventListener('click',function(){{var b=document.getElementById('banner');b.style.display='block';setTimeout(function(){{b.style.display='none';}},{BANNER_SHOW_MS});}});
</script></body></html>"##
    )
}

/// 读回的切换记录 → (各次切换墙钟, 冻结墙钟)
fn parse_switch_log(detail: &str) -> (Vec<u64>, u64) {
    let log = detail
        .split("switchlog = ")
        .nth(1)
        .unwrap_or_else(|| panic!("没有读回切换记录：{detail}"))
        .trim();
    let (switches, frozen) = log.split_once('!').expect("切换记录缺冻结时刻");
    let mut parts = switches.split('+');
    let mut t: u64 = parts.next().unwrap().parse().unwrap();
    let mut times = vec![t];
    for d in parts {
        t += d.parse::<u64>().unwrap();
        times.push(t);
    }
    (times.clone(), t + frozen.parse::<u64>().unwrap())
}

/// AC6 / AC7 / AC8 / AC10 真机全量断言，外加画面时序验证（Ruling）
#[test]
#[ignore = "真机：需要 macOS、屏幕录制权限、Chrome、ffmpeg / ffprobe"]
fn real_web_recording_package() {
    let Some(tools) = real_tools() else { return };
    let f = Fixture::new(r#"{"version":1,"defaultEnv":"dev"}"#);
    let _guard = KillGuard::new(f.root.path());
    let root = f.root.path();
    std::fs::write(
        root.join("envs/dev.json"),
        serde_json::json!({"vars": {
            "pin": {"value": PIN, "secret": true},
            "pwd": {"value": PWD, "secret": true}
        }})
        .to_string(),
    )
    .unwrap();
    let page = root.join("page.html");
    std::fs::write(&page, recording_page()).unwrap();
    let case = serde_json::json!({
        "name": "录屏端到端",
        "web": {"url": format!("file://{}", page.display()), "steps": [
            {"wait": "4s"},
            {"fill": {"label": "PIN"}, "value": "{{pin}}"},
            {"fill": {"label": "密码"}, "value": "{{pwd}}"},
            {"click": {"role": "button", "name": "保存"}},
            {"waitFor": {"text": "已保存"}},
            {"expect": {"text": "已保存", "state": "hidden"},
             "capture": {"switchlog": {"testId": "switch-log"}}}
        ]}
    });
    std::fs::write(root.join("collections/rec.json"), case.to_string()).unwrap();

    // 诊断（批次运行时设 CODEBABY_E2E_LOG_DIR）：codebaby 把几何事件写进批次目录，检出泄漏时保留，否则删掉
    let log_dir = std::env::var_os("CODEBABY_E2E_LOG_DIR").map(PathBuf::from);
    let geo_log = log_dir
        .as_ref()
        .map(|d| d.join(format!("geometry-{}.jsonl", std::process::id())));
    let envs: Vec<(&str, &Path)> = geo_log
        .iter()
        .map(|p| ("CODEBABY_VIDEO_GEOMETRY_LOG", p.as_path()))
        .collect();
    let out = f.cli_with(
        &["run", "--video", "--report", "json"],
        &tools.ffmpeg,
        &envs,
    );
    let report_text = stdout(&out);
    let err_text = stderr(&out);
    let report: Value = serde_json::from_str(&report_text)
        .unwrap_or_else(|e| panic!("报告不是 JSON：{e}\n{err_text}"));
    let dir = only_process_dir(&f);
    let manifest_text = std::fs::read_to_string(dir.join("manifest.json")).expect("manifest.json");
    let manifest: Value = serde_json::from_str(&manifest_text).unwrap();
    let trace: Vec<Value> = std::fs::read_to_string(dir.join("trace.jsonl"))
        .expect("trace.jsonl")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let steps: Vec<&Value> = trace.iter().filter(|e| e["type"] == "step").collect();
    let records = report_steps(&report);
    let span = records
        .last()
        .map(|r| r["atMs"].as_u64().unwrap_or(0) + r["durationMs"].as_u64().unwrap_or(0))
        .unwrap_or(0);
    let video = dir.join("process.mp4");
    let seg = &manifest["segments"][0];
    let fps = seg["fps"].as_u64().unwrap_or(10).max(1);
    let frame_ms = 1000 / fps;
    let n_of = |video_ms: u64| video_ms * fps / 1000;
    let (w, h) = probe_size(&tools, &video);
    let size = (w, h);
    let video_ms = manifest["video"]["duration_ms"].as_u64().unwrap_or(0);

    // ── 遮挡（环境前提）：完整打印 manifest.occlusions（含遮挡者应用名），覆盖超过录制时长 20% 判为环境无效 ──
    let occlusions = manifest["occlusions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let covered: u64 = occlusions
        .iter()
        .map(|o| {
            o["end_ms"]
                .as_u64()
                .unwrap_or(0)
                .saturating_sub(o["start_ms"].as_u64().unwrap_or(0))
        })
        .sum();
    let coverage = covered as f64 / video_ms.max(1) as f64;
    let env_invalid = coverage > OCCLUSION_LIMIT;
    println!(
        "OCCLUSIONS coverage={coverage:.2} env_invalid={env_invalid} video_ms={video_ms} occlusions={}",
        manifest["occlusions"]
    );

    // ── 1. 逐帧泄漏扫描（最先、硬断言）：任何一帧都没有输入框里的橙色明文；每条打码登记的时间窗内
    //    该帧打码矩形近乎纯黑；所有打码都生效的时段里黄色输入框不可见 ──
    let masks: Vec<Value> = manifest["masks"].as_array().cloned().unwrap_or_default();
    assert!(
        !masks.is_empty(),
        "manifest.masks 为空：没有登记打码，无法做泄漏扫描"
    );
    let ms_of = |m: &Value, k: &str| m[k].as_u64().unwrap();
    let mask_start = masks.iter().map(|m| ms_of(m, "start_ms")).max().unwrap();
    let mask_end = masks.iter().map(|m| ms_of(m, "end_ms")).min().unwrap();
    let scan = leak_scan(&tools, &video, size, fps, &masks, &occlusions);
    let LeakScan {
        frames,
        occluded_frames,
        max_orange,
        max_yellow,
        masked_frames,
        worst_mask,
        leaks,
        leak_frames,
    } = scan;
    // 肯定对照：codebaby 自己的步骤截图里填写后的橙色文字（录屏模式下是圆点）可见，证明橙色判据能抓到输入框文字像素
    let ev_dir = root.join(
        report["results"][0]["response"]["evidence"]["dir"]
            .as_str()
            .expect("报告里有证据目录"),
    );
    let pin_shot = records
        .iter()
        .find(|r| r["action"] == "fill")
        .and_then(|r| r["screenshot"].as_str())
        .expect("PIN 填写步骤有截图");
    let (pw, ph) = probe_size(&tools, &ev_dir.join(pin_shot));
    let control = count(
        &decode_rgb(&tools, &ev_dir.join(pin_shot), "")[..pw * ph * 3],
        is_orange,
    );
    println!(
        "LEAKSCAN frames={frames} occluded_frames={occluded_frames} max_orange={max_orange} mask_frames={masked_frames} worst_mask(mean,sd)=({:.1},{:.1}) max_yellow_in_window={max_yellow} leaks={} control_orange_in_step_screenshot={control}",
        worst_mask.0,
        worst_mask.1,
        leaks.len()
    );
    match (leak_frames.iter().min(), &log_dir) {
        // 检出泄漏：首个泄漏帧与其前一帧缩到 160 宽存为 PNG（只有测试页与测试用 PIN），几何日志保留
        (Some(&first), Some(dir)) => {
            for n in [first.saturating_sub(1), first] {
                let png = dir.join(format!("leak-{}-frame-{n:04}.png", std::process::id()));
                let _ = Command::new(&tools.ffmpeg)
                    .args(["-v", "error", "-i"])
                    .arg(&video)
                    .args([
                        "-vf",
                        &format!("select=eq(n\\,{n}),scale=160:-2"),
                        "-frames:v",
                        "1",
                        "-y",
                    ])
                    .arg(&png)
                    .status();
                println!("LEAK-FRAME saved {}", png.display());
            }
            if let Some(g) = &geo_log {
                println!("GEOMETRY-LOG {}", g.display());
            }
        }
        // 没有泄漏：不落图，几何日志删掉
        _ => {
            if let Some(g) = &geo_log {
                let _ = std::fs::remove_file(g);
            }
        }
    }
    assert!(leaks.is_empty(), "成片露出 secret：{leaks:?}");
    assert!(masked_frames > 0, "打码时间窗内没有帧");
    assert!(
        control >= 50,
        "对照失败：步骤截图里没有橙色明文（{control}）"
    );

    // ── 2. 其余检查：逐项运行、收集结果，最后统一判定（一项不过不掩盖其余数据） ──
    let mut failures: Vec<String> = vec![];
    let mut check = |name: &str, f: &mut dyn FnMut()| {
        if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            let msg = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            println!("CHECK-FAIL {name}: {msg}");
            failures.push(format!("{name}: {msg}"));
        }
    };
    // 计时与色块用缩小帧（320 宽）
    let (sw, sh) = (320usize, (h * 320 / w) / 2 * 2);
    let small = decode_rgb(&tools, &video, &format!("scale={sw}:{sh}"));
    let small_frames: Vec<&[u8]> = small
        .chunks(sw * sh * 3)
        .filter(|c| c.len() == sw * sh * 3)
        .collect();

    check("运行退出码", &mut || {
        assert_eq!(out.status.code(), Some(0), "{err_text}");
    });

    // AC8 + 规范第 10 节；AC10(a) 文本出口（含历史与终端报告）
    check("包一致性与文本出口", &mut || {
        check_package(&dir, &[PIN, PWD], true);
        let history = f.history_files();
        assert_eq!(history.len(), 1);
        let history_text = std::fs::read_to_string(&history[0]).unwrap();
        for text in [&report_text, &history_text, &err_text] {
            assert!(!text.contains(PIN) && !text.contains(PWD));
        }
        assert!(history_text.contains("****"), "历史里的填写步骤应显示 ****");
    });

    // AC6：可播放、参数、时长、画面是 Chrome 页面
    check("AC6", &mut || {
        let mvhd_ms = codebaby_core::video::mp4::duration_ms(&video).expect("moov 完整");
        let probe = ffprobe_json(&tools, &video);
        let s = &probe["streams"][0];
        assert_eq!(s["codec_name"], "h264");
        assert_eq!(s["pix_fmt"], "yuv420p");
        assert_eq!(s["avg_frame_rate"], format!("{fps}/1"));
        assert_eq!(fps, 10, "缺省 fps");
        assert!(w <= 1280 && w % 2 == 0 && h % 2 == 0, "{w}×{h}");
        assert_eq!(
            (w as u64, h as u64),
            (
                seg["width"].as_u64().unwrap(),
                seg["height"].as_u64().unwrap()
            )
        );
        let probe_ms = (probe["format"]["duration"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
            * 1000.0)
            .round() as u64;
        // 用例中段：取最长那一步（静候 4 s，期间没有截图）的中点，画面里品红占比 ≥ 15%
        let wait = steps.iter().find(|e| e["action"] == "wait").unwrap();
        let mid_ms = wait["video_ms"].as_u64().unwrap() + wait["duration_ms"].as_u64().unwrap() / 2;
        let mid = frame_at(&tools, &video, n_of(mid_ms), size);
        let magenta = count(&mid, is_magenta) as f64 / (w * h) as f64;
        // 录像只裁页面内容区（项目视口 1280×800），不含标签栏和地址栏：宽高比等于视口
        // （裁整个窗口时约 1280×887）。品红块 1180×300 占内容区约 35%，阈值 15% 不变（只更宽松）
        assert!(
            (h as f64 / w as f64 - 800.0 / 1280.0).abs() < 0.01,
            "成片 {w}×{h} 不是视口的宽高比：裁进了标签栏 / 地址栏？"
        );
        println!("AC6 duration ffprobe={probe_ms} mvhd={mvhd_ms} span={span} diff={} size={w}x{h} magenta@{mid_ms}={magenta:.3}", probe_ms.abs_diff(span));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".recording"))
            .collect();
        assert!(leftovers.is_empty());
        assert!(magenta >= 0.15, "品红占比 {magenta:.3}");
        assert!(
            probe_ms.abs_diff(span) <= 1000,
            "ffprobe 时长 {probe_ms} 与步骤跨度 {span} 相差超过 1 s"
        );
    });

    // 画面时序验证（Ruling）：先打印实测数据，再断言
    check("时序", &mut || {
        let anchor = seg["anchor_wall_ms"].as_u64().unwrap();
        assert_eq!(seg["alignment"]["method"], "stop_minus_duration", "{seg}");
        let error_ms = seg["alignment"]["error_ms"].as_u64().unwrap();
        let tol = frame_ms + error_ms;
        let detail = records
            .iter()
            .find(|r| r["action"] == "expect")
            .and_then(|r| r["detail"].as_str())
            .unwrap_or_default()
            .to_string();
        let (switches, frozen_at) = parse_switch_log(&detail);
        for (i, t) in switches.iter().enumerate() {
            // 页面按墙钟周期切换：记录的时刻应紧跟在周期边界之后（rAF 一帧之内，留 100 ms 余量）
            assert!(t % CLOCK_PERIOD_MS < 100, "第 {i} 次切换 {t} 不在周期边界");
        }
        let color_at = |wall: u64| -> usize {
            let t = wall.min(frozen_at);
            ((t / CLOCK_PERIOD_MS) % 3) as usize
        };
        // 1) 从颜色切换帧反推真实零点：第 n 帧首次出现新颜色 ⇒ 零点 ∈ (切换 − n·帧, 切换 − (n−1)·帧]
        let (mut lo, mut hi) = (0u64, u64::MAX);
        let mut measured = vec![];
        // 每帧计时色块颜色：r / b / c，没画出来为 .
        let strip: String = small_frames
            .iter()
            .map(|fr| match clock_color(fr) {
                Some(0) => 'r',
                Some(1) => 'b',
                Some(2) => 'c',
                _ => '.',
            })
            .collect();
        println!("TIMING frames {strip}");
        for &sw_wall in &switches {
            // 切换前一个容差处起找；那里必须已经看得到旧颜色（页面还没画出来时的切换无法观测，跳过）
            let Some(from) = (sw_wall.saturating_sub(tol)).checked_sub(anchor) else {
                continue;
            };
            let n0 = (from / frame_ms) as usize;
            let period = (sw_wall / CLOCK_PERIOD_MS) as usize;
            let (old, new) = ((period + 2) % 3, period % 3);
            if n0 >= small_frames.len() || clock_color(small_frames[n0]) != Some(old) {
                continue;
            }
            let Some(n) =
                (n0..small_frames.len()).find(|&n| clock_color(small_frames[n]) == Some(new))
            else {
                panic!("视频里找不到这次颜色切换（{sw_wall}）");
            };
            let n = n as u64;
            let (a, b) = (sw_wall - n * frame_ms, sw_wall - (n - 1) * frame_ms);
            lo = lo.max(a);
            hi = hi.min(b);
            measured.push((sw_wall - anchor, n));
        }
        let d = error_ms - frame_ms;
        println!(
            "TIMING anchor(stop_minus_duration)={anchor} error_ms={error_ms} tol={tol} switches(video_ms by anchor, first new-color frame)={measured:?} true_zero∈({lo}, {hi}] → true−anchor ∈ ({}, {}]；first_progress 锚点 = anchor ± {d}（符号不可从产物得知）",
            lo as i64 - anchor as i64,
            hi as i64 - anchor as i64
        );
        assert!(!measured.is_empty(), "录到的时段里没有颜色切换");
        assert!(lo < hi, "各次切换反推的零点区间不相交：({lo}, {hi}]");
        assert!(
            anchor + tol >= lo && anchor <= hi + tol,
            "实测零点区间 ({lo}, {hi}] 与锚点 {anchor} 相差超过容差 {tol}"
        );
        // 2) 每个录到的步骤按 trace 的 video_ms 取帧；3) 整段逐帧。离切换 / 冻结时刻不足容差、色块没画出来的不断言
        let events: Vec<u64> = switches.iter().copied().chain([frozen_at]).collect();
        let near = |wall: u64| wall < switches[0] || events.iter().any(|e| e.abs_diff(wall) < tol);
        let mut asserted = 0;
        for st in &steps {
            let (wall, v) = (
                st["wall_ms"].as_u64().unwrap(),
                st["video_ms"].as_u64().unwrap(),
            );
            if near(wall) {
                continue;
            }
            let Some(got) = small_frames
                .get(n_of(v) as usize)
                .and_then(|f| clock_color(f))
            else {
                continue;
            };
            assert_eq!(
                CLOCK_COLORS[got],
                CLOCK_COLORS[color_at(wall)],
                "步骤 {} 的帧颜色与墙钟不符（video_ms {v}）",
                st["step"]
            );
            asserted += 1;
        }
        let mut frames_checked = 0;
        for (n, fr) in small_frames.iter().enumerate() {
            let wall = anchor + n as u64 * frame_ms;
            if near(wall) {
                continue;
            }
            if let Some(got) = clock_color(fr) {
                assert_eq!(
                    CLOCK_COLORS[got],
                    CLOCK_COLORS[color_at(wall)],
                    "第 {n} 帧颜色与墙钟不符"
                );
                frames_checked += 1;
            }
        }
        println!("TIMING 断言步骤 {asserted} 个、逐帧 {frames_checked} 帧");
        assert!(
            asserted >= 1 && frames_checked >= 20,
            "可断言的样本太少（release 下步骤更快，冻结后离切换点足够远的步骤常只有 1 个）"
        );
    });

    // AC7：时间对齐
    check("AC7 对齐", &mut || {
        assert_eq!(steps.len(), records.len(), "trace 步骤数 = StepRecord 数");
        let mut prev = 0;
        for (st, rec) in steps.iter().zip(&records) {
            let v = st["video_ms"]
                .as_u64()
                .expect("录到的 Web 步骤 video_ms 非空");
            assert!(v >= prev, "video_ms 单调不减");
            prev = v;
            assert_eq!(st["recorded"], true);
            assert_eq!(st["step"], rec["index"]);
            assert_eq!(
                rec["videoMs"].as_u64(),
                Some(v),
                "报告 StepRecord.videoMs = trace.video_ms"
            );
        }
        let history = f.history_files();
        let hist: Value =
            serde_json::from_str(&std::fs::read_to_string(&history[0]).unwrap()).unwrap();
        for (st, rec) in steps.iter().zip(report_steps(&hist)) {
            assert_eq!(rec["videoMs"], st["video_ms"]);
        }
        let first_v = steps[0]["video_ms"].as_u64().unwrap();
        let last_v = steps.last().unwrap()["video_ms"].as_u64().unwrap();
        assert!(
            last_v - first_v + 1000 >= span,
            "{first_v}..{last_v} vs {span}"
        );
        let md = std::fs::read_to_string(dir.join("process.md")).unwrap();
        let vtt = std::fs::read_to_string(dir.join("steps.vtt")).unwrap();
        for st in &steps {
            let v = st["video_ms"].as_u64().unwrap();
            assert!(
                md.contains(&format!("| {} |", md_time(v))),
                "md 缺 {}",
                md_time(v)
            );
            assert!(
                vtt.contains(&format!("{} --> ", vtt_time(v))),
                "vtt 缺 {}",
                vtt_time(v)
            );
        }
    });

    // AC10(b)：按 SPEC 抽的两帧 + fill 之前的肯定对照
    check("AC10 两帧", &mut || {
        let fills: Vec<&&Value> = steps.iter().filter(|e| e["action"] == "fill").collect();
        assert_eq!(fills.len(), 2);
        for st in &fills {
            assert_eq!(st["masked"], true);
            assert!(
                masks
                    .iter()
                    .any(|m| m["step"] == st["step"] && m["case"] == st["case"]),
                "manifest.masks 缺 fill 步骤 {}",
                st["step"]
            );
        }
        let first_mask = masks.iter().map(|m| ms_of(m, "start_ms")).min().unwrap();
        let wait = steps.iter().find(|e| e["action"] == "wait").unwrap();
        let mid_ms = wait["video_ms"].as_u64().unwrap() + wait["duration_ms"].as_u64().unwrap() / 2;
        assert!(
            mid_ms + frame_ms < first_mask,
            "中段帧 {mid_ms} 应早于打码 {first_mask}"
        );
        let mid = frame_at(&tools, &video, n_of(mid_ms), size);
        let yellow_before = count(&mid, is_yellow);
        let before_stats: Vec<(f64, f64)> = masks
            .iter()
            .map(|m| region_stats(&mid, w, &m["rect_px"]))
            .collect();
        let at = |action: &str| {
            steps.iter().find(|e| e["action"] == action).unwrap()["video_ms"]
                .as_u64()
                .unwrap()
        };
        let mut after = vec![];
        for v in [at("click"), at("expect")] {
            assert!(
                v >= mask_start && v <= mask_end,
                "{v} 不在打码时间窗 [{mask_start}, {mask_end}]"
            );
            let fr = frame_at(&tools, &video, n_of(v), size);
            let stats: Vec<(f64, f64)> = masks
                .iter()
                .map(|m| region_stats(&fr, w, &m["rect_px"]))
                .collect();
            after.push((v, count(&fr, is_yellow), stats));
        }
        println!(
            "AC10 yellow_before={yellow_before} mask_regions_before={before_stats:?} after={after:?}"
        );
        assert!(yellow_before >= 2000);
        assert!(before_stats.iter().all(|(mean, _)| *mean > 100.0));
        for (v, yellow, stats) in &after {
            assert!(*yellow <= 50, "{v}: 黄色像素 {yellow}");
            for (mean, sd) in stats {
                assert!(
                    *mean < 20.0 && *sd < 10.0,
                    "{v}: 打码区域 均值 {mean:.1} 标准差 {sd:.1}"
                );
            }
        }
    });

    // AC1 / AC4：用例外整帧涂黑、用例中段不黑、关键帧不全黑且不在涂黑区间
    check("涂黑", &mut || {
        check_blackouts(&tools, &dir, &manifest, &steps);
    });

    // 关键帧长边 ≤ maxWidth
    check("关键帧尺寸", &mut || {
        for e in std::fs::read_dir(dir.join("keyframes")).unwrap().flatten() {
            let (kw, kh) = probe_size(&tools, &e.path());
            assert!(kw.max(kh) <= 1280, "{:?}", e.file_name());
        }
    });

    // AC7：短暂横幅出现在场景变化关键帧里，且在点击之后 2500 ms 内。只在没有涂黑的时段判定：
    // 横幅显示期间（点击后 1500 ms，页面脚本的定时）有任一帧落在涂黑区间时，没命中记为「不可判定」，不算失败
    check("横幅", &mut || {
        let click_v = steps.iter().find(|e| e["action"] == "click").unwrap()["video_ms"]
            .as_u64()
            .unwrap();
        let mut scenes = vec![];
        for e in std::fs::read_dir(dir.join("keyframes")).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(FrameName::Scene { ms }) = parse_frame_name(&name) {
                let (kw, kh) = probe_size(&tools, &e.path());
                let px = decode_rgb(&tools, &e.path(), "");
                scenes.push((ms, count(&px[..kw * kh * 3], is_green)));
            }
        }
        scenes.sort();
        let banner: Vec<u64> = small_frames
            .iter()
            .enumerate()
            .filter(|(_, fr)| count(fr, is_green) >= 2000)
            .map(|(n, _)| n as u64 * frame_ms)
            .collect();
        let hit = scenes
            .iter()
            .any(|(ms, green)| *green >= 20_000 && *ms >= click_v && *ms <= click_v + 2500);
        let spans = blackout_spans(&manifest);
        let banner_blacked: Vec<u64> = (click_v..=click_v + BANNER_SHOW_MS)
            .step_by(frame_ms as usize)
            .filter(|t| package::frame_blacked(*t, &spans, fps as u32))
            .collect();
        println!(
            "BANNER hit={hit} click_video_ms={click_v} scene_keyframes(video_ms, green_px)={scenes:?} banner_visible_frames(video_ms)={:?}..{:?} banner_blacked(video_ms)={:?}..{:?}",
            banner.first(),
            banner.last(),
            banner_blacked.first(),
            banner_blacked.last()
        );
        if !hit && !banner_blacked.is_empty() {
            println!("BANNER 不可判定：横幅显示时段落在涂黑区间 {spans:?}，不计失败");
            return;
        }
        assert!(hit, "没有含绿色横幅、且在点击后 2500 ms 内的场景关键帧");
    });

    println!(
        "RESULT leaks=0 env_invalid={env_invalid} coverage={coverage:.2} failures={}",
        failures.len()
    );
    if env_invalid {
        // 环境无效：泄漏扫描已通过（硬断言），其余检查的失败不计为功能失败
        println!(
            "ENV-INVALID 录制期间被遮挡 {:.0}%（> {:.0}%），其余检查不计：{failures:?}",
            coverage * 100.0,
            OCCLUSION_LIMIT * 100.0
        );
        return;
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// `manifest.blackouts` 的 (start_ms, end_ms) 列表
fn blackout_spans(manifest: &Value) -> Vec<(u64, u64)> {
    manifest["blackouts"]
        .as_array()
        .expect("manifest.blackouts")
        .iter()
        .map(|b| {
            (
                b["start_ms"].as_u64().unwrap(),
                b["end_ms"].as_u64().unwrap(),
            )
        })
        .collect()
}

/// 帧的 RGB 全通道均值
fn frame_mean(px: &[u8]) -> f64 {
    px.iter().map(|v| *v as f64).sum::<f64>() / px.len().max(1) as f64
}

/// AC1 / AC4 真机断言：第一个用例开始前与最后 300 ms 的帧都在 `manifest.blackouts` 里且均值接近 0（黑）；
/// 肯定对照：第一个步骤（静候）中段的帧不在涂黑区间、也不是黑的。关键帧没有全黑的，
/// 帧时刻（按帧号，两端各放宽一帧）都不落在涂黑区间
fn check_blackouts(tools: &RealTools, dir: &Path, manifest: &Value, steps: &[&Value]) {
    let video = dir.join("process.mp4");
    let size = probe_size(tools, &video);
    let seg = &manifest["segments"][0];
    let fps = seg["fps"].as_u64().unwrap().max(1);
    let end_ms = seg["end_ms"].as_u64().unwrap();
    let spans = blackout_spans(manifest);
    println!("BLACKOUTS {}", manifest["blackouts"]);
    let covered = |t: u64| spans.iter().any(|(a, b)| *a <= t && t <= *b);
    let first_v = steps[0]["video_ms"].as_u64().unwrap();
    let wait = steps.iter().find(|e| e["action"] == "wait").unwrap();
    let mid_ms = wait["video_ms"].as_u64().unwrap() + wait["duration_ms"].as_u64().unwrap() / 2;
    let (mut head, mut tail, mut mid) = (0, 0, None);
    scan_frames(tools, &video, size, |n, px| {
        let t = n * 1000 / fps;
        let mean = frame_mean(px);
        if t < first_v || t + 300 >= end_ms {
            assert!(
                covered(t),
                "第 {n} 帧（{t} ms）在用例之外却不在涂黑区间 {spans:?}"
            );
            assert!(mean < 8.0, "第 {n} 帧（{t} ms）应已涂黑，均值 {mean:.1}");
            if t < first_v {
                head += 1;
            } else {
                tail += 1;
            }
        }
        if n == mid_ms * fps / 1000 {
            mid = Some((t, mean));
        }
    });
    println!("BLACKOUT head_frames={head} tail_frames={tail} mid(t, mean)={mid:?}");
    assert!(tail >= 1, "最后 300 ms 没有帧");
    let (t, mean) = mid.expect("用例中段帧");
    assert!(!covered(t), "用例中段 {t} ms 不应涂黑：{spans:?}");
    assert!(mean > 50.0, "用例中段帧是黑的（均值 {mean:.1}）");
    let blacked = |ms: u64| package::frame_blacked(ms, &spans, fps as u32);
    for e in std::fs::read_dir(dir.join("keyframes")).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ms = match parse_frame_name(&name) {
            Some(FrameName::Step { ms, .. }) | Some(FrameName::Scene { ms }) => ms,
            None => panic!("关键帧文件名不合契约：{name}"),
        };
        let frame_ms = ms * fps / 1000 * 1000 / fps;
        assert!(!blacked(frame_ms), "关键帧 {name} 落在涂黑区间 {spans:?}");
        let (kw, kh) = probe_size(tools, &e.path());
        let mean = frame_mean(&decode_rgb(tools, &e.path(), "")[..kw * kh * 3]);
        assert!(mean >= 8.0, "关键帧 {name} 全黑（均值 {mean:.1}）");
    }
}

/// 登录页：账号框（灰字）+ 纯黄背景、粗体橙色文字的密码框（页面别处没有橙色），提交后 300 ms 由脚本跳到
/// 欢迎页（不用 GET 提交：明文会进地址栏）。欢迎页是白底黑字，没有黄色与橙色
fn login_pages(root: &Path) -> PathBuf {
    let login = root.join("login.html");
    std::fs::write(
        &login,
        r##"<!doctype html><html><head><meta charset="utf-8"><title>login e2e</title>
<style>
html,body{margin:0;background:#fff;font-family:sans-serif}
label{position:absolute;left:30px;font-size:18px}
#user{position:absolute;left:30px;top:155px;width:320px;height:56px;font-size:28px;color:#333;background:#fff;border:1px solid #999;padding:0 8px}
#pwd{position:absolute;left:30px;top:255px;width:320px;height:56px;font-size:28px;font-weight:bold;color:#ff8000;background:#ffff00;border:0;padding:0 8px}
#go{position:absolute;left:30px;top:340px;width:160px;height:44px;font-size:20px}
</style></head><body>
<form id="login" autocomplete="on">
<label for="user" style="top:128px">账号</label><input id="user" name="username" autocomplete="username">
<label for="pwd" style="top:228px">密码</label><input id="pwd" name="password" type="password" autocomplete="current-password">
<button id="go" type="submit">登录</button>
</form>
<script>
document.getElementById('login').addEventListener('submit',function(e){e.preventDefault();setTimeout(function(){location.href='home.html';},300);});
</script></body></html>"##,
    )
    .unwrap();
    std::fs::write(
        root.join("home.html"),
        r#"<!doctype html><html><head><meta charset="utf-8"><title>home e2e</title>
<style>html,body{margin:0;background:#fff;color:#000;font-family:sans-serif}h1{margin:120px 30px;font-size:40px}</style>
</head><body><h1>欢迎回来</h1></body></html>"#,
    )
    .unwrap();
    login
}

/// 最终审查 m15：填写密码后提交表单、页面跳转。跳转后旧输入框不再绘制，不能因此判 mask_failed；
/// Chrome 可能在跳转后弹出「保存密码？」气泡，它若被当成窗口外框变化，视频也会被误删。
/// 断言：视频保留（`video.file` = process.mp4、`removed_reason` 为 null）、全片泄漏为 0、包一致。
/// 只编译不在自动化里跑，留给真机补验（CODEBABY_E2E_LOG_DIR 用法同 real_web_recording_package）
#[test]
#[ignore = "真机：需要 macOS、屏幕录制权限、Chrome、ffmpeg / ffprobe"]
fn real_password_submit_then_navigate_keeps_video() {
    let Some(tools) = real_tools() else { return };
    let f = Fixture::new(r#"{"version":1,"defaultEnv":"dev"}"#);
    let _guard = KillGuard::new(f.root.path());
    let root = f.root.path();
    std::fs::write(
        root.join("envs/dev.json"),
        serde_json::json!({"vars": {"pwd": {"value": PWD, "secret": true}}}).to_string(),
    )
    .unwrap();
    let login = login_pages(root);
    let case = serde_json::json!({
        "name": "登录后跳转",
        "web": {"url": format!("file://{}", login.display()), "steps": [
            {"fill": {"label": "账号"}, "value": "demo-user"},
            {"fill": {"label": "密码"}, "value": "{{pwd}}"},
            {"click": {"role": "button", "name": "登录"}},
            {"waitFor": {"text": "欢迎回来"}},
            // 留出时间让「保存密码？」气泡（如果会弹）出现并被录到
            {"wait": "3s"}
        ]}
    });
    std::fs::write(root.join("collections/login.json"), case.to_string()).unwrap();

    let log_dir = std::env::var_os("CODEBABY_E2E_LOG_DIR").map(PathBuf::from);
    let geo_log = log_dir
        .as_ref()
        .map(|d| d.join(format!("geometry-login-{}.jsonl", std::process::id())));
    let envs: Vec<(&str, &Path)> = geo_log
        .iter()
        .map(|p| ("CODEBABY_VIDEO_GEOMETRY_LOG", p.as_path()))
        .collect();
    let out = f.cli_with(
        &["run", "--video", "--report", "json"],
        &tools.ffmpeg,
        &envs,
    );
    let report_text = stdout(&out);
    let err_text = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err_text}");
    let report: Value = serde_json::from_str(&report_text)
        .unwrap_or_else(|e| panic!("报告不是 JSON：{e}\n{err_text}"));
    let dir = only_process_dir(&f);
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    println!(
        "LOGIN video={} occlusions={} notes={}",
        manifest["video"], manifest["occlusions"], manifest["notes"]
    );
    if let Some(g) = &geo_log {
        println!("GEOMETRY-LOG {}", g.display());
    }

    // 1. 跳转后视频没有被误删
    assert_eq!(
        manifest["video"]["removed_reason"],
        Value::Null,
        "视频被删（若为 mask_failed，看 notes 与几何日志里的 track_failed / window_move：是否把跳转或密码保存气泡当成了位置无法界定）"
    );
    assert_eq!(manifest["video"]["file"], "process.mp4");
    let video = dir.join("process.mp4");
    assert!(video.is_file());

    // 2. 全片泄漏为 0（被遮挡的帧不计，见 leak_scan）
    let masks: Vec<Value> = manifest["masks"].as_array().cloned().unwrap_or_default();
    assert!(
        !masks.is_empty(),
        "manifest.masks 为空：密码框没有登记打码，无法做泄漏扫描"
    );
    let occlusions = manifest["occlusions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let fps = manifest["segments"][0]["fps"].as_u64().unwrap_or(10).max(1);
    let size = probe_size(&tools, &video);
    let scan = leak_scan(&tools, &video, size, fps, &masks, &occlusions);
    // 肯定对照：密码填写步骤的截图里，输入框的橙色文字（圆点）可见，证明橙色判据能抓到输入框文字像素
    let records = report_steps(&report);
    let ev_dir = root.join(
        report["results"][0]["response"]["evidence"]["dir"]
            .as_str()
            .expect("报告里有证据目录"),
    );
    let pwd_shot = records
        .iter()
        .filter(|r| r["action"] == "fill")
        .nth(1)
        .and_then(|r| r["screenshot"].as_str())
        .expect("密码填写步骤有截图");
    let (pw, ph) = probe_size(&tools, &ev_dir.join(pwd_shot));
    let control = count(
        &decode_rgb(&tools, &ev_dir.join(pwd_shot), "")[..pw * ph * 3],
        is_orange,
    );
    println!(
        "LEAKSCAN frames={} occluded_frames={} max_orange={} mask_frames={} max_yellow_in_window={} leaks={} control_orange_in_step_screenshot={control}",
        scan.frames,
        scan.occluded_frames,
        scan.max_orange,
        scan.masked_frames,
        scan.max_yellow,
        scan.leaks.len()
    );
    assert!(scan.leaks.is_empty(), "成片露出密码：{:?}", scan.leaks);
    assert!(scan.masked_frames > 0, "打码时间窗内没有帧");
    assert!(
        control >= 50,
        "对照失败：步骤截图里没有橙色文字（{control}）"
    );

    // 3. 包一致（文本出口不含密码原文），跳转后的步骤仍在视频时间轴上。
    // 密码只填进密码框，步骤标题不带填写值，文本出口本来就不会出现 secret，所以不要求 ****；
    // 肯定断言改为：这次运行确实登记了 secret——manifest 有打码区域，且有 fill 步骤被标为 masked
    let (manifest, trace) = check_package(&dir, &[PWD], false);
    assert!(
        !manifest["masks"].as_array().unwrap().is_empty(),
        "对照失败：密码填写没有登记打码区域"
    );
    assert!(
        trace
            .iter()
            .any(|e| e["type"] == "step" && e["action"] == "fill" && e["masked"] == true),
        "对照失败：没有 fill 步骤被标为 masked"
    );
    for e in trace.iter().filter(|e| e["type"] == "step") {
        assert_eq!(e["recorded"], true, "{e}");
    }
    if let Some(g) = &geo_log {
        let _ = std::fs::remove_file(g);
    }
}

/// AC14：录制中对 codebaby 发 SIGINT → 10 s 内以 130 退出、不残留 ffmpeg、视频可解析
#[test]
#[ignore = "真机：需要 macOS、屏幕录制权限、Chrome、ffmpeg / ffprobe"]
fn real_ctrl_c_finalizes_recording() {
    let Some(tools) = real_tools() else { return };
    ctrl_c_during_recording(
        &tools,
        r#"<!doctype html><html><body style="margin:0"><div style="width:1180px;height:600px;background:#ff00ff"></div></body></html>"#,
        serde_json::json!([{"wait": "20s"}]),
    );
}

/// AC14 / D11：页面卡死（主线程死循环）时运行收不了尾，CLI 中断回调 2 s 宽限后直接退出——
/// 退出前必须由 `shutdown_active` 停掉同组的 ffmpeg（只对 codebaby 发信号时它收不到），否则它会作为孤儿继续录屏
#[test]
#[ignore = "真机：需要 macOS、屏幕录制权限、Chrome、ffmpeg / ffprobe"]
fn real_ctrl_c_with_hung_page_still_stops_ffmpeg() {
    let Some(tools) = real_tools() else { return };
    ctrl_c_during_recording(
        &tools,
        r#"<!doctype html><html><body style="margin:0"><button style="font-size:40px" onclick="setTimeout(function(){for(;;){}},200)">卡住</button><div style="width:1180px;height:600px;background:#ff00ff"></div></body></html>"#,
        serde_json::json!([{"click": {"role": "button", "name": "卡住"}}, {"wait": "20s"}]),
    );
}

/// 把 codebaby 的 stdout / stderr 文本日志打印到测试输出（批次脚本把测试输出存进批次目录），
/// 并在设了 `CODEBABY_E2E_LOG_DIR` 时另存一份；返回日志内容
fn dump_codebaby_log(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    println!("CODEBABY-LOG-BEGIN\n{text}\nCODEBABY-LOG-END");
    if let Some(dir) = std::env::var_os("CODEBABY_E2E_LOG_DIR") {
        let name = format!("codebaby-{}.log", std::process::id());
        let _ = std::fs::write(Path::new(&dir).join(name), &text);
    }
    text
}

/// 起一个录屏运行，录制开始且距启动 ≥ 3 s 后只对 codebaby 进程发 SIGINT（不发给进程组，模拟 `kill -INT`）
fn ctrl_c_during_recording(tools: &RealTools, page_html: &str, steps: Value) {
    use std::time::{Duration, Instant};
    let f = Fixture::new(r#"{"version":1}"#);
    let mut guard = KillGuard::new(f.root.path());
    let root = f.root.path();
    let page = root.join("page.html");
    std::fs::write(&page, page_html).unwrap();
    let case = serde_json::json!({
        "name": "中断",
        "web": {"url": format!("file://{}", page.display()), "steps": steps}
    });
    std::fs::write(root.join("collections/wait.json"), case.to_string()).unwrap();
    let log = std::fs::File::create(f.scratch.path().join("out.log")).unwrap();
    let mut child = Command::new(BIN)
        .args(["run", "--video"])
        .current_dir(root)
        .env("CODEBABY_HOME", f.home.path())
        .env("CODEBABY_FFMPEG", &tools.ffmpeg)
        .env_remove("CODEBABY_BROWSER_URL")
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    // codebaby 被直接 exit 时它起的 Chrome 也要收掉（用户数据目录名含 codebaby 的 pid）
    guard
        .extra
        .push(format!("codebaby-browser-{}-", child.id()));

    // 3 s 后发 SIGINT；录制若还没开始（Chrome 冷启动慢）就再等它开始，保证中断落在录制中
    std::thread::sleep(Duration::from_secs(3));
    let raw_of = || {
        std::fs::read_dir(root.join(".codebaby/runs"))
            .ok()?
            .flatten()
            .map(|e| e.path().join("process"))
            .find(|p| p.join(".recording.mp4").exists())
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let process_dir = loop {
        if let Some(p) = raw_of() {
            break p;
        }
        assert!(Instant::now() < deadline, "15 s 内没有开始录制");
        std::thread::sleep(Duration::from_millis(100));
    };
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none(), "codebaby 不应提前退出");
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let sent = Instant::now();
    let code = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s.code();
        }
        if sent.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            dump_codebaby_log(&f.scratch.path().join("out.log"));
            panic!("SIGINT 后 10 s 内没有退出");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let waited = sent.elapsed();
    // ffmpeg 命令行里的输出路径相对项目根（./.codebaby/runs/<id>/process/.recording.mp4）
    let rel = process_dir
        .strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let leftover = pgrep(&rel);
    let out = dump_codebaby_log(&f.scratch.path().join("out.log"));
    println!(
        "CTRL-C exit={code:?} after={waited:?} leftover_ffmpeg={} files={:?}",
        !leftover.is_empty(),
        std::fs::read_dir(&process_dir)
            .map(|rd| rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>())
            .unwrap_or_default()
    );
    assert_eq!(code, Some(130), "{out}");
    assert!(leftover.is_empty(), "残留进程：{leftover}");
    let video = process_dir.join("process.mp4");
    let ms = codebaby_core::video::mp4::duration_ms(&video).expect("视频完整可解析");
    assert!(ms > 0);
    assert!(!process_dir.join(".recording.mp4").exists());
}
