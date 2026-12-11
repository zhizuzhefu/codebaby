//! 项目远端执行精确依赖收集器与 `--failed` 目标解析。

use super::{validate_rel_path, JobKind, REMOTE_OUTPUT_REL};
use crate::config::{
    env_path, list_envs, load_env, load_strict, local_env_path, BodySpec, CasesSpec, Collection,
    EnvFile, MultipartValue, Project, TestCase,
};
use crate::runner::discover;
use crate::vars::Vars;
use crate::{history, inspect, workflow};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

const IGNORED_NAMES: &[&str] = &[
    ".git",
    crate::history::STATE_DIR,
    "target",
    "node_modules",
    ".idea",
    ".vscode",
    ".DS_Store",
    REMOTE_OUTPUT_REL,
];

/// 依赖收集输入规格
#[derive(Debug, Clone)]
pub struct DepSpec {
    pub root: PathBuf,
    pub kind: JobKind,
    pub env: Option<String>,
    pub paths: Vec<PathBuf>,
    pub failed: bool,
    pub workflow: Option<String>,
    pub no_needs: bool,
    pub required_cases: Vec<String>,
}

/// 依赖收集结果
#[derive(Debug, Clone)]
pub struct CollectedDeps {
    pub root: PathBuf,
    pub resolved_env: String,
    pub items: Vec<(PathBuf, String)>,
    pub target_paths: Vec<String>,
    pub no_failed_cases: bool,
}

struct Collector {
    root_canon: PathBuf,
    files: BTreeMap<String, PathBuf>,
}

impl Collector {
    fn new(root_canon: PathBuf) -> Self {
        Self {
            root_canon,
            files: BTreeMap::new(),
        }
    }

    fn add_rel(&mut self, rel: &Path) -> Result<()> {
        let rel_str = path_to_slash(rel);
        if rel_str.is_empty() || has_ignored_component(&rel_str) {
            return Ok(());
        }
        validate_rel_path(&rel_str)?;
        let full = self.root_canon.join(rel);
        if std::fs::symlink_metadata(&full).is_ok() {
            let canon = std::fs::canonicalize(&full)
                .with_context(|| format!("解析依赖路径失败: `{rel_str}`"))?;
            if !canon.starts_with(&self.root_canon) {
                bail!("依赖路径 `{rel_str}` 通过符号链接超出项目根目录");
            }
            if canon.is_file() {
                self.files.entry(rel_str).or_insert(canon);
            }
        }
        Ok(())
    }

    fn add_abs(&mut self, abs: &Path) -> Result<()> {
        let Ok(rel) = abs.strip_prefix(&self.root_canon) else {
            return Ok(());
        };
        self.add_rel(rel)
    }

    fn add_ancestor_collections(&mut self, rel_target: &Path) -> Result<()> {
        let start_dir = if self.root_canon.join(rel_target).is_dir() {
            rel_target
        } else {
            rel_target.parent().unwrap_or(Path::new(""))
        };
        let mut cur = PathBuf::new();
        for comp in start_dir.components() {
            let Component::Normal(seg) = comp else {
                continue;
            };
            cur.push(seg);
            if is_ignored_os(seg) {
                break;
            }
            let col = cur.join("collection.json");
            if self.root_canon.join(&col).is_file() {
                self.add_rel(&col)?;
            }
        }
        Ok(())
    }

