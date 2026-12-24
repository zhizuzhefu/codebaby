//! libcurl 执行引擎（curl crate 官方 binding，static-curl 静态编译）：
//! - 单二进制内嵌 libcurl，零外部进程/动态库依赖
//! - 行为与系统 curl 一致（TLS/代理环境变量/HTTP2 自动协商）
//! - 全内存执行（body 不落盘、无临时文件）
use super::proxy::ProxyPolicy;
use super::stream::{
    detect_format, extract_concat_piece, StopReason, StreamCallbackEvent, StreamDecoder,
    StreamFormat, StreamSummary,
};
use super::{CurlInvocation, Frame, PartValue, ResolvedRequest, Response, Transport};
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, Default)]
pub struct CurlTransport;

impl CurlTransport {
    pub fn new() -> Self {
        Self
    }

    /// 生成 curl 命令行展示（dry-run / -v 复现命令；纯字符串，不执行）
    pub fn compile(&self, req: &ResolvedRequest) -> Result<CurlInvocation> {
        let mut argv: Vec<String> = vec!["curl".into(), "-sS".into()];
        if req.stream.is_some() {
            argv.push("-N".into());
        }
        argv.extend([
            "--max-time".into(),
            format!("{}", req.timeout_ms.div_ceil(1000)),
        ]);
        if req.retry > 0 {
            argv.push("--retry".into());
            argv.push(req.retry.to_string());
        }
        if req.insecure {
            argv.push("-k".into());
        }
        if req.follow_redirects {
            argv.push("-L".into());
        }
        // 只写明确配置的代理；跟随系统时不写（各人机器上的系统代理不同，命令要能原样分享）
        match (&req.proxy, req.proxy.route_url(&req.url)) {
            (ProxyPolicy::On(_), Some(p)) => {
                // 账号密码不进命令（命令会被复制、贴进对话）
                let shown = if p.user.is_some() {
                    super::proxy::redact(&p.url())
                } else {
                    p.url()
                };
                argv.extend(["-x".into(), shown, "--noproxy".into(), p.curl_no_proxy()]);
            }
            (ProxyPolicy::Off, _) => argv.extend(["--noproxy".into(), "*".into()]),
            _ => {}
        }
        argv.push("-X".into());
        argv.push(req.method.clone());
        argv.push(req.url.clone());
        for (k, v) in &req.headers {
            argv.push("-H".into());
            argv.push(format!("{k}: {v}"));
        }
        for part in &req.multipart {
            argv.push("-F".into());
            argv.push(match &part.value {
                PartValue::Text(v) => format!("{}={v}", part.name),
                PartValue::File {
                    path,
                    filename,
                    content_type,
                } => {
                    let mut s = format!("{}=@{}", part.name, path.display());
                    if let Some(t) = content_type {
                        s.push_str(&format!(";type={t}"));
                    }
                    if let Some(f) = filename {
                        s.push_str(&format!(";filename={f}"));
                    }
                    s
                }
            });
        }
        if let Some(b) = req
            .body
            .as_ref()
            .filter(|b| !b.is_empty() && req.multipart.is_empty())
        {
            argv.push("--data-raw".into());
            argv.push(b.clone());
        }
        Ok(CurlInvocation {
            argv,
            body: req.body.clone(),
        })
    }

