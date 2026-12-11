//! 原生全量远端 Runner 协议契约、地址解析与安全原语。

pub mod bundle;
pub mod client;
pub mod deps;
pub mod server;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::net::Ipv6Addr;
use std::path::{Component, Path, PathBuf};

/// 控制面协议主版本
pub const PROTOCOL_VERSION: u32 = 1;
/// 远端 Runner 默认监听/连接端口
pub const DEFAULT_PORT: u16 = 17420;
/// 服务端默认最大并发任务数
pub const DEFAULT_MAX_JOBS: usize = 4;
/// 默认最大依赖归档体积（MB）
pub const DEFAULT_MAX_BUNDLE_MB: u64 = 256;

/// 服务端 Token 环境变量名
pub const ENV_SERVE_TOKEN: &str = "CODEBABY_SERVE_TOKEN";
/// 服务端监听地址环境变量名
pub const ENV_SERVE_LISTEN: &str = "CODEBABY_SERVE_LISTEN";
/// 客户端默认 Token 环境变量名
pub const ENV_REMOTE_TOKEN: &str = "CODEBABY_REMOTE_TOKEN";

/// 控制面协议版本请求头
pub const HEADER_PROTOCOL: &str = "X-Codebaby-Protocol";
/// CBB1 gzip 归档 MIME 类型
pub const MIME_BUNDLE: &str = "application/vnd.codebaby.bundle";
/// 远端工作区内保存 `-o` 产物的固定相对目录
pub const REMOTE_OUTPUT_REL: &str = ".codebaby-remote-out";

/// 远端执行任务类型
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    #[default]
    Run,
    Workflow,
    Verify,
}

/// `POST /v1/jobs` 请求体
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteJobSpec {
    pub protocol: u32,
    pub client_version: String,
    pub kind: JobKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub fail_fast: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub verbose: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    #[serde(default)]
    pub json_stream: bool,
    #[serde(default)]
    pub no_history: bool,
    #[serde(default)]
    pub headed: bool,
    #[serde(default)]
    pub has_output: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default)]
    pub no_needs: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_cases: Vec<String>,
    #[serde(default)]
    pub plan: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_override: Option<String>,
}

impl RemoteJobSpec {
    /// 构造带默认协议版本与当前包版本的任务描述
    pub fn new(kind: JobKind) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            kind,
            env: None,
            paths: Vec::new(),
            tags: Vec::new(),
            name: None,
            fail_fast: false,
            dry_run: false,
            verbose: false,
            parallel: None,
            report: None,
            json_stream: false,
            no_history: false,
            headed: false,
            has_output: false,
            workflow: None,
            no_needs: false,
            required_cases: Vec::new(),
            plan: false,
            proxy_override: None,
        }
    }
}

/// `POST /v1/jobs` 响应体
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateJobResponse {
    pub job_id: String,
}

/// `GET /v1/health` 中的能力探测状态
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub http: bool,
    pub grpc: bool,
    pub ws: bool,
    pub exec: bool,
    pub web: bool,
    pub android: bool,
    pub desktop: bool,
    pub vnc: bool,
}

/// `GET /v1/health` 响应体
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthResponse {
    pub ok: bool,
    pub protocol: u32,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub active_jobs: usize,
    pub max_jobs: usize,
    pub capabilities: Capabilities,
}

/// `POST /v1/jobs/{id}/run` 流式 NDJSON 帧
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum StreamFrame {
    #[serde(rename_all = "camelCase")]
    Stdout { data_b64: String },
    #[serde(rename_all = "camelCase")]
    Stderr { data_b64: String },
    #[serde(rename_all = "camelCase")]
    Heartbeat { ts_ms: u64 },
    #[serde(rename_all = "camelCase")]
    Done {
        exit_code: u8,
        cancelled: bool,
        has_history: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_id: Option<String>,
        has_html_report: bool,
        has_output_dir: bool,
    },
}

