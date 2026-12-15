//! 远端 Runner 本机客户端与产物回拉。

use super::{
    bundle,
    deps::{self, CollectedDeps, DepSpec},
    parse_addr, validate_rel_path, CreateJobResponse, ErrorBody, HealthResponse, JobKind,
    ParsedAddr, RemoteJobSpec, StreamFrame, DEFAULT_MAX_BUNDLE_MB, ENV_TOKEN, HEADER_PROTOCOL,
    MIME_BUNDLE, PROTOCOL_VERSION, REMOTE_OUTPUT_REL,
};
use crate::config::Project;
use crate::engine::proxy;
use crate::report::{RunMeta, RunReport};
use crate::runner::CancelToken;
use crate::session::{quote, RunRequest};
use crate::{fsx, history, interrupt, mask, workflow};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use bytes::Bytes;
use http::{HeaderValue, Method, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use std::fmt;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use walkdir::WalkDir;

/// 默认控制面连接与请求超时（毫秒）
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const CANCEL_CLEANUP_BUDGET: Duration = Duration::from_millis(1_100);
const CANCEL_CANCEL_TIMEOUT: Duration = Duration::from_millis(700);
const CANCEL_DELETE_TIMEOUT: Duration = Duration::from_millis(500);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(25);
const DELETE_CLEANUP_TIMEOUT: Duration = Duration::from_millis(2_000);
const MAX_CONTROL_BODY_BYTES: usize = 4 * 1024 * 1024;

/// 解析后的远端目标（`Debug` 输出隐藏 Token 明文）
#[derive(Clone)]
pub struct RemoteTarget {
    pub addr: ParsedAddr,
    pub token: Option<String>,
    pub token_env: Option<String>,
    pub timeout_ms: u64,
}

impl fmt::Debug for RemoteTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteTarget")
            .field("addr", &self.addr)
            .field("token", &self.token.as_ref().map(|_| mask::MASK))
            .field("token_env", &self.token_env)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

/// 客户端实时输出通道（由上层注入 stdout / stderr，避免核心库直接写标准流）
pub struct RemoteIO<'a> {
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
}

/// 远端执行任务输入规格
#[derive(Debug, Clone)]
pub struct RemoteExecSpec {
    pub target: RemoteTarget,
    pub local_root: PathBuf,
    pub kind: JobKind,
    pub env: Option<String>,
    pub paths: Vec<PathBuf>,
    pub tags: Vec<String>,
    pub name: Option<String>,
    pub failed: bool,
    pub fail_fast: bool,
    pub dry_run: bool,
    pub verbose: bool,
    pub parallel: Option<usize>,
    pub report: Option<String>,
    pub json_stream: bool,
    pub no_history: bool,
    pub headed: bool,
    pub output_dir: Option<PathBuf>,
    pub html_report_path: Option<PathBuf>,
    pub workflow: Option<String>,
    pub no_needs: bool,
    pub required_cases: Vec<String>,
    pub plan: bool,
    pub proxy_override: Option<String>,
    pub source: String,
    pub max_bundle_mb: u64,
}

impl RemoteExecSpec {
    pub fn new(target: RemoteTarget, local_root: PathBuf, kind: JobKind) -> Self {
        Self {
            target,
            local_root,
            kind,
            env: None,
            paths: Vec::new(),
            tags: Vec::new(),
            name: None,
            failed: false,
            fail_fast: false,
            dry_run: false,
            verbose: false,
            parallel: None,
            report: None,
            json_stream: false,
            no_history: false,
            headed: false,
            output_dir: None,
            html_report_path: None,
            workflow: None,
            no_needs: false,
            required_cases: Vec::new(),
            plan: false,
            proxy_override: None,
            source: "cli".into(),
            max_bundle_mb: DEFAULT_MAX_BUNDLE_MB,
        }
    }
}

/// 按 `--local` > `--remote` > `project.remote` 解析远端执行目标与 Token。
pub fn resolve_target(
    project: Option<&Project>,
    cli_remote: Option<&str>,
    cli_local: bool,
    cli_token_env: Option<&str>,
) -> Result<Option<RemoteTarget>> {
    if cli_local {
        return Ok(None);
    }

    let (raw_addr, project_remote) = if let Some(addr) = cli_remote {
        (addr, None)
    } else if let Some(rc) = project.and_then(|p| p.remote.as_ref()) {
        (rc.address.as_str(), Some(rc))
    } else {
        return Ok(None);
    };

    let addr = parse_addr(raw_addr).context("远端目标地址无效")?;
    let timeout_ms = match project_remote.and_then(|r| r.timeout_ms) {
        Some(0) => bail!("codebaby.json remote.timeoutMs 不能为 0"),
        Some(ms) => ms,
        None => DEFAULT_TIMEOUT_MS,
    };

    let (token, token_env) = if let Some(var) = cli_token_env {
        let var = var.trim();
        if var.is_empty() {
            bail!("--remote-token-env 不能为空");
        }
        let val = read_required_token_env(var, "--remote-token-env")?;
        (Some(val), Some(var.to_string()))
    } else if let Some(var) = project_remote.and_then(|r| r.token_env.as_deref()) {
        let var = var.trim();
        if var.is_empty() {
            bail!("codebaby.json remote.tokenEnv 不能为空");
        }
        let val = read_required_token_env(var, "codebaby.json remote.tokenEnv")?;
        (Some(val), Some(var.to_string()))
    } else {
        let val = std::env::var(ENV_TOKEN)
            .ok()
            .filter(|v| !v.trim().is_empty());
        let env_name = val.as_ref().map(|_| ENV_TOKEN.to_string());
        (val, env_name)
    };

    Ok(Some(RemoteTarget {
        addr,
        token,
        token_env,
        timeout_ms,
    }))
}

fn read_required_token_env(var: &str, source: &str) -> Result<String> {
    match std::env::var(var) {
        Ok(val) if !val.trim().is_empty() => Ok(val),
        Ok(_) => bail!("环境变量 `{var}`（来自 {source}）为空，无法读取远端 Runner Token"),
        Err(_) => bail!("环境变量 `{var}`（来自 {source}）未设置，无法读取远端 Runner Token"),
    }
}

/// 探活远端 Runner：校验连接、Bearer Token 与协议主版本 `1`。
pub fn check_health(target: &RemoteTarget) -> Result<HealthResponse> {
    let rt = build_runtime()?;
    rt.block_on(check_health_async(target, None))
        .map_err(|e| anyhow!("{}", redact_error(&e, target, None)))
}

/// 提交远端执行并流式回传输出、回拉产物与历史落盘，返回远端退出码或中断码。
pub fn execute(
    spec: &RemoteExecSpec,
    out: &mut RemoteIO<'_>,
    cancel: Option<CancelToken>,
) -> Result<u8> {
    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Ok(cancelled_exit_code());
    }

    let deps = deps::collect_deps(&DepSpec {
        root: spec.local_root.clone(),
        kind: spec.kind,
        env: spec.env.clone(),
        paths: spec.paths.clone(),
        failed: spec.failed,
        workflow: spec.workflow.clone(),
        no_needs: spec.no_needs,
        required_cases: spec.required_cases.clone(),
    })?;

    if deps.no_failed_cases {
        writeln!(
            out.stdout,
            "环境 {} 没有最近失败的用例，无需重跑",
            deps.resolved_env
        )?;
        let _ = out.stdout.flush();
        return Ok(0);
    }

    let rt = build_runtime()?;
    let res = rt.block_on(execute_async(spec, &deps, out, cancel));
    res.map_err(|e| {
        anyhow!(
            "{}",
            redact_error(&e, &spec.target, spec.proxy_override.as_deref())
        )
    })
}

fn build_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建远端客户端异步运行时失败")
}

fn cancelled_exit_code() -> u8 {
    interrupt::exit_code().unwrap_or(130)
}

async fn check_health_async(
    target: &RemoteTarget,
    proxy_override: Option<&str>,
) -> Result<HealthResponse> {
    let timeout = Duration::from_millis(target.timeout_ms.max(1));
    let (status, body) = send_control(
        target,
        Method::GET,
        "/v1/health",
        None,
        Bytes::new(),
        timeout,
    )
    .await?;
    ensure_success(status, &body, "探活远端 Runner", target, proxy_override)?;
    let health: HealthResponse =
        serde_json::from_slice(&body).context("解析远端 Runner /v1/health 响应 JSON 失败")?;
    if health.protocol != PROTOCOL_VERSION {
        bail!(
            "远端 Runner 协议版本不兼容：服务端 {}，本机要求 {}",
            health.protocol,
            PROTOCOL_VERSION
        );
    }
    if !health.ok {
        bail!("远端 Runner 健康检查未通过（ok=false）");
    }
    Ok(health)
}

