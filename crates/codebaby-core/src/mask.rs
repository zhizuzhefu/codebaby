//! 报告打码：凭据不进任何落盘文件和输出（规则集中在这里，调用点见 `report.rs` / `export.rs` / `runner` / CLI）
//!
//! 两层：
//! - **基础层**（[`mask_case`] / [`mask_report`]）：敏感头 / gRPC 元数据 / URL 参数按名字打码，值保留结构
//!   （`Bearer ****`、`sid=****`）；再把收集到的、长度 ≥ [`MIN_SECRET_LEN`] 的原文密值在全报告的文本里替换掉。
//!   报告、历史、`--report json|junit`、事件流都经过这一层。
//! - **导出层**（[`mask_for_export`]）：在基础层之上，再按 JSON 字段名 / 表单字段名给请求体、响应体打码。
//!   只在导出（`export` 与 `--report html`）时做；做法是文本替换，不解析再序列化，未打码的字节原样保留。
//!
//! 所有函数都是纯函数，且幂等：打两次与打一次结果相同。
use crate::report::{CaseReport, RunReport, TestReport};
use crate::runner::RunEvent;
use regex::{Captures, Regex};
use std::sync::OnceLock;

pub const MASK: &str = "****";
pub const MIN_SECRET_LEN: usize = 8;
/// 名字（不区分大小写）完全等于其一即敏感
pub const SENSITIVE_HEADERS: [&str; 4] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
];
/// 名字（不区分大小写）包含其一即敏感：头名、gRPC 元数据键、URL 参数名
pub const SENSITIVE_NAME_PARTS: [&str; 10] = [
    "token",
    "secret",
    "password",
    "passwd",
    "api-key",
    "apikey",
    "api_key",
    "session",
    "credential",
    "signature",
];
/// 字段名（小写、去掉 `_` 和 `-` 后）以其一结尾即敏感
pub const SENSITIVE_FIELD_SUFFIXES: [&str; 12] = [
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "apikey",
    "credential",
    "signature",
    "sessionid",
    "cookie",
    "authorization",
    "privatekey",
];

/// 路径不存在时断言的实际值（`expect.rs`）；不是数据，不打码
const ABSENT: &str = "不存在";

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("打码正则"))
}

/// 命令里的 `-H '名: 值'`（curl / grpcurl / websocat 同一写法）
fn header_arg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(&RE, r"-H '([^':]+): ([^']*)'")
}

/// 命令里的地址（只在地址里找 URL 参数）：遇到引号、尖括号、反斜杠就截止，
/// 请求体 JSON 里的地址只取到字符串结束，不会延伸进后面的字段
fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(&RE, r#"(?:https?|wss?)://[^\s'"<>\\]+"#)
}

/// JSON（含被截断的 JSON）里「键: 标量值」
fn json_field_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        r#""((?:[^"\\]|\\.)*)"\s*:\s*("(?:[^"\\]|\\.)*"|-?\d[\d.eE+-]*|true|false)"#,
    )
}

/// 命令里的请求体参数：`--data-raw` / `-d` / `-F` 后的一个 shell 参数（单引号包裹或不含空白）
fn data_arg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        r#"(^|\s)(--data-raw|-d|-F) ('(?:[^']|'\\'')*'|[^\s']+)"#,
    )
}

pub fn is_sensitive_name(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    SENSITIVE_HEADERS.contains(&n.as_str()) || SENSITIVE_NAME_PARTS.iter().any(|p| n.contains(p))
}

/// 原文密值片段：空值和已经打过码的不算
fn piece(s: &str, found: &mut Vec<String>) {
    let s = s.trim();
    if !s.is_empty() && s != MASK {
        found.push(s.to_string());
    }
}

/// `名=值` 变成 `名=****`（保留前导空白）；值为空不动；没有 `=` 的整段打码
fn mask_pair(seg: &str, found: &mut Vec<String>) -> String {
    let lead = &seg[..seg.len() - seg.trim_start().len()];
    let inner = seg.trim();
    match inner.split_once('=') {
        Some((_, v)) if v.trim().is_empty() => seg.to_string(),
        Some((k, v)) => {
            piece(v, found);
            format!("{lead}{k}={MASK}")
        }
        None if inner.is_empty() => seg.to_string(),
        None => {
            piece(inner, found);
            format!("{lead}{MASK}")
        }
    }
}

/// 返回 (打码后的值, 原文密值片段)
pub fn mask_header_value(name: &str, value: &str) -> (String, Vec<String>) {
    let mut found = vec![];
    if !is_sensitive_name(name) || value.trim().is_empty() {
        return (value.to_string(), found);
    }
    let masked = match name.trim().to_lowercase().as_str() {
        "authorization" | "proxy-authorization" => {
            let v = value.trim();
            match v.split_once(' ') {
                Some((scheme, cred))
                    if scheme.chars().all(|c| c.is_ascii_alphabetic())
                        && !cred.trim().is_empty() =>
                {
                    piece(cred, &mut found);
                    format!("{scheme} {MASK}")
                }
                _ => {
                    piece(v, &mut found);
                    MASK.to_string()
                }
            }
        }
        "cookie" => value
            .split(';')
            .map(|seg| mask_pair(seg, &mut found))
            .collect::<Vec<_>>()
            .join(";"),
        "set-cookie" => match value.split_once(';') {
            Some((first, attrs)) => format!("{};{attrs}", mask_pair(first, &mut found)),
            None => mask_pair(value, &mut found),
        },
        _ => {
            piece(value, &mut found);
            MASK.to_string()
        }
    };
    (masked, found)
}

/// 地址里名字敏感的查询参数打码：`?access_token=abc&page=2` → `?access_token=****&page=2`
fn mask_query(url: &str, found: &mut Vec<String>) -> String {
    let Some(q) = url.find('?') else {
        return url.to_string();
    };
    let (head, rest) = url.split_at(q + 1);
    // 参数到 `#` 为止；遇到 `"` 也截止（地址嵌在 JSON 文本里时不吞掉后面的内容）
    let (query, frag) = match rest.find(['#', '"']) {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let query = query
        .split('&')
        .map(|p| match p.split_once('=') {
            Some((k, v)) if !v.is_empty() && v != MASK && is_sensitive_name(k) => {
                piece(v, found);
                format!("{k}={MASK}")
            }
            _ => p.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&");
    format!("{head}{query}{frag}")
}

fn mask_command_collect(cmd: &str, found: &mut Vec<String>) -> String {
    let cmd = header_arg_re().replace_all(cmd, |c: &Captures| {
        let (v, p) = mask_header_value(&c[1], &c[2]);
        found.extend(p);
        format!("-H '{}: {v}'", &c[1])
    });
    url_re()
        .replace_all(&cmd, |c: &Captures| mask_query(&c[0], found))
        .into_owned()
}

/// curl / grpcurl / websocat 命令：-H 头与 URL 敏感参数打码
pub fn mask_command(cmd: &str) -> String {
    mask_command_collect(cmd, &mut vec![])
}

/// shell 值：escaped 单引号（`sh -c '...'` 内）、单引号、双引号或不含空白/分隔符的一段
const SHELL_VAL: &str = r#"(?:'\\''([^']*)'\\''|'([^']*)'|"((?:[^"\\]|\\.)*)"|([^\s'";&|()]+))"#;

fn shell_val<'a>(c: &'a Captures<'a>, start: usize) -> &'a str {
    (start..start + 4)
        .find_map(|i| c.get(i).map(|m| m.as_str()))
        .unwrap_or("")
}

fn shell_assign_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        &format!(r#"(^|[\s;|&'])([A-Za-z_][A-Za-z0-9_]*)={SHELL_VAL}"#),
    )
}

fn shell_long_opt_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        &format!(r#"(^|[\s'";&|])--([A-Za-z][A-Za-z0-9_-]*)(=|\s+){SHELL_VAL}"#),
    )
}

fn redis_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(&RE, r#"(?:^|[\s/\\;|&'"])redis-cli(?:$|[\s;|&'"])"#)
}

fn redis_auth_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(&RE, &format!(r#"(^|[\s'";&|])-a(\s*){SHELL_VAL}"#))
}

fn mysql_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        r#"(?:^|[\s/\\;|&'"])(?:mysql|mariadb|mysqldump)(?:$|[\s;|&'"])"#,
    )
}

fn mysql_pass_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(&RE, &format!(r#"(^|[\s'";&|])-p{SHELL_VAL}"#))
}

fn userinfo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        r#"([A-Za-z][A-Za-z0-9+.-]*://[^:/@\s'"<>\\]*:)([^/@\s'"<>\\]+)(@)"#,
    )
}

fn any_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(&RE, r#"[A-Za-z][A-Za-z0-9+.-]*://[^\s'"<>\\;]+"#)
}

fn is_sensitive_env_or_opt(name: &str) -> bool {
    is_sensitive_name(name) || is_sensitive_field(name) || name == "REDISCLI_AUTH"
}

fn is_sensitive_long_opt(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    is_sensitive_name(name)
        || is_sensitive_field(name)
        || matches!(low.as_str(), "pass" | "auth" | "requirepass")
}

/// 单个 `&` 前面处于同一个 URL 查询串里（如 `https://a/b?x=1&token=v#f`）时留给 `mask_query` 处理
fn in_url_query(cmd: &str, pos: usize) -> bool {
    let before = &cmd[..pos];
    let token_start = before
        .rfind(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ';'))
        .map_or(0, |i| i + 1);
    let prefix = &cmd[token_start..pos];
    prefix.contains("://") && prefix.contains('?') && !prefix.ends_with('&')
}

fn mask_shell_command_collect(cmd: &str, found: &mut Vec<String>) -> String {
    // 1. 赋值 NAME=value
    let mut out = shell_assign_re()
        .replace_all(cmd, |c: &Captures| {
            let lead = &c[1];
            let name = &c[2];
            let val = shell_val(c, 3);
            let m = c.get(0).expect("整段");
            if val.is_empty()
                || !is_sensitive_env_or_opt(name)
                || (lead == "&" && in_url_query(cmd, m.start()))
            {
                return m.as_str().to_string();
            }
            piece(val, found);
            format!("{lead}{name}={MASK}")
        })
        .into_owned();
    // 2. 长选项 --name=value / --name value
    out = shell_long_opt_re()
        .replace_all(&out, |c: &Captures| {
            let (lead, name, sep) = (&c[1], &c[2], &c[3]);
            let val = shell_val(c, 4);
            if val.is_empty() || !is_sensitive_long_opt(name) {
                return c[0].to_string();
            }
            piece(val, found);
            format!("{lead}--{name}{sep}{MASK}")
        })
        .into_owned();
    // 3. redis-cli -a / mysql -p
    if redis_word_re().is_match(&out) {
        out = redis_auth_re()
            .replace_all(&out, |c: &Captures| {
                let (lead, space) = (&c[1], &c[2]);
                let val = shell_val(c, 3);
                if val.is_empty() {
                    return c[0].to_string();
                }
                piece(val, found);
                format!("{lead}-a{space}{MASK}")
            })
            .into_owned();
    }
    if mysql_word_re().is_match(&out) {
        out = mysql_pass_re()
            .replace_all(&out, |c: &Captures| {
                let lead = &c[1];
                let val = shell_val(c, 2);
                if val.is_empty() {
                    return c[0].to_string();
                }
                piece(val, found);
                format!("{lead}-p{MASK}")
            })
            .into_owned();
    }
    // 4. URL userinfo 密码 scheme://user:pw@
    out = userinfo_re()
        .replace_all(&out, |c: &Captures| {
            piece(&c[2], found);
            format!("{}{MASK}{}", &c[1], &c[3])
        })
        .into_owned();
    // 5. URL 敏感查询参数
    any_url_re()
        .replace_all(&out, |c: &Captures| mask_query(&c[0], found))
        .into_owned()
}

