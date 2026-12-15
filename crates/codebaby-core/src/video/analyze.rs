//! 给外部 AI 的分析说明模板与分析结果格式。
//!
//! codebaby 不调用任何大模型：`ANALYZE.md` 是写进过程包的固定说明，外部 AI 按它读包，
//! 输出遵循 `docs/schema/process-analysis.schema.json`（`codebaby.process-analysis/1`）的 JSON。
//! 分析结论只是建议与证据时间戳，不改变 codebaby 的判定。

/// 随格式版本固定的 `ANALYZE.md` 模板，逐字节写入过程包。
pub const TEMPLATE: &str = include_str!("analyze.md");

#[cfg(test)]
mod tests {
    use super::TEMPLATE;
    use crate::video::{ANALYSIS_FORMAT, FORMAT};
    use jsonschema::JSONSchema;
    use serde_json::{json, Value};
    use std::collections::BTreeSet;

    const ANALYSIS_SCHEMA: &str =
        include_str!("../../../../docs/schema/process-analysis.schema.json");
    const TRACE_SCHEMA: &str = include_str!("../../../../docs/schema/process-trace.schema.json");
    const MANIFEST_SCHEMA: &str =
        include_str!("../../../../docs/schema/process-manifest.schema.json");
    /// 过程包规范文档（`codebaby guide process`）
    const SPEC_DOC: &str = include_str!("../../../../docs/guide/process-package.md");

    fn compile(text: &str) -> JSONSchema {
        let v: Value = serde_json::from_str(text).unwrap();
        JSONSchema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .compile(&v)
            .unwrap()
    }

    fn assert_valid(schema: &JSONSchema, v: &Value) {
        if let Err(errs) = schema.validate(v) {
            panic!("{v}\n{:?}", errs.map(|e| e.to_string()).collect::<Vec<_>>());
        }
    }

    /// 代码块：(信息串, 内容)
    fn code_blocks(md: &str) -> Vec<(String, String)> {
        let mut blocks = vec![];
        let mut cur: Option<(String, String)> = None;
        for line in md.lines() {
            match (&mut cur, line.trim_start().strip_prefix("```")) {
                (None, Some(info)) => cur = Some((info.trim().to_string(), String::new())),
                (Some(_), Some(_)) => blocks.push(cur.take().unwrap()),
                (Some((_, body)), None) => {
                    body.push_str(line);
                    body.push('\n');
                }
                (None, None) => {}
            }
        }
        assert!(cur.is_none(), "代码块没有闭合");
        blocks
    }

    /// 覆盖四种 category 的样例（含可空字段为 null、可选字段缺省）
    fn sample() -> Value {
        json!({
            "format": ANALYSIS_FORMAT,
            "package": {"run_id": "1797300000000-cli-4242", "format": FORMAT},
            "items": [
                {
                    "category": "step_check", "severity": "info", "case": 0, "step": 2,
                    "video_ms": 4300, "video_end_ms": 4700, "verdict": "supported",
                    "evidence": "04.300 起「已保存」横幅出现，与该步断言一致", "suggestion": null
                },
                {
                    "category": "anomaly", "severity": "medium", "case": 0, "step": null,
                    "video_ms": 1200, "evidence": "01.200–02.900 页面空白，加载慢",
                    "suggestion": "在 goto 后加 waitFor 主内容"
                },
                {
                    "category": "hotspot", "severity": "low", "case": 1, "step": null,
                    "video_ms": null, "evidence": "API 用例耗时 2300 ms，未录屏",
                    "suggestion": null
                },
                {
                    "category": "case_improvement", "severity": "high", "case": 0, "step": 3,
                    "video_ms": 5100, "evidence": "该步按第 3 个按钮定位，脆弱定位",
                    "suggestion": "改按按钮文字定位"
                }
            ],
            "summary": "1 处加载慢，1 处脆弱定位"
        })
    }