    fn add_dir_recursive(&mut self, rel_dir: &Path, ext_filter: Option<&str>) -> Result<()> {
        let full_dir = self.root_canon.join(rel_dir);
        if !full_dir.is_dir() {
            return Ok(());
        }
        for entry in WalkDir::new(&full_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !is_ignored_os(e.file_name()))
        {
            let entry = entry.with_context(|| format!("遍历目录 {} 失败", full_dir.display()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            if let Some(ext) = ext_filter {
                if entry.path().extension().and_then(|s| s.to_str()) != Some(ext) {
                    continue;
                }
            }
            self.add_abs(entry.path())?;
        }
        Ok(())
    }
}

fn effective_root(root: &Path) -> &Path {
    if root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        root
    }
}

/// 收集远端执行所需的全部项目依赖，排除本机状态与无关密钥，拒绝 `..` 逃逸项目根。
pub fn collect_deps(spec: &DepSpec) -> Result<CollectedDeps> {
    let root_input = effective_root(&spec.root);
    let root_canon = std::fs::canonicalize(root_input)
        .with_context(|| format!("项目根目录不存在: {}", root_input.display()))?;
    let pf = discover::project_file(&root_canon)
        .ok_or_else(|| anyhow!("缺少 codebaby.json（{}）", spec.root.display()))?;
    let project = load_strict::<Project>(&pf).context("项目配置错误")?;

    let resolved_env = resolve_env(spec, &project)?;

    // `--failed` 前置检查：本机无失败记录直接返回，不连远端也不打包
    let failed_keep = if spec.kind == JobKind::Run && spec.failed {
        let failed = history::failed_files(&root_canon, &resolved_env);
        if failed.is_empty() {
            return Ok(CollectedDeps {
                root: root_canon,
                resolved_env,
                items: Vec::new(),
                target_paths: Vec::new(),
                no_failed_cases: true,
            });
        }
        Some((
            failed.clone(),
            inspect::with_prerequisites(&root_canon, &failed),
        ))
    } else {
        None
    };

    let mut collector = Collector::new(root_canon.clone());
    collector.add_rel(Path::new(discover::PROJECT_FILE))?;

    // 同步全部普通环境配置 envs/*.json，仅同步当前活跃环境的 envs/<env>.local.json
    for env_name in list_envs(&root_canon) {
        let p = env_path(&root_canon, &env_name);
        collector.add_abs(&p)?;
    }
    let active_local = local_env_path(&root_canon, &resolved_env);
    if active_local.is_file() {
        collector.add_abs(&active_local)?;
    }

    // 静态变量展开仅依赖可解析的 env 层；若环境文件故意有语法错误供远端 verify 诊断，不提前失败
    let env_file = load_env(&root_canon, &resolved_env).ok().flatten();

    // gRPC .proto 与 importPaths
    collect_grpc_deps(&mut collector, &project)?;

    // 按执行模式解析目标列表
    let (scan_targets, target_paths) =
        resolve_targets(&root_canon, spec, &project, failed_keep.as_ref())?;

    for target in scan_targets {
        let rel_target = target.strip_prefix(&root_canon).unwrap_or(Path::new(""));
        collector.add_ancestor_collections(rel_target)?;
        if target.is_dir() {
            collect_dir_collections(&mut collector, &target)?;
        }

        let discovered = discover::discover(&[target])?;
        for dc in discovered {
            let abs_case = canonical_or_join(&dc.path);
            let Ok(rel_case) = abs_case.strip_prefix(&root_canon) else {
                continue;
            };
            let rel_case_str = path_to_slash(rel_case);
            if has_ignored_component(&rel_case_str) {
                continue;
            }
            // 用例文件自身无条件加入（即使语法/schema 有误，也要供远端 verify 诊断）
            collector.add_rel(rel_case)?;
            collector.add_ancestor_collections(rel_case)?;

            if let Ok(case) = load_strict::<TestCase>(&dc.path) {
                collect_case_deps(
                    &mut collector,
                    &project,
                    env_file.as_ref(),
                    &dc.chain,
                    rel_case,
                    &case,
                )?;
            }
        }
    }

    let items = collector
        .files
        .into_iter()
        .map(|(rel, abs)| (abs, rel))
        .collect();

    Ok(CollectedDeps {
        root: root_canon,
        resolved_env,
        items,
        target_paths,
        no_failed_cases: false,
    })
}

fn resolve_env(spec: &DepSpec, project: &Project) -> Result<String> {
    match spec.kind {
        JobKind::Workflow => {
            let wf_name = spec
                .workflow
                .as_deref()
                .ok_or_else(|| anyhow!("缺少流程名称"))?;
            let wf = lookup_workflow(project, wf_name)?;
            workflow::resolve_env(project, wf_name, wf, spec.env.as_deref())
        }
        JobKind::Verify => {
            if let Some(wf_name) = spec.workflow.as_deref() {
                let wf = lookup_workflow(project, wf_name)?;
                workflow::resolve_env(project, wf_name, wf, spec.env.as_deref())
            } else {
                Ok(spec
                    .env
                    .clone()
                    .unwrap_or_else(|| project.default_env.clone()))
            }
        }
        JobKind::Run => Ok(spec
            .env
            .clone()
            .unwrap_or_else(|| project.default_env.clone())),
    }
}

fn lookup_workflow<'a>(project: &'a Project, name: &str) -> Result<&'a crate::config::Workflow> {
    project.workflows.get(name).ok_or_else(|| {
        let defined: Vec<&str> = project.workflows.keys().map(String::as_str).collect();
        anyhow!(
            "流程 {name} 不存在。已定义: {}",
            if defined.is_empty() {
                "（无）".to_string()
            } else {
                defined.join(", ")
            }
        )
    })
}

