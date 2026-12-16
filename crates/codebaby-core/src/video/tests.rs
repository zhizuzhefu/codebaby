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
                method: "GET".into(),
                url: "http://127.0.0.1/x".into(),
                body: None,
                truncated: false,
            }),
            response: Some(TraceResponse {
                status: 200,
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
            capture: Some(SegmentCapture::ScreenWindow {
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
            }),
            alignment: SegmentAlignment {
                method: AlignmentMethod::StopMinusDuration,
                error_ms: Some(80),
            },
        }],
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
        blackouts: vec![ManifestBlackout {
            segment: 0,
            start_ms: 0,
            end_ms: 450,
            reason: BlackoutReason::OutsideCase,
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
    v.as_object_mut().unwrap().remove("keyframes");
    assert!(!schema.is_valid(&v), "缺必填字段必须失败");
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
    // 反例：缺 format、缺必填字段
    let mut bad = v.clone();
    bad.as_object_mut().unwrap().remove("format");
    assert!(!schema.is_valid(&bad), "缺 format 必须失败");
    let mut bad = v;
    bad["video"].as_object_mut().unwrap().remove("mode");
    assert!(!schema.is_valid(&bad), "缺必填字段必须失败");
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

fn assert_valid(schema: &JSONSchema, v: &Value) {
    if let Err(errs) = schema.validate(v) {
        panic!("{v}\n{:?}", errs.map(|e| e.to_string()).collect::<Vec<_>>());
    }
}

// 编译期守卫：新增枚举变体而不更新下面的全量列表时，这些 match 无法编译（M1）
fn all_sides() -> Vec<Side> {
    let all = vec![
        Side::Web,
        Side::Android,
        Side::Desktop,
        Side::Vnc,
        Side::Http,
        Side::Grpc,
        Side::Ws,
        Side::Exec,
    ];
    for s in &all {
        match s {
            Side::Web
            | Side::Android
            | Side::Desktop
            | Side::Vnc
            | Side::Http
            | Side::Grpc
            | Side::Ws
            | Side::Exec => {}
            // 读侧兜底变体：写侧永不产出，不进「全量已知取值」列表
            Side::Unknown => unreachable!(),
        }
    }
    all
}

fn all_statuses() -> Vec<TraceStatus> {
    let all = vec![
        TraceStatus::Passed,
        TraceStatus::Failed,
        TraceStatus::Skipped,
    ];
    for s in &all {
        match s {
            TraceStatus::Passed | TraceStatus::Failed | TraceStatus::Skipped => {}
        }
    }
    all
}

fn all_removed_reasons() -> Vec<RemovedReason> {
    let all = vec![
        RemovedReason::AllPassed,
        RemovedReason::MaskFailed,
        RemovedReason::Incomplete,
        RemovedReason::NotStarted,
        RemovedReason::NoWebCases,
        RemovedReason::Interrupted,
    ];
    for r in &all {
        match r {
            RemovedReason::AllPassed
            | RemovedReason::MaskFailed
            | RemovedReason::Incomplete
            | RemovedReason::NotStarted
            | RemovedReason::NoWebCases
            | RemovedReason::Interrupted => {}
        }
    }
    all
}

fn all_occlusion_kinds() -> Vec<OcclusionKind> {
    let all = vec![
        OcclusionKind::Occluded,
        OcclusionKind::NotFrontmost,
        OcclusionKind::Missing,
    ];
    for k in &all {
        match k {
            OcclusionKind::Occluded | OcclusionKind::NotFrontmost | OcclusionKind::Missing => {}
        }
    }
    all
}

fn all_modes() -> Vec<VideoMode> {
    let all = vec![VideoMode::Off, VideoMode::Always, VideoMode::Failed];
    for m in &all {
        match m {
            VideoMode::Off | VideoMode::Always | VideoMode::Failed => {}
        }
    }
    all
}

fn step_with(side: Side, status: TraceStatus, nulls: bool) -> TraceEvent {
    TraceEvent::Step {
        seq: 1,
        side,
        recorded: !nulls,
        case: 0,
        step: 0,
        action: "open".into(),
        title: "t".into(),
        status,
        wall_ms: 1,
        duration_ms: 2,
        estimated: nulls,
        video_ms: (!nulls).then_some(5),
        segment: (!nulls).then_some(0),
        detail: (!nulls).then(|| "d".to_string()),
        screenshot: (!nulls).then(|| "../x/00-open.jpg".to_string()),
        keyframes: if nulls {
            vec![]
        } else {
            vec!["keyframes/a.jpg".into()]
        },
        occluded: !nulls,
        masked: !nulls,
    }
}

#[test]
fn every_trace_enum_value_and_nullable_branch_validates() {
    let schema = compile(TRACE_SCHEMA);
    for side in all_sides() {
        for status in all_statuses() {
            for nulls in [true, false] {
                assert_valid(
                    &schema,
                    &serde_json::to_value(step_with(side, status, nulls)).unwrap(),
                );
                let case = TraceEvent::Case {
                    seq: 1,
                    side,
                    recorded: false,
                    case: 0,
                    file: "f".into(),
                    name: "n".into(),
                    status,
                    wall_ms: 1,
                    duration_ms: 1,
                    estimated: nulls,
                    video_ms: (!nulls).then_some(1),
                    segment: (!nulls).then_some(0),
                    detail: (!nulls).then(|| "d".to_string()),
                    request: if nulls {
                        None
                    } else {
                        Some(TraceRequest {
                            method: "POST".into(),
                            url: "http://127.0.0.1".into(),
                            body: Some("b".into()),
                            truncated: true,
                        })
                    },
                    response: if nulls {
                        None
                    } else {
                        Some(TraceResponse {
                            status: 500,
                            status_text: None,
                            body: None,
                            truncated: false,
                        })
                    },
                };
                assert_valid(&schema, &serde_json::to_value(case).unwrap());
            }
        }
    }
}

#[test]
fn trace_seq_rules_in_schema() {
    let schema = compile(TRACE_SCHEMA);
    let mut run = serde_json::to_value(&sample_trace()[0]).unwrap();
    run["seq"] = 5.into();
    assert!(!schema.is_valid(&run), "run 行 seq 必须为 0");
    let mut step = serde_json::to_value(step_with(Side::Web, TraceStatus::Passed, false)).unwrap();
    step["seq"] = 0.into();
    assert!(!schema.is_valid(&step), "step 行 seq 不能为 0");
}

#[test]
fn every_manifest_enum_value_and_nullable_branch_validates() {
    let schema = compile(MANIFEST_SCHEMA);
    for side in all_sides() {
        for mode in all_modes() {
            let mut m = sample_manifest();
            m.segments[0].side = side;
            m.video.mode = mode;
            assert_valid(&schema, &serde_json::to_value(&m).unwrap());
        }
    }
    for reason in all_removed_reasons() {
        let mut m = sample_manifest();
        m.video.removed_reason = Some(reason);
        assert_valid(&schema, &serde_json::to_value(&m).unwrap());
    }
    for kind in all_occlusion_kinds() {
        let mut m = sample_manifest();
        m.occlusions[0].kind = kind;
        assert_valid(&schema, &serde_json::to_value(&m).unwrap());
    }
    for reason in all_blackout_reasons() {
        let mut m = sample_manifest();
        m.blackouts[0].reason = reason;
        assert_valid(&schema, &serde_json::to_value(&m).unwrap());
    }
    // 所有可空字段为 null
    let mut m = sample_manifest();
    m.run.git = Some(ManifestGit {
        commit: None,
        branch: None,
        dirty: None,
    });
    m.video.file = None;
    m.video.duration_ms = None;
    m.segments[0].file = None;
    m.segments[0].capture = None;
    m.segments[0].alignment.error_ms = None;
    m.gaps[0].video_start_ms = None;
    m.keyframes.skipped_reason = None;
    let v = serde_json::to_value(&m).unwrap();
    assert!(v["segments"][0]["capture"].is_null());
    assert_valid(&schema, &v);
    // 所有可空字段有值
    let mut m = sample_manifest();
    m.gaps[0].segment = Some(0);
    m.gaps[0].video_start_ms = Some(6_500);
    m.gaps[0].video_end_ms = Some(7_000);
    m.keyframes.skipped_reason = Some("cancelled".into());
    m.keyframes.truncated = true;
    m.video.removed_reason = Some(RemovedReason::Interrupted);
    assert_valid(&schema, &serde_json::to_value(&m).unwrap());
    // capture 带 kind，顶层不再有 alignment
    let v = serde_json::to_value(sample_manifest()).unwrap();
    assert_eq!(v["segments"][0]["capture"]["kind"], "screen_window");
    assert!(v.get("alignment").is_none());
    assert_eq!(
        v["segments"][0]["alignment"]["method"],
        "stop_minus_duration"
    );
    // 已知 kind 缺字段仍然失败（未知 kind 分支不能吞掉它）
    let mut bad = v.clone();
    bad["segments"][0]["capture"]
        .as_object_mut()
        .unwrap()
        .remove("crop_px");
    assert!(!schema.is_valid(&bad), "screen_window 缺 crop_px 必须失败");
}

/// 契约 schema 每个字段都必须有 description（guide 的字段参考不遍历 oneOf / anyOf，这里自己走）
#[test]
fn process_schemas_describe_every_field() {
    fn walk(root: &Value, node: &Value, path: &str, missing: &mut Vec<String>) {
        let node = match node.get("$ref").and_then(Value::as_str) {
            Some(r) => root.pointer(r.trim_start_matches('#')).unwrap(),
            None => node,
        };
        if let Some(props) = node.get("properties").and_then(Value::as_object) {
            for (k, v) in props {
                let target = match v.get("$ref").and_then(Value::as_str) {
                    Some(r) => root.pointer(r.trim_start_matches('#')).unwrap(),
                    None => v,
                };
                let described = |x: &Value| {
                    x.get("description")
                        .and_then(Value::as_str)
                        .is_some_and(|d| !d.trim().is_empty())
                };
                if !described(v) && !described(target) {
                    missing.push(format!("{path}.{k}"));
                }
                walk(root, v, &format!("{path}.{k}"), missing);
            }
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            for (i, sub) in node
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                walk(root, sub, &format!("{path}.{key}[{i}]"), missing);
            }
        }
        if let Some(items) = node.get("items") {
            walk(root, items, &format!("{path}[]"), missing);
        }
    }
    for (name, text) in [("trace", TRACE_SCHEMA), ("manifest", MANIFEST_SCHEMA)] {
        let root: Value = serde_json::from_str(text).unwrap();
        assert!(root["$id"].as_str().is_some_and(|s| s.ends_with(".json")));
        let mut missing = vec![];
        walk(&root, &root, "", &mut missing);
        assert!(missing.is_empty(), "{name} 缺少 description：{missing:?}");
    }
}

#[test]
fn pt_rect_finiteness() {
    let ok = PtRect {
        x: 0.0,
        y: 1.0,
        w: 2.0,
        h: 3.0,
    };
    assert!(ok.is_finite());
    assert!(!PtRect { w: f64::NAN, ..ok }.is_finite());
    assert!(!PtRect {
        x: f64::INFINITY,
        ..ok
    }
    .is_finite());
}

/// 契约的开放枚举：同主版本后续新增的取值必须能过 v1 schema，Rust 读侧落到 Unknown，不报错
#[test]
fn unknown_enum_values_pass_schema_and_deserialize_to_unknown() {
    let schema = compile(MANIFEST_SCHEMA);
    let mut v = serde_json::to_value(sample_manifest()).unwrap();
    v["segments"][0]["side"] = "tablet".into();
    v["segments"][0]["recorder"] = "scrcpy".into();
    v["segments"][0]["alignment"]["method"] = "frame_marker".into();
    v["segments"][0]["capture"] = serde_json::json!({"kind": "device", "serial": "x", "w": 1080});
    assert_valid(&schema, &v);
    let m: Manifest = serde_json::from_value(v).unwrap();
    let seg = &m.segments[0];
    assert_eq!(seg.side, Side::Unknown);
    assert_eq!(seg.recorder, "scrcpy");
    assert_eq!(seg.alignment.method, AlignmentMethod::Unknown);
    assert_eq!(seg.capture, Some(SegmentCapture::Unknown));
    // blackouts[].reason 是开放枚举
    let mut v = serde_json::to_value(sample_manifest()).unwrap();
    v["blackouts"][0]["reason"] = "screen_locked".into();
    assert_valid(&schema, &v);
    let m: Manifest = serde_json::from_value(v).unwrap();
    assert_eq!(m.blackouts[0].reason, BlackoutReason::Unknown);

    let trace = compile(TRACE_SCHEMA);
    let mut ev = serde_json::to_value(step_with(Side::Web, TraceStatus::Passed, false)).unwrap();
    ev["side"] = "tablet".into();
    assert_valid(&trace, &ev);
    let back: TraceEvent = serde_json::from_value(ev).unwrap();
    assert!(matches!(
        back,
        TraceEvent::Step {
            side: Side::Unknown,
            ..
        }
    ));
}

/// codebaby 自己写出的样例只含已知取值（Unknown 只用于读侧）
#[test]
fn producer_samples_never_contain_unknown_values() {
    let text = serde_json::to_string(&sample_manifest()).unwrap();
    assert!(!text.contains("unknown"), "{text}");
    for e in sample_trace() {
        assert!(!serde_json::to_string(&e).unwrap().contains("unknown"));
    }
    for side in all_sides() {
        assert_ne!(side, Side::Unknown);
        assert_ne!(serde_json::to_value(side).unwrap(), "unknown");
    }
    for p in [
        Protocol::Http,
        Protocol::Grpc,
        Protocol::Ws,
        Protocol::Web,
        Protocol::Android,
        Protocol::Desktop,
        Protocol::Vnc,
        Protocol::Exec,
    ] {
        assert_ne!(Side::from(p), Side::Unknown);
    }
}

/// 同主版本新增的可选字段：schema 放行，Rust 读侧忽略（面向读方、向前兼容）
#[test]
fn unknown_fields_pass_schema_and_deserialize() {
    let schema = compile(MANIFEST_SCHEMA);
    let mut v = serde_json::to_value(sample_manifest()).unwrap();
    v["future"] = 1.into();
    v["run"]["future"] = "x".into();
    v["segments"][0]["future"] = true.into();
    v["segments"][0]["capture"]["display_id"] = 7.into();
    v["segments"][0]["alignment"]["future"] = Value::Null;
    v["keyframes"]["scene"][0]["future"] = 1.into();
    v["blackouts"][0]["future"] = 1.into();
    assert_valid(&schema, &v);
    let m: Manifest = serde_json::from_value(v).unwrap();
    assert_eq!(m, sample_manifest());

    let trace = compile(TRACE_SCHEMA);
    for e in sample_trace() {
        let mut v = serde_json::to_value(&e).unwrap();
        v["future"] = "x".into();
        assert_valid(&trace, &v);
        assert_eq!(serde_json::from_value::<TraceEvent>(v).unwrap(), e);
    }
    // 嵌套对象里的未知字段
    let mut v = serde_json::to_value(&sample_trace()[1]).unwrap();
    v["request"]["future"] = 1.into();
    v["response"]["future"] = 1.into();
    assert_valid(&trace, &v);
    assert!(serde_json::from_value::<TraceEvent>(v).is_ok());
}

/// 防漂移：schema 里每个对象的 properties 键集合 == Rust 序列化该类型时输出的键集合。
/// 「样例里的键就是全量键」由 `package_types_never_skip_serializing` 保证（可空字段总是输出 null），
/// 嵌套的可空对象必须在样例里有值（walk 里断言）。
#[test]
fn schema_properties_equal_rust_serialized_keys() {
    use std::collections::BTreeSet;
    fn resolve<'a>(root: &'a Value, n: &'a Value) -> &'a Value {
        match n.get("$ref").and_then(Value::as_str) {
            Some(r) => root.pointer(r.trim_start_matches('#')).unwrap(),
            None => n,
        }
    }
    fn walk(root: &Value, node: &Value, val: &Value, path: &str, seen: &mut usize) {
        let node = resolve(root, node);
        if val.is_null() {
            // 可空对象在样例里必须有值，否则它下面的键不会被比对
            let nullable_object = node
                .get("anyOf")
                .and_then(Value::as_array)
                .is_some_and(|bs| {
                    bs.iter().any(|b| {
                        resolve(root, b)
                            .get("properties")
                            .and_then(Value::as_object)
                            .is_some_and(|o| o.len() > 1)
                    })
                });
            assert!(
                !nullable_object,
                "{path}：样例里该可空对象为 null，无法比对它的键"
            );
            return;
        }
        if let (Some(props), Some(obj)) = (
            node.get("properties").and_then(Value::as_object),
            val.as_object(),
        ) {
            let want: BTreeSet<&str> = props.keys().map(String::as_str).collect();
            let got: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
            assert_eq!(
                want, got,
                "{path}：schema properties 与 Rust 输出的键不一致"
            );
            *seen += 1;
            for (k, sub) in props {
                walk(root, sub, &obj[k], &format!("{path}.{k}"), seen);
            }
        }
        if let (Some(items), Some(arr)) = (node.get("items"), val.as_array()) {
            let scalar = resolve(root, items).get("type").and_then(Value::as_str) == Some("string");
            assert!(
                scalar || !arr.is_empty(),
                "{path}：样例数组为空，无法比对元素键"
            );
            for (i, el) in arr.iter().enumerate() {
                walk(root, items, el, &format!("{path}[{i}]"), seen);
            }
        }
        for key in ["oneOf", "anyOf"] {
            let Some(branches) = node.get(key).and_then(Value::as_array) else {
                continue;
            };
            let mut hit = 0;
            for (i, b) in branches.iter().enumerate() {
                let b = resolve(root, b);
                let Some(props) = b.get("properties") else {
                    continue;
                };
                // 用判别字段（const）选分支；没有 const 的「未知分支」只做占位，不比对
                let disc = ["type", "kind"]
                    .into_iter()
                    .find_map(|d| props.get(d).and_then(|p| p.get("const")).map(|c| (d, c)));
                match disc {
                    Some((d, c)) if val.get(d) == Some(c) => {
                        hit += 1;
                        walk(root, b, val, &format!("{path}.{key}[{i}]"), seen);
                    }
                    Some(_) => {}
                    None if props.get("kind").is_some() => {}
                    None => {
                        hit += 1;
                        walk(root, b, val, &format!("{path}.{key}[{i}]"), seen);
                    }
                }
            }
            assert!(hit >= 1, "{path}：{key} 没有分支对应样例 {val}");
        }
    }
    let manifest: Value = serde_json::from_str(MANIFEST_SCHEMA).unwrap();
    let mut seen = 0;
    walk(
        &manifest,
        &manifest,
        &serde_json::to_value(sample_manifest()).unwrap(),
        "manifest",
        &mut seen,
    );
    assert!(seen >= 18, "manifest 只比对了 {seen} 个对象");
    // 每种已知 capture 都放进 manifest 走一遍，不只 sample_manifest 自带的那一种（Task 1 N8）
    for (i, c) in all_captures().into_iter().enumerate() {
        let mut m = sample_manifest();
        m.segments[0].capture = Some(c);
        let mut seen = 0;
        walk(
            &manifest,
            &manifest,
            &serde_json::to_value(m).unwrap(),
            &format!("manifest(capture {i})"),
            &mut seen,
        );
        assert!(seen >= 18, "capture {i}：只比对了 {seen} 个对象");
    }
    let trace: Value = serde_json::from_str(TRACE_SCHEMA).unwrap();
    let mut seen = 0;
    // run、带请求 / 响应的 case、全有值的 step：所有可空对象都有值
    for i in [0usize, 1, 3] {
        walk(
            &trace,
            &trace,
            &serde_json::to_value(&sample_trace()[i]).unwrap(),
            "trace",
            &mut seen,
        );
    }
    assert!(seen >= 5, "trace 只比对了 {seen} 个对象");
}

/// 过程包类型不得省略任何键：键集合测试依赖「样例里的键 == 可能输出的全部键」
#[test]
fn package_types_never_skip_serializing() {
    let src = include_str!("mod.rs");
    let mut seen_marker = false;
    for (i, line) in src.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with("//") {
            seen_marker |= t.contains("过程包契约");
            continue;
        }
        for bad in ["skip_serializing", "flatten"] {
            assert!(
                !t.contains(bad),
                "mod.rs:{} 过程包类型不得使用 {bad}（可空字段一律输出 null）：{t}",
                i + 1
            );
        }
    }
    assert!(seen_marker, "mod.rs 里的过程包契约分隔注释不见了");
}

