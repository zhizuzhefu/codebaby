//! 声明式断言 `expect` 与捕获 `capture`：不写 JS 就能表达绝大多数校验，失败时直接说清「哪个字段、期望什么、实际是什么」。
//!
//! ```json
//! "expect": {
//!   "status": 200,
//!   "headers": { "Content-Type": { "contains": "json" } },
//!   "body": {
//!     "code": 0,
//!     "data.items[*].price": { "gt": 0 },
//!     "data.items": { "len": 2 },
//!     "data.url": { "startsWith": "{{baseUrl}}/" }
//!   }
//! },
//! "capture": { "token": "data.token", "traceId": "header:X-Trace-Id" }
//! ```
//!
//! - 路径：点号分段，`[n]` / `.n` 取数组下标，`[*]` / `*` 表示「每一个元素都要满足」，`$` 表示整个响应体
//! - 期望值：字面量 = 相等（数字按数值比较）；对象且所有键都是运算符 = 运算符检查；其余对象 / 数组 = 整体相等
//! - 期望值中的 `{{var}}`：整个值恰好是一个占位符时保留变量原类型（数据行里的数字仍是数字），否则按字符串渲染
use crate::config::case::ExpectStatus;
use crate::config::Protocol;
use crate::script::TestOutcome;
use crate::vars::{VarVal, Vars};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// HTTP 流式响应断言
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct StreamExpect {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttfb_ms: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concat: Option<Value>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub items: Map<String, Value>,
}

impl StreamExpect {
    pub fn is_empty(&self) -> bool {
        self.ttfb_ms.is_none()
            && self.events.is_none()
            && self.stop_reason.is_none()
            && self.concat.is_none()
            && self.items.is_empty()
    }
}

/// 声明式断言
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    /// exec 用例的退出码：0 或 [0, 3]（不写时隐含 exitCode = 0）
    #[serde(rename = "exitCode", default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<ExpectStatus>,
    /// exec 用例的标准输出（比较前去掉末尾换行）→ 期望
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<Value>,
    /// exec 用例的标准错误（比较前去掉末尾换行）→ 期望
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<Value>,
    /// 状态码：200 或 [200, 201]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ExpectStatus>,
    /// 响应头（名称不区分大小写）→ 期望
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub headers: Map<String, Value>,
    /// 响应体路径 → 期望
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub body: Map<String, Value>,
    /// HTTP 流式响应断言
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<StreamExpect>,
}

impl Expect {
    pub fn is_empty(&self) -> bool {
        self.exit_code.is_none()
            && self.stdout.is_none()
            && self.stderr.is_none()
            && self.status.is_none()
            && self.headers.is_empty()
            && self.body.is_empty()
            && self.stream.as_ref().is_none_or(StreamExpect::is_empty)
    }
}

/// 运算符（期望值是对象且所有键都在此列表中时按运算符解释）
pub const OPERATORS: &[&str] = &[
    "eq",
    "ne",
    "gt",
    "gte",
    "lt",
    "lte",
    "type",
    "exists",
    "contains",
    "startsWith",
    "endsWith",
    "matches",
    "len",
    "oneOf",
    "values",
];

/// `type` 运算符可选值
pub const TYPES: &[&str] = &[
    "string", "number", "integer", "boolean", "null", "array", "object",
];

/// 期望值是否为运算符对象
pub fn is_operator_object(v: &Value) -> bool {
    matches!(v, Value::Object(m) if !m.is_empty() && m.keys().all(|k| OPERATORS.contains(&k.as_str())))
}

/// 响应（断言 / 捕获的输入）
pub struct Actual<'a> {
    pub status: u16,
    pub headers: &'a [(String, String)],
    pub body: &'a str,
    /// exec 用例的标准错误（其他协议为空）
    pub stderr: &'a str,
    /// 决定 status 怎么读：gRPC 状态码按名字展示、可写 "NOT_FOUND"
    pub protocol: Protocol,
    /// 流式 / 对话帧（非流式为空）
    pub frames: &'a [crate::engine::Frame],
    /// HTTP 流式响应汇总（非流式为 None）
    pub stream: Option<&'a crate::engine::StreamSummary>,
}

/// 将非心跳流式帧转为标准事件数组（`expect.stream.items` 与 `capture: stream:*` 共用）
pub fn event_array(frames: &[crate::engine::Frame]) -> Value {
    let items: Vec<Value> = frames
        .iter()
        .filter(|f| f.kind != "comment")
        .map(|f| {
            let mut m = Map::new();
            m.insert("kind".into(), Value::String(f.kind.clone()));
            if let Some(ev) = &f.event {
                m.insert("event".into(), Value::String(ev.clone()));
            }
            if let Some(id) = &f.id {
                m.insert("id".into(), Value::String(id.clone()));
            }
            m.insert("atMs".into(), Value::from(f.at_ms));
            let data = serde_json::from_str::<Value>(&f.data)
                .unwrap_or_else(|_| Value::String(f.data.clone()));
            m.insert("data".into(), data);
            Value::Object(m)
        })
        .collect();
    Value::Array(items)
}

/// 求值全部声明式断言（exitCode → stdout → stderr → 状态码 → 响应头 → 响应体，按书写顺序）
pub fn evaluate(expect: &Expect, actual: &Actual<'_>, vars: &Vars) -> Vec<TestOutcome> {
    evaluate_with_redact(expect, actual, vars, &|s| s.to_string())
}

/// 求值全部声明式断言，并在生成截断展示文本（`actual` / `detail`）前先调用 `redact` 脱敏（R-acec）
pub fn evaluate_with_redact(
    expect: &Expect,
    actual: &Actual<'_>,
    vars: &Vars,
    redact: &dyn Fn(&str) -> String,
) -> Vec<TestOutcome> {
    let mut out = vec![];
    if let Some(st) = &expect.exit_code {
        if actual.protocol == Protocol::Exec {
            out.push(status_outcome("exitCode", st, actual, vars));
        } else {
            out.push(outcome("exitCode".into(), Some(EXEC_ONLY.into())));
        }
    }
    for (name, want, text) in [
        ("stdout", &expect.stdout, actual.body),
        ("stderr", &expect.stderr, actual.stderr),
    ] {
        let Some(want) = want else { continue };
        if actual.protocol != Protocol::Exec {
            out.push(outcome(name.into(), Some(EXEC_ONLY.into())));
            continue;
        }
        let want = render(want, vars);
        let text = text.trim_end_matches(['\r', '\n']);
        let detail = check(Some(&Value::String(text.to_string())), &want, false).err();
        out.push(with_actual(
            outcome(format!("{name} {}", describe(&want)), detail),
            Some(clip(text, 120)),
        ));
    }
    if let Some(st) = &expect.status {
        out.push(status_outcome("status", st, actual, vars));
    }
    for (name, want) in &expect.headers {
        let want = render(want, vars);
        let values: Vec<&str> = actual
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect();
        let got = (!values.is_empty()).then(|| Value::String(values.join(", ")));
        let detail = check(got.as_ref(), &want, false).err();
        let shown = match &got {
            Some(Value::String(s)) => clip(s, 120),
            _ => "不存在".to_string(),
        };
        out.push(with_actual(
            outcome(format!("header {name} {}", describe(&want)), detail),
            Some(shown),
        ));
    }
    if !expect.body.is_empty() {
        let parsed: Option<Value> = serde_json::from_str(actual.body).ok();
        for (path, raw) in &expect.body {
            let want = render(raw, vars);
            let loose = from_text_var(raw, vars);
            let expr = format!("body{} {}", display_path(path), describe(&want));
            let root = match &parsed {
                Some(v) => v.clone(),
                None if is_root(path) => Value::String(actual.body.to_string()),
                None => {
                    out.push(outcome(
                        expr,
                        Some(format!("响应体不是 JSON：{}", clip(actual.body, 80))),
                    ));
                    continue;
                }
            };
            let detail = check_path(&root, path, &want, loose).err();
            out.push(with_actual(outcome(expr, detail), actual_at(&root, path)));
        }
    }
    if let Some(se) = expect.stream.as_ref().filter(|s| !s.is_empty()) {
        if actual.protocol != Protocol::Http {
            out.push(outcome(
                "stream".into(),
                Some("expect.stream 只能用在 HTTP 用例".into()),
            ));
        } else if let Some(summary) = actual.stream {
            if let Some(raw) = &se.ttfb_ms {
                let want = render(raw, vars);
                let loose = from_text_var(raw, vars);
                let got = Value::from(summary.ttfb_ms);
                let expr = format!("stream.ttfbMs {}", describe(&want));
                let detail = check(Some(&got), &want, loose).err();
                out.push(with_actual(outcome(expr, detail), Some(show(&got))));
            }
            if let Some(raw) = &se.events {
                let want = render(raw, vars);
                let loose = from_text_var(raw, vars);
                let got = Value::from(summary.event_count);
                let expr = format!("stream.events {}", describe(&want));
                let detail = check(Some(&got), &want, loose).err();
                out.push(with_actual(outcome(expr, detail), Some(show(&got))));
            }
            if let Some(raw) = &se.stop_reason {
                let want = render(raw, vars);
                let loose = from_text_var(raw, vars);
                let got = Value::String(summary.stop_reason.as_str().to_string());
                let expr = format!("stream.stopReason {}", describe(&want));
                let detail = check(Some(&got), &want, loose).err();
                out.push(with_actual(outcome(expr, detail), Some(show(&got))));
            }
            if let Some(raw) = &se.concat {
                let want = render(raw, vars);
                let loose = from_text_var(raw, vars);
                let got = Value::String(summary.concat_text.clone());
                let expr = format!("stream.concat {}", describe(&want));
                // R-acec：断言匹配在原文上进行，但失败展示文本 actual/detail 必须先脱敏再截断
                let redacted_concat = redact(&summary.concat_text);
                let detail = check(Some(&got), &want, loose).err().map(|d| {
                    let raw_shown = show(&got);
                    let red_shown = show(&Value::String(redacted_concat.clone()));
                    d.replace(&raw_shown, &red_shown)
                });
                out.push(with_actual(
                    outcome(expr, detail),
                    Some(clip(&redacted_concat, 120)),
                ));
            }
            if !se.items.is_empty() {
                let root = event_array(actual.frames);
                let redacted_root = redact_json_strings(&root, redact);
                for (path, raw) in &se.items {
                    let want = render(raw, vars);
                    let loose = from_text_var(raw, vars);
                    let expr = format!("stream.items{} {}", display_path(path), describe(&want));
                    let detail =
                        check_path_with_display(&root, &redacted_root, path, &want, loose).err();
                    out.push(with_actual(
                        outcome(expr, detail),
                        actual_at(&redacted_root, path),
                    ));
                }
            }
        } else {
            out.push(outcome(
                "stream".into(),
                Some("响应不是流式响应，无法校验 expect.stream".into()),
            ));
        }
    }
    out
}

const EXEC_ONLY: &str = "exitCode / stdout / stderr 只能用在 exec 用例";