    /// 流式执行入口（支持 `CancelToken` 与实时 `StreamCallbackEvent` 回调）
    pub fn execute_streaming(
        &self,
        req: &ResolvedRequest,
        cancel: Option<&crate::runner::CancelToken>,
        on_event: &dyn Fn(&StreamCallbackEvent),
    ) -> Result<Response> {
        let attempts = req.retry + 1;
        let mut last_err = None;
        for _ in 0..attempts {
            match perform_once(req, cancel, on_event) {
                Ok(resp) => return Ok(resp),
                Err(PerformErr::Retryable(e)) => last_err = Some(e),
                Err(PerformErr::NoRetry(e)) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未知传输错误")))
    }
}

impl Transport for CurlTransport {
    /// 单次 libcurl 执行（传输层错误按 retry 配置重试）
    fn execute(&self, req: &ResolvedRequest) -> Result<Response> {
        self.execute_streaming(req, None, &|_| {})
    }
}

enum PerformErr {
    Retryable(anyhow::Error),
    NoRetry(anyhow::Error),
}

thread_local! {
    /// 每线程复用一个 libcurl 句柄：reset 清空选项但保留连接池、DNS 与 TLS 会话缓存，
    /// 同一主机的后续请求不再重新握手（https 下差别明显）
    static EASY: std::cell::RefCell<Option<curl::easy::Easy>> = const { std::cell::RefCell::new(None) };
}

fn perform_once(
    req: &ResolvedRequest,
    cancel: Option<&crate::runner::CancelToken>,
    on_event: &dyn Fn(&StreamCallbackEvent),
) -> std::result::Result<Response, PerformErr> {
    let mut easy = EASY
        .with(|c| c.borrow_mut().take())
        .unwrap_or_else(curl::easy::Easy::new);
    easy.reset();
    let (out, reusable) = perform_with(&mut easy, req, cancel, on_event);
    if reusable {
        EASY.with(|c| *c.borrow_mut() = Some(easy));
    }
    out
}

struct StreamState {
    started_at: Instant,
    last_activity: Instant,
    header_lines: Vec<String>,
    body_buf: Vec<u8>,
    status_from_header: u16,
    stream_format: Option<StreamFormat>,
    stream_started: bool,
    ttfb_ms: u64,
    headers_snapshot: Vec<(String, String)>,
    decoder: Option<StreamDecoder>,
    frames: Vec<Frame>,
    event_count: usize,
    concat_text: String,
    stop_reason: Option<StopReason>,
    aborted_by_callback: bool,
}

impl StreamState {
    fn accept_frames(
        &mut self,
        new_frames: Vec<Frame>,
        max_events: Option<usize>,
        until: Option<&str>,
        concat_path: Option<&str>,
        on_event: &dyn Fn(&StreamCallbackEvent),
    ) -> Option<StopReason> {
        for frame in new_frames {
            on_event(&StreamCallbackEvent::Frame(frame.clone()));
            let is_comment = frame.kind == "comment";
            if !is_comment {
                self.event_count += 1;
                if let Some(piece) = extract_concat_piece(&frame.data, concat_path) {
                    self.concat_text.push_str(&piece);
                }
            }
            let hit_until =
                !is_comment && until.is_some_and(|u| !u.is_empty() && frame.data.contains(u));
            self.frames.push(frame);
            if hit_until {
                return Some(StopReason::Until);
            }
            if let Some(max) = max_events {
                if self.event_count >= max {
                    return Some(StopReason::MaxEvents);
                }
            }
        }
        None
    }
}

fn configure_easy(easy: &mut curl::easy::Easy, req: &ResolvedRequest) -> Result<()> {
    easy.url(&req.url)
        .with_context(|| format!("非法 URL: {}", req.url))?;
    easy.timeout(Duration::from_millis(req.timeout_ms.max(1)))?;
    easy.connect_timeout(Duration::from_secs(10))?;
    // 代理由 codebaby 统一判定（跟随系统时含 macOS 系统代理设置），不让 libcurl 再读环境变量
    match req.proxy.route_url(&req.url) {
        Some(p) => {
            easy.proxy(&p.url())?;
            easy.noproxy(&p.curl_no_proxy())?;
        }
        // 空串 = 明确不用代理
        None => easy.proxy("")?,
    }
    if req.follow_redirects {
        easy.follow_location(true)?;
        easy.max_redirections(10)?;
    }
    if req.insecure {
        easy.ssl_verify_peer(false)?;
        easy.ssl_verify_host(false)?;
    } else {
        // 信任系统证书库（含用户在钥匙串中添加的企业 / 自签 CA），与浏览器、系统 curl 一致
        easy.ssl_options(curl::easy::SslOpt::new().native_ca(true))?;
    }

    // 方法与 body：multipart → httppost；有 body 走 post_fields；其余（含 GET+body）custom_request 显式指定
    let has_body = req.body.as_deref().map(|b| !b.is_empty()).unwrap_or(false);
    if !req.multipart.is_empty() {
        let mut form = curl::easy::Form::new();
        for part in &req.multipart {
            let mut p = form.part(&part.name);
            match &part.value {
                PartValue::Text(v) => {
                    p.contents(v.as_bytes());
                }
                PartValue::File {
                    path,
                    filename,
                    content_type,
                } => {
                    if !path.is_file() {
                        anyhow::bail!("上传文件不存在: {}", path.display());
                    }
                    p.file(path);
                    if let Some(f) = filename {
                        p.filename(f);
                    }
                    if let Some(t) = content_type {
                        p.content_type(t);
                    }
                }
            }
            p.add()
                .map_err(|e| anyhow::anyhow!("multipart 字段 {} 无效: {e}", part.name))?;
        }
        easy.httppost(form)?;
        if req.method != "POST" {
            easy.custom_request(&req.method)?;
        }
    } else if has_body {
        easy.custom_request(&req.method)?;
        easy.post(true)?;
        easy.post_fields_copy(req.body.as_deref().unwrap().as_bytes())?;
    } else {
        match req.method.as_str() {
            "POST" => easy.post(true)?,
            "GET" => easy.get(true)?,
            "HEAD" => easy.nobody(true)?,
            other => easy.custom_request(other)?,
        }
    }

    let mut header_list = curl::easy::List::new();
    for (k, v) in &req.headers {
        header_list.append(&format!("{k}: {v}"))?;
    }
    easy.http_headers(header_list)?;
    Ok(())
}

fn perform_with(
    easy: &mut curl::easy::Easy,
    req: &ResolvedRequest,
    cancel: Option<&crate::runner::CancelToken>,
    on_event: &dyn Fn(&StreamCallbackEvent),
) -> (std::result::Result<Response, PerformErr>, bool) {
    if let Err(e) = configure_easy(easy, req) {
        return (Err(PerformErr::Retryable(e)), false);
    }

    let idle_ms = req.stream.as_ref().and_then(|o| o.idle_timeout_ms);
    let max_events = req.stream.as_ref().and_then(|o| o.max_events);
    let until = req.stream.as_ref().and_then(|o| o.until.as_deref());
    let concat_path = req.stream.as_ref().and_then(|o| o.concat.as_deref());
    let need_progress = cancel.is_some() || idle_ms.is_some();
    if need_progress {
        if let Err(e) = easy.progress(true) {
            return (Err(PerformErr::Retryable(e.into())), false);
        }
    }

    let now = Instant::now();
    let state = RefCell::new(StreamState {
        started_at: now,
        last_activity: now,
        header_lines: vec![],
        body_buf: vec![],
        status_from_header: 0,
        stream_format: None,
        stream_started: false,
        ttfb_ms: 0,
        headers_snapshot: vec![],
        decoder: None,
        frames: vec![],
        event_count: 0,
        concat_text: String::new(),
        stop_reason: None,
        aborted_by_callback: false,
    });

    let perform_res = {
        let mut transfer = easy.transfer();
        if let Err(e) = transfer
            .write_function(|data| {
                let mut st = state.borrow_mut();
                st.body_buf.extend_from_slice(data);
                if !st.stream_started {
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        st.stop_reason = Some(StopReason::Cancelled);
                        st.aborted_by_callback = true;
                        return Ok(0);
                    }
                    return Ok(data.len());
                }
                st.last_activity = Instant::now();
                let at_ms = st.started_at.elapsed().as_millis() as u64;
                let new_frames = match st.decoder.as_mut() {
                    Some(dec) => dec.push(data, at_ms),
                    None => vec![],
                };
                let mut should_stop =
                    st.accept_frames(new_frames, max_events, until, concat_path, on_event);
                if should_stop.is_none() && cancel.is_some_and(|c| c.is_cancelled()) {
                    should_stop = Some(StopReason::Cancelled);
                }
                if let Some(reason) = should_stop {
                    st.stop_reason = Some(reason);
                    st.aborted_by_callback = true;
                    return Ok(0);
                }
                Ok(data.len())
            })
            .context("注册 body 回调失败")
        {
            return (Err(PerformErr::Retryable(e)), false);
        }

        if let Err(e) = transfer
            .header_function(|data| {
                let line = String::from_utf8_lossy(data).trim_end().to_string();
                let mut st = state.borrow_mut();
                if line.is_empty() {
                    st.header_lines.push(String::new());
                    if !req.stream_disabled
                        && !st.stream_started
                        && (200..300).contains(&st.status_from_header)
                    {
                        let headers = parse_headers(&st.header_lines);
                        if let Some(fmt) =
                            detect_format(st.status_from_header, &headers, req.stream.as_ref())
                        {
                            let ttfb_ms = st.started_at.elapsed().as_millis() as u64;
                            st.stream_format = Some(fmt);
                            st.stream_started = true;
                            st.ttfb_ms = ttfb_ms;
                            st.last_activity = Instant::now();
                            st.headers_snapshot = headers.clone();
                            st.decoder =
                                Some(StreamDecoder::new(fmt, concat_path.map(str::to_string)));
                            on_event(&StreamCallbackEvent::Started {
                                status: st.status_from_header,
                                format: fmt,
                                ttfb_ms,
                                headers,
                            });
                        }
                    }
                } else {
                    if line.starts_with("HTTP/") {
                        if let Some(code) = line
                            .split_whitespace()
                            .nth(1)
                            .and_then(|s| s.parse::<u16>().ok())
                        {
                            st.status_from_header = code;
                        }
                    }
                    st.header_lines.push(line);
                }
                true
            })
            .context("注册 header 回调失败")
        {
            return (Err(PerformErr::Retryable(e)), false);
        }

        if need_progress {
            if let Err(e) = transfer
                .progress_function(|_, _, _, _| {
                    let mut st = state.borrow_mut();
                    if st.aborted_by_callback {
                        return false;
                    }
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        st.stop_reason = Some(StopReason::Cancelled);
                        st.aborted_by_callback = true;
                        return false;
                    }
                    if st.stream_started {
                        if let Some(limit) = idle_ms {
                            if st.last_activity.elapsed() >= Duration::from_millis(limit) {
                                st.stop_reason = Some(StopReason::IdleTimeout);
                                st.aborted_by_callback = true;
                                return false;
                            }
                        }
                    }
                    true
                })
                .context("注册 progress 回调失败")
            {
                return (Err(PerformErr::Retryable(e)), false);
            }
        }

        transfer.perform()
    };