async fn execute_async(
    spec: &RemoteExecSpec,
    deps: &CollectedDeps,
    out: &mut RemoteIO<'_>,
    cancel: Option<CancelToken>,
) -> Result<u8> {
    // 1. 握手校验连接、鉴权与协议版本
    let health_fut = check_health_async(&spec.target, spec.proxy_override.as_deref());
    if run_cancellable(health_fut, cancel.as_ref())
        .await?
        .is_none()
    {
        return Ok(cancelled_exit_code());
    }

    // 2. 打包依赖（CBB1 + gzip）
    let max_bytes = spec.max_bundle_mb.max(1).saturating_mul(1024 * 1024);
    let bundle_bytes = bundle::encode_from_paths(&deps.root, &deps.items, max_bytes)?;

    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Ok(cancelled_exit_code());
    }

    // 3. 建单 -> 上传依赖 -> 执行流 -> 拉取产物，任一阶段失败后均 best-effort DELETE 清理远端工作区
    let mut active_job_id: Option<String> = None;
    let outcome = execute_job_lifecycle(
        spec,
        deps,
        Bytes::from(bundle_bytes),
        out,
        cancel.as_ref(),
        &mut active_job_id,
    )
    .await;

    if let Some(job_id) = active_job_id.take() {
        best_effort_delete(&spec.target, &job_id, DELETE_CLEANUP_TIMEOUT).await;
    }

    outcome
}

async fn execute_job_lifecycle(
    spec: &RemoteExecSpec,
    deps: &CollectedDeps,
    bundle_bytes: Bytes,
    out: &mut RemoteIO<'_>,
    cancel: Option<&CancelToken>,
    active_job_id: &mut Option<String>,
) -> Result<u8> {
    let timeout = Duration::from_millis(spec.target.timeout_ms.max(1));
    let job_spec = build_remote_job_spec(spec, deps);
    let job_json = Bytes::from(serde_json::to_vec(&job_spec).context("序列化远端任务参数失败")?);

    // POST /v1/jobs
    let create_fut = send_control(
        &spec.target,
        Method::POST,
        "/v1/jobs",
        Some("application/json"),
        job_json,
        timeout,
    );
    let Some((status, body)) = run_cancellable(create_fut, cancel).await? else {
        return Ok(cancelled_exit_code());
    };
    ensure_success(
        status,
        &body,
        "创建远端执行任务",
        &spec.target,
        spec.proxy_override.as_deref(),
    )?;
    let created: CreateJobResponse =
        serde_json::from_slice(&body).context("解析远端 /v1/jobs 响应失败")?;
    if created.job_id.trim().is_empty()
        || created.job_id.contains(['/', '\\', '\0'])
        || created.job_id == "."
        || created.job_id == ".."
    {
        bail!("远端返回非法任务 ID");
    }
    let job_id = created.job_id;
    *active_job_id = Some(job_id.clone());

    // PUT /v1/jobs/{id}/bundle
    let bundle_path = format!("/v1/jobs/{job_id}/bundle");
    let put_fut = send_control(
        &spec.target,
        Method::PUT,
        &bundle_path,
        Some(MIME_BUNDLE),
        bundle_bytes,
        timeout,
    );
    let Some((status, body)) = run_cancellable(put_fut, cancel).await? else {
        cancel_and_cleanup(&spec.target, &job_id).await;
        *active_job_id = None;
        return Ok(cancelled_exit_code());
    };
    ensure_success(
        status,
        &body,
        "上传项目依赖包",
        &spec.target,
        spec.proxy_override.as_deref(),
    )?;

    // POST /v1/jobs/{id}/run（流式 NDJSON）
    let run_path = format!("/v1/jobs/{job_id}/run");
    let run_head_fut = open_stream(&spec.target, Method::POST, &run_path, timeout);
    let Some((resp, _sender_guard)) = run_cancellable(run_head_fut, cancel).await? else {
        cancel_and_cleanup(&spec.target, &job_id).await;
        *active_job_id = None;
        return Ok(cancelled_exit_code());
    };

    let run_status = resp.status();
    if !run_status.is_success() {
        let body = collect_body_bounded(resp.into_body(), timeout, MAX_CONTROL_BODY_BYTES).await?;
        ensure_success(
            run_status,
            &body,
            "启动远端执行",
            &spec.target,
            spec.proxy_override.as_deref(),
        )?;
        unreachable!("非 2xx 状态码已由 ensure_success 返回错误");
    }

    let done = match stream_run_frames(resp.into_body(), out, cancel).await? {
        StreamOutcome::Done(frame) => frame,
        StreamOutcome::Cancelled => {
            cancel_and_cleanup(&spec.target, &job_id).await;
            *active_job_id = None;
            return Ok(cancelled_exit_code());
        }
    };

    let (exit_code, remote_cancelled, has_history, history_id, has_html_report, has_output_dir) =
        match done {
            StreamFrame::Done {
                exit_code,
                cancelled,
                has_history,
                history_id,
                has_html_report,
                has_output_dir,
            } => (
                exit_code,
                cancelled,
                has_history,
                history_id,
                has_html_report,
                has_output_dir,
            ),
            _ => unreachable!("stream_run_frames 仅返回 Done 帧"),
        };

    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        cancel_and_cleanup(&spec.target, &job_id).await;
        *active_job_id = None;
        return Ok(cancelled_exit_code());
    }

    if remote_cancelled {
        return Ok(exit_code);
    }

    // 拉取产物并原子落盘
    let want_history = !spec.no_history && !spec.dry_run && !spec.plan && has_history;
    let want_html = spec.report.as_deref() == Some("html") && has_html_report;
    let want_output = spec.output_dir.is_some() && has_output_dir;

    if want_history || want_html || want_output {
        let max_bytes = spec.max_bundle_mb.max(1).saturating_mul(1024 * 1024);
        let max_body_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        let artifacts_path = format!("/v1/jobs/{job_id}/artifacts");
        let pull_fut = send_control_with_limit(
            &spec.target,
            Method::GET,
            &artifacts_path,
            None,
            Bytes::new(),
            timeout,
            max_body_usize,
        );
        let Some((status, body)) = run_cancellable(pull_fut, cancel).await? else {
            cancel_and_cleanup(&spec.target, &job_id).await;
            *active_job_id = None;
            return Ok(cancelled_exit_code());
        };
        ensure_success(
            status,
            &body,
            "回拉远端执行产物",
            &spec.target,
            spec.proxy_override.as_deref(),
        )?;

        let staging = StagingDir::new()?;
        bundle::decode_gzip_to_dir(&body, staging.path(), max_bytes)
            .context("解压远端产物归档失败")?;

        persist_pulled_artifacts(
            spec,
            deps,
            staging.path(),
            want_history,
            history_id.as_deref(),
            want_html,
            want_output,
        )?;
    }

    Ok(exit_code)
}

enum StreamOutcome {
    Done(StreamFrame),
    Cancelled,
}

async fn stream_run_frames(
    mut body: Incoming,
    out: &mut RemoteIO<'_>,
    cancel: Option<&CancelToken>,
) -> Result<StreamOutcome> {
    let mut line_buf: Vec<u8> = Vec::new();
    let mut done_frame: Option<StreamFrame> = None;

    loop {
        let next_frame = if let Some(tok) = cancel {
            tokio::select! {
                biased;
                _ = wait_cancelled(tok) => return Ok(StreamOutcome::Cancelled),
                frame = body.frame() => frame,
            }
        } else {
            body.frame().await
        };

        match next_frame {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    line_buf.extend_from_slice(data);
                    while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = line_buf.drain(..=pos).collect();
                        let trimmed = trim_line_end(&line_bytes[..line_bytes.len() - 1]);
                        if !trimmed.is_empty() {
                            handle_stream_line(trimmed, out, &mut done_frame)?;
                        }
                    }
                }
            }
            Some(Err(e)) => {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    return Ok(StreamOutcome::Cancelled);
                }
                bail!("远端执行流中断: {e}");
            }
            None => break,
        }
    }

    let trailing = trim_line_end(&line_buf);
    if !trailing.is_empty() {
        handle_stream_line(trailing, out, &mut done_frame)?;
    }

    match done_frame {
        Some(frame) => Ok(StreamOutcome::Done(frame)),
        None => bail!("远端执行流意外结束（未收到结束帧）"),
    }
}

fn trim_line_end(mut bytes: &[u8]) -> &[u8] {
    while bytes.ends_with(b"\r") || bytes.ends_with(b"\n") {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn handle_stream_line(
    line: &[u8],
    out: &mut RemoteIO<'_>,
    done_frame: &mut Option<StreamFrame>,
) -> Result<()> {
    let frame: StreamFrame =
        serde_json::from_slice(line).context("解析远端执行流 NDJSON 帧失败")?;
    match frame {
        StreamFrame::Stdout { data_b64 } => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&data_b64)
                .context("解码远端 stdout base64 分片失败")?;
            out.stdout.write_all(&bytes)?;
            let _ = out.stdout.flush();
        }
        StreamFrame::Stderr { data_b64 } => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&data_b64)
                .context("解码远端 stderr base64 分片失败")?;
            out.stderr.write_all(&bytes)?;
            let _ = out.stderr.flush();
        }
        StreamFrame::Heartbeat { .. } => {}
        done @ StreamFrame::Done { .. } => {
            *done_frame = Some(done);
        }
    }
    Ok(())
}