type NameSet = std::collections::BTreeSet<String>;

fn names<T: serde::Serialize>(vals: &[T]) -> NameSet {
    vals.iter()
        .map(|v| {
            serde_json::to_value(v)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

fn set_of(v: &Value) -> NameSet {
    v.as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x.as_str().map(String::from))
        .collect()
}

// 编译期守卫：新增变体而不更新列表时无法编译
fn all_alignment_methods() -> Vec<AlignmentMethod> {
    let all = vec![
        AlignmentMethod::StopMinusDuration,
        AlignmentMethod::FirstProgress,
    ];
    for m in &all {
        match m {
            AlignmentMethod::StopMinusDuration | AlignmentMethod::FirstProgress => {}
            AlignmentMethod::Unknown => unreachable!(),
        }
    }
    all
}

/// 每种已知 SegmentCapture 各一个样例（同样靠穷尽 match 守卫）。新增变体时在这里补样例：
/// `schema_properties_equal_rust_serialized_keys` 会把每个样例放进 manifest 逐个比对键集合
fn all_captures() -> Vec<SegmentCapture> {
    let all = vec![sample_manifest().segments.remove(0).capture.unwrap()];
    for c in &all {
        match c {
            SegmentCapture::ScreenWindow { .. } => {}
            SegmentCapture::Unknown => unreachable!(),
        }
    }
    all
}

/// 防漂移：schema 里列出的已知取值 == Rust 枚举除 Unknown 以外的全部变体
#[test]
fn schema_known_values_equal_rust_enum_variants() {
    let trace: Value = serde_json::from_str(TRACE_SCHEMA).unwrap();
    let man: Value = serde_json::from_str(MANIFEST_SCHEMA).unwrap();
    let sides = names(&all_sides());
    assert_eq!(
        set_of(&trace["definitions"]["side"]["examples"]),
        sides,
        "trace side"
    );
    assert_eq!(
        set_of(&man["definitions"]["side"]["examples"]),
        sides,
        "manifest side"
    );
    assert_eq!(
        set_of(&trace["definitions"]["status"]["enum"]),
        names(&all_statuses()),
        "status"
    );
    let seg = &man["properties"]["segments"]["items"]["properties"];
    assert_eq!(
        set_of(&seg["alignment"]["properties"]["method"]["examples"]),
        names(&all_alignment_methods()),
        "alignment.method"
    );
    // recorder 在 Rust 里是字符串；已知取值与样例一致
    assert_eq!(
        set_of(&seg["recorder"]["examples"]),
        std::iter::once(sample_manifest().segments[0].recorder.clone()).collect::<NameSet>(),
        "recorder"
    );
    // capture：带 const 的分支的 kind == 已知 SegmentCapture 变体；未知分支排除的集合相同
    let kinds: NameSet = all_captures()
        .iter()
        .map(|c| {
            serde_json::to_value(c).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let branches = seg["capture"]["anyOf"].as_array().unwrap();
    let known: NameSet = branches
        .iter()
        .filter_map(|b| b["properties"]["kind"]["const"].as_str().map(String::from))
        .collect();
    assert_eq!(known, kinds, "capture 已知 kind");
    let excluded = branches
        .iter()
        .find_map(|b| {
            b["properties"]["kind"]["not"]["enum"]
                .as_array()
                .map(|a| set_of(&Value::Array(a.clone())))
        })
        .expect("缺少未知 kind 分支");
    assert_eq!(excluded, kinds, "未知 kind 分支排除的集合");
    // 封闭枚举
    let video = &man["properties"]["video"]["properties"];
    assert_eq!(
        set_of(&video["removed_reason"]["enum"]),
        names(&all_removed_reasons()),
        "removed_reason"
    );
    assert_eq!(
        set_of(&video["mode"]["enum"]),
        names(&all_modes()),
        "video.mode"
    );
    assert_eq!(
        set_of(&man["properties"]["occlusions"]["items"]["properties"]["kind"]["enum"]),
        names(&all_occlusion_kinds()),
        "occlusion kind"
    );
    // 开放枚举：examples 列出已知取值，类型只要求字符串
    let reason = &man["properties"]["blackouts"]["items"]["properties"]["reason"];
    assert_eq!(
        set_of(&reason["examples"]),
        names(&all_blackout_reasons()),
        "blackouts.reason"
    );
    assert_eq!(reason["type"], "string");
    assert!(reason.get("enum").is_none(), "blackouts.reason 不得封闭");
}

/// AC5：blackouts 是同一主版本内的可选新增字段：不在 required 里，0.7.0 写出的（没有该键的）包仍合规、可读
#[test]
fn blackouts_are_an_optional_addition() {
    let man: Value = serde_json::from_str(MANIFEST_SCHEMA).unwrap();
    let required = set_of(&man["required"]);
    assert!(!required.contains("blackouts"), "{required:?}");
    let schema = compile(MANIFEST_SCHEMA);
    let mut v = serde_json::to_value(sample_manifest()).unwrap();
    v.as_object_mut().unwrap().remove("blackouts");
    assert_valid(&schema, &v);
    let m: Manifest = serde_json::from_value(v).unwrap();
    assert!(m.blackouts.is_empty());
    // 写方总是输出该键（空也写 []）
    let mut m = sample_manifest();
    m.blackouts.clear();
    assert_eq!(
        serde_json::to_value(&m).unwrap()["blackouts"],
        serde_json::json!([])
    );
}

// 编译期守卫：新增变体而不更新列表时无法编译
fn all_blackout_reasons() -> Vec<BlackoutReason> {
    let all = vec![
        BlackoutReason::OutsideCase,
        BlackoutReason::Occluded,
        BlackoutReason::Missing,
    ];
    for r in &all {
        match r {
            BlackoutReason::OutsideCase | BlackoutReason::Occluded | BlackoutReason::Missing => {}
            BlackoutReason::Unknown => unreachable!(),
        }
    }
    all
}