    let mut st = state.into_inner();
    match perform_res {
        Ok(()) => {
            if !st.stream_started {
                let status = match easy.response_code() {
                    Ok(c) => c as u16,
                    Err(e) => return (Err(PerformErr::Retryable(e.into())), false),
                };
                let time_ms = match easy.total_time() {
                    Ok(d) => d.as_millis() as u64,
                    Err(e) => return (Err(PerformErr::Retryable(e.into())), false),
                };
                let size = st.body_buf.len() as u64;
                let headers = parse_headers(&st.header_lines);
                return (
                    Ok(Response {
                        status,
                        headers,
                        body: st.body_buf,
                        time_ms,
                        size,
                        transport_error: None,
                        frames: vec![],
                        stream: None,
                    }),
                    true,
                );
            }
            // 流式正常到达 EOF：冲刷解码器尾帧（如无尾换行 NDJSON）
            let at_ms = st.started_at.elapsed().as_millis() as u64;
            let tail = match st.decoder.as_mut() {
                Some(dec) => dec.finish(at_ms),
                None => vec![],
            };
            if let Some(reason) = st.accept_frames(tail, max_events, until, concat_path, on_event) {
                if st.stop_reason.is_none() {
                    st.stop_reason = Some(reason);
                }
            }
            let status = easy
                .response_code()
                .ok()
                .filter(|&c| c > 0)
                .map(|c| c as u16)
                .unwrap_or(st.status_from_header);
            let time_ms = easy
                .total_time()
                .map(|d| d.as_millis() as u64)
                .unwrap_or_else(|_| st.started_at.elapsed().as_millis() as u64);
            let size = st.body_buf.len() as u64;
            let stop_reason = st.stop_reason.unwrap_or(StopReason::Eof);
            let summary = StreamSummary {
                format: st.stream_format.unwrap_or(StreamFormat::Auto),
                ttfb_ms: st.ttfb_ms,
                event_count: st.event_count,
                stop_reason,
                concat_text: st.concat_text,
                concat_truncated: false,
            };
            (
                Ok(Response {
                    status,
                    headers: st.headers_snapshot,
                    body: st.body_buf,
                    time_ms,
                    size,
                    transport_error: None,
                    frames: st.frames,
                    stream: Some(summary),
                }),
                !st.aborted_by_callback,
            )
        }
        Err(e) => {
            if st.stream_started {
                let time_ms = st.started_at.elapsed().as_millis() as u64;
                let size = st.body_buf.len() as u64;
                let format = st.stream_format.unwrap_or(StreamFormat::Auto);
                if st.aborted_by_callback {
                    let stop_reason = st.stop_reason.unwrap_or(StopReason::Cancelled);
                    let transport_error = match stop_reason {
                        StopReason::IdleTimeout => Some(format!(
                            "流式响应超过 {} ms 无新数据（idleTimeoutMs）",
                            idle_ms.unwrap_or(0)
                        )),
                        StopReason::Until
                        | StopReason::MaxEvents
                        | StopReason::Cancelled
                        | StopReason::Eof => None,
                        StopReason::Timeout => {
                            Some(explain_with_proxy(req, e.code(), e.description()))
                        }
                    };
                    let summary = StreamSummary {
                        format,
                        ttfb_ms: st.ttfb_ms,
                        event_count: st.event_count,
                        stop_reason,
                        concat_text: st.concat_text,
                        concat_truncated: false,
                    };
                    return (
                        Ok(Response {
                            status: st.status_from_header,
                            headers: st.headers_snapshot,
                            body: st.body_buf,
                            time_ms,
                            size,
                            transport_error,
                            frames: st.frames,
                            stream: Some(summary),
                        }),
                        false,
                    );
                }
                if e.code() == 28 {
                    let summary = StreamSummary {
                        format,
                        ttfb_ms: st.ttfb_ms,
                        event_count: st.event_count,
                        stop_reason: StopReason::Timeout,
                        concat_text: st.concat_text,
                        concat_truncated: false,
                    };
                    return (
                        Ok(Response {
                            status: st.status_from_header,
                            headers: st.headers_snapshot,
                            body: st.body_buf,
                            time_ms,
                            size,
                            transport_error: Some(explain_with_proxy(
                                req,
                                e.code(),
                                e.description(),
                            )),
                            frames: st.frames,
                            stream: Some(summary),
                        }),
                        false,
                    );
                }
                return (
                    Err(PerformErr::NoRetry(anyhow::anyhow!(
                        "{}",
                        explain_with_proxy(req, e.code(), e.description())
                    ))),
                    false,
                );
            }
            if st.aborted_by_callback {
                return (
                    Err(PerformErr::NoRetry(anyhow::anyhow!("请求已取消"))),
                    false,
                );
            }
            (
                Err(PerformErr::Retryable(anyhow::anyhow!(
                    "{}",
                    explain_with_proxy(req, e.code(), e.description())
                ))),
                false,
            )
        }
    }
}