fn collect_grpc_deps(collector: &mut Collector, project: &Project) -> Result<()> {
    for raw in project.grpc.protos.iter().chain(&project.grpc.import_paths) {
        let Some(rel) = resolve_dep_path(&collector.root_canon, Path::new(""), raw)? else {
            continue;
        };
        let full = collector.root_canon.join(&rel);
        if full.is_file() {
            collector.add_rel(&rel)?;
        } else if full.is_dir() {
            collector.add_dir_recursive(&rel, Some("proto"))?;
        }
    }
    Ok(())
}

fn collect_workflow_targets(
    root_canon: &Path,
    project: &Project,
    wf_name: &str,
    no_needs: bool,
    ignore_expand_err: bool,
    targets: &mut Vec<PathBuf>,
) -> Result<()> {
    let steps = match workflow::expand(project, wf_name, &BTreeSet::new(), no_needs) {
        Ok(steps) => steps,
        Err(_) if ignore_expand_err => return Ok(()),
        Err(e) => return Err(e),
    };
    for planned in steps {
        if let Some(rel) = resolve_dep_path(root_canon, Path::new(""), &planned.step.run)? {
            let full = root_canon.join(&rel);
            if full.exists() {
                targets.push(full);
            }
        }
    }
    Ok(())
}

fn resolve_targets(
    root_canon: &Path,
    spec: &DepSpec,
    project: &Project,
    failed_keep: Option<&(Vec<String>, Vec<String>)>,
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let mut targets = Vec::new();
    let mut target_paths = Vec::new();
    let mut seen_target_paths = BTreeSet::new();

    match spec.kind {
        JobKind::Run => {
            if let Some((failed, keep)) = failed_keep {
                let keep_set: BTreeSet<&str> = keep.iter().map(String::as_str).collect();
                if spec.paths.is_empty() {
                    for rel in keep {
                        let p = root_canon.join(rel);
                        if p.exists() && seen_target_paths.insert(rel.clone()) {
                            target_paths.push(rel.clone());
                            targets.push(p);
                        }
                    }
                    if target_paths.is_empty() {
                        bail!("最近失败的用例文件已不存在: {}", failed.join(", "));
                    }
                } else {
                    let resolved = resolve_cli_paths(root_canon, &spec.paths)?;
                    let discovered = discover::discover(&resolved)?;
                    for dc in discovered {
                        if keep_set.contains(dc.rel.as_str()) {
                            let abs = canonical_or_join(&dc.path);
                            if let Ok(rel) = abs.strip_prefix(root_canon) {
                                let rel_str = path_to_slash(rel);
                                if seen_target_paths.insert(rel_str.clone()) {
                                    target_paths.push(rel_str);
                                    targets.push(abs);
                                }
                            }
                        }
                    }
                    if target_paths.is_empty() {
                        bail!("最近失败的用例不在所选路径内：{}", failed.join(", "));
                    }
                }
            } else if spec.paths.is_empty() {
                let col_dir = root_canon.join("collections");
                if !col_dir.exists() {
                    bail!("路径不存在: collections");
                }
                target_paths.push("collections".into());
                targets.push(col_dir);
            } else {
                for p in &spec.paths {
                    let rel = resolve_cli_target(root_canon, p)?;
                    let full = root_canon.join(&rel);
                    if !full.exists() {
                        bail!("路径不存在: {}", p.display());
                    }
                    let rel_str = if rel.as_os_str().is_empty() {
                        ".".to_string()
                    } else {
                        path_to_slash(&rel)
                    };
                    if seen_target_paths.insert(rel_str.clone()) {
                        target_paths.push(rel_str);
                        targets.push(full);
                    }
                }
            }
        }
        JobKind::Workflow => {
            let wf_name = spec
                .workflow
                .as_deref()
                .ok_or_else(|| anyhow!("缺少流程名称"))?;
            collect_workflow_targets(
                root_canon,
                project,
                wf_name,
                spec.no_needs,
                false,
                &mut targets,
            )?;
        }
        JobKind::Verify => {
            if let Some(wf_name) = spec.workflow.as_deref() {
                collect_workflow_targets(root_canon, project, wf_name, false, false, &mut targets)?;
            } else {
                let col_dir = root_canon.join("collections");
                if col_dir.is_dir() {
                    targets.push(col_dir);
                }
                for wf_name in project.workflows.keys() {
                    collect_workflow_targets(
                        root_canon,
                        project,
                        wf_name,
                        false,
                        true,
                        &mut targets,
                    )?;
                }
            }
            for rc in &spec.required_cases {
                if let Some(rel) = resolve_dep_path(root_canon, Path::new(""), rc)? {
                    let full = root_canon.join(&rel);
                    if full.is_file() {
                        targets.push(full);
                    }
                }
            }
        }
    }

    Ok((targets, target_paths))
}