/// 状态码 / 退出码断言：`label` 是 expr 里的名字（`status` 或 `exitCode`），数值都取 `actual.status`
fn status_outcome(label: &str, st: &ExpectStatus, actual: &Actual<'_>, vars: &Vars) -> TestOutcome {
    let show = |c: &u16| {
        if actual.protocol == Protocol::Grpc {
            crate::config::protocols::grpc_code_name(*c)
        } else {
            c.to_string()
        }
    };
    match st.resolve_for(actual.protocol, vars) {
        Ok(list) => {
            let expr = match list.as_slice() {
                [one] => format!("{label} = {}", show(one)),
                many => format!(
                    "{label} ∈ [{}]",
                    many.iter().map(show).collect::<Vec<_>>().join(", ")
                ),
            };
            let pass = list.contains(&actual.status);
            // gRPC 错误状态带上服务端给的说明（grpc-message），不用再去翻元数据
            let why = actual
                .headers
                .iter()
                .find(|(k, _)| actual.protocol == Protocol::Grpc && k == "grpc-message")
                .map(|(_, v)| format!("：{v}"))
                .unwrap_or_default();
            with_actual(
                outcome(
                    expr,
                    (!pass).then(|| format!("实际 {}{why}", show(&actual.status))),
                ),
                Some(clip(&show(&actual.status), 120)),
            )
        }
        Err(e) => outcome(
            format!(
                "{label} = {}",
                match st {
                    ExpectStatus::Var(t) => t.clone(),
                    ExpectStatus::Names(n) => n.join(", "),
                    ExpectStatus::One(c) => c.to_string(),
                    ExpectStatus::Many(v) => format!("{v:?}"),
                }
            ),
            Some(e),
        ),
    }
}

/// 路径实际取到的值（JSON 文本，字符串带引号，截到 120 字符）；路径不存在为「不存在」；
/// `[*]` 为取到的值组成的 JSON 数组文本；路径本身写错时没有实际值
fn actual_at(root: &Value, path: &str) -> Option<String> {
    let sel = select(root, path).ok()?;
    if sel.wildcard {
        let items: Vec<Value> = sel
            .items
            .iter()
            .filter_map(|(_, v)| (*v).cloned())
            .collect();
        return Some(show(&Value::Array(items)));
    }
    Some(match sel.items.first().and_then(|(_, v)| *v) {
        Some(v) => show(v),
        None => "不存在".to_string(),
    })
}

fn with_actual(mut o: TestOutcome, actual: Option<String>) -> TestOutcome {
    o.actual = actual;
    o
}

/// 一组「路径 → 期望」的简短描述（WebSocket 步骤标题用）：`type = "joined"，data.room = 1`
pub fn describe_matchers(m: &Map<String, Value>, vars: &Vars) -> String {
    m.iter()
        .map(|(path, want)| {
            let p = trim_root(path);
            let p = if p.is_empty() { "$" } else { p };
            format!("{p} {}", describe(&render(want, vars)))
        })
        .collect::<Vec<_>>()
        .join("，")
}

/// 捕获结果：成功的变量，以及取不到值的失败断言
pub struct Captured {
    pub vars: Vec<(String, VarVal)>,
    pub failures: Vec<TestOutcome>,
}

/// 按声明从响应中取值写入运行时变量。来源：响应体路径（缺省）、`header:名称`，exec 用例还可写 `exec:stdout` / `exec:stderr` / `exec:exitCode`
pub fn capture(spec: &Map<String, Value>, actual: &Actual<'_>) -> Captured {
    let mut res = Captured {
        vars: vec![],
        failures: vec![],
    };
    let parsed: Option<Value> = serde_json::from_str(actual.body).ok();
    let mut stream_events: Option<Value> = None;
    for (name, from) in spec {
        let Some(from) = from.as_str() else {
            res.failures.push(outcome(
                format!("capture {name}"),
                Some("来源必须是字符串：响应体路径或 header:名称".into()),
            ));
            continue;
        };
        let expr = format!("capture {name} ← {from}");
        if let Some(sub) = from.strip_prefix("stream:") {
            if actual.protocol != Protocol::Http {
                res.failures
                    .push(outcome(expr, Some("stream: 来源只能用在 HTTP 用例".into())));
                continue;
            }
            let Some(summary) = actual.stream else {
                res.failures.push(outcome(
                    expr,
                    Some("响应不是流式响应，无法从 stream: 捕获".into()),
                ));
                continue;
            };
            let path = sub.trim();
            if path == "concat" {
                res.vars
                    .push((name.clone(), VarVal::Str(summary.concat_text.clone())));
                continue;
            }
            if path.is_empty() {
                res.failures.push(outcome(
                    expr,
                    Some("stream: 后面写 concat 或事件数组路径（如 stream:[-1].id）".into()),
                ));
                continue;
            }
            let root = stream_events.get_or_insert_with(|| event_array(actual.frames));
            match select(root, path) {
                Ok(sel) if sel.wildcard => res.failures.push(outcome(
                    expr,
                    Some("捕获路径不能包含 [*]：请写出具体下标".into()),
                )),
                Ok(sel) => match sel.items.first().and_then(|(_, v)| *v) {
                    Some(v) => res.vars.push((name.clone(), to_var(v))),
                    None => res.failures.push(outcome(
                        expr,
                        Some(format!("流式事件中没有 {}", trim_root(path))),
                    )),
                },
                Err(e) => res.failures.push(outcome(expr, Some(e))),
            }
            continue;
        }
        if let Some(what) = from.strip_prefix("exec:") {
            if actual.protocol != Protocol::Exec {
                res.failures.push(outcome(
                    expr,
                    Some("exec:stdout 这类来源只能用在 exec 用例".into()),
                ));
                continue;
            }
            let text = |t: &str| VarVal::Str(t.trim_end_matches(['\r', '\n']).to_string());
            match what.trim() {
                "stdout" => res.vars.push((name.clone(), text(actual.body))),
                "stderr" => res.vars.push((name.clone(), text(actual.stderr))),
                "exitCode" => res
                    .vars
                    .push((name.clone(), to_var(&Value::from(actual.status)))),
                _ => res.failures.push(outcome(
                    expr,
                    Some("exec: 后面写 stdout / stderr / exitCode".into()),
                )),
            }
            continue;
        }
        if actual.protocol == Protocol::Exec && from.starts_with("header:") {
            res.failures
                .push(outcome(expr, Some("exec 用例没有响应头".into())));
            continue;
        }
        if let Some(h) = from.strip_prefix("header:") {
            match actual
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(h.trim()))
            {
                Some((_, v)) => res.vars.push((name.clone(), VarVal::Str(v.clone()))),
                None => res.failures.push(outcome(
                    expr,
                    Some(format!("响应中没有响应头 {}", h.trim())),
                )),
            }
            continue;
        }
        let Some(root) = &parsed else {
            res.failures.push(outcome(
                expr,
                Some(format!("响应体不是 JSON：{}", clip(actual.body, 80))),
            ));
            continue;
        };
        match select(root, from) {
            Ok(sel) if sel.wildcard => res.failures.push(outcome(
                expr,
                Some("捕获路径不能包含 [*]：请写出具体下标".into()),
            )),
            Ok(sel) => match sel.items.first().and_then(|(_, v)| *v) {
                Some(v) => res.vars.push((name.clone(), to_var(v))),
                None => res.failures.push(outcome(
                    expr,
                    Some(format!("响应中没有 {}", trim_root(from))),
                )),
            },
            Err(e) => res.failures.push(outcome(expr, Some(e))),
        }
    }
    res
}

/// 校验期望值本身的写法（validate 用）：返回问题描述
pub fn lint_matcher(want: &Value) -> Vec<String> {
    let Value::Object(m) = want else {
        return vec![];
    };
    if !is_operator_object(want) {
        // 混了运算符名和普通字段：多半是拼错了运算符
        let unknown: Vec<&String> = m
            .keys()
            .filter(|k| !OPERATORS.contains(&k.as_str()))
            .collect();
        if unknown.len() < m.len() {
            return vec![format!(
                "运算符对象里有未知运算符 {}（可用：{}）",
                unknown
                    .iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join("、"),
                OPERATORS.join(" / ")
            )];
        }
        // 只有一个拼错的运算符（{"lenn": 1}、{"startswith": "x"}）：会被当成整体比较对象，运行时才失败
        let near: Vec<String> = m
            .keys()
            .filter_map(|k| near_operator(k).map(|op| format!("{k} → {op}")))
            .collect();
        if !near.is_empty() {
            return vec![format!(
                "{} 不是运算符，是不是想写 {}？要整体比较对象请写 {{\"eq\": {{…}}}}",
                near.iter()
                    .map(|n| n.split(" → ").next().unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("、"),
                near.iter()
                    .map(|n| n.split(" → ").nth(1).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("、")
            )];
        }
        return vec![];
    }
    let mut issues = vec![];
    for (op, arg) in m {
        let ok = match op.as_str() {
            "gt" | "gte" | "lt" | "lte" => arg.is_number() || is_placeholder(arg),
            "type" => arg.as_str().is_some_and(|t| TYPES.contains(&t)),
            "exists" => arg.is_boolean(),
            "startsWith" | "endsWith" => arg.is_string(),
            "matches" => arg.as_str().is_some_and(|r| regex::Regex::new(r).is_ok()),
            "len" => arg.is_number() || is_operator_object(arg) || is_placeholder(arg),
            "oneOf" => arg.is_array(),
            "values" => arg.is_array() || arg.is_string(),
            _ => true,
        };
        if !ok {
            issues.push(match op.as_str() {
                "type" => format!("type 只能是 {}", TYPES.join(" / ")),
                "matches" => format!("matches 不是合法的正则：{arg}"),
                _ => format!("{op} 的参数不合法：{arg}"),
            });
        }
    }
    issues
}

/// 与某个运算符只差大小写或一两个字母的键（拼写错误）
fn near_operator(key: &str) -> Option<&'static str> {
    fn distance(a: &str, b: &str) -> usize {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        for (i, ca) in a.iter().enumerate() {
            let mut cur = vec![i + 1];
            for (j, cb) in b.iter().enumerate() {
                cur.push(
                    (prev[j] + usize::from(ca != cb))
                        .min(prev[j + 1] + 1)
                        .min(cur[j] + 1),
                );
            }
            prev = cur;
        }
        prev[b.len()]
    }
    let k = key.to_lowercase();
    // 常见的普通字段名，不当成拼写错误
    if matches!(
        k.as_str(),
        "value" | "values_" | "name" | "names" | "types" | "id" | "ids" | "length" | "size"
    ) && !OPERATORS.contains(&key)
    {
        return None;
    }
    OPERATORS.iter().copied().find(|op| {
        let o = op.to_lowercase();
        k == o
            || (o.len() >= 3
                && k.len() >= 3
                && distance(&k, &o) <= if o.len() >= 6 { 2 } else { 1 })
    })
}

/// 路径写法是否合法（validate 用）
pub fn lint_path(path: &str) -> Option<String> {
    parse_path(path).err()
}

/// 按路径从 JSON 取单个值（不支持 `[*]` 通配符）
pub fn select_value<'a>(root: &'a Value, path: &str) -> Result<Option<&'a Value>, String> {
    let sel = select(root, path)?;
    if sel.wildcard {
        return Err("路径不能包含 [*]".into());
    }
    Ok(sel.items.first().and_then(|(_, v)| *v))
}

