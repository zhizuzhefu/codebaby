//! 远端 Runner HTTP/1.1 服务端（`codebaby serve`）。

use super::bundle::{decode_gzip_to_dir, encode_from_paths};
use super::{
    constant_time_eq, validate_rel_path, Capabilities, CreateJobResponse, ErrorBody,
    HealthResponse, JobKind, RemoteJobSpec, StreamFrame, DEFAULT_MAX_BUNDLE_MB, DEFAULT_MAX_JOBS,
    DEFAULT_PORT, ENV_SERVE_LISTEN, ENV_TOKEN, HEADER_PROTOCOL, MIME_BUNDLE, PROTOCOL_VERSION,
    REMOTE_OUTPUT_REL,
};
use crate::engine::exec::{
    exit_code as process_exit_code, has_exited, kill_tree, signal_tree, EXEC_DRAIN_GRACE_MS,
};
use crate::runner::CancelToken;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use bytes::Bytes;
use http::{HeaderMap, Method, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use walkdir::WalkDir;

const MAX_SPEC_BODY_BYTES: usize = 1024 * 1024;
const MAX_EMPTY_BODY_BYTES: usize = 64 * 1024;
const DEFAULT_STALE_JOB_TTL: Duration = Duration::from_secs(30);
const DEFAULT_FINISHED_JOB_TTL: Duration = Duration::from_secs(60);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const CANCEL_GRACE: Duration = Duration::from_millis(150);
const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_millis(900);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

type BoxBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

/// `codebaby serve` 启动配置
#[derive(Clone)]
pub struct ServeConfig {
    pub listen: String,
    pub token: Option<String>,
    pub no_auth: bool,
    pub work_dir: Option<PathBuf>,
    pub max_jobs: usize,
    pub max_bundle_mb: u64,
    /// 测试覆盖 worker 可执行文件（生产环境留空，使用 `std::env::current_exe()`）
    pub worker_exe: Option<PathBuf>,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            listen: format!("127.0.0.1:{DEFAULT_PORT}"),
            token: None,
            no_auth: false,
            work_dir: None,
            max_jobs: DEFAULT_MAX_JOBS,
            max_bundle_mb: DEFAULT_MAX_BUNDLE_MB,
            worker_exe: None,
        }
    }
}

impl fmt::Debug for ServeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServeConfig")
            .field("listen", &self.listen)
            .field("token", &self.token.as_ref().map(|_| "****"))
            .field("no_auth", &self.no_auth)
            .field("work_dir", &self.work_dir)
            .field("max_jobs", &self.max_jobs)
            .field("max_bundle_mb", &self.max_bundle_mb)
            .field("worker_exe", &self.worker_exe)
            .finish()
    }
}

/// 服务端监听就绪后的状态信息（不含敏感凭据）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServeInfo {
    pub listen_addr: String,
    pub port: u16,
    pub work_dir: PathBuf,
    pub max_jobs: usize,
    pub max_bundle_mb: u64,
    pub auth_required: bool,
    pub capabilities: Capabilities,
}

/// 探测本机可执行协议与工具链能力
pub fn probe_capabilities() -> Capabilities {
    Capabilities {
        http: true,
        grpc: true,
        ws: true,
        exec: true,
        vnc: true,
        web: crate::engine::web::find_browser(None).is_ok(),
        android: crate::engine::android::find_adb(None).is_ok(),
        desktop: cfg!(target_os = "macos")
            && crate::engine::desktop::AgentDesktop::from_config(&Default::default()).is_ok(),
    }
}

enum JobState {
    Created,
    Uploading,
    Bundled,
    Running {
        cancel: CancelToken,
        done: watch::Receiver<bool>,
    },
    Finished,
}

struct JobEntry {
    spec: RemoteJobSpec,
    job_dir: PathBuf,
    workspace_dir: PathBuf,
    state: JobState,
    updated_at: Instant,
}

impl JobEntry {
    fn holds_slot(&self) -> bool {
        !matches!(self.state, JobState::Finished)
    }
}

struct ServerState {
    token: Option<String>,
    work_dir: PathBuf,
    owns_work_dir: bool,
    max_jobs: usize,
    max_bundle_bytes: u64,
    worker_exe: PathBuf,
    server_cancel: CancelToken,
    job_seq: AtomicU64,
    jobs: AsyncMutex<HashMap<String, JobEntry>>,
    tracked_dirs: Mutex<Vec<PathBuf>>,
    stale_ttl: Duration,
    finished_ttl: Duration,
}

impl ServerState {
    fn track_dir(&self, dir: &Path) {
        let mut dirs = self.tracked_dirs.lock().unwrap_or_else(|e| e.into_inner());
        if !dirs.iter().any(|d| d == dir) {
            dirs.push(dir.to_path_buf());
        }
    }

    fn untrack_dir(&self, dir: &Path) {
        let mut dirs = self.tracked_dirs.lock().unwrap_or_else(|e| e.into_inner());
        dirs.retain(|d| d != dir);
    }

    fn remove_job_dir(&self, dir: &Path) {
        if dir.exists() {
            let _ = std::fs::remove_dir_all(dir);
        }
        self.untrack_dir(dir);
    }

    async fn active_job_count(&self) -> usize {
        let jobs = self.jobs.lock().await;
        jobs.values().filter(|j| j.holds_slot()).count()
    }

    async fn expire_stale(&self) {
        let now = Instant::now();
        let mut dirs_to_remove = Vec::new();
        {
            let mut jobs = self.jobs.lock().await;
            let expired_ids: Vec<String> = jobs
                .iter()
                .filter_map(|(id, job)| {
                    let expired = match &job.state {
                        JobState::Created | JobState::Bundled => {
                            now.duration_since(job.updated_at) >= self.stale_ttl
                        }
                        JobState::Finished => {
                            now.duration_since(job.updated_at) >= self.finished_ttl
                        }
                        JobState::Uploading | JobState::Running { .. } => false,
                    };
                    expired.then(|| id.clone())
                })
                .collect();
            for id in expired_ids {
                if let Some(job) = jobs.remove(&id) {
                    dirs_to_remove.push(job.job_dir);
                }
            }
        }
        for dir in dirs_to_remove {
            self.remove_job_dir(&dir);
        }
    }

    async fn shutdown_all(&self) {
        let mut running_waits = Vec::new();
        let mut dirs_to_remove = Vec::new();
        {
            let mut jobs = self.jobs.lock().await;
            let keys: Vec<String> = jobs.keys().cloned().collect();
            for id in keys {
                if let Some(job) = jobs.get(&id) {
                    if let JobState::Running { cancel, done } = &job.state {
                        cancel.cancel();
                        running_waits.push(done.clone());
                        continue;
                    }
                }
                if let Some(job) = jobs.remove(&id) {
                    dirs_to_remove.push(job.job_dir);
                }
            }
        }
        futures_util::future::join_all(running_waits.into_iter().map(wait_job_done)).await;
        {
            let mut jobs = self.jobs.lock().await;
            for (_, job) in jobs.drain() {
                dirs_to_remove.push(job.job_dir);
            }
        }
        for dir in dirs_to_remove {
            self.remove_job_dir(&dir);
        }
        let remaining: Vec<PathBuf> = {
            let mut dirs = self.tracked_dirs.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *dirs)
        };
        for dir in remaining {
            if dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        if self.owns_work_dir && self.work_dir.exists() {
            let _ = std::fs::remove_dir_all(&self.work_dir);
        }
    }
}