/// 控制面错误 JSON 响应体
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorBody {
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// 解析规范化后的远端地址
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAddr {
    pub host: String,
    pub port: u16,
    pub connect_addr: String,
    pub display: String,
}

/// 解析远端目标地址（`host` / `host:port` / `[v6]` / `[v6]:port` / `http://host:port`）。
pub fn parse_addr(raw: &str) -> Result<ParsedAddr> {
    if raw.is_empty() {
        bail!("远端地址不能为空");
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("远端地址不能包含空白或控制字符");
    }

    let authority = match raw.split_once("://") {
        Some((scheme, rest)) => {
            if !scheme.eq_ignore_ascii_case("http") {
                bail!("不支持的远端协议 `{scheme}://`（当前仅支持明文 HTTP 控制协议，请使用 host:port 或 http://host:port）");
            }
            if rest.is_empty() || rest.contains("://") {
                bail!("远端地址格式非法: {raw}");
            }
            rest
        }
        None => raw,
    };

    if authority.contains('@') {
        bail!("远端地址不能包含认证信息 `@`（请通过环境变量传递 Token）");
    }
    if authority.contains(['/', '?', '#']) {
        bail!("远端地址不能包含路径、查询参数或片段");
    }

    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((inner, tail)) = after_open.split_once(']') else {
            bail!("IPv6 地址缺少闭合括号 `]`");
        };
        let ip: Ipv6Addr = inner
            .parse()
            .map_err(|_| anyhow!("非法 IPv6 地址: [{inner}]"))?;
        let port = parse_optional_port(tail)?;
        let host = ip.to_string();
        let formatted = format!("[{host}]:{port}");
        return Ok(ParsedAddr {
            host,
            port,
            connect_addr: formatted.clone(),
            display: formatted,
        });
    }

    if authority.contains(['[', ']']) {
        bail!("远端地址中的方括号位置非法");
    }

    let colon_count = authority.bytes().filter(|&b| b == b':').count();
    let (host, port) = match colon_count {
        0 => (authority, DEFAULT_PORT),
        1 => {
            let (h, p) = authority
                .split_once(':')
                .ok_or_else(|| anyhow!("远端地址格式非法"))?;
            let port = parse_port(p)?;
            (h, port)
        }
        _ => bail!("IPv6 地址请使用 `[host]:port` 格式"),
    };

    if host.is_empty() || host == "." || host == ".." {
        bail!("远端主机名不能为空或 `.` / `..`");
    }

    let formatted = format!("{host}:{port}");
    Ok(ParsedAddr {
        host: host.to_string(),
        port,
        connect_addr: formatted.clone(),
        display: formatted,
    })
}

fn parse_optional_port(tail: &str) -> Result<u16> {
    if tail.is_empty() {
        return Ok(DEFAULT_PORT);
    }
    let Some(port_str) = tail.strip_prefix(':') else {
        bail!("端口前缺少 `:`");
    };
    parse_port(port_str)
}

fn parse_port(raw: &str) -> Result<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        bail!("端口号非法（需为 1-65535）: {raw}");
    }
    let port: u16 = raw
        .parse()
        .map_err(|_| anyhow!("端口号非法（需为 1-65535）: {raw}"))?;
    if port == 0 {
        bail!("远端端口号不能为 0");
    }
    Ok(port)
}

/// 恒定时间字节切片比对，用于 Bearer Token 校验。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    subtle::ConstantTimeEq::ct_eq(a, b).into()
}