// ---------------------------------------------------------------- 路径

#[derive(Debug, Clone, PartialEq)]
enum Seg {
    Key(String),
    Index(usize),
    NegIndex(usize),
    All,
}

struct Selection<'a> {
    /// (具体路径, 值)；None = 该位置没有这个字段（[*] 展开后的元素缺字段同样保留，不会被悄悄跳过）
    items: Vec<(String, Option<&'a Value>)>,
    wildcard: bool,
}

fn is_root(path: &str) -> bool {
    matches!(path.trim(), "" | "$")
}

fn trim_root(path: &str) -> &str {
    let p = path.trim();
    p.strip_prefix("$.")
        .or_else(|| p.strip_prefix('$'))
        .unwrap_or(p)
}

fn display_path(path: &str) -> String {
    match trim_root(path) {
        "" => String::new(),
        p if p.starts_with('[') => p.to_string(),
        p => format!(".{p}"),
    }
}

fn parse_path(path: &str) -> Result<Vec<Seg>, String> {
    let p = trim_root(path);
    let mut segs = vec![];
    if p.is_empty() {
        return Ok(segs);
    }
    for part in p.split('.') {
        if part.is_empty() {
            return Err(format!("路径 {path} 有空段（连续的 . ）"));
        }
        let (head, mut rest) = match part.find('[') {
            Some(i) => (&part[..i], &part[i..]),
            None => (part, ""),
        };
        match head {
            "" => {}
            "*" => segs.push(Seg::All),
            h => segs.push(match h.parse::<usize>() {
                Ok(n) => Seg::Index(n),
                Err(_) => Seg::Key(h.to_string()),
            }),
        }
        while !rest.is_empty() {
            let close = rest
                .find(']')
                .ok_or_else(|| format!("路径 {path} 的 [ 没有闭合"))?;
            let inner = rest[1..close].trim();
            segs.push(match inner {
                "*" => Seg::All,
                s if s.starts_with('-') => {
                    let n: usize = s[1..].parse().ok().filter(|&n| n > 0).ok_or_else(|| {
                        format!("路径 {path} 的 [{inner}] 不是下标（用 [0] / [-1] / [*]）")
                    })?;
                    Seg::NegIndex(n)
                }
                n => Seg::Index(n.parse().map_err(|_| {
                    format!("路径 {path} 的 [{n}] 不是下标（用 [0] / [-1] / [*]）")
                })?),
            });
            rest = &rest[close + 1..];
            if !rest.is_empty() && !rest.starts_with('[') {
                return Err(format!("路径 {path} 的 ] 后面应接 . 或 ["));
            }
        }
    }
    Ok(segs)
}

fn select<'a>(root: &'a Value, path: &str) -> Result<Selection<'a>, String> {
    let segs = parse_path(path)?;
    let wildcard = segs.contains(&Seg::All);
    let mut cur: Vec<(String, Option<&Value>)> = vec![(String::new(), Some(root))];
    for seg in &segs {
        let mut next = vec![];
        for (at, v) in cur {
            match (seg, v) {
                (Seg::Key(k), v) => next.push((
                    format!("{at}.{k}"),
                    v.and_then(|v| v.as_object()).and_then(|m| m.get(k)),
                )),
                (Seg::Index(i), v) => next.push((
                    format!("{at}[{i}]"),
                    v.and_then(|v| match v {
                        Value::Array(a) => a.get(*i),
                        Value::Object(m) => m.get(&i.to_string()),
                        _ => None,
                    }),
                )),
                (Seg::NegIndex(n), v) => next.push((
                    format!("{at}[-{n}]"),
                    v.and_then(|v| match v {
                        Value::Array(a) => a.len().checked_sub(*n).and_then(|idx| a.get(idx)),
                        _ => None,
                    }),
                )),
                (Seg::All, Some(Value::Array(a))) => next.extend(
                    a.iter()
                        .enumerate()
                        .map(|(i, x)| (format!("{at}[{i}]"), Some(x))),
                ),
                (Seg::All, Some(Value::Object(m))) => {
                    next.extend(m.iter().map(|(k, x)| (format!("{at}.{k}"), Some(x))))
                }
                (Seg::All, _) => next.push((format!("{at}[*]"), None)),
            }
        }
        cur = next;
    }
    Ok(Selection {
        items: cur,
        wildcard,
    })
}

fn check_path(root: &Value, path: &str, want: &Value, loose: bool) -> Result<(), String> {
    check_path_with_display(root, root, path, want, loose)
}

/// 断言真假判定基于真实未脱敏的 `root`，失败展示文本中的实际值改用已脱敏的 `display_root`（R-acec）
fn check_path_with_display(
    root: &Value,
    display_root: &Value,
    path: &str,
    want: &Value,
    loose: bool,
) -> Result<(), String> {
    let sel = select(root, path)?;
    let disp_sel = select(display_root, path)?;
    let swap_shown = |err: String, raw: Option<&Value>, disp: Option<&Value>| match (raw, disp) {
        (Some(r), Some(d)) if r != d => err.replace(&show(r), &show(d)),
        _ => err,
    };
    if !sel.wildcard {
        let raw_v = sel.items.first().and_then(|(_, v)| *v);
        let disp_v = disp_sel.items.first().and_then(|(_, v)| *v);
        return check(raw_v, want, loose).map_err(|e| swap_shown(e, raw_v, disp_v));
    }
    // values：比较收集到的整列（按顺序）；同一对象里的其他运算符仍逐个元素检查
    if let Some(expected) = want
        .as_object()
        .filter(|_| is_operator_object(want))
        .and_then(|m| m.get("values"))
    {
        let got: Vec<Option<&Value>> = sel.items.iter().map(|(_, v)| *v).collect();
        let disp_got: Vec<Option<&Value>> = disp_sel.items.iter().map(|(_, v)| *v).collect();
        values_eq(&got, expected).map_err(|e| {
            let format_list = |items: &[Option<&Value>]| {
                clip(
                    &items
                        .iter()
                        .map(|g| {
                            g.map(|v| v.to_string())
                                .unwrap_or_else(|| "（缺失）".into())
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                    160,
                )
            };
            e.replace(&format_list(&got), &format_list(&disp_got))
        })?;
        let mut rest = want.as_object().cloned().unwrap_or_default();
        rest.remove("values");
        if rest.is_empty() {
            return Ok(());
        }
        return check_path_with_display(root, display_root, path, &Value::Object(rest), loose);
    }
    // [*]：每个元素都要满足；一个都没有视为失败（除非期望不存在）
    if sel.items.is_empty() {
        return match want_absent(want) {
            true => Ok(()),
            false => Err(format!("没有匹配 {} 的元素（数组为空）", trim_root(path))),
        };
    }
    for ((at, v), (_, dv)) in sel.items.iter().zip(disp_sel.items.iter()) {
        if let Err(e) = check(*v, want, loose) {
            let e = swap_shown(e, *v, *dv);
            return Err(format!(
                "{}：{e}（共 {} 个）",
                at.trim_start_matches('.'),
                sel.items.len()
            ));
        }
    }
    Ok(())
}

/// 收集到的值按顺序等于期望：期望写数组，或逗号分隔的文本（如数据行里的 "101,102,103"）
fn values_eq(got: &[Option<&Value>], expected: &Value) -> Result<(), String> {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let ok = match expected {
        Value::Array(want) => {
            want.len() == got.len()
                && want
                    .iter()
                    .zip(got)
                    .all(|(w, g)| g.is_some_and(|g| json_eq(g, w)))
        }
        Value::String(s) => {
            let want: Vec<&str> = if s.trim().is_empty() {
                vec![]
            } else {
                s.split(',').map(str::trim).collect()
            };
            want.len() == got.len()
                && want
                    .iter()
                    .zip(got)
                    .all(|(w, g)| g.is_some_and(|g| text(g) == *w))
        }
        _ => return Err("values 的参数是数组，或逗号分隔的文本".into()),
    };
    if ok {
        return Ok(());
    }
    let shown: Vec<String> = got
        .iter()
        .map(|g| {
            g.map(|v| v.to_string())
                .unwrap_or_else(|| "（缺失）".into())
        })
        .collect();
    // 逗号文本按列表展示，与实际值同一格式，便于逐个对照
    let want = match expected {
        Value::String(s) => format!(
            "[{}]",
            s.split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => show(other),
    };
    Err(format!(
        "期望依次为 {}，实际 [{}]（共 {} 个）",
        clip(&want, 160),
        clip(&shown.join(", "), 160),
        got.len()
    ))
}

fn want_absent(want: &Value) -> bool {
    matches!(want, Value::Object(m) if is_operator_object(want) && m.get("exists") == Some(&Value::Bool(false)))
}

// ---------------------------------------------------------------- 匹配

/// 期望值整个是 `{{变量}}` 且变量是文本（环境文件 / CSV 的变量都是文本）：与数字 / 布尔按文本比较，
/// 这样 `"data.uid": "{{uid}}"` 不用关心变量来自哪一层；直接写在文件里的 "42" 仍严格区分类型
fn from_text_var(raw: &Value, vars: &Vars) -> bool {
    matches!(raw, Value::String(s) if single_placeholder(s).is_some_and(|(name, tag)| tag.is_none() && matches!(vars.get(name), Some(VarVal::Str(_)))))
}

fn text_eq(a: &Value, want: &Value) -> bool {
    match (a, want) {
        (Value::Number(n), Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .zip(n.as_f64())
            .is_some_and(|(x, y)| x == y),
        (Value::Bool(b), Value::String(s)) => s.trim() == b.to_string(),
        _ => false,
    }
}

fn check(actual: Option<&Value>, want: &Value, loose: bool) -> Result<(), String> {
    if !is_operator_object(want) {
        return match actual {
            None => Err(format!("字段不存在（期望 {}）", show(want))),
            Some(a) if json_eq(a, want) || (loose && text_eq(a, want)) => Ok(()),
            Some(a) => Err(mismatch(want, a)),
        };
    }
    let ops = want.as_object().expect("运算符对象");
    if let Some(Value::Bool(should)) = ops.get("exists") {
        return match (actual.is_some(), *should) {
            (true, true) | (false, false) => match actual {
                Some(a) => check_ops(a, ops),
                None => Ok(()),
            },
            (false, true) => Err("字段不存在".into()),
            (true, false) => Err(format!(
                "期望不存在，实际 {}",
                show(actual.unwrap_or(&Value::Null))
            )),
        };
    }
    match actual {
        None => Err(format!("字段不存在（期望 {}）", describe(want))),
        Some(a) => check_ops(a, ops),
    }
}

fn check_ops(a: &Value, ops: &Map<String, Value>) -> Result<(), String> {
    let mut errs = vec![];
    for (op, arg) in ops {
        if let Err(e) = check_op(a, op, arg) {
            errs.push(e);
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("；"))
    }
}

fn check_op(a: &Value, op: &str, arg: &Value) -> Result<(), String> {
    let num = |v: &Value| v.as_f64();
    // 参数来自文本变量（"{{min}}" → "3"）时按数字理解
    let arg_num = |v: &Value| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    };
    let fail = |what: String| Err(format!("{what}，实际 {}", show(a)));
    match op {
        "exists" => Ok(()),
        "eq" => {
            if json_eq(a, arg) {
                Ok(())
            } else {
                Err(mismatch(arg, a))
            }
        }
        "ne" => {
            if json_eq(a, arg) {
                fail(format!("期望不等于 {}", show(arg)))
            } else {
                Ok(())
            }
        }
        "gt" | "gte" | "lt" | "lte" => match (num(a), arg_num(arg)) {
            (Some(x), Some(y)) => {
                let ok = match op {
                    "gt" => x > y,
                    "gte" => x >= y,
                    "lt" => x < y,
                    _ => x <= y,
                };
                if ok {
                    Ok(())
                } else {
                    fail(format!("期望 {} {}", op_symbol(op), show(arg)))
                }
            }
            (None, _) => fail(format!("期望数字 {} {}", op_symbol(op), show(arg))),
            (_, None) => Err(format!("{op} 的参数不是数字：{}", show(arg))),
        },
        "type" => {
            let t = arg.as_str().unwrap_or_default();
            let ok = match t {
                "string" => a.is_string(),
                "number" => a.is_number(),
                "integer" => a.as_f64().is_some_and(|f| f.fract() == 0.0),
                "boolean" => a.is_boolean(),
                "null" => a.is_null(),
                "array" => a.is_array(),
                "object" => a.is_object(),
                _ => return Err(format!("type 只能是 {}", TYPES.join(" / "))),
            };
            if ok {
                Ok(())
            } else {
                fail(format!("期望类型 {t}（实际类型 {}）", type_name(a)))
            }
        }
        "contains" => {
            let ok = match (a, arg) {
                (Value::String(s), Value::String(sub)) => s.contains(sub.as_str()),
                // 文本里包含数字 / 布尔：按其文本比较（表单里写「包含 3」不必加引号）
                (Value::String(s), x @ (Value::Number(_) | Value::Bool(_))) => {
                    s.contains(x.to_string().as_str())
                }
                (Value::Array(items), x) => items.iter().any(|i| json_eq(i, x)),
                (Value::Object(m), Value::String(k)) => m.contains_key(k),
                _ => false,
            };
            if ok {
                Ok(())
            } else {
                fail(format!("期望包含 {}", show(arg)))
            }
        }
        "startsWith" | "endsWith" => match (a.as_str(), arg.as_str()) {
            (Some(s), Some(p)) => {
                let ok = if op == "startsWith" {
                    s.starts_with(p)
                } else {
                    s.ends_with(p)
                };
                if ok {
                    Ok(())
                } else {
                    fail(format!(
                        "期望{} {}",
                        if op == "startsWith" {
                            "以此开头"
                        } else {
                            "以此结尾"
                        },
                        show(arg)
                    ))
                }
            }
            _ => fail(format!("期望字符串 {op} {}", show(arg))),
        },
        "matches" => {
            let pattern = arg.as_str().unwrap_or_default();
            let re =
                regex::Regex::new(pattern).map_err(|e| format!("matches 不是合法的正则：{e}"))?;
            match a.as_str() {
                Some(s) if re.is_match(s) => Ok(()),
                _ => fail(format!("期望匹配正则 {pattern}")),
            }
        }
        "len" => {
            let n = match a {
                Value::String(s) => s.chars().count(),
                Value::Array(x) => x.len(),
                Value::Object(m) => m.len(),
                _ => return fail("期望有长度（字符串 / 数组 / 对象）".into()),
            };
            let n = Value::from(n);
            match arg {
                x if is_operator_object(x) => {
                    check(Some(&n), x, false).map_err(|e| format!("长度不符：{e}"))
                }
                x => {
                    if json_eq(&n, x) || text_eq(&n, x) {
                        Ok(())
                    } else {
                        Err(format!("期望长度 {}，实际长度 {n}", show(x)))
                    }
                }
            }
        }
        "values" => {
            let items: Vec<Option<&Value>> = match a {
                Value::Array(x) => x.iter().map(Some).collect(),
                other => vec![Some(other)],
            };
            values_eq(&items, arg)
        }
        "oneOf" => match arg.as_array() {
            Some(opts) if opts.iter().any(|o| json_eq(a, o)) => Ok(()),
            Some(_) => fail(format!("期望是 {} 之一", show(arg))),
            None => Err("oneOf 的参数必须是数组".into()),
        },
        other => Err(format!("未知运算符 {other}")),
    }
}

fn op_symbol(op: &str) -> &'static str {
    match op {
        "gt" => ">",
        "gte" => "≥",
        "lt" => "<",
        _ => "≤",
    }
}

/// 相等：数字按数值比较（1 与 1.0 相等），其余结构递归比较
fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            match (x.as_i64(), y.as_i64(), x.as_u64(), y.as_u64()) {
                (Some(i), Some(j), _, _) => i == j,
                (_, _, Some(i), Some(j)) => i == j,
                _ => x.as_f64() == y.as_f64(),
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(i, j)| json_eq(i, j))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| json_eq(v, w)))
        }
        _ => a == b,
    }
}

