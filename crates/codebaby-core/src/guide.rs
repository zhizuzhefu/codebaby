//! 使用文档：编译进二进制，内容与所装版本严格一致，脱离本仓库也能获取。三层：
//!
//! 1. 速查卡（docs/guide/quickstart.md）：`codebaby guide` 默认输出，读完就能写出能通过校验的用例
//! 2. 场景配方 / 主题（docs/guide/<主题>.md）：`codebaby guide <主题>`，validate 的提示里带主题名
//! 3. 字段参考：`codebaby guide ref`，由内置 JSON Schema 生成（与校验用的是同一份，不会过期）
//!
//! Desktop「复制 AI 对接指南」复制速查卡；[`write_agent_entry`] 写项目内的 AGENTS.md / CLAUDE.md 入口。
use crate::scaffold::ScaffoldEntry;
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// 速查卡
pub const QUICKSTART: &str = include_str!("../../../docs/guide/quickstart.md");

/// 主题：(名称, 中文别名, 标题, 正文)
pub const TOPICS: &[(&str, &[&str], &str, &str)] = &[
    (
        "expect",
        &["断言"],
        "断言全集",
        include_str!("../../../docs/guide/expect.md"),
    ),
    (
        "capture",
        &["捕获", "串联"],
        "捕获与串联",
        include_str!("../../../docs/guide/capture.md"),
    ),
    (
        "vars",
        &["变量"],
        "变量进阶",
        include_str!("../../../docs/guide/vars.md"),
    ),
    (
        "flow",
        &["流程", "workflow"],
        "流程",
        include_str!("../../../docs/guide/flow.md"),
    ),
    (
        "auth",
        &["鉴权", "登录"],
        "配方：鉴权登录",
        include_str!("../../../docs/guide/auth.md"),
    ),
    (
        "e2e",
        &["链路"],
        "配方：多步链路",
        include_str!("../../../docs/guide/e2e.md"),
    ),
    (
        "mixed",
        &["混合", "多端", "跨端"],
        "配方：多端混合（API + Web + 手机）",
        include_str!("../../../docs/guide/mixed.md"),
    ),
    (
        "data",
        &["数据驱动", "数据"],
        "配方：数据驱动",
        include_str!("../../../docs/guide/data.md"),
    ),
    (
        "setup",
        &["造数", "清数"],
        "配方：造数清数",
        include_str!("../../../docs/guide/setup.md"),
    ),
    (
        "env",
        &["环境", "固定环境"],
        "环境与固定环境",
        include_str!("../../../docs/guide/env.md"),
    ),
    (
        "grpc",
        &["rpc"],
        "gRPC",
        include_str!("../../../docs/guide/grpc.md"),
    ),
    (
        "ws",
        &["websocket", "长连接"],
        "WebSocket",
        include_str!("../../../docs/guide/ws.md"),
    ),
    (
        "exec",
        &["命令", "本机命令", "shell", "redis"],
        "执行本机命令",
        include_str!("../../../docs/guide/exec.md"),
    ),
    (
        "web",
        &["界面", "浏览器", "页面"],
        "Web 界面验收",
        include_str!("../../../docs/guide/web.md"),
    ),
    (
        "android",
        &["安卓", "app", "手机"],
        "Android 界面验收",
        include_str!("../../../docs/guide/android.md"),
    ),
    (
        "desktop",
        &["mac", "桌面", "macos", "agent-desktop"],
        "Mac 桌面应用验收",
        include_str!("../../../docs/guide/desktop.md"),
    ),
    (
        "vnc",
        &["远程桌面", "远程", "rfb", "kvm", "rkvm", "屏幕共享"],
        "远程桌面（VNC）验收",
        include_str!("../../../docs/guide/vnc.md"),
    ),
    (
        "ocr",
        &["文字识别", "屏幕文字", "识别"],
        "屏幕文字识别（OCR）",
        include_str!("../../../docs/guide/ocr.md"),
    ),
    (
        "video",
        &["录屏"],
        "Web 录屏与过程包",
        include_str!("../../../docs/guide/video.md"),
    ),
    (
        "process",
        &["过程包"],
        "过程包规范 codebaby.process/1",
        include_str!("../../../docs/guide/process-package.md"),
    ),
    (
        "control",
        &[
            "循环",
            "监控",
            "回调",
            "条件",
            "随机等待",
            "repeat",
            "notify",
            "通知",
        ],
        "循环、条件、随机等待与通知",
        include_str!("../../../docs/guide/control.md"),
    ),
    (
        "proxy",
        &["代理", "socks", "socks5"],
        "代理",
        include_str!("../../../docs/guide/proxy.md"),
    ),
    (
        "scripts",
        &["脚本", "js"],
        "进阶 JS 脚本",
        include_str!("../../../docs/guide/scripts.md"),
    ),
    (
        "cli",
        &["协议", "调度"],
        "命令与调度协议",
        include_str!("../../../docs/guide/cli.md"),
    ),
];