fn build_remote_job_spec(spec: &RemoteExecSpec, deps: &CollectedDeps) -> RemoteJobSpec {
    let mut job = RemoteJobSpec::new(spec.kind);
    job.env = spec.env.clone();
    job.paths = deps.target_paths.clone();
    job.tags = spec.tags.clone();
    job.name = spec.name.clone();
    job.fail_fast = spec.fail_fast;
    job.dry_run = spec.dry_run;
    job.verbose = spec.verbose;
    job.parallel = spec.parallel;
    job.report = spec.report.clone();
    job.json_stream = spec.json_stream;
    job.no_history = spec.no_history;
    job.headed = spec.headed;
    job.has_output = spec.output_dir.is_some();
    job.workflow = spec.workflow.clone();
    job.no_needs = spec.no_needs;
    job.required_cases = spec.required_cases.clone();
    job.plan = spec.plan;
    job.proxy_override = spec.proxy_override.clone();
    job
}

fn persist_pulled_artifacts(
    spec: &RemoteExecSpec,
    deps: &CollectedDeps,
    staging: &Path,
    want_history: bool,
    done_history_id: Option<&str>,
    want_html: bool,
    want_output: bool,
) -> Result<()> {
    if want_history {
        persist_history(spec, deps, staging, done_history_id)?;
    }

    if want_html {
        let staged_html = staging.join("report.html");
        if staged_html.is_file() {
            let html = std::fs::read_to_string(&staged_html)
                .with_context(|| format!("读取暂存 HTML 报告失败: {}", staged_html.display()))?;
            let redacted_html =
                redact_long_secrets(&html, &spec.target, spec.proxy_override.as_deref());
            let dest = spec
                .html_report_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("report.html"));
            if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            fsx::write(&dest, redacted_html.as_bytes())
                .with_context(|| format!("写入本机 HTML 报告失败: {}", dest.display()))?;
        }
    }

    if want_output {
        if let Some(dest_dir) = &spec.output_dir {
            let staged_out = staging.join(REMOTE_OUTPUT_REL);
            if staged_out.is_dir() {
                copy_tree_atomic_redacted(
                    &staged_out,
                    dest_dir,
                    &spec.target,
                    spec.proxy_override.as_deref(),
                )?;
            }
        }
    }

    Ok(())
}

fn persist_history(
    spec: &RemoteExecSpec,
    deps: &CollectedDeps,
    staging: &Path,
    done_history_id: Option<&str>,
) -> Result<()> {
    let staged_runs = staging.join(history::STATE_DIR).join("runs");
    if !staged_runs.is_dir() {
        return Ok(());
    }
    let history_id = resolve_staged_history_id(&staged_runs, done_history_id)?;
    let staged_json = staged_runs.join(format!("{history_id}.json"));
    if !staged_json.is_file() {
        bail!("远端产物归档缺少运行历史文件: .codebaby/runs/{history_id}.json");
    }

    let mut report = history::load(&staged_json)
        .with_context(|| format!("解析远端运行历史失败: {}", staged_json.display()))?;
    let run_env = report
        .meta
        .as_ref()
        .map(|m| m.env.clone())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| deps.resolved_env.clone());

    // 先在本机现有历史中读取对比基准，再落盘本次历史
    let baseline = history::last_status(&spec.local_root, &run_env);

    // 复制 `.codebaby/runs/<id>/` 证据与截图目录（在 history::save 淘汰前完成）
    let staged_evidence = staged_runs.join(&history_id);
    if staged_evidence.is_dir() {
        let dest_evidence = history::runs_dir(&spec.local_root).join(&history_id);
        copy_tree_atomic(&staged_evidence, &dest_evidence)?;
    }

    let meta = report.meta.get_or_insert_with(|| RunMeta {
        id: history_id.clone(),
        source: spec.source.clone(),
        command: String::new(),
        env: run_env.clone(),
        started_at_ms: 0,
        finished_at_ms: 0,
        ..Default::default()
    });
    meta.id = history_id.clone();
    meta.git = history::git_info(&spec.local_root);
    meta.remote = Some(spec.target.addr.display.clone());
    meta.command = local_command_line(spec, deps);

    mask::mask_report(&mut report);
    redact_report_long_secrets(&mut report, &spec.target, spec.proxy_override.as_deref());
    report.compare = history::compare(&baseline, &report);
    if let Some(c) = report.compare.as_mut() {
        let for_flaky = RunReport::from_cases(
            report
                .results
                .iter()
                .map(|r| {
                    let mut r = r.clone();
                    r.curl = None;
                    r
                })
                .collect(),
            report.meta.clone(),
        );
        c.flaky = history::flaky(&spec.local_root, &run_env, &for_flaky);
    }

    history::save(&spec.local_root, &report).context("保存远端运行历史失败")?;
    Ok(())
}

fn resolve_staged_history_id(staged_runs: &Path, done_history_id: Option<&str>) -> Result<String> {
    if let Some(id) = done_history_id {
        validate_history_id(id)?;
        return Ok(id.to_string());
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(staged_runs)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_file() && p.extension().is_some_and(|e| e == "json") {
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                found.push(stem.to_string());
            }
        }
    }
    found.sort();
    let id = found
        .pop()
        .ok_or_else(|| anyhow!("远端产物归档缺少 .codebaby/runs/<id>.json"))?;
    validate_history_id(&id)?;
    Ok(id)
}

fn validate_history_id(id: &str) -> Result<()> {
    validate_rel_path(id).context("远端返回的运行 ID 非法")?;
    if id.contains('/') {
        bail!("远端返回的运行 ID 不能包含路径分隔符: {id}");
    }
    Ok(())
}

fn copy_tree_atomic(src_dir: &Path, dst_dir: &Path) -> Result<()> {
    copy_tree_with(src_dir, dst_dir, |bytes| bytes)
}

fn copy_tree_atomic_redacted(
    src_dir: &Path,
    dst_dir: &Path,
    target: &RemoteTarget,
    proxy_override: Option<&str>,
) -> Result<()> {
    copy_tree_with(src_dir, dst_dir, |bytes| {
        match std::str::from_utf8(&bytes) {
            Ok(text) => redact_long_secrets(text, target, proxy_override).into_bytes(),
            Err(_) => bytes,
        }
    })
}

fn copy_tree_with(
    src_dir: &Path,
    dst_dir: &Path,
    transform: impl Fn(Vec<u8>) -> Vec<u8>,
) -> Result<()> {
    for entry in WalkDir::new(src_dir).follow_links(false) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(src_dir)
            .context("计算产物相对路径失败")?;
        let target = dst_dir.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = std::fs::read(entry.path())
            .with_context(|| format!("读取暂存产物失败: {}", entry.path().display()))?;
        let bytes = transform(bytes);
        fsx::write(&target, &bytes)
            .with_context(|| format!("写入本机产物失败: {}", target.display()))?;
    }
    Ok(())
}

fn local_command_line(spec: &RemoteExecSpec, deps: &CollectedDeps) -> String {
    let mut cmd = match spec.kind {
        JobKind::Run => {
            let paths = if spec.failed && spec.paths.is_empty() {
                Vec::new()
            } else {
                deps.target_paths.clone()
            };
            RunRequest {
                paths,
                env: spec.env.clone(),
                tags: spec.tags.clone(),
                name: spec.name.clone(),
                fail_fast: spec.fail_fast,
                dry_run: spec.dry_run,
                verbose: spec.verbose,
                parallel: spec.parallel,
                output: spec
                    .output_dir
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                failed: spec.failed,
                headed: spec.headed,
                video: None,
            }
            .command_line()
        }
        JobKind::Workflow => workflow::command_line(
            spec.workflow.as_deref().unwrap_or(""),
            spec.env.as_deref(),
            spec.dry_run,
            spec.no_needs,
            None,
        ),
        JobKind::Verify => {
            let mut s = String::from("codebaby verify");
            if let Some(e) = &spec.env {
                s.push_str(&format!(" -e {}", quote(e)));
            }
            if let Some(o) = &spec.output_dir {
                let raw = o.to_string_lossy();
                if !raw.is_empty() {
                    s.push_str(&format!(" -o {}", quote(&raw)));
                }
            }
            if let Some(wf) = &spec.workflow {
                s.push_str(&format!(" --workflow {}", quote(wf)));
            }
            for rc in &spec.required_cases {
                s.push_str(&format!(" --require-case {}", quote(rc)));
            }
            s
        }
    };

    cmd.push_str(&format!(" --remote {}", quote(&spec.target.addr.display)));
    if let Some(p) = &spec.proxy_override {
        if p == "off" {
            cmd.push_str(" --no-proxy");
        } else {
            cmd.push_str(&format!(" --proxy {}", quote(&proxy::redact(p))));
        }
    }
    redact_str(&cmd, &spec.target, spec.proxy_override.as_deref())
}

// ---------------------------------------------------------------------------
// HTTP/1.1 直连控制通道（不经过 --proxy）
// ---------------------------------------------------------------------------

struct StreamConnectionGuard {
    _sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
}

async fn open_stream(
    target: &RemoteTarget,
    method: Method,
    path: &str,
    timeout: Duration,
) -> Result<(http::Response<Incoming>, StreamConnectionGuard)> {
    open_stream_with_body(target, method, path, None, Bytes::new(), timeout).await
}