fn resolve_cli_paths(root_canon: &Path, paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let rel = resolve_cli_target(root_canon, p)?;
        let full = root_canon.join(&rel);
        if !full.exists() {
            bail!("路径不存在: {}", p.display());
        }
        out.push(full);
    }
    Ok(out)
}

fn resolve_cli_target(root_canon: &Path, p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        let canon = canonical_or_join(p);
        let rel = canon
            .strip_prefix(root_canon)
            .map_err(|_| anyhow!("目标路径 `{}` 超出项目根目录", p.display()))?;
        return Ok(rel.to_path_buf());
    }
    let raw = p.to_string_lossy();
    let rel = resolve_relative_components(root_canon, Path::new(""), &raw)?;
    Ok(rel)
}

fn collect_dir_collections(collector: &mut Collector, dir: &Path) -> Result<()> {
    for entry in WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !is_ignored_os(e.file_name()))
    {
        let entry = entry.with_context(|| format!("遍历目录 {} 失败", dir.display()))?;
        if entry.file_type().is_file() && entry.file_name() == "collection.json" {
            collector.add_abs(entry.path())?;
        }
    }
    Ok(())
}

fn collect_case_deps(
    collector: &mut Collector,
    project: &Project,
    env_file: Option<&EnvFile>,
    chain: &[Collection],
    rel_case: &Path,
    case: &TestCase,
) -> Result<()> {
    let vars = build_static_vars(project, env_file, chain);
    let case_dir_rel = rel_case.parent().unwrap_or(Path::new(""));

    // 1. cases.file（相对用例文件所在目录）
    if let Some(CasesSpec::File { file }) = &case.cases {
        let rendered = vars.render(file);
        if let Some(rel) = resolve_dep_path(&collector.root_canon, case_dir_rel, &rendered)? {
            collector.add_rel(&rel)?;
        }
    }

    // 2. request.body.multipart.*.file（相对用例文件所在目录）
    if let Some(BodySpec::Multipart { multipart }) =
        case.request.as_ref().and_then(|r| r.body.as_ref())
    {
        for v in multipart.values() {
            if let MultipartValue::File { file, .. } = v {
                let rendered = vars.render(file);
                if let Some(rel) = resolve_dep_path(&collector.root_canon, case_dir_rel, &rendered)?
                {
                    collector.add_rel(&rel)?;
                }
            }
        }
    }

    // 3. android.apk（相对项目根）
    if let Some(apk) = case.android.as_ref().and_then(|a| a.apk.as_ref()) {
        let rendered = vars.render(apk);
        if let Some(rel) = resolve_dep_path(&collector.root_canon, Path::new(""), &rendered)? {
            collector.add_rel(&rel)?;
        }
    }

    // 4. exec.cwd（相对项目根的非 `.` 子目录）
    if let Some(cwd) = case.exec.as_ref().and_then(|e| e.cwd.as_ref()) {
        let rendered = vars.render(cwd);
        if let Some(rel) = resolve_dep_path(&collector.root_canon, Path::new(""), &rendered)? {
            if !rel.as_os_str().is_empty() {
                collector.add_dir_recursive(&rel, None)?;
            }
        }
    }

    Ok(())
}