fn header() -> String {
    format!(
        "<!-- codebaby {} · `codebaby guide` 输出，与已安装版本一致 -->\n\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// 默认输出：速查卡
pub fn quickstart() -> String {
    format!("{}{}", header(), QUICKSTART.trim_end())
}

/// 按名称（或中文别名）取主题；`ref` = 字段参考，`all` = 全部
pub fn topic(name: &str) -> Option<String> {
    let n = name.trim().to_lowercase();
    match n.as_str() {
        "" | "quickstart" | "速查" | "速查卡" => return Some(quickstart()),
        "ref" | "reference" | "字段" | "字段参考" => {
            return Some(format!("{}{}", header(), reference()))
        }
        "all" | "全部" => return Some(full()),
        _ => {}
    }
    TOPICS
        .iter()
        .find(|(key, alias, _, _)| *key == n || alias.iter().any(|a| a.to_lowercase() == n))
        .map(|(_, _, _, text)| format!("{}{}", header(), text.trim_end()))
}

/// 主题清单（未知主题时提示）
pub fn topic_list() -> String {
    let mut lines: Vec<String> = TOPICS
        .iter()
        .map(|(k, alias, title, _)| format!("  {k:<8} {title}（{}）", alias.join(" / ")))
        .collect();
    lines.push(format!(
        "  {:<8} 全部字段参考（由 JSON Schema 生成）",
        "ref"
    ));
    lines.push(format!("  {:<8} 速查卡 + 全部主题 + 字段参考", "all"));
    lines.join("\n")
}

/// 全部：速查卡 + 各主题 + 字段参考
pub fn full() -> String {
    let mut out = vec![quickstart()];
    out.extend(
        TOPICS
            .iter()
            .map(|(_, _, _, text)| text.trim_end().to_string()),
    );
    out.push(reference());
    out.join("\n\n---\n\n")
}

// ---------------------------------------------------------------- 字段参考（由 schema 生成）

/// 字段参考：四类配置文件的全部字段（类型 + 说明），以及 expect 的运算符
pub fn reference() -> String {
    let mut out = String::from("# 字段参考\n\n> `codebaby guide ref` · 由内置 JSON Schema 生成，与 validate 使用同一份；完整 Schema：`codebaby schema --all`\n");
    for (file, schema) in [
        (
            "用例 collections/**/NN-名称.json",
            crate::validate::CASE_SCHEMA,
        ),
        ("集合 collection.json", crate::validate::COLLECTION_SCHEMA),
        ("环境 envs/<环境>.json", crate::validate::ENV_SCHEMA),
        ("项目 codebaby.json", crate::validate::PROJECT_SCHEMA),
    ] {
        let root: Value = serde_json::from_str(schema).expect("内置 schema");
        out.push_str(&format!(
            "\n## {file}\n\n| 字段 | 类型 | 说明 |\n|------|------|------|\n"
        ));
        for (name, ty, desc) in schema_rows(&root) {
            out.push_str(&format!(
                "| `{name}` | {ty} | {} |\n",
                desc.replace('|', "\\|").replace('\n', " ")
            ));
        }
    }
    let case: Value = serde_json::from_str(crate::validate::CASE_SCHEMA).expect("内置 schema");
    if let Some(ops) = case
        .pointer("/definitions/matcher/anyOf/1/properties")
        .and_then(Value::as_object)
    {
        out.push_str("\n## expect 运算符\n\n| 运算符 | 说明 |\n|--------|------|\n");
        for (op, def) in ops {
            out.push_str(&format!(
                "| `{op}` | {} |\n",
                def.get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            ));
        }
    }
    out
}

/// schema → (字段路径, 类型, 说明)：展开 properties / $ref / 命名对象（additionalProperties）/ 数组元素
pub fn schema_rows(root: &Value) -> Vec<(String, String, String)> {
    let mut rows = vec![];
    walk(root, root, "", &mut rows, &mut vec![]);
    rows
}

fn resolve<'a>(root: &'a Value, v: &'a Value) -> &'a Value {
    match v
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix('#'))
    {
        Some(ptr) => root.pointer(ptr).unwrap_or(v),
        None => v,
    }
}

/// seen：正在展开的 $ref。步骤可以嵌套自己（repeat / if 里还是步骤），遇到已在展开的引用只列这一行、不再往里走
fn walk(
    root: &Value,
    node: &Value,
    prefix: &str,
    rows: &mut Vec<(String, String, String)>,
    seen: &mut Vec<String>,
) {
    let node = resolve(root, node);
    let Some(props) = node.get("properties").and_then(Value::as_object) else {
        return;
    };
    let ref_of = |v: &Value| v.get("$ref").and_then(Value::as_str).map(str::to_string);
    for (key, raw) in props {
        let def = resolve(root, raw);
        // 旧写法（仍然能读，fmt 会改成规范写法）不进字段参考：guide 只展示规范写法
        if raw
            .get("deprecated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let name = format!("{prefix}{key}");
        let desc = raw
            .get("description")
            .or_else(|| def.get("description"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        rows.push((name.clone(), type_of(root, def), desc));
        let mut descend = |r: Option<String>,
                           target: &Value,
                           path: String,
                           rows: &mut Vec<(String, String, String)>| {
            if let Some(r) = &r {
                if seen.contains(r) {
                    return;
                }
                seen.push(r.clone());
            }
            walk(root, target, &path, rows, seen);
            if r.is_some() {
                seen.pop();
            }
        };
        if def.get("properties").is_some() {
            descend(ref_of(raw), def, format!("{name}."), rows);
        }
        // 命名对象：workflows.<名称>.steps
        if let Some(ap_raw) = def
            .get("additionalProperties")
            .filter(|a| resolve(root, a).get("properties").is_some())
        {
            descend(
                ref_of(ap_raw),
                resolve(root, ap_raw),
                format!("{name}.<名称>."),
                rows,
            );
        }
        if let Some(items_raw) = def
            .get("items")
            .filter(|i| resolve(root, i).get("properties").is_some())
        {
            descend(
                ref_of(items_raw),
                resolve(root, items_raw),
                format!("{name}[]."),
                rows,
            );
        }
    }
}

fn type_of(root: &Value, def: &Value) -> String {
    let def = resolve(root, def);
    if let Some(e) = def.get("enum").and_then(Value::as_array) {
        return e
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" / ");
    }
    let one = |d: &Value| -> Option<String> {
        match d.get("type")? {
            Value::String(t) => Some(
                match (
                    t.as_str(),
                    d.get("items")
                        .and_then(|i| i.get("type"))
                        .and_then(Value::as_str),
                ) {
                    ("array", Some(it)) => format!("{it}[]"),
                    (t, _) => t.to_string(),
                },
            ),
            Value::Array(ts) => Some(
                ts.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" / "),
            ),
            _ => None,
        }
    };
    if let Some(t) = one(def) {
        return t;
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(alts) = def.get(key).and_then(Value::as_array) {
            let mut ts: Vec<String> = alts.iter().filter_map(|a| one(resolve(root, a))).collect();
            ts.dedup();
            if !ts.is_empty() {
                return ts.join(" / ");
            }
        }
    }
    "任意".into()
}

// ---------------------------------------------------------------- 项目内 AI 入口

/// 单源精简规则：独立测试仓写入 AGENTS.md（CLAUDE.md 用 @AGENTS.md 引用），
/// 业务 Git 仓库写入 <git_root>/.claude/rules/codebaby.md，避免与宿主仓库冲突。
pub const AGENTS_MD: &str = r#"# codebaby 测试编写与验收规范

> 首次编写或遇到不熟悉的协议/语法，先跑 `codebaby guide`（速查卡）或 `codebaby guide <主题>`。

## 三条红线
1. **先清单后 JSON**：写用例前先列出覆盖清单并确认——API 用例覆盖 4 类（**正向主流程、鉴权/越权 401/403、参数边界/非法值、状态机/幂等**）；UI 用例覆盖核心路径、异常/空态与关键元素断言。清单未确认前不生成 JSON。
2. **严禁改 `expect` 迎合报错**：`expect` 必须严格忠于 PRD 或接口契约。`codebaby send --suggest` 仅用于查看响应字段路径，禁止抄写错误返回值；测试失败若是被测系统 Bug，必须如实报告，严禁放宽断言凑通过。
3. **证据驱动交付**：不跑通闭环验收并贴出真实退出码与 `coverage`，禁止宣称完成。

## 编写硬规范
- **命名与串联**：用例放 `collections/<模块>/NN-名称.json`（文件名序即执行序）；新建优先 `codebaby new case`（已有 cURL 用 `--curl`）；取值只用 `capture`，禁止写 `post` 脚本。
- **鉴权与环境**：公共头（如 `Authorization`）放目录的 `collection.json`；测 401 时在用例里覆盖为 `{ "value": "", "disabled": true }`；URL 一律写 `{{baseUrl}}/路径`；变量用 `codebaby vars set`，密钥加 `--secret --local <环境>`，禁止明文写密钥。
- **断言与类型**：断言一律用 `expect`（仅跨字段计算才用 `tests` JS）；请求体数字变量写 `"{{id:number}}"`；小数比较用 `{"gte": x, "lte": y}`；区分 `null` 与 `{"exists": false}`。
- **流程与多端**：多流程共用登录时抽独立流程并用 `needs` 依赖，切用户用步骤 `as`；只能在单环境跑的用 `codebaby workflow env` 固定，不写环境守卫脚本；`.codebaby/` 为运行历史，不要修改。
- **按需查文档**：涉及 `expect` / `capture` / `vars` / `flow` / `auth` / `e2e` / `mixed` / `data` / `setup` / `env` / `grpc` / `ws` / `web` / `android` / `desktop` / `ocr` / `control` / `proxy` / `scripts` / `cli` / `ref` 时，先跑 `codebaby guide <主题>`；UI 定位先跑 `web` / `android` / `desktop snapshot`，禁止盲猜。

## 闭环验收命令（按序执行）
1. `codebaby fmt --fix`
2. `codebaby validate --report json`（必须 0 错）
3. `codebaby verify -e <环境> [--workflow <流程>] --plan`（核对必验范围，避免副作用重复）
4. `codebaby verify -e <环境> [--workflow <流程>] [--require-case <文件>] --report json`
   - 退出码 `0`：核对 `coverage` 无遗漏后交付
   - 退出码 `1`：读本次 JSON 的 `results[].tests[].detail` 与 `response` 区分用例错或产品 Bug，修用例后用 `codebaby run --failed` 回归，再重跑 `verify`
   - 退出码 `2`：读 `blocked`、`issues[]` 与 `coverage.unverified[]`，补齐配置或必验用例
"#;

/// Claude Code 读取 CLAUDE.md：只引用 AGENTS.md，内容只维护一份
pub const CLAUDE_MD: &str = "@AGENTS.md\n";

/// 业务 Git 仓库里的零冲突规则路径（相对 git 根或项目根）
pub const CLAUDE_RULE_REL: &str = ".claude/rules/codebaby.md";

const SUBDIR_NOTE_PREFIX: &str = "> codebaby 项目目录：`";

/// 常见的业务仓库标志文件：与 `.git` 同时出现时视为宿主业务仓，不写根目录 AGENTS.md / CLAUDE.md
const HOST_MARKERS: &[&str] = &[
    "package.json",
    "Cargo.toml",
    "go.mod",
    "pyproject.toml",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
];

/// 项目里 AI 入口（AGENTS.md 或 .claude/rules/codebaby.md）的状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentEntryStatus {
    Missing,
    /// 与已安装版本一致
    Current,
    /// 旧版 codebaby 生成、没人改过的入口（内容恰好等于历史上某个版本）：可用 `guide --init --update` 放心更新
    Outdated,
    /// 用户自己维护 / 改过的文件：不检查、不覆盖
    Custom,
}

/// 历史上 codebaby 生成过的模板（SHA-256）。内容恰好等于其中之一 = 没人改过的旧版；
/// 其余视为用户自己维护的，不提示、不覆盖。
/// 改模板时：把改动前的哈希追加到这里，并更新测试里的 `CURRENT_AGENTS_SHA256`（`agents_template_history_is_maintained` 会提醒）
const PAST_AGENTS_SHA256: &[&str] = &[
    "b3331d48d6ca199e45ea88a5ab6bdb1d69d33530d3623de3b560344ff4adb084",
    "e38915adec85ef3769d11e2940e2cb8d3c27023e69868464d0fe98edd3b1606f",
    "dd81c4d5da51c9ef2ad82a7089ec99a6a4deb23a193e8c1f1d2e57afd9cad95d",
    "a5cb96e8dfd8525f6e7b76389259b42af2c1da9c96aadf72d4c8d3bd8c267484",
    "cdc681ec353866f06eb96d037253c6ab90b6f197a831aa2acf20719bf1e5ff97",
];

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// 向上查找 `.git`（目录或 worktree 文件），返回所在仓库根
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let abs = std::fs::canonicalize(start).unwrap_or_else(|_| {
        if start.is_absolute() {
            start.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|c| c.join(start))
                .unwrap_or_else(|_| start.to_path_buf())
        }
    });
    let mut dir = if abs.is_dir() {
        abs
    } else {
        abs.parent()?.to_path_buf()
    };
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// 生成 `.claude/rules/codebaby.md` 内容；子目录模式附带一行相对路径提示
fn claude_rule_content(rel_dir: Option<&str>) -> String {
    match rel_dir.filter(|r| !r.is_empty()) {
        Some(rel) => {
            let mut lines = AGENTS_MD.lines();
            let head = lines.next().unwrap_or_default();
            let rest: Vec<&str> = lines.collect();
            format!(
                "{head}\n\n{SUBDIR_NOTE_PREFIX}{rel}/`（执行命令前先进入该目录）\n{}\n",
                rest.join("\n")
            )
        }
        None => AGENTS_MD.to_string(),
    }
}