async fn open_stream_with_body(
    target: &RemoteTarget,
    method: Method,
    path: &str,
    content_type: Option<&str>,
    body: Bytes,
    timeout: Duration,
) -> Result<(http::Response<Incoming>, StreamConnectionGuard)> {
    // 明确直连 TCP，不经过业务 --proxy / 环境变量 / 系统代理
    let tcp = tokio::time::timeout(timeout, TcpStream::connect(&target.addr.connect_addr))
        .await
        .map_err(|_| {
            anyhow!(
                "连接远端 Runner {} 超时（{}ms）",
                target.addr.display,
                timeout.as_millis()
            )
        })?
        .map_err(|e| anyhow!("连接远端 Runner {} 失败: {e}", target.addr.display))?;
    let _ = tcp.set_nodelay(true);

    let io = TokioIo::new(tcp);
    let (mut sender, conn) =
        tokio::time::timeout(timeout, hyper::client::conn::http1::handshake(io))
            .await
            .map_err(|_| anyhow!("与远端 Runner {} HTTP 握手超时", target.addr.display))?
            .map_err(|e| anyhow!("与远端 Runner {} HTTP 握手失败: {e}", target.addr.display))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = http::Request::builder()
        .method(method)
        .uri(path)
        .header(http::header::HOST, &target.addr.display)
        .header(HEADER_PROTOCOL, PROTOCOL_VERSION.to_string())
        .header(http::header::CONNECTION, "close");

    if let Some(ct) = content_type {
        builder = builder.header(http::header::CONTENT_TYPE, ct);
    }

    if let Some(tok) = &target.token {
        let val = format!("Bearer {tok}");
        let hv = HeaderValue::from_str(&val).map_err(|_| {
            let src = target.token_env.as_deref().unwrap_or(ENV_TOKEN);
            anyhow!("远端 Token 包含非法请求头字符（请检查环境变量 `{src}`）")
        })?;
        builder = builder.header(http::header::AUTHORIZATION, hv);
    }

    let req = builder
        .body(Full::new(body))
        .context("构造远端控制 HTTP 请求失败")?;

    let resp = tokio::time::timeout(timeout, sender.send_request(req))
        .await
        .map_err(|_| anyhow!("等待远端 Runner {} 响应超时", target.addr.display))?
        .map_err(|e| anyhow!("请求远端 Runner {} 失败: {e}", target.addr.display))?;

    Ok((resp, StreamConnectionGuard { _sender: sender }))
}

async fn send_control(
    target: &RemoteTarget,
    method: Method,
    path: &str,
    content_type: Option<&str>,
    body: Bytes,
    timeout: Duration,
) -> Result<(StatusCode, Bytes)> {
    send_control_with_limit(
        target,
        method,
        path,
        content_type,
        body,
        timeout,
        MAX_CONTROL_BODY_BYTES,
    )
    .await
}

async fn send_control_with_limit(
    target: &RemoteTarget,
    method: Method,
    path: &str,
    content_type: Option<&str>,
    body: Bytes,
    timeout: Duration,
    max_bytes: usize,
) -> Result<(StatusCode, Bytes)> {
    let (resp, _guard) =
        open_stream_with_body(target, method, path, content_type, body, timeout).await?;
    let status = resp.status();
    let bytes = collect_body_bounded(resp.into_body(), timeout, max_bytes).await?;
    Ok((status, bytes))
}

async fn collect_body_bounded(
    mut body: Incoming,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Bytes> {
    tokio::time::timeout(timeout, async {
        let mut out = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| anyhow!("读取远端 Runner 响应体失败: {e}"))?;
            if let Some(data) = frame.data_ref() {
                if out.len().saturating_add(data.len()) > max_bytes {
                    bail!("远端 Runner 响应体大小超过上限（{max_bytes} 字节）");
                }
                out.extend_from_slice(data);
            }
        }
        Ok(Bytes::from(out))
    })
    .await
    .map_err(|_| anyhow!("读取远端 Runner 响应体超时"))?
}

fn ensure_success(
    status: StatusCode,
    body: &[u8],
    action: &str,
    target: &RemoteTarget,
    proxy_override: Option<&str>,
) -> Result<()> {
    if status.is_success() {
        return Ok(());
    }
    let detail = parse_error_detail(body, target, proxy_override);
    match status {
        StatusCode::UNAUTHORIZED => {
            let hint = match target.token_env.as_deref() {
                Some(var) => format!("请检查环境变量 `{var}` 的 Bearer Token"),
                None => format!("请设置 `{ENV_TOKEN}` 或传入 `--remote-token-env`"),
            };
            if detail.is_empty() {
                bail!("{action} 认证失败（HTTP 401）：{hint}");
            } else {
                bail!("{action} 认证失败（HTTP 401）：{detail}（{hint}）");
            }
        }
        StatusCode::SERVICE_UNAVAILABLE => {
            if detail.is_empty() {
                bail!("{action} 被拒绝（HTTP 503）：远端 Runner 并发已满");
            } else {
                bail!("{action} 被拒绝（HTTP 503）：{detail}");
            }
        }
        _ => {
            if detail.is_empty() {
                bail!("{action} 失败（HTTP {}）", status.as_u16());
            } else {
                bail!("{action} 失败（HTTP {}）：{detail}", status.as_u16());
            }
        }
    }
}

fn parse_error_detail(body: &[u8], target: &RemoteTarget, proxy_override: Option<&str>) -> String {
    if body.is_empty() {
        return String::new();
    }
    let raw = match serde_json::from_slice::<ErrorBody>(body) {
        Ok(eb) => eb.error,
        Err(_) => String::from_utf8_lossy(body).trim().to_string(),
    };
    redact_str(&raw, target, proxy_override)
}

async fn run_cancellable<F, T>(fut: F, cancel: Option<&CancelToken>) -> Result<Option<T>>
where
    F: Future<Output = Result<T>>,
{
    let Some(tok) = cancel else {
        return Ok(Some(fut.await?));
    };
    if tok.is_cancelled() {
        return Ok(None);
    }
    tokio::pin!(fut);
    tokio::select! {
        biased;
        _ = wait_cancelled(tok) => Ok(None),
        res = &mut fut => Ok(Some(res?)),
    }
}

async fn wait_cancelled(tok: &CancelToken) {
    while !tok.is_cancelled() {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
}

async fn cancel_and_cleanup(target: &RemoteTarget, job_id: &str) {
    let cancel_path = format!("/v1/jobs/{job_id}/cancel");
    let delete_path = format!("/v1/jobs/{job_id}");
    let _ = tokio::time::timeout(CANCEL_CLEANUP_BUDGET, async {
        let _ = send_control(
            target,
            Method::POST,
            &cancel_path,
            None,
            Bytes::new(),
            CANCEL_CANCEL_TIMEOUT,
        )
        .await;
        let _ = send_control(
            target,
            Method::DELETE,
            &delete_path,
            None,
            Bytes::new(),
            CANCEL_DELETE_TIMEOUT,
        )
        .await;
    })
    .await;
}

async fn best_effort_delete(target: &RemoteTarget, job_id: &str, timeout: Duration) {
    let delete_path = format!("/v1/jobs/{job_id}");
    let _ = send_control(
        target,
        Method::DELETE,
        &delete_path,
        None,
        Bytes::new(),
        timeout,
    )
    .await;
}

// ---------------------------------------------------------------------------
// 凭据脱敏与安全暂存目录
// ---------------------------------------------------------------------------

fn redact_error(
    err: &anyhow::Error,
    target: &RemoteTarget,
    proxy_override: Option<&str>,
) -> String {
    redact_str(&format!("{err:#}"), target, proxy_override)
}

fn redact_str(text: &str, target: &RemoteTarget, proxy_override: Option<&str>) -> String {
    let out = redact_known_secrets(text, target, proxy_override, 1);
    redact_embedded_urls(&out)
}

fn redact_long_secrets(text: &str, target: &RemoteTarget, proxy_override: Option<&str>) -> String {
    redact_known_secrets(text, target, proxy_override, mask::MIN_SECRET_LEN)
}

fn redact_known_secrets(
    text: &str,
    target: &RemoteTarget,
    proxy_override: Option<&str>,
    min_len: usize,
) -> String {
    let mut out = text.to_string();
    if let Some(tok) = target
        .token
        .as_deref()
        .filter(|t| t.chars().count() >= min_len)
    {
        if out.contains(tok) {
            out = out.replace(tok, mask::MASK);
        }
    }
    if let Some(p) = proxy_override.filter(|s| s.contains("://") && s.contains('@')) {
        let redacted_p = proxy::redact(p);
        if out.contains(p) {
            out = out.replace(p, &redacted_p);
        }
        if let Ok(parsed) = proxy::Proxy::parse(p) {
            if let Some(pw) = parsed
                .pass
                .as_deref()
                .filter(|s| s.chars().count() >= min_len)
            {
                if out.contains(pw) {
                    out = out.replace(pw, mask::MASK);
                }
            }
        }
    }
    out
}

fn redact_report_long_secrets(
    report: &mut RunReport,
    target: &RemoteTarget,
    proxy_override: Option<&str>,
) {
    let r = |s: &mut String| *s = redact_long_secrets(s, target, proxy_override);
    report.blocked.iter_mut().for_each(r);
    for issue in &mut report.issues {
        r(&mut issue.message);
    }
    for c in &mut report.results {
        r(&mut c.url);
        c.curl.iter_mut().for_each(r);
        c.error.iter_mut().for_each(r);
        c.logs.iter_mut().for_each(r);
        if let Some(req) = &mut c.request {
            r(&mut req.url);
            r(&mut req.body);
            req.headers.iter_mut().for_each(|(_, v)| r(v));
        }
        if let Some(resp) = &mut c.response {
            r(&mut resp.body);
            r(&mut resp.stderr);
            resp.headers.iter_mut().for_each(|(_, v)| r(v));
            resp.frames.iter_mut().for_each(|f| r(&mut f.data));
        }
        for t in &mut c.tests {
            r(&mut t.expr);
            t.detail.iter_mut().for_each(r);
            t.actual.iter_mut().for_each(r);
        }
    }
}

/// 对文本中夹带的 `scheme://user:pass@host` URL 片段调用 `proxy::redact`
fn redact_embedded_urls(text: &str) -> String {
    if !text.contains("://") || !text.contains('@') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_sep) = rest.find("://") {
        let prefix = &rest[..scheme_sep];
        let scheme_start = prefix
            .char_indices()
            .rfind(|&(_, c)| !c.is_ascii_alphanumeric() && c != '+' && c != '.' && c != '-')
            .map_or(0, |(i, c)| i + c.len_utf8());
        out.push_str(&rest[..scheme_start]);
        let after_scheme = &rest[scheme_start..];
        let url_end = after_scheme
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>' | '\\' | ')' | ']' | '）')
            })
            .unwrap_or(after_scheme.len());
        let url_slice = &after_scheme[..url_end];
        out.push_str(&proxy::redact(url_slice));
        rest = &after_scheme[url_end..];
    }
    out.push_str(rest);
    out
}