/// exec shell 命令打码（纯函数、幂等）
pub fn mask_shell_command(cmd: &str) -> String {
    mask_shell_command_collect(cmd, &mut vec![])
}

/// exec shell 命令里的原文密值片段（长度 ≥ MIN_SECRET_LEN，长的在前，去重）
pub fn shell_command_secrets(cmd: &str) -> Vec<String> {
    let mut found = vec![];
    mask_shell_command_collect(cmd, &mut found);
    prepare(found)
}

/// exec 用例环境变量与命令行密值合并（用于 `-o` 落盘等按长到短替换）
pub fn exec_secrets(headers: &[(String, String)], cmd: &str) -> Vec<String> {
    let mut found = vec![];
    for (k, v) in headers {
        found.extend(mask_env_or_header(k, v).1);
    }
    mask_shell_command_collect(cmd, &mut found);
    prepare(found)
}

fn mask_env_or_header(name: &str, value: &str) -> (String, Vec<String>) {
    if is_sensitive_name(name) {
        mask_header_value(name, value)
    } else if !value.trim().is_empty() && is_sensitive_env_or_opt(name) {
        let mut found = vec![];
        piece(value, &mut found);
        (MASK.to_string(), found)
    } else {
        (value.to_string(), vec![])
    }
}

/// 头列表里的原文密值片段（按头名判定）：只留长度 ≥ MIN_SECRET_LEN 的，长的在前，可直接交给 [`replace_secrets`]
pub fn header_secrets(headers: &[(String, String)]) -> Vec<String> {
    prepare(
        headers
            .iter()
            .flat_map(|(k, v)| mask_header_value(k, v).1)
            .collect(),
    )
}

/// 只保留够长的片段，长的在前（避免短片段先替换掉长片段的一部分）
fn prepare(mut found: Vec<String>) -> Vec<String> {
    found.retain(|s| s.chars().count() >= MIN_SECRET_LEN && !s.chars().all(|c| c == '*'));
    found.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    found.dedup();
    found
}

/// 文本里的原文密值替换成 `****`（secrets 须已按长度从长到短排好）
pub fn replace_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        if out.contains(s.as_str()) {
            out = out.replace(s.as_str(), MASK);
        }
    }
    out
}

/// `header <名> …` 形式的断言：返回头名
fn header_check_name(expr: &str) -> Option<&str> {
    expr.strip_prefix("header ")?.split_whitespace().next()
}

/// 按名字打码（头 / 参数 / 命令 / 头断言的实际值），收集原文密值
fn mask_structure(c: &mut CaseReport, found: &mut Vec<String>) {
    let is_exec = c.protocol == crate::config::Protocol::Exec;
    c.url = if is_exec {
        mask_shell_command_collect(&c.url, found)
    } else {
        mask_query(&c.url, found)
    };
    if let Some(cmd) = &mut c.curl {
        *cmd = if is_exec {
            mask_shell_command_collect(cmd, found)
        } else {
            mask_command_collect(cmd, found)
        };
    }
    let mask_headers = |headers: &mut Vec<(String, String)>, found: &mut Vec<String>| {
        for (k, v) in headers.iter_mut() {
            let (m, p) = if is_exec {
                mask_env_or_header(k, v)
            } else {
                mask_header_value(k, v)
            };
            *v = m;
            found.extend(p);
        }
    };
    if let Some(r) = &mut c.request {
        r.url = if is_exec {
            mask_shell_command_collect(&r.url, found)
        } else {
            mask_query(&r.url, found)
        };
        mask_headers(&mut r.headers, found);
    }
    if let Some(r) = &mut c.response {
        mask_headers(&mut r.headers, found);
    }
    for t in &mut c.tests {
        if let (Some(name), Some(a)) = (header_check_name(&t.expr), &mut t.actual) {
            if a != ABSENT {
                *a = mask_header_value(name, a).0;
            }
        }
    }
}

/// 全部文本里替换原文密值
fn replace_in_case(c: &mut CaseReport, secrets: &[String]) {
    if secrets.is_empty() {
        return;
    }
    let r = |s: &mut String| *s = replace_secrets(s, secrets);
    r(&mut c.url);
    c.curl.iter_mut().for_each(r);
    c.error.iter_mut().for_each(r);
    c.logs.iter_mut().for_each(r);
    if let Some(req) = &mut c.request {
        r(&mut req.url);
        r(&mut req.body);
        r(&mut req.cwd);
        req.headers.iter_mut().for_each(|(_, v)| r(v));
    }
    if let Some(resp) = &mut c.response {
        r(&mut resp.body);
        r(&mut resp.stderr);
        resp.headers.iter_mut().for_each(|(_, v)| r(v));
        for f in &mut resp.frames {
            r(&mut f.data);
            f.event.iter_mut().for_each(r);
            f.id.iter_mut().for_each(r);
        }
        if let Some(st) = &mut resp.stream {
            r(&mut st.concat_text);
        }
    }
    for t in &mut c.tests {
        r(&mut t.expr);
        t.detail.iter_mut().for_each(r);
        t.actual.iter_mut().for_each(r);
    }
}

/// 收集一次运行里出现过的凭据原文（头、地址参数、命令等按名字识别出的密值），长的在前。
/// 过程包落盘前用它对整段文本再做一遍替换（R-8a08：先整体脱敏再做凭据替换）
pub fn report_secrets(results: &[crate::runner::CaseResult]) -> Vec<String> {
    let mut found = vec![];
    for r in results {
        let mut case = CaseReport::unmasked(r, true);
        mask_structure(&mut case, &mut found);
    }
    prepare(found)
}

/// 基础层：单个用例（头 / 参数 / curl / 本用例的密值）
pub fn mask_case(case: &mut CaseReport) {
    let mut found = vec![];
    mask_structure(case, &mut found);
    replace_in_case(case, &prepare(found));
}

/// 基础层：整份报告（先跨用例收集密值，再逐个替换）
pub fn mask_report(report: &mut RunReport) {
    let mut found = vec![];
    for c in &mut report.results {
        mask_structure(c, &mut found);
    }
    let secrets = prepare(found);
    for c in &mut report.results {
        replace_in_case(c, &secrets);
    }
}

/// 导出层：在基础层之上再做字段名打码（D16）
pub fn mask_for_export(report: &RunReport) -> RunReport {
    let mut out = report.clone();
    mask_report(&mut out);
    out.results.iter_mut().for_each(mask_case_fields);
    out
}

/// 字段名是否敏感：小写、去掉 `_` 和 `-` 后以敏感后缀结尾
pub fn is_sensitive_field(key: &str) -> bool {
    let n: String = key
        .to_lowercase()
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect();
    SENSITIVE_FIELD_SUFFIXES.iter().any(|s| n.ends_with(s))
}

/// JSON 文本里敏感键的标量值换成 `"****"`；`""`、`null`、对象和数组不动；其余字节原样
fn mask_json_fields(text: &str) -> String {
    json_field_re()
        .replace_all(text, |c: &Captures| {
            let whole = c.get(0).expect("整段");
            let value = c.get(2).expect("值");
            if value.as_str() == "\"\"" || !is_sensitive_field(&c[1]) {
                return whole.as_str().to_string();
            }
            format!("{}\"{MASK}\"", &text[whole.start()..value.start()])
        })
        .into_owned()
}

/// 整段文本形如 `k=v&k2=v2`
fn looks_like_form(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty()
        && !t.chars().any(char::is_whitespace)
        && t.split('&').all(|p| {
            p.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty()
                    && k.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_-.[]%+".contains(c))
            })
        })
}