/// 剥离动态子目录提示行，便于与 `AGENTS_MD` / `PAST_AGENTS_SHA256` 统一做版本比对
fn normalize_rule_text(text: &str) -> String {
    let mut out = Vec::new();
    let mut skip_blank = false;
    for line in text.lines() {
        if line.starts_with(SUBDIR_NOTE_PREFIX) {
            skip_blank = true;
            continue;
        }
        if skip_blank && line.is_empty() {
            skip_blank = false;
            continue;
        }
        skip_blank = false;
        out.push(line);
    }
    let mut s = out.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    s
}

fn classify_agents(text: &str, current: &str, past: &[&str]) -> AgentEntryStatus {
    if text == current {
        AgentEntryStatus::Current
    } else if past.contains(&sha256_hex(text).as_str()) {
        AgentEntryStatus::Outdated
    } else {
        AgentEntryStatus::Custom
    }
}

/// 判断是否处于宿主业务 Git 仓库中：子目录模式，或根目录已有业务标志 / 自定义 CLAUDE.md / AGENTS.md
fn is_host_git_repo(root: &Path, git_root: Option<&Path>, past: &[&str]) -> bool {
    let Some(gr) = git_root else { return false };
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_git = std::fs::canonicalize(gr).unwrap_or_else(|_| gr.to_path_buf());
    if canon_root != canon_git {
        return true;
    }
    if HOST_MARKERS.iter().any(|m| root.join(m).exists()) {
        return true;
    }
    if let Ok(t) = std::fs::read_to_string(root.join("CLAUDE.md")) {
        if t != CLAUDE_MD {
            return true;
        }
    }
    if let Ok(t) = std::fs::read_to_string(root.join("AGENTS.md")) {
        if classify_agents(&t, AGENTS_MD, past) == AgentEntryStatus::Custom {
            return true;
        }
    }
    false
}