    #[test]
    fn template_names_the_five_outputs_and_the_schema() {
        for kw in [
            "逐步复核",
            "异常",
            "耗时",
            "用例",
            "video_ms",
            "process-analysis.schema.json",
            "codebaby.process-analysis/1",
            // 读法：能看视频 / 只能看图
            "process.mp4",
            "keyframes/",
            "trace.jsonl",
            "process.md",
            // 5 项的具体内容
            "闪烁",
            "加载慢",
            "遮挡",
            "误点",
            "文案错误",
            "冗余步骤",
            "脆弱定位",
            "缺失断言",
            // 四种 category 与只是建议
            "step_check",
            "anomaly",
            "hotspot",
            "case_improvement",
            "不改变",
        ] {
            assert!(TEMPLATE.contains(kw), "ANALYZE.md 模板缺少「{kw}」");
        }
        assert!(TEMPLATE.contains(FORMAT), "模板要写明适用的过程包版本");
        assert!(TEMPLATE.contains(ANALYSIS_FORMAT));
    }

    /// 模板里给 AI 看的示例输出本身必须合规（防止示例和 schema 漂移）
    #[test]
    fn template_example_matches_schema() {
        let schema = compile(ANALYSIS_SCHEMA);
        let examples: Vec<Value> = code_blocks(TEMPLATE)
            .into_iter()
            .filter(|(info, _)| info == "json")
            .map(|(_, body)| serde_json::from_str(&body).expect("模板示例不是合法 JSON"))
            .collect();
        assert_eq!(examples.len(), 1, "模板里恰好一个 json 示例");
        assert_valid(&schema, &examples[0]);
        assert_eq!(examples[0]["format"], ANALYSIS_FORMAT);
        assert_eq!(examples[0]["package"]["format"], FORMAT);
    }

