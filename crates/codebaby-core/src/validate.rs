use crate::config::{load_strict, Collection, EnvFile, Project, TestCase};
use crate::runner::discover::{self, DiscoveredCase};
use crate::script::{QuickJsHost, ScriptHost};
use crate::vars::{find_undefined, VarVal, Vars};
use anyhow::Result;
use std::path::Path;

/// 校验问题（AI 可消费：file/level/rule/message 四元组）
#[derive(serde::Serialize, Clone, Debug)]
pub struct ValidationIssue {
    pub file: String,
    pub level: &'static str, // error / warn
    pub rule: &'static str,
    pub message: String,
    /// `codebaby fmt --fix` 能自动改写（写法建议类问题）
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fixable: bool,
}

impl ValidationIssue {
    /// 写法建议（不影响验收结论）：`fmt --fix` 能改的一键改写，其余交给 AI；人不需要逐条处理
    pub fn is_style(&self) -> bool {
        self.level == "warn" && crate::teach::STYLE_RULES.contains(&self.rule)
    }
}

/// 给 AI 的修改指令：按文件列出每条建议与改法（粘贴到对话即可）；没有可交给 AI 的建议时为空。env 为空则命令里不带 -e
pub fn ai_brief(issues: &[ValidationIssue], env: &str) -> String {
    let todo: Vec<&ValidationIssue> = issues
        .iter()
        .filter(|i| i.is_style() && !i.fixable)
        .collect();
    if todo.is_empty() {
        return String::new();
    }
    let mut files: Vec<&str> = todo.iter().map(|i| i.file.as_str()).collect();
    files.dedup();
    let mut out = String::from("请修改 codebaby 项目里下面这些文件的写法（路径相对项目根；只改写法与编排，不改变验收的内容）。先读 `codebaby guide` 了解写法（流程相关读 `codebaby guide flow`）。\n");
    for f in files {
        out.push_str(&format!("\n{f}\n"));
        for i in todo.iter().filter(|i| i.file == f) {
            out.push_str(&format!("- [{}] {}\n", i.rule, i.message));
        }
    }
    let e = if env.is_empty() {
        String::new()
    } else {
        format!(" -e {env}")
    };
    out.push_str(&format!("\n改完执行 `codebaby validate{e}` 确认这些建议消失，再 `codebaby verify{e}` 确认结论没变。\n"));
    out
}

/// 「复制给 AI」的完整内容：有待改的写法建议时，先是修改指令，再附写法速查（AI 在聊天里、读不到本机命令时也能照着改）；
/// 没有待改的就只是写法速查。桌面端所有「复制给 AI」入口用的都是它
pub fn ai_prompt(issues: &[ValidationIssue], env: &str) -> String {
    let card = crate::guide::quickstart();
    let brief = ai_brief(issues, env);
    if brief.is_empty() {
        card
    } else {
        format!("{brief}\n---\n以下是 codebaby 的写法速查（与已安装版本一致）：\n\n{card}")
    }
}

/// webhook 地址的问题：必须是 http(s) 开头（`{{变量}}` 开头的运行时才知道，不判断）
fn webhook_problem(url: &str, at: &str) -> Option<String> {
    let u = url.trim();
    (u.is_empty()
        || !(u.starts_with("http://") || u.starts_with("https://") || u.starts_with("{{")))
    .then(|| format!("{at}：要写 http:// 或 https:// 开头的地址"))
}

/// remote.address 的问题：非空、无空白/控制字符、仅 http:// 或 主机[:端口] / [ipv6]:端口、不含 ?/#/userinfo @ 且端口合法
fn remote_address_problem(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.trim().is_empty() {
        return Some("remote.address 不能为空：写 主机[:端口] 或 http://主机:端口".into());
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Some("remote.address 不能包含空白或控制字符".into());
    }
    let hostport = if let Some((scheme, rest)) = raw.split_once("://") {
        if !scheme.eq_ignore_ascii_case("http") {
            return Some(format!(
                "remote.address 仅支持 http:// 或 主机[:端口]（不支持 {scheme}://）"
            ));
        }
        rest
    } else {
        raw
    };
    if hostport.contains('@') {
        return Some("remote.address 不能包含 @（userinfo 凭据）".into());
    }
    if hostport.contains('?') || hostport.contains('#') {
        return Some("remote.address 不能包含 ? 或 #".into());
    }
    if hostport.contains('/') || hostport.contains('\\') {
        return Some("remote.address 不能包含路径分隔符 / 或 \\".into());
    }
    if hostport.is_empty() {
        return Some("remote.address 缺少主机名".into());
    }
    let check_port = |p: &str| -> Option<String> {
        match p.parse::<u16>() {
            Ok(n) if n > 0 => None,
            _ => Some(format!("remote.address 端口不合法（需 1..=65535）: {p}")),
        }
    };
    if let Some(rest) = hostport.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Some("remote.address 的 IPv6 地址缺少 ]".into());
        };
        if host.is_empty() || host.parse::<std::net::Ipv6Addr>().is_err() {
            return Some(format!("remote.address 的 IPv6 地址不合法: [{host}]"));
        }
        return match tail {
            "" => None,
            _ => match tail.strip_prefix(':') {
                Some(p) => check_port(p),
                None => {
                    Some("remote.address 的 IPv6 地址端口格式不合法（应为 [ipv6]:端口）".into())
                }
            },
        };
    }
    if hostport.contains('[') || hostport.contains(']') {
        return Some("remote.address 的方括号不匹配".into());
    }
    let colons = hostport.bytes().filter(|&b| b == b':').count();
    if colons > 1 {
        return Some("remote.address 的 IPv6 地址需使用 [ipv6]:端口 格式".into());
    }
    if let Some((host, port)) = hostport.split_once(':') {
        if host.is_empty() {
            return Some("remote.address 缺少主机名".into());
        }
        return check_port(port);
    }
    None
}

pub const CASE_SCHEMA: &str = include_str!("../../../docs/schema/case.schema.json");
pub const COLLECTION_SCHEMA: &str = include_str!("../../../docs/schema/collection.schema.json");
pub const ENV_SCHEMA: &str = include_str!("../../../docs/schema/env.schema.json");
pub const PROJECT_SCHEMA: &str = include_str!("../../../docs/schema/project.schema.json");

fn schema_check(
    schema_json: &str,
    doc_path: &Path,
    doc_name: &str,
    issues: &mut Vec<ValidationIssue>,
) -> bool {
    let raw = match std::fs::read_to_string(doc_path) {
        Ok(r) => r,
        Err(_) => return false,
    };
    let doc: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            issues.push(ValidationIssue {
                fixable: false,
                file: doc_path.display().to_string(),
                level: "error",
                rule: "json-parse",
                message: format!("JSON 解析失败: {e}"),
            });
            return false;
        }
    };
    let schema: serde_json::Value = serde_json::from_str(schema_json).expect("内置 schema 合法");
    let compiled = jsonschema::JSONSchema::compile(&schema).expect("内置 schema 可编译");
    if let Err(errors) = compiled.validate(&doc) {
        let known = crate::hint::schema_keys(&schema);
        let mut env_reported = false;
        for e in errors {
            let text = e.to_string();
            let at = e.instance_path.to_string();
            // exec.run 为空、exec.env 的变量名不合法：schema 原话只说「太短」「不匹配」，换成点名字段的说法
            if doc_name == "case" {
                if let Some((once, hint)) = exec_schema_hint(&doc, &at) {
                    if once {
                        if env_reported {
                            continue;
                        }
                        env_reported = true;
                    }
                    issues.push(ValidationIssue {
                        fixable: false,
                        file: doc_path.display().to_string(),
                        level: "error",
                        rule: "schema",
                        message: format!("[{doc_name}] {hint}（位置 {at}）"),
                    });
                    continue;
                }
            }
            let message = match crate::hint::from_schema_message(&text, &known) {
                Some(hint) => {
                    let at = e.instance_path.to_string();
                    format!(
                        "[{doc_name}] {hint}{}",
                        if at.is_empty() {
                            String::new()
                        } else {
                            format!("（位置 {at}）")
                        }
                    )
                }
                None => {
                    let at = e.instance_path.to_string();
                    if at.is_empty() {
                        format!("[{doc_name}] {text}")
                    } else {
                        format!("[{doc_name}] {text}（位置 {at}）")
                    }
                }
            };
            issues.push(ValidationIssue {
                fixable: false,
                file: doc_path.display().to_string(),
                level: "error",
                rule: "schema",
                message,
            });
        }
        return false;
    }
    true
}