/// 规则文件目标位置：(文件路径, codebaby 项目相对 git 根的子目录)
fn claude_rule_target(root: &Path) -> (PathBuf, Option<String>) {
    match find_git_root(root) {
        Some(gr) => {
            let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            let canon_git = std::fs::canonicalize(&gr).unwrap_or_else(|_| gr.clone());
            let rel = canon_root
                .strip_prefix(&canon_git)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .filter(|s| !s.is_empty());
            (gr.join(CLAUDE_RULE_REL), rel)
        }
        None => (root.join(CLAUDE_RULE_REL), None),
    }
}

pub fn agent_entry_status(root: &Path) -> AgentEntryStatus {
    agent_entry_status_in(root, PAST_AGENTS_SHA256)
}

fn agent_entry_status_in(root: &Path, past: &[&str]) -> AgentEntryStatus {
    let agents = std::fs::read_to_string(root.join("AGENTS.md"))
        .ok()
        .map(|t| classify_agents(&t, AGENTS_MD, past));
    let (rule_path, _) = claude_rule_target(root);
    let rule = std::fs::read_to_string(&rule_path)
        .ok()
        .map(|t| classify_agents(&normalize_rule_text(&t), AGENTS_MD, past));
    let statuses: Vec<AgentEntryStatus> = [agents, rule].into_iter().flatten().collect();
    if statuses.is_empty() {
        AgentEntryStatus::Missing
    } else if statuses.contains(&AgentEntryStatus::Current) {
        AgentEntryStatus::Current
    } else if statuses.contains(&AgentEntryStatus::Outdated) {
        AgentEntryStatus::Outdated
    } else {
        AgentEntryStatus::Custom
    }
}