/// 经代理时，代理本身的问题（连不上、认证失败）要说是代理，而不是被测服务
fn explain_with_proxy(req: &ResolvedRequest, code: u32, raw: &str) -> String {
    let Some(p) = req.proxy.route_url(&req.url) else {
        return explain_transport_error(code, raw, &req.url, req.timeout_ms, req.insecure);
    };
    let p = &p;
    let shown = p.display();
    match code {
        5 => format!("找不到代理 {shown} 的主机：检查代理地址（curl {code}：{raw}）"),
        97 => format!("和代理 {shown} 握手失败：账号密码不对，或代理协议写错（socks5 / socks5h / http）（curl {code}：{raw}）"),
        // curl 不区分连不上代理还是代理连不上目标：直接试一下代理
        7 if super::proxy::probe(p, Duration::from_secs(2)).is_err() => {
            format!("连不上代理 {shown}：代理没有运行，或地址 / 端口不对（codebaby proxy 检查；--no-proxy 临时直连）（curl {code}：{raw}）")
        }
        _ => format!("{}（经代理 {shown}）", explain_transport_error(code, raw, &req.url, req.timeout_ms, req.insecure)),
    }
}

/// 传输层错误 → 人话：先说发生了什么、该查什么，括号里保留 curl 错误码与原文便于排查
pub fn explain_transport_error(
    code: u32,
    raw: &str,
    url: &str,
    timeout_ms: u64,
    insecure: bool,
) -> String {
    let scheme_end = url.find("://").map(|i| i + 3).unwrap_or(0);
    let rest = &url[scheme_end..];
    let host_port = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let host_port = host_port.rsplit('@').next().unwrap_or(host_port);
    let host = host_port.split(':').next().unwrap_or(host_port);
    let what = match code {
        1 | 3 => format!("URL 写法不对：{url}（变量没有替换？只支持 http / https）"),
        6 => format!("找不到主机 {host}：域名写错了，或当前网络 / VPN 访问不到它；检查环境的 baseUrl"),
        7 => format!("连不上 {host_port}：服务没有启动，或端口 / baseUrl 不对"),
        28 => format!("{timeout_ms} ms 内没有完成：服务太慢或卡住了（需要时调大 timeoutMs）"),
        35 | 60 if !insecure => format!("和 {host} 的 TLS 握手 / 证书校验失败：证书自签、过期或域名不符（测试环境可设 request.insecure: true）"),
        35 => format!("和 {host} 的 TLS 握手失败：端口不是 https，或服务端 TLS 配置有误"),
        47 => "重定向超过 10 次：多半是循环重定向".to_string(),
        52 => format!("{host_port} 没有返回任何内容就断开了：服务可能崩溃了，或协议不对（https 端口用了 http？）"),
        55 | 56 => format!("与 {host_port} 的连接中途断开：服务端重置了连接"),
        _ => "网络请求失败".to_string(),
    };
    format!("{what}（curl {code}：{raw}）")
}