impl Drop for ServerState {
    fn drop(&mut self) {
        let dirs = self
            .tracked_dirs
            .get_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        for dir in dirs {
            if dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        if self.owns_work_dir && self.work_dir.exists() {
            let _ = std::fs::remove_dir_all(&self.work_dir);
        }
    }
}

/// 启动 HTTP/1.1 远端执行服务端，直至 `cancel` 触发或发生不可恢复错误。
pub fn serve<F>(cfg: ServeConfig, on_ready: F, cancel: Option<CancelToken>) -> Result<()>
where
    F: FnOnce(&ServeInfo) + Send,
{
    let token = if cfg.no_auth {
        None
    } else {
        let tok = cfg
            .token
            .as_deref()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "未配置认证 Token：请传入 --token / --token-env 或设置 {ENV_TOKEN}，或显式传入 --no-auth 允许免密监听"
                )
            })?;
        if tok.chars().any(|c| c.is_control()) {
            bail!("认证 Token 不能包含控制字符");
        }
        Some(tok.to_string())
    };
    if cfg.max_jobs == 0 {
        bail!("max_jobs 必须大于 0");
    }
    if cfg.max_bundle_mb == 0 {
        bail!("max_bundle_mb 必须大于 0");
    }
    let max_bundle_bytes = cfg
        .max_bundle_mb
        .checked_mul(1024 * 1024)
        .ok_or_else(|| anyhow!("max_bundle_mb 数值过大"))?;

    let worker_exe = match cfg.worker_exe {
        Some(p) => p,
        None => std::env::current_exe().context("定位当前 codebaby 可执行文件失败")?,
    };

    let (work_dir, owns_work_dir) = match cfg.work_dir {
        Some(d) => {
            std::fs::create_dir_all(&d)
                .with_context(|| format!("创建工作目录失败: {}", d.display()))?;
            (d, false)
        }
        None => {
            let d = std::env::temp_dir().join(format!(
                "codebaby-serve-{}-{}",
                std::process::id(),
                now_ms()
            ));
            std::fs::create_dir_all(&d)
                .with_context(|| format!("创建临时工作目录失败: {}", d.display()))?;
            (d, true)
        }
    };

    let server_cancel = cancel.unwrap_or_default();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建服务端 async 运行时失败")?;

    rt.block_on(async move {
        let listener = TcpListener::bind(&cfg.listen)
            .await
            .with_context(|| format!("监听地址 {} 失败", cfg.listen))?;
        let local_addr: SocketAddr = listener.local_addr().context("获取实际监听地址失败")?;
        let capabilities = probe_capabilities();

        let state = Arc::new(ServerState {
            token,
            work_dir: work_dir.clone(),
            owns_work_dir,
            max_jobs: cfg.max_jobs,
            max_bundle_bytes,
            worker_exe,
            server_cancel: server_cancel.clone(),
            job_seq: AtomicU64::new(1),
            jobs: AsyncMutex::new(HashMap::new()),
            tracked_dirs: Mutex::new(Vec::new()),
            stale_ttl: DEFAULT_STALE_JOB_TTL,
            finished_ttl: DEFAULT_FINISHED_JOB_TTL,
        });

        let info = ServeInfo {
            listen_addr: local_addr.to_string(),
            port: local_addr.port(),
            work_dir,
            max_jobs: cfg.max_jobs,
            max_bundle_mb: cfg.max_bundle_mb,
            auth_required: !cfg.no_auth,
            capabilities,
        };
        on_ready(&info);

        let reaper_state = state.clone();
        let reaper_cancel = server_cancel.clone();
        let reaper = tokio::spawn(async move {
            while !reaper_cancel.is_cancelled() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if reaper_cancel.is_cancelled() {
                    break;
                }
                reaper_state.expire_stale().await;
            }
        });

        loop {
            tokio::select! {
                _ = wait_cancelled(&server_cancel) => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let st = state.clone();
                            tokio::spawn(async move {
                                let io = TokioIo::new(stream);
                                let svc = service_fn(move |req| handle_request(st.clone(), req));
                                let _ = hyper::server::conn::http1::Builder::new()
                                    .keep_alive(true)
                                    .serve_connection(io, svc)
                                    .await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
        }

        reaper.abort();
        state.shutdown_all().await;
        Ok(())
    })
}

async fn wait_cancelled(token: &CancelToken) {
    while !token.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn handle_request(
    state: Arc<ServerState>,
    req: http::Request<Incoming>,
) -> std::result::Result<Response<BoxBody>, Infallible> {
    let resp = dispatch(state, req).await;
    Ok(resp)
}

async fn dispatch(state: Arc<ServerState>, req: http::Request<Incoming>) -> Response<BoxBody> {
    if !authorize(state.token.as_deref(), req.headers()) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "未授权：缺少或无效的 Bearer Token",
        );
    }

    if let Err(resp) = check_protocol_header(req.headers()) {
        return *resp;
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let trimmed = path.trim_end_matches('/');

    if trimmed == "/v1/health" {
        return match method {
            Method::GET => handle_health(&state).await,
            _ => method_not_allowed(),
        };
    }

    if trimmed == "/v1/jobs" {
        return match method {
            Method::POST => handle_create_job(&state, req).await,
            _ => method_not_allowed(),
        };
    }

    if let Some(rest) = trimmed.strip_prefix("/v1/jobs/") {
        if let Some((id, action)) = rest.split_once('/') {
            if !is_valid_job_id(id) {
                return json_error(StatusCode::NOT_FOUND, "not_found", "任务不存在");
            }
            return match (method, action) {
                (Method::PUT, "bundle") => handle_upload_bundle(&state, id, req).await,
                (Method::POST, "run") => handle_run_job(&state, id, req).await,
                (Method::GET, "artifacts") => handle_get_artifacts(&state, id).await,
                (Method::POST, "cancel") => handle_cancel_job(&state, id).await,
                (_, "bundle" | "run" | "artifacts" | "cancel") => method_not_allowed(),
                _ => json_error(StatusCode::NOT_FOUND, "not_found", "接口不存在"),
            };
        }

        if !is_valid_job_id(rest) {
            return json_error(StatusCode::NOT_FOUND, "not_found", "任务不存在");
        }
        return match method {
            Method::DELETE => handle_delete_job(&state, rest).await,
            _ => method_not_allowed(),
        };
    }

    json_error(StatusCode::NOT_FOUND, "not_found", "接口不存在")
}

fn authorize(expected: Option<&str>, headers: &HeaderMap) -> bool {
    let Some(expected_tok) = expected else {
        return true;
    };
    let Some(raw) = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some((scheme, provided)) = raw.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    constant_time_eq(provided.as_bytes(), expected_tok.as_bytes())
}

fn check_protocol_header(headers: &HeaderMap) -> std::result::Result<(), Box<Response<BoxBody>>> {
    let Some(val) = headers.get(HEADER_PROTOCOL) else {
        return Ok(());
    };
    let Ok(s) = val.to_str() else {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "protocol_mismatch",
            "非法的协议头",
        )));
    };
    if s.trim() != PROTOCOL_VERSION.to_string() {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "protocol_mismatch",
            format!("不支持的协议版本 `{s}`，服务端支持 v{PROTOCOL_VERSION}"),
        )));
    }
    Ok(())
}

fn is_valid_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn handle_health(state: &ServerState) -> Response<BoxBody> {
    let active_jobs = state.active_job_count().await;
    let body = HealthResponse {
        ok: true,
        protocol: PROTOCOL_VERSION,
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        active_jobs,
        max_jobs: state.max_jobs,
        capabilities: probe_capabilities(),
    };
    json_response(StatusCode::OK, &body)
}

async fn handle_create_job(state: &ServerState, req: http::Request<Incoming>) -> Response<BoxBody> {
    let body = match read_limited_body(req.into_body(), MAX_SPEC_BODY_BYTES).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let spec: RemoteJobSpec = match serde_json::from_slice(&body) {
        Ok(s) => s,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_spec",
                format!("解析任务描述失败: {e}"),
            );
        }
    };
    if spec.protocol != PROTOCOL_VERSION {
        return json_error(
            StatusCode::BAD_REQUEST,
            "protocol_mismatch",
            format!(
                "协议版本不匹配（期望 {PROTOCOL_VERSION}，收到 {}）",
                spec.protocol
            ),
        );
    }
    if let Err(e) = validate_job_spec(&spec) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_spec",
            format!("任务参数非法: {e}"),
        );
    }

    let mut jobs = state.jobs.lock().await;
    let active = jobs.values().filter(|j| j.holds_slot()).count();
    if active >= state.max_jobs {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_busy",
            format!(
                "服务端并发槽位已满（active={active}, max={}）",
                state.max_jobs
            ),
        );
    }

    let seq = state.job_seq.fetch_add(1, Ordering::Relaxed);
    let job_id = format!("{}-{}-{seq}", now_ms(), std::process::id());
    let job_dir = state.work_dir.join(format!("job-{job_id}"));
    let workspace_dir = job_dir.join("project");
    jobs.insert(
        job_id.clone(),
        JobEntry {
            spec,
            job_dir,
            workspace_dir,
            state: JobState::Created,
            updated_at: Instant::now(),
        },
    );

    json_response(StatusCode::CREATED, &CreateJobResponse { job_id })
}