/// 在项目写入 AI 入口：业务 Git 仓自动写入 `.claude/rules/codebaby.md`（零冲突），独立仓写入 `AGENTS.md` / `CLAUDE.md`
pub fn write_agent_entry(root: &Path) -> Result<Vec<ScaffoldEntry>> {
    write_agent_entry_opts(root, false, false)
}

/// update = true：旧版 codebaby 生成的入口更新为当前版本（用户自己写的不覆盖）
pub fn write_agent_entry_with(root: &Path, update: bool) -> Result<Vec<ScaffoldEntry>> {
    write_agent_entry_opts(root, update, false)
}

/// claude_rules = true：显式写入 `.claude/rules/codebaby.md`
pub fn write_agent_entry_opts(
    root: &Path,
    update: bool,
    claude_rules: bool,
) -> Result<Vec<ScaffoldEntry>> {
    write_agent_entry_in(root, update, claude_rules, PAST_AGENTS_SHA256)
}

fn write_agent_entry_in(
    root: &Path,
    update: bool,
    claude_rules: bool,
    past: &[&str],
) -> Result<Vec<ScaffoldEntry>> {
    let git_root = find_git_root(root);
    // 用户级项目（<CODEBABY_HOME>/projects 之下）永远是独立仓：即使用户目录本身在某个 Git 仓库里，
    // 也不往那个仓库的 .claude/rules 写；显式 --claude-rules 仍按要求写
    let host = !crate::scaffold::is_user_project(root)
        && is_host_git_repo(root, git_root.as_deref(), past);
    if claude_rules || host {
        let (path, rel) = claude_rule_target(root);
        let content = claude_rule_content(rel.as_deref());
        let stale = update
            && std::fs::read_to_string(&path).ok().is_some_and(|t| {
                classify_agents(&normalize_rule_text(&t), AGENTS_MD, past)
                    == AgentEntryStatus::Outdated
            });
        let created = !path.exists() || stale;
        if created {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建目录失败: {}", parent.display()))?;
            }
            crate::fsx::write(&path, &content)
                .with_context(|| format!("写入失败: {}", path.display()))?;
        }
        return Ok(vec![ScaffoldEntry { path, created }]);
    }

    let mut out = vec![];
    for (name, content) in [("AGENTS.md", AGENTS_MD), ("CLAUDE.md", CLAUDE_MD)] {
        let path = root.join(name);
        let stale = update
            && name == "AGENTS.md"
            && std::fs::read_to_string(&path).ok().is_some_and(|t| {
                classify_agents(&t, AGENTS_MD, past) == AgentEntryStatus::Outdated
            });
        let created = !path.exists() || stale;
        if created {
            crate::fsx::write(&path, content)
                .with_context(|| format!("写入失败: {}", path.display()))?;
        }
        out.push(ScaffoldEntry { path, created });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn video_and_process_topics_are_available() {
        let video = topic("video").expect("video 主题");
        assert!(video.contains("--video"), "{video}");
        assert!(video.contains("CODEBABY_FFMPEG"), "{video}");
        assert_eq!(topic("录屏"), topic("video"));
        let process = topic("process").expect("process 主题");
        assert!(process.contains("codebaby.process/1"));
        assert!(process.contains("MUST"));
        assert_eq!(topic("过程包"), topic("process"));
    }

    use super::*;

    /// 模板改了就必须把旧哈希记进历史：否则老项目里没人改过的 AGENTS.md 会被当成「自己维护的」，永远不会被提示更新
    #[test]
    fn agents_template_history_is_maintained() {
        /// 当前模板 [`AGENTS_MD`] 的 SHA-256
        const CURRENT_AGENTS_SHA256: &str =
            "4819eaacce869afdc88065aa65bba1508117b8377e4f6d7bddac436d25c0dc35";
        assert_eq!(
            sha256_hex(AGENTS_MD),
            CURRENT_AGENTS_SHA256,
            "AGENTS_MD 改了：把改动前的哈希追加到 PAST_AGENTS_SHA256，并把 CURRENT_AGENTS_SHA256 改成 {}",
            sha256_hex(AGENTS_MD)
        );
        assert!(
            !PAST_AGENTS_SHA256.contains(&CURRENT_AGENTS_SHA256),
            "当前模板不该出现在历史列表里"
        );
    }

    #[test]
    fn edited_agents_md_is_never_called_outdated_or_overwritten() {
        let past_text = "# codebaby 接口测试项目\n旧版模板\n";
        let past = [sha256_hex(past_text)];
        let past: Vec<&str> = past.iter().map(String::as_str).collect();
        assert_eq!(
            classify_agents(AGENTS_MD, AGENTS_MD, &past),
            AgentEntryStatus::Current
        );
        // 恰好是历史版本 = 没人改过：可以更新
        assert_eq!(
            classify_agents(past_text, AGENTS_MD, &past),
            AgentEntryStatus::Outdated
        );
        // 标题相同但被用户改过 / 追加过：当作自己维护的
        assert_eq!(
            classify_agents(&format!("{past_text}我们团队的约定：…\n"), AGENTS_MD, &past),
            AgentEntryStatus::Custom
        );
        assert_eq!(
            classify_agents(&format!("{AGENTS_MD}\n- 自己加的一条\n"), AGENTS_MD, &past),
            AgentEntryStatus::Custom
        );
        assert_eq!(
            classify_agents("# 我自己的说明\n", AGENTS_MD, &past),
            AgentEntryStatus::Custom
        );
    }

    #[test]
    fn quickstart_is_small_and_topics_resolve() {
        assert!(
            QUICKSTART.len() <= 6 * 1024 + 512,
            "速查卡应保持在 6.5KB 内：{} 字节",
            QUICKSTART.len()
        );
        for (key, alias, _, _) in TOPICS {
            assert!(topic(key).is_some(), "{key}");
            for a in *alias {
                assert_eq!(topic(a), topic(key), "{a}");
            }
            assert!(
                QUICKSTART.contains(&format!("`{key}`")),
                "速查卡末尾要列出主题 {key}"
            );
        }
        assert!(topic("ref").unwrap().contains("| `expect.body` |"));
        assert!(topic("nope").is_none());
        let all = full();
        assert!(
            all.contains("# codebaby 速查卡")
                && all.contains("# 字段参考")
                && all.contains("# 配方：数据驱动")
        );
    }

    /// exec 主题：说明会在本机执行、引号由用户负责；control 主题如实改写；别名归 exec
    #[test]
    fn exec_topic() {
        let t = topic("exec").expect("exec 主题");
        assert!(t.contains("会在本机执行") && t.contains("引号"), "{t}");
        // 「命令」归 exec（cli 主题的别名只剩「协议」）
        assert_eq!(topic("命令"), topic("exec"));
        assert_eq!(topic("本机命令"), topic("exec"));
        assert!(topic("协议").unwrap().contains("调度"));
        assert_ne!(topic("协议"), topic("exec"));
        assert!(quickstart().contains("exec"), "速查卡要提到 exec");
        // control.md 不再承诺「不会在你的机器上执行代码」
        let control = topic("control").unwrap();
        assert!(
            !control.contains("不运行任何命令：用例或项目里写的东西不会在你的机器上执行代码"),
            "{control}"
        );
        assert!(
            control.contains("notify 不运行命令") && control.contains("exec 用例会执行本机命令"),
            "{control}"
        );
    }

    /// 字段参考由 schema 生成：每个字段都必须有说明，否则参考表里会出现空格子
    #[test]
    fn every_schema_field_is_described() {
        for schema in [
            crate::validate::CASE_SCHEMA,
            crate::validate::COLLECTION_SCHEMA,
            crate::validate::ENV_SCHEMA,
            crate::validate::PROJECT_SCHEMA,
        ] {
            let root: Value = serde_json::from_str(schema).unwrap();
            for (name, ty, desc) in schema_rows(&root) {
                assert!(
                    !desc.trim().is_empty(),
                    "{} 的字段 {name}（{ty}）缺少 description",
                    root["title"]
                );
            }
        }
        let r = reference();
        for row in [
            "| `request.method` | GET / POST",
            "| `expect.status` |",
            "| `workflows.<名称>.steps[].run` |",
            "| `capture` | object |",
        ] {
            assert!(r.contains(row), "{row}\n{r}");
        }
    }

    /// 校验 / 改写提示里写的「guide <主题>」必须是真实主题（提示即入口）
    #[test]
    fn hints_point_to_real_topics() {
        let sources = [
            include_str!("teach.rs"),
            include_str!("validate.rs"),
            include_str!("expect.rs"),
            include_str!("../../codebaby-cli/src/main.rs"),
        ];
        let mut seen = 0;
        for src in sources {
            for part in src.split("guide ").skip(1) {
                let word: String = part
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase() || *c == '2')
                    .collect();
                if word.is_empty() || matches!(word.as_str(), "all" | "ref") {
                    continue;
                }
                assert!(
                    topic(&word).is_some(),
                    "提示里引用了不存在的主题 guide {word}"
                );
                seen += 1;
            }
        }
        assert!(seen >= 5, "{seen}");
    }

    #[test]
    fn outdated_agent_entry_is_detected_and_updated_only_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old = "# codebaby 接口测试项目\n\n旧版内容\n";
        let past = [sha256_hex(old)];
        let past: Vec<&str> = past.iter().map(String::as_str).collect();
        assert_eq!(
            agent_entry_status_in(root, &past),
            AgentEntryStatus::Missing
        );
        write_agent_entry_in(root, false, false, &past).unwrap();
        assert_eq!(
            agent_entry_status_in(root, &past),
            AgentEntryStatus::Current
        );
        std::fs::write(root.join("AGENTS.md"), old).unwrap();
        assert_eq!(
            agent_entry_status_in(root, &past),
            AgentEntryStatus::Outdated
        );
        write_agent_entry_in(root, false, false, &past).unwrap();
        assert_eq!(
            agent_entry_status_in(root, &past),
            AgentEntryStatus::Outdated,
            "不带 update 不覆盖"
        );
        let e = write_agent_entry_in(root, true, false, &past).unwrap();
        assert!(e[0].created && !e[1].created);
        assert_eq!(
            agent_entry_status_in(root, &past),
            AgentEntryStatus::Current
        );
        // 旧版基础上用户改过：不再提示，更新也不覆盖
        let edited = format!("{old}我们团队的约定：…\n");
        std::fs::write(root.join("AGENTS.md"), &edited).unwrap();
        assert_eq!(agent_entry_status_in(root, &past), AgentEntryStatus::Custom);
        write_agent_entry_in(root, true, false, &past).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("AGENTS.md")).unwrap(),
            edited,
            "用户改过的文件永不覆盖"
        );
    }

    #[test]
    fn agent_entry_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), "mine\n").unwrap();
        let entries = write_agent_entry(dir.path()).unwrap();
        assert!(entries[0].created && !entries[1].created);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap(),
            "mine\n"
        );
        assert!(std::fs::read_to_string(dir.path().join("AGENTS.md"))
            .unwrap()
            .contains("codebaby guide"));
    }

    #[test]
    fn host_git_repo_uses_claude_rule_without_touching_host_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        std::fs::create_dir(repo.join(".git")).unwrap();
        std::fs::write(repo.join("CLAUDE.md"), "# host claude\n").unwrap();
        std::fs::write(repo.join("AGENTS.md"), "# host agents\n").unwrap();

        // 子目录模式：e2e/ 下初始化，规则写到 repo/.claude/rules/codebaby.md 并注明相对路径
        let e2e = repo.join("e2e");
        std::fs::create_dir(&e2e).unwrap();
        let entries = write_agent_entry(&e2e).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].created);
        let rule_path = repo.join(CLAUDE_RULE_REL);
        assert_eq!(
            std::fs::canonicalize(&entries[0].path).unwrap(),
            std::fs::canonicalize(&rule_path).unwrap()
        );
        let rule = std::fs::read_to_string(&rule_path).unwrap();
        assert!(rule.contains("`e2e/`"), "{rule}");
        assert_eq!(agent_entry_status(&e2e), AgentEntryStatus::Current);
        assert_eq!(
            std::fs::read_to_string(repo.join("CLAUDE.md")).unwrap(),
            "# host claude\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("AGENTS.md")).unwrap(),
            "# host agents\n"
        );
        assert!(!e2e.join("AGENTS.md").exists());
        assert!(!e2e.join("CLAUDE.md").exists());

        // 根目录模式（宿主仓已有 CLAUDE.md）：同样不覆盖宿主文件
        std::fs::remove_file(&rule_path).unwrap();
        let root_entries = write_agent_entry(repo).unwrap();
        assert_eq!(
            std::fs::canonicalize(&root_entries[0].path).unwrap(),
            std::fs::canonicalize(&rule_path).unwrap()
        );
        assert!(root_entries[0].created);
        assert!(!std::fs::read_to_string(&rule_path)
            .unwrap()
            .contains(SUBDIR_NOTE_PREFIX));
        assert_eq!(
            std::fs::read_to_string(repo.join("CLAUDE.md")).unwrap(),
            "# host claude\n"
        );
    }
}