fn mask_form_fields(text: &str) -> String {
    text.split('&')
        .map(|p| match p.split_once('=') {
            Some((k, v)) if !v.is_empty() && is_sensitive_field(k.trim()) => format!("{k}={MASK}"),
            _ => p.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// multipart 请求快照：多行，每行 `名=值`（文件为 `名=@路径`）
fn looks_like_multipart(text: &str) -> bool {
    text.contains('\n')
        && text.lines().all(|l| {
            l.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty()
                    && k.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_-.[]%+".contains(c))
            })
        })
}

/// multipart 请求快照逐行打码（与命令里的 `-F` 同一规则）
fn mask_multipart_lines(text: &str) -> String {
    text.split('\n')
        .map(mask_form_field)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 对一段文本（JSON / 截断的 JSON / 表单 / multipart 请求快照）做字段名打码；其它文本原样返回
pub fn mask_fields_in_text(text: &str, form: bool) -> String {
    let t = text.trim_start();
    if t.starts_with('{') || t.starts_with('[') {
        mask_json_fields(text)
    } else if looks_like_multipart(text) {
        mask_multipart_lines(text)
    } else if (form && text.contains('=')) || looks_like_form(text) {
        mask_form_fields(text)
    } else {
        text.to_string()
    }
}

/// 一个 shell 参数（单引号包裹，或不含空白和引号）
fn shell_arg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(&RE, r#"^(?:'(?:[^']|'\\'')*'|[^\s']+)"#)
}

/// 对一个 shell 参数的内容做打码：保留原来的引号写法；打码后含 *，没引号的一律用单引号包裹，复制到 shell 里不会被展开
fn mask_shell_arg(arg: &str, f: impl Fn(&str) -> String) -> String {
    let quoted = arg.len() >= 2 && arg.starts_with('\'') && arg.ends_with('\'');
    let inner = if quoted { &arg[1..arg.len() - 1] } else { arg };
    let masked = f(inner);
    if masked == inner {
        arg.to_string()
    } else if quoted {
        format!("'{masked}'")
    } else {
        format!("'{}'", masked.replace('\'', "'\\''"))
    }
}

/// 表单字段一行 `名=值`：名字敏感、值非空且不是文件（`@路径`）时值换成 `****`
fn mask_form_field(field: &str) -> String {
    match field.split_once('=') {
        Some((k, v)) if !v.is_empty() && !v.starts_with('@') && is_sensitive_field(k.trim()) => {
            format!("{k}={MASK}")
        }
        _ => field.to_string(),
    }
}

/// websocat 等价命令开头的 `printf '%s\n' <消息…> | `：每条要发送的消息按请求体规则打码（与 frames 一致）
fn mask_printf_messages(cmd: &str) -> String {
    const HEAD: &str = "printf '%s\\n' ";
    let Some(mut rest) = cmd.strip_prefix(HEAD) else {
        return cmd.to_string();
    };
    let mut out = String::from(HEAD);
    while let Some(m) = shell_arg_re().find(rest) {
        if m.as_str() == "|" {
            break;
        }
        out.push_str(&mask_shell_arg(m.as_str(), |s| {
            mask_fields_in_text(s, false)
        }));
        rest = &rest[m.end()..];
        let spaces = rest.len() - rest.trim_start_matches(' ').len();
        out.push_str(&rest[..spaces]);
        rest = &rest[spaces..];
    }
    out.push_str(rest);
    out
}

/// 命令里的请求体做字段名打码：`--data-raw` / `-d` / `-F` 参数，以及 websocat 命令前 printf 的消息
fn mask_fields_in_command(cmd: &str) -> String {
    let cmd = mask_printf_messages(cmd);
    data_arg_re()
        .replace_all(&cmd, |c: &Captures| {
            let (lead, flag) = (&c[1], &c[2]);
            let arg = if flag == "-F" {
                mask_shell_arg(&c[3], mask_form_field)
            } else {
                mask_shell_arg(&c[3], |s| mask_fields_in_text(s, false))
            };
            format!("{lead}{flag} {arg}")
        })
        .into_owned()
}

/// `body…` 断言：路径最后一段（去掉 `[n]` / `[*]`）敏感时，实际值打码
fn mask_body_check(t: &mut TestReport) {
    let Some(rest) = t.expr.strip_prefix("body") else {
        return;
    };
    let path = rest.split(' ').next().unwrap_or_default();
    let last = path.rsplit('.').next().unwrap_or_default();
    let last = last.split('[').next().unwrap_or_default();
    let keep = |a: &str| a == ABSENT || a == "null" || a == "\"\"";
    if !last.is_empty() && is_sensitive_field(last) {
        if let Some(a) = t.actual.as_mut().filter(|a| !keep(a)) {
            if let Some(d) = &mut t.detail {
                let shown = format!("实际 {a}");
                *d = if d.contains(&shown) {
                    d.replace(&shown, &format!("实际 {MASK}"))
                } else {
                    d.replace(a.as_str(), MASK)
                };
            }
            *a = MASK.to_string();
        }
    }
    // 实际值是对象 / 数组 / 转义串（如 body.$ 原始 SSE）时，里面的敏感字段照常打码
    for s in t.actual.iter_mut().chain(t.detail.iter_mut()) {
        *s = mask_fields_in_detail(s);
    }
}

fn detail_json_str_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        r#"(?:(^|实际 |期望 )"((?:[^"\\]|\\.)*?\\?)…([，；]|$)|"((?:[^"\\]|\\.)*)")"#,
    )
}

fn unescape_partial_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some('b') => out.push('\x08'),
                Some('f') => out.push('\x0c'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn mask_fields_in_detail(detail: &str) -> String {
    let step1 = detail_json_str_re()
        .replace_all(detail, |c: &Captures| {
            if let (Some(prefix), Some(raw), Some(sep)) = (c.get(1), c.get(2), c.get(3)) {
                let inner = unescape_partial_json_str(raw.as_str());
                let masked = mask_stream_text(&inner);
                if masked == inner {
                    return c[0].to_string();
                }
                let encoded = serde_json::to_string(&masked).unwrap_or_default();
                let body = encoded
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(raw.as_str());
                format!("{}\"{body}…{}", prefix.as_str(), sep.as_str())
            } else {
                let Ok(inner) = serde_json::from_str::<String>(&c[0]) else {
                    return c[0].to_string();
                };
                let masked = mask_stream_text(&inner);
                if masked == inner {
                    c[0].to_string()
                } else {
                    serde_json::to_string(&masked).unwrap_or_else(|_| c[0].to_string())
                }
            }
        })
        .into_owned();
    mask_json_fields(&step1)
}

/// `stdout …` / `stderr …` 断言：实际值（原始文本）和 detail（JSON 转义字符串）按字段名打码
fn mask_stream_check(t: &mut TestReport) {
    if !(t.expr.starts_with("stdout ") || t.expr.starts_with("stderr ")) {
        return;
    }
    if let Some(a) = &mut t.actual {
        *a = mask_fields_in_text(a, false);
    }
    if let Some(d) = &mut t.detail {
        *d = mask_fields_in_detail(d);
    }
}

/// 流式文本字段名打码：SSE 原始正文（以 event:/data: 开头）、chunk 切片与带前缀 concat_text
/// 不一定以 `{`/`[` 开头，先按常规文本打码再扫描内嵌 JSON 敏感键值（R-8a08）
fn mask_stream_text(text: &str) -> String {
    mask_json_fields(&mask_fields_in_text(text, false))
}

/// `stream.*` 断言：敏感叶路径打码，同时对 actual 与 detail（含截断 JSON 转义串）按字段名打码
fn mask_stream_assert_check(t: &mut TestReport) {
    if !t.expr.starts_with("stream.") {
        return;
    }
    if let Some(rest) = t.expr.strip_prefix("stream.items") {
        let path = rest.split(' ').next().unwrap_or_default();
        let last = path.rsplit('.').next().unwrap_or_default();
        let last = last.split('[').next().unwrap_or_default();
        let keep = |a: &str| a == ABSENT || a == "null" || a == "\"\"";
        if !last.is_empty() && is_sensitive_field(last) {
            if let Some(a) = t.actual.as_mut().filter(|a| !keep(a)) {
                if let Some(d) = &mut t.detail {
                    let shown = format!("实际 {a}");
                    *d = if d.contains(&shown) {
                        d.replace(&shown, &format!("实际 {MASK}"))
                    } else {
                        d.replace(a.as_str(), MASK)
                    };
                }
                *a = MASK.to_string();
            }
        }
    }
    if let Some(a) = &mut t.actual {
        *a = mask_fields_in_detail(&mask_stream_text(a));
    }
    if let Some(d) = &mut t.detail {
        *d = mask_fields_in_detail(d);
    }
}

/// 单个用例的字段名打码（导出层的后半段；`--json-stream` 的 caseFinished 也用它）。
/// 只做字段名打码，凭据的基础层打码由调用方保证已经做过
pub fn mask_case_fields(c: &mut CaseReport) {
    let is_exec = c.protocol == crate::config::Protocol::Exec;
    if is_exec {
        c.url = mask_json_fields(&c.url);
    }
    if let Some(req) = &mut c.request {
        if is_exec {
            req.url = mask_json_fields(&req.url);
        }
        let content_type = |part: &str| {
            req.headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("content-type") && v.to_lowercase().contains(part)
            })
        };
        req.body = if content_type("multipart/") {
            mask_multipart_lines(&req.body)
        } else {
            mask_fields_in_text(&req.body, content_type("form-urlencoded"))
        };
    }
    if let Some(cmd) = &mut c.curl {
        *cmd = if is_exec {
            mask_json_fields(cmd)
        } else {
            mask_fields_in_command(cmd)
        };
    }
    if let Some(resp) = &mut c.response {
        let is_stream = resp.stream.is_some();
        resp.body = if is_stream {
            mask_stream_text(&resp.body)
        } else {
            mask_fields_in_text(&resp.body, false)
        };
        resp.stderr = mask_fields_in_text(&resp.stderr, false);
        for f in &mut resp.frames {
            f.data = if is_stream {
                mask_stream_text(&f.data)
            } else {
                mask_fields_in_text(&f.data, false)
            };
        }
        if let Some(st) = &mut resp.stream {
            st.concat_text = mask_stream_text(&st.concat_text);
        }
    }
    for t in &mut c.tests {
        mask_body_check(t);
        mask_stream_check(t);
        mask_stream_assert_check(t);
    }
    c.logs.iter_mut().for_each(|l| *l = mask_fields_in_log(l));
}

/// 一行脚本日志的字段名打码：日志常带前缀（`登录返回 {…}`），所以在整行文本上找 JSON 键值，其余字节原样
pub fn mask_fields_in_log(line: &str) -> String {
    mask_json_fields(line)
}

/// `--json-stream` 的一条事件：与导出同一套字段名打码（凭据的基础层打码在构造报告时已经做过）。
/// 带请求 / 响应 / 日志数据的事件返回打码后的副本；其余事件（开始、步骤、界面步骤、循环进度、提示）
/// 不带请求体和响应体，返回 None，按原样输出
pub fn mask_event_fields(ev: &RunEvent) -> Option<RunEvent> {
    match ev {
        RunEvent::CaseFinished { result } => {
            let mut result = result.clone();
            mask_case_fields(&mut result);
            Some(RunEvent::CaseFinished { result })
        }
        RunEvent::RunFinished { report } => Some(RunEvent::RunFinished {
            report: mask_for_export(report),
        }),
        RunEvent::Log { file, line } => Some(RunEvent::Log {
            file: file.clone(),
            line: mask_fields_in_log(line),
        }),
        RunEvent::StreamStarted {
            file,
            status,
            format,
            ttfb_ms,
            headers,
        } => {
            let headers = headers
                .iter()
                .map(|(k, v)| (k.clone(), mask_header_value(k, v).0))
                .collect();
            Some(RunEvent::StreamStarted {
                file: file.clone(),
                status: *status,
                format: *format,
                ttfb_ms: *ttfb_ms,
                headers,
            })
        }
        RunEvent::StreamFrame { file, frame } => {
            let mut frame = frame.clone();
            frame.data = mask_stream_text(&frame.data);
            Some(RunEvent::StreamFrame {
                file: file.clone(),
                frame,
            })
        }
        _ => None,
    }
}

/// 地址里名字敏感的查询参数打码
pub fn mask_url(url: &str) -> String {
    mask_query(url, &mut vec![])
}

/// 终端输出的凭据打码：与报告基础层同一套规则。先从整批结果（未打码的 `CaseResult`）的请求头、响应头、
/// 命令 `-H` 和地址参数里收集原文密值，再逐行打码（按名字 + 长度 ≥ MIN_SECRET_LEN 的密值替换）
pub struct Masker {
    secrets: Vec<String>,
}