async fn handle_upload_bundle(
    state: &ServerState,
    id: &str,
    req: http::Request<Incoming>,
) -> Response<BoxBody> {
    if let Some(len) = req
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
    {
        if len > state.max_bundle_bytes {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "bundle_too_large",
                format!(
                    "依赖归档超过服务端大小上限（{} MB）",
                    state.max_bundle_bytes / (1024 * 1024)
                ),
            );
        }
    }

    let (job_dir, workspace_dir) = {
        let mut jobs = state.jobs.lock().await;
        let Some(job) = jobs.get_mut(id) else {
            return json_error(StatusCode::NOT_FOUND, "not_found", "任务不存在");
        };
        if !matches!(job.state, JobState::Created) {
            return json_error(
                StatusCode::CONFLICT,
                "invalid_state",
                "当前任务状态不允许上传依赖包",
            );
        }
        job.state = JobState::Uploading;
        job.updated_at = Instant::now();
        (job.job_dir.clone(), job.workspace_dir.clone())
    };

    let limit = usize::try_from(state.max_bundle_bytes).unwrap_or(usize::MAX);
    let bytes = match read_limited_body(req.into_body(), limit).await {
        Ok(b) => b,
        Err(resp) => {
            let mut jobs = state.jobs.lock().await;
            jobs.remove(id);
            drop(jobs);
            state.remove_job_dir(&job_dir);
            return *resp;
        }
    };

    state.track_dir(&job_dir);
    let max_bytes = state.max_bundle_bytes;
    let ws = workspace_dir.clone();
    let unpack = tokio::task::spawn_blocking(move || decode_gzip_to_dir(&bytes, &ws, max_bytes))
        .await
        .map_err(|e| anyhow!("解压任务调度异常: {e}"))
        .and_then(|r| r);

    match unpack {
        Ok(stats) => {
            let mut jobs = state.jobs.lock().await;
            let Some(job) = jobs.get_mut(id) else {
                drop(jobs);
                state.remove_job_dir(&job_dir);
                return json_error(StatusCode::NOT_FOUND, "not_found", "任务已取消或过期");
            };
            if !matches!(job.state, JobState::Uploading) {
                return json_error(StatusCode::CONFLICT, "invalid_state", "任务状态已变更");
            }
            job.state = JobState::Bundled;
            job.updated_at = Instant::now();
            json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "ok": true,
                    "files": stats.files,
                    "totalBytes": stats.total_bytes,
                }),
            )
        }
        Err(e) => {
            let mut jobs = state.jobs.lock().await;
            jobs.remove(id);
            drop(jobs);
            state.remove_job_dir(&job_dir);
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_bundle",
                format!("归档解包失败: {e:#}"),
            )
        }
    }
}

async fn handle_run_job(
    state: &Arc<ServerState>,
    id: &str,
    req: http::Request<Incoming>,
) -> Response<BoxBody> {
    if let Err(resp) = read_limited_body(req.into_body(), MAX_EMPTY_BODY_BYTES).await {
        return *resp;
    }

    let job_cancel = CancelToken::new();
    let (done_tx, done_rx) = watch::channel(false);
    let (spec, job_dir, workspace_dir) = {
        let mut jobs = state.jobs.lock().await;
        let Some(job) = jobs.get_mut(id) else {
            return json_error(StatusCode::NOT_FOUND, "not_found", "任务不存在");
        };
        if !matches!(job.state, JobState::Bundled) {
            return json_error(
                StatusCode::CONFLICT,
                "invalid_state",
                "任务尚未上传依赖包或已开始执行",
            );
        }
        job.state = JobState::Running {
            cancel: job_cancel.clone(),
            done: done_rx,
        };
        job.updated_at = Instant::now();
        (
            job.spec.clone(),
            job.job_dir.clone(),
            job.workspace_dir.clone(),
        )
    };

    let args = match build_worker_args(&spec) {
        Ok(a) => a,
        Err(e) => {
            let mut jobs = state.jobs.lock().await;
            jobs.remove(id);
            drop(jobs);
            state.remove_job_dir(&job_dir);
            let _ = done_tx.send(true);
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_spec",
                format!("构建执行参数失败: {e}"),
            );
        }
    };

    let mut cmd = Command::new(&state.worker_exe);
    cmd.args(&args)
        .current_dir(&workspace_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove(ENV_TOKEN)
        .env_remove(ENV_SERVE_LISTEN)
        .env_remove(crate::engine::proxy::ENV_OVERRIDE);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let mut jobs = state.jobs.lock().await;
            jobs.remove(id);
            drop(jobs);
            state.remove_job_dir(&job_dir);
            let _ = done_tx.send(true);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "spawn_failed",
                format!("启动远端执行子进程失败: {e}"),
            );
        }
    };

    let (tx, rx) = mpsc::channel::<Bytes>(64);
    let st = state.clone();
    let job_id = id.to_string();
    let handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        run_worker_and_stream(
            st,
            &handle,
            &job_id,
            &job_dir,
            &workspace_dir,
            &spec,
            child,
            tx,
            job_cancel,
            done_tx,
        );
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "application/x-ndjson")
        .header(HEADER_PROTOCOL, PROTOCOL_VERSION.to_string())
        .body(ChannelBody { rx }.boxed())
        .unwrap()
}

async fn handle_get_artifacts(state: &ServerState, id: &str) -> Response<BoxBody> {
    let workspace_dir = {
        let jobs = state.jobs.lock().await;
        let Some(job) = jobs.get(id) else {
            return json_error(StatusCode::NOT_FOUND, "not_found", "任务不存在");
        };
        if !matches!(job.state, JobState::Finished) {
            return json_error(
                StatusCode::CONFLICT,
                "invalid_state",
                "任务尚未执行完成，无法拉取产物",
            );
        }
        job.workspace_dir.clone()
    };

    let max_bytes = state.max_bundle_bytes;
    let packed = tokio::task::spawn_blocking(move || {
        collect_and_encode_artifacts(&workspace_dir, max_bytes)
    })
    .await
    .map_err(|e| anyhow!("打包产物任务异常: {e}"))
    .and_then(|r| r);

    match packed {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, MIME_BUNDLE)
            .header(HEADER_PROTOCOL, PROTOCOL_VERSION.to_string())
            .body(Full::new(Bytes::from(bytes)).boxed())
            .unwrap(),
        Err(e) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "artifacts_failed",
            format!("打包远端产物失败: {e:#}"),
        ),
    }
}

async fn wait_job_done(mut done: watch::Receiver<bool>) {
    let _ = tokio::time::timeout(CANCEL_WAIT_TIMEOUT, done.wait_for(|&v| v)).await;
}

async fn cancel_or_cleanup_job(
    state: &ServerState,
    id: &str,
    remove_after_wait: bool,
) -> std::result::Result<(), Box<Response<BoxBody>>> {
    let wait_done = {
        let mut jobs = state.jobs.lock().await;
        let Some(job) = jobs.get(id) else {
            return Err(Box::new(json_error(
                StatusCode::NOT_FOUND,
                "not_found",
                "任务不存在",
            )));
        };
        match &job.state {
            JobState::Running { cancel, done } => {
                cancel.cancel();
                Some(done.clone())
            }
            JobState::Created | JobState::Uploading | JobState::Bundled | JobState::Finished => {
                if let Some(removed) = jobs.remove(id) {
                    drop(jobs);
                    state.remove_job_dir(&removed.job_dir);
                }
                None
            }
        }
    };
    if let Some(done) = wait_done {
        wait_job_done(done).await;
        if remove_after_wait {
            let removed = {
                let mut jobs = state.jobs.lock().await;
                jobs.remove(id)
            };
            if let Some(job) = removed {
                state.remove_job_dir(&job.job_dir);
            }
        }
    }
    Ok(())
}

async fn handle_cancel_job(state: &ServerState, id: &str) -> Response<BoxBody> {
    if let Err(resp) = cancel_or_cleanup_job(state, id, false).await {
        return *resp;
    }
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "ok": true, "cancelled": true }),
    )
}

async fn handle_delete_job(state: &ServerState, id: &str) -> Response<BoxBody> {
    if let Err(resp) = cancel_or_cleanup_job(state, id, true).await {
        return *resp;
    }
    json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
}

#[derive(Default)]
struct PipeDrain {
    out_done: bool,
    err_done: bool,
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    mut reader: R,
    tx: mpsc::Sender<Bytes>,
    is_err: bool,
    drain: Arc<(Mutex<PipeDrain>, Condvar)>,
) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let data_b64 = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
                    let frame = if is_err {
                        StreamFrame::Stderr { data_b64 }
                    } else {
                        StreamFrame::Stdout { data_b64 }
                    };
                    if let Ok(mut line) = serde_json::to_vec(&frame) {
                        line.push(b'\n');
                        if tx.blocking_send(Bytes::from(line)).is_err() {
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let (lock, cvar) = &*drain;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if is_err {
            st.err_done = true;
        } else {
            st.out_done = true;
        }
        cvar.notify_all();
    });
}