/// 校验归档相对路径（禁止绝对路径、`.`、`..`、`\`、`NUL` 与空段）。
pub fn validate_rel_path(rel: &str) -> Result<PathBuf> {
    if rel.is_empty() {
        bail!("归档路径不能为空");
    }
    if rel.contains('\0') {
        bail!("归档路径不能包含 NUL 字节");
    }
    if rel.contains('\\') {
        bail!("归档路径不能包含反斜杠 `\\`: {rel}");
    }
    if rel.starts_with('/') || rel.ends_with('/') {
        bail!("归档路径不能以 `/` 开头或结尾: {rel}");
    }
    let bytes = rel.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        bail!("归档路径不能包含盘符前缀: {rel}");
    }

    let mut out = PathBuf::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            bail!("归档路径包含非法路径段 `{seg}`: {rel}");
        }
        out.push(seg);
    }

    let path = Path::new(rel);
    if path.is_absolute() || out.components().any(|c| !matches!(c, Component::Normal(_))) {
        bail!("归档路径必须为安全相对路径: {rel}");
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_addr_supports_valid_formats_and_defaults_port() {
        let ipv4 = parse_addr("127.0.0.1:18080").unwrap();
        assert_eq!(ipv4.host, "127.0.0.1");
        assert_eq!(ipv4.port, 18080);
        assert_eq!(ipv4.connect_addr, "127.0.0.1:18080");
        assert_eq!(ipv4.display, "127.0.0.1:18080");

        let bare_host = parse_addr("test-host").unwrap();
        assert_eq!(bare_host.host, "test-host");
        assert_eq!(bare_host.port, DEFAULT_PORT);
        assert_eq!(bare_host.connect_addr, "test-host:17420");
        assert_eq!(bare_host.display, "test-host:17420");

        let domain_port = parse_addr("runner.example:17420").unwrap();
        assert_eq!(domain_port.host, "runner.example");
        assert_eq!(domain_port.port, 17420);
        assert_eq!(domain_port.connect_addr, "runner.example:17420");

        let http_url = parse_addr("http://runner.example:19000").unwrap();
        assert_eq!(http_url.host, "runner.example");
        assert_eq!(http_url.port, 19000);
        assert_eq!(http_url.connect_addr, "runner.example:19000");

        let http_no_port = parse_addr("http://test-host").unwrap();
        assert_eq!(http_no_port.port, DEFAULT_PORT);
        assert_eq!(http_no_port.connect_addr, "test-host:17420");

        let v6_bare = parse_addr("[::1]").unwrap();
        assert_eq!(v6_bare.host, "::1");
        assert_eq!(v6_bare.port, DEFAULT_PORT);
        assert_eq!(v6_bare.connect_addr, "[::1]:17420");
        assert_eq!(v6_bare.display, "[::1]:17420");

        let v6_port = parse_addr("http://[::1]:18420").unwrap();
        assert_eq!(v6_port.host, "::1");
        assert_eq!(v6_port.port, 18420);
        assert_eq!(v6_port.connect_addr, "[::1]:18420");
    }

    #[test]
    fn parse_addr_rejects_unsafe_or_invalid_inputs() {
        for bad in [
            "",
            "   ",
            "test-host:17420 ",
            "test host:17420",
            "test-host\n:17420",
            "https://runner.example:17420",
            "socks5://runner.example:17420",
            "user:pass@runner.example:17420",
            "http://user@runner.example:17420",
            "runner.example:17420/v1/health",
            "http://runner.example:17420/path",
            "runner.example:17420?a=1",
            "runner.example:17420#frag",
            "runner.example:0",
            "runner.example:+17420",
            "runner.example:99999",
            "runner.example:",
            ":17420",
            "::1",
            "[not-v6]:17420",
            "[::1",
        ] {
            assert!(parse_addr(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn constant_time_eq_checks_exact_bytes() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }

    #[test]
    fn validate_rel_path_accepts_normal_and_rejects_traversal() {
        assert_eq!(
            validate_rel_path("collections/sub/case.json").unwrap(),
            PathBuf::from("collections/sub/case.json")
        );
        assert_eq!(
            validate_rel_path("codebaby.json").unwrap(),
            PathBuf::from("codebaby.json")
        );
        for bad in [
            "",
            ".",
            "..",
            "./a.json",
            "a/./b.json",
            "../a.json",
            "a/../b.json",
            "/etc/passwd",
            "a//b.json",
            "a/",
            "a\\b.json",
            "a\0b.json",
            "C:/a.json",
        ] {
            assert!(
                validate_rel_path(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn contract_types_serialize_with_camel_case_wire_format() {
        let frame = StreamFrame::Stdout {
            data_b64: "aGk=".into(),
        };
        let v = serde_json::to_value(&frame).unwrap();
        assert_eq!(v["type"], "stdout");
        assert_eq!(v["dataB64"], "aGk=");

        let done = StreamFrame::Done {
            exit_code: 1,
            cancelled: false,
            has_history: true,
            history_id: Some("123-cli-1".into()),
            has_html_report: true,
            has_output_dir: false,
        };
        let dv = serde_json::to_value(&done).unwrap();
        assert_eq!(dv["type"], "done");
        assert_eq!(dv["exitCode"], 1);
        assert_eq!(dv["hasHistory"], true);
        assert_eq!(dv["historyId"], "123-cli-1");
        assert_eq!(dv["hasHtmlReport"], true);
        assert_eq!(dv["hasOutputDir"], false);

        let hb = StreamFrame::Heartbeat { ts_ms: 42 };
        let hv = serde_json::to_value(&hb).unwrap();
        assert_eq!(hv["type"], "heartbeat");
        assert_eq!(hv["tsMs"], 42);
    }
}
