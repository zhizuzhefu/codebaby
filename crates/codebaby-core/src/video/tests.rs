use super::*;
use jsonschema::JSONSchema;
use serde_json::Value;

const TRACE_SCHEMA: &str = include_str!("../../../../docs/schema/process-trace.schema.json");
const MANIFEST_SCHEMA: &str = include_str!("../../../../docs/schema/process-manifest.schema.json");
const ANALYSIS_SCHEMA: &str = include_str!("../../../../docs/schema/process-analysis.schema.json");

fn compile(text: &str) -> JSONSchema {
    let v: Value = serde_json::from_str(text).unwrap();
    JSONSchema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .compile(&v)
        .unwrap()
}

fn sample_trace() -> Vec<TraceEvent> {
    vec![
        TraceEvent::Run {
            seq: 0,
            format: FORMAT.into(),
            run_id: "20260101-000000".into(),
            codebaby_version: "0.6.1".into(),
            env: "dev".into(),
            command: "codebaby run --video".into(),
            source: "cli".into(),
            started_wall_ms: 1_000,
            finished_wall_ms: 9_000,
            cancelled: false,
        },
        TraceEvent::Case {
            seq: 1,
            side: Side::Http,
            recorded: false,
            case: 0,
            file: "collections/a.json".into(),
            name: "查询".into(),
            status: TraceStatus::Passed,
            wall_ms: 1_100,
            duration_ms: 40,
            estimated: true,
            video_ms: None,
            segment: None,
            detail: None,
            request: Some(TraceRequest {
                method: Some("GET".into()),
                url: Some("http://127.0.0.1/x".into()),
                body: None,
                truncated: false,
            }),
            response: Some(TraceResponse {
                status: Some(200),
                status_text: Some("OK".into()),
                body: Some("{}".into()),
                truncated: false,
            }),
        },
        TraceEvent::Case {
            seq: 2,
            side: Side::Web,
            recorded: true,
            case: 1,
            file: "collections/w.json".into(),
            name: "登录".into(),
            status: TraceStatus::Failed,
            wall_ms: 2_000,
            duration_ms: 3_000,
            estimated: false,
            video_ms: Some(500),
            segment: Some(0),
            detail: Some("断言失败".into()),
            request: None,
            response: None,
        },
        TraceEvent::Step {
            seq: 3,
            side: Side::Web,
            recorded: true,
            case: 1,
            step: 1,
            action: "click".into(),
            title: "点击 按钮「登录」".into(),
            status: TraceStatus::Passed,
            wall_ms: 2_500,
            duration_ms: 120,
            estimated: false,
            video_ms: Some(1_000),
            segment: Some(0),
            detail: None,
            screenshot: Some("../web-登录/01-click.jpg".into()),
            keyframes: vec!["keyframes/00001000-c1-s1-start.jpg".into()],
            occluded: false,
            masked: true,
        },
    ]
}

fn sample_manifest() -> Manifest {
    Manifest {
        format: FORMAT.into(),
        codebaby_version: "0.6.1".into(),
        run: ManifestRun {
            id: "20260101-000000".into(),
            env: "dev".into(),
            command: "codebaby run --video".into(),
            source: "cli".into(),
            started_wall_ms: 1_000,
            finished_wall_ms: 9_000,
            cancelled: false,
            git: Some(ManifestGit {
                commit: Some("abc1234".into()),
                branch: None,
                dirty: Some(false),
            }),
        },
        result: ManifestResult {
            total: 2,
            passed: 1,
            failed: 1,
            skipped: 0,
            run_passed: false,
        },
        video: ManifestVideo {
            mode: VideoMode::Always,
            file: Some(VIDEO_FILE.into()),
            removed_reason: None,
            duration_ms: Some(7_000),
        },
        segments: vec![ManifestSegment {
            index: 0,
            side: Side::Web,
            recorder: "ffmpeg-avfoundation".into(),
            file: Some(VIDEO_FILE.into()),
            start_ms: 0,
            end_ms: 7_000,
            anchor_wall_ms: 1_500,
            fps: 10,
            width: 1280,
            height: 800,
            encoder: "h264_videotoolbox".into(),
            screen: ScreenInfo {
                device_index: 1,
                name: "Capture screen 0".into(),
                scale: 2.0,
            },
            window_pt: PtRect {
                x: 0.0,
                y: 25.0,
                w: 1280.0,
                h: 900.0,
            },
            content_origin_pt: PointPt { x: 0.0, y: 100.0 },
            crop_px: PxRect {
                x: 0,
                y: 50,
                w: 2560,
                h: 1800,
            },
        }],
        alignment: ManifestAlignment {
            method: "stop_minus_duration".into(),
            error_ms: None,
        },
        gaps: vec![ManifestGap {
            segment: None,
            start_wall_ms: 8_000,
            end_wall_ms: 9_000,
            video_start_ms: None,
            video_end_ms: None,
            reason: "ffmpeg 意外退出".into(),
        }],
        occlusions: vec![ManifestOcclusion {
            segment: 0,
            start_ms: 100,
            end_ms: 200,
            kind: OcclusionKind::NotFrontmost,
            by: vec!["Finder".into()],
        }],
        masks: vec![ManifestMask {
            segment: 0,
            case: 1,
            step: 2,
            start_ms: 900,
            end_ms: 4_000,
            rect_px: PxRect {
                x: 10,
                y: 20,
                w: 300,
                h: 40,
            },
        }],
        keyframes: ManifestKeyframes {
            count: 1,
            limit: KEYFRAME_LIMIT,
            scene_threshold: SCENE_THRESHOLD,
            truncated: false,
            skipped_reason: None,
            scene: vec![SceneKeyframe {
                video_ms: 3_000,
                file: "keyframes/00003000-scene.jpg".into(),
            }],
        },
        notes: vec![],
        files: ManifestFiles {
            trace: TRACE_FILE.into(),
            markdown: MARKDOWN_FILE.into(),
            subtitles: SUBTITLE_FILE.into(),
            analyze: ANALYZE_FILE.into(),
            keyframes_dir: KEYFRAME_DIR.into(),
        },
    }
}