    #[test]
    fn sample_covering_every_category_validates() {
        let schema = compile(ANALYSIS_SCHEMA);
        let v = sample();
        assert_valid(&schema, &v);
        let cats: BTreeSet<&str> = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["category"].as_str().unwrap())
            .collect();
        let root: Value = serde_json::from_str(ANALYSIS_SCHEMA).unwrap();
        let declared: BTreeSet<&str> = root["definitions"]["item"]["properties"]["category"]
            ["enum"]
            .as_array()
            .expect("category 是 enum")
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect();
        assert_eq!(
            declared,
            ["anomaly", "case_improvement", "hotspot", "step_check"]
                .into_iter()
                .collect()
        );
        assert_eq!(cats, declared, "样例要覆盖每种 category");
    }

    #[test]
    fn item_without_video_ms_is_rejected() {
        let schema = compile(ANALYSIS_SCHEMA);
        let mut v = sample();
        v["items"][1].as_object_mut().unwrap().remove("video_ms");
        assert!(!schema.is_valid(&v), "缺 video_ms 的条目必须不通过");
    }

    #[test]
    fn step_check_without_verdict_is_rejected() {
        let schema = compile(ANALYSIS_SCHEMA);
        let mut v = sample();
        v["items"][0].as_object_mut().unwrap().remove("verdict");
        assert!(!schema.is_valid(&v), "step_check 缺 verdict 必须不通过");
        // 其他 category 不要求 verdict（样例里本来就没有）
        assert!(v["items"][1].get("verdict").is_none());
        let mut ok = sample();
        ok["items"][0]["verdict"] = json!("uncertain");
        assert_valid(&schema, &ok);
    }

    /// 一个反例：名称 + 把合规样例改坏的方法
    type Mutation = (&'static str, fn(&mut Value));

    #[test]
    fn schema_rejects_malformed_analyses() {
        let schema = compile(ANALYSIS_SCHEMA);
        let cases: Vec<Mutation> = vec![
            ("缺 format", |v| {
                v.as_object_mut().unwrap().remove("format");
            }),
            ("format 版本不对", |v| {
                v["format"] = json!("codebaby.process-analysis/2")
            }),
            ("缺 package.run_id", |v| {
                v["package"].as_object_mut().unwrap().remove("run_id");
            }),
            ("package.format 不是过程包格式", |v| {
                v["package"]["format"] = json!("process/1")
            }),
            ("缺 summary", |v| {
                v.as_object_mut().unwrap().remove("summary");
            }),
            ("未知 category", |v| {
                v["items"][0]["category"] = json!("other")
            }),
            ("未知 severity", |v| {
                v["items"][0]["severity"] = json!("critical")
            }),
            ("未知 verdict", |v| {
                v["items"][0]["verdict"] = json!("yes")
            }),
            ("step_check 的 step 为 null", |v| {
                v["items"][0]["step"] = json!(null)
            }),
            ("evidence 为空", |v| v["items"][1]["evidence"] = json!("")),
            ("evidence 只有空白", |v| {
                v["items"][1]["evidence"] = json!("  ")
            }),
            ("缺 evidence", |v| {
                v["items"][1].as_object_mut().unwrap().remove("evidence");
            }),
            ("video_ms 为负", |v| v["items"][1]["video_ms"] = json!(-1)),
            ("video_ms 是字符串", |v| {
                v["items"][1]["video_ms"] = json!("01:02.000")
            }),
            ("case 为 null", |v| v["items"][1]["case"] = json!(null)),
            ("缺 step", |v| {
                v["items"][1].as_object_mut().unwrap().remove("step");
            }),
            ("缺 suggestion", |v| {
                v["items"][1].as_object_mut().unwrap().remove("suggestion");
            }),
        ];
        for (name, mutate) in cases {
            let mut v = sample();
            mutate(&mut v);
            assert!(!schema.is_valid(&v), "{name} 必须不通过");
        }
    }

    /// 向前兼容：不认识的字段不影响校验（对象不封闭）
    #[test]
    fn analysis_schema_accepts_unknown_fields() {
        let schema = compile(ANALYSIS_SCHEMA);
        let mut v = sample();
        v["extra"] = json!(1);
        v["package"]["extra"] = json!("x");
        v["items"][0]["extra"] = json!([1]);
        assert_valid(&schema, &v);
        assert!(
            !ANALYSIS_SCHEMA.contains("additionalProperties"),
            "过程包契约 schema 不得封闭对象"
        );
    }

    #[test]
    fn schema_format_matches_constant() {
        let root: Value = serde_json::from_str(ANALYSIS_SCHEMA).unwrap();
        assert_eq!(root["properties"]["format"]["const"], ANALYSIS_FORMAT);
        assert!(root["$id"]
            .as_str()
            .is_some_and(|s| s.ends_with("/docs/schema/process-analysis.schema.json")));
    }

    /// 每个字段都有说明（走 definitions、items；if / then 里的同名字段除外）
    #[test]
    fn analysis_schema_describes_every_field() {
        fn walk(node: &Value, path: &str, missing: &mut Vec<String>) {
            let Some(obj) = node.as_object() else { return };
            if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                for (k, v) in props {
                    let ref_ok = v.get("$ref").is_some();
                    let described = v
                        .get("description")
                        .and_then(Value::as_str)
                        .is_some_and(|d| !d.trim().is_empty());
                    // if / then 分支只是对已声明字段的条件与收紧，说明在原字段上
                    if !described && !ref_ok && !path.ends_with(".if") && !path.ends_with(".then") {
                        missing.push(format!("{path}.{k}"));
                    }
                }
            }
            for (k, v) in obj {
                match v {
                    Value::Object(_) => walk(v, &format!("{path}.{k}"), missing),
                    Value::Array(a) => {
                        for (i, x) in a.iter().enumerate() {
                            walk(x, &format!("{path}.{k}[{i}]"), missing);
                        }
                    }
                    _ => {}
                }
            }
        }
        let root: Value = serde_json::from_str(ANALYSIS_SCHEMA).unwrap();
        let mut missing = vec![];
        walk(&root, "", &mut missing);
        assert!(missing.is_empty(), "缺少 description：{missing:?}");
    }

    // ───────────── 规范文档（docs/guide/process-package.md）与 schema 一致 ─────────────

    /// schema 里出现过的全部字段名（递归收集每个 properties 的键）
    fn property_names(node: &Value, out: &mut BTreeSet<String>) {
        match node {
            Value::Object(obj) => {
                if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                    out.extend(props.keys().cloned());
                }
                obj.values().for_each(|v| property_names(v, out));
            }
            Value::Array(a) => a.iter().for_each(|v| property_names(v, out)),
            _ => {}
        }
    }

    /// 文档正文（不含围栏代码块）里行内代码出现过的标识符：字段必须在正文 / 表格里说明，只出现在示例里不算
    fn code_words(md: &str) -> BTreeSet<String> {
        let mut prose = String::new();
        let mut fenced = false;
        for line in md.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
            } else if !fenced {
                prose.push_str(line);
                prose.push('\n');
            }
        }
        prose
            .split('`')
            .skip(1)
            .step_by(2)
            .flat_map(|span| {
                span.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .filter(|w| !w.is_empty())
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn spec_doc_covers_every_contract_field() {
        let words = code_words(SPEC_DOC);
        for (name, text) in [
            ("trace", TRACE_SCHEMA),
            ("manifest", MANIFEST_SCHEMA),
            ("analysis", ANALYSIS_SCHEMA),
        ] {
            let mut keys = BTreeSet::new();
            property_names(&serde_json::from_str(text).unwrap(), &mut keys);
            let missing: Vec<_> = keys.difference(&words).collect();
            assert!(
                missing.is_empty(),
                "process-package.md 没有写到 {name} 的字段：{missing:?}"
            );
        }
    }

    #[test]
    fn spec_doc_states_version_rules_and_links_schemas() {
        for kw in [
            FORMAT,
            ANALYSIS_FORMAT,
            "codebaby.process/2",
            "MUST",
            "MUST NOT",
            "SHOULD",
            "MAY",
            "process-trace.schema.json",
            "process-manifest.schema.json",
            "process-analysis.schema.json",
            "anchor_wall_ms",
            "estimated",
            "****",
            "派生",
        ] {
            assert!(SPEC_DOC.contains(kw), "process-package.md 缺少「{kw}」");
        }
    }

    /// 文档示例必须是合规的数据：trace 示例逐行过 trace schema，manifest 示例过 manifest schema
    #[test]
    fn spec_doc_examples_match_schemas() {
        let blocks = code_blocks(SPEC_DOC);
        let trace = compile(TRACE_SCHEMA);
        let lines: Vec<Value> = blocks
            .iter()
            .filter(|(info, _)| info == "jsonl")
            .flat_map(|(_, body)| body.lines().map(String::from).collect::<Vec<_>>())
            .map(|l| serde_json::from_str(&l).unwrap_or_else(|e| panic!("{e}: {l}")))
            .collect();
        assert!(
            lines.len() >= 4,
            "trace 示例至少有 run / case / step 各一行"
        );
        for (i, v) in lines.iter().enumerate() {
            assert_valid(&trace, v);
            assert_eq!(v["seq"], i, "示例的 seq 等于行号 − 1");
        }
        assert_eq!(lines[0]["type"], "run");
        let manifest = compile(MANIFEST_SCHEMA);
        let fragments: Vec<Value> = blocks
            .iter()
            .filter(|(info, _)| info == "json fragment")
            .map(|(_, body)| {
                serde_json::from_str(&format!("{{{body}}}"))
                    .unwrap_or_else(|e| panic!("{e}: {body}"))
            })
            .collect();
        assert_eq!(fragments.len(), 1, "规范里恰好一个 manifest 示例");
        assert_valid(&manifest, &fragments[0]);
        // 示例之间自洽：同一次运行
        assert_eq!(fragments[0]["run"]["id"], lines[0]["run_id"]);
        let anchor = fragments[0]["segments"][0]["anchor_wall_ms"]
            .as_u64()
            .unwrap();
        for v in &lines[1..] {
            if let Some(vm) = v["video_ms"].as_u64() {
                assert_eq!(v["wall_ms"].as_u64().unwrap() - anchor, vm, "{v}");
            }
        }
    }
}