/// 解析 header 行：跟随重定向时取最后一个响应的头，但保留途中各跳的 Set-Cookie（登录重定向常在 302 上种 cookie）
fn parse_headers(lines: &[String]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.starts_with("HTTP/") {
            out.retain(|(k, _)| k.eq_ignore_ascii_case("set-cookie"));
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if let Some(idx) = line.find(':') {
            let k = line[..idx].trim().to_string();
            let v = line[idx + 1..].trim().to_string();
            if !k.is_empty() {
                out.push((k, v));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {

    #[test]
    fn transport_errors_read_like_advice() {
        let e = |code, url| explain_transport_error(code, "x", url, 3000, false);
        assert_eq!(
            e(7, "http://127.0.0.1:18087/api?a=1"),
            "连不上 127.0.0.1:18087：服务没有启动，或端口 / baseUrl 不对（curl 7：x）"
        );
        assert!(
            e(6, "https://u:p@api.test.example/v1").starts_with("找不到主机 api.test.example：")
        );
        assert!(e(28, "http://h/x").starts_with("3000 ms 内没有完成"));
        assert!(e(60, "https://h/x").contains("insecure: true"));
        assert!(!explain_transport_error(35, "x", "https://h/x", 1, true).contains("insecure"));
        assert!(e(3, "{{baseUrl}}/x").contains("变量没有替换"));
        assert_eq!(e(99, "http://h"), "网络请求失败（curl 99：x）");
    }

    /// 真实连接一个没有服务的端口：报错直接说「连不上」
    #[test]
    fn refused_connection_is_explained() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let req = ResolvedRequest {
            method: "GET".into(),
            url: format!("http://127.0.0.1:{port}/x"),
            timeout_ms: 2000,
            ..Default::default()
        };
        let err = CurlTransport.execute(&req).unwrap_err().to_string();
        assert!(
            err.starts_with(&format!("连不上 127.0.0.1:{port}")),
            "{err}"
        );
    }

    use super::*;

    #[test]
    fn parse_headers_keeps_final_response_and_hop_cookies() {
        let lines = vec![
            "HTTP/1.1 302 Found".into(),
            "Location: /home".into(),
            "Content-Type: text/html".into(),
            "Set-Cookie: sid=1".into(),
            "".into(),
            "HTTP/1.1 200 OK".into(),
            "Content-Type: application/json".into(),
            "Set-Cookie: a=1".into(),
        ];
        let h = parse_headers(&lines);
        assert_eq!(
            h,
            vec![
                ("Set-Cookie".into(), "sid=1".into()),
                ("Content-Type".into(), "application/json".into()),
                ("Set-Cookie".into(), "a=1".into()),
            ]
        );
    }

    #[test]
    fn compile_get_has_no_body() {
        let t = CurlTransport::new();
        let req = ResolvedRequest {
            method: "GET".into(),
            url: "http://x/y".into(),
            timeout_ms: 1500,
            ..Default::default()
        };
        let inv = t.compile(&req).unwrap();
        assert!(inv.argv.contains(&"--max-time".to_string()));
        assert!(inv.argv.contains(&"2".to_string()));
        assert!(!inv.argv.contains(&"--data-raw".to_string()));
    }

    /// 「复制为 cURL」粘贴到终端即可执行：URL 中的 & / body 中的引号都被正确转义
    #[test]
    fn shell_command_is_pasteable() {
        let req = ResolvedRequest {
            method: "POST".into(),
            url: "http://x/api?a=1&b=2".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: Some(r#"{"name":"O'Brien"}"#.into()),
            timeout_ms: 30_000,
            ..Default::default()
        };
        let cmd = CurlTransport::new().compile(&req).unwrap().shell();
        assert_eq!(
            cmd,
            r#"curl -sS --max-time 30 -X POST 'http://x/api?a=1&b=2' -H 'Content-Type: application/json' --data-raw '{"name":"O'\''Brien"}'"#
        );
        let out = std::process::Command::new("sh")
            .args([
                "-c",
                &format!("printf '%s\n' {}", cmd.trim_start_matches("curl ")),
            ])
            .output()
            .unwrap();
        let args: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(String::from)
            .collect();
        assert!(
            args.contains(&"http://x/api?a=1&b=2".to_string())
                && args.contains(&r#"{"name":"O'Brien"}"#.to_string()),
            "{args:?}"
        );
    }

    #[test]
    fn multipart_compiles_to_form_flags() {
        let req = ResolvedRequest {
            method: "POST".into(),
            url: "http://x/upload".into(),
            multipart: vec![
                super::super::FormPart {
                    name: "title".into(),
                    value: PartValue::Text("报告".into()),
                },
                super::super::FormPart {
                    name: "file".into(),
                    value: PartValue::File {
                        path: "/tmp/a.png".into(),
                        filename: None,
                        content_type: Some("image/png".into()),
                    },
                },
            ],
            ..Default::default()
        };
        let inv = CurlTransport::new().compile(&req).unwrap();
        assert!(
            inv.shell()
                .ends_with("-F 'title=报告' -F 'file=@/tmp/a.png;type=image/png'"),
            "{}",
            inv.shell()
        );
    }

    #[test]
    fn compile_adds_no_buffer_flag_only_when_stream_enabled() {
        let t = CurlTransport::new();
        let plain = ResolvedRequest {
            method: "GET".into(),
            url: "http://x/y".into(),
            timeout_ms: 1000,
            ..Default::default()
        };
        assert!(!t.compile(&plain).unwrap().argv.contains(&"-N".to_string()));

        let disabled = ResolvedRequest {
            method: "GET".into(),
            url: "http://x/y".into(),
            timeout_ms: 1000,
            stream: None,
            stream_disabled: true,
            ..Default::default()
        };
        assert!(!t
            .compile(&disabled)
            .unwrap()
            .argv
            .contains(&"-N".to_string()));

        let streaming = ResolvedRequest {
            method: "POST".into(),
            url: "http://x/chat".into(),
            timeout_ms: 1000,
            stream: Some(super::super::StreamOptions::default()),
            ..Default::default()
        };
        let argv = t.compile(&streaming).unwrap().argv;
        assert!(argv.contains(&"-N".to_string()), "{argv:?}");
    }

    /// 本地单连接 HTTP 响应辅助服务（用于流式集成单测）
    fn spawn_scripted_server(
        handler: impl Fn(std::net::TcpStream) + Send + Sync + 'static,
    ) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let count_bg = count.clone();
        let handler = std::sync::Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count_bg.fetch_add(1, Ordering::SeqCst);
                let h = handler.clone();
                std::thread::spawn(move || {
                    h(stream);
                });
            }
        });
        (port, count)
    }

    fn read_http_req(stream: &mut std::net::TcpStream) {
        use std::io::Read;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf);
    }

    #[test]
    fn streaming_auto_detect_fallback_and_force_format() {
        use super::super::{StopReason, StreamFormat, StreamOptions};
        use std::io::Write;

        let (port, _) = spawn_scripted_server(|mut s| {
            use std::io::Read;
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let raw = match path {
                "/sse" => "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nConnection: close\r\n\r\ndata: hello\n\ndata: world\n\n",
                "/ndjson" => "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n{\"a\":1}\n{\"a\":2}",
                "/jsonl" => "HTTP/1.1 200 OK\r\nContent-Type: application/jsonl\r\nConnection: close\r\n\r\n{\"b\":1}\n",
                "/401-sse" => "HTTP/1.1 401 Unauthorized\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: nope\n\n",
                "/500-json" => "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"err\":\"boom\"}",
                "/json" => "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"ok\":true}",
                "/plain" => "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nchunk-body",
                _ => "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n",
            };
            let _ = s.write_all(raw.as_bytes());
        });

        let get = |path: &str, stream: Option<StreamOptions>, stream_disabled: bool| {
            CurlTransport::new()
                .execute_streaming(
                    &ResolvedRequest {
                        method: "GET".into(),
                        url: format!("http://127.0.0.1:{port}{path}"),
                        timeout_ms: 3000,
                        stream,
                        stream_disabled,
                        ..Default::default()
                    },
                    None,
                    &|_| {},
                )
                .unwrap()
        };

        // 200 SSE 自动检测
        let r = get("/sse", None, false);
        assert_eq!(r.status, 200);
        let s = r.stream.as_ref().expect("200 SSE 应进入流式");
        assert_eq!(s.format, StreamFormat::Sse);
        assert_eq!(s.event_count, 2);
        assert_eq!(s.stop_reason, StopReason::Eof);
        assert_eq!(r.frames.len(), 2);

        // 200 NDJSON & JSONL 自动检测
        let r = get("/ndjson", None, false);
        assert_eq!(r.stream.as_ref().unwrap().format, StreamFormat::Ndjson);
        assert_eq!(r.frames.len(), 2);
        let r = get("/jsonl", None, false);
        assert_eq!(r.stream.as_ref().unwrap().format, StreamFormat::Ndjson);
        assert_eq!(r.frames.len(), 1);

        // 非 2xx / 普通 JSON / request.stream: false 回落
        for (path, disabled, expected_body) in [
            ("/401-sse", false, "data: nope\n\n"),
            ("/500-json", false, r#"{"err":"boom"}"#),
            ("/json", false, r#"{"ok":true}"#),
            ("/sse", true, "data: hello\n\ndata: world\n\n"),
        ] {
            let r = get(path, None, disabled);
            assert!(r.stream.is_none(), "{path} 不应进入流式: {:?}", r.stream);
            assert!(r.frames.is_empty());
            assert_eq!(r.body_text(), expected_body);
        }

        // 200 text/plain 配显式 format: chunk
        let r = get(
            "/plain",
            Some(StreamOptions {
                format: StreamFormat::Chunk,
                ..Default::default()
            }),
            false,
        );
        assert_eq!(r.stream.as_ref().unwrap().format, StreamFormat::Chunk);
        assert_eq!(r.stream.as_ref().unwrap().concat_text, "chunk-body");
    }

    #[test]
    fn streaming_realtime_events_stop_conditions_and_recovery() {
        use super::super::{StopReason, StreamOptions};
        use std::io::Write;
        use std::sync::atomic::Ordering;
        use std::sync::Mutex;

        // 1) 实时回调：StreamStarted 先于第 2 帧；until / maxEvents / CancelToken 均无 transport_error 且不重试
        let (port, hits) = spawn_scripted_server(|mut s| {
            read_http_req(&mut s);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            let _ = s.flush();
            for i in 1..=10 {
                let msg = if i == 3 {
                    "data: [DONE]\n\n".to_string()
                } else {
                    format!("data: msg-{i}\n\n")
                };
                if s.write_all(msg.as_bytes()).is_err() || s.flush().is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
        });

        let events = Mutex::new(Vec::<(String, std::time::Instant)>::new());
        let resp = CurlTransport::new()
            .execute_streaming(
                &ResolvedRequest {
                    method: "GET".into(),
                    url: format!("http://127.0.0.1:{port}/s"),
                    timeout_ms: 5000,
                    retry: 2,
                    stream: Some(StreamOptions {
                        until: Some("[DONE]".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
                &|ev| {
                    let label = match ev {
                        StreamCallbackEvent::Started { .. } => "started".into(),
                        StreamCallbackEvent::Frame(f) => format!("frame:{}", f.data),
                    };
                    events
                        .lock()
                        .unwrap()
                        .push((label, std::time::Instant::now()));
                },
            )
            .unwrap();
        assert!(resp.transport_error.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(resp.stream.as_ref().unwrap().stop_reason, StopReason::Until);
        assert_eq!(resp.frames.len(), 3);
        let evs = events.lock().unwrap();
        assert_eq!(evs[0].0, "started");
        assert_eq!(evs[2].0, "frame:msg-2");
        assert!(evs[0].1 < evs[2].1);

        // maxEvents: 2
        hits.store(0, Ordering::SeqCst);
        let resp = CurlTransport::new()
            .execute_streaming(
                &ResolvedRequest {
                    method: "GET".into(),
                    url: format!("http://127.0.0.1:{port}/s"),
                    timeout_ms: 5000,
                    retry: 2,
                    stream: Some(StreamOptions {
                        max_events: Some(2),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
                &|_| {},
            )
            .unwrap();
        assert!(resp.transport_error.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            resp.stream.as_ref().unwrap().stop_reason,
            StopReason::MaxEvents
        );
        assert_eq!(resp.frames.len(), 2);

        // CancelToken：收到第 1 帧后取消
        hits.store(0, Ordering::SeqCst);
        let cancel = crate::runner::CancelToken::new();
        let cancel_cb = cancel.clone();
        let resp = CurlTransport::new()
            .execute_streaming(
                &ResolvedRequest {
                    method: "GET".into(),
                    url: format!("http://127.0.0.1:{port}/s"),
                    timeout_ms: 5000,
                    retry: 2,
                    ..Default::default()
                },
                Some(&cancel),
                &move |ev| {
                    if matches!(ev, StreamCallbackEvent::Frame(_)) {
                        cancel_cb.cancel();
                    }
                },
            )
            .unwrap();
        assert!(resp.transport_error.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            resp.stream.as_ref().unwrap().stop_reason,
            StopReason::Cancelled
        );
        assert!(!resp.frames.is_empty());

        // 2) idleTimeoutMs: 300 对停顿 2.5s 的流在 < 2200ms 内中止并保留首帧
        let (slow_port, slow_hits) = spawn_scripted_server(|mut s| {
            read_http_req(&mut s);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: first\n\n",
            );
            let _ = s.flush();
            std::thread::sleep(Duration::from_millis(2500));
            let _ = s.write_all(b"data: late\n\n");
        });
        let t0 = std::time::Instant::now();
        let resp = CurlTransport::new()
            .execute_streaming(
                &ResolvedRequest {
                    method: "GET".into(),
                    url: format!("http://127.0.0.1:{slow_port}/slow"),
                    timeout_ms: 5000,
                    retry: 2,
                    stream: Some(StreamOptions {
                        idle_timeout_ms: Some(300),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
                &|_| {},
            )
            .unwrap();
        let elapsed = t0.elapsed();
        assert!(elapsed < Duration::from_millis(2200), "elapsed={elapsed:?}");
        assert_eq!(slow_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            resp.stream.as_ref().unwrap().stop_reason,
            StopReason::IdleTimeout
        );
        assert_eq!(resp.frames.len(), 1);
        assert_eq!(resp.frames[0].data, "first");
        assert!(resp.transport_error.is_some());

        // 3) 总超时 timeout_ms: 400 对首帧后停顿 2.5s 的流返回 StopReason::Timeout 并保留首帧
        slow_hits.store(0, Ordering::SeqCst);
        let resp = CurlTransport::new()
            .execute_streaming(
                &ResolvedRequest {
                    method: "GET".into(),
                    url: format!("http://127.0.0.1:{slow_port}/slow"),
                    timeout_ms: 400,
                    retry: 2,
                    ..Default::default()
                },
                None,
                &|_| {},
            )
            .unwrap();
        assert_eq!(slow_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            resp.stream.as_ref().unwrap().stop_reason,
            StopReason::Timeout
        );
        assert_eq!(resp.frames.len(), 1);
        assert_eq!(resp.frames[0].data, "first");
        assert!(resp.transport_error.is_some());

        // 4) 中止后后续普通 GET 200 正常成功（句柄缓存未污染）
        let (ok_port, _) = spawn_scripted_server(|mut s| {
            read_http_req(&mut s);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"ok\":1}",
            );
        });
        let ok = CurlTransport::new()
            .execute(&ResolvedRequest {
                method: "GET".into(),
                url: format!("http://127.0.0.1:{ok_port}/ok"),
                timeout_ms: 2000,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body_text(), r#"{"ok":1}"#);
        assert!(ok.stream.is_none());
    }

    #[test]
    fn streaming_skips_redirect_hop_and_heartbeats_do_not_count_or_trigger_until() {
        use super::super::{StopReason, StreamFormat, StreamOptions};
        use std::io::{Read, Write};
        use std::sync::Mutex;

        let (port, _) = spawn_scripted_server(|mut s| {
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            if path == "/redirect" {
                let _ = s.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /final\r\nSet-Cookie: hop=1\r\nContent-Length: 0\r\n\r\n",
                );
            } else {
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                );
                let _ = s.write_all(b": [DONE]\n\ndata: real-1\n\ndata: [DONE]\n\n");
            }
        });

        let started_statuses = Mutex::new(Vec::<u16>::new());
        let resp = CurlTransport::new()
            .execute_streaming(
                &ResolvedRequest {
                    method: "GET".into(),
                    url: format!("http://127.0.0.1:{port}/redirect"),
                    timeout_ms: 3000,
                    follow_redirects: true,
                    stream: Some(StreamOptions {
                        max_events: Some(5),
                        until: Some("[DONE]".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
                &|ev| {
                    if let StreamCallbackEvent::Started { status, .. } = ev {
                        started_statuses.lock().unwrap().push(*status);
                    }
                },
            )
            .unwrap();
        // 302 跳被跳过，只收到一次 200 的 StreamStarted
        assert_eq!(*started_statuses.lock().unwrap(), vec![200]);
        assert_eq!(resp.status, 200);
        let summary = resp.stream.as_ref().unwrap();
        assert_eq!(summary.format, StreamFormat::Sse);
        assert_eq!(summary.stop_reason, StopReason::Until);
        // : [DONE] 心跳既不触发 until，也不计入 event_count
        assert_eq!(summary.event_count, 2);
        assert_eq!(resp.frames.len(), 3);
        assert_eq!(resp.frames[0].kind, "comment");
        assert_eq!(resp.frames[1].data, "real-1");
        assert_eq!(resp.frames[2].data, "[DONE]");
    }
}