/// exec 变量名：字母或下划线开头，其余字母数字下划线（与 schema 的 env 键 pattern 一致）
fn is_env_name(k: &str) -> bool {
    let mut chars = k.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// exec 的 schema 错误里能说得更清楚的两条：run 为空字符串、env 的变量名不合法。
/// 返回 (同一类只报一次, 说法)；其余 schema 错误（类型不对、多余字段…）返回 None 走通用提示
fn exec_schema_hint(doc: &serde_json::Value, at: &str) -> Option<(bool, String)> {
    if at == "/exec/run" && doc.pointer(at).and_then(|v| v.as_str()) == Some("") {
        return Some((
            false,
            "exec.run 不能为空：写要执行的一整行 shell 命令".into(),
        ));
    }
    if at.starts_with("/exec/env") {
        let env = doc.pointer("/exec/env")?.as_object()?;
        let bad: Vec<&str> = env
            .keys()
            .map(String::as_str)
            .filter(|k| !is_env_name(k))
            .collect();
        if bad.is_empty() {
            return None;
        }
        return Some((
            true,
            format!(
                "exec.env 的变量名只能用字母、数字、下划线，且不能以数字开头：{}",
                bad.join("、")
            ),
        ));
    }
    None
}

/// 校验一套用例目录：
/// 1. 四类配置文件 JSON Schema 结构校验（内置 schema，防漂移）
/// 2. serde 严格解析（deny_unknown_fields 兜底）
/// 3. {{var}} 引用存在性（含脚本写入、跨用例传递）
/// 4. pre/post/tests 脚本语法预编译
/// 5. workflow step.run 路径与 cases 数据文件存在性
pub fn validate_paths(
    paths: &[std::path::PathBuf],
    env_name: &str,
) -> Result<Vec<ValidationIssue>> {
    validate_selected(paths, env_name, None)
}

pub(crate) fn validate_selected(
    paths: &[std::path::PathBuf],
    env_name: &str,
    workflows: Option<&std::collections::BTreeSet<String>>,
) -> Result<Vec<ValidationIssue>> {
    let mut issues = vec![];
    let host = QuickJsHost::new();

    let roots: Vec<_> = paths
        .iter()
        .map(|p| discover::find_project_root(p))
        .collect();
    let root0 = roots.iter().flatten().next().cloned();
    let mut base_vars = Vars::new();
    if let Some(root) = &root0 {
        if let Some(pf) = discover::project_file(root) {
            if schema_check(PROJECT_SCHEMA, &pf, "project", &mut issues) {
                if let Ok(p) = load_strict::<Project>(&pf) {
                    base_vars.push_str_layer(p.vars.plain());
                    if let Some(px) = &p.proxy {
                        let problem = match (px.enabled, px.url.trim()) {
                            (true, "") => Some("proxy 已启用但没写 url：写 socks5://主机:端口，或把 enabled 设为 false".to_string()),
                            (_, url) if !url.is_empty() => crate::proxy_setting::check_url(url).err().map(|e| format!("proxy.url：{e:#}")),
                            _ => None,
                        };
                        if let Some(message) = problem {
                            issues.push(ValidationIssue {
                                fixable: false,
                                file: pf.display().to_string(),
                                level: "error",
                                rule: "proxy-url",
                                message,
                            });
                        }
                    }
                    if let Some(rm) = &p.remote {
                        if let Some(message) = remote_address_problem(&rm.address) {
                            issues.push(ValidationIssue {
                                fixable: false,
                                file: pf.display().to_string(),
                                level: "error",
                                rule: "remote-address",
                                message,
                            });
                        }
                    }
                    // 通知：默认 webhook 必须是 http(s) 地址（可以带 {{变量}}）
                    if let Some(w) = p.notify.webhook.as_deref() {
                        if let Some(message) = webhook_problem(w, "notify.webhook") {
                            issues.push(ValidationIssue {
                                fixable: false,
                                file: pf.display().to_string(),
                                level: "error",
                                rule: "notify",
                                message,
                            });
                        }
                    }
                    // 写法建议：多个流程各自重复同一个开头（如登录）→ 抽成被依赖的流程
                    push_advice(
                        &pf.display().to_string(),
                        crate::teach::project_advice(&p),
                        &mut issues,
                    );
                    // workflow step.run 存在性
                    for (wf_name, wf) in p
                        .workflows
                        .iter()
                        .filter(|(name, _)| workflows.is_none_or(|keys| keys.contains(*name)))
                    {
                        if wf.steps.is_empty() && wf.needs.is_empty() {
                            issues.push(ValidationIssue {
                                fixable: false,
                                file: pf.display().to_string(),
                                level: "warn",
                                rule: "workflow-empty",
                                message: format!("流程 {wf_name} 没有步骤，运行会直接报错"),
                            });
                        }
                        // 依赖：流程要存在、不能成环、固定的环境要一致
                        if !wf.needs.is_empty() {
                            let problem = match crate::workflow::needs_closure(&p, wf_name) {
                                Err(e) => Some(("error", format!("workflows.{wf_name}.needs：{e:#}"))),
                                Ok(deps) => deps.iter().find_map(|d| {
                                    let pinned = p.workflows[d.as_str()].env.as_deref()?;
                                    (wf.env.as_deref() != Some(pinned)).then(|| {
                                        ("warn", format!("workflows.{wf_name} 依赖的流程 {d} 固定在环境 {pinned}，本流程没有固定在同一个环境：只能用 -e {pinned} 运行；依赖流程去掉 env，或本流程也固定到 {pinned}"))
                                    })
                                }),
                            };
                            if let Some((level, message)) = problem {
                                issues.push(ValidationIssue {
                                    fixable: false,
                                    file: pf.display().to_string(),
                                    level,
                                    rule: "workflow-needs",
                                    message,
                                });
                            }
                        }
                        if let Some(env) = &wf.env {
                            if !crate::config::env_path(root, env).exists() {
                                issues.push(ValidationIssue {
                                    fixable: false,
                                    file: pf.display().to_string(),
                                    level: "error",
                                    rule: "workflow-env",
                                    message: format!(
                                        "workflows.{wf_name}.env 指定的环境不存在: envs/{env}.json"
                                    ),
                                });
                            }
                        }
                        for (i, step) in wf.steps.iter().enumerate() {
                            let target = root.join(&step.run);
                            if !target.exists() {
                                issues.push(ValidationIssue {
                                    fixable: false,
                                    file: pf.display().to_string(),
                                    level: "error",
                                    rule: "workflow-path",
                                    message: format!(
                                        "workflows.{wf_name}.steps[{i}].run 不存在: {}",
                                        step.run
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
        let env_path = root.join("envs").join(format!("{env_name}.json"));
        // 项目在用 envs/ 却找不到所选环境：多半是环境名写错，静默当空环境只会换来一堆莫名的失败
        if !env_path.exists() && root.join("envs").is_dir() {
            issues.push(ValidationIssue {
                fixable: false,
                file: format!("envs/{env_name}.json"),
                level: "error",
                rule: "env-missing",
                message: format!(
                    "环境 {env_name} 不存在（新建：codebaby new env {env_name} --from <已有环境>）"
                ),
            });
        }
        // 环境文件 + 本机覆盖（envs/<env>.local.json）都校验结构，变量都算已定义
        for path in [env_path, crate::config::local_env_path(root, env_name)] {
            if path.exists() && schema_check(ENV_SCHEMA, &path, "env", &mut issues) {
                if let Ok(f) = load_strict::<EnvFile>(&path) {
                    base_vars.push_str_layer(f.vars.plain());
                }
            }
        }
    }

    // 写法建议（与 fmt --fix 同一套规则）的项目上下文：各环境 baseUrl、固定环境的流程
    let ctx = root0
        .as_deref()
        .map(crate::teach::Context::load)
        .unwrap_or_default();

    // 各目录层级 collection.json
    for p in paths {
        check_collections_under(p, &ctx, &mut issues);
    }

    // 用例
    let cases = discover::discover(paths)?;
    let mut global_written: Vec<String> = vec![];
    for dc in &cases {
        let mut writes = load_strict::<TestCase>(&dc.path)
            .map(|c| c.var_writes())
            .unwrap_or_default();
        // 集合 setup 写入的变量（造数）：同样是运行时定义
        writes.extend(dc.chain.iter().flat_map(|c| scan_var_writes(&c.setup)));
        for n in writes {
            if !global_written.contains(&n) {
                global_written.push(n);
            }
        }
    }
    for dc in &cases {
        validate_case(dc, &base_vars, &global_written, &host, &ctx, &mut issues);
    }
    Ok(issues)
}

/// 写法建议 → warn 问题（规则名即 guide 主题线索；fixable 的可由 fmt --fix 改写）
fn push_advice(file: &str, advice: Vec<crate::teach::Advice>, issues: &mut Vec<ValidationIssue>) {
    for a in advice {
        issues.push(ValidationIssue {
            file: file.to_string(),
            level: "warn",
            rule: a.rule,
            message: a.message,
            fixable: a.fixable,
        });
    }
}

fn check_collections_under(
    p: &Path,
    ctx: &crate::teach::Context,
    issues: &mut Vec<ValidationIssue>,
) {
    let dir = if p.is_dir() { p.to_path_buf() } else { return };
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name() == "collection.json")
    {
        if schema_check(COLLECTION_SCHEMA, entry.path(), "collection", issues) {
            if let Some(doc) = std::fs::read_to_string(entry.path())
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            {
                let dir = entry.path().parent().unwrap_or(Path::new("."));
                push_advice(
                    &entry.path().display().to_string(),
                    crate::teach::upgrade_collection(&doc, dir, ctx).1,
                    issues,
                );
            }
            if let Err(e) = load_strict::<Collection>(entry.path()) {
                issues.push(ValidationIssue {
                    fixable: false,
                    file: entry.path().display().to_string(),
                    level: "error",
                    rule: "serde-parse",
                    message: format!("{e:#}"),
                });
            }
        }
    }
}

fn validate_case(
    dc: &DiscoveredCase,
    base: &Vars,
    global_written: &[String],
    host: &QuickJsHost,
    ctx: &crate::teach::Context,
    issues: &mut Vec<ValidationIssue>,
) {
    let file = dc.rel.clone();
    if !schema_check(CASE_SCHEMA, &dc.path, "case", issues) {
        return;
    }
    let case = match load_strict::<TestCase>(&dc.path) {
        Ok(c) => c,
        Err(e) => {
            issues.push(ValidationIssue {
                fixable: false,
                file,
                level: "error",
                rule: "serde-parse",
                message: format!("{e:#}"),
            });
            return;
        }
    };

    // cases 数据文件存在性
    if let Some(crate::config::CasesSpec::File { file: data_file }) = &case.cases {
        let p = dc.path.parent().unwrap_or(Path::new(".")).join(data_file);
        if !p.exists() {
            issues.push(ValidationIssue {
                fixable: false,
                file: file.clone(),
                level: "error",
                rule: "cases-file",
                message: format!("数据文件不存在: {data_file}"),
            });
        }
    }

    // 已知变量：base + 集合链 + 数据驱动行 + 全部用例脚本写入（跨用例传递）
    let mut vars = base.clone();
    for c in &dc.chain {
        vars.push_str_layer(c.vars.plain());
    }
    if let Some(spec) = &case.cases {
        match spec.resolve(dc.path.parent().unwrap_or(Path::new("."))) {
            // 各行键的并集都算已定义：行变量只在本用例内可见
            Ok(rows) => rows.into_iter().for_each(|row| vars.push_layer(row)),
            // 文件不存在已由上面的 cases-file 报告；这里只报解析失败
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => issues.push(ValidationIssue {
                fixable: false,
                file: file.clone(),
                level: "error",
                rule: "cases-file",
                message: format!("数据文件解析失败: {e}"),
            }),
            Err(_) => {}
        }
    }
    // multipart 上传文件存在性（含 {{var}} 的路径运行时才知道，跳过）
    if let Some(crate::config::BodySpec::Multipart { multipart }) =
        case.request.as_ref().and_then(|r| r.body.as_ref())
    {
        for (field, v) in multipart {
            if let crate::config::MultipartValue::File { file: f, .. } = v {
                if !f.contains("{{")
                    && !dc.path.parent().unwrap_or(Path::new(".")).join(f).is_file()
                {
                    issues.push(ValidationIssue {
                        fixable: false,
                        file: file.clone(),
                        level: "error",
                        rule: "multipart-file",
                        message: format!(
                            "multipart 字段 {field} 的上传文件不存在: {f}（路径相对用例文件）"
                        ),
                    });
                }
            }
        }
    }

    let mut known = vars.env_snapshot();
    for k in global_written {
        known
            .entry(k.clone())
            .or_insert_with(|| VarVal::Str(String::new()));
    }
    let known_vars = {
        let mut v = Vars::new();
        v.push_layer(known);
        v
    };

    let mut texts = case.request_texts();
    if let Some(e) = &case.expect {
        texts.extend(crate::expect::referenced_texts(e));
    }
    let mut reported: Vec<String> = vec![];
    for t in texts {
        for u in find_undefined(&t, &known_vars) {
            if reported.contains(&u) {
                continue;
            }
            reported.push(u.clone());
            issues.push(ValidationIssue {
                fixable: false,
                file: file.clone(),
                level: "warn",
                rule: "undefined-var",
                message: format!("变量 {{{{{u}}}}} 无定义来源（env/collection/脚本写入均未发现）"),
            });
        }
    }

    check_expect(&case, &file, issues);
    check_protocol(&case, dc, &file, issues);
    if let Some(doc) = std::fs::read_to_string(&dc.path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
    {
        push_advice(&file, crate::teach::upgrade_case(&doc, ctx).1, issues);
    }

    if !case.pre.is_empty() {
        if let Err(e) = host.compile_check(&case.pre) {
            issues.push(ValidationIssue {
                fixable: false,
                file: file.clone(),
                level: "error",
                rule: "script-syntax",
                message: format!("pre: {e:#}"),
            });
        }
    }
    if !case.post.is_empty() {
        if let Err(e) = host.compile_check(&case.post) {
            issues.push(ValidationIssue {
                fixable: false,
                file: file.clone(),
                level: "error",
                rule: "script-syntax",
                message: format!("post: {e:#}"),
            });
        }
    }
    for (i, t) in case.tests.iter().enumerate() {
        if let Err(e) = host.compile_check(&format!("return ({t})")) {
            issues.push(ValidationIssue {
                fixable: false,
                file: file.clone(),
                level: "error",
                rule: "script-syntax",
                message: format!("tests[{i}]: {e:#}"),
            });
        }
    }
}

/// 协议相关：request / grpc / ws 恰好一个；gRPC 地址与方法（配置了 .proto 时离线核对方法与消息字段）；WebSocket 步骤
fn check_protocol(
    case: &TestCase,
    dc: &DiscoveredCase,
    file: &str,
    issues: &mut Vec<ValidationIssue>,
) {
    use crate::config::{Protocol, WsAction};
    let mut push = |rule: &'static str, message: String| {
        issues.push(ValidationIssue {
            file: file.to_string(),
            level: "error",
            rule,
            message,
            fixable: false,
        });
    };
    if let Some(e) = case.spec_error() {
        push("protocol", e);
        return;
    }
    let has_var = |t: &str| t.contains("{{");
    // 期望状态与协议相符（变量形态运行时才知道）
    // exec 用例没有状态码，写了由 check_expect 报
    if let Some(st) = case.expected_status().filter(|_| case.exec.is_none()) {
        if !matches!(st, crate::config::case::ExpectStatus::Var(t) if has_var(t)) {
            if let Err(e) = st.resolve_for(case.protocol(), &Vars::new()) {
                push("expect-status", format!("expect.status：{e}"));
            }
        }
    }
    match case.protocol() {
        Protocol::Http => {
            if let Some(crate::config::case::StreamSpec::Config(sc)) =
                case.request.as_ref().and_then(|r| r.stream.as_ref())
            {
                if let Some(concat) = sc.concat.as_deref() {
                    let trimmed = concat.trim();
                    if !trimmed.is_empty() && trimmed != "$" && !has_var(trimmed) {
                        if let Some(err) = crate::expect::lint_path(trimmed) {
                            push("request-stream", format!("request.stream.concat：{err}"));
                        } else if trimmed.contains('*') {
                            push(
                                "request-stream",
                                "request.stream.concat：拼接路径不能包含 [*]，请写具体下标".into(),
                            );
                        }
                    }
                }
            }
        }
        Protocol::Exec => check_exec(case, &mut push),
        Protocol::Grpc => {
            let g = case.grpc.as_ref().unwrap();
            if g.message.is_some() && g.messages.is_some() {
                push("grpc-message", "grpc.message 与 grpc.messages 只能写一个：一元 / 服务端流写 message，客户端流 / 双向流写 messages".into());
            }
            if !has_var(&g.target) {
                if let Err(e) = crate::engine::grpc::parse_target(&g.target) {
                    push("grpc-target", format!("grpc.target：{e}"));
                }
            }
            if has_var(&g.method) {
                return;
            }
            if let Err(e) = crate::engine::grpc::split_method(&g.method) {
                push("grpc-method", format!("grpc.method：{e}"));
                return;
            }
            // 配置了 .proto：不连服务就能确认方法存在、消息字段写对
            let Some(root) = discover::find_project_root(&dc.path) else {
                return;
            };
            let cfg = discover::project_file(&root)
                .and_then(|p| load_strict::<crate::config::Project>(&p).ok())
                .map(|p| p.grpc)
                .unwrap_or_default();
            match crate::engine::grpc::Source::from_config(&root, &cfg) {
                Ok(src @ crate::engine::grpc::Source::Protos { .. }) => {
                    let msgs: Vec<String> = g
                        .outgoing()
                        .iter()
                        .map(|m| m.to_string())
                        .filter(|m| !has_var(m))
                        .collect();
                    match crate::engine::grpc::check_offline(&g.method, &msgs, &src) {
                        Ok(info) => {
                            if !info.client_streaming
                                && g.messages.as_ref().is_some_and(|m| m.len() != 1)
                            {
                                push(
                                    "grpc-message",
                                    format!(
                                        "{} 是{}方法，只能发一条消息：写 message",
                                        g.method,
                                        info.kind_label()
                                    ),
                                );
                            }
                        }
                        Err(e) => push("grpc-proto", format!("{e:#}")),
                    }
                }
                Ok(_) => {}
                Err(e) => push("grpc-proto", format!("{e:#}")),
            }
        }
        Protocol::Web | Protocol::Android | Protocol::Desktop | Protocol::Vnc => {
            check_ui(case, &mut push)
        }
        Protocol::Ws => {
            let w = case.ws.as_ref().unwrap();
            if !has_var(&w.url) {
                if let Err(e) = crate::engine::ws::normalize_url(&w.url) {
                    push("ws-url", format!("ws.url：{e}"));
                }
            }
            for (i, step) in w.steps.iter().enumerate() {
                let n = i + 1;
                match step.action() {
                    None if step.actions().is_empty() => push("ws-step", format!("ws.steps 第 {n} 步没有动作：写 send / sendBinary / receive / waitFor / wait / close 其中一个")),
                    None => push("ws-step", format!("ws.steps 第 {n} 步写了多个动作（{}）：每一步只做一件事，拆成多步", step.actions().iter().map(|a| a.key()).collect::<Vec<_>>().join("、"))),
                    Some(a) => {
                        if !step.capture.is_empty() && !matches!(a, WsAction::Receive | WsAction::WaitFor) {
                            push("ws-step", format!("ws.steps 第 {n} 步：capture 只能写在 receive / waitFor 步骤上"));
                        }
                        for (path, want) in [&step.receive, &step.wait_for].into_iter().flatten().flatten() {
                            if let Some(err) = crate::expect::lint_path(path) {
                                push("expect-path", format!("ws.steps 第 {n} 步：{err}"));
                            }
                            for err in crate::expect::lint_matcher(want) {
                                push("expect-matcher", format!("ws.steps 第 {n} 步 {path}：{err}（codebaby guide ws）"));
                            }
                        }
                        for (name, from) in &step.capture {
                            match from.as_str() {
                                Some(f) if crate::expect::lint_path(f).is_none() && !f.contains('*') => {}
                                _ => push("capture-source", format!("ws.steps 第 {n} 步 capture.{name}：写消息里的路径（如 data.id），不能含 [*]")),
                            }
                        }
                    }
                }
            }
        }
    }
}

/// exec 用例：run 不能空、timeout 要看得懂、不支持 pre。env 变量名由 schema 挡（见 `exec_schema_hint`）
fn check_exec(case: &TestCase, push: &mut dyn FnMut(&'static str, String)) {
    let Some(e) = &case.exec else {
        return;
    };
    if e.run.trim().is_empty() {
        push(
            "exec-run",
            "exec.run 不能为空：写要执行的一整行 shell 命令".into(),
        );
    }
    if let Some(t) = &e.timeout {
        if let Err(why) = crate::config::ui::parse_duration_ms(t) {
            push("exec-timeout", format!("exec.timeout：{why}"));
        }
    }
    if !case.pre.trim().is_empty() {
        push(
            "exec-pre",
            "exec 用例不支持 pre 脚本：pre 是请求发出前改写请求用的，命令没有请求可改；要动态的值请用 {{变量}}（codebaby guide exec）".into(),
        );
    }
}

/// 界面用例：地址 / 包名、每一步恰好一个动作且适用于该端、定位写法、动作参数
fn check_ui(case: &TestCase, push: &mut dyn FnMut(&'static str, String)) {
    use crate::config::{CaptureSource, Locator, UiAction, UiKind};
    for (name, r) in &case.regions {
        if let Err(why) = r.check() {
            push("ui-locator", format!("regions.{name}：{why}"));
        }
    }
    let has_var = |t: &str| t.contains("{{");
    let (kind, steps, on_fail) = match (&case.web, &case.android, &case.desktop) {
        _ if case.vnc.is_some() => {
            let v = case.vnc.as_ref().unwrap();
            if v.host.trim().is_empty() {
                push(
                    "vnc-host",
                    "vnc.host 不能为空：写 codebaby.json 里 vnc.hosts 的名字，或 主机[:端口]"
                        .into(),
                );
            }
            (UiKind::Vnc, &v.steps, &v.on_fail)
        }
        (Some(w), _, _) => {
            let u = w.url.trim();
            if u.is_empty() {
                push("web-url", "web.url 不能为空：写要打开的页面地址".into());
            } else if !has_var(u)
                && !["http://", "https://", "file://", "about:", "data:"]
                    .iter()
                    .any(|p| u.to_ascii_lowercase().starts_with(p))
            {
                push(
                    "web-url",
                    format!("web.url 写完整地址（http:// 或 https:// 开头），实际 {u}"),
                );
            }
            if let Some(v) = &w.viewport {
                if v.width < 200 || v.height < 200 || v.width > 7680 || v.height > 4320 {
                    push(
                        "web-viewport",
                        format!(
                            "web.viewport {}×{} 不合理（宽高 200 ~ 7680）",
                            v.width, v.height
                        ),
                    );
                }
            }
            (UiKind::Web, &w.steps, &w.on_fail)
        }
        (_, Some(a), _) => {
            let app = a.app.trim();
            if app.is_empty() {
                push(
                    "android-app",
                    "android.app 不能为空：写应用包名，如 com.example.shop".into(),
                );
            } else if !has_var(app)
                && (!app.contains('.') || app.contains(char::is_whitespace) || app.contains('/'))
            {
                push(
                    "android-app",
                    format!("android.app 写应用包名（如 com.example.shop），实际 {app}"),
                );
            }
            if a.attach == Some(true) {
                let conflict: Vec<&str> = [
                    ("activity", a.activity.is_some()),
                    ("apk", a.apk.is_some()),
                    ("clearData", a.clear_data.is_some()),
                ]
                .into_iter()
                .filter(|(_, on)| *on)
                .map(|(k, _)| k)
                .collect();
                if !conflict.is_empty() {
                    push("android-attach", format!("android.attach 接管设备当前界面（不启动、不安装、不清数据），不能同时写 {}", conflict.join(" / ")));
                }
            }
            (UiKind::Android, &a.steps, &a.on_fail)
        }
        (_, _, Some(d)) => {
            if d.app.trim().is_empty() {
                push("desktop-app", "desktop.app 不能为空：写应用名称（如 TextEdit）或 bundle ID（如 com.apple.TextEdit）".into());
            }
            if d.window.as_deref().is_some_and(|w| w.trim().is_empty()) {
                push(
                    "desktop-window",
                    "desktop.window 不能为空：写窗口标题里的一段文字，或删掉这一项".into(),
                );
            }
            (UiKind::Desktop, &d.steps, &d.on_fail)
        }
        _ => return,
    };
    let key = kind.key();
    let side = kind.label();
    let locator_hint = match kind {
        UiKind::Web => "role+name / label / text / placeholder / testId / css",
        UiKind::Android => "id / text / desc / label / role",
        UiKind::Desktop => "role+name / label / text / id / desc",
        UiKind::Vnc => "ocr（屏幕上看到的文字）",
    };
    // 屏幕文字识别（ocr）相关的写法检查：普通步骤的定位与 capture 里的定位共用
    let lint_ocr = |l: &Locator, at: &str, push: &mut dyn FnMut(&'static str, String)| {
        let primary: Vec<&str> = [
            ("role", l.role.is_some()),
            ("label", l.label.is_some()),
            ("text", l.text.is_some()),
            ("placeholder", l.placeholder.is_some()),
            ("testId", l.test_id.is_some()),
            ("css", l.css.is_some()),
            ("id", l.id.is_some()),
            ("desc", l.desc.is_some()),
        ]
        .into_iter()
        .filter(|(_, on)| *on)
        .map(|(k, _)| k)
        .collect();
        if let Some(ocr) = &l.ocr {
            if !primary.is_empty() || l.name.is_some() {
                push("ui-locator", format!("{at}：ocr 是按屏幕上识别到的文字找，不能和 {} 同时写（按界面结构找的定位）——二选一", primary.iter().copied().chain(l.name.is_some().then_some("name")).collect::<Vec<_>>().join("、")));
            }
            if ocr.trim().is_empty() {
                push(
                    "ui-locator",
                    format!("{at}：ocr 不能为空：写屏幕上看到的文字，或 \"*\" 取区域内的全部文字"),
                );
            }
            if l.within.is_some() {
                push(
                    "ui-locator",
                    format!("{at}：ocr 是按屏幕上识别到的文字找，不能和 within 同时写（结构树上的某一行用 within，截图横排用 row）"),
                );
            }
            if l.attr.is_some() {
                push(
                    "ui-locator",
                    format!("{at}：attr 是界面结构节点的属性，ocr 找到的文字没有"),
                );
            }
            if l.value.is_some() {
                push(
                    "ui-locator",
                    format!(
                        "{at}：value 是输入框的值，ocr 找到的文字没有；要核对文字内容用 hasText"
                    ),
                );
            }
            if let Some(s) = l.state.filter(|s| {
                !matches!(
                    s,
                    crate::config::UiState::Visible | crate::config::UiState::Hidden
                )
            }) {
                push("ui-locator", format!("{at}：ocr 只能判断文字出现或消失（state: visible / hidden），不能判断「{}」", s.label()));
            }
            if l.fuzzy.is_some_and(|f| f > 5) {
                push(
                    "ui-locator",
                    format!("{at}：fuzzy 最大 5：容错太多会匹配到不相关的文字"),
                );
            }
            if l.min_confidence.is_some_and(|c| !(0.0..=1.0).contains(&c)) {
                push("ui-locator", format!("{at}：minConfidence 取 0~1"));
            }
            match l.region.as_ref() {
                Some(crate::config::RegionRef::Rect(r)) => {
                    if let Err(why) = r.check() {
                        push("ui-locator", format!("{at}：region {why}"));
                    }
                }
                Some(crate::config::RegionRef::Name(n)) if !case.regions.contains_key(n) => {
                    let known: Vec<&str> = case.regions.keys().map(String::as_str).collect();
                    let hint = if known.is_empty() {
                        "用例顶层还没有 regions".to_string()
                    } else {
                        format!("已定义：{}", known.join("、"))
                    };
                    push("ui-locator", format!("{at}：region「{n}」没有定义（{hint}）：在用例顶层写 \"regions\": {{ \"{n}\": {{ \"x\": 0, \"y\": 0, \"w\": 1, \"h\": 0.1 }} }}"));
                }
                _ => {}
            }
        } else {
            let stray: Vec<&str> = [
                ("region", l.region.is_some()),
                ("row", l.row.is_some()),
                ("fuzzy", l.fuzzy.is_some()),
                ("minConfidence", l.min_confidence.is_some()),
            ]
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(k, _)| k)
            .collect();
            if !stray.is_empty() {
                push(
                    "ui-locator",
                    format!("{at}：{} 只能和 ocr 一起写", stray.join(" / ")),
                );
            }
        }
        if l.count.is_some_and(|c| c.is_empty()) {
            push(
                "ui-locator",
                format!("{at}：count 的比较里至少写 gt / gte / lt / lte 其中一个（或直接写个数）"),
            );
        }
    };
    let lint_locator = |l: &Locator,
                        at: &str,
                        condition: bool,
                        push: &mut dyn FnMut(&'static str, String)| {
        let primary: Vec<&str> = [
            ("role", l.role.is_some()),
            ("label", l.label.is_some()),
            ("text", l.text.is_some()),
            ("placeholder", l.placeholder.is_some()),
            ("testId", l.test_id.is_some()),
            ("css", l.css.is_some()),
            ("id", l.id.is_some()),
            ("desc", l.desc.is_some()),
        ]
        .into_iter()
        .filter(|(_, on)| *on)
        .map(|(k, _)| k)
        .collect();
        // Android 的 id + text 组合是常见写法（同 id 的列表项按文字区分），其余只写一种
        let combo_ok = kind != UiKind::Web && primary.len() == 2 && primary.contains(&"id");
        if primary.len() > 1 && !combo_ok {
            push(
                "ui-locator",
                format!(
                    "{at}：定位只写一种（{}），需要更精确时用 nth / exact / hasText",
                    primary.join("、")
                ),
            );
        }
        lint_ocr(l, at, push);
        if l.name.is_some() && l.role.is_none() {
            push("ui-locator", format!("{at}：name 要和 role 一起写（{{\"role\": \"button\", \"name\": \"登录\"}}）；只按文字找写 text"));
        }
        let wrong: Vec<&str> = match kind {
            UiKind::Android => [
                ("css", l.css.is_some()),
                ("testId", l.test_id.is_some()),
                ("placeholder", l.placeholder.is_some()),
                ("url", l.url.is_some()),
                ("title", l.title.is_some()),
            ]
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(k, _)| k)
            .collect(),
            UiKind::Web => [
                ("id", l.id.is_some()),
                ("desc", l.desc.is_some()),
                ("activity", l.activity.is_some()),
            ]
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(k, _)| k)
            .collect(),
            UiKind::Desktop => [
                ("css", l.css.is_some()),
                ("testId", l.test_id.is_some()),
                ("url", l.url.is_some()),
                ("activity", l.activity.is_some()),
            ]
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(k, _)| k)
            .collect(),
            // 远程桌面没有界面结构：只能按屏幕文字找
            UiKind::Vnc => [
                ("role", l.role.is_some()),
                ("name", l.name.is_some()),
                ("label", l.label.is_some()),
                ("text", l.text.is_some()),
                ("placeholder", l.placeholder.is_some()),
                ("testId", l.test_id.is_some()),
                ("css", l.css.is_some()),
                ("id", l.id.is_some()),
                ("desc", l.desc.is_some()),
                ("url", l.url.is_some()),
                ("activity", l.activity.is_some()),
                ("within", l.within.is_some()),
                ("withinNth", l.within_nth.is_some()),
            ]
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(k, _)| k)
            .collect(),
        };
        if let Some(w) = &l.within {
            if w.trim().is_empty() {
                push(
                    "ui-locator",
                    format!("{at}：within 不能为空：写这一行里能对上的文字"),
                );
            }
        }
        if !wrong.is_empty() {
            push(
                "ui-locator",
                format!(
                    "{at}：{} 用例不能写 {}（{} 用 {locator_hint}）",
                    side,
                    wrong.join("、"),
                    side
                ),
            );
        }
        let cond: Vec<&str> = [
            ("url", l.url.is_some()),
            ("title", l.title.is_some()),
            ("activity", l.activity.is_some()),
            ("state", l.state.is_some()),
            ("count", l.count.is_some()),
            ("value", l.value.is_some()),
            ("clipboard", l.clipboard.is_some()),
        ]
        .into_iter()
        .filter(|(_, on)| *on)
        .map(|(k, _)| k)
        .collect();
        if l.clipboard.is_some() && matches!(kind, UiKind::Android | UiKind::Desktop) {
            push(
                "ui-locator",
                format!("{at}：{side} 不能读剪贴板（只有 Web 的等待 / 断言能写 clipboard）"),
            );
        }
        if let Some(crate::config::TextExpect::Ne(n)) = &l.value {
            if n.ne.is_empty() {
                push("ui-locator", format!("{at}：value 的 ne 不能是空串"));
            }
        }
        if let Some(crate::config::TextExpect::Ne(n)) = &l.clipboard {
            if n.ne.is_empty() {
                push("ui-locator", format!("{at}：clipboard 的 ne 不能是空串"));
            }
        }
        if condition {
            if !l.has_target()
                && l.url.is_none()
                && l.title.is_none()
                && l.activity.is_none()
                && l.clipboard.is_none()
            {
                push(
                    "ui-locator",
                    format!(
                        "{at}：写要等待 / 验证的元素（role+name / label / text …）或页面条件（{}）",
                        match kind {
                            UiKind::Android => "activity",
                            UiKind::Web => "url / title",
                            UiKind::Desktop => "title（窗口标题）",
                            UiKind::Vnc => "title（桌面名称）",
                        }
                    ),
                );
            }
            if !l.has_target()
                && (l.state.is_some()
                    || l.count.is_some()
                    || l.value.is_some()
                    || l.has_text.is_some())
            {
                push(
                    "ui-locator",
                    format!(
                        "{at}：state / count / value / hasText 是对元素的要求，要同时写元素定位"
                    ),
                );
            }
        } else {
            if !l.has_target() {
                push(
                    "ui-locator",
                    format!("{at}：写要操作的元素（{locator_hint}）"),
                );
            }
            if !cond.is_empty() {
                push(
                    "ui-locator",
                    format!("{at}：{} 只能写在 waitFor / expect 里", cond.join("、")),
                );
            }
        }
        if l.attr.is_some() || l.regex.is_some() {
            push(
                "ui-locator",
                format!("{at}：attr / regex 只能写在 capture 里"),
            );
        }
    };
    // repeat / if 里的子步骤展平后逐个检查（位置写成「android.steps 第 3 步 repeat 里的第 1 步」）
    fn collect<'a>(
        prefix: &str,
        steps: &'a [crate::config::UiStep],
        depth: usize,
        in_loop: bool,
        out: &mut Vec<(String, &'a crate::config::UiStep, usize, bool)>,
    ) {
        for (i, step) in steps.iter().enumerate() {
            let at = format!("{prefix}第 {} 步", i + 1);
            out.push((at.clone(), step, depth, in_loop));
            if let Some(r) = &step.repeat {
                collect(&format!("{at} repeat 里的"), &r.steps, depth + 1, true, out);
            }
            if let Some(b) = &step.if_ {
                collect(
                    &format!("{at} if.then 里的"),
                    &b.then,
                    depth + 1,
                    in_loop,
                    out,
                );
                collect(
                    &format!("{at} if.else 里的"),
                    &b.else_,
                    depth + 1,
                    in_loop,
                    out,
                );
            }
        }
    }
    let mut flat = vec![];
    collect(&format!("{key}.steps "), steps, 0, false, &mut flat);
    // 失败回调：只能写 notify（此时界面可能已经不可用），写法检查同普通步骤
    for (i, st) in on_fail.iter().enumerate() {
        if st.action() != Some(crate::config::UiAction::Notify) {
            push(
                "ui-step",
                format!(
                    "{key}.onFail 第 {} 步：失败回调里只能写 notify（通知）",
                    i + 1
                ),
            );
        }
    }
    collect(&format!("{key}.onFail "), on_fail, 0, false, &mut flat);
    for (at, step, depth, in_loop) in flat {
        let Some(a) = step.action() else {
            let list = kind
                .actions()
                .iter()
                .map(|a| a.key(kind))
                .collect::<Vec<_>>()
                .join(" / ");
            if step.actions().is_empty() {
                push("ui-step", format!("{at}没有动作：写 {list} 其中一个"));
            } else {
                push(
                    "ui-step",
                    format!(
                        "{at}写了多个动作（{}）：每一步只做一件事，拆成多步",
                        step.actions()
                            .iter()
                            .map(|a| a.key(kind))
                            .collect::<Vec<_>>()
                            .join("、")
                    ),
                );
            }
            continue;
        };
        if !a.supported(kind) {
            let ok = kind
                .actions()
                .iter()
                .map(|a| a.key(kind))
                .collect::<Vec<_>>()
                .join(" / ");
            push(
                "ui-step",
                format!(
                    "{at}：{} 不能用在 {side} 用例里（{side} 可用：{ok}）",
                    a.key(kind)
                ),
            );
            if a == UiAction::Tab {
                push("ui-step", format!("{at}：tab 只有 Web 用例能用"));
            }
            continue;
        }
        if let Some(l) = step.locator() {
            lint_locator(
                l,
                &at,
                matches!(a, UiAction::WaitFor | UiAction::Expect | UiAction::If),
                push,
            );
        }
        if let Some(Err(why)) = step.wait.as_ref().map(|w| w.check()) {
            push("ui-step", format!("{at}：{why}"));
        }
        if let Some(r) = &step.repeat {
            if r.effective_times().is_none() && r.for_ms.is_none() {
                push("ui-step", format!("{at}：repeat 要写 times（次数）、for（总时长，如 \"8h\"；一直跑写 \"forever\"）或 cycle（轮换取值）之一，避免写成不知道何时停的循环"));
            }
            if r.times == Some(0) || r.for_ms == Some(0) {
                push("ui-step", format!("{at}：repeat 的 times / for 至少是 1"));
            }
            for (name, values) in &r.cycle {
                if values.is_empty() {
                    push(
                        "ui-step",
                        format!("{at}：repeat 的 cycle「{name}」没有值：写成 [\"a\", \"b\"]"),
                    );
                }
                if !name.chars().all(|c| c.is_alphanumeric() || c == '_') || name.is_empty() {
                    push(
                        "ui-step",
                        format!("{at}：repeat 的 cycle 变量名「{name}」只能是字母、数字、下划线"),
                    );
                }
                if name == r.var_name() {
                    push("ui-step", format!("{at}：repeat 的 cycle 变量「{name}」和轮次变量重名，改一个（var 可以换名字）"));
                }
            }
            if r.steps.is_empty() {
                push("ui-step", format!("{at}：repeat 里没有步骤：写 steps"));
            }
            if depth >= crate::config::Repeat::MAX_DEPTH {
                push(
                    "ui-step",
                    format!(
                        "{at}：repeat / if 嵌套太深（最多 {} 层）",
                        crate::config::Repeat::MAX_DEPTH
                    ),
                );
            }
            if let Some(u) = &r.until {
                lint_locator(u, &format!("{at} until"), true, push);
            }
            if let Some(v) = &r.var {
                if v.is_empty()
                    || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    || v.starts_with(|c: char| c.is_ascii_digit())
                {
                    push("ui-step", format!("{at}：repeat.var「{v}」要写成变量名（字母 / 数字 / 下划线，不以数字开头），如 \"i\""));
                }
            }
        }
        if let Some(b) = &step.if_ {
            if b.then.is_empty() && b.else_.is_empty() {
                push(
                    "ui-step",
                    format!("{at}：if 没有要执行的步骤：写 then 或 else"),
                );
            }
            if depth >= crate::config::Repeat::MAX_DEPTH {
                push(
                    "ui-step",
                    format!(
                        "{at}：repeat / if 嵌套太深（最多 {} 层）",
                        crate::config::Repeat::MAX_DEPTH
                    ),
                );
            }
        }
        if step.break_.is_some() && !in_loop {
            push(
                "ui-step",
                format!("{at}：break 只能写在 repeat 里面（用来提前结束循环）"),
            );
        }
        if let Some(n) = &step.notify {
            if n.message().trim().is_empty() {
                push(
                    "ui-step",
                    format!("{at}：notify 要写通知内容，如 {{\"notify\": \"{{{{date}}}} 有号\"}}"),
                );
            }
            if let Some(message) = n
                .webhook()
                .and_then(|w| webhook_problem(w, &format!("{at}：notify.webhook")))
            {
                push("ui-step", message);
            }
        }
        if !step.capture.is_empty()
            && matches!(
                a,
                UiAction::Repeat | UiAction::If | UiAction::Notify | UiAction::Break
            )
        {
            push(
                "ui-step",
                format!(
                    "{at}：capture 不能写在 {} 上，写在循环 / 分支里面的步骤上",
                    a.key(kind)
                ),
            );
        }
        match (a, &step.value) {
            (UiAction::Fill | UiAction::Select, None) => push(
                "ui-step",
                format!(
                    "{at}：{} 要写 value（{}）",
                    a.key(kind),
                    if a == UiAction::Fill {
                        "要填的内容"
                    } else {
                        "选项文字或值"
                    }
                ),
            ),
            (UiAction::Fill | UiAction::Select, Some(_)) => {}
            (_, Some(_)) => push("ui-step", format!("{at}：value 只用于 fill / select")),
            _ => {}
        }
        if step.clear_data.is_some() && a != UiAction::Launch {
            push("ui-step", format!("{at}：clearData 只用于 launch"));
        }
        if let Some(k) = step.press.as_deref().filter(|k| !has_var(k)) {
            let ok = match kind {
                UiKind::Android => crate::engine::android::keycode(k).map(|_| ()),
                UiKind::Web => crate::engine::web::key_event(k).map(|_| ()),
                UiKind::Desktop => crate::engine::desktop::combo(k).map(|_| ()),
                UiKind::Vnc => rkvm::keysym::combo(k, rkvm::keysym::Keyboard::Mac).map(|_| ()),
            };
            if let Err(e) = ok {
                push("ui-step", format!("{at}：{e:#}"));
            }
        }
        if let Some(d) = step.swipe.as_deref() {
            if !matches!(d, "up" | "down" | "left" | "right") {
                push(
                    "ui-step",
                    format!("{at}：swipe 写 up / down / left / right（手指移动的方向）"),
                );
            }
        }
        if let Some(tab) = step.tab.as_deref() {
            if kind != UiKind::Web {
                push("ui-step", format!("{at}：tab 只有 Web 用例能用"));
            }
            if !matches!(tab, "new" | "main") {
                push("ui-step", format!("{at}：tab 只接受 new / main"));
            }
        }
        if let Some(frame) = &step.frame {
            if frame.trim().is_empty() {
                push("ui-step", format!("{at}：frame 不能是空的"));
            } else if kind != UiKind::Web {
                push("ui-step", format!("{at}：frame 只有 Web 用例能用"));
            } else if !matches!(
                a,
                UiAction::Click
                    | UiAction::Hover
                    | UiAction::Fill
                    | UiAction::Select
                    | UiAction::WaitFor
                    | UiAction::Expect
                    | UiAction::Scroll
            ) {
                push(
                    "ui-step",
                    format!(
                        "{at}：frame 不能写在 {} 上（只用于 click / hover / fill / select / waitFor / expect / scroll）",
                        a.key(kind)
                    ),
                );
            }
        }
        if let Some(sc) = &step.scroll {
            let dir = sc.direction();
            if !matches!(dir, "up" | "down" | "left" | "right") {
                push(
                    "ui-step",
                    format!("{at}：scroll 写 up / down / left / right（手指移动的方向）"),
                );
            }
            let until = sc.until();
            let more = sc.until_more();
            if until.is_some() && more.is_some() {
                push(
                    "ui-step",
                    format!("{at}：scroll 的 until 和 untilMore 不能同时写"),
                );
            }
            if let Some(l) = until {
                lint_locator(l, &format!("{at} scroll.until"), true, push);
            }
            if let Some(l) = more {
                lint_locator(l, &format!("{at} scroll.untilMore"), true, push);
                if !l.has_target() {
                    push(
                        "ui-step",
                        format!("{at}：untilMore 要写元素定位（滚到这种元素变多）"),
                    );
                }
            }
        }
        if let Some(name) = &step.screenshot {
            if name.trim().is_empty() {
                push(
                    "ui-step",
                    format!("{at}：screenshot 写这张截图的名字（如 \"下单成功\"）"),
                );
            }
        }
        for (name, src) in &step.capture {
            match src {
                CaptureSource::Builtin(b) => {
                    let ok = match kind {
                        UiKind::Android => b == "activity",
                        UiKind::Web => b == "url" || b == "title" || b == "clipboard",
                        UiKind::Desktop => b == "window" || b == "title" || b == "app",
                        UiKind::Vnc => b == "desktop" || b == "host" || b == "clipboard",
                    };
                    if !ok {
                        let detail = if b == "clipboard"
                            && matches!(kind, UiKind::Android | UiKind::Desktop)
                        {
                            match kind {
                                UiKind::Android => "不能读剪贴板（Android 写 \"activity\" 或一个元素定位；剪贴板只有 Web 和远程桌面能写 \"clipboard\"）",
                                _ => "不能读剪贴板（Mac 桌面写 \"window\" / \"app\" 或一个元素定位；剪贴板只有 Web 和远程桌面能写 \"clipboard\"）",
                            }
                        } else {
                            match kind {
                                UiKind::Android => "写 \"activity\" 或一个元素定位（{\"id\": \"order_no\"}）",
                                UiKind::Web => "写 \"url\" / \"title\" / \"clipboard\"（页面剪贴板文本）或一个元素定位（{\"testId\": \"order-no\"}）",
                                UiKind::Desktop => "写 \"window\" / \"app\" 或一个元素定位（{\"role\": \"statictext\", \"text\": \"订单号\"}）",
                                UiKind::Vnc => "写 \"desktop\"（桌面名称）/ \"host\" / \"clipboard\"（远端剪贴板文本）或一个屏幕文字定位（{\"ocr\": \"*\", \"row\": \"订单号\"}）",
                            }
                        };
                        push("capture-source", format!("{at} capture.{name}：{detail}"));
                    }
                }
                CaptureSource::Element(l) => {
                    if !l.has_target() {
                        push(
                            "capture-source",
                            format!("{at} capture.{name}：写要取值的元素定位"),
                        );
                    }
                    lint_ocr(l, &format!("{at} capture.{name}"), push);
                    if let Some(re) = &l.regex {
                        if let Err(e) = regex::Regex::new(re) {
                            push(
                                "capture-source",
                                format!("{at} capture.{name}：regex 写法有误：{e}"),
                            );
                        }
                    }
                }
            }
        }
    }
}

/// expect / capture 的写法：路径、运算符、来源；expectStatus 与 expect.status 不能同时写
fn check_expect(case: &TestCase, file: &str, issues: &mut Vec<ValidationIssue>) {
    let mut push = |rule: &'static str, message: String| {
        issues.push(ValidationIssue {
            file: file.to_string(),
            level: "error",
            rule,
            message,
            fixable: false,
        });
    };
    // 只在「恰好一种协议」时按协议检查；exec 与 request 同写由 spec_error 报，不连带报别的
    let single = case.spec_error().is_none();
    let is_exec = single && case.exec.is_some();
    let not_exec = single && case.exec.is_none();
    let not_http = single && case.request.is_none();
    if is_exec
        && (case.expect_status.is_some()
            || case
                .expect
                .as_ref()
                .is_some_and(|e| e.status.is_some() || !e.headers.is_empty()))
    {
        push(
            "expect-exec",
            "exec 用例没有状态码和响应头：用 expect.exitCode 断言退出码，用 stdout / stderr / body 断言输出（codebaby guide exec）".into(),
        );
    }
    if let Some(e) = &case.expect {
        if not_exec && (e.exit_code.is_some() || e.stdout.is_some() || e.stderr.is_some()) {
            let used: Vec<&str> = [
                ("exitCode", e.exit_code.is_some()),
                ("stdout", e.stdout.is_some()),
                ("stderr", e.stderr.is_some()),
            ]
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(k, _)| k)
            .collect();
            push(
                "expect-exec",
                format!(
                    "expect.{} 只能用在 exec 用例（本机命令）：接口响应用 status / headers / body 断言；要执行命令请写 exec（codebaby guide exec）",
                    used.join(" / ")
                ),
            );
        }
        for (name, want) in [("stdout", &e.stdout), ("stderr", &e.stderr)] {
            for err in want.iter().flat_map(crate::expect::lint_matcher) {
                push(
                    "expect-matcher",
                    format!("expect.{name}：{err}（codebaby guide exec）"),
                );
            }
        }
        if e.status.is_some() && case.expect_status.is_some() {
            push("expect-status-dup", "expectStatus（旧写法）与 expect.status 同时存在：删掉 expectStatus，只保留 expect.status（两者相同时 codebaby fmt --fix 自动删除）".into());
        }
        for (path, want) in &e.body {
            if let Some(err) = crate::expect::lint_path(path) {
                push("expect-path", format!("expect.body：{err}"));
            }
            for err in crate::expect::lint_matcher(want) {
                push(
                    "expect-matcher",
                    format!("expect.body.{path}：{err}（codebaby guide expect）"),
                );
            }
        }
        for (name, want) in &e.headers {
            for err in crate::expect::lint_matcher(want) {
                push(
                    "expect-matcher",
                    format!("expect.headers.{name}：{err}（codebaby guide expect）"),
                );
            }
        }
        if let Some(se) = &e.stream {
            if not_http {
                push(
                    "expect-stream",
                    "expect.stream 只能用在 HTTP 用例（request）中（codebaby guide expect）".into(),
                );
            }
            for (name, want) in [
                ("ttfbMs", &se.ttfb_ms),
                ("events", &se.events),
                ("stopReason", &se.stop_reason),
                ("concat", &se.concat),
            ] {
                for err in want.iter().flat_map(crate::expect::lint_matcher) {
                    push(
                        "expect-matcher",
                        format!("expect.stream.{name}：{err}（codebaby guide expect）"),
                    );
                }
            }
            for (path, want) in &se.items {
                if let Some(err) = crate::expect::lint_path(path) {
                    push("expect-path", format!("expect.stream.items：{err}"));
                }
                for err in crate::expect::lint_matcher(want) {
                    push(
                        "expect-matcher",
                        format!("expect.stream.items.{path}：{err}（codebaby guide expect）"),
                    );
                }
            }
        }
    }
    for (name, from) in &case.capture {
        match from.as_str() {
            None => push(
                "capture-source",
                format!("capture.{name} 必须是字符串：响应体路径（如 data.token）或 header:名称"),
            ),
            Some(f) if f.starts_with("stream:") => {
                let sub = f["stream:".len()..].trim();
                if not_http {
                    push(
                        "capture-source",
                        format!("capture.{name}：stream: 来源只能用在 HTTP 用例"),
                    );
                } else if sub.is_empty() {
                    push(
                        "capture-source",
                        format!("capture.{name}：stream: 后面写 concat 或事件数组路径（如 stream:[-1].id）"),
                    );
                } else if sub != "concat" {
                    if let Some(err) = crate::expect::lint_path(sub) {
                        push("capture-source", format!("capture.{name}：{err}"));
                    } else if sub.contains('*') {
                        push(
                            "capture-source",
                            format!("capture.{name}：捕获路径不能包含 [*]，请写具体下标"),
                        );
                    }
                }
            }
            Some(f) if f.starts_with("exec:") => {
                let what = &f["exec:".len()..];
                if not_exec {
                    push(
                        "capture-source",
                        format!("capture.{name}：exec:stdout 这类来源只能用在 exec 用例（本机命令）"),
                    );
                } else if is_exec && !matches!(what, "stdout" | "stderr" | "exitCode") {
                    push(
                        "capture-source",
                        format!("capture.{name}：exec: 后面写 stdout / stderr / exitCode，实际 {what:?}"),
                    );
                }
            }
            Some(f) if f.starts_with("header:") && is_exec => push(
                "capture-source",
                format!("capture.{name}：exec 用例没有响应头，不能写 {f}；取输出写 exec:stdout / exec:stderr / exec:exitCode，或 stdout 是 JSON 时写 body 路径"),
            ),
            Some(f) if f.starts_with("header:") => {
                if f["header:".len()..].trim().is_empty() {
                    push(
                        "capture-source",
                        format!("capture.{name}：header: 后面要写响应头名称"),
                    );
                }
            }
            Some(f) => {
                if let Some(err) = crate::expect::lint_path(f) {
                    push("capture-source", format!("capture.{name}：{err}"));
                } else if f.contains('*') {
                    push(
                        "capture-source",
                        format!("capture.{name}：捕获路径不能包含 [*]，请写具体下标"),
                    );
                }
            }
        }
    }
}

/// 手工扫描脚本写入的 vars：匹配 vars.NAME = 或 vars["NAME"] =（无 regex 依赖）
pub fn scan_var_writes(src: &str) -> Vec<String> {
    let mut names = vec![];
    let bytes = src.as_bytes();
    let mut i = 0;
    while let Some(pos) = src[i..].find("vars") {
        let at = i + pos;
        i = at + 4;
        // 前界检查：排除 myvars / a.vars 等误匹配
        if at > 0 {
            let prev = bytes[at - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'$' || prev == b'.' {
                continue;
            }
        }
        let mut j = at + 4;
        let name = if bytes.get(j) == Some(&b'.') {
            j += 1;
            let start = j;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            Some(src[start..j].to_string())
        } else if bytes.get(j) == Some(&b'[') && bytes.get(j + 1) == Some(&b'"') {
            j += 2;
            let start = j;
            while j < bytes.len() && bytes[j] != b'"' {
                j += 1;
            }
            Some(src[start..j].to_string())
        } else {
            None
        };
        if let Some(n) = name {
            if !n.is_empty() && !names.contains(&n) {
                names.push(n);
            }
        }
    }
    names
}

/// 项目的校验范围：collections/ + 本环境会运行的流程引用到的 collections 之外的目录（如 fixtures/）；
/// 固定在其他环境的流程不算（它们的变量属于那个环境）。CLI `validate`（不带路径）、`verify`、桌面端校验面板共用
pub fn project_scope(root: &Path, env: &str) -> Vec<std::path::PathBuf> {
    let collections = root.join("collections");
    let mut targets = vec![if collections.is_dir() {
        collections.clone()
    } else {
        root.to_path_buf()
    }];
    let project = discover::project_file(root).and_then(|pf| load_strict::<Project>(&pf).ok());
    for wf in project
        .iter()
        .flat_map(|p| p.workflows.values())
        .filter(|w| w.env.as_deref().is_none_or(|e| e == env))
    {
        for step in &wf.steps {
            let target = root.join(&step.run);
            if !target.starts_with(&collections)
                && target.exists()
                && !targets.iter().any(|t| target.starts_with(t))
            {
                targets.push(target);
            }
        }
    }
    targets
}

/// 在全项目上下文中校验单个文件：跨用例捕获的变量（如前序 post 写入的 token）不会误报未定义
pub fn validate_file(path: &Path, env_name: &str) -> Result<Vec<ValidationIssue>> {
    let Some(root) = discover::find_project_root(path) else {
        return validate_paths(&[path.to_path_buf()], env_name);
    };
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // 校验范围：collections/ + 文件所在的顶层目录（如 fixtures/collections/… 的 fixtures/），
    // 否则 collections 之外的用例永远「没有问题」
    let canon_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let mut scope = vec![root.join("collections")];
    if let Some(top) = target
        .strip_prefix(&canon_root)
        .ok()
        .and_then(|rel| rel.components().next())
    {
        let top = root.join(top.as_os_str());
        if top.is_dir() && !scope.contains(&top) {
            scope.push(top);
        }
    }
    scope.retain(|p| p.exists());
    let all = validate_paths(&scope, env_name)?;
    Ok(all
        .into_iter()
        // 问题路径相对项目根（与进程工作目录无关）
        .filter(|i| {
            std::fs::canonicalize(root.join(&i.file))
                .map(|f| f == target)
                .unwrap_or(false)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用例描述 description：字符串合法，类型错了报含字段名的错误
    #[test]
    fn description() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let check = |body: &str| -> Vec<String> {
            let case = dir.path().join("collections/demo/09-desc.json");
            std::fs::write(&case, body).unwrap();
            validate_file(&case, "dev")
                .unwrap()
                .into_iter()
                .map(|i| format!("{}: {}", i.rule, i.message))
                .collect()
        };
        let req =
            r#""request": {"method": "GET", "url": "{{baseUrl}}/x"}, "expect": {"status": 200}"#;
        let ok = check(&format!(
            r#"{{"name": "x", "description": "下单后库存减一", {req}}}"#
        ));
        assert!(ok.is_empty(), "{ok:?}");
        let bad = check(&format!(r#"{{"name": "x", "description": 1, {req}}}"#));
        assert!(
            !bad.is_empty() && bad.iter().any(|m| m.contains("description")),
            "{bad:?}"
        );
        // 非根级的 schema 错误带「（位置 …）」
        assert!(
            bad.iter().any(|m| m.ends_with("（位置 /description）")),
            "{bad:?}"
        );
    }

    /// 界面用例里 ocr 与 attach 的写法检查
    #[test]
    fn ocr_and_attach_rules() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let check = |body: &str| -> Vec<String> {
            let case = dir.path().join("collections/demo/09-ui.json");
            std::fs::write(&case, body).unwrap();
            validate_file(&case, "dev")
                .unwrap()
                .into_iter()
                .map(|i| format!("{}: {}", i.rule, i.message))
                .collect()
        };
        let case = |step: &str| {
            format!(
                r#"{{"android": {{"app": "com.tencent.mm", "attach": true, "steps": [{step}]}}}}"#
            )
        };
        // 正确的写法没有问题
        assert!(check(&case(r#"{"expect": {"ocr": "已约满", "region": {"x": 0, "y": 0.1, "w": 1, "h": 0.1}, "count": {"gte": 1}}}, {"tap": {"ocr": "预约", "row": "张三", "fuzzy": 1}}, {"expect": {"ocr": "*", "hasText": "院区"}, "capture": {"fee": {"ocr": "挂号费", "regex": "\\d+"}}}"#)).is_empty());
        // ocr 不能和结构定位混写
        let r = check(&case(r#"{"tap": {"ocr": "预约", "text": "预约"}}"#));
        assert!(
            r.iter().any(|m| m.contains("ocr 是按屏幕上识别到的文字找")),
            "{r:?}"
        );
        // 只写 region / row / fuzzy / minConfidence 而没有 ocr
        let r = check(&case(
            r#"{"expect": {"text": "预约", "region": {"x": 0, "y": 0, "w": 1, "h": 1}, "fuzzy": 1}}"#,
        ));
        assert!(
            r.iter()
                .any(|m| m.contains("region / fuzzy 只能和 ocr 一起写")),
            "{r:?}"
        );
        // 区域越界、state 不适用（schema 管不到的，靠这里检查）
        let r = check(&case(
            r#"{"expect": {"ocr": "a", "region": {"x": 0.5, "y": 0, "w": 0.8, "h": 1}, "state": "checked"}}"#,
        ));
        for want in ["region 区域超出了屏幕", "ocr 只能判断文字出现或消失"] {
            assert!(r.iter().any(|m| m.contains(want)), "{want}: {r:?}");
        }
        // 容错太大、置信度超范围：schema 先拦住
        let r = check(&case(
            r#"{"expect": {"ocr": "a", "fuzzy": 9, "minConfidence": 2}}"#,
        ));
        assert!(
            r.iter().all(|m| m.starts_with("schema")) && r.len() == 2,
            "{r:?}"
        );
        // capture 里同样检查
        let r = check(&case(
            r#"{"wait": 1, "capture": {"x": {"ocr": "a", "text": "b"}}}"#,
        ));
        assert!(
            r.iter()
                .any(|m| m.contains("capture.x") && m.contains("ocr 是按屏幕上识别到的文字找")),
            "{r:?}"
        );
        // 空的 count 比较：schema 先拦住
        let r = check(&case(r#"{"expect": {"ocr": "a", "count": {}}}"#));
        assert!(r.iter().any(|m| m.starts_with("schema")), "{r:?}");
        // attach 不能和 activity / apk / clearData 同时写
        let r = check(
            r#"{"android": {"app": "com.tencent.mm", "attach": true, "clearData": true, "activity": ".A", "steps": []}}"#,
        );
        assert!(
            r.iter()
                .any(|m| m.contains("android-attach") && m.contains("activity / clearData")),
            "{r:?}"
        );
    }

    #[test]
    fn within_locator_rules() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let check = |body: &str| -> Vec<String> {
            let case = dir.path().join("collections/demo/10-within.json");
            std::fs::write(&case, body).unwrap();
            validate_file(&case, "dev")
                .unwrap()
                .into_iter()
                .map(|i| format!("{}: {}", i.rule, i.message))
                .collect()
        };
        let ok = check(
            r#"{"web":{"url":"https://example.com/tasks","steps":[{"click":{"role":"button","name":"催收","within":"数学周练","withinNth":0}}]}}"#,
        );
        assert!(ok.is_empty(), "{ok:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com/tasks","steps":[{"click":{"role":"button","name":"催收","ocr":"催收","within":"数学周练"}}]}}"#,
        );
        assert!(
            r.iter().any(|m| m.contains("ocr") && m.contains("within")),
            "{r:?}"
        );
        let r = check(r#"{"vnc":{"host":"lab","steps":[{"click":{"within":"数学周练"}}]}}"#);
        assert!(r.iter().any(|m| m.contains("within")), "{r:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com/tasks","steps":[{"click":{"role":"button","name":"催收","within":"  "}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("within")), "{r:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com/tasks","steps":[{"click":{"within":"数学周练"}}]}}"#,
        );
        assert!(!r.is_empty(), "{r:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com/tasks","steps":[{"expect":{"text":"预约","region":{"x":0,"y":0,"w":1,"h":1}}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("只能和 ocr 一起写")), "{r:?}");
    }

    #[test]
    fn scroll_rules() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let check = |body: &str| -> Vec<String> {
            let case = dir.path().join("collections/demo/11-scroll.json");
            std::fs::write(&case, body).unwrap();
            validate_file(&case, "dev")
                .unwrap()
                .into_iter()
                .map(|i| format!("{}: {}", i.rule, i.message))
                .collect()
        };
        for body in [
            r#"{"web":{"url":"https://example.com","steps":[{"scroll":"down"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"scroll":{"direction":"down","until":{"text":"七年级数学"}}}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"scroll":{"direction":"up","untilMore":{"role":"row"}}}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"scroll":{"direction":"down","until":{"url":"/list"}}}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"scroll":{"direction":"down","until":{"text":"行","count":{"gt":3}}}}]}}"#,
        ] {
            let ok = check(body);
            assert!(ok.is_empty(), "{body} → {ok:?}");
        }
        let r = check(
            r#"{"web":{"url":"https://example.com","steps":[{"scroll":{"direction":"down","until":{"text":"a"},"untilMore":{"text":"b"}}}]}}"#,
        );
        assert!(
            r.iter()
                .any(|m| m.contains("until") && m.contains("untilMore")),
            "{r:?}"
        );
        let r = check(r#"{"web":{"url":"https://example.com","steps":[{"scroll":"sideways"}]}}"#);
        assert!(r.iter().any(|m| m.contains("手指移动的方向")), "{r:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com","steps":[{"scroll":{"direction":"nope"}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("手指移动的方向")), "{r:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com","steps":[{"scroll":{"direction":"up","untilMore":{"url":"/x"}}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("untilMore")), "{r:?}");
        let r = check(r#"{"android":{"app":"com.example.shop","steps":[{"scroll":"down"}]}}"#);
        assert!(r.iter().any(|m| m.contains("swipe")), "{r:?}");
        let r = check(r#"{"desktop":{"app":"TextEdit","steps":[{"scroll":"up"}]}}"#);
        assert!(r.iter().any(|m| m.contains("swipe")), "{r:?}");
        let r = check(r#"{"vnc":{"host":"lab","steps":[{"scroll":"up"}]}}"#);
        assert!(r.iter().any(|m| m.contains("swipe")), "{r:?}");
    }

    #[test]
    fn ne_and_clipboard_rules() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let check = |body: &str| -> Vec<String> {
            let case = dir.path().join("collections/demo/13-clip.json");
            std::fs::write(&case, body).unwrap();
            validate_file(&case, "dev")
                .unwrap()
                .into_iter()
                .map(|i| format!("{}: {}", i.rule, i.message))
                .collect()
        };
        let ok = check(
            r#"{"web":{"url":"https://example.com","steps":[{"wait":"1s","capture":{"t":"clipboard"}}]}}"#,
        );
        assert!(ok.is_empty(), "{ok:?}");
        let ok = check(
            r#"{"web":{"url":"https://example.com","steps":[{"expect":{"clipboard":"A-1"}}]}}"#,
        );
        assert!(ok.is_empty(), "{ok:?}");
        let ok = check(
            r#"{"web":{"url":"https://example.com","steps":[{"expect":{"clipboard":{"ne":"旧文案"}}}]}}"#,
        );
        assert!(ok.is_empty(), "{ok:?}");
        let ok = check(
            r#"{"web":{"url":"https://example.com","steps":[{"expect":{"text":"草稿","value":{"ne":"旧文案"}}}]}}"#,
        );
        assert!(ok.is_empty(), "{ok:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com","steps":[{"expect":{"text":"草稿","value":{"ne":""}}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("ne")), "{r:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com","steps":[{"expect":{"text":"草稿","value":{"ne":"旧","other":1}}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("ne")), "{r:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com","steps":[{"expect":{"text":"草稿","value":{}}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("ne")), "{r:?}");
        let r = check(
            r#"{"android":{"app":"com.example.shop","steps":[{"wait":"1s","capture":{"t":"clipboard"}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("剪贴板")), "{r:?}");
        let r = check(
            r#"{"android":{"app":"com.example.shop","steps":[{"expect":{"clipboard":"A-1"}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("剪贴板")), "{r:?}");
        let r = check(
            r#"{"desktop":{"app":"TextEdit","steps":[{"wait":"1s","capture":{"t":"clipboard"}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("剪贴板")), "{r:?}");
        let r = check(
            r#"{"desktop":{"app":"TextEdit","steps":[{"expect":{"role":"textfield","clipboard":"A-1"}}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("剪贴板")), "{r:?}");
        let ok =
            check(r#"{"vnc":{"host":"lab","steps":[{"wait":"1s","capture":{"t":"clipboard"}}]}}"#);
        assert!(ok.is_empty(), "{ok:?}");
    }

    #[test]
    fn tab_and_frame_rules() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let check = |body: &str| -> Vec<String> {
            let case = dir.path().join("collections/demo/12-tab.json");
            std::fs::write(&case, body).unwrap();
            validate_file(&case, "dev")
                .unwrap()
                .into_iter()
                .map(|i| format!("{}: {}", i.rule, i.message))
                .collect()
        };
        for body in [
            r#"{"web":{"url":"https://example.com","steps":[{"tab":"new"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"tab":"main"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"click":{"role":"button","name":"支付"},"frame":"收银台"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"scroll":"down","frame":"列表"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"hover":{"text":"菜单"},"frame":"nav"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"fill":{"label":"金额"},"value":"1","frame":"pay"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"select":{"label":"城市"},"value":"上海","frame":"pay"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"waitFor":{"text":"成功"},"frame":"pay"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"expect":{"text":"成功"},"frame":"pay"}]}}"#,
        ] {
            let ok = check(body);
            assert!(ok.is_empty(), "{body} → {ok:?}");
        }
        let r = check(r#"{"web":{"url":"https://example.com","steps":[{"tab":"sideways"}]}}"#);
        assert!(!r.is_empty(), "{r:?}");
        let r =
            check(r#"{"web":{"url":"https://example.com","steps":[{"tab":"new","back":true}]}}"#);
        assert!(!r.is_empty(), "{r:?}");
        let r = check(
            r#"{"web":{"url":"https://example.com","steps":[{"tab":"new","click":{"text":"a"}}]}}"#,
        );
        assert!(!r.is_empty(), "{r:?}");
        for body in [
            r#"{"web":{"url":"https://example.com","steps":[{"goto":"/x","frame":"a"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"back":true,"frame":"a"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"tab":"new","frame":"a"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"screenshot":"x","frame":"a"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"press":"Enter","frame":"a"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"wait":"1s","frame":"a"}]}}"#,
            r#"{"web":{"url":"https://example.com","steps":[{"frame":"a"}]}}"#,
        ] {
            let r = check(body);
            assert!(!r.is_empty(), "{body} → {r:?}");
        }
        let r = check(
            r#"{"web":{"url":"https://example.com","steps":[{"click":{"text":"a"},"frame":"  "}]}}"#,
        );
        assert!(!r.is_empty(), "{r:?}");
        let r = check(r#"{"android":{"app":"com.example.shop","steps":[{"tab":"new"}]}}"#);
        assert!(r.iter().any(|m| m.contains("Web")), "{r:?}");
        let r = check(
            r#"{"android":{"app":"com.example.shop","steps":[{"tap":{"text":"a"},"frame":"pay"}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("Web")), "{r:?}");
        let r = check(r#"{"desktop":{"app":"TextEdit","steps":[{"tab":"main"}]}}"#);
        assert!(r.iter().any(|m| m.contains("Web")), "{r:?}");
        let r = check(
            r#"{"desktop":{"app":"TextEdit","steps":[{"click":{"text":"a"},"frame":"pay"}]}}"#,
        );
        assert!(r.iter().any(|m| m.contains("Web")), "{r:?}");
    }

    /// 项目不在进程工作目录下时，单文件校验仍能拿到该文件的问题（Desktop 从任意目录启动）
    #[test]
    fn validate_file_independent_of_cwd() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let case = dir.path().join("collections/demo/03-bad.json");
        std::fs::write(&case, r#"{"request":{"method":"GET","url":"{{baseUrl}}/{{nope}}"},"tests":["res.status &&"]}"#).unwrap();
        let issues = validate_file(&case, "dev").unwrap();
        let rules: Vec<&str> = issues.iter().map(|i| i.rule).collect();
        assert!(rules.contains(&"undefined-var"), "{rules:?}");
        assert!(rules.contains(&"script-syntax"), "{rules:?}");
        let clean =
            validate_file(&dir.path().join("collections/demo/01-health.json"), "dev").unwrap();
        assert!(clean.is_empty(), "{clean:?}");
    }

    /// collections/ 之外的用例（如 fixtures/collections/…）同样校验，不会误报「没有问题」
    #[test]
    fn validate_file_outside_collections() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let fx = dir.path().join("fixtures/collections/a");
        std::fs::create_dir_all(&fx).unwrap();
        // 依赖同一顶层目录里前一个用例捕获的变量：不误报
        std::fs::write(fx.join("01-login.json"), r#"{"request":{"method":"GET","url":"{{baseUrl}}/login"},"capture":{"tk":"data.token"}}"#).unwrap();
        let bad = fx.join("02-bad.json");
        std::fs::write(&bad, r#"{"request":{"method":"GET","url":"{{baseUrl}}/x?t={{tk}}&n={{nope}}"},"expect":{"body":{"code":{"lenn":1}}}}"#).unwrap();
        let issues = validate_file(&bad, "dev").unwrap();
        let rules: Vec<&str> = issues.iter().map(|i| i.rule).collect();
        assert_eq!(rules, ["undefined-var", "expect-matcher"], "{issues:?}");
        assert!(issues[0].message.contains("nope") && issues[1].message.contains("是不是想写 len"));
        assert!(validate_file(&fx.join("01-login.json"), "dev")
            .unwrap()
            .is_empty());
        // 集合配置文件也在范围内
        std::fs::write(fx.join("collection.json"), r#"{"oops":1}"#).unwrap();
        assert!(!validate_file(&fx.join("collection.json"), "dev")
            .unwrap()
            .is_empty());
    }

    /// 数据驱动行定义的变量对本用例可见：不应报未定义
    #[test]
    fn data_row_vars_are_defined() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let case = dir.path().join("collections/demo/03-rows.json");
        std::fs::write(
            &case,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/tasks/{{taskId}}?page={{pageNo}}"},
               "cases":[{"label":"a","taskId":11,"pageNo":0},{"label":"b","taskId":"12","pageNo":3}]}"#,
        )
        .unwrap();
        let issues = validate_file(&case, "dev").unwrap();
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn multipart_file_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let case = dir.path().join("collections/demo/03-upload.json");
        std::fs::write(
            &case,
            r#"{"request":{"method":"POST","url":"{{baseUrl}}/up","body":{"multipart":{"a":{"file":"fixtures/a.txt"},"b":"x"}}}}"#,
        )
        .unwrap();
        let issues = validate_file(&case, "dev").unwrap();
        assert!(
            issues.iter().any(|i| i.rule == "multipart-file"),
            "{issues:?}"
        );
        std::fs::create_dir_all(dir.path().join("collections/demo/fixtures")).unwrap();
        std::fs::write(dir.path().join("collections/demo/fixtures/a.txt"), "hi").unwrap();
        let issues = validate_file(&case, "dev").unwrap();
        assert!(issues.is_empty(), "{issues:?}");
    }

    /// 只在本机覆盖里定义的变量（如真实 token）不算未定义
    #[test]
    fn local_override_vars_are_defined() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        std::fs::write(
            dir.path().join("envs/dev.local.json"),
            r#"{"vars":{"token":{"value":"x","secret":true}}}"#,
        )
        .unwrap();
        let case = dir.path().join("collections/demo/03-me.json");
        std::fs::write(&case, r#"{"request":{"method":"GET","url":"{{baseUrl}}/me","headers":{"Authorization":"Bearer {{token}}"}}}"#).unwrap();
        let issues = validate_file(&case, "dev").unwrap();
        assert!(issues.is_empty(), "{issues:?}");
    }

    /// 选了不存在的环境：明确报错，而不是当空环境继续
    #[test]
    fn missing_env_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let issues = validate_paths(&[dir.path().join("collections")], "staging").unwrap();
        let missing = issues
            .iter()
            .find(|i| i.rule == "env-missing")
            .expect("应报 env-missing");
        assert_eq!(missing.level, "error");
        assert_eq!(missing.file, "envs/staging.json");
        assert!(validate_paths(&[dir.path().join("collections")], "dev")
            .unwrap()
            .iter()
            .all(|i| i.rule != "env-missing"));
    }

    fn issue(
        file: &str,
        level: &'static str,
        rule: &'static str,
        fixable: bool,
    ) -> ValidationIssue {
        ValidationIssue {
            file: file.into(),
            level,
            rule,
            message: format!("{rule} 的说明"),
            fixable,
        }
    }

    #[test]
    fn style_advice_is_for_ai_not_humans() {
        let issues = vec![
            issue("collections/a.json", "warn", "long-js-test", false),
            issue("collections/a.json", "warn", "prefer-expect", true),
            issue("collections/b.json", "warn", "undefined-var", false),
            issue("collections/c.json", "error", "schema", false),
        ];
        // 写法建议不算警告；undefined-var 是真问题，人要看
        assert_eq!(issues.iter().filter(|i| i.is_style()).count(), 2);
        let brief = ai_brief(&issues, "dev");
        // 只交代 AI 要改的（fmt --fix 能改的、真问题都不在里面），按文件分组
        assert!(
            brief.contains("collections/a.json\n- [long-js-test]"),
            "{brief}"
        );
        assert!(
            !brief.contains("prefer-expect")
                && !brief.contains("undefined-var")
                && !brief.contains("schema"),
            "{brief}"
        );
        assert!(brief.contains("codebaby validate -e dev"), "{brief}");
        assert!(ai_brief(&issues[1..], "").is_empty());
        assert!(ai_brief(&issues[..1], "").contains("`codebaby validate`"));
        // 「复制给 AI」只有一份：有待改的 = 指令 + 速查；没有 = 速查
        let full = ai_prompt(&issues, "dev");
        assert!(
            full.starts_with("请修改") && full.contains("写法速查") && full.contains("## 5 个概念"),
            "{full}"
        );
        assert_eq!(ai_prompt(&issues[1..], "dev"), crate::guide::quickstart());
    }

    /// 校验一个用例文件，返回「rule: message」列表
    fn check_case(body: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let case = dir.path().join("collections/demo/09-exec.json");
        std::fs::write(&case, body).unwrap();
        validate_file(&case, "dev")
            .unwrap()
            .into_iter()
            .map(|i| format!("{}: {}", i.rule, i.message))
            .collect()
    }

    const EXEC_OK: &str = r#"{"exec":{"run":"echo hi","timeout":"5s","cwd":"sub","env":{"A_B":"1"}},"expect":{"exitCode":0,"stdout":"hi"},"capture":{"x":"exec:stdout"}}"#;

    /// 合法的 exec 用例零问题；每种写错各报一条错误，消息含约定的文字
    #[test]
    fn exec_rules() {
        let ok = check_case(EXEC_OK);
        assert!(ok.is_empty(), "{ok:?}");
        // 退出码数组、变量、stderr 运算符、body 路径、post 脚本都是合法写法
        for ok in [
            r#"{"exec":{"run":"x"},"expect":{"exitCode":[0,3],"stderr":{"contains":"w"},"body":{"a":1}},"post":"vars.k = res.stderr"}"#,
            r#"{"exec":{"run":"x"},"expect":{"exitCode":"{{code}}"},"cases":[{"code":"0"}]}"#,
            r#"{"exec":{"run":"x"},"capture":{"c":"exec:exitCode","e":"exec:stderr","j":"data.id"}}"#,
        ] {
            let r = check_case(ok);
            assert!(r.is_empty(), "{ok}: {r:?}");
        }

        let must = |body: &str, want: &str| {
            let r = check_case(body);
            let hits: Vec<_> = r.iter().filter(|m| m.contains(want)).collect();
            assert_eq!(hits.len(), 1, "{body}\n应恰好一条含「{want}」：{r:?}");
        };
        // run 为空 / 全空白
        must(r#"{"exec":{"run":""}}"#, "exec.run 不能为空");
        must(r#"{"exec":{"run":"   "}}"#, "exec.run 不能为空");
        must(r#"{"exec":{"run":"\n\t"}}"#, "exec.run 不能为空");
        // timeout 看不懂
        must(r#"{"exec":{"run":"x","timeout":"5 秒"}}"#, "exec.timeout");
        // env 变量名
        must(
            r#"{"exec":{"run":"x","env":{"1A":"v"}}}"#,
            "exec.env 的变量名",
        );
        must(
            r#"{"exec":{"run":"x","env":{"A-B":"v"}}}"#,
            "exec.env 的变量名",
        );
        // 多个坏名字只报一条，且都点名
        let r = check_case(r#"{"exec":{"run":"x","env":{"1A":"v","A-B":"v","OK":"v"}}}"#);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(
            r[0].contains("1A") && r[0].contains("A-B") && !r[0].contains("OK"),
            "{r:?}"
        );
        // exec 没有状态码和响应头
        let no_status = "exec 用例没有状态码和响应头";
        must(r#"{"exec":{"run":"x"},"expect":{"status":200}}"#, no_status);
        must(
            r#"{"exec":{"run":"x"},"expect":{"headers":{"a":"b"}}}"#,
            no_status,
        );
        must(r#"{"exec":{"run":"x"},"expectStatus":200}"#, no_status);
        // HTTP 用例不能写 exitCode / stdout / stderr
        let only_exec = "只能用在 exec 用例";
        let http = |expect: &str| {
            format!(
                r#"{{"request":{{"method":"GET","url":"{{{{baseUrl}}}}/x"}},"expect":{expect}}}"#
            )
        };
        must(&http(r#"{"exitCode":0}"#), only_exec);
        must(&http(r#"{"stdout":"x"}"#), only_exec);
        must(&http(r#"{"stderr":{"contains":"x"}}"#), only_exec);
        // pre
        must(
            r#"{"exec":{"run":"x"},"pre":"req.url = 1"}"#,
            "exec 用例不支持 pre 脚本",
        );
        // capture 的来源与协议要对得上
        must(
            r#"{"exec":{"run":"x"},"capture":{"h":"header:X-Id"}}"#,
            "exec 用例没有响应头",
        );
        must(
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/x"},"capture":{"o":"exec:stdout"}}"#,
            only_exec,
        );
        must(
            r#"{"exec":{"run":"x"},"capture":{"o":"exec:foo"}}"#,
            "exec: 后面写 stdout / stderr / exitCode",
        );
        // 同时写 exec 和 request：只报 spec_error 那一条，不连带报协议相关的错
        let r = check_case(
            r#"{"exec":{"run":"x"},"request":{"method":"GET","url":"{{baseUrl}}/x"},"expect":{"exitCode":0}}"#,
        );
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(
            r[0].starts_with("protocol:") && r[0].contains("exec"),
            "{r:?}"
        );
        // 未定义变量沿用现有检查（run、cwd、env 值、expect.stdout / stderr / exitCode）
        for body in [
            r#"{"exec":{"run":"echo {{nobody}}"}}"#,
            r#"{"exec":{"run":"x","cwd":"{{nobody}}"}}"#,
            r#"{"exec":{"run":"x","env":{"K":"{{nobody}}"}}}"#,
            r#"{"exec":{"run":"x"},"expect":{"stdout":"{{nobody}}"}}"#,
            r#"{"exec":{"run":"x"},"expect":{"stderr":{"contains":"{{nobody}}"}}}"#,
            r#"{"exec":{"run":"x"},"expect":{"exitCode":"{{nobody}}"}}"#,
        ] {
            must(body, "nobody");
        }
        // stdout 的运算符写错也能报出来
        let r = check_case(r#"{"exec":{"run":"x"},"expect":{"stdout":{"containz":"a"}}}"#);
        assert!(r.iter().any(|m| m.contains("expect.stdout")), "{r:?}");
    }

    /// schema：内置的 case.schema.json 接受合法 exec 用例，拒绝写错的；字段与说明都在
    #[test]
    fn exec_schema() {
        assert!(CASE_SCHEMA.contains("\"exec\"") && CASE_SCHEMA.contains("\"exitCode\""));
        assert!(CASE_SCHEMA.contains("exec:stdout"));
        let schema: serde_json::Value = serde_json::from_str(CASE_SCHEMA).unwrap();
        let compiled = jsonschema::JSONSchema::compile(&schema).unwrap();
        let ok: serde_json::Value = serde_json::from_str(EXEC_OK).unwrap();
        assert!(compiled.is_valid(&ok));
        for bad in [
            r#"{"exec":{"run":["a"]}}"#,
            r#"{"exec":{"run":"x","command":"y"}}"#,
            r#"{"exec":{"run":"x"},"expect":{"exitCode":"abc"}}"#,
        ] {
            let v: serde_json::Value = serde_json::from_str(bad).unwrap();
            assert!(!compiled.is_valid(&v), "{bad}");
        }
        // 文件校验也一样：写错的字段名走 schema 提示，不是 serde 兜底
        let r = check_case(r#"{"exec":{"run":"x","command":"y"}}"#);
        assert!(r.iter().any(|m| m.starts_with("schema:")), "{r:?}");
        let r = check_case(r#"{"exec":{"run":["a"]}}"#);
        assert!(r.iter().any(|m| m.starts_with("schema:")), "{r:?}");
    }

    #[test]
    fn video_config_rules() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let pf = dir.path().join("codebaby.json");
        let check = |video_json: &str| -> Vec<ValidationIssue> {
            std::fs::write(&pf, format!(r#"{{"version":1,"video":{video_json}}}"#)).unwrap();
            validate_file(&pf, "dev").unwrap()
        };
        for valid in [
            r#"{"mode":"always","fps":10,"maxWidth":1280}"#,
            r#"{"mode":"failed"}"#,
            r#"{"mode":"off","fps":1,"maxWidth":320}"#,
            r#"{"fps":60,"maxWidth":3840}"#,
        ] {
            let errs: Vec<_> = check(valid)
                .into_iter()
                .filter(|i| i.level == "error")
                .collect();
            assert!(errs.is_empty(), "{valid} → {errs:?}");
        }
        for bad in [
            r#"{"fps":0}"#,
            r#"{"fps":61}"#,
            r#"{"maxWidth":100}"#,
            r#"{"maxWidth":4000}"#,
            r#"{"mode":"on"}"#,
            r#"{"extra":1}"#,
        ] {
            let issues = check(bad);
            assert!(
                issues
                    .iter()
                    .any(|i| i.level == "error" && i.rule == "schema"),
                "{bad} 应报 schema 错误：{issues:?}"
            );
        }
    }

    #[test]
    fn remote_config_rules() {
        let dir = tempfile::tempdir().unwrap();
        crate::scaffold::init_project(dir.path()).unwrap();
        let pf = dir.path().join("codebaby.json");
        let check = |remote_json: &str| -> Vec<ValidationIssue> {
            std::fs::write(&pf, format!(r#"{{"version":1,"remote":{remote_json}}}"#)).unwrap();
            validate_file(&pf, "dev").unwrap()
        };

        for valid in [
            r#"{"address":"test-host"}"#,
            r#"{"address":"127.0.0.1:17420","tokenEnv":"CODEBABY_TOKEN","timeoutMs":5000}"#,
            r#"{"address":"[::1]:17420"}"#,
            r#"{"address":"http://runner.example:17420"}"#,
        ] {
            let issues = check(valid);
            let errs: Vec<_> = issues.iter().filter(|i| i.level == "error").collect();
            assert!(errs.is_empty(), "{valid} → {errs:?}");
        }

        for bad_addr in [
            r#"{"address":""}"#,
            r#"{"address":"   "}"#,
            r#"{"address":"127.0.0.1 :17420"}"#,
            r#"{"address":"test-host\n"}"#,
            r#"{"address":"user@127.0.0.1:17420"}"#,
            r#"{"address":"http://user:pass@127.0.0.1:17420"}"#,
            r#"{"address":"127.0.0.1:17420/api"}"#,
            r#"{"address":"127.0.0.1:17420?a=1"}"#,
            r#"{"address":"127.0.0.1:17420#frag"}"#,
            r#"{"address":"https://runner.example:17420"}"#,
            r#"{"address":"127.0.0.1:0"}"#,
            r#"{"address":"127.0.0.1:99999"}"#,
            r#"{"address":"127.0.0.1:"}"#,
            r#"{"address":":17420"}"#,
            r#"{"address":"[::1"}"#,
        ] {
            let issues = check(bad_addr);
            assert!(
                issues
                    .iter()
                    .any(|i| i.level == "error" && i.rule == "remote-address"),
                "{bad_addr} 应报 remote-address error: {issues:?}"
            );
        }

        for bad_schema in [
            r#"{"address":"test-host","token":"secret-plaintext"}"#,
            r#"{"address":"test-host","extra":true}"#,
            r#"{"address":"test-host","tokenEnv":"1BAD"}"#,
            r#"{"address":"test-host","tokenEnv":"BAD-NAME"}"#,
            r#"{"address":"test-host","tokenEnv":""}"#,
            r#"{"address":"test-host","timeoutMs":0}"#,
            r#"{}"#,
        ] {
            let issues = check(bad_schema);
            assert!(
                issues
                    .iter()
                    .any(|i| i.level == "error" && i.rule == "schema"),
                "{bad_schema} 应报 schema error: {issues:?}"
            );
        }
    }

    #[test]
    fn stream_schema_and_rules() {
        // 合法写法均应通过校验
        for ok in [
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/events","stream":true}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/events","stream":false}}"#,
            r#"{"request":{"method":"POST","url":"{{baseUrl}}/chat","stream":{"format":"sse","idleTimeoutMs":3000,"maxEvents":50,"until":"[DONE]","concat":"choices[0].delta.content"}},"expect":{"status":200,"stream":{"ttfbMs":{"lte":2000},"events":{"gte":1},"stopReason":"until","concat":{"contains":"hi"},"items":{"[0].event":"message","[-1].id":{"exists":true},"[*].data":{"exists":true}}}},"capture":{"answer":"stream:concat","lastId":"stream:[-1].id","firstN":"stream:[0].data.n"}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/ndjson","stream":{"format":"ndjson","concat":"$"}}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/chunk","stream":{"format":"chunk"}}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/auto","stream":{"format":"auto"}}}"#,
        ] {
            let r = check_case(ok);
            assert!(r.is_empty(), "{ok} → {r:?}");
        }

        // Schema 拒绝：idleTimeoutMs: 0、maxEvents: 0、非法 format、未知字段
        for bad_schema in [
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s","stream":{"idleTimeoutMs":0}}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s","stream":{"maxEvents":0}}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s","stream":{"format":"xml"}}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s","stream":{"extra":1}}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s"},"expect":{"stream":{"extra":1}}}"#,
        ] {
            let r = check_case(bad_schema);
            assert!(
                r.iter().any(|m| m.starts_with("schema:")),
                "{bad_schema} 应报 schema 错误：{r:?}"
            );
        }

        // 非 HTTP 用例写 expect.stream 报 expect-stream
        for bad_proto in [
            r#"{"exec":{"run":"echo hi"},"expect":{"stream":{"events":{"gte":1}}}}"#,
            r#"{"ws":{"url":"ws://127.0.0.1:9/ws","steps":[{"receive":{}}]},"expect":{"stream":{"events":1}}}"#,
        ] {
            let r = check_case(bad_proto);
            assert!(
                r.iter().any(|m| m.starts_with("expect-stream:")),
                "{bad_proto} 应报 expect-stream：{r:?}"
            );
        }

        // capture: stream:* 校验（非 HTTP、含 [*]、空路径、非法路径）
        for bad_cap in [
            r#"{"exec":{"run":"echo hi"},"capture":{"a":"stream:concat"}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s"},"capture":{"a":"stream:[*].id"}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s"},"capture":{"a":"stream:"}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s"},"capture":{"a":"stream:a..b"}}"#,
        ] {
            let r = check_case(bad_cap);
            assert!(
                r.iter().any(|m| m.starts_with("capture-source:")),
                "{bad_cap} 应报 capture-source：{r:?}"
            );
        }

        // request.stream.concat 含 [*] 或非法路径报 request-stream
        for bad_concat in [
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s","stream":{"concat":"choices[*].delta"}}}"#,
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s","stream":{"concat":"choices..delta"}}}"#,
        ] {
            let r = check_case(bad_concat);
            assert!(
                r.iter().any(|m| m.starts_with("request-stream:")),
                "{bad_concat} 应报 request-stream：{r:?}"
            );
        }

        // expect.stream 运算符与 items 路径校验
        let r = check_case(
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s"},"expect":{"stream":{"ttfbMs":{"ltee":100}}}}"#,
        );
        assert!(
            r.iter().any(|m| m.starts_with("expect-matcher:")),
            "{r:?}"
        );
        let r = check_case(
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s"},"expect":{"stream":{"items":{"[0]..data":"x"}}}}"#,
        );
        assert!(r.iter().any(|m| m.starts_with("expect-path:")), "{r:?}");
        let r = check_case(
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/s"},"expect":{"stream":{"items":{"[0].data":{"containz":"x"}}}}}"#,
        );
        assert!(
            r.iter().any(|m| m.starts_with("expect-matcher:")),
            "{r:?}"
        );

        // guide ref 包含 request.stream 与 expect.stream
        let ref_doc = crate::guide::topic("ref").expect("ref 主题");
        assert!(ref_doc.contains("| `request.stream` |"), "{ref_doc}");
        assert!(ref_doc.contains("| `expect.stream` |"), "{ref_doc}");
    }
}