fn mismatch(want: &Value, got: &Value) -> String {
    let same_text = matches!((want, got), (Value::String(s), Value::Number(_) | Value::Bool(_)) | (Value::Number(_) | Value::Bool(_), Value::String(s)) if *s == value_text(if want.is_string() { got } else { want }));
    if same_text {
        format!(
            "期望 {}（{}），实际 {}（{}）：类型不同",
            show(want),
            type_name(want),
            show(got),
            type_name(got)
        )
    } else {
        format!("期望 {}，实际 {}", show(want), show(got))
    }
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "字符串",
        Value::Number(_) => "数字",
        Value::Bool(_) => "布尔",
        Value::Null => "null",
        Value::Array(_) => "数组",
        Value::Object(_) => "对象",
    }
}

/// 期望值的可读描述：`= 0` / `> 0 · len 2`
pub fn describe(want: &Value) -> String {
    if !is_operator_object(want) {
        return format!("= {}", show(want));
    }
    want.as_object()
        .expect("运算符对象")
        .iter()
        .map(|(op, arg)| match op.as_str() {
            "eq" => format!("= {}", show(arg)),
            "ne" => format!("≠ {}", show(arg)),
            "gt" | "gte" | "lt" | "lte" => format!("{} {}", op_symbol(op), show(arg)),
            "exists" => {
                if arg == &Value::Bool(false) {
                    "不存在".into()
                } else {
                    "存在".into()
                }
            }
            "len" if is_operator_object(arg) => format!("len {}", describe(arg)),
            "values" => format!("依次为 {}", show(arg)),
            other => format!("{other} {}", show(arg)),
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn show(v: &Value) -> String {
    clip(&v.to_string(), 120)
}

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}…", s.chars().take(max).collect::<String>())
}

fn redact_json_strings(v: &Value, redact: &dyn Fn(&str) -> String) -> Value {
    match v {
        Value::String(s) => Value::String(redact(s)),
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|x| redact_json_strings(x, redact)).collect())
        }
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (k.clone(), redact_json_strings(x, redact)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn outcome(expr: String, detail: Option<String>) -> TestOutcome {
    TestOutcome {
        expr,
        pass: detail.is_none(),
        detail,
        actual: None,
    }
}

// ---------------------------------------------------------------- 变量

fn is_placeholder(v: &Value) -> bool {
    v.as_str().is_some_and(|s| single_placeholder(s).is_some())
}

/// 整个字符串恰好是一个 `{{name}}` / `{{name:type}}` → (name, type)
fn single_placeholder(s: &str) -> Option<(&str, Option<&str>)> {
    let inner = s.trim().strip_prefix("{{")?.strip_suffix("}}")?;
    if inner.contains("{{") || inner.contains("}}") || inner.trim_start().starts_with('%') {
        return None;
    }
    let inner = inner.trim();
    Some(match inner.split_once(':') {
        Some((n, t)) => (n.trim(), Some(t.trim())),
        None => (inner, None),
    })
}

/// 渲染期望值中的变量：整值占位符保留原类型（`:number` / `:bool` 强制转换），其余字符串按文本渲染
fn render(v: &Value, vars: &Vars) -> Value {
    match v {
        Value::String(s) => {
            if let Some((name, tag)) = single_placeholder(s) {
                if let Some(val) = vars.get(name) {
                    return match (tag, val) {
                        (Some("number"), x) => x
                            .to_render()
                            .parse::<f64>()
                            .ok()
                            .map(num_value)
                            .unwrap_or_else(|| Value::String(x.to_render())),
                        (Some("bool"), x) => match x.to_render().as_str() {
                            "true" => Value::Bool(true),
                            "false" => Value::Bool(false),
                            other => Value::String(other.to_string()),
                        },
                        (_, VarVal::Num(n)) => num_value(*n),
                        (_, VarVal::Bool(b)) => Value::Bool(*b),
                        (_, VarVal::Str(x)) => Value::String(x.clone()),
                    };
                }
            }
            Value::String(vars.render(s))
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| render(x, vars)).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (k.clone(), render(x, vars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn num_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

/// 捕获值 → 运行时变量：数字 / 布尔保留类型；超出安全整数范围的数字保留原文字符串
fn to_var(v: &Value) -> VarVal {
    match v {
        Value::String(s) => VarVal::Str(s.clone()),
        Value::Bool(b) => VarVal::Bool(*b),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) if i.unsigned_abs() > (1u64 << 53) => VarVal::Str(n.to_string()),
            (None, _) if n.as_u64().is_some() => VarVal::Str(n.to_string()),
            (_, Some(f)) => VarVal::Num(f),
            _ => VarVal::Str(n.to_string()),
        },
        Value::Null => VarVal::Str(String::new()),
        other => VarVal::Str(other.to_string()),
    }
}

/// 期望值 / 捕获来源里引用的变量名（依赖分析与未定义变量检查用）
pub fn referenced_texts(expect: &Expect) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => out.push(s.clone()),
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(m) => m.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let mut out = vec![];
    for st in [&expect.exit_code, &expect.status] {
        if let Some(ExpectStatus::Var(t)) = st {
            out.push(t.clone());
        }
    }
    expect
        .stdout
        .iter()
        .chain(expect.stderr.iter())
        .chain(expect.headers.values())
        .chain(expect.body.values())
        .for_each(|v| walk(v, &mut out));
    if let Some(se) = &expect.stream {
        se.ttfb_ms
            .iter()
            .chain(se.events.iter())
            .chain(se.stop_reason.iter())
            .chain(se.concat.iter())
            .chain(se.items.values())
            .for_each(|v| walk(v, &mut out));
    }
    out
}

// ---------------------------------------------------------------- 表单 ↔ 文件（Desktop 断言表格）

/// 表单里的条件：(写入文件的运算符, 界面文字)。`=` 表示直接写字面量（相等），`json` 表示原样编辑整个期望值
pub const FORM_OPS: &[(&str, &str)] = &[
    ("=", "等于"),
    ("ne", "不等于"),
    ("gt", "大于"),
    ("gte", "大于等于"),
    ("lt", "小于"),
    ("lte", "小于等于"),
    ("type", "类型是"),
    ("exists", "存在"),
    ("contains", "包含"),
    ("startsWith", "开头是"),
    ("endsWith", "结尾是"),
    ("matches", "匹配正则"),
    ("len", "长度"),
    ("oneOf", "属于其一"),
    ("values", "依次等于"),
    ("json", "组合（JSON）"),
];

/// 单行 JSON，逗号 / 冒号后带空格（和手写的样子一致）
pub fn inline_json(v: &Value) -> String {
    match v {
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, x)| format!("{}: {}", Value::String(k.clone()), inline_json(x)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(inline_json).collect::<Vec<_>>().join(", ")
        ),
        other => other.to_string(),
    }
}

/// 参数按原文处理（不解析 JSON）的运算符
const TEXT_OPS: &[&str] = &["type", "startsWith", "endsWith", "matches"];

/// 表单值文本 → JSON：能按 JSON 解析的（数字 / true / null / "引号字符串" / 数组 / 对象）按 JSON，其余是字符串
pub fn parse_literal(text: &str) -> Value {
    let t = text.trim();
    if t.is_empty() {
        return Value::String(String::new());
    }
    serde_json::from_str(t).unwrap_or_else(|_| Value::String(text.to_string()))
}

/// JSON → 表单值文本（parse_literal 的逆：会被误读成别的类型的字符串才加引号）
pub fn literal_text(v: &Value) -> String {
    match v {
        Value::String(s) if parse_literal(s) == *v => s.clone(),
        other => other.to_string(),
    }
}

/// 文件里的期望值 → 表单 (条件, 值文本)
pub fn split_matcher(want: &Value) -> (&'static str, String) {
    let op_of = |k: &str| FORM_OPS.iter().map(|(op, _)| *op).find(|op| *op == k);
    if let Value::Object(m) = want {
        if is_operator_object(want) {
            if m.len() == 1 {
                let (k, arg) = m.iter().next().expect("one entry");
                if k == "eq" && !is_operator_object(arg) {
                    return ("=", literal_text(arg));
                }
                match (op_of(k), arg) {
                    (Some(op), Value::String(s)) if TEXT_OPS.contains(&op) => {
                        return (op, s.clone())
                    }
                    (Some(op), _) if TEXT_OPS.contains(&op) => {}
                    (Some("exists"), Value::Bool(b)) => return ("exists", b.to_string()),
                    (Some("exists"), _) => {}
                    (Some(op), arg) => return (op, literal_text(arg)),
                    (None, _) => {}
                }
            }
            return ("json", inline_json(want));
        }
    }
    ("=", literal_text(want))
}

/// 表单 (条件, 值文本) → 文件里的期望值
pub fn join_matcher(op: &str, text: &str) -> Result<Value, String> {
    let one = |op: &str, v: Value| Value::Object(Map::from_iter([(op.to_string(), v)]));
    Ok(match op {
        "=" => parse_literal(text),
        "json" => serde_json::from_str(text.trim())
            .map_err(|e| format!("「组合（JSON）」不是合法 JSON：{e}"))?,
        "exists" => match text.trim() {
            "" | "true" | "是" => one(op, Value::Bool(true)),
            "false" | "否" => one(op, Value::Bool(false)),
            t => return Err(format!("「存在」的值写 true 或 false（现在是 {t}）")),
        },
        "type" => {
            let t = text.trim();
            if !TYPES.contains(&t) {
                return Err(format!(
                    "「类型是」可选：{}（现在是 {t:?}）",
                    TYPES.join(" / ")
                ));
            }
            one(op, Value::String(t.into()))
        }
        "oneOf" => match parse_literal(text) {
            v @ Value::Array(_) => one(op, v),
            _ => {
                return Err(r#"「属于其一」的值写成 JSON 数组，如 ["a", "b"] 或 [200, 201]"#.into())
            }
        },
        op if TEXT_OPS.contains(&op) => one(op, Value::String(text.to_string())),
        op if OPERATORS.contains(&op) => one(op, parse_literal(text)),
        other => return Err(format!("未知条件 {other}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn resp(body: &str) -> (Vec<(String, String)>, String) {
        (
            vec![
                (
                    "Content-Type".into(),
                    "application/json; charset=utf-8".into(),
                ),
                ("X-Trace-Id".into(), "t-9".into()),
            ],
            body.into(),
        )
    }

    fn run(expect: Value, body: &str, vars: &Vars) -> Vec<TestOutcome> {
        let e: Expect = serde_json::from_value(expect).unwrap();
        let (headers, body) = resp(body);
        evaluate(
            &e,
            &Actual {
                status: 200,
                headers: &headers,
                body: &body,
                stderr: "",
                protocol: Protocol::Http,
                frames: &[],
                stream: None,
            },
            vars,
        )
    }

    fn failures(out: &[TestOutcome]) -> Vec<String> {
        out.iter()
            .filter(|t| !t.pass)
            .map(|t| format!("{} → {}", t.expr, t.detail.clone().unwrap_or_default()))
            .collect()
    }

    const BODY: &str = r#"{"code":0,"msg":"ok","data":{"total":2,"big":9223372036854775806,"url":"http://h/x?expires=3600",
        "items":[{"id":1,"price":9.5,"tags":["a"]},{"id":2,"price":0,"tags":[]}],"empty":null}}"#;

    fn actuals(out: &[TestOutcome]) -> Vec<Option<&str>> {
        out.iter().map(|t| t.actual.as_deref()).collect()
    }

    #[test]
    fn actual_status_header_and_body_paths() {
        let out = run(
            json!({"status": 200, "headers": {"x-trace-id": "t-9", "x-none": {"exists": false}, "X-Gone": "a"},
                "body": {"code": 0, "msg": "ok", "data.total": 2, "data.items[0].price": 9.5,
                         "data.empty": null, "data.nope": {"exists": false}, "data.items": {"len": 2}}}),
            BODY,
            &Vars::new(),
        );
        assert_eq!(
            actuals(&out),
            vec![
                Some("200"),
                Some("t-9"),
                Some("不存在"),
                Some("不存在"),
                Some("0"),
                Some("\"ok\""),
                Some("2"),
                Some("9.5"),
                Some("null"),
                Some("不存在"),
                Some(r#"[{"id":1,"price":9.5,"tags":["a"]},{"id":2,"price":0,"tags":[]}]"#),
            ]
        );
        // 通过与失败的断言都带 actual；detail 文案不变
        assert!(out[0].pass && out[0].detail.is_none());
        let bad = run(json!({"body": {"data.total": 3}}), BODY, &Vars::new());
        assert_eq!(bad[0].detail.as_deref(), Some("期望 3，实际 2"));
        assert_eq!(bad[0].actual.as_deref(), Some("2"));
    }

    #[test]
    fn actual_wildcard_status_lists_and_clipping() {
        let out = run(
            json!({"status": [200, 201], "body": {"data.items[*].price": {"gt": -1}, "data.items[*].id": {"values": [1, 2]}, "data.none[*]": {"exists": false}}}),
            BODY,
            &Vars::new(),
        );
        assert_eq!(
            actuals(&out),
            vec![Some("200"), Some("[9.5,0]"), Some("[1,2]"), Some("[]")]
        );
        // 响应头多个值用 ", " 连接
        let e: Expect =
            serde_json::from_value(json!({"headers": {"set-cookie": {"contains": "a"}}})).unwrap();
        let headers = vec![
            ("Set-Cookie".to_string(), "a=1".to_string()),
            ("set-cookie".to_string(), "b=2".to_string()),
        ];
        let out = evaluate(
            &e,
            &Actual {
                status: 200,
                headers: &headers,
                body: "",
                stderr: "",
                protocol: Protocol::Http,
                frames: &[],
                stream: None,
            },
            &Vars::new(),
        );
        assert_eq!(out[0].actual.as_deref(), Some("a=1, b=2"));
        // 超过 120 字符截断
        let long = format!(r#"{{"v":"{}"}}"#, "y".repeat(300));
        let out = run(
            json!({"body": {"v": {"exists": true}}}),
            &long,
            &Vars::new(),
        );
        let a = out[0].actual.clone().unwrap();
        assert_eq!(a.chars().count(), 121, "{a}");
        assert!(a.starts_with("\"yyy") && a.ends_with('…'));
    }

    #[test]
    fn actual_grpc_status_name_and_non_json_body() {
        let e: Expect = serde_json::from_value(json!({"status": "OK", "body": {"id": 1}})).unwrap();
        let out = evaluate(
            &e,
            &Actual {
                status: 5,
                headers: &[],
                body: r#"{"id":1}"#,
                stderr: "",
                protocol: Protocol::Grpc,
                frames: &[],
                stream: None,
            },
            &Vars::new(),
        );
        assert_eq!(actuals(&out), vec![Some("NOT_FOUND"), Some("1")]);
        // 响应体不是 JSON：路径断言没有 actual，detail 不变；`$` 取整个文本
        let e: Expect = serde_json::from_value(json!({"body": {"code": 0, "$": "pong"}})).unwrap();
        let out = evaluate(
            &e,
            &Actual {
                status: 200,
                headers: &[],
                body: "pong",
                stderr: "",
                protocol: Protocol::Http,
                frames: &[],
                stream: None,
            },
            &Vars::new(),
        );
        assert_eq!(out[0].actual, None);
        assert!(out[0]
            .detail
            .as_deref()
            .unwrap()
            .starts_with("响应体不是 JSON"));
        assert_eq!(out[1].actual.as_deref(), Some("\"pong\""));
        // JSON 里不输出空的 actual
        assert!(!serde_json::to_string(&out[0]).unwrap().contains("actual"));
    }

    #[test]
    fn literals_paths_and_wildcards() {
        let out = run(
            json!({"status": [200, 201], "body": {
                "code": 0, "msg": "ok", "data.total": 2.0, "data.items[0].id": 1, "data.items.1.id": 2,
                "data.items[*].id": {"gt": 0}, "data.empty": null, "data.big": 9223372036854775806u64,
                "$.data.items[0].tags": ["a"]
            }}),
            BODY,
            &Vars::new(),
        );
        assert!(failures(&out).is_empty(), "{:?}", failures(&out));
        assert_eq!(out[0].expr, "status ∈ [200, 201]");
        assert_eq!(out[1].expr, "body.code = 0");
    }

    #[test]
    fn failure_details_name_the_field() {
        let out = run(
            json!({"status": 404, "body": {
                "code": 4030001, "data.items[*].price": {"gt": 0}, "data.nope": 1, "data.total": "2",
                "data.items[*].missing": 1
            }}),
            BODY,
            &Vars::new(),
        );
        let f = failures(&out);
        assert_eq!(f[0], "status = 404 → 实际 200");
        assert_eq!(f[1], "body.code = 4030001 → 期望 4030001，实际 0");
        assert_eq!(
            f[2],
            "body.data.items[*].price > 0 → data.items[1].price：期望 > 0，实际 0（共 2 个）"
        );
        assert_eq!(f[3], "body.data.nope = 1 → 字段不存在（期望 1）");
        assert!(f[4].contains("类型不同"), "{}", f[4]);
        assert_eq!(f[5], "body.data.items[*].missing = 1 → data.items[0].missing：字段不存在（期望 1）（共 2 个）");
    }

    #[test]
    fn wildcard_does_not_skip_elements_missing_the_field() {
        let out = run(
            json!({"body": {"items[*].id": {"gt": 0}}}),
            r#"{"items":[{"id":1},{"name":"x"}]}"#,
            &Vars::new(),
        );
        assert_eq!(
            failures(&out),
            ["body.items[*].id > 0 → items[1].id：字段不存在（期望 > 0）（共 2 个）"]
        );
        let out = run(
            json!({"body": {"items[*].id": 1}}),
            r#"{"items":[]}"#,
            &Vars::new(),
        );
        assert!(failures(&out)[0].contains("数组为空"));
    }

    #[test]
    fn operators() {
        let ok = run(
            json!({"headers": {"content-type": {"contains": "json"}}, "body": {
                "msg": {"type": "string", "len": 2, "oneOf": ["ok", "fine"], "ne": "bad", "matches": "^o"},
                "data.url": {"startsWith": "http://", "endsWith": "3600", "contains": "expires"},
                "data.items": {"len": {"gte": 2}, "type": "array"},
                "data.items[0].tags": {"contains": "a"},
                "data.total": {"gte": 2, "lt": 3, "type": "integer"},
                "data.nope": {"exists": false},
                "data.empty": {"exists": true, "type": "null"},
                "data.items[*].nope": {"exists": false},
                "data": {"contains": "total"}
            }}),
            BODY,
            &Vars::new(),
        );
        assert!(failures(&ok).is_empty(), "{:?}", failures(&ok));
        let bad = run(
            json!({"body": {"msg": {"len": 3, "type": "number"}, "data.total": {"exists": false}}}),
            BODY,
            &Vars::new(),
        );
        let f = failures(&bad);
        assert!(
            f[0].contains("期望长度 3，实际长度 2") && f[0].contains("期望类型 number"),
            "{f:?}"
        );
        assert!(f[1].contains("期望不存在"), "{f:?}");
    }

    #[test]
    fn operator_like_response_objects_compare_literally() {
        // 普通对象里混有非运算符键 → 整体相等比较，而不是被当成运算符
        let out = run(
            json!({"body": {"$": {"code": 0, "type": "x"}}}),
            r#"{"code":0,"type":"x"}"#,
            &Vars::new(),
        );
        assert!(failures(&out).is_empty());
        let out = run(
            json!({"body": {"$": {"eq": {"type": "x"}}}}),
            r#"{"type":"x"}"#,
            &Vars::new(),
        );
        assert!(failures(&out).is_empty(), "{:?}", failures(&out));
    }

    #[test]
    fn variables_keep_native_types() {
        let mut vars = Vars::new();
        vars.push_layer(
            [
                ("total".to_string(), VarVal::Num(2.0)),
                ("csvTotal".to_string(), VarVal::Str("2".into())),
                ("base".to_string(), VarVal::Str("http://h".into())),
            ]
            .into_iter()
            .collect(),
        );
        let out = run(
            json!({"body": {"data.total": "{{total}}", "data.items": {"len": "{{csvTotal:number}}"}, "data.url": {"startsWith": "{{base}}/"}}}),
            BODY,
            &vars,
        );
        assert!(failures(&out).is_empty(), "{:?}", failures(&out));
        // 文本变量（环境文件 / CSV）与数字按文本比较；运算符参数同样可用；直接写的 "2" 仍严格区分类型
        let out = run(
            json!({"body": {"data.total": "{{csvTotal}}", "data.items": {"len": "{{csvTotal}}"}, "code": {"lt": "{{csvTotal}}"}}}),
            BODY,
            &vars,
        );
        assert!(failures(&out).is_empty(), "{:?}", failures(&out));
        let out = run(json!({"body": {"data.total": "2"}}), BODY, &vars);
        assert!(failures(&out)[0].contains("类型不同"));
        let out = run(json!({"body": {"data.total": "{{base}}"}}), BODY, &vars);
        assert!(failures(&out)[0].contains("期望 \"http://h\""));
    }

    #[test]
    fn status_from_row_variable() {
        let mut vars = Vars::new();
        vars.push_layer(
            [
                ("st".to_string(), VarVal::Num(200.0)),
                ("many".to_string(), VarVal::Str("201, 200".into())),
                ("bad".to_string(), VarVal::Str("ok".into())),
            ]
            .into_iter()
            .collect(),
        );
        let out = run(json!({"status": "{{st}}"}), BODY, &vars);
        assert_eq!((out[0].expr.as_str(), out[0].pass), ("status = 200", true));
        let out = run(json!({"status": "{{many}}"}), BODY, &vars);
        assert_eq!(
            (out[0].expr.as_str(), out[0].pass),
            ("status ∈ [201, 200]", true)
        );
        assert_eq!(
            failures(&run(json!({"status": "{{bad}}"}), BODY, &vars)),
            ["status = {{bad}} → 状态码变量 {{bad}} 的值不是状态码：ok"]
        );
        assert_eq!(
            failures(&run(json!({"status": "{{nope}}"}), BODY, &vars)),
            ["status = {{nope}} → 状态码变量 {{nope}} 未定义"]
        );
    }

    /// gRPC：状态按名字或数字写，报告里显示名字；失败时带上服务端的 grpc-message
    #[test]
    fn grpc_status_by_name_or_number() {
        let headers = vec![
            ("grpc-status".to_string(), "5".to_string()),
            ("grpc-message".to_string(), "order 9 not found".to_string()),
        ];
        let eval = |status: Value, code: u16| {
            let e: Expect = serde_json::from_value(json!({ "status": status })).unwrap();
            evaluate(
                &e,
                &Actual {
                    status: code,
                    headers: &headers,
                    body: "{}",
                    stderr: "",
                    protocol: Protocol::Grpc,
                    frames: &[],
                    stream: None,
                },
                &Vars::new(),
            )
        };
        let ok = eval(json!("NOT_FOUND"), 5);
        assert_eq!(
            (ok[0].expr.as_str(), ok[0].pass),
            ("status = NOT_FOUND", true)
        );
        assert!(eval(json!(5), 5)[0].pass);
        assert!(eval(json!(["OK", "NOT_FOUND"]), 5)[0].pass);
        let bad = eval(json!("OK"), 5);
        assert_eq!(
            bad[0].detail.as_deref(),
            Some("实际 NOT_FOUND：order 9 not found")
        );
        assert_eq!(
            eval(json!(200), 0)[0].detail.as_deref(),
            Some("200 不是gRPC 状态（OK、NOT_FOUND… 或 0–16）")
        );
        // HTTP 不接受状态名
        let e: Expect = serde_json::from_value(json!({ "status": "OK" })).unwrap();
        let out = evaluate(
            &e,
            &Actual {
                status: 200,
                headers: &[],
                body: "",
                stderr: "",
                protocol: Protocol::Http,
                frames: &[],
                stream: None,
            },
            &Vars::new(),
        );
        assert_eq!(out[0].detail.as_deref(), Some("OK 不是状态码"));
    }

    #[test]
    fn values_compares_the_collected_sequence() {
        let body = r#"{"data":{"files":[{"pages":[{"id":101},{"id":102}]},{"pages":[{"id":103}]}],"ids":[1,2],"empty":[]}}"#;
        let mut vars = Vars::new();
        vars.push_layer(
            [("ids".to_string(), VarVal::Str("101,102,103".into()))]
                .into_iter()
                .collect(),
        );
        let ok = run(
            json!({"body": {
                "data.files[*].pages[*].id": {"values": [101, 102, 103], "gt": 100},
                "data.files[*].pages[*]": {"values": [{"id": 101}, {"id": 102}, {"id": 103}]},
                "data.ids": {"values": [1, 2]},
                "data.empty[*].id": {"values": []}
            }}),
            body,
            &vars,
        );
        assert!(failures(&ok).is_empty(), "{:?}", failures(&ok));
        let ok = run(
            json!({"body": {"data.files[*].pages[*].id": {"values": "{{ids}}"}}}),
            body,
            &vars,
        );
        assert!(failures(&ok).is_empty(), "{:?}", failures(&ok));
        assert_eq!(
            failures(&run(json!({"body": {"data.files[*].pages[*].id": {"values": [101, 103, 102]}}}), body, &vars)),
            ["body.data.files[*].pages[*].id 依次为 [101,103,102] → 期望依次为 [101,103,102]，实际 [101, 102, 103]（共 3 个）"]
        );
        let f = failures(&run(
            json!({"body": {"data.files[*].pages[*].id": {"values": "101,103,102"}}}),
            body,
            &vars,
        ));
        assert!(
            f[0].ends_with("期望依次为 [101, 103, 102]，实际 [101, 102, 103]（共 3 个）"),
            "{f:?}"
        );
        let f = failures(&run(
            json!({"body": {"data.files[*].pages[*].nope": {"values": "1,2,3"}}}),
            body,
            &vars,
        ));
        assert!(f[0].contains("（缺失）"), "{f:?}");
        assert_eq!(lint_matcher(&json!({"values": 3})).len(), 1);
    }

    #[test]
    fn non_json_body() {
        let out = run(
            json!({"body": {"$": {"contains": "hello"}, "code": 0}}),
            "hello world",
            &Vars::new(),
        );
        let f = failures(&out);
        assert_eq!(f.len(), 1);
        assert!(f[0].contains("响应体不是 JSON"));
    }

    #[test]
    fn capture_values() {
        let (headers, body) = resp(BODY);
        let spec: Map<String, Value> = serde_json::from_value(json!({
            "total": "data.total", "big": "data.big", "first": "data.items[0]", "trace": "header:x-trace-id",
            "nope": "data.nope", "all": "data.items[*].id", "h": "header:X-None"
        }))
        .unwrap();
        let c = capture(
            &spec,
            &Actual {
                status: 200,
                headers: &headers,
                body: &body,
                stderr: "",
                protocol: Protocol::Http,
                frames: &[],
                stream: None,
            },
        );
        let vars: std::collections::BTreeMap<_, _> = c.vars.into_iter().collect();
        assert_eq!(vars["total"], VarVal::Num(2.0));
        assert_eq!(vars["big"], VarVal::Str("9223372036854775806".into()));
        assert_eq!(
            vars["first"],
            VarVal::Str(r#"{"id":1,"price":9.5,"tags":["a"]}"#.into())
        );
        assert_eq!(vars["trace"], VarVal::Str("t-9".into()));
        let f: Vec<String> = c
            .failures
            .iter()
            .map(|t| t.detail.clone().unwrap())
            .collect();
        assert_eq!(
            f,
            [
                "响应中没有 data.nope",
                "捕获路径不能包含 [*]：请写出具体下标",
                "响应中没有响应头 X-None"
            ]
        );
    }

    #[test]
    fn near_miss_operators_are_flagged() {
        for (bad, hint) in [
            (json!({"lenn": 1}), "len"),
            (json!({"startswith": "x"}), "startsWith"),
            (json!({"Exists": true}), "exists"),
            (json!({"oneof": [1]}), "oneOf"),
            (json!({"type_": "string"}), "type"),
            (json!({"valuse": [1]}), "values"),
        ] {
            let issues = lint_matcher(&bad);
            assert!(
                issues.len() == 1 && issues[0].contains(hint),
                "{bad}: {issues:?}"
            );
        }
        // 正常的对象字面量不误报
        for ok in [
            json!({"name": "a", "id": 1}),
            json!({"length": 3}),
            json!({"value": 1}),
            json!({"items": []}),
            json!({"types": ["a"]}),
        ] {
            assert!(lint_matcher(&ok).is_empty(), "{ok}");
        }
    }

    #[test]
    fn lints() {
        assert!(lint_matcher(&json!({"gt": 1, "lenn": 2}))
            .iter()
            .any(|e| e.contains("lenn")));
        assert!(lint_matcher(&json!({"type": "str"}))[0].contains("type 只能是"));
        assert!(lint_matcher(&json!({"matches": "("}))[0].contains("正则"));
        assert!(
            lint_matcher(&json!({"code": 0, "msg": "x"})).is_empty(),
            "普通对象不是运算符"
        );
        assert!(lint_path("data.items[x]").is_some());
        assert!(lint_path("data..x").is_some());
        assert!(lint_path("data.items[*].id").is_none());
        assert_eq!(
            describe(&json!({"gt": 0, "len": {"lte": 3}})),
            "> 0 · len ≤ 3"
        );
    }

    #[test]
    fn form_round_trips() {
        for v in [
            json!(0),
            json!("ok"),
            json!("0"),
            json!("true"),
            json!(""),
            json!("{{uid}}"),
            json!(null),
            json!([1, 2]),
            json!({"a": 1}),
            json!({"gt": 0}),
            json!({"gte": "{{min}}"}),
            json!({"type": "integer"}),
            json!({"exists": false}),
            json!({"contains": "json"}),
            json!({"contains": 3}),
            json!({"startsWith": "{{baseUrl}}/"}),
            json!({"matches": "^\\d+$"}),
            json!({"len": 2}),
            json!({"len": {"gte": 1}}),
            json!({"oneOf": ["a", "b"]}),
            json!({"values": [101, 102]}),
            json!({"values": "{{ids}}"}),
            json!({"values": "101,102"}),
            json!({"gt": 0, "lt": 10}),
            json!({"eq": {"gt": 1}}),
            json!({"type": 1}),
        ] {
            let (op, text) = split_matcher(&v);
            assert_eq!(join_matcher(op, &text).unwrap(), v, "{op} {text}");
        }
        assert_eq!(split_matcher(&json!("0")), ("=", "\"0\"".into()));
        assert_eq!(split_matcher(&json!("ok")), ("=", "ok".into()));
        assert_eq!(split_matcher(&json!({"eq": 5})), ("=", "5".into()));
        assert_eq!(
            split_matcher(&json!({"gt": 0, "lt": 10})),
            ("json", r#"{"gt": 0, "lt": 10}"#.into())
        );
        assert_eq!(join_matcher("=", "  ").unwrap(), json!(""));
        assert_eq!(
            join_matcher("contains", "Bearer x").unwrap(),
            json!({"contains": "Bearer x"})
        );
        assert!(join_matcher("type", "int").unwrap_err().contains("integer"));
        assert!(join_matcher("oneOf", "a")
            .unwrap_err()
            .contains("JSON 数组"));
        assert!(join_matcher("exists", "maybe").is_err());
        assert!(join_matcher("json", "{").is_err());
        // 文本包含数字：「包含 3」对字符串也成立
        assert!(failures(&run(
            json!({"body": {"data.url": {"contains": 3600}}}),
            BODY,
            &Vars::default()
        ))
        .is_empty());
    }

    // ------------------------------------------------------------ exec 用例

    fn exec_eval(expect: Value, code: u16, out: &str, err: &str, vars: &Vars) -> Vec<TestOutcome> {
        let e: Expect = serde_json::from_value(expect).unwrap();
        evaluate(
            &e,
            &Actual {
                status: code,
                headers: &[],
                body: out,
                stderr: err,
                protocol: Protocol::Exec,
                frames: &[],
                stream: None,
            },
            vars,
        )
    }

    fn triples(out: &[TestOutcome]) -> Vec<(String, bool, Option<String>, Option<String>)> {
        out.iter()
            .map(|t| (t.expr.clone(), t.pass, t.detail.clone(), t.actual.clone()))
            .collect()
    }

    #[test]
    fn exec_exit_code_single_many_and_var() {
        let v = Vars::new();
        let out = exec_eval(json!({"exitCode": 3}), 3, "", "", &v);
        assert_eq!(
            triples(&out),
            [("exitCode = 3".into(), true, None, Some("3".into()))]
        );
        let out = exec_eval(json!({"exitCode": 0}), 3, "", "", &v);
        assert_eq!(
            triples(&out),
            [(
                "exitCode = 0".into(),
                false,
                Some("实际 3".into()),
                Some("3".into())
            )]
        );
        let out = exec_eval(json!({"exitCode": [0, 3]}), 3, "", "", &v);
        assert_eq!(
            triples(&out),
            [("exitCode ∈ [0, 3]".into(), true, None, Some("3".into()))]
        );
        let out = exec_eval(json!({"exitCode": [0, 3]}), 2, "", "", &v);
        assert_eq!(out[0].detail.as_deref(), Some("实际 2"));

        let mut vars = Vars::new();
        vars.push_layer(
            [
                ("code".to_string(), VarVal::Num(3.0)),
                ("many".to_string(), VarVal::Str("0, 3".into())),
                ("bad".to_string(), VarVal::Str("ok".into())),
            ]
            .into_iter()
            .collect(),
        );
        let out = exec_eval(json!({"exitCode": "{{code}}"}), 3, "", "", &vars);
        assert_eq!(
            triples(&out),
            [("exitCode = 3".into(), true, None, Some("3".into()))]
        );
        let out = exec_eval(json!({"exitCode": "{{many}}"}), 0, "", "", &vars);
        assert_eq!(out[0].expr, "exitCode ∈ [0, 3]");
        assert!(out[0].pass);
        // 退出码可以超过 599（HTTP 状态码的范围限制不适用）
        assert!(exec_eval(json!({"exitCode": 700}), 700, "", "", &v)[0].pass);
        let out = exec_eval(json!({"exitCode": "{{bad}}"}), 0, "", "", &vars);
        assert_eq!(
            failures(&out),
            ["exitCode = {{bad}} → 退出码变量 {{bad}} 的值不是退出码（整数）：ok"]
        );
        let out = exec_eval(json!({"exitCode": "{{nope}}"}), 0, "", "", &vars);
        assert_eq!(
            failures(&out),
            ["exitCode = {{nope}} → 退出码变量 {{nope}} 未定义"]
        );
    }

    #[test]
    fn exec_exit_code_rejects_names() {
        let out = exec_eval(json!({"exitCode": ["OK"]}), 0, "", "", &Vars::new());
        assert_eq!(out.len(), 1);
        assert!(!out[0].pass);
        assert_eq!(out[0].expr, "exitCode = OK");
        assert!(out[0].detail.as_deref().unwrap().contains("整数"));
    }

    #[test]
    fn exec_stdout_stderr_trim_trailing_newlines() {
        let v = Vars::new();
        let out = exec_eval(
            json!({"stdout": "hello", "stderr": {"contains": "oops"}}),
            0,
            "hello\r\n\n",
            "an oops here\n",
            &v,
        );
        assert_eq!(
            triples(&out),
            [
                (
                    "stdout = \"hello\"".into(),
                    true,
                    None,
                    Some("hello".into())
                ),
                (
                    "stderr contains \"oops\"".into(),
                    true,
                    None,
                    Some("an oops here".into())
                ),
            ]
        );
        // 只去末尾换行，前面和中间的空白保留
        let out = exec_eval(json!({"stdout": "hello"}), 0, " hello\n", "", &v);
        assert!(!out[0].pass);
        let out = exec_eval(json!({"stdout": "a\nb"}), 0, "a\nb\n", "", &v);
        assert!(out[0].pass);
        // 失败：expr 与 body 断言同一套 describe 文字，actual 是去尾换行后的文本
        let out = exec_eval(json!({"stdout": {"contains": "bye"}}), 0, "hello\n", "", &v);
        assert_eq!(out[0].expr, "stdout contains \"bye\"");
        assert!(!out[0].pass);
        assert_eq!(out[0].actual.as_deref(), Some("hello"));
        assert!(out[0].detail.is_some());
    }

    #[test]
    fn exec_stdout_operators_and_variables() {
        let mut vars = Vars::new();
        vars.push_layer(
            [("who".to_string(), VarVal::Str("bob".into()))]
                .into_iter()
                .collect(),
        );
        let out = exec_eval(
            json!({"stdout": {"matches": "^hi \\w+$"}, "stderr": {"len": 0}}),
            0,
            "hi bob\n",
            "",
            &vars,
        );
        assert!(failures(&out).is_empty(), "{:?}", failures(&out));
        let out = exec_eval(json!({"stdout": "hi {{who}}"}), 0, "hi bob\n", "", &vars);
        assert!(out[0].pass);
        assert_eq!(out[0].expr, "stdout = \"hi bob\"");
        let out = exec_eval(json!({"stdout": {"len": 6}}), 0, "hi bob\n", "", &vars);
        assert!(out[0].pass, "len 按去掉换行后的文本算");
        // 太长的 actual 截到 120 字符
        let long = "z".repeat(300);
        let out = exec_eval(json!({"stdout": "x"}), 0, &long, "", &vars);
        assert_eq!(
            out[0].actual.as_deref().map(|a| a.chars().count()),
            Some(121)
        );
    }

    #[test]
    fn exec_evaluation_order_and_body_on_stdout() {
        let out = exec_eval(
            json!({"body": {"n": 1}, "stderr": "e", "stdout": {"contains": "n"}, "exitCode": 0}),
            0,
            r#"{"n":1}"#,
            "e",
            &Vars::new(),
        );
        let exprs: Vec<&str> = out.iter().map(|t| t.expr.as_str()).collect();
        assert_eq!(
            exprs,
            [
                "exitCode = 0",
                "stdout contains \"n\"",
                "stderr = \"e\"",
                "body.n = 1"
            ]
        );
        assert!(out.iter().all(|t| t.pass));
        // stdout 不是 JSON 时 body 的 $ 仍可用
        let out = exec_eval(
            json!({"body": {"$": "plain\n"}}),
            0,
            "plain\n",
            "",
            &Vars::new(),
        );
        assert!(out[0].pass, "{:?}", out[0]);
    }

    #[test]
    fn exec_expectations_on_other_protocols_fail_loudly() {
        for want in [
            json!({"exitCode": 0}),
            json!({"stdout": "x"}),
            json!({"stderr": "x"}),
        ] {
            let e: Expect = serde_json::from_value(want).unwrap();
            let out = evaluate(
                &e,
                &Actual {
                    status: 0,
                    headers: &[],
                    body: "x",
                    stderr: "x",
                    protocol: Protocol::Http,
                    frames: &[],
                    stream: None,
                },
                &Vars::new(),
            );
            assert_eq!(out.len(), 1);
            assert!(!out[0].pass);
            assert!(out[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("只能用在 exec 用例"));
        }
    }

    #[test]
    fn exec_referenced_texts_cover_new_fields() {
        let e: Expect = serde_json::from_value(
            json!({"exitCode": "{{c}}", "stdout": {"contains": "{{o}}"}, "stderr": "{{e}}"}),
        )
        .unwrap();
        let t = referenced_texts(&e);
        for want in ["{{c}}", "{{o}}", "{{e}}"] {
            assert!(t.iter().any(|x| x == want), "{want} 不在 {t:?}");
        }
    }

    fn exec_capture(spec: Value, code: u16, out: &str, err: &str) -> Captured {
        capture_as(Protocol::Exec, spec, code, out, err)
    }

    fn capture_as(p: Protocol, spec: Value, code: u16, out: &str, err: &str) -> Captured {
        let spec: Map<String, Value> = serde_json::from_value(spec).unwrap();
        capture(
            &spec,
            &Actual {
                status: code,
                headers: &[],
                body: out,
                stderr: err,
                protocol: p,
                frames: &[],
                stream: None,
            },
        )
    }

    #[test]
    fn exec_capture_stdout_stderr_exit_code() {
        let c = exec_capture(
            json!({"id": "id", "out": "exec:stdout", "err": "exec:stderr", "code": "exec:exitCode"}),
            0,
            "{\"id\":\"u-7\"}\n",
            "warn-1\r\n",
        );
        assert!(c.failures.is_empty(), "{:?}", c.failures);
        let vars: std::collections::BTreeMap<_, _> = c.vars.into_iter().collect();
        assert_eq!(vars["id"], VarVal::Str("u-7".into()));
        assert_eq!(vars["out"], VarVal::Str("{\"id\":\"u-7\"}".into()));
        assert_eq!(vars["err"], VarVal::Str("warn-1".into()));
        // 退出码与 body 里捕获数字是同一种 VarVal
        assert_eq!(vars["code"], VarVal::Num(0.0));
        let body = capture_as(Protocol::Http, json!({"n": "n"}), 200, "{\"n\":0}", "");
        assert_eq!(body.vars[0].1, vars["code"]);
    }

    #[test]
    fn exec_capture_bad_sources() {
        let c = exec_capture(json!({"x": "exec:foo"}), 0, "", "");
        assert_eq!(c.failures.len(), 1);
        assert_eq!(c.failures[0].expr, "capture x ← exec:foo");
        assert_eq!(
            c.failures[0].detail.as_deref(),
            Some("exec: 后面写 stdout / stderr / exitCode")
        );
        let c = exec_capture(json!({"h": "header:X"}), 0, "", "");
        assert!(c.failures[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("exec 用例没有响应头"));
        assert!(c.vars.is_empty());
        let c = capture_as(Protocol::Http, json!({"x": "exec:stdout"}), 200, "{}", "");
        assert!(c.vars.is_empty());
        assert_eq!(
            c.failures[0].detail.as_deref(),
            Some("exec:stdout 这类来源只能用在 exec 用例")
        );
    }

    #[test]
    fn negative_array_index_and_select_value() {
        let root = json!({
            "items": [
                {"id": "a", "n": 1},
                {"id": "b", "n": 2},
                {"id": "c", "n": 3}
            ],
            "empty": []
        });
        assert_eq!(
            select_value(&root, "items[-1].id").unwrap(),
            Some(&json!("c"))
        );
        assert_eq!(select_value(&root, "items[-2].n").unwrap(), Some(&json!(2)));
        assert_eq!(select_value(&root, "items[-4].id").unwrap(), None);
        assert_eq!(select_value(&root, "empty[-1]").unwrap(), None);
        assert_eq!(select_value(&root, "$").unwrap(), Some(&root));
        assert!(select_value(&root, "items[*].id").is_err());
        assert!(lint_path("items[-0]").is_some());
    }

    fn sample_stream_frames() -> Vec<crate::engine::Frame> {
        vec![
            crate::engine::Frame {
                sent: false,
                kind: "comment".into(),
                data: "keepalive".into(),
                event: None,
                id: None,
                at_ms: 5,
            },
            crate::engine::Frame {
                sent: false,
                kind: "sse".into(),
                data: r#"{"content":"Hel","n":1}"#.into(),
                event: Some("delta".into()),
                id: Some("e-1".into()),
                at_ms: 10,
            },
            crate::engine::Frame {
                sent: false,
                kind: "sse".into(),
                data: r#"{"content":"lo","n":2}"#.into(),
                event: None,
                id: Some("e-2".into()),
                at_ms: 25,
            },
            crate::engine::Frame {
                sent: false,
                kind: "sse".into(),
                data: "[DONE]".into(),
                event: Some("done".into()),
                id: None,
                at_ms: 40,
            },
        ]
    }

    fn sample_stream_summary() -> crate::engine::StreamSummary {
        crate::engine::StreamSummary {
            format: crate::engine::StreamFormat::Sse,
            ttfb_ms: 12,
            event_count: 3,
            stop_reason: crate::engine::StopReason::Until,
            concat_text: "Hello".into(),
            concat_truncated: false,
        }
    }

    #[test]
    fn stream_expect_evaluates_all_fields_and_coexists_with_body() {
        let frames = sample_stream_frames();
        let summary = sample_stream_summary();
        let raw_body = "event: delta\ndata: {\"content\":\"Hel\",\"n\":1}\n\ndata: [DONE]\n\n";
        let e: Expect = serde_json::from_value(json!({
            "body": { "$": { "contains": "[DONE]" } },
            "stream": {
                "ttfbMs": { "lte": 50 },
                "events": 3,
                "stopReason": "until",
                "concat": { "contains": "Hello" },
                "items": {
                    "[0].event": "delta",
                    "[0].data.n": 1,
                    "[1].event": { "exists": false },
                    "[-1].event": "done",
                    "[-1].id": { "exists": false },
                    "[-1].data": "[DONE]",
                    "[-2].id": "e-2",
                    "[-2].data.content": "lo",
                    "[*].kind": "sse"
                }
            }
        }))
        .unwrap();
        let out = evaluate(
            &e,
            &Actual {
                status: 200,
                headers: &[],
                body: raw_body,
                stderr: "",
                protocol: Protocol::Http,
                frames: &frames,
                stream: Some(&summary),
            },
            &Vars::new(),
        );
        assert_eq!(out.len(), 14, "{out:?}");
        for r in &out {
            assert!(r.pass, "断言应通过: {} -> {:?}", r.expr, r.detail);
        }
        assert!(out.iter().any(|r| r.expr.starts_with("body ")));
        assert!(out.iter().any(|r| r.expr.starts_with("stream.ttfbMs ")));
        assert!(out.iter().any(|r| r.expr.starts_with("stream.events ")));
        assert!(out.iter().any(|r| r.expr.starts_with("stream.stopReason ")));
        assert!(out.iter().any(|r| r.expr.starts_with("stream.concat ")));
        assert!(out
            .iter()
            .any(|r| r.expr.starts_with("stream.items[-1].data ")));

        // referenced_texts 覆盖 stream 内所有字段
        let e_vars: Expect = serde_json::from_value(json!({
            "stream": {
                "ttfbMs": { "lte": "{{maxTtfb}}" },
                "concat": { "contains": "{{kw}}" },
                "items": { "[-1].id": "{{lastId}}" }
            }
        }))
        .unwrap();
        let refs = referenced_texts(&e_vars);
        for want in ["{{maxTtfb}}", "{{kw}}", "{{lastId}}"] {
            assert!(refs.iter().any(|x| x == want), "{want} 不在 {refs:?}");
        }
    }

    #[test]
    fn stream_expect_non_stream_and_non_http_fail_clearly() {
        let e: Expect = serde_json::from_value(json!({
            "stream": { "events": { "gte": 1 } }
        }))
        .unwrap();
        let out = evaluate(
            &e,
            &Actual {
                status: 200,
                headers: &[],
                body: r#"{"ok":true}"#,
                stderr: "",
                protocol: Protocol::Http,
                frames: &[],
                stream: None,
            },
            &Vars::new(),
        );
        assert_eq!(out.len(), 1);
        assert!(!out[0].pass);
        assert!(
            out[0]
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("不是流式响应"),
            "{:?}",
            out[0]
        );

        let out_ws = evaluate(
            &e,
            &Actual {
                status: 101,
                headers: &[],
                body: "",
                stderr: "",
                protocol: Protocol::Ws,
                frames: &[],
                stream: None,
            },
            &Vars::new(),
        );
        assert_eq!(out_ws.len(), 1);
        assert!(!out_ws[0].pass);
        assert!(out_ws[0].detail.as_deref().unwrap_or("").contains("HTTP"));
    }

    #[test]
    fn stream_capture_concat_paths_types_and_errors() {
        let frames = sample_stream_frames();
        let summary = sample_stream_summary();
        let spec: Map<String, Value> = serde_json::from_value(json!({
            "answer": "stream:concat",
            "secondId": "stream:[-2].id",
            "firstN": "stream:[0].data.n",
            "firstEvent": "stream:[0].event"
        }))
        .unwrap();
        let c = capture(
            &spec,
            &Actual {
                status: 200,
                headers: &[],
                body: "",
                stderr: "",
                protocol: Protocol::Http,
                frames: &frames,
                stream: Some(&summary),
            },
        );
        assert!(c.failures.is_empty(), "{:?}", c.failures);
        let vars: std::collections::BTreeMap<_, _> = c.vars.into_iter().collect();
        assert_eq!(vars["answer"], VarVal::Str("Hello".into()));
        assert_eq!(vars["secondId"], VarVal::Str("e-2".into()));
        assert_eq!(vars["firstN"], VarVal::Num(1.0));
        assert_eq!(vars["firstEvent"], VarVal::Str("delta".into()));

        // 拒绝 [*] 通配符
        let bad_wc: Map<String, Value> =
            serde_json::from_value(json!({ "ids": "stream:[*].id" })).unwrap();
        let c_wc = capture(
            &bad_wc,
            &Actual {
                status: 200,
                headers: &[],
                body: "",
                stderr: "",
                protocol: Protocol::Http,
                frames: &frames,
                stream: Some(&summary),
            },
        );
        assert_eq!(c_wc.failures.len(), 1);
        assert!(c_wc.failures[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("[*]"));

        // 非流式响应报错
        let c_non = capture(
            &spec,
            &Actual {
                status: 200,
                headers: &[],
                body: "{}",
                stderr: "",
                protocol: Protocol::Http,
                frames: &[],
                stream: None,
            },
        );
        assert_eq!(c_non.failures.len(), 4);
        assert!(c_non.failures[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("不是流式响应"));
    }
}