fn build_static_vars(project: &Project, env_file: Option<&EnvFile>, chain: &[Collection]) -> Vars {
    let mut vars = Vars::new();
    vars.push_str_layer(project.vars.plain());
    if let Some(ef) = env_file {
        vars.push_str_layer(ef.vars.plain());
    }
    for col in chain {
        vars.push_str_layer(col.vars.plain());
    }
    vars
}

/// 解析依赖路径：
/// - 空串、含未定义 `{{var}}` 占位符、或绝对路径 → 返回 `Ok(None)`（不尝试本地打包）
/// - 相对路径含 `..` 逃逸项目根（或经符号链接逃逸）→ 返回 `Err`
fn resolve_dep_path(root_canon: &Path, base_rel: &Path, raw: &str) -> Result<Option<PathBuf>> {
    if raw.is_empty() || raw.contains("{{") {
        return Ok(None);
    }
    let normalized = raw.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if Path::new(&normalized).is_absolute()
        || normalized.starts_with('/')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return Ok(None);
    }
    let rel = resolve_relative_components(root_canon, base_rel, &normalized)?;
    Ok(Some(rel))
}

fn resolve_relative_components(root_canon: &Path, base_rel: &Path, raw: &str) -> Result<PathBuf> {
    let mut parts: Vec<String> = base_rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();

    for comp in Path::new(&raw.replace('\\', "/")).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => {
                if parts.pop().is_none() {
                    bail!("依赖路径 `{raw}` 超出项目根目录");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("依赖路径 `{raw}` 不能为绝对路径");
            }
        }
    }

    let mut rel = PathBuf::new();
    for p in parts {
        rel.push(p);
    }
    let full = root_canon.join(&rel);
    if std::fs::symlink_metadata(&full).is_ok() {
        let canon =
            std::fs::canonicalize(&full).with_context(|| format!("解析依赖路径失败: `{raw}`"))?;
        if !canon.starts_with(root_canon) {
            bail!("依赖路径 `{raw}` 通过符号链接超出项目根目录");
        }
    }
    Ok(rel)
}