#[test]
fn trace_events_match_the_schema() {
    let schema = compile(TRACE_SCHEMA);
    let events = sample_trace();
    let mut kinds = Vec::new();
    for e in &events {
        let v = serde_json::to_value(e).unwrap();
        kinds.push(v["type"].as_str().unwrap().to_string());
        if let Err(errs) = schema.validate(&v) {
            panic!("{v}\n{:?}", errs.map(|e| e.to_string()).collect::<Vec<_>>());
        }
        // 往返不丢字段
        let back: TraceEvent = serde_json::from_value(v).unwrap();
        assert_eq!(&back, e);
    }
    assert_eq!(kinds, ["run", "case", "case", "step"]);
    // 含 null 字段：null 必须写出而不是省略（契约里是可空字段）
    let v = serde_json::to_value(&events[1]).unwrap();
    assert!(v["video_ms"].is_null() && v["segment"].is_null() && v["detail"].is_null());
}

#[test]
fn trace_schema_rejects_bad_rows() {
    let schema = compile(TRACE_SCHEMA);
    let mut v = serde_json::to_value(&sample_trace()[0]).unwrap();
    v.as_object_mut().unwrap().remove("format");
    assert!(!schema.is_valid(&v), "缺 format 的 run 必须失败");
    let mut v = serde_json::to_value(&sample_trace()[3]).unwrap();
    v["extra"] = Value::Bool(true);
    assert!(!schema.is_valid(&v), "未知字段必须失败");
    let mut v = serde_json::to_value(&sample_trace()[0]).unwrap();
    v["format"] = Value::String("codebaby.process/2".into());
    assert!(!schema.is_valid(&v), "版本不符必须失败");
}

#[test]
fn manifest_matches_the_schema() {
    let schema = compile(MANIFEST_SCHEMA);
    let m = sample_manifest();
    let v = serde_json::to_value(&m).unwrap();
    if let Err(errs) = schema.validate(&v) {
        panic!("{v}\n{:?}", errs.map(|e| e.to_string()).collect::<Vec<_>>());
    }
    assert_eq!(serde_json::from_value::<Manifest>(v.clone()).unwrap(), m);
    // 可空：git / removed_reason / file 为 null 也合法
    let mut m2 = sample_manifest();
    m2.run.git = None;
    m2.video.file = None;
    m2.video.removed_reason = Some(RemovedReason::AllPassed);
    let v2 = serde_json::to_value(&m2).unwrap();
    assert_eq!(v2["video"]["removed_reason"], "all_passed");
    assert!(schema.is_valid(&v2));
    // 反例：缺 format、未知字段
    let mut bad = v.clone();
    bad.as_object_mut().unwrap().remove("format");
    assert!(!schema.is_valid(&bad), "缺 format 必须失败");
    let mut bad = v;
    bad["video"]["extra"] = Value::Null;
    assert!(!schema.is_valid(&bad));
}

#[test]
fn analysis_schema_placeholder_is_valid() {
    let v: Value = serde_json::from_str(ANALYSIS_SCHEMA).unwrap();
    assert_eq!(v["type"], "object");
    JSONSchema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .compile(&v)
        .unwrap();
}

#[test]
fn side_covers_every_protocol() {
    let all = [
        (Protocol::Http, Side::Http, "http"),
        (Protocol::Grpc, Side::Grpc, "grpc"),
        (Protocol::Ws, Side::Ws, "ws"),
        (Protocol::Web, Side::Web, "web"),
        (Protocol::Android, Side::Android, "android"),
        (Protocol::Desktop, Side::Desktop, "desktop"),
        (Protocol::Vnc, Side::Vnc, "vnc"),
        (Protocol::Exec, Side::Exec, "exec"),
    ];
    for (p, side, key) in all {
        assert_eq!(Side::from(p), side);
        assert_eq!(serde_json::to_value(side).unwrap(), key);
    }
}

#[test]
fn video_mode_parses_and_prints() {
    for m in [VideoMode::Off, VideoMode::Always, VideoMode::Failed] {
        assert_eq!(m.as_str().parse::<VideoMode>().unwrap(), m);
    }
    assert!("on".parse::<VideoMode>().is_err());
}

#[test]
fn analyze_template_is_embedded() {
    assert!(!analyze::TEMPLATE.trim().is_empty());
}