struct StagingDir(PathBuf);

impl StagingDir {
    fn new() -> Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "codebaby-remote-client-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path)
            .with_context(|| format!("创建远端产物暂存目录失败: {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RemoteConfig;
    use crate::remote::bundle::{encode_gzip, BundleEntry};
    use crate::remote::{Capabilities, DEFAULT_PORT};
    use crate::report::{CaseReport, RunMeta};
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Read as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn write_file(path: &Path, content: &str) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[derive(Debug, Clone)]
    struct RecordedReq {
        method: String,
        path: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    #[derive(Clone)]
    struct MockReply {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        chunked_frames: Option<Vec<Vec<u8>>>,
        hang_ms: u64,
    }

    impl MockReply {
        fn json(status: u16, val: &serde_json::Value) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: serde_json::to_vec(val).unwrap(),
                chunked_frames: None,
                hang_ms: 0,
            }
        }

        fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".into(), content_type.into())],
                body,
                chunked_frames: None,
                hang_ms: 0,
            }
        }

        fn chunked(chunks: Vec<Vec<u8>>, hang_ms: u64) -> Self {
            Self {
                status: 200,
                headers: vec![
                    ("Content-Type".into(), "application/x-ndjson".into()),
                    ("Transfer-Encoding".into(), "chunked".into()),
                ],
                body: Vec::new(),
                chunked_frames: Some(chunks),
                hang_ms,
            }
        }
    }

    fn spawn_mock_http(
        handler: impl Fn(&RecordedReq) -> MockReply + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<RecordedReq>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = recorded.clone();
        let handler = Arc::new(handler);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let rec = rec_clone.clone();
                let handler = handler.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let mut headers = BTreeMap::new();
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vt = v.trim().to_string();
                            if kl == "content-length" {
                                content_len = vt.parse().unwrap_or(0);
                            }
                            headers.insert(kl, vt);
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    if content_len > 0 && reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    let req = RecordedReq {
                        method,
                        path,
                        headers,
                        body,
                    };
                    rec.lock().unwrap().push(req.clone());
                    let reply = handler(&req);
                    let reason = match reply.status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        503 => "Service Unavailable",
                        _ => "Error",
                    };
                    let mut head = format!("HTTP/1.1 {} {reason}\r\n", reply.status);
                    for (k, v) in &reply.headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    if reply.chunked_frames.is_none() {
                        head.push_str(&format!("Content-Length: {}\r\n", reply.body.len()));
                    }
                    head.push_str("Connection: close\r\n\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    if let Some(chunks) = reply.chunked_frames {
                        for chunk in chunks {
                            let size = format!("{:x}\r\n", chunk.len());
                            if stream.write_all(size.as_bytes()).is_err()
                                || stream.write_all(&chunk).is_err()
                                || stream.write_all(b"\r\n").is_err()
                            {
                                return;
                            }
                            let _ = stream.flush();
                        }
                        if reply.hang_ms > 0 {
                            std::thread::sleep(Duration::from_millis(reply.hang_ms));
                        } else {
                            let _ = stream.write_all(b"0\r\n\r\n");
                        }
                    } else {
                        let _ = stream.write_all(&reply.body);
                    }
                    let _ = stream.flush();
                });
            }
        });

        (addr, recorded)
    }

    fn ok_health_json() -> serde_json::Value {
        serde_json::to_value(HealthResponse {
            ok: true,
            protocol: PROTOCOL_VERSION,
            version: "0.5.8".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            active_jobs: 0,
            max_jobs: 4,
            capabilities: Capabilities {
                http: true,
                grpc: true,
                ws: true,
                exec: true,
                web: false,
                android: false,
                desktop: false,
                vnc: true,
            },
        })
        .unwrap()
    }

    #[test]
    fn resolve_target_priority_matrix_and_missing_token_env() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_token = std::env::var_os(ENV_TOKEN);
        std::env::remove_var(ENV_TOKEN);
        std::env::set_var("CB_T4_PROJ_TOK", "proj-tok-secret");
        std::env::set_var("CB_T4_CLI_TOK", "cli-tok-secret");
        std::env::remove_var("CB_T4_MISSING_TOK");

        let proj = Project {
            remote: Some(RemoteConfig {
                address: "test-host".into(),
                token_env: Some("CB_T4_PROJ_TOK".into()),
                timeout_ms: Some(12_345),
            }),
            ..Default::default()
        };

        // 1. `--local` 覆盖一切远端配置
        assert!(resolve_target(
            Some(&proj),
            Some("127.0.0.1:18000"),
            true,
            Some("CB_T4_MISSING_TOK")
        )
        .unwrap()
        .is_none());

        // 2. 无配置且无 CLI 参数 -> 本地执行
        assert!(resolve_target(None, None, false, None).unwrap().is_none());

        // 3. 项目默认配置生效（裸主机补 17420、读 project.remote.tokenEnv 与 timeoutMs）
        let from_proj = resolve_target(Some(&proj), None, false, None)
            .unwrap()
            .unwrap();
        assert_eq!(from_proj.addr.port, DEFAULT_PORT);
        assert_eq!(from_proj.addr.display, "test-host:17420");
        assert_eq!(from_proj.token.as_deref(), Some("proj-tok-secret"));
        assert_eq!(from_proj.timeout_ms, 12_345);
        // Debug 不泄露 Token 原文
        let dbg = format!("{from_proj:?}");
        assert!(dbg.contains(mask::MASK));
        assert!(!dbg.contains("proj-tok-secret"));

        // 4. `--remote` 覆盖 `project.remote`，且不继承 `project.remote.tokenEnv`
        std::env::set_var(ENV_TOKEN, "default-tok-secret");
        let from_cli = resolve_target(Some(&proj), Some("runner.example:19000"), false, None)
            .unwrap()
            .unwrap();
        assert_eq!(from_cli.addr.display, "runner.example:19000");
        assert_eq!(from_cli.token.as_deref(), Some("default-tok-secret"));

        // 5. `--remote-token-env` 最高优先级
        let with_cli_env = resolve_target(Some(&proj), None, false, Some("CB_T4_CLI_TOK"))
            .unwrap()
            .unwrap();
        assert_eq!(with_cli_env.token.as_deref(), Some("cli-tok-secret"));

        // 6. 指定具名变量缺失时报错并点名该变量
        let err = resolve_target(Some(&proj), None, false, Some("CB_T4_MISSING_TOK"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("CB_T4_MISSING_TOK"), "err={err}");

        let bad_proj = Project {
            remote: Some(RemoteConfig {
                address: "test-host".into(),
                token_env: Some("CB_T4_MISSING_TOK".into()),
                timeout_ms: None,
            }),
            ..Default::default()
        };
        let err2 = resolve_target(Some(&bad_proj), None, false, None)
            .unwrap_err()
            .to_string();
        assert!(err2.contains("CB_T4_MISSING_TOK"), "err2={err2}");

        // 7. 未显式指定具名变量且无 CODEBABY_TOKEN 时允许 token=None（适配 --no-auth 节点）
        std::env::remove_var(ENV_TOKEN);
        let no_tok = resolve_target(None, Some("127.0.0.1:17420"), false, None)
            .unwrap()
            .unwrap();
        assert!(no_tok.token.is_none());

        std::env::remove_var("CB_T4_PROJ_TOK");
        std::env::remove_var("CB_T4_CLI_TOK");
        match old_token {
            Some(v) => std::env::set_var(ENV_TOKEN, v),
            None => std::env::remove_var(ENV_TOKEN),
        }
    }

    #[test]
    fn check_health_succeeds_and_reports_capabilities() {
        let (addr, recorded) =
            spawn_mock_http(|req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/health") => MockReply::json(200, &ok_health_json()),
                _ => MockReply::json(404, &serde_json::json!({"error": "not found"})),
            });
        let target = RemoteTarget {
            addr: parse_addr(&addr).unwrap(),
            token: Some("srv-tok-secret-012345".into()),
            token_env: None,
            timeout_ms: 5_000,
        };
        let h = check_health(&target).unwrap();
        assert!(h.ok);
        assert_eq!(h.protocol, PROTOCOL_VERSION);
        assert_eq!(h.max_jobs, 4);
        assert!(h.capabilities.http);
        assert!(h.capabilities.vnc);
        let reqs = recorded.lock().unwrap();
        assert_eq!(
            reqs[0].headers.get("authorization").map(String::as_str),
            Some("Bearer srv-tok-secret-012345")
        );
    }

    #[test]
    fn errors_are_clear_and_redacted_for_401_503_protocol_mismatch_and_stream_drop() {
        let token = "srv-tok-secret-012345";
        let proxy_url = "http://pxu:pxp-secret-678@127.0.0.1:18888";

        let tmp = tempfile::tempdir().unwrap();
        write_file(&tmp.path().join("codebaby.json"), r#"{"version":1}"#);
        write_file(
            &tmp.path().join("collections/a.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );

        // 1. 401 鉴权失败（即使错误体或上下文包含敏感值，输出必须脱敏）
        let (addr_401, _) = spawn_mock_http(move |_| {
            MockReply::json(
                401,
                &serde_json::json!({
                    "error": format!("invalid token {token} via {proxy_url}"),
                    "code": "unauthorized"
                }),
            )
        });
        let target_401 = RemoteTarget {
            addr: parse_addr(&addr_401).unwrap(),
            token: Some(token.into()),
            token_env: Some(ENV_TOKEN.into()),
            timeout_ms: 5_000,
        };
        let err_401 = check_health(&target_401).unwrap_err().to_string();
        assert!(
            err_401.contains("401") || err_401.contains("认证"),
            "err_401={err_401}"
        );
        assert!(
            err_401.contains(mask::MASK) || err_401.contains("***"),
            "err_401={err_401}"
        );
        assert!(!err_401.contains(token), "token leaked: {err_401}");
        assert!(
            !err_401.contains("pxp-secret-678"),
            "proxy pass leaked: {err_401}"
        );

        // 2. 协议版本不匹配
        let (addr_proto, _) = spawn_mock_http(|_| {
            let mut h = ok_health_json();
            h["protocol"] = serde_json::json!(99);
            MockReply::json(200, &h)
        });
        let target_proto = RemoteTarget {
            addr: parse_addr(&addr_proto).unwrap(),
            token: Some(token.into()),
            token_env: None,
            timeout_ms: 5_000,
        };
        let err_proto = check_health(&target_proto).unwrap_err().to_string();
        assert!(
            err_proto.contains("协议") && err_proto.contains("99"),
            "err_proto={err_proto}"
        );

        // 3. 503 并发满载（并包含代理密码脱敏）
        let (addr_503, _) =
            spawn_mock_http(move |req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/health") => MockReply::json(200, &ok_health_json()),
                ("POST", "/v1/jobs") => MockReply::json(
                    503,
                    &serde_json::json!({
                        "error": format!("runner busy for proxy {proxy_url}"),
                        "code": "busy"
                    }),
                ),
                _ => MockReply::json(404, &serde_json::json!({"error": "not found"})),
            });
        let mut spec_503 = RemoteExecSpec::new(
            RemoteTarget {
                addr: parse_addr(&addr_503).unwrap(),
                token: Some(token.into()),
                token_env: None,
                timeout_ms: 5_000,
            },
            tmp.path().to_path_buf(),
            JobKind::Run,
        );
        spec_503.proxy_override = Some(proxy_url.into());
        let (mut out_b, mut err_b) = (Vec::new(), Vec::new());
        let mut io = RemoteIO {
            stdout: &mut out_b,
            stderr: &mut err_b,
        };
        let err_503 = execute(&spec_503, &mut io, None).unwrap_err().to_string();
        assert!(err_503.contains("503"), "err_503={err_503}");
        assert!(
            err_503.contains("***") || err_503.contains(mask::MASK),
            "err_503={err_503}"
        );
        assert!(
            !err_503.contains("pxp-secret-678"),
            "proxy pass leaked: {err_503}"
        );
        assert!(!err_503.contains(token), "token leaked: {err_503}");

        // 4. PUT /bundle 失败后仍调用 DELETE 清理
        let (addr_put_err, rec_put_err) =
            spawn_mock_http(|req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/health") => MockReply::json(200, &ok_health_json()),
                ("POST", "/v1/jobs") => {
                    MockReply::json(200, &serde_json::json!({"jobId": "job-put-err"}))
                }
                ("PUT", "/v1/jobs/job-put-err/bundle") => {
                    MockReply::json(400, &serde_json::json!({"error": "bad bundle"}))
                }
                ("DELETE", "/v1/jobs/job-put-err") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                _ => MockReply::json(404, &serde_json::json!({"error": "unexpected"})),
            });
        let spec_put_err = RemoteExecSpec::new(
            RemoteTarget {
                addr: parse_addr(&addr_put_err).unwrap(),
                token: None,
                token_env: None,
                timeout_ms: 5_000,
            },
            tmp.path().to_path_buf(),
            JobKind::Run,
        );
        let (mut out_pe, mut err_pe) = (Vec::new(), Vec::new());
        let mut io_pe = RemoteIO {
            stdout: &mut out_pe,
            stderr: &mut err_pe,
        };
        assert!(execute(&spec_put_err, &mut io_pe, None).is_err());
        assert!(rec_put_err
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.method == "DELETE" && r.path == "/v1/jobs/job-put-err"));

        // 5. 流中断（无 Done 帧即结束）必须报错且仍调用 DELETE 清理
        let (addr_drop, rec_drop) =
            spawn_mock_http(|req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/health") => MockReply::json(200, &ok_health_json()),
                ("POST", "/v1/jobs") => {
                    MockReply::json(200, &serde_json::json!({"jobId": "job-drop-1"}))
                }
                ("PUT", "/v1/jobs/job-drop-1/bundle") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                ("POST", "/v1/jobs/job-drop-1/run") => {
                    let frame = StreamFrame::Stdout {
                        data_b64: base64::engine::general_purpose::STANDARD.encode(b"partial\n"),
                    };
                    let line = format!("{}\n", serde_json::to_string(&frame).unwrap());
                    // 不发 Done 也不发 chunked 结束块，直接断流
                    MockReply::chunked(vec![line.into_bytes()], 0)
                }
                ("DELETE", "/v1/jobs/job-drop-1") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                _ => MockReply::json(404, &serde_json::json!({"error": "unexpected"})),
            });
        let spec_drop = RemoteExecSpec::new(
            RemoteTarget {
                addr: parse_addr(&addr_drop).unwrap(),
                token: Some(token.into()),
                token_env: None,
                timeout_ms: 5_000,
            },
            tmp.path().to_path_buf(),
            JobKind::Run,
        );
        let (mut out_b2, mut err_b2) = (Vec::new(), Vec::new());
        let mut io2 = RemoteIO {
            stdout: &mut out_b2,
            stderr: &mut err_b2,
        };
        let err_drop = execute(&spec_drop, &mut io2, None).unwrap_err().to_string();
        assert!(
            err_drop.contains("结束") || err_drop.contains("中断"),
            "err_drop={err_drop}"
        );
        let reqs = rec_drop.lock().unwrap();
        assert!(
            reqs.iter()
                .any(|r| r.method == "DELETE" && r.path == "/v1/jobs/job-drop-1"),
            "expected DELETE cleanup on stream drop: {reqs:?}"
        );
    }

    #[test]
    fn streams_output_pulls_artifacts_updates_history_and_deletes_job() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(
            &root.join("codebaby.json"),
            r#"{"version":1,"defaultEnv":"dev"}"#,
        );
        write_file(
            &root.join("collections/01-ok.json"),
            r#"{"name":"01-ok","request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );

        // 先写一条本地历史，验证 compare 会基于本机既有历史计算 fixed
        let prev_meta = RunMeta {
            id: "1000-cli-1".into(),
            source: "cli".into(),
            command: "codebaby run collections".into(),
            env: "dev".into(),
            started_at_ms: 1000,
            finished_at_ms: 1010,
            ..Default::default()
        };
        let prev_case = CaseReport {
            file: "collections/01-ok.json".into(),
            name: "01-ok".into(),
            description: String::new(),
            tags: vec![],
            method: "GET".into(),
            url: "http://127.0.0.1".into(),
            protocol: Default::default(),
            status: 500,
            status_text: String::new(),
            duration_ms: 1,
            skipped: false,
            passed: false,
            error: None,
            curl: None,
            request: None,
            response: None,
            tests: vec![],
            logs: vec![],
            finished_at_ms: 1005,
        };
        history::save(
            root,
            &RunReport::from_cases(vec![prev_case], Some(prev_meta)),
        )
        .unwrap();

        let remote_id = "2000-cli-9";
        let remote_meta = RunMeta {
            id: remote_id.into(),
            source: "cli".into(),
            command: "codebaby run collections --local".into(),
            env: "dev".into(),
            started_at_ms: 2000,
            finished_at_ms: 2050,
            ..Default::default()
        };
        let remote_case = CaseReport {
            file: "collections/01-ok.json".into(),
            name: "01-ok".into(),
            description: String::new(),
            tags: vec![],
            method: "GET".into(),
            url: "http://127.0.0.1".into(),
            protocol: Default::default(),
            status: 200,
            status_text: String::new(),
            duration_ms: 2,
            skipped: false,
            passed: true,
            error: None,
            curl: None,
            request: None,
            response: None,
            tests: vec![],
            logs: vec![],
            finished_at_ms: 2040,
        };
        let remote_report = RunReport::from_cases(vec![remote_case], Some(remote_meta));
        let remote_report_bytes = serde_json::to_vec_pretty(&remote_report).unwrap();
        let artifact_gz = encode_gzip(&[
            BundleEntry {
                rel_path: format!(".codebaby/runs/{remote_id}.json"),
                executable: false,
                bytes: remote_report_bytes,
            },
            BundleEntry {
                rel_path: format!(".codebaby/runs/{remote_id}/collections/01-ok/01-step.jpg"),
                executable: false,
                bytes: b"JPEGDATA".to_vec(),
            },
            BundleEntry {
                rel_path: "report.html".into(),
                executable: false,
                bytes: b"<html>data:image/jpeg;base64,SlBFR0RBVEE=</html>".to_vec(),
            },
            BundleEntry {
                rel_path: format!("{REMOTE_OUTPUT_REL}/collections/01-ok.resp.json"),
                executable: false,
                bytes: b"{\"status\":200}".to_vec(),
            },
        ])
        .unwrap();

        let token = "srv-tok-secret-012345";
        let proxy_url = "http://pxu:pxp-secret-678@127.0.0.1:18888";
        let (addr, recorded) = spawn_mock_http(move |req| {
            assert_eq!(
                req.headers.get("authorization").map(String::as_str),
                Some("Bearer srv-tok-secret-012345")
            );
            assert_eq!(
                req.headers.get("x-codebaby-protocol").map(String::as_str),
                Some("1")
            );
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/health") => MockReply::json(200, &ok_health_json()),
                ("POST", "/v1/jobs") => {
                    let spec: RemoteJobSpec = serde_json::from_slice(&req.body).unwrap();
                    assert_eq!(spec.proxy_override.as_deref(), Some(proxy_url));
                    assert!(spec.has_output);
                    MockReply::json(200, &serde_json::json!({"jobId": "job-ok-1"}))
                }
                ("PUT", "/v1/jobs/job-ok-1/bundle") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                ("POST", "/v1/jobs/job-ok-1/run") => {
                    let f1 = serde_json::to_string(&StreamFrame::Stdout {
                        data_b64: base64::engine::general_purpose::STANDARD.encode(b"hello "),
                    })
                    .unwrap();
                    let f2 = serde_json::to_string(&StreamFrame::Heartbeat { ts_ms: 1 }).unwrap();
                    let f3 = serde_json::to_string(&StreamFrame::Stdout {
                        data_b64: base64::engine::general_purpose::STANDARD.encode(b"world\n"),
                    })
                    .unwrap();
                    let f4 = serde_json::to_string(&StreamFrame::Stderr {
                        data_b64: base64::engine::general_purpose::STANDARD.encode(b"warn line\n"),
                    })
                    .unwrap();
                    let f5 = serde_json::to_string(&StreamFrame::Done {
                        exit_code: 1,
                        cancelled: false,
                        has_history: true,
                        history_id: Some(remote_id.into()),
                        has_html_report: true,
                        has_output_dir: true,
                    })
                    .unwrap();
                    // 故意把前两帧拼在同一个 chunk，第3帧拆分在两个 chunk 中，测 NDJSON 分片缓冲
                    let c1 = format!("{f1}\n{f2}\n").into_bytes();
                    let f3_line = format!("{f3}\n");
                    let (c2a, c2b) = f3_line.as_bytes().split_at(10);
                    let c3 = format!("{f4}\n{f5}\n").into_bytes();
                    MockReply::chunked(vec![c1, c2a.to_vec(), c2b.to_vec(), c3], 0)
                }
                ("GET", "/v1/jobs/job-ok-1/artifacts") => {
                    MockReply::bytes(200, MIME_BUNDLE, artifact_gz.clone())
                }
                ("DELETE", "/v1/jobs/job-ok-1") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                _ => MockReply::json(404, &serde_json::json!({"error": "unknown"})),
            }
        });

        let out_dir = tmp.path().join("local-out");
        let html_path = tmp.path().join("local-report.html");
        let mut spec = RemoteExecSpec::new(
            RemoteTarget {
                addr: parse_addr(&addr).unwrap(),
                token: Some(token.into()),
                token_env: None,
                timeout_ms: 5_000,
            },
            root.to_path_buf(),
            JobKind::Run,
        );
        spec.report = Some("html".into());
        spec.output_dir = Some(out_dir.clone());
        spec.html_report_path = Some(html_path.clone());
        spec.proxy_override = Some(proxy_url.into());

        let (mut out_buf, mut err_buf) = (Vec::new(), Vec::new());
        let mut io = RemoteIO {
            stdout: &mut out_buf,
            stderr: &mut err_buf,
        };
        let code = execute(&spec, &mut io, None).unwrap();
        assert_eq!(code, 1);
        assert_eq!(String::from_utf8_lossy(&out_buf), "hello world\n");
        assert_eq!(String::from_utf8_lossy(&err_buf), "warn line\n");

        // 1. 验证 `-o` 输出落盘
        assert_eq!(
            std::fs::read_to_string(out_dir.join("collections/01-ok.resp.json")).unwrap(),
            "{\"status\":200}"
        );
        // 2. 验证 `./report.html` 落盘
        assert!(std::fs::read_to_string(&html_path)
            .unwrap()
            .contains("data:image/jpeg;base64,"));
        // 3. 验证 `.codebaby/runs/<id>.json` 与截图复制及 metadata 丰富
        let saved = history::find(root, remote_id).unwrap();
        let meta = saved.meta.as_ref().unwrap();
        assert_eq!(meta.remote.as_deref(), Some(addr.as_str()));
        assert!(!meta.command.contains("pxp-secret-678"));
        assert!(!meta.command.contains(token));
        assert!(meta.command.contains("***") || meta.command.contains(mask::MASK));
        assert!(meta.command.contains("--remote"));
        let cmp = saved.compare.as_ref().unwrap();
        assert_eq!(cmp.fixed.len(), 1);
        assert_eq!(cmp.fixed[0].file, "collections/01-ok.json");
        assert_eq!(
            std::fs::read(root.join(format!(
                ".codebaby/runs/{remote_id}/collections/01-ok/01-step.jpg"
            )))
            .unwrap(),
            b"JPEGDATA"
        );
        // 4. 验证 DELETE 收尾调用
        let reqs = recorded.lock().unwrap();
        assert!(reqs
            .iter()
            .any(|r| r.method == "DELETE" && r.path == "/v1/jobs/job-ok-1"));
    }

    #[test]
    fn no_history_skips_local_history_while_still_pulling_html_report() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(&root.join("codebaby.json"), r#"{"version":1}"#);
        write_file(
            &root.join("collections/a.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );

        let artifact_gz = encode_gzip(&[
            BundleEntry {
                rel_path: ".codebaby/runs/999-cli-1.json".into(),
                executable: false,
                bytes: b"{}".to_vec(),
            },
            BundleEntry {
                rel_path: "report.html".into(),
                executable: false,
                bytes: b"<html>ok</html>".to_vec(),
            },
        ])
        .unwrap();

        let (addr, _) =
            spawn_mock_http(move |req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/health") => MockReply::json(200, &ok_health_json()),
                ("POST", "/v1/jobs") => {
                    MockReply::json(200, &serde_json::json!({"jobId": "job-nh-1"}))
                }
                ("PUT", "/v1/jobs/job-nh-1/bundle") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                ("POST", "/v1/jobs/job-nh-1/run") => {
                    let done = serde_json::to_string(&StreamFrame::Done {
                        exit_code: 0,
                        cancelled: false,
                        has_history: true,
                        history_id: Some("999-cli-1".into()),
                        has_html_report: true,
                        has_output_dir: false,
                    })
                    .unwrap();
                    MockReply::chunked(vec![format!("{done}\n").into_bytes()], 0)
                }
                ("GET", "/v1/jobs/job-nh-1/artifacts") => {
                    MockReply::bytes(200, MIME_BUNDLE, artifact_gz.clone())
                }
                ("DELETE", "/v1/jobs/job-nh-1") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                _ => MockReply::json(404, &serde_json::json!({"error": "unknown"})),
            });

        let html_path = root.join("out.html");
        let mut spec = RemoteExecSpec::new(
            RemoteTarget {
                addr: parse_addr(&addr).unwrap(),
                token: None,
                token_env: None,
                timeout_ms: 5_000,
            },
            root.to_path_buf(),
            JobKind::Run,
        );
        spec.no_history = true;
        spec.report = Some("html".into());
        spec.html_report_path = Some(html_path.clone());

        let (mut out_b, mut err_b) = (Vec::new(), Vec::new());
        let mut io = RemoteIO {
            stdout: &mut out_b,
            stderr: &mut err_b,
        };
        assert_eq!(execute(&spec, &mut io, None).unwrap(), 0);
        assert!(history::list(root).is_empty());
        assert_eq!(
            std::fs::read_to_string(&html_path).unwrap(),
            "<html>ok</html>"
        );
    }

    #[test]
    fn failed_with_no_history_returns_zero_without_connecting() {
        let tmp = tempfile::tempdir().unwrap();
        write_file(&tmp.path().join("codebaby.json"), r#"{"version":1}"#);
        write_file(
            &tmp.path().join("collections/a.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );
        // 不可达端口：若连远端必定失败
        let mut spec = RemoteExecSpec::new(
            RemoteTarget {
                addr: parse_addr("127.0.0.1:1").unwrap(),
                token: None,
                token_env: None,
                timeout_ms: 500,
            },
            tmp.path().to_path_buf(),
            JobKind::Run,
        );
        spec.failed = true;

        let (mut out_b, mut err_b) = (Vec::new(), Vec::new());
        let mut io = RemoteIO {
            stdout: &mut out_b,
            stderr: &mut err_b,
        };
        let code = execute(&spec, &mut io, None).unwrap();
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&out_b).contains("没有最近失败"));
    }

    #[test]
    fn cancel_during_run_sends_cancel_and_delete_within_budget() {
        let tmp = tempfile::tempdir().unwrap();
        write_file(&tmp.path().join("codebaby.json"), r#"{"version":1}"#);
        write_file(
            &tmp.path().join("collections/a.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );

        let (addr, recorded) =
            spawn_mock_http(|req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/health") => MockReply::json(200, &ok_health_json()),
                ("POST", "/v1/jobs") => {
                    MockReply::json(200, &serde_json::json!({"jobId": "job-can-1"}))
                }
                ("PUT", "/v1/jobs/job-can-1/bundle") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                ("POST", "/v1/jobs/job-can-1/run") => MockReply::chunked(vec![], 5_000),
                ("POST", "/v1/jobs/job-can-1/cancel") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                ("DELETE", "/v1/jobs/job-can-1") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                _ => MockReply::json(404, &serde_json::json!({"error": "unexpected"})),
            });

        let spec = RemoteExecSpec::new(
            RemoteTarget {
                addr: parse_addr(&addr).unwrap(),
                token: None,
                token_env: None,
                timeout_ms: 5_000,
            },
            tmp.path().to_path_buf(),
            JobKind::Run,
        );
        let cancel = CancelToken::new();
        let cancel_bg = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel_bg.cancel();
        });

        let started = Instant::now();
        let (mut out_b, mut err_b) = (Vec::new(), Vec::new());
        let mut io = RemoteIO {
            stdout: &mut out_b,
            stderr: &mut err_b,
        };
        let code = execute(&spec, &mut io, Some(cancel)).unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(1_500),
            "elapsed={elapsed:?}"
        );
        assert!(code >= 128, "code={code}");

        let reqs = recorded.lock().unwrap();
        assert!(reqs
            .iter()
            .any(|r| r.method == "POST" && r.path == "/v1/jobs/job-can-1/cancel"));
        assert!(reqs
            .iter()
            .any(|r| r.method == "DELETE" && r.path == "/v1/jobs/job-can-1"));
    }

    #[test]
    fn control_plane_bypasses_business_proxy_env() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_http = std::env::var_os("HTTP_PROXY");
        let old_https = std::env::var_os("HTTPS_PROXY");
        let old_all = std::env::var_os("ALL_PROXY");
        let old_cb = std::env::var_os(proxy::ENV_OVERRIDE);

        // 指向不可达代理端口；若控制通道走代理必定失败
        std::env::set_var("HTTP_PROXY", "http://127.0.0.1:1");
        std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:1");
        std::env::set_var("ALL_PROXY", "socks5://127.0.0.1:1");
        std::env::set_var(proxy::ENV_OVERRIDE, "http://pxu:pxp-secret@127.0.0.1:1");

        let (addr, _) = spawn_mock_http(|req| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/health") => MockReply::json(200, &ok_health_json()),
            _ => MockReply::json(404, &serde_json::json!({"error": "not found"})),
        });
        let target = RemoteTarget {
            addr: parse_addr(&addr).unwrap(),
            token: None,
            token_env: None,
            timeout_ms: 5_000,
        };
        let res = check_health(&target);

        match old_http {
            Some(v) => std::env::set_var("HTTP_PROXY", v),
            None => std::env::remove_var("HTTP_PROXY"),
        }
        match old_https {
            Some(v) => std::env::set_var("HTTPS_PROXY", v),
            None => std::env::remove_var("HTTPS_PROXY"),
        }
        match old_all {
            Some(v) => std::env::set_var("ALL_PROXY", v),
            None => std::env::remove_var("ALL_PROXY"),
        }
        match old_cb {
            Some(v) => std::env::set_var(proxy::ENV_OVERRIDE, v),
            None => std::env::remove_var(proxy::ENV_OVERRIDE),
        }

        assert!(res.unwrap().ok);
    }

    #[test]
    fn redacts_credentialed_urls_adjacent_to_multibyte_utf8_without_panic() {
        let target = RemoteTarget {
            addr: parse_addr("127.0.0.1:17420").unwrap(),
            token: Some("srv-tok-secret-012345".into()),
            token_env: None,
            timeout_ms: 5_000,
        };
        let proxy_url = "http://pxu:pxp-secret-678@127.0.0.1:18888";

        for raw in [
            format!("错误：{proxy_url}"),
            format!("（{proxy_url}）"),
            "错误：token=srv-tok-secret-012345，代理=（http://pxu:other-secret-999@127.0.0.1:18888）"
                .to_string(),
        ] {
            let redacted = redact_str(&raw, &target, Some(proxy_url));
            // 肯定断言（R-214a）
            assert!(
                redacted.contains("***") || redacted.contains(mask::MASK),
                "expected redaction marker in: {redacted}"
            );
            // 否定断言（R-214a）
            assert!(!redacted.contains("pxp-secret-678"), "leaked in: {redacted}");
            assert!(!redacted.contains("other-secret-999"), "leaked in: {redacted}");
            assert!(!redacted.contains("srv-tok-secret-012345"), "leaked in: {redacted}");
        }

        // 端到端 mock 校验服务端错误体含中文紧邻带凭据 URL 时不 panic 且仍执行 DELETE 清理
        let tmp = tempfile::tempdir().unwrap();
        write_file(&tmp.path().join("codebaby.json"), r#"{"version":1}"#);
        write_file(
            &tmp.path().join("collections/a.json"),
            r#"{"request":{"method":"GET","url":"http://127.0.0.1"}}"#,
        );
        let (addr, recorded) =
            spawn_mock_http(move |req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/health") => MockReply::json(200, &ok_health_json()),
                ("POST", "/v1/jobs") => {
                    MockReply::json(200, &serde_json::json!({"jobId": "job-utf8-1"}))
                }
                ("PUT", "/v1/jobs/job-utf8-1/bundle") => MockReply::json(
                    400,
                    &serde_json::json!({
                        "error": "错误：（http://pxu:inline-pass-999@127.0.0.1:18888）不可达"
                    }),
                ),
                ("DELETE", "/v1/jobs/job-utf8-1") => {
                    MockReply::json(200, &serde_json::json!({"ok": true}))
                }
                _ => MockReply::json(404, &serde_json::json!({"error": "unexpected"})),
            });
        let spec = RemoteExecSpec::new(
            RemoteTarget {
                addr: parse_addr(&addr).unwrap(),
                token: Some("srv-tok-secret-012345".into()),
                token_env: None,
                timeout_ms: 5_000,
            },
            tmp.path().to_path_buf(),
            JobKind::Run,
        );
        let (mut out_b, mut err_b) = (Vec::new(), Vec::new());
        let mut io = RemoteIO {
            stdout: &mut out_b,
            stderr: &mut err_b,
        };
        let err = execute(&spec, &mut io, None).unwrap_err().to_string();
        assert!(err.contains("***"), "err={err}");
        assert!(!err.contains("inline-pass-999"), "err={err}");
        assert!(recorded
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.method == "DELETE" && r.path == "/v1/jobs/job-utf8-1"));
    }
}