impl Masker {
    pub fn for_results(results: &[crate::runner::CaseResult]) -> Self {
        let mut found = vec![];
        for r in results {
            let is_exec = r.protocol == crate::config::Protocol::Exec;
            if is_exec {
                mask_shell_command_collect(&r.url, &mut found);
            } else {
                mask_query(&r.url, &mut found);
            }
            if let Some(cmd) = &r.curl_cmd {
                if is_exec {
                    mask_shell_command_collect(cmd, &mut found);
                } else {
                    mask_command_collect(cmd, &mut found);
                }
            }
            if let Some(req) = &r.request {
                if is_exec {
                    mask_shell_command_collect(&req.url, &mut found);
                } else {
                    mask_query(&req.url, &mut found);
                }
                found.extend(req.headers.iter().flat_map(|(k, v)| {
                    if is_exec {
                        mask_env_or_header(k, v).1
                    } else {
                        mask_header_value(k, v).1
                    }
                }));
            }
            if let Some(resp) = &r.response_snapshot {
                found.extend(
                    resp.headers
                        .iter()
                        .flat_map(|(k, v)| mask_header_value(k, v).1),
                );
            }
        }
        Self {
            secrets: prepare(found),
        }
    }

    /// `$ curl …` 行：-H 头、地址参数，再替换密值
    pub fn command(&self, cmd: &str) -> String {
        replace_secrets(&mask_command(cmd), &self.secrets)
    }

    /// 按协议选择命令打码规则（exec 用 shell 打码，其余用 curl 打码），再替换密值
    pub fn command_for(&self, protocol: crate::config::Protocol, cmd: &str) -> String {
        let masked = if protocol == crate::config::Protocol::Exec {
            mask_shell_command(cmd)
        } else {
            mask_command(cmd)
        };
        replace_secrets(&masked, &self.secrets)
    }

    /// 结果表的地址列
    pub fn url(&self, url: &str) -> String {
        replace_secrets(&mask_url(url), &self.secrets)
    }

    /// 按协议选择地址/命令列打码规则，再替换密值
    pub fn url_for(&self, protocol: crate::config::Protocol, url: &str) -> String {
        let masked = if protocol == crate::config::Protocol::Exec {
            mask_shell_command(url)
        } else {
            mask_url(url)
        };
        replace_secrets(&masked, &self.secrets)
    }