fn canonical_or_join(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn path_to_slash(p: &Path) -> String {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn is_ignored_os(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|s| IGNORED_NAMES.contains(&s))
}

fn has_ignored_component(rel: &str) -> bool {
    rel.split('/').any(|seg| IGNORED_NAMES.contains(&seg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history;
    use crate::report::{CaseReport, RunMeta, RunReport};
    use std::collections::BTreeSet;
    use std::path::Path;

    fn write_file(path: &Path, content: &str) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn rel_set(deps: &CollectedDeps) -> BTreeSet<String> {
        deps.items.iter().map(|(_, rel)| rel.clone()).collect()
    }

    #[test]
    fn collects_exact_dependencies_and_excludes_local_state() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        write_file(
            &root.join("codebaby.json"),
            r#"{
                "version": 1,
                "defaultEnv": "dev",
                "vars": {"dataDir": "../data"},
                "grpc": {
                    "protos": ["protos/order.proto"],
                    "importPaths": ["protos/common"]
                },
                "workflows": {
                    "auth": {
                        "steps": [{"run": "fixtures/login.json"}]
                    },
                    "checkout": {
                        "needs": ["auth"],
                        "steps": [{"run": "collections/sub/order.json"}]
                    }
                }
            }"#,
        );
        write_file(
            &root.join("envs/dev.json"),
            r#"{"vars":{"baseUrl":"http://127.0.0.1:8080"}}"#,
        );
        write_file(
            &root.join("envs/test.json"),
            r#"{"vars":{"baseUrl":"http://127.0.0.1:8081","cwdDir":"scripts"}}"#,
        );
        write_file(
            &root.join("envs/test.local.json"),
            r#"{"vars":{"localToken":"t-secret"}}"#,
        );
        write_file(
            &root.join("envs/other.local.json"),
            r#"{"vars":{"otherSecret":"should-not-upload"}}"#,
        );
        write_file(
            &root.join("collections/collection.json"),
            r#"{"name":"root"}"#,
        );
        write_file(
            &root.join("collections/sub/collection.json"),
            r#"{"name":"sub","vars":{"apkRel":"apks/app.apk"}}"#,
        );
        write_file(
            &root.join("collections/data/users.csv"),
            "id,name\n1,alice\n",
        );
        write_file(&root.join("collections/sub/upload.png"), "PNGDATA");
        write_file(
            &root.join("collections/sub/order.json"),
            r#"{
                "name": "order",
                "request": {
                    "method": "POST",
                    "url": "{{baseUrl}}/upload",
                    "body": {
                        "multipart": {
                            "file": {"file": "upload.png"}
                        }
                    }
                },
                "cases": {"file": "{{dataDir}}/users.csv"}
            }"#,
        );
        write_file(
            &root.join("collections/sub/exec_case.json"),
            r#"{
                "name": "exec",
                "exec": {"run": "sh helper.sh", "cwd": "{{cwdDir}}"}
            }"#,
        );
        write_file(
            &root.join("collections/sub/exec_root_cwd.json"),
            r#"{
                "name": "exec-dot",
                "exec": {"run": "echo ok", "cwd": "."}
            }"#,
        );
        write_file(&root.join("unrelated_root_file.txt"), "should not bundle");
        write_file(&root.join("scripts/helper.sh"), "#!/bin/sh\necho hi\n");
        write_file(
            &root.join("collections/sub/android_rel.json"),
            r#"{"android":{"app":"com.example.app","apk":"{{apkRel}}"}}"#,
        );
        write_file(
            &root.join("collections/sub/android_abs.json"),
            r#"{"android":{"app":"com.example.app","apk":"/opt/remote/app.apk"}}"#,
        );
        write_file(&root.join("apks/app.apk"), "APK");
        write_file(&root.join("protos/order.proto"), "syntax = \"proto3\";");
        write_file(
            &root.join("protos/common/types.proto"),
            "syntax = \"proto3\";",
        );
        write_file(
            &root.join("fixtures/login.json"),
            r#"{"request":{"method":"GET","url":"{{baseUrl}}/login"}}"#,
        );
        // 语法损坏用例仍应打包供远端 verify 报错
        write_file(&root.join("collections/sub/broken.json"), "{ invalid json");

        // 不应上传的目录/文件
        write_file(&root.join(".codebaby/runs/old.json"), "{}");
        write_file(&root.join(".git/HEAD"), "ref: refs/heads/main");
        write_file(&root.join("target/debug/bin"), "x");
        write_file(&root.join("node_modules/pkg/index.js"), "x");
        write_file(&root.join(".idea/workspace.xml"), "x");
        write_file(&root.join(".vscode/settings.json"), "x");
        write_file(&root.join(".DS_Store"), "x");
        write_file(&root.join(".codebaby-remote-out/leak.json"), "{}");
        write_file(&root.join("scripts/.DS_Store"), "x");
        write_file(&root.join("scripts/node_modules/x.js"), "x");

        let deps = collect_deps(&DepSpec {
            root: root.to_path_buf(),
            kind: JobKind::Verify,
            env: Some("test".into()),
            paths: vec![],
            failed: false,
            workflow: None,
            no_needs: false,
            required_cases: vec![],
        })
        .unwrap();

        assert_eq!(deps.resolved_env, "test");
        let files = rel_set(&deps);
        for expected in [
            "codebaby.json",
            "envs/dev.json",
            "envs/test.json",
            "envs/test.local.json",
            "collections/collection.json",
            "collections/sub/collection.json",
            "collections/data/users.csv",
            "collections/sub/upload.png",
            "collections/sub/order.json",
            "collections/sub/exec_case.json",
            "collections/sub/exec_root_cwd.json",
            "collections/sub/android_rel.json",
            "collections/sub/android_abs.json",
            "collections/sub/broken.json",
            "scripts/helper.sh",
            "apks/app.apk",
            "protos/order.proto",
            "protos/common/types.proto",
            "fixtures/login.json",
        ] {
            assert!(files.contains(expected), "missing {expected} in {files:?}");
        }
        for forbidden in [
            "envs/other.local.json",
            ".codebaby/runs/old.json",
            ".git/HEAD",
            "target/debug/bin",
            "node_modules/pkg/index.js",
            ".idea/workspace.xml",
            ".vscode/settings.json",
            ".DS_Store",
            ".codebaby-remote-out/leak.json",
            "scripts/.DS_Store",
            "scripts/node_modules/x.js",
            "unrelated_root_file.txt",
        ] {
            assert!(
                !files.contains(forbidden),
                "unexpected {forbidden} in {files:?}"
            );
        }
    }

    #[test]
    fn run_normalizes_and_deduplicates_target_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(&root.join("codebaby.json"), r#"{"version":1}"#);
        write_file(
            &root.join("collections/sub/a.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );

        let deps = collect_deps(&DepSpec {
            root: root.to_path_buf(),
            kind: JobKind::Run,
            env: None,
            paths: vec![
                PathBuf::from("./collections/sub"),
                PathBuf::from("collections/sub/"),
                PathBuf::from("collections/sub/a.json"),
            ],
            failed: false,
            workflow: None,
            no_needs: false,
            required_cases: vec![],
        })
        .unwrap();
        assert_eq!(
            deps.target_paths,
            vec![
                "collections/sub".to_string(),
                "collections/sub/a.json".to_string(),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_config_escaping_project_root() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("proj");
        let outside = parent.path().join("secret.json");
        write_file(&outside, r#"{"vars":{"k":"secret"}}"#);
        write_file(&root.join("codebaby.json"), r#"{"version":1}"#);
        write_file(
            &root.join("collections/a.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );
        std::fs::create_dir_all(root.join("envs")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("envs/dev.json")).unwrap();

        let err = collect_deps(&DepSpec {
            root: root.clone(),
            kind: JobKind::Run,
            env: None,
            paths: vec![],
            failed: false,
            workflow: None,
            no_needs: false,
            required_cases: vec![],
        })
        .unwrap_err();
        assert!(err.to_string().contains("超出项目根目录"));
    }

    #[test]
    fn rejects_parent_traversal_escaping_project_root() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("proj");
        write_file(&parent.path().join("outside.csv"), "a\n1\n");
        write_file(&root.join("codebaby.json"), r#"{"version":1}"#);
        write_file(
            &root.join("collections/bad.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"},"cases":{"file":"../../outside.csv"}}"#,
        );

        let err = collect_deps(&DepSpec {
            root: root.clone(),
            kind: JobKind::Run,
            env: None,
            paths: vec![],
            failed: false,
            workflow: None,
            no_needs: false,
            required_cases: vec![],
        })
        .unwrap_err();
        assert!(err.to_string().contains("超出项目根目录") || err.to_string().contains("逃逸"));
    }

    #[test]
    fn workflow_collects_needs_closure_and_respects_no_needs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(
            &root.join("codebaby.json"),
            r#"{
                "version": 1,
                "workflows": {
                    "login": {"steps": [{"run": "fixtures/login.json"}]},
                    "main": {"needs": ["login"], "steps": [{"run": "collections/a.json"}]}
                }
            }"#,
        );
        write_file(
            &root.join("fixtures/login.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );
        write_file(
            &root.join("collections/a.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );
        write_file(
            &root.join("collections/unrelated.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );

        let with_needs = collect_deps(&DepSpec {
            root: root.to_path_buf(),
            kind: JobKind::Workflow,
            env: None,
            paths: vec![],
            failed: false,
            workflow: Some("main".into()),
            no_needs: false,
            required_cases: vec![],
        })
        .unwrap();
        let f1 = rel_set(&with_needs);
        assert!(f1.contains("fixtures/login.json"));
        assert!(f1.contains("collections/a.json"));
        assert!(!f1.contains("collections/unrelated.json"));

        let without_needs = collect_deps(&DepSpec {
            root: root.to_path_buf(),
            kind: JobKind::Workflow,
            env: None,
            paths: vec![],
            failed: false,
            workflow: Some("main".into()),
            no_needs: true,
            required_cases: vec![],
        })
        .unwrap();
        let f2 = rel_set(&without_needs);
        assert!(!f2.contains("fixtures/login.json"));
        assert!(f2.contains("collections/a.json"));
    }

    #[test]
    fn failed_mode_resolves_failed_and_prerequisites_or_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(&root.join("codebaby.json"), r#"{"version":1}"#);
        write_file(
            &root.join("collections/01-login.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"},"capture":{"tok":"token"}}"#,
        );
        write_file(
            &root.join("collections/02-order.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1","headers":{"Authorization":"{{tok}}"}}}"#,
        );
        write_file(
            &root.join("collections/03-ok.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );

        // 无历史记录 → no_failed_cases = true
        let empty = collect_deps(&DepSpec {
            root: root.to_path_buf(),
            kind: JobKind::Run,
            env: None,
            paths: vec![],
            failed: true,
            workflow: None,
            no_needs: false,
            required_cases: vec![],
        })
        .unwrap();
        assert!(empty.no_failed_cases);
        assert!(empty.target_paths.is_empty());

        // 写入一次含 02-order 失败的运行历史
        let meta = RunMeta {
            id: "1000-cli-1".into(),
            source: "cli".into(),
            command: "codebaby run".into(),
            env: "dev".into(),
            started_at_ms: 1000,
            finished_at_ms: 1010,
            ..Default::default()
        };
        let mk_res = |file: &str, passed: bool| CaseReport {
            file: file.into(),
            name: file.into(),
            description: String::new(),
            tags: vec![],
            method: "GET".into(),
            url: "http://127.0.0.1".into(),
            protocol: Default::default(),
            status: 200,
            status_text: String::new(),
            duration_ms: 1,
            skipped: false,
            passed,
            error: None,
            curl: None,
            request: None,
            response: None,
            tests: vec![],
            logs: vec![],
            finished_at_ms: 1005,
        };
        let report = RunReport::from_cases(
            vec![
                mk_res("collections/01-login.json", true),
                mk_res("collections/02-order.json", false),
                mk_res("collections/03-ok.json", true),
            ],
            Some(meta),
        );
        history::save(root, &report).unwrap();

        let rerun = collect_deps(&DepSpec {
            root: root.to_path_buf(),
            kind: JobKind::Run,
            env: None,
            paths: vec![],
            failed: true,
            workflow: None,
            no_needs: false,
            required_cases: vec![],
        })
        .unwrap();
        assert!(!rerun.no_failed_cases);
        assert_eq!(
            rerun.target_paths,
            vec![
                "collections/01-login.json".to_string(),
                "collections/02-order.json".to_string(),
            ]
        );
        let files = rel_set(&rerun);
        assert!(files.contains("collections/01-login.json"));
        assert!(files.contains("collections/02-order.json"));
        assert!(!files.contains("collections/03-ok.json"));
    }

    #[test]
    fn effective_root_treats_empty_path_as_current_dir() {
        assert_eq!(effective_root(Path::new("")), Path::new("."));
        assert_eq!(effective_root(Path::new(".")), Path::new("."));
        assert_eq!(
            effective_root(Path::new("nested/proj")),
            Path::new("nested/proj")
        );
    }
}