fn wait_pipes_drained(drain: &Arc<(Mutex<PipeDrain>, Condvar)>, deadline: Instant) -> bool {
    let (lock, cvar) = &**drain;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if st.out_done && st.err_done {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        st = cvar
            .wait_timeout(st, deadline - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker_and_stream(
    state: Arc<ServerState>,
    handle: &tokio::runtime::Handle,
    job_id: &str,
    job_dir: &Path,
    workspace_dir: &Path,
    spec: &RemoteJobSpec,
    mut child: std::process::Child,
    tx: mpsc::Sender<Bytes>,
    job_cancel: CancelToken,
    done_tx: watch::Sender<bool>,
) {
    let drain = Arc::new((Mutex::new(PipeDrain::default()), Condvar::new()));
    if let Some(o) = child.stdout.take() {
        spawn_pipe_reader(o, tx.clone(), false, drain.clone());
    } else {
        drain.0.lock().unwrap_or_else(|e| e.into_inner()).out_done = true;
    }
    if let Some(e) = child.stderr.take() {
        spawn_pipe_reader(e, tx.clone(), true, drain.clone());
    } else {
        drain.0.lock().unwrap_or_else(|e| e.into_inner()).err_done = true;
    }

    let mut cancelled = false;
    let mut last_hb = Instant::now();

    loop {
        match has_exited(&mut child) {
            Ok(true) => break,
            Ok(false) => {}
            Err(_) => {
                cancelled = true;
                break;
            }
        }
        if job_cancel.is_cancelled() || state.server_cancel.is_cancelled() || tx.is_closed() {
            cancelled = true;
            break;
        }
        if last_hb.elapsed() >= HEARTBEAT_INTERVAL {
            let hb = StreamFrame::Heartbeat { ts_ms: now_ms() };
            if let Ok(mut line) = serde_json::to_vec(&hb) {
                line.push(b'\n');
                match tx.try_send(Bytes::from(line)) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        cancelled = true;
                        break;
                    }
                }
            }
            last_hb = Instant::now();
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    if cancelled {
        terminate_worker_group(&mut child);
        if !wait_pipes_drained(&drain, Instant::now() + Duration::from_millis(200)) {
            kill_tree(&mut child);
            let _ = wait_pipes_drained(&drain, Instant::now() + Duration::from_millis(200));
        }
        let status = child.wait().ok();
        let code = status
            .as_ref()
            .and_then(process_exit_code)
            .unwrap_or(143)
            .clamp(0, 255) as u8;
        let done = StreamFrame::Done {
            exit_code: code,
            cancelled: true,
            has_history: false,
            history_id: None,
            has_html_report: false,
            has_output_dir: false,
        };
        if let Ok(mut line) = serde_json::to_vec(&done) {
            line.push(b'\n');
            let _ = tx.blocking_send(Bytes::from(line));
        }
        drop(tx);
        handle.block_on(async {
            let mut jobs = state.jobs.lock().await;
            jobs.remove(job_id);
        });
        state.remove_job_dir(job_dir);
        let _ = done_tx.send(true);
        return;
    }

    let grace = Duration::from_millis(EXEC_DRAIN_GRACE_MS);
    if !wait_pipes_drained(&drain, Instant::now() + grace) {
        kill_tree(&mut child);
        wait_pipes_drained(&drain, Instant::now() + grace);
    }
    let status = child.wait().ok();
    let code = status
        .as_ref()
        .and_then(process_exit_code)
        .unwrap_or(1)
        .clamp(0, 255) as u8;

    let history_id = if !spec.no_history && !spec.dry_run && !spec.plan {
        crate::history::list_paths(workspace_dir)
            .first()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .map(String::from)
    } else {
        None
    };
    let has_history = history_id.is_some();
    let has_html_report = workspace_dir.join("report.html").is_file();
    let has_output_dir = spec.has_output && workspace_dir.join(REMOTE_OUTPUT_REL).is_dir();

    let done = StreamFrame::Done {
        exit_code: code,
        cancelled: false,
        has_history,
        history_id,
        has_html_report,
        has_output_dir,
    };
    if let Ok(mut line) = serde_json::to_vec(&done) {
        line.push(b'\n');
        let _ = tx.blocking_send(Bytes::from(line));
    }
    drop(tx);

    handle.block_on(async {
        let mut jobs = state.jobs.lock().await;
        if let Some(job) = jobs.get_mut(job_id) {
            job.state = JobState::Finished;
            job.updated_at = Instant::now();
        }
    });
    let _ = done_tx.send(true);
}

/// R-9076：先向独立进程组发 `SIGTERM` 宽限；无论直接子进程是否已提前退出，都在 `child.wait()` 之前对整组执行 `kill_tree` 兜底清理残存孙进程，避免 PID/PGID 复用风险。
fn terminate_worker_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        signal_tree(child, libc::SIGTERM);
        let deadline = Instant::now() + CANCEL_GRACE;
        while Instant::now() < deadline {
            if matches!(has_exited(child), Ok(true)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    kill_tree(child);
}

fn collect_and_encode_artifacts(workspace_dir: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let mut items: Vec<(PathBuf, String)> = Vec::new();
    let runs_dir = crate::history::runs_dir(workspace_dir);
    if runs_dir.is_dir() {
        collect_dir_items(workspace_dir, &runs_dir, &mut items)?;
    }
    let html = workspace_dir.join("report.html");
    if html.is_file() {
        items.push((html, "report.html".into()));
    }
    let out_dir = workspace_dir.join(REMOTE_OUTPUT_REL);
    if out_dir.is_dir() {
        collect_dir_items(workspace_dir, &out_dir, &mut items)?;
    }
    encode_from_paths(workspace_dir, &items, max_bytes)
}

fn collect_dir_items(
    workspace_dir: &Path,
    dir: &Path,
    items: &mut Vec<(PathBuf, String)>,
) -> Result<()> {
    for entry in WalkDir::new(dir).follow_links(false) {
        let entry = entry.with_context(|| format!("遍历产物目录失败: {}", dir.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(workspace_dir)
            .with_context(|| format!("计算产物相对路径失败: {}", entry.path().display()))?;
        let rel_str = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        if !rel_str.is_empty() {
            items.push((entry.path().to_path_buf(), rel_str));
        }
    }
    Ok(())
}

fn validate_job_spec(spec: &RemoteJobSpec) -> Result<()> {
    let check_no_nul = |label: &str, s: &str| -> Result<()> {
        if s.contains('\0') {
            bail!("{label} 不能包含 NUL 字节");
        }
        Ok(())
    };
    if let Some(env) = &spec.env {
        check_no_nul("env", env)?;
    }
    if let Some(name) = &spec.name {
        check_no_nul("name", name)?;
    }
    if let Some(report) = &spec.report {
        check_no_nul("report", report)?;
    }
    if let Some(wf) = &spec.workflow {
        check_no_nul("workflow", wf)?;
    }
    if let Some(proxy) = &spec.proxy_override {
        check_no_nul("proxyOverride", proxy)?;
    }
    for t in &spec.tags {
        check_no_nul("tag", t)?;
    }
    if spec.kind == JobKind::Workflow
        && spec.workflow.as_deref().is_none_or(|w| w.trim().is_empty())
    {
        bail!("workflow 模式必须指定流程名称");
    }
    for p in &spec.paths {
        validate_spec_rel_path(p)?;
    }
    for rc in &spec.required_cases {
        validate_spec_rel_path(rc)?;
    }
    Ok(())
}

fn validate_spec_rel_path(raw: &str) -> Result<()> {
    if raw == "." {
        return Ok(());
    }
    let trimmed = raw.strip_prefix("./").unwrap_or(raw);
    validate_rel_path(trimmed)?;
    Ok(())
}

/// 根据 `RemoteJobSpec` 组装纯 `Command` 参数列表，始终强制传入 `--local` 防递归。
pub(crate) fn build_worker_args(spec: &RemoteJobSpec) -> Result<Vec<String>> {
    validate_job_spec(spec)?;
    let mut args = Vec::new();
    match spec.kind {
        JobKind::Run => {
            args.push("run".into());
            args.push("--local".into());
            args.push("--video=off".into());
            if let Some(env) = &spec.env {
                args.push("--env".into());
                args.push(env.clone());
            }
            for tag in &spec.tags {
                args.push("--tag".into());
                args.push(tag.clone());
            }
            if let Some(name) = &spec.name {
                args.push("--name".into());
                args.push(name.clone());
            }
            if spec.fail_fast {
                args.push("--fail-fast".into());
            }
            if spec.dry_run {
                args.push("--dry-run".into());
            }
            if spec.verbose {
                args.push("--verbose".into());
            }
            if let Some(p) = spec.parallel {
                args.push("--parallel".into());
                args.push(p.to_string());
            }
            if let Some(r) = &spec.report {
                args.push("--report".into());
                args.push(r.clone());
            }
            if spec.json_stream {
                args.push("--json-stream".into());
            }
            if spec.no_history {
                args.push("--no-history".into());
            }
            if spec.headed {
                args.push("--headed".into());
            }
            if spec.has_output {
                args.push("-o".into());
                args.push(REMOTE_OUTPUT_REL.into());
            }
        }
        JobKind::Workflow => {
            let wf = spec
                .workflow
                .as_deref()
                .ok_or_else(|| anyhow!("workflow 模式缺少流程名"))?;
            args.push("workflow".into());
            args.push(wf.to_string());
            args.push("--local".into());
            args.push("--video=off".into());
            if let Some(env) = &spec.env {
                args.push("--env".into());
                args.push(env.clone());
            }
            if spec.dry_run {
                args.push("--dry-run".into());
            }
            if spec.verbose {
                args.push("--verbose".into());
            }
            if let Some(r) = &spec.report {
                args.push("--report".into());
                args.push(r.clone());
            }
            if spec.json_stream {
                args.push("--json-stream".into());
            }
            if spec.no_history {
                args.push("--no-history".into());
            }
            if spec.no_needs {
                args.push("--no-needs".into());
            }
        }
        JobKind::Verify => {
            args.push("verify".into());
            args.push("--local".into());
            if !spec.plan {
                args.push("--video=off".into());
            }
            if let Some(env) = &spec.env {
                args.push("--env".into());
                args.push(env.clone());
            }
            if let Some(wf) = &spec.workflow {
                args.push("--workflow".into());
                args.push(wf.clone());
            }
            for rc in &spec.required_cases {
                args.push("--require-case".into());
                args.push(rc.clone());
            }
            if spec.plan {
                args.push("--plan".into());
            }
            if let Some(r) = &spec.report {
                args.push("--report".into());
                args.push(r.clone());
            }
            if spec.has_output {
                args.push("-o".into());
                args.push(REMOTE_OUTPUT_REL.into());
            }
            if spec.json_stream {
                args.push("--json-stream".into());
            }
            if spec.no_history {
                args.push("--no-history".into());
            }
            if spec.headed {
                args.push("--headed".into());
            }
        }
    }

    if let Some(proxy) = &spec.proxy_override {
        if proxy.eq_ignore_ascii_case("off") {
            args.push("--no-proxy".into());
        } else if !proxy.is_empty() {
            args.push("--proxy".into());
            args.push(proxy.clone());
        }
    }

    if spec.kind == JobKind::Run && !spec.paths.is_empty() {
        args.push("--".into());
        args.extend(spec.paths.iter().cloned());
    }

    Ok(args)
}

async fn read_limited_body(
    mut body: Incoming,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, Box<Response<BoxBody>>> {
    let mut out = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|e| {
            Box::new(json_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                format!("读取请求体失败: {e}"),
            ))
        })?;
        if let Some(chunk) = frame.data_ref() {
            let next_len = out.len().saturating_add(chunk.len());
            if next_len > max_bytes {
                return Err(Box::new(json_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "payload_too_large",
                    format!("请求体大小超过上限（{max_bytes} 字节）"),
                )));
            }
            out.extend_from_slice(chunk);
        }
    }
    Ok(out)
}

fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response<BoxBody> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(HEADER_PROTOCOL, PROTOCOL_VERSION.to_string())
        .body(Full::new(Bytes::from(bytes)).boxed())
        .unwrap()
}

fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response<BoxBody> {
    json_response(
        status,
        &ErrorBody {
            error: message.into(),
            code: Some(code.into()),
        },
    )
}

fn method_not_allowed() -> Response<BoxBody> {
    json_error(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "不支持的 HTTP 方法",
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct ChannelBody {
    rx: mpsc::Receiver<Bytes>,
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        self.rx
            .poll_recv(cx)
            .map(|opt| opt.map(|data| Ok(Frame::data(data))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::bundle::{decode_gzip_to_dir, encode_gzip, BundleEntry};
    use crate::remote::{
        CreateJobResponse, ErrorBody, HealthResponse, JobKind, RemoteJobSpec, StreamFrame,
        HEADER_PROTOCOL, PROTOCOL_VERSION,
    };
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::sync::mpsc as std_mpsc;
    use std::time::{Duration, Instant};

    const TEST_TOKEN: &str = "srv-tok-secret-012345";

    struct ServerHandle {
        addr: String,
        cancel: CancelToken,
        join: Option<std::thread::JoinHandle<Result<()>>>,
    }

    impl ServerHandle {
        fn stop(&mut self) {
            self.cancel.cancel();
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    impl Drop for ServerHandle {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn spawn_test_server(mut cfg: ServeConfig) -> ServerHandle {
        cfg.listen = "127.0.0.1:0".into();
        let cancel = CancelToken::new();
        let cancel_srv = cancel.clone();
        let (tx, rx) = std_mpsc::channel::<ServeInfo>();
        let join = std::thread::spawn(move || {
            serve(
                cfg,
                move |info| {
                    let _ = tx.send(info.clone());
                },
                Some(cancel_srv),
            )
        });
        let info = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server did not become ready in time");
        ServerHandle {
            addr: info.listen_addr,
            cancel,
            join: Some(join),
        }
    }

    fn http_request(
        addr: &str,
        method: &str,
        path: &str,
        token: Option<&str>,
        content_type: Option<&str>,
        body: &[u8],
    ) -> (u16, String, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).expect("connect failed");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{HEADER_PROTOCOL}: {PROTOCOL_VERSION}\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(tok) = token {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        if let Some(ct) = content_type {
            req.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        stream.flush().unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("missing HTTP header terminator");
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let status_line = head.lines().next().unwrap_or("");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .expect("invalid status line");
        let resp_body = decode_body(&head, &raw[split + 4..]);
        (status, head, resp_body)
    }

    fn decode_body(head: &str, raw_body: &[u8]) -> Vec<u8> {
        let is_chunked = head.lines().any(|l| {
            let lower = l.to_ascii_lowercase();
            lower.starts_with("transfer-encoding:") && lower.contains("chunked")
        });
        if !is_chunked {
            return raw_body.to_vec();
        }
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < raw_body.len() {
            let Some(rel_crlf) = raw_body[pos..].windows(2).position(|w| w == b"\r\n") else {
                break;
            };
            let size_str = std::str::from_utf8(&raw_body[pos..pos + rel_crlf])
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .trim();
            let size = usize::from_str_radix(size_str, 16).unwrap();
            pos += rel_crlf + 2;
            if size == 0 {
                break;
            }
            out.extend_from_slice(&raw_body[pos..pos + size]);
            pos += size + 2;
        }
        out
    }

    #[test]
    fn no_auth_false_without_token_refuses_to_start() {
        let res = serve(
            ServeConfig {
                listen: "127.0.0.1:0".into(),
                token: None,
                no_auth: false,
                ..Default::default()
            },
            |_| {},
            None,
        );
        assert!(res.is_err());

        let res_empty = serve(
            ServeConfig {
                listen: "127.0.0.1:0".into(),
                token: Some(String::new()),
                no_auth: false,
                ..Default::default()
            },
            |_| {},
            None,
        );
        assert!(res_empty.is_err());
    }

    #[test]
    fn auth_rejects_missing_or_wrong_token_without_creating_workspace() {
        let work_dir = tempfile::tempdir().unwrap();
        let srv = spawn_test_server(ServeConfig {
            token: Some(TEST_TOKEN.into()),
            work_dir: Some(work_dir.path().to_path_buf()),
            ..Default::default()
        });

        let (st1, _, b1) = http_request(&srv.addr, "GET", "/v1/health", None, None, b"");
        assert_eq!(st1, 401);
        assert!(!String::from_utf8_lossy(&b1).contains(TEST_TOKEN));

        let (st2, _, b2) = http_request(
            &srv.addr,
            "GET",
            "/v1/health",
            Some("wrong-token"),
            None,
            b"",
        );
        assert_eq!(st2, 401);
        assert!(!String::from_utf8_lossy(&b2).contains(TEST_TOKEN));

        let spec = serde_json::to_vec(&RemoteJobSpec::new(JobKind::Run)).unwrap();
        let (st3, _, b3) = http_request(
            &srv.addr,
            "POST",
            "/v1/jobs",
            Some("wrong-token"),
            Some("application/json"),
            &spec,
        );
        assert_eq!(st3, 401);
        let err_body: ErrorBody = serde_json::from_slice(&b3).unwrap();
        assert!(!err_body.error.contains(TEST_TOKEN));
        assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn health_returns_200_with_expected_fields() {
        let work_dir = tempfile::tempdir().unwrap();
        let srv = spawn_test_server(ServeConfig {
            token: Some(TEST_TOKEN.into()),
            work_dir: Some(work_dir.path().to_path_buf()),
            max_jobs: 3,
            ..Default::default()
        });

        let (st, _, body) =
            http_request(&srv.addr, "GET", "/v1/health", Some(TEST_TOKEN), None, b"");
        assert_eq!(st, 200);
        let health: HealthResponse = serde_json::from_slice(&body).unwrap();
        assert!(health.ok);
        assert_eq!(health.protocol, PROTOCOL_VERSION);
        assert_eq!(health.os, std::env::consts::OS);
        assert_eq!(health.arch, std::env::consts::ARCH);
        assert_eq!(health.active_jobs, 0);
        assert_eq!(health.max_jobs, 3);
        assert!(health.capabilities.http);
        assert!(health.capabilities.grpc);
        assert!(health.capabilities.ws);
        assert!(health.capabilities.exec);
        assert!(health.capabilities.vnc);
    }

    #[test]
    fn max_jobs_gate_returns_503_and_delete_releases_slot() {
        let work_dir = tempfile::tempdir().unwrap();
        let srv = spawn_test_server(ServeConfig {
            token: Some(TEST_TOKEN.into()),
            work_dir: Some(work_dir.path().to_path_buf()),
            max_jobs: 1,
            ..Default::default()
        });

        let spec = serde_json::to_vec(&RemoteJobSpec::new(JobKind::Run)).unwrap();
        let (st1, _, b1) = http_request(
            &srv.addr,
            "POST",
            "/v1/jobs",
            Some(TEST_TOKEN),
            Some("application/json"),
            &spec,
        );
        assert_eq!(st1, 201);
        let created: CreateJobResponse = serde_json::from_slice(&b1).unwrap();

        let (st_busy, _, _) = http_request(
            &srv.addr,
            "POST",
            "/v1/jobs",
            Some(TEST_TOKEN),
            Some("application/json"),
            &spec,
        );
        assert_eq!(st_busy, 503);

        let (st_del, _, _) = http_request(
            &srv.addr,
            "DELETE",
            &format!("/v1/jobs/{}", created.job_id),
            Some(TEST_TOKEN),
            None,
            b"",
        );
        assert_eq!(st_del, 200);
        assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 0);

        let (st2, _, _) = http_request(
            &srv.addr,
            "POST",
            "/v1/jobs",
            Some(TEST_TOKEN),
            Some("application/json"),
            &spec,
        );
        assert_eq!(st2, 201);
    }

    #[test]
    fn bad_bundle_returns_400_and_leaves_zero_work_dirs() {
        let work_dir = tempfile::tempdir().unwrap();
        let srv = spawn_test_server(ServeConfig {
            token: Some(TEST_TOKEN.into()),
            work_dir: Some(work_dir.path().to_path_buf()),
            ..Default::default()
        });

        let spec = serde_json::to_vec(&RemoteJobSpec::new(JobKind::Run)).unwrap();
        let (st, _, b) = http_request(
            &srv.addr,
            "POST",
            "/v1/jobs",
            Some(TEST_TOKEN),
            Some("application/json"),
            &spec,
        );
        assert_eq!(st, 201);
        let created: CreateJobResponse = serde_json::from_slice(&b).unwrap();

        let (st_put, _, _) = http_request(
            &srv.addr,
            "PUT",
            &format!("/v1/jobs/{}/bundle", created.job_id),
            Some(TEST_TOKEN),
            Some(MIME_BUNDLE),
            b"not-a-valid-gzip",
        );
        assert_eq!(st_put, 400);
        assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_streams_output_and_artifacts_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;

        let work_dir = tempfile::tempdir().unwrap();
        let bin_dir = tempfile::tempdir().unwrap();
        let worker = bin_dir.path().join("mock-worker.sh");
        std::fs::write(
            &worker,
            r#"#!/bin/sh
echo "args:$*"
echo "err-line" 1>&2
mkdir -p .codebaby/runs .codebaby-remote-out
printf '{"id":"123-cli-1"}' > .codebaby/runs/123-cli-1.json
printf '<html>ok</html>' > report.html
printf '{"ok":true}' > .codebaby-remote-out/01.resp.json
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();

        let srv = spawn_test_server(ServeConfig {
            token: Some(TEST_TOKEN.into()),
            work_dir: Some(work_dir.path().to_path_buf()),
            worker_exe: Some(worker),
            ..Default::default()
        });

        let mut spec = RemoteJobSpec::new(JobKind::Run);
        spec.env = Some("test".into());
        spec.has_output = true;
        spec.report = Some("html".into());
        spec.paths = vec!["collections".into()];

        let (st, _, b) = http_request(
            &srv.addr,
            "POST",
            "/v1/jobs",
            Some(TEST_TOKEN),
            Some("application/json"),
            &serde_json::to_vec(&spec).unwrap(),
        );
        assert_eq!(st, 201);
        let created: CreateJobResponse = serde_json::from_slice(&b).unwrap();

        let bundle = encode_gzip(&[BundleEntry {
            rel_path: "codebaby.json".into(),
            executable: false,
            bytes: b"{}".to_vec(),
        }])
        .unwrap();
        let (st_put, _, _) = http_request(
            &srv.addr,
            "PUT",
            &format!("/v1/jobs/{}/bundle", created.job_id),
            Some(TEST_TOKEN),
            Some(MIME_BUNDLE),
            &bundle,
        );
        assert_eq!(st_put, 200);

        let (st_run, _, run_body) = http_request(
            &srv.addr,
            "POST",
            &format!("/v1/jobs/{}/run", created.job_id),
            Some(TEST_TOKEN),
            None,
            b"",
        );
        assert_eq!(st_run, 200);

        let mut stdout_acc = Vec::new();
        let mut stderr_acc = Vec::new();
        let mut done_frame = None;
        for line in String::from_utf8_lossy(&run_body).lines() {
            if line.trim().is_empty() {
                continue;
            }
            let frame: StreamFrame = serde_json::from_str(line).unwrap();
            match frame {
                StreamFrame::Stdout { data_b64 } => {
                    stdout_acc.extend_from_slice(
                        &base64::engine::general_purpose::STANDARD
                            .decode(data_b64)
                            .unwrap(),
                    );
                }
                StreamFrame::Stderr { data_b64 } => {
                    stderr_acc.extend_from_slice(
                        &base64::engine::general_purpose::STANDARD
                            .decode(data_b64)
                            .unwrap(),
                    );
                }
                StreamFrame::Heartbeat { .. } => {}
                d @ StreamFrame::Done { .. } => done_frame = Some(d),
            }
        }
        let stdout_text = String::from_utf8_lossy(&stdout_acc);
        assert!(stdout_text.contains("--local"), "stdout={stdout_text}");
        assert!(stdout_text.contains("-o .codebaby-remote-out"));
        assert_eq!(String::from_utf8_lossy(&stderr_acc).trim(), "err-line");
        assert_eq!(
            done_frame,
            Some(StreamFrame::Done {
                exit_code: 1,
                cancelled: false,
                has_history: true,
                history_id: Some("123-cli-1".into()),
                has_html_report: true,
                has_output_dir: true,
            })
        );

        let (st_art, _, art_bytes) = http_request(
            &srv.addr,
            "GET",
            &format!("/v1/jobs/{}/artifacts", created.job_id),
            Some(TEST_TOKEN),
            None,
            b"",
        );
        assert_eq!(st_art, 200);
        let pulled = tempfile::tempdir().unwrap();
        let stats = decode_gzip_to_dir(&art_bytes, pulled.path(), 10 * 1024 * 1024).unwrap();
        assert_eq!(stats.files, 3);
        assert_eq!(
            std::fs::read_to_string(pulled.path().join("report.html")).unwrap(),
            "<html>ok</html>"
        );
        assert_eq!(
            std::fs::read_to_string(pulled.path().join(".codebaby-remote-out/01.resp.json"))
                .unwrap(),
            "{\"ok\":true}"
        );

        let (st_del, _, _) = http_request(
            &srv.addr,
            "DELETE",
            &format!("/v1/jobs/{}", created.job_id),
            Some(TEST_TOKEN),
            None,
            b"",
        );
        assert_eq!(st_del, 200);
        assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn cancel_and_server_shutdown_kill_process_group_and_clean_workspace() {
        use std::os::unix::fs::PermissionsExt;

        let work_dir = tempfile::tempdir().unwrap();
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("delayed-marker.txt");
        let worker = marker_dir.path().join("slow-worker.sh");
        std::fs::write(
            &worker,
            format!(
                "#!/bin/sh\n(sleep 5; touch '{}') &\necho started\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut srv = spawn_test_server(ServeConfig {
            token: Some(TEST_TOKEN.into()),
            work_dir: Some(work_dir.path().to_path_buf()),
            worker_exe: Some(worker),
            ..Default::default()
        });

        let spec = serde_json::to_vec(&RemoteJobSpec::new(JobKind::Run)).unwrap();
        let (st, _, b) = http_request(
            &srv.addr,
            "POST",
            "/v1/jobs",
            Some(TEST_TOKEN),
            Some("application/json"),
            &spec,
        );
        assert_eq!(st, 201);
        let created: CreateJobResponse = serde_json::from_slice(&b).unwrap();
        let bundle = encode_gzip(&[BundleEntry {
            rel_path: "codebaby.json".into(),
            executable: false,
            bytes: b"{}".to_vec(),
        }])
        .unwrap();
        let (st_put, _, _) = http_request(
            &srv.addr,
            "PUT",
            &format!("/v1/jobs/{}/bundle", created.job_id),
            Some(TEST_TOKEN),
            Some(MIME_BUNDLE),
            &bundle,
        );
        assert_eq!(st_put, 200);

        let addr = srv.addr.clone();
        let job_id = created.job_id.clone();
        let mut run_stream = TcpStream::connect(&addr).unwrap();
        run_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!(
            "POST /v1/jobs/{job_id}/run HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {TEST_TOKEN}\r\n{HEADER_PROTOCOL}: {PROTOCOL_VERSION}\r\nContent-Length: 0\r\n\r\n"
        );
        run_stream.write_all(req.as_bytes()).unwrap();
        run_stream.flush().unwrap();

        let mut reader = BufReader::new(run_stream);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0);
            if line == "\r\n" {
                break;
            }
        }
        let started_wait = Instant::now();
        let mut saw_stdout = false;
        while started_wait.elapsed() < Duration::from_secs(3) {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 {
                break;
            }
            if line.contains("\"stdout\"") {
                saw_stdout = true;
                break;
            }
        }
        assert!(saw_stdout, "did not observe worker stdout");

        let cancel_started = Instant::now();
        let (st_cancel, _, _) = http_request(
            &addr,
            "POST",
            &format!("/v1/jobs/{job_id}/cancel"),
            Some(TEST_TOKEN),
            None,
            b"",
        );
        assert_eq!(st_cancel, 200);
        assert!(cancel_started.elapsed() < Duration::from_secs(2));
        assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 0);

        // 再起一个任务测试服务端整体 cancel 信号清理工作区并结束进程组
        let (st2, _, b2) = http_request(
            &addr,
            "POST",
            "/v1/jobs",
            Some(TEST_TOKEN),
            Some("application/json"),
            &spec,
        );
        assert_eq!(st2, 201);
        let created2: CreateJobResponse = serde_json::from_slice(&b2).unwrap();
        let (st_put2, _, _) = http_request(
            &addr,
            "PUT",
            &format!("/v1/jobs/{}/bundle", created2.job_id),
            Some(TEST_TOKEN),
            Some(MIME_BUNDLE),
            &bundle,
        );
        assert_eq!(st_put2, 200);
        let mut run_stream2 = TcpStream::connect(&addr).unwrap();
        let req2 = format!(
            "POST /v1/jobs/{}/run HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {TEST_TOKEN}\r\n{HEADER_PROTOCOL}: {PROTOCOL_VERSION}\r\nContent-Length: 0\r\n\r\n",
            created2.job_id
        );
        run_stream2.write_all(req2.as_bytes()).unwrap();
        run_stream2.flush().unwrap();
        let mut reader2 = BufReader::new(run_stream2);
        let mut line2 = String::new();
        loop {
            line2.clear();
            if reader2.read_line(&mut line2).unwrap() == 0 || line2 == "\r\n" {
                break;
            }
        }
        let w2 = Instant::now();
        while w2.elapsed() < Duration::from_secs(3) {
            line2.clear();
            if reader2.read_line(&mut line2).unwrap() == 0 || line2.contains("\"stdout\"") {
                break;
            }
        }

        let stop_started = Instant::now();
        srv.stop();
        assert!(stop_started.elapsed() < Duration::from_secs(2));
        assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 0);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!marker.exists());
    }

    #[test]
    fn build_worker_args_always_enforces_local_and_maps_flags() {
        let mut run_spec = RemoteJobSpec::new(JobKind::Run);
        run_spec.env = Some("test".into());
        run_spec.tags = vec!["smoke".into(), "api".into()];
        run_spec.name = Some("login".into());
        run_spec.fail_fast = true;
        run_spec.dry_run = true;
        run_spec.verbose = true;
        run_spec.parallel = Some(3);
        run_spec.report = Some("json".into());
        run_spec.json_stream = true;
        run_spec.no_history = true;
        run_spec.headed = true;
        run_spec.has_output = true;
        run_spec.proxy_override = Some("off".into());
        run_spec.paths = vec!["collections/sub".into()];

        let run_args = build_worker_args(&run_spec).unwrap();
        assert_eq!(
            run_args,
            vec![
                "run",
                "--local",
                "--video=off",
                "--env",
                "test",
                "--tag",
                "smoke",
                "--tag",
                "api",
                "--name",
                "login",
                "--fail-fast",
                "--dry-run",
                "--verbose",
                "--parallel",
                "3",
                "--report",
                "json",
                "--json-stream",
                "--no-history",
                "--headed",
                "-o",
                ".codebaby-remote-out",
                "--no-proxy",
                "--",
                "collections/sub",
            ]
        );

        let mut wf_spec = RemoteJobSpec::new(JobKind::Workflow);
        wf_spec.workflow = Some("checkout".into());
        wf_spec.no_needs = true;
        wf_spec.proxy_override = Some("http://127.0.0.1:8888".into());
        let wf_args = build_worker_args(&wf_spec).unwrap();
        assert_eq!(
            wf_args,
            vec![
                "workflow",
                "checkout",
                "--local",
                "--video=off",
                "--no-needs",
                "--proxy",
                "http://127.0.0.1:8888",
            ]
        );

        let mut verify_spec = RemoteJobSpec::new(JobKind::Verify);
        verify_spec.workflow = Some("e2e".into());
        verify_spec.required_cases = vec!["collections/01.json".into()];
        verify_spec.plan = true;
        verify_spec.has_output = true;
        let verify_args = build_worker_args(&verify_spec).unwrap();
        assert_eq!(
            verify_args,
            vec![
                "verify",
                "--local",
                "--workflow",
                "e2e",
                "--require-case",
                "collections/01.json",
                "--plan",
                "-o",
                ".codebaby-remote-out",
            ]
        );

        // 非 plan 的 verify 固定带 --video=off（紧跟 --local）；plan 是静态预览，不带
        verify_spec.plan = false;
        let verify_args = build_worker_args(&verify_spec).unwrap();
        assert_eq!(&verify_args[..3], ["verify", "--local", "--video=off"]);
    }

    #[test]
    fn build_worker_args_rejects_traversal_and_missing_workflow() {
        let mut bad_path = RemoteJobSpec::new(JobKind::Run);
        bad_path.paths = vec!["../secret.json".into()];
        assert!(build_worker_args(&bad_path).is_err());

        let bad_wf = RemoteJobSpec::new(JobKind::Workflow);
        assert!(build_worker_args(&bad_wf).is_err());
    }

    #[test]
    fn no_auth_true_allows_requests_without_token() {
        let work_dir = tempfile::tempdir().unwrap();
        let srv = spawn_test_server(ServeConfig {
            token: None,
            no_auth: true,
            work_dir: Some(work_dir.path().to_path_buf()),
            ..Default::default()
        });

        let (st, _, body) = http_request(&srv.addr, "GET", "/v1/health", None, None, b"");
        assert_eq!(st, 200);
        let health: HealthResponse = serde_json::from_slice(&body).unwrap();
        assert!(health.ok);
    }

    #[cfg(unix)]
    #[test]
    fn client_disconnect_kills_worker_process_group_and_cleans_workspace() {
        use std::os::unix::fs::PermissionsExt;

        let work_dir = tempfile::tempdir().unwrap();
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("disconnect-marker.txt");
        let worker = marker_dir.path().join("disconnect-worker.sh");
        std::fs::write(
            &worker,
            format!(
                "#!/bin/sh\n(sleep 5; touch '{}') &\necho started\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();

        let srv = spawn_test_server(ServeConfig {
            token: Some(TEST_TOKEN.into()),
            work_dir: Some(work_dir.path().to_path_buf()),
            worker_exe: Some(worker),
            ..Default::default()
        });

        let spec = serde_json::to_vec(&RemoteJobSpec::new(JobKind::Run)).unwrap();
        let (st, _, b) = http_request(
            &srv.addr,
            "POST",
            "/v1/jobs",
            Some(TEST_TOKEN),
            Some("application/json"),
            &spec,
        );
        assert_eq!(st, 201);
        let created: CreateJobResponse = serde_json::from_slice(&b).unwrap();
        let bundle = encode_gzip(&[BundleEntry {
            rel_path: "codebaby.json".into(),
            executable: false,
            bytes: b"{}".to_vec(),
        }])
        .unwrap();
        let (st_put, _, _) = http_request(
            &srv.addr,
            "PUT",
            &format!("/v1/jobs/{}/bundle", created.job_id),
            Some(TEST_TOKEN),
            Some(MIME_BUNDLE),
            &bundle,
        );
        assert_eq!(st_put, 200);

        let mut run_stream = TcpStream::connect(&srv.addr).unwrap();
        run_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!(
            "POST /v1/jobs/{}/run HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAuthorization: Bearer {TEST_TOKEN}\r\n{HEADER_PROTOCOL}: {PROTOCOL_VERSION}\r\nContent-Length: 0\r\n\r\n",
            created.job_id, srv.addr
        );
        run_stream.write_all(req.as_bytes()).unwrap();
        run_stream.flush().unwrap();

        let mut reader = BufReader::new(run_stream);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        let w = Instant::now();
        let mut saw = false;
        while w.elapsed() < Duration::from_secs(3) {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
            if line.contains("\"stdout\"") {
                saw = true;
                break;
            }
        }
        assert!(saw);
        // 主动断开运行流连接
        drop(reader);

        let wait_clean = Instant::now();
        while wait_clean.elapsed() < Duration::from_secs(8) {
            if std::fs::read_dir(work_dir.path()).unwrap().count() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            std::fs::read_dir(work_dir.path()).unwrap().count(),
            0,
            "disconnect did not clean workspace"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cancel_kills_sigterm_ignoring_grandchild_even_when_direct_worker_exits_early() {
        use std::os::unix::fs::PermissionsExt;

        let work_dir = tempfile::tempdir().unwrap();
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("orphan-marker.txt");
        let worker = marker_dir.path().join("tricky-worker.sh");
        // 直接子进程收到 SIGTERM 立刻 exit 0，而孙进程忽略 SIGTERM 且关闭标准流
        std::fs::write(
            &worker,
            format!(
                "#!/bin/sh\ntrap 'exit 0' TERM\n(trap '' TERM; sleep 0.4; touch '{}') >/dev/null 2>&1 &\necho started\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();

        let srv = spawn_test_server(ServeConfig {
            token: Some(TEST_TOKEN.into()),
            work_dir: Some(work_dir.path().to_path_buf()),
            worker_exe: Some(worker),
            ..Default::default()
        });

        let spec = serde_json::to_vec(&RemoteJobSpec::new(JobKind::Run)).unwrap();
        let (st, _, b) = http_request(
            &srv.addr,
            "POST",
            "/v1/jobs",
            Some(TEST_TOKEN),
            Some("application/json"),
            &spec,
        );
        assert_eq!(st, 201);
        let created: CreateJobResponse = serde_json::from_slice(&b).unwrap();
        let bundle = encode_gzip(&[BundleEntry {
            rel_path: "codebaby.json".into(),
            executable: false,
            bytes: b"{}".to_vec(),
        }])
        .unwrap();
        let (st_put, _, _) = http_request(
            &srv.addr,
            "PUT",
            &format!("/v1/jobs/{}/bundle", created.job_id),
            Some(TEST_TOKEN),
            Some(MIME_BUNDLE),
            &bundle,
        );
        assert_eq!(st_put, 200);

        let mut run_stream = TcpStream::connect(&srv.addr).unwrap();
        run_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!(
            "POST /v1/jobs/{}/run HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAuthorization: Bearer {TEST_TOKEN}\r\n{HEADER_PROTOCOL}: {PROTOCOL_VERSION}\r\nContent-Length: 0\r\n\r\n",
            created.job_id, srv.addr
        );
        run_stream.write_all(req.as_bytes()).unwrap();
        run_stream.flush().unwrap();

        let mut reader = BufReader::new(run_stream);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        let w = Instant::now();
        let mut saw = false;
        while w.elapsed() < Duration::from_secs(3) {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
            if line.contains("\"stdout\"") {
                saw = true;
                break;
            }
        }
        assert!(saw);

        let (st_cancel, _, _) = http_request(
            &srv.addr,
            "POST",
            &format!("/v1/jobs/{}/cancel", created.job_id),
            Some(TEST_TOKEN),
            None,
            b"",
        );
        assert_eq!(st_cancel, 200);
        assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 0);

        // 等待超过孙进程 sleep 0.4s 的窗口，确认孙进程已被 kill_tree 清理而未成为孤儿
        std::thread::sleep(Duration::from_millis(700));
        assert!(
            !marker.exists(),
            "SIGTERM-ignoring grandchild survived after direct child exited!"
        );
    }

    #[test]
    fn expire_stale_cleans_abandoned_jobs_and_releases_slots() {
        let work_dir = tempfile::tempdir().unwrap();
        let job_dir = work_dir.path().join("job-stale-1");
        let ws_dir = job_dir.join("project");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let state = ServerState {
            token: None,
            work_dir: work_dir.path().to_path_buf(),
            owns_work_dir: false,
            max_jobs: 1,
            max_bundle_bytes: 1024 * 1024,
            worker_exe: PathBuf::from("/bin/true"),
            server_cancel: CancelToken::new(),
            job_seq: AtomicU64::new(1),
            jobs: AsyncMutex::new(HashMap::new()),
            tracked_dirs: Mutex::new(vec![job_dir.clone()]),
            stale_ttl: Duration::from_millis(10),
            finished_ttl: Duration::from_millis(10),
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            {
                let mut jobs = state.jobs.lock().await;
                jobs.insert(
                    "stale-1".into(),
                    JobEntry {
                        spec: RemoteJobSpec::new(JobKind::Run),
                        job_dir: job_dir.clone(),
                        workspace_dir: ws_dir,
                        state: JobState::Created,
                        updated_at: Instant::now() - Duration::from_secs(1),
                    },
                );
            }
            assert_eq!(state.active_job_count().await, 1);
            state.expire_stale().await;
            assert_eq!(state.active_job_count().await, 0);
            assert!(!job_dir.exists());
        });
    }

    #[test]
    fn probe_capabilities_web_matches_engine_web_discovery() {
        let _guard = crate::engine::cdp::BROWSER_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old_cb = std::env::var_os("CODEBABY_BROWSER");
        let old_cp = std::env::var_os("CHROME_PATH");

        let tmp = tempfile::tempdir().unwrap();
        let fake_chrome_dev = tmp.path().join("Google Chrome Dev");
        std::fs::write(&fake_chrome_dev, b"").unwrap();

        std::env::remove_var("CODEBABY_BROWSER");
        std::env::set_var("CHROME_PATH", &fake_chrome_dev);
        assert!(crate::engine::web::find_browser(None).is_ok());
        assert!(probe_capabilities().web);

        std::env::set_var("CODEBABY_BROWSER", tmp.path().join("no-such-browser"));
        assert!(crate::engine::web::find_browser(None).is_err());
        assert!(!probe_capabilities().web);

        match old_cb {
            Some(v) => std::env::set_var("CODEBABY_BROWSER", v),
            None => std::env::remove_var("CODEBABY_BROWSER"),
        }
        match old_cp {
            Some(v) => std::env::set_var("CHROME_PATH", v),
            None => std::env::remove_var("CHROME_PATH"),
        }
    }
}