    /// 错误、检查表达式与失败详情等其余文字
    pub fn text(&self, text: &str) -> String {
        replace_secrets(text, &self.secrets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{CaseReport, RunReport, TestReport};
    use crate::runner::{RequestSnapshot, ResponseSnapshot};

    const TOKEN: &str = "tok-0123456789abcdef";

    fn case(name: &str) -> CaseReport {
        CaseReport {
            file: format!("collections/api/{name}.json"),
            name: name.into(),
            description: String::new(),
            tags: vec![],
            method: "GET".into(),
            url: "http://127.0.0.1:9/x".into(),
            protocol: Default::default(),
            status: 200,
            status_text: String::new(),
            duration_ms: 1,
            skipped: false,
            passed: true,
            error: None,
            curl: None,
            request: None,
            response: None,
            tests: vec![],
            logs: vec![],
            finished_at_ms: 0,
        }
    }

    fn response(headers: &[(&str, &str)], body: &str) -> ResponseSnapshot {
        ResponseSnapshot {
            status: 200,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.into(),
            stderr: String::new(),
            duration_ms: 1,
            truncated: false,
            size: 0,
            protocol: Default::default(),
            frames: vec![],
            evidence: None,
            stream: None,
        }
    }

    fn request(headers: &[(&str, &str)], body: &str) -> RequestSnapshot {
        RequestSnapshot {
            method: "POST".into(),
            url: "http://127.0.0.1:9/x".into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.into(),
            truncated: false,
            cwd: String::new(),
        }
    }

    fn report(cases: Vec<CaseReport>) -> RunReport {
        // 不经过 from_cases：直接构造未打码的报告
        RunReport {
            schema: String::new(),
            meta: None,
            total: cases.len(),
            passed: 0,
            failed: 0,
            skipped: 0,
            steps: vec![],
            issues: vec![],
            blocked: None,
            coverage: None,
            results: cases,
            compare: None,
        }
    }

    #[test]
    fn names_and_header_values() {
        for n in [
            "Authorization",
            "COOKIE",
            "Set-Cookie",
            "X-Auth-Token",
            "x-api-key",
            "X-Session-Id",
            "client_secret",
            "access_token",
        ] {
            assert!(is_sensitive_name(n), "{n}");
        }
        for n in ["Content-Type", "X-Case", "X-Trace-Id", "page", "Accept"] {
            assert!(!is_sensitive_name(n), "{n}");
        }
        assert_eq!(
            mask_header_value("Authorization", &format!("Bearer {TOKEN}")),
            ("Bearer ****".to_string(), vec![TOKEN.to_string()])
        );
        assert_eq!(
            mask_header_value("Proxy-Authorization", "Basic dXNlcjpwYXNz"),
            ("Basic ****".to_string(), vec!["dXNlcjpwYXNz".to_string()])
        );
        assert_eq!(
            mask_header_value("Content-Type", "application/json").0,
            "application/json"
        );
        assert_eq!(mask_header_value("X-Api-Key", "k-1").0, "****");
    }

    #[test]
    fn authorization_without_scheme_masks_whole_value() {
        assert_eq!(
            mask_header_value("authorization", "tok-0123456789abcdef"),
            ("****".to_string(), vec![TOKEN.to_string()])
        );
        // scheme 不全是字母：整值打码
        assert_eq!(mask_header_value("Authorization", "a1 xyz").0, "****");
    }

    #[test]
    fn short_header_values_are_masked_but_not_replaced_globally() {
        let mut c = case("a");
        c.request = Some(request(
            &[("Authorization", "Bearer t"), ("X-Token", "abc")],
            "",
        ));
        c.response = Some(response(&[], r#"{"t":"t","abc":"abc"}"#));
        c.curl = Some(
            "curl -X GET http://127.0.0.1:9/x -H 'Authorization: Bearer t' -H 'X-Token: abc'"
                .into(),
        );
        mask_case(&mut c);
        let req = c.request.as_ref().unwrap();
        assert_eq!(req.headers[0].1, "Bearer ****");
        assert_eq!(req.headers[1].1, "****");
        assert_eq!(
            c.response.as_ref().unwrap().body,
            r#"{"t":"t","abc":"abc"}"#
        );
        assert_eq!(
            c.curl.as_deref(),
            Some("curl -X GET http://127.0.0.1:9/x -H 'Authorization: Bearer ****' -H 'X-Token: ****'")
        );
    }

    #[test]
    fn cookie_pairs_and_set_cookie_attributes() {
        assert_eq!(
            mask_header_value("Cookie", "a=1; b=2"),
            (
                "a=****; b=****".to_string(),
                vec!["1".to_string(), "2".to_string()]
            )
        );
        assert_eq!(
            mask_header_value("Set-Cookie", "sid=sess-0123456789; Path=/; HttpOnly"),
            (
                "sid=****; Path=/; HttpOnly".to_string(),
                vec!["sess-0123456789".to_string()]
            )
        );
    }

    #[test]
    fn url_query_params() {
        let mut c = case("q");
        c.url = "http://127.0.0.1:9/x?access_token=abcdefgh123&page=2".into();
        c.curl = Some("curl -X GET 'http://127.0.0.1:9/x?access_token=abcdefgh123&page=2'".into());
        c.logs = vec!["拿到 abcdefgh123".into()];
        mask_case(&mut c);
        assert_eq!(c.url, "http://127.0.0.1:9/x?access_token=****&page=2");
        assert_eq!(
            c.curl.as_deref(),
            Some("curl -X GET 'http://127.0.0.1:9/x?access_token=****&page=2'")
        );
        assert_eq!(c.logs, vec!["拿到 ****".to_string()]);
        // 请求体里同名的表单字段不归基础层管
        assert_eq!(
            mask_command("curl -X POST http://h/x --data-raw 'a=1&password=x'"),
            "curl -X POST http://h/x --data-raw 'a=1&password=x'"
        );
    }

    #[test]
    fn legacy_curl_without_request_snapshot() {
        let mut c = case("legacy");
        c.curl = Some(format!(
            "curl -sS -X GET http://127.0.0.1:9/me -H 'Accept: */*' -H 'Authorization: Bearer {TOKEN}'"
        ));
        c.response = Some(response(&[], &format!(r#"{{"auth":"Bearer {TOKEN}"}}"#)));
        let mut r = report(vec![c]);
        mask_report(&mut r);
        let c = &r.results[0];
        assert_eq!(
            c.curl.as_deref(),
            Some("curl -sS -X GET http://127.0.0.1:9/me -H 'Accept: */*' -H 'Authorization: Bearer ****'")
        );
        assert_eq!(
            c.response.as_ref().unwrap().body,
            r#"{"auth":"Bearer ****"}"#
        );
        // grpcurl / websocat 同样是 -H '名: 值'
        assert_eq!(
            mask_command(
                "grpcurl -plaintext -H 'authorization: Bearer t' -d '{\"id\":1}' 127.0.0.1:9 a.B/C"
            ),
            "grpcurl -plaintext -H 'authorization: Bearer ****' -d '{\"id\":1}' 127.0.0.1:9 a.B/C"
        );
    }

    #[test]
    fn report_collects_secrets_across_cases() {
        let mut login = case("01-login");
        login.response = Some(response(
            &[
                ("Set-Cookie", "sid=sess-0123456789; Path=/; HttpOnly"),
                ("X-Trace-Id", "tr-7"),
            ],
            &format!(r#"{{"code":0,"data":{{"token":"{TOKEN}","uid":42}}}}"#),
        ));
        let mut me = case("02-me");
        me.request = Some(request(
            &[
                ("Authorization", &format!("Bearer {TOKEN}")),
                ("X-Case", "detail"),
            ],
            "",
        ));
        me.response = Some(response(&[("X-Echo", &format!("Bearer {TOKEN}"))], "{}"));
        me.tests = vec![TestReport {
            expr: "body.data.uid = 43".into(),
            pass: false,
            detail: Some(format!("期望 43，实际 \"{TOKEN}\"")),
            actual: Some(format!("\"{TOKEN}\"")),
        }];
        me.error = Some(format!("出错 {TOKEN}"));
        let mut r = report(vec![login, me]);
        mask_report(&mut r);
        let login = &r.results[0];
        let resp = login.response.as_ref().unwrap();
        assert_eq!(resp.body, r#"{"code":0,"data":{"token":"****","uid":42}}"#);
        assert_eq!(resp.headers[0].1, "sid=****; Path=/; HttpOnly");
        assert_eq!(resp.headers[1].1, "tr-7");
        let me = &r.results[1];
        assert_eq!(me.request.as_ref().unwrap().headers[1].1, "detail");
        assert_eq!(me.response.as_ref().unwrap().headers[0].1, "Bearer ****");
        assert_eq!(
            me.tests[0].detail.as_deref(),
            Some("期望 43，实际 \"****\"")
        );
        assert_eq!(me.tests[0].actual.as_deref(), Some("\"****\""));
        assert_eq!(me.error.as_deref(), Some("出错 ****"));
    }

    #[test]
    fn header_checks_mask_actual() {
        let mut c = case("h");
        c.tests = vec![
            TestReport {
                expr: "header Set-Cookie exists".into(),
                pass: true,
                detail: None,
                actual: Some("sid=abc; Path=/".into()),
            },
            TestReport {
                expr: "header X-Trace-Id = \"tr-7\"".into(),
                pass: true,
                detail: None,
                actual: Some("tr-7".into()),
            },
        ];
        mask_case(&mut c);
        assert_eq!(c.tests[0].actual.as_deref(), Some("sid=****; Path=/"));
        assert_eq!(c.tests[0].expr, "header Set-Cookie exists");
        assert_eq!(c.tests[1].actual.as_deref(), Some("tr-7"));
    }

    #[test]
    fn masking_is_idempotent() {
        let mut login = case("01-login");
        login.url = "http://127.0.0.1:9/login?token=abcdefgh123&page=2".into();
        login.curl = Some(format!(
            "curl -X GET 'http://127.0.0.1:9/login?token=abcdefgh123&page=2' -H 'Cookie: a=1; sid=sess-0123456789' -H 'Authorization: {TOKEN}'"
        ));
        login.request = Some(request(
            &[
                ("Cookie", "a=1; sid=sess-0123456789"),
                ("Authorization", TOKEN),
            ],
            &format!(r#"{{"t":"{TOKEN}{TOKEN}"}}"#),
        ));
        login.response = Some(response(
            &[("Set-Cookie", "sid=sess-0123456789; Path=/")],
            &format!(r#"{{"token":"{TOKEN}","password":"pw-123456"}}"#),
        ));
        let mut once = report(vec![login]);
        mask_report(&mut once);
        let mut twice = once.clone();
        mask_report(&mut twice);
        assert_eq!(
            serde_json::to_string(&once).unwrap(),
            serde_json::to_string(&twice).unwrap()
        );
        let exported = mask_for_export(&once);
        assert_eq!(
            serde_json::to_string(&exported).unwrap(),
            serde_json::to_string(&mask_for_export(&exported)).unwrap()
        );
        let text = serde_json::to_string(&once).unwrap();
        assert!(
            !text.contains(TOKEN) && !text.contains("sess-0123456789"),
            "{text}"
        );
        assert!(!text.contains("abcdefgh123"), "{text}");
    }

    #[test]
    fn field_names_case_and_separators() {
        for k in [
            "Password",
            "pass_word",
            "refresh-token",
            "accessToken",
            "refresh_token",
            "id-token",
            "client_secret",
            "user_pwd",
            "x-api-key",
            "JSESSIONID",
        ] {
            assert!(is_sensitive_field(k), "{k}");
        }
        for k in [
            "tokenType",
            "token_type",
            "passwordHint",
            "expires_in",
            "uid",
            "name",
        ] {
            assert!(!is_sensitive_field(k), "{k}");
        }
    }

    #[test]
    fn field_masking_keeps_other_bytes() {
        // 嵌套对象、数组；未打码部分逐字节不变（大整数、键序、重复键、1.0、空白都不改写）
        let src = "{\n  \"data\": {\"accessToken\" : \"at-0123456789abcdef\", \"id\":12345678901234567890,\n  \"tokenType\":\"Bearer\",\"ratio\":1.0,\"a\":1,\"a\":2,\n  \"profile\":{\"password\":\"p@ss\\\"word\"},\"items\":[{\"secret\":\"s3cr3t\"},{\"pwd\":123456},{\"token\":true}]}}";
        let want = "{\n  \"data\": {\"accessToken\" : \"****\", \"id\":12345678901234567890,\n  \"tokenType\":\"Bearer\",\"ratio\":1.0,\"a\":1,\"a\":2,\n  \"profile\":{\"password\":\"****\"},\"items\":[{\"secret\":\"****\"},{\"pwd\":\"****\"},{\"token\":\"****\"}]}}";
        assert_eq!(mask_fields_in_text(src, false), want);
        assert_eq!(mask_fields_in_text(want, false), want, "幂等");
        // 值为对象或数组的敏感键不替换，子字段照常处理
        assert_eq!(
            mask_fields_in_text(
                r#"{"token":{"value":"x","refreshToken":"y"},"secret":["a"]}"#,
                false
            ),
            r#"{"token":{"value":"x","refreshToken":"****"},"secret":["a"]}"#
        );
    }

    #[test]
    fn field_masking_truncated_json() {
        let src = r#"{"list":[{"id":1,"password":"abc"},{"id":2,"password":"de"#;
        assert_eq!(
            mask_fields_in_text(src, false),
            r#"{"list":[{"id":1,"password":"****"},{"id":2,"password":"de"#
        );
    }

    #[test]
    fn field_masking_form_bodies() {
        assert_eq!(
            mask_fields_in_text("a=1&password=x", true),
            "a=1&password=****"
        );
        // 不声明表单，但整段形如 k=v&k2=v2
        assert_eq!(
            mask_fields_in_text("a=1&password=x", false),
            "a=1&password=****"
        );
        assert_eq!(mask_fields_in_text("user=u&pwd=", true), "user=u&pwd=");
    }

    #[test]
    fn field_masking_leaves_plain_text() {
        for s in [
            "pong <b class=\"pwn\">x</b>",
            "password is secret",
            "token: abc",
            "",
            "<二进制响应 16 字节，未保存到历史；发送该用例可预览 / 另存为>",
        ] {
            assert_eq!(mask_fields_in_text(s, false), s);
        }
    }

    #[test]
    fn field_masking_keeps_null_and_empty() {
        let s = r#"{"token":null,"password":"","secret":"x"}"#;
        assert_eq!(
            mask_fields_in_text(s, false),
            r#"{"token":null,"password":"","secret":"****"}"#
        );
    }

    #[test]
    fn field_masking_applies_to_checks_on_export_only() {
        let mut c = case("signin");
        c.request = Some(request(
            &[("Content-Type", "application/x-www-form-urlencoded")],
            "username=u1&password=pw-123456",
        ));
        c.response = Some(response(
            &[("Content-Type", "application/json")],
            r#"{"data":{"accessToken":"at-0123456789abcdef","uid":42}}"#,
        ));
        c.curl = Some(
            "curl -X POST http://127.0.0.1:9/signin --data-raw 'username=u1&password=pw-123456'"
                .into(),
        );
        c.tests = vec![
            TestReport {
                expr: "body.data.accessToken type \"string\"".into(),
                pass: true,
                detail: None,
                actual: Some("\"at-0123456789abcdef\"".into()),
            },
            TestReport {
                expr: "body.data.accessToken = \"x\"".into(),
                pass: false,
                detail: Some("期望 \"x\"，实际 \"at-0123456789abcdef\"".into()),
                actual: Some("\"at-0123456789abcdef\"".into()),
            },
            TestReport {
                expr: "body.data.items[*].token exists".into(),
                pass: true,
                detail: None,
                actual: Some("[\"a\",\"b\"]".into()),
            },
            TestReport {
                expr: "body.data.refreshToken = null".into(),
                pass: true,
                detail: None,
                actual: Some("null".into()),
            },
            TestReport {
                expr: "body.data.uid = 42".into(),
                pass: true,
                detail: None,
                actual: Some("42".into()),
            },
        ];
        let base = report(vec![c]);
        let mut stdout = base.clone();
        mask_report(&mut stdout);
        let text = serde_json::to_string(&stdout).unwrap();
        assert!(
            text.contains("at-0123456789abcdef") && text.contains("pw-123456"),
            "基础层不做字段名打码"
        );

        let out = mask_for_export(&base);
        let c = &out.results[0];
        assert_eq!(
            c.request.as_ref().unwrap().body,
            "username=u1&password=****"
        );
        assert_eq!(
            c.response.as_ref().unwrap().body,
            r#"{"data":{"accessToken":"****","uid":42}}"#
        );
        assert_eq!(c.tests[0].expr, "body.data.accessToken type \"string\"");
        assert_eq!(c.tests[0].actual.as_deref(), Some("****"));
        assert_eq!(c.tests[1].detail.as_deref(), Some("期望 \"x\"，实际 ****"));
        assert_eq!(c.tests[1].actual.as_deref(), Some("****"));
        assert_eq!(c.tests[2].actual.as_deref(), Some("****"));
        assert_eq!(c.tests[3].actual.as_deref(), Some("null"));
        assert_eq!(c.tests[4].actual.as_deref(), Some("42"));
        assert_eq!(
            c.curl.as_deref(),
            Some("curl -X POST http://127.0.0.1:9/signin --data-raw 'username=u1&password=****'")
        );
        let text = serde_json::to_string(&out).unwrap();
        assert!(
            !text.contains("at-0123456789abcdef") && !text.contains("pw-123456"),
            "{text}"
        );
    }

    #[test]
    fn field_masking_of_stream_events() {
        let mut c = case("signin");
        c.response = Some(response(
            &[],
            r#"{"accessToken":"at-1","n":1.0,"big":12345678901234567890}"#,
        ));
        c.logs = vec![r#"登录返回 {"accessToken":"at-1","uid":7}"#.into()];
        let Some(RunEvent::CaseFinished { result }) =
            mask_event_fields(&RunEvent::CaseFinished { result: c.clone() })
        else {
            panic!("caseFinished 应打码")
        };
        assert_eq!(
            result.response.as_ref().unwrap().body,
            r#"{"accessToken":"****","n":1.0,"big":12345678901234567890}"#
        );
        assert_eq!(
            result.logs,
            vec![r#"登录返回 {"accessToken":"****","uid":7}"#.to_string()]
        );
        let Some(RunEvent::RunFinished { report: r }) = mask_event_fields(&RunEvent::RunFinished {
            report: report(vec![c]),
        }) else {
            panic!("runFinished 应打码")
        };
        assert_eq!(
            r.results[0].response.as_ref().unwrap().body,
            result.response.unwrap().body
        );
        let Some(RunEvent::Log { line, .. }) = mask_event_fields(&RunEvent::Log {
            file: "a.json".into(),
            line: r#"{"password":"pw","a":1}"#.into(),
        }) else {
            panic!("log 应打码")
        };
        assert_eq!(line, r#"{"password":"****","a":1}"#);
        // 不带请求 / 响应数据的事件原样输出
        for ev in [
            RunEvent::CaseStarted {
                file: "a".into(),
                name: "b".into(),
            },
            RunEvent::Notice {
                message: r#"{"token":"x"}"#.into(),
            },
        ] {
            assert!(mask_event_fields(&ev).is_none());
        }
    }

    #[test]
    fn field_masking_in_command_bodies() {
        let mut c = case("cmd");
        c.curl = Some(
            r#"curl -X POST http://h/x -H 'X-Id: 1' --data-raw '{"user":"u","password":"it'\''s"}'"#.into(),
        );
        let out = mask_for_export(&report(vec![c.clone()]));
        assert_eq!(
            out.results[0].curl.as_deref(),
            Some(
                r#"curl -X POST http://h/x -H 'X-Id: 1' --data-raw '{"user":"u","password":"****"}'"#
            )
        );
        c.curl = Some(
            "curl -X POST http://h/x --data-raw password=abc -F token=xyz -F file=@a.png".into(),
        );
        let out = mask_for_export(&report(vec![c.clone()]));
        assert_eq!(
            out.results[0].curl.as_deref(),
            Some(
                "curl -X POST http://h/x --data-raw 'password=****' -F 'token=****' -F file=@a.png"
            )
        );
        c.curl = Some(r#"grpcurl -plaintext -d '{"id":1,"apiKey":"k"}' 127.0.0.1:9 a.B/C"#.into());
        let out = mask_for_export(&report(vec![c]));
        assert_eq!(
            out.results[0].curl.as_deref(),
            Some(r#"grpcurl -plaintext -d '{"id":1,"apiKey":"****"}' 127.0.0.1:9 a.B/C"#)
        );
    }

    #[test]
    fn field_masking_in_websocat_messages() {
        let mut c = case("ws");
        c.curl = Some(
            r#"printf '%s\n' '{"type":"auth","token":"tk-0123456789"}' hello '{"password":"it'\''s"}' | websocat -H 'X-Id: 1' ws://127.0.0.1:9/chat"#
                .into(),
        );
        let mut resp = response(&[], "");
        resp.frames = vec![crate::engine::Frame {
            sent: true,
            kind: "text".into(),
            data: r#"{"type":"auth","token":"tk-0123456789"}"#.into(),
            event: None,
            id: None,
            at_ms: 0,
        }];
        c.response = Some(resp);
        let out = mask_for_export(&report(vec![c]));
        let c = &out.results[0];
        assert_eq!(
            c.curl.as_deref(),
            Some(
                r#"printf '%s\n' '{"type":"auth","token":"****"}' hello '{"password":"****"}' | websocat -H 'X-Id: 1' ws://127.0.0.1:9/chat"#
            )
        );
        assert_eq!(
            c.response.as_ref().unwrap().frames[0].data,
            r#"{"type":"auth","token":"****"}"#,
            "与 frames 一致"
        );
    }

    #[test]
    fn field_masking_multipart_lines() {
        // multipart 的请求快照：每个字段一行「名=值」，文件为「名=@路径」
        let body = "user=u1\npassword=pw-123456\napi_key=k\navatar=@fixtures/a.png";
        let want = "user=u1\npassword=****\napi_key=****\navatar=@fixtures/a.png";
        let mut c = case("mp");
        c.request = Some(request(&[], body));
        let out = mask_for_export(&report(vec![c.clone()]));
        assert_eq!(out.results[0].request.as_ref().unwrap().body, want);
        // 显式的 multipart Content-Type 也一样
        c.request = Some(request(
            &[("Content-Type", "multipart/form-data; boundary=x")],
            body,
        ));
        let out = mask_for_export(&report(vec![c]));
        assert_eq!(out.results[0].request.as_ref().unwrap().body, want);
        // 文件字段名即使敏感也不改（值是路径）
        assert_eq!(
            mask_fields_in_text("secret=@k.pem\nname=x", false),
            "secret=@k.pem\nname=x"
        );
        // 多行但不是「名=值」的纯文本不动
        assert_eq!(
            mask_fields_in_text("password=x\nhello world", false),
            "password=x\nhello world"
        );
    }

    #[test]
    fn urls_inside_request_bodies_keep_json_intact() {
        let body = r#"{"cb":"https://a/b?token=abcdefgh1","n":1}"#;
        let mut c = case("cb");
        c.request = Some(request(&[], body));
        c.curl = Some(format!(
            "curl -X POST http://127.0.0.1:9/x --data-raw '{body}'"
        ));
        c.response = Some(response(&[], body));
        let mut r = report(vec![c]);
        mask_report(&mut r);
        let c = &r.results[0];
        let masked = r#"{"cb":"https://a/b?token=****","n":1}"#;
        assert_eq!(
            c.curl.as_deref(),
            Some(format!("curl -X POST http://127.0.0.1:9/x --data-raw '{masked}'").as_str())
        );
        // 只有参数值被替换，JSON 结构逐字节不变
        assert_eq!(c.request.as_ref().unwrap().body, masked);
        assert_eq!(c.response.as_ref().unwrap().body, masked);
        assert_eq!(
            mask_command(r#"x "https://a/b?token=abc" y"#),
            r#"x "https://a/b?token=****" y"#
        );
    }

    #[test]
    fn terminal_masker_uses_report_rules() {
        use crate::runner::CaseResult;
        let mut me = CaseResult::placeholder("collections/api/02-me.json", "查询", None);
        me.url = "http://127.0.0.1:9/me?access_token=abcdefgh123&page=2".into();
        me.request = Some(RequestSnapshot {
            method: "POST".into(),
            url: me.url.clone(),
            headers: vec![("Authorization".into(), format!("Bearer {TOKEN}"))],
            body: format!(r#"{{"t":"{TOKEN}"}}"#),
            truncated: false,
            cwd: String::new(),
        });
        me.curl_cmd = Some(format!(
            "curl -X POST 'http://127.0.0.1:9/me?access_token=abcdefgh123&page=2' -H 'Authorization: Bearer {TOKEN}' --data-raw '{{\"t\":\"{TOKEN}\"}}'"
        ));
        // 03 只在请求体里带着 02 头里用过的 token：跨用例收集
        let mut other = CaseResult::placeholder("collections/api/03-x.json", "其它", None);
        other.curl_cmd = Some(format!(
            "curl -X POST http://127.0.0.1:9/x --data-raw '{{\"t\":\"{TOKEN}\"}}'"
        ));
        let m = Masker::for_results(&[me, other]);
        assert_eq!(
            m.command(&format!(
                "curl -X POST 'http://127.0.0.1:9/me?access_token=abcdefgh123&page=2' -H 'Authorization: Bearer {TOKEN}' --data-raw '{{\"t\":\"{TOKEN}\"}}'"
            )),
            "curl -X POST 'http://127.0.0.1:9/me?access_token=****&page=2' -H 'Authorization: Bearer ****' --data-raw '{\"t\":\"****\"}'"
        );
        assert_eq!(
            m.command(&format!(
                "curl -X POST http://127.0.0.1:9/x --data-raw '{{\"t\":\"{TOKEN}\"}}'"
            )),
            "curl -X POST http://127.0.0.1:9/x --data-raw '{\"t\":\"****\"}'"
        );
        assert_eq!(
            m.url("http://127.0.0.1:9/me?access_token=abcdefgh123&page=2"),
            "http://127.0.0.1:9/me?access_token=****&page=2"
        );
        assert_eq!(
            m.text(&format!("期望 \"x\"，实际 \"Bearer {TOKEN}\"")),
            "期望 \"x\"，实际 \"Bearer ****\""
        );
        // 短值、无关文本不动
        assert_eq!(m.text("期望 43，实际 42"), "期望 43，实际 42");
    }

    #[test]
    fn report_secrets_collects_credentials_across_cases() {
        use crate::runner::CaseResult;
        let mut a = CaseResult::placeholder("collections/api/01.json", "a", None);
        a.request = Some(RequestSnapshot {
            method: "GET".into(),
            url: "http://127.0.0.1:9/me?access_token=qry-0123456789".into(),
            headers: vec![("Authorization".into(), format!("Bearer {TOKEN}"))],
            body: String::new(),
            truncated: false,
            cwd: String::new(),
        });
        a.url = "http://127.0.0.1:9/me?access_token=qry-0123456789".into();
        let b = CaseResult::placeholder("collections/api/02.json", "b", None);
        let found = report_secrets(&[a, b]);
        // 肯定：头与地址参数里的凭据原文都被收集
        assert!(found.iter().any(|s| s == TOKEN), "{found:?}");
        assert!(found.iter().any(|s| s == "qry-0123456789"), "{found:?}");
        // 已排好序：长的在前，可直接交给 replace_secrets
        assert!(found.windows(2).all(|w| w[0].len() >= w[1].len()));
        let out = replace_secrets(&format!("x {TOKEN} y qry-0123456789"), &found);
        assert_eq!(out, "x **** y ****");
        // 否定：没有凭据的运行不收集任何东西
        assert!(report_secrets(&[CaseResult::placeholder("c.json", "c", None)]).is_empty());
    }

    #[test]
    fn shell_command() {
        let cases = [
            (
                "PGPASSWORD=pg-secret-123 psql -h db.example.test",
                "PGPASSWORD=**** psql -h db.example.test",
            ),
            (
                "REDISCLI_AUTH='r3dis pass' redis-cli GET k",
                "REDISCLI_AUTH=**** redis-cli GET k",
            ),
            (
                "redis-cli -h 127.0.0.1 -p 6379 -a 'r3dis pass' GET k",
                "redis-cli -h 127.0.0.1 -p 6379 -a **** GET k",
            ),
            (
                "mysql -uroot -pMyPass123 -e 'select 1'",
                "mysql -uroot -p**** -e 'select 1'",
            ),
            (
                "tool --password=abc12345 --token xyz98765 --port 6379",
                "tool --password=**** --token **** --port 6379",
            ),
            (
                "redis-cli -u redis://:s3cret-pw@127.0.0.1:6379 PING",
                "redis-cli -u redis://:****@127.0.0.1:6379 PING",
            ),
            (
                r#"mongosh "mongodb://admin:p%40ss@db.example.test/x?authSource=admin""#,
                r#"mongosh "mongodb://admin:****@db.example.test/x?authSource=admin""#,
            ),
            (
                "echo hello --port 1 FOO=bar -a x",
                "echo hello --port 1 FOO=bar -a x",
            ),
            ("ssh -p 2222 host", "ssh -p 2222 host"),
            ("redis-cli -asecret123 GET k", "redis-cli -a**** GET k"),
            (
                "mariadb -uroot -pmaria123 -e 'select 1'",
                "mariadb -uroot -p**** -e 'select 1'",
            ),
            (
                "mysqldump -uroot -p 'not_pw' db",
                "mysqldump -uroot -p 'not_pw' db",
            ),
            (
                "tool --requirepass s3cret --auth=tok123 --pass mypass",
                "tool --requirepass **** --auth=**** --pass ****",
            ),
            (
                r#"curl "https://example.test/x?token=qtok1234&page=1""#,
                r#"curl "https://example.test/x?token=****&page=1""#,
            ),
            (
                "echo ok;PGPASSWORD=s1 && API_TOKEN=\"s 2\" | SECRET_KEY=s3",
                "echo ok;PGPASSWORD=**** && API_TOKEN=**** | SECRET_KEY=****",
            ),
        ];
        for (input, want) in cases {
            let got = mask_shell_command(input);
            assert_eq!(got, want, "input: {input}");
            assert_eq!(mask_shell_command(&got), got, "idempotent: {input}");
        }
        assert_eq!(
            shell_command_secrets("tool --password=abc12345 --token xyz98765 --port 6379"),
            vec!["abc12345".to_string(), "xyz98765".to_string()]
        );
        assert_eq!(
            shell_command_secrets(
                "PGPASSWORD=short redis-cli -a 'long-secret-123' --token=longer-secret-1234 --password=long-secret-123"
            ),
            vec![
                "longer-secret-1234".to_string(),
                "long-secret-123".to_string()
            ]
        );
    }

    #[test]
    fn exec_stderr_and_checks_are_masked() {
        let mut c = case("exec");
        c.protocol = crate::config::Protocol::Exec;
        c.method = "EXEC".into();
        c.url = "redis-cli -a lit-pass-0123456789 GET k".into();
        c.curl = Some(
            "cd '/tmp' && API_TOKEN='env-tok-0123456789' sh -c 'redis-cli -a lit-pass-0123456789 GET k'"
                .into(),
        );
        c.request = Some(RequestSnapshot {
            method: "EXEC".into(),
            url: c.url.clone(),
            headers: vec![("API_TOKEN".into(), "env-tok-0123456789".into())],
            body: String::new(),
            truncated: false,
            cwd: "/tmp".into(),
        });
        let mut resp = response(&[], r#"{"password":"json-pw-0123456789","n":1}"#);
        resp.stderr =
            r#"err env-tok-0123456789 lit-pass-0123456789 {"token":"json-tok-0123456789"}"#.into();
        c.response = Some(resp);
        c.tests = vec![
            TestReport {
                expr: "stdout contains \"nomatch\"".into(),
                pass: false,
                detail: Some(
                    r#"期望包含 "nomatch"，实际 "{\"password\":\"json-pw-0123456789\",\"n\":1}""#
                        .into(),
                ),
                actual: Some(r#"{"password":"json-pw-0123456789","n":1}"#.into()),
            },
            TestReport {
                expr: "stderr = \"x\"".into(),
                pass: false,
                detail: Some(r#"期望 "x"，实际 "{\"secret\":\"sec-0123456789\"}""#.into()),
                actual: Some(r#"{"secret":"sec-0123456789"}"#.into()),
            },
        ];

        // 基础层：命令与 env 里的密值在 stderr 里替换掉，字段名不动
        let mut base = report(vec![c.clone()]);
        mask_report(&mut base);
        let bc = &base.results[0];
        assert_eq!(bc.url, "redis-cli -a **** GET k");
        assert_eq!(
            bc.response.as_ref().unwrap().stderr,
            r#"err **** **** {"token":"json-tok-0123456789"}"#
        );

        // 导出层：stderr 和 stdout/stderr 断言的 actual/detail 按字段名打码
        let mut exp_resp = response(&[], r#"{"password":"json-pw-0123456789","n":1}"#);
        exp_resp.stderr = r#"{"token":"json-tok-0123456789"}"#.into();
        c.response = Some(exp_resp);
        let exported = mask_for_export(&report(vec![c.clone()]));
        let ec = &exported.results[0];
        assert_eq!(ec.response.as_ref().unwrap().stderr, r#"{"token":"****"}"#);
        assert_eq!(
            ec.tests[0].actual.as_deref(),
            Some(r#"{"password":"****","n":1}"#)
        );
        assert_eq!(
            ec.tests[0].detail.as_deref(),
            Some(r#"期望包含 "nomatch"，实际 "{\"password\":\"****\",\"n\":1}""#)
        );
        assert_eq!(ec.tests[1].actual.as_deref(), Some(r#"{"secret":"****"}"#));
        assert_eq!(
            ec.tests[1].detail.as_deref(),
            Some(r#"期望 "x"，实际 "{\"secret\":\"****\"}""#)
        );

        // 事件流 CaseFinished 同样对 stderr 字段名打码
        let Some(RunEvent::CaseFinished { result }) =
            mask_event_fields(&RunEvent::CaseFinished { result: c })
        else {
            panic!("caseFinished 应打码");
        };
        assert_eq!(
            result.response.as_ref().unwrap().stderr,
            r#"{"token":"****"}"#
        );

        // 超过 120 字符被 show() 截断成 … 的 stdout 失败 detail 也打码
        let mut clipped = case("clipped");
        clipped.tests = vec![TestReport {
            expr: "stdout contains \"nomatch\"".into(),
            pass: false,
            detail: Some(format!(
                "期望包含 \"nomatch\"，实际 \"{{\\\"password\\\":\\\"json-pw-0123456789\\\",\\\"pad\\\":\\\"{}…",
                "x".repeat(80)
            )),
            actual: Some(format!(
                r#"{{"password":"json-pw-0123456789","pad":"{}…"#,
                "x".repeat(80)
            )),
        }];
        let clipped_out = mask_for_export(&report(vec![clipped]));
        let ct = &clipped_out.results[0].tests[0];
        assert!(
            !ct.actual.as_deref().unwrap().contains("json-pw-0123456789")
                && ct
                    .actual
                    .as_deref()
                    .unwrap()
                    .contains(r#""password":"****""#),
            "{ct:?}"
        );
        assert!(
            !ct.detail.as_deref().unwrap().contains("json-pw-0123456789")
                && ct
                    .detail
                    .as_deref()
                    .unwrap()
                    .contains(r#"\"password\":\"****\""#),
            "{ct:?}"
        );

        // 多运算符超长截断 detail（；分隔）、双侧超长（，分隔）、截断在末尾 \ 处、左截断右短串
        let pad = "x".repeat(80);
        let multi_cases = [
            (
                "multi_op_clipped",
                format!(
                    "期望包含 \"a\"，实际 \"{{\\\"password\\\":\\\"pw1-0123456789\\\",\\\"pad\\\":\\\"{pad}…；期望以 \"b\" 结尾，实际 \"{{\\\"password\\\":\\\"pw2-0123456789\\\",\\\"pad\\\":\\\"{pad}…"
                ),
                vec!["pw1-0123456789", "pw2-0123456789"],
                2usize,
            ),
            (
                "multi_op_len_clipped",
                format!(
                    "期望包含 \"a\"，实际 \"{{\\\"password\\\":\\\"pw1-0123456789\\\",\\\"pad\\\":\\\"{pad}…；期望长度为 5（实际 42），实际 \"{{\\\"password\\\":\\\"pw2-0123456789\\\",\\\"pad\\\":\\\"{pad}…"
                ),
                vec!["pw1-0123456789", "pw2-0123456789"],
                2usize,
            ),
            (
                "both_sides_clipped",
                format!(
                    "期望 \"{{\\\"password\\\":\\\"exp-0123456789\\\",\\\"pad\\\":\\\"{pad}…，实际 \"{{\\\"password\\\":\\\"act-0123456789\\\",\\\"pad\\\":\\\"{pad}…"
                ),
                vec!["exp-0123456789", "act-0123456789"],
                2usize,
            ),
            (
                "clipped_at_trailing_backslash",
                format!(
                    "期望包含 \"a\"，实际 \"{{\\\"password\\\":\\\"bs-0123456789\\\",\\\"pad\\\":\\\"{pad}\\…"
                ),
                vec!["bs-0123456789"],
                1usize,
            ),
            (
                "left_clipped_right_short_json",
                format!(
                    "期望 \"{{\\\"password\\\":\\\"left-0123456789\\\",\\\"pad\\\":\\\"{pad}…，实际 \"{{\\\"password\\\":\\\"right-0123456789\\\"}}\""
                ),
                vec!["left-0123456789", "right-0123456789"],
                2usize,
            ),
        ];
        for (label, detail, leaks, want_masks) in multi_cases {
            let mut mc = case(label);
            mc.tests = vec![TestReport {
                expr: "stdout contains \"a\" · endsWith \"b\"".into(),
                pass: false,
                detail: Some(detail),
                actual: None,
            }];
            let out = mask_for_export(&report(vec![mc]));
            let d = out.results[0].tests[0].detail.as_deref().unwrap();
            for leak in leaks {
                assert!(!d.contains(leak), "{label} 泄漏了 {leak}: {d}");
            }
            assert_eq!(
                d.matches(r#"\"password\":\"****\""#).count(),
                want_masks,
                "{label} 应有 {want_masks} 处打码标记: {d}"
            );
            // 幂等
            let out2 = mask_for_export(&out);
            assert_eq!(
                out2.results[0].tests[0].detail.as_deref(),
                Some(d),
                "{label} 幂等"
            );
        }

        // 终端 Masker 对 exec 收集命令与 env 密值并用 command_for / url_for 打码
        use crate::runner::CaseResult;
        let mut ex = CaseResult::placeholder("collections/ex/01.json", "exec", None);
        ex.protocol = crate::config::Protocol::Exec;
        ex.method = "EXEC".into();
        ex.url = "redis-cli -a lit-pass-0123456789; echo $API_TOKEN".into();
        ex.curl_cmd = Some(
            "cd '/tmp' && API_TOKEN='env-tok-0123456789' sh -c 'redis-cli -a lit-pass-0123456789; echo $API_TOKEN'"
                .into(),
        );
        ex.request = Some(RequestSnapshot {
            method: "EXEC".into(),
            url: ex.url.clone(),
            headers: vec![("API_TOKEN".into(), "env-tok-0123456789".into())],
            body: String::new(),
            truncated: false,
            cwd: "/tmp".into(),
        });
        let m = Masker::for_results(&[ex]);
        assert_eq!(
            m.url_for(
                crate::config::Protocol::Exec,
                "redis-cli -a lit-pass-0123456789; echo $API_TOKEN"
            ),
            "redis-cli -a ****; echo $API_TOKEN"
        );
        assert_eq!(
            m.command_for(
                crate::config::Protocol::Exec,
                "cd '/tmp' && API_TOKEN='env-tok-0123456789' sh -c 'redis-cli -a lit-pass-0123456789'"
            ),
            "cd '/tmp' && API_TOKEN=**** sh -c 'redis-cli -a ****'"
        );
        assert_eq!(
            m.text("env-tok-0123456789 lit-pass-0123456789"),
            "**** ****"
        );
    }

    #[test]
    fn stream_redaction_events_concat_asserts_and_idempotency() {
        const SECRET_TOK: &str = "st-0123456789abcdef";
        const SECRET_PW: &str = "pw-fedcba9876543210";

        // 1. RunEvent::StreamStarted / StreamFrame 脱敏
        let ev_started = RunEvent::StreamStarted {
            file: "a.json".into(),
            status: 200,
            format: crate::engine::StreamFormat::Sse,
            ttfb_ms: 10,
            headers: vec![
                ("Authorization".into(), format!("Bearer {SECRET_TOK}")),
                ("Set-Cookie".into(), format!("sid={SECRET_PW}; HttpOnly")),
                ("Content-Type".into(), "text/event-stream".into()),
            ],
        };
        let masked_started = mask_event_fields(&ev_started).expect("StreamStarted 应返回打码副本");
        let RunEvent::StreamStarted { headers, .. } = masked_started else {
            panic!("应为 StreamStarted");
        };
        assert_eq!(headers[0].1, "Bearer ****");
        assert_eq!(headers[1].1, "sid=****; HttpOnly");
        assert_eq!(headers[2].1, "text/event-stream");
        assert!(!headers
            .iter()
            .any(|(_, v)| v.contains(SECRET_TOK) || v.contains(SECRET_PW)));

        let ev_frame = RunEvent::StreamFrame {
            file: "a.json".into(),
            frame: crate::engine::Frame {
                sent: false,
                kind: "sse".into(),
                data: format!(r#"{{"token":"{SECRET_TOK}","msg":"hi"}}"#),
                event: Some("delta".into()),
                id: Some("1".into()),
                at_ms: 15,
            },
        };
        let masked_frame = mask_event_fields(&ev_frame).expect("StreamFrame 应返回打码副本");
        let RunEvent::StreamFrame { frame, .. } = masked_frame else {
            panic!("应为 StreamFrame");
        };
        assert!(frame.data.contains(r#""token":"****""#), "{}", frame.data);
        assert!(!frame.data.contains(SECRET_TOK), "{}", frame.data);

        // 非 `{`/`[` 起始的 chunk 切片 StreamFrame 也必须打码（R-8a08 / R-214a）
        let ev_chunk_frame = RunEvent::StreamFrame {
            file: "a.json".into(),
            frame: crate::engine::Frame {
                sent: false,
                kind: "chunk".into(),
                data: format!(r#"prefix,"token":"{SECRET_TOK}","password":"{SECRET_PW}""#),
                event: None,
                id: None,
                at_ms: 18,
            },
        };
        let masked_chunk =
            mask_event_fields(&ev_chunk_frame).expect("chunk StreamFrame 应返回打码副本");
        let RunEvent::StreamFrame { frame: cf, .. } = masked_chunk else {
            panic!("应为 StreamFrame");
        };
        assert!(cf.data.contains(r#""token":"****""#), "{}", cf.data);
        assert!(cf.data.contains(r#""password":"****""#), "{}", cf.data);
        assert!(!cf.data.contains(SECRET_TOK), "{}", cf.data);
        assert!(!cf.data.contains(SECRET_PW), "{}", cf.data);

        // 2. CaseReport / mask_for_export: 真实非空 SSE resp.body、非 JSON 起始帧、带前缀 concat_text、frames event/id、stream.* 断言
        let mut c = case("stream");
        c.request = Some(request(
            &[("Authorization", &format!("Bearer {TOKEN}"))],
            "",
        ));
        let raw_sse_body = format!(
            "event: delta\ndata: {{\"token\":\"{SECRET_TOK}\",\"password\":\"{SECRET_PW}\"}}\n\ndata: [DONE]\n\n"
        );
        let mut resp = response(&[("Content-Type", "text/event-stream")], &raw_sse_body);
        resp.frames = vec![
            crate::engine::Frame {
                sent: false,
                kind: "sse".into(),
                data: format!(r#"{{"token":"{SECRET_TOK}","echo":"{TOKEN}"}}"#),
                event: Some(format!("ev-{TOKEN}")),
                id: Some(format!("id-{TOKEN}")),
                at_ms: 10,
            },
            crate::engine::Frame {
                sent: false,
                kind: "chunk".into(),
                data: format!(r#"slice,"password":"{SECRET_PW}","ok":true"#),
                event: None,
                id: None,
                at_ms: 12,
            },
        ];
        resp.stream = Some(crate::engine::StreamSummary {
            format: crate::engine::StreamFormat::Sse,
            ttfb_ms: 8,
            event_count: 2,
            stop_reason: crate::engine::StopReason::Eof,
            concat_text: format!(r#"prefix {{"password":"{SECRET_PW}","echo":"{TOKEN}"}}"#),
            concat_truncated: false,
        });
        c.response = Some(resp);
        let pad = "a".repeat(80);
        c.tests = vec![
            TestReport {
                expr: "stream.items[-1].data.token = \"ok\"".into(),
                pass: false,
                detail: Some(format!("期望 \"ok\"，实际 \"{SECRET_TOK}\"")),
                actual: Some(format!("\"{SECRET_TOK}\"")),
            },
            TestReport {
                expr: "stream.concat contains \"x\"".into(),
                pass: false,
                detail: Some(format!(
                    "期望包含 \"x\"，实际 \"{{\\\"password\\\":\\\"{SECRET_PW}\\\",\\\"pad\\\":\\\"{pad}…"
                )),
                actual: Some(format!(r#"{{"password":"{SECRET_PW}","pad":"{pad}…"#)),
            },
            TestReport {
                expr: "stream.concat contains \"y\"".into(),
                pass: false,
                detail: Some(format!(
                    "期望包含 \"y\"，实际 \"prefix {{\\\"password\\\":\\\"{SECRET_PW}\\\",\\\"pad\\\":\\\"{pad}…"
                )),
                actual: Some(format!(r#"prefix {{"password":"{SECRET_PW}","pad":"{pad}…"#)),
            },
            TestReport {
                expr: "stream.items[-1].data = \"ok\"".into(),
                pass: false,
                detail: Some(format!(
                    "期望 \"ok\"，实际 \"prefix {{\\\"token\\\":\\\"{SECRET_TOK}\\\"}}\""
                )),
                actual: Some(format!(r#""prefix {{\"token\":\"{SECRET_TOK}\"}}""#)),
            },
            TestReport {
                expr: "body.$ contains \"z\"".into(),
                pass: false,
                detail: Some(format!(
                    "期望包含 \"z\"，实际 \"event: delta\\ndata: {{\\\"token\\\":\\\"{SECRET_TOK}\\\"}}…\""
                )),
                actual: Some(format!(
                    r#""event: delta\ndata: {{\"token\":\"{SECRET_TOK}\"}}…"#
                )),
            },
        ];
        let out = mask_for_export(&report(vec![c]));
        let r = &out.results[0];
        let resp = r.response.as_ref().unwrap();
        // R-214a: 真实 SSE 原始 resp.body（以 event:/data: 开头）肯定 + 否定双断言
        assert!(resp.body.contains(r#""token":"****""#), "{}", resp.body);
        assert!(resp.body.contains(r#""password":"****""#), "{}", resp.body);
        assert!(!resp.body.contains(SECRET_TOK), "{}", resp.body);
        assert!(!resp.body.contains(SECRET_PW), "{}", resp.body);

        // frames[0] (JSON) 与 frames[1] (非 JSON 起始切片)
        assert!(resp.frames[0].data.contains("****"));
        assert!(!resp.frames[0].data.contains(SECRET_TOK));
        assert!(!resp.frames[0].data.contains(TOKEN));
        assert_eq!(resp.frames[0].event.as_deref(), Some("ev-****"));
        assert_eq!(resp.frames[0].id.as_deref(), Some("id-****"));
        assert!(
            resp.frames[1].data.contains(r#""password":"****""#),
            "{}",
            resp.frames[1].data
        );
        assert!(
            !resp.frames[1].data.contains(SECRET_PW),
            "{}",
            resp.frames[1].data
        );

        let st = resp.stream.as_ref().unwrap();
        assert!(
            st.concat_text.contains(r#""password":"****""#),
            "{}",
            st.concat_text
        );
        assert!(
            st.concat_text.contains(r#""echo":"****""#),
            "{}",
            st.concat_text
        );
        assert!(!st.concat_text.contains(SECRET_PW));
        assert!(!st.concat_text.contains(TOKEN));

        // stream.items[-1].data.token 断言
        assert_eq!(r.tests[0].actual.as_deref(), Some("****"));
        let d0 = r.tests[0].detail.as_deref().unwrap();
        assert!(d0.contains("实际 ****"), "{d0}");
        assert!(!d0.contains(SECRET_TOK), "{d0}");

        // stream.concat 截断转义 JSON 断言
        let a1 = r.tests[1].actual.as_deref().unwrap();
        assert!(a1.contains(r#""password":"****""#), "{a1}");
        assert!(!a1.contains(SECRET_PW), "{a1}");
        let d1 = r.tests[1].detail.as_deref().unwrap();
        assert!(d1.contains(r#"\"password\":\"****\""#), "{d1}");
        assert!(!d1.contains(SECRET_PW), "{d1}");

        // R-214a: 带非 JSON 前缀的 stream.concat 截断 detail 与 actual
        let a2 = r.tests[2].actual.as_deref().unwrap();
        assert!(a2.contains(r#""password":"****""#), "{a2}");
        assert!(!a2.contains(SECRET_PW), "{a2}");
        let d2 = r.tests[2].detail.as_deref().unwrap();
        assert!(d2.contains(r#"\"password\":\"****\""#), "{d2}");
        assert!(!d2.contains(SECRET_PW), "{d2}");

        // R-214a: 带非 JSON 前缀的 stream.items 完整转义 detail 与 actual
        let a3 = r.tests[3].actual.as_deref().unwrap();
        assert!(a3.contains(r#"\"token\":\"****\""#), "{a3}");
        assert!(!a3.contains(SECRET_TOK), "{a3}");
        let d3 = r.tests[3].detail.as_deref().unwrap();
        assert!(d3.contains(r#"\"token\":\"****\""#), "{d3}");
        assert!(!d3.contains(SECRET_TOK), "{d3}");

        // R-214a: body.$ 原始 SSE 文本的 detail 与 actual
        let a4 = r.tests[4].actual.as_deref().unwrap();
        assert!(a4.contains(r#"\"token\":\"****\""#), "{a4}");
        assert!(!a4.contains(SECRET_TOK), "{a4}");
        let d4 = r.tests[4].detail.as_deref().unwrap();
        assert!(d4.contains(r#"\"token\":\"****\""#), "{d4}");
        assert!(!d4.contains(SECRET_TOK), "{d4}");

        // 幂等性
        let out2 = mask_for_export(&out);
        assert_eq!(
            serde_json::to_value(&out2).unwrap(),
            serde_json::to_value(&out).unwrap()
        );
    }
}
