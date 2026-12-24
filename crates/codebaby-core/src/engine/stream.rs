//! HTTP 流式响应解析（SSE / NDJSON / Chunk）与基础数据结构
use super::Frame;
use serde::{Deserialize, Serialize};

/// 流式解析格式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamFormat {
    #[default]
    Auto,
    Sse,
    Ndjson,
    Chunk,
}

impl StreamFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            StreamFormat::Auto => "auto",
            StreamFormat::Sse => "sse",
            StreamFormat::Ndjson => "ndjson",
            StreamFormat::Chunk => "chunk",
        }
    }
}

impl std::fmt::Display for StreamFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 流式响应停止原因
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    #[default]
    Eof,
    Until,
    MaxEvents,
    Cancelled,
    IdleTimeout,
    Timeout,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Eof => "eof",
            StopReason::Until => "until",
            StopReason::MaxEvents => "max_events",
            StopReason::Cancelled => "cancelled",
            StopReason::IdleTimeout => "idle_timeout",
            StopReason::Timeout => "timeout",
        }
    }
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 渲染后的流式执行选项
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamOptions {
    pub format: StreamFormat,
    pub idle_timeout_ms: Option<u64>,
    pub max_events: Option<usize>,
    pub until: Option<String>,
    pub concat: Option<String>,
}

/// 流式响应汇总（无 rename_all，字段名与历史快照保持 snake_case 一致）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSummary {
    pub format: StreamFormat,
    pub ttfb_ms: u64,
    pub event_count: usize,
    pub stop_reason: StopReason,
    pub concat_text: String,
    pub concat_truncated: bool,
}

/// 引擎层流式实时回调事件（由 runner 层脱敏后转为 `RunEvent`）
#[derive(Debug, Clone)]
pub enum StreamCallbackEvent {
    Started {
        status: u16,
        format: StreamFormat,
        ttfb_ms: u64,
        headers: Vec<(String, String)>,
    },
    Frame(Frame),
}

/// 按状态码、响应头与请求配置判定流式格式（仅 2xx 进入流式）
pub fn detect_format(
    status: u16,
    headers: &[(String, String)],
    req: Option<&StreamOptions>,
) -> Option<StreamFormat> {
    if !(200..300).contains(&status) {
        return None;
    }
    if let Some(opts) = req {
        match opts.format {
            StreamFormat::Auto => {}
            explicit => return Some(explicit),
        }
    }
    let ct = headers
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str())?;
    let media_type = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match media_type.as_str() {
        "text/event-stream" => Some(StreamFormat::Sse),
        "application/x-ndjson" | "application/jsonl" => Some(StreamFormat::Ndjson),
        _ => None,
    }
}

/// 跨 chunk 增量 UTF-8 拼装器：尾部不完整多字节序列暂存至下一块，不产生伪 `\u{FFFD}`
#[derive(Debug, Default)]
pub struct Utf8Assembler {
    pending: Vec<u8>,
}

impl Utf8Assembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入字节，返回尽可能多的完整 UTF-8 文本；尾部不完整的多字节序列暂存至下一次
    pub fn push(&mut self, bytes: &[u8]) -> String {
        if bytes.is_empty() {
            return String::new();
        }
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(s) => {
                    out.push_str(s);
                    self.pending.clear();
                    break;
                }
                Err(e) => {
                    let valid_up_to = e.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = std::str::from_utf8(&self.pending[..valid_up_to])
                            .expect("valid_up_to 之前必然合法 UTF-8");
                        out.push_str(valid);
                    }
                    match e.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{FFFD}');
                            self.pending.drain(..valid_up_to + invalid_len);
                        }
                        None => {
                            self.pending.drain(..valid_up_to);
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// 流结束时冲刷残留不完整字节（若有则转为 `\u{FFFD}`）
    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let s = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        s
    }
}

/// 增量流式解码器（SSE / NDJSON / Chunk）
#[derive(Debug)]
pub struct StreamDecoder {
    format: StreamFormat,
    concat_path: Option<String>,
    utf8: Utf8Assembler,
    bom_checked: bool,
    pending_cr: bool,
    line_buf: String,
    // SSE 状态（RFC 8895）
    sse_event: Option<String>,
    sse_data: Vec<String>,
    sse_last_id: Option<String>,
    // 汇总计数与拼接文本
    event_count: usize,
    concat_text: String,
}

impl StreamDecoder {
    pub fn new(format: StreamFormat, concat_path: Option<String>) -> Self {
        Self {
            format,
            concat_path,
            utf8: Utf8Assembler::new(),
            bom_checked: false,
            pending_cr: false,
            line_buf: String::new(),
            sse_event: None,
            sse_data: Vec::new(),
            sse_last_id: None,
            event_count: 0,
            concat_text: String::new(),
        }
    }

    pub fn push(&mut self, bytes: &[u8], at_ms: u64) -> Vec<Frame> {
        let text = self.utf8.push(bytes);
        self.push_text(&text, at_ms)
    }

    pub fn finish(&mut self, at_ms: u64) -> Vec<Frame> {
        let tail = self.utf8.finish();
        let mut out = self.push_text(&tail, at_ms);
        // NDJSON 在 EOF 时冲刷无尾换行的末行；SSE 按 RFC 8895 仅空行派发，残余不派发
        if self.format == StreamFormat::Ndjson {
            let rem = std::mem::take(&mut self.line_buf);
            let trimmed = rem.trim();
            if !trimmed.is_empty() {
                let frame = Frame {
                    sent: false,
                    kind: "ndjson".into(),
                    data: trimmed.to_string(),
                    event: None,
                    id: None,
                    at_ms,
                };
                self.record_event(&frame);
                out.push(frame);
            }
        }
        out
    }

    pub fn event_count(&self) -> usize {
        self.event_count
    }

    pub fn concat_text(&self) -> &str {
        &self.concat_text
    }

    fn push_text(&mut self, text: &str, at_ms: u64) -> Vec<Frame> {
        if text.is_empty() {
            return vec![];
        }
        let text = if !self.bom_checked {
            self.bom_checked = true;
            text.strip_prefix('\u{FEFF}').unwrap_or(text)
        } else {
            text
        };
        if text.is_empty() {
            return vec![];
        }
        match self.format {
            StreamFormat::Chunk => {
                let frame = Frame {
                    sent: false,
                    kind: "chunk".into(),
                    data: text.to_string(),
                    event: None,
                    id: None,
                    at_ms,
                };
                self.record_event(&frame);
                vec![frame]
            }
            StreamFormat::Sse | StreamFormat::Ndjson | StreamFormat::Auto => {
                let mut out = vec![];
                for ch in text.chars() {
                    if self.pending_cr {
                        self.pending_cr = false;
                        if ch == '\n' {
                            continue;
                        }
                    }
                    if ch == '\r' {
                        self.pending_cr = true;
                        let line = std::mem::take(&mut self.line_buf);
                        self.on_line(&line, at_ms, &mut out);
                    } else if ch == '\n' {
                        let line = std::mem::take(&mut self.line_buf);
                        self.on_line(&line, at_ms, &mut out);
                    } else {
                        self.line_buf.push(ch);
                    }
                }
                out
            }
        }
    }

    fn on_line(&mut self, line: &str, at_ms: u64, out: &mut Vec<Frame>) {
        if self.format == StreamFormat::Ndjson {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return;
            }
            let frame = Frame {
                sent: false,
                kind: "ndjson".into(),
                data: trimmed.to_string(),
                event: None,
                id: None,
                at_ms,
            };
            self.record_event(&frame);
            out.push(frame);
            return;
        }
        // SSE（RFC 8895）
        if line.is_empty() {
            if !self.sse_data.is_empty() {
                let data = self.sse_data.join("\n");
                self.sse_data.clear();
                let event = self.sse_event.take();
                let id = self.sse_last_id.clone();
                let frame = Frame {
                    sent: false,
                    kind: "sse".into(),
                    data,
                    event,
                    id,
                    at_ms,
                };
                self.record_event(&frame);
                out.push(frame);
            } else {
                self.sse_event = None;
            }
            return;
        }
        if let Some(rest) = line.strip_prefix(':') {
            let comment = rest.strip_prefix(' ').unwrap_or(rest).to_string();
            out.push(Frame {
                sent: false,
                kind: "comment".into(),
                data: comment,
                event: None,
                id: None,
                at_ms,
            });
            return;
        }
        let (field, raw_val) = match line.find(':') {
            Some(idx) => (&line[..idx], &line[idx + 1..]),
            None => (line, ""),
        };
        let val = raw_val.strip_prefix(' ').unwrap_or(raw_val);
        match field {
            "event" => {
                self.sse_event = if val.is_empty() {
                    None
                } else {
                    Some(val.to_string())
                };
            }
            "data" => {
                self.sse_data.push(val.to_string());
            }
            "id" => {
                if !val.contains('\0') {
                    self.sse_last_id = if val.is_empty() {
                        None
                    } else {
                        Some(val.to_string())
                    };
                }
            }
            "retry" => {}
            _ => {}
        }
    }

    fn record_event(&mut self, frame: &Frame) {
        self.event_count += 1;
        if let Some(piece) = extract_concat_piece(&frame.data, self.concat_path.as_deref()) {
            self.concat_text.push_str(&piece);
        }
    }
}

/// 从单条帧数据中提取拼接片段（`path` 为空或 `"$"` 时取整段 `data`）
pub fn extract_concat_piece(data: &str, path: Option<&str>) -> Option<String> {
    let p = path.map(str::trim).filter(|s| !s.is_empty() && *s != "$");
    let Some(p) = p else {
        return Some(data.to_string());
    };
    let val: serde_json::Value = serde_json::from_str(data).ok()?;
    let picked = crate::expect::select_value(&val, p).ok()??;
    match picked {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// 将帧列表按指定 JSON 路径（或原文）拼接为文本（自动跳过 `comment` 心跳帧）
pub fn concat_frames(frames: &[Frame], path: Option<&str>) -> String {
    let mut out = String::new();
    for f in frames {
        if f.kind == "comment" {
            continue;
        }
        if let Some(piece) = extract_concat_piece(&f.data, path) {
            out.push_str(&piece);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_format_rules() {
        let h = |ct: &str| vec![("Content-Type".to_string(), ct.to_string())];
        assert_eq!(
            detect_format(200, &h("text/event-stream"), None),
            Some(StreamFormat::Sse)
        );
        assert_eq!(
            detect_format(200, &h("TEXT/EVENT-STREAM; charset=utf-8"), None),
            Some(StreamFormat::Sse)
        );
        assert_eq!(
            detect_format(201, &h("application/x-ndjson; charset=utf-8"), None),
            Some(StreamFormat::Ndjson)
        );
        assert_eq!(
            detect_format(200, &h("application/jsonl"), None),
            Some(StreamFormat::Ndjson)
        );
        // 非 2xx 一律回落
        assert_eq!(detect_format(401, &h("text/event-stream"), None), None);
        assert_eq!(detect_format(500, &h("application/x-ndjson"), None), None);
        let force_chunk = StreamOptions {
            format: StreamFormat::Chunk,
            ..Default::default()
        };
        assert_eq!(
            detect_format(400, &h("text/plain"), Some(&force_chunk)),
            None
        );
        // 普通 2xx 未显式指定 format 时不进流式
        assert_eq!(detect_format(200, &h("application/json"), None), None);
        assert_eq!(detect_format(200, &h("text/plain"), None), None);
        // 显式 format 强制进入对应解析（含无 Content-Type）
        assert_eq!(
            detect_format(200, &h("text/plain"), Some(&force_chunk)),
            Some(StreamFormat::Chunk)
        );
        assert_eq!(
            detect_format(200, &[], Some(&force_chunk)),
            Some(StreamFormat::Chunk)
        );
    }

    #[test]
    fn sse_single_byte_chunks_rfc8895_and_utf8() {
        let raw = "\u{FEFF}: keepalive\r\nid: 10\r\nevent: delta\r\ndata: 你好\r\ndata:\r\ndata: 世界😀\r\n\r\nid: bad\0id\nretry: 3000\ndata: 第二条\n\ndata: 未闭合残余";
        let mut dec = StreamDecoder::new(StreamFormat::Sse, None);
        let mut frames = vec![];
        for (i, b) in raw.as_bytes().iter().enumerate() {
            frames.extend(dec.push(&[*b], i as u64));
        }
        frames.extend(dec.finish(999));

        assert!(
            frames.iter().all(|f| !f.data.contains('\u{FFFD}')),
            "{frames:?}"
        );
        // 1 comment + 2 sse events; 尾随未闭合块不派发
        assert_eq!(frames.len(), 3, "{frames:?}");
        assert_eq!(frames[0].kind, "comment");
        assert_eq!(frames[0].data, "keepalive");
        assert_eq!(frames[0].event, None);
        assert_eq!(frames[0].id, None);

        assert_eq!(frames[1].kind, "sse");
        assert_eq!(frames[1].event.as_deref(), Some("delta"));
        assert_eq!(frames[1].id.as_deref(), Some("10"));
        assert_eq!(frames[1].data, "你好\n\n世界😀");

        // 含 \0 的 id 被忽略，沿用上一条持久 id: "10"；retry 不发帧
        assert_eq!(frames[2].kind, "sse");
        assert_eq!(frames[2].event, None);
        assert_eq!(frames[2].id.as_deref(), Some("10"));
        assert_eq!(frames[2].data, "第二条");

        // event_count 不计心跳
        assert_eq!(dec.event_count(), 2);
        assert_eq!(dec.concat_text(), "你好\n\n世界😀第二条");
    }

    #[test]
    fn ndjson_skips_blank_lines_and_flushes_trailing_line() {
        let raw = "\n{\"n\":1,\"t\":\"中\"}\r\n  \r\n{\"n\":2,\"t\":\"😀\"}";
        let mut dec = StreamDecoder::new(StreamFormat::Ndjson, Some("t".into()));
        let mut frames = vec![];
        for b in raw.as_bytes() {
            frames.extend(dec.push(&[*b], 1));
        }
        frames.extend(dec.finish(2));
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert_eq!(frames[0].kind, "ndjson");
        assert_eq!(frames[0].data, r#"{"n":1,"t":"中"}"#);
        assert_eq!(frames[1].data, r#"{"n":2,"t":"😀"}"#);
        assert_eq!(dec.event_count(), 2);
        assert_eq!(dec.concat_text(), "中😀");
    }

    #[test]
    fn chunk_decoder_handles_split_utf8() {
        let mut dec = StreamDecoder::new(StreamFormat::Chunk, None);
        let bytes = "你好😀".as_bytes();
        let mut out = String::new();
        for b in bytes {
            for f in dec.push(&[*b], 1) {
                assert_eq!(f.kind, "chunk");
                assert!(!f.data.contains('\u{FFFD}'));
                out.push_str(&f.data);
            }
        }
        for f in dec.finish(2) {
            out.push_str(&f.data);
        }
        assert_eq!(out, "你好😀");
        assert_eq!(dec.concat_text(), "你好😀");
    }

    #[test]
    fn concat_frames_extracts_path_and_skips_comments() {
        let frames = vec![
            Frame {
                sent: false,
                kind: "comment".into(),
                data: "ping".into(),
                event: None,
                id: None,
                at_ms: 1,
            },
            Frame {
                sent: false,
                kind: "sse".into(),
                data: r#"{"choices":[{"delta":{"content":"Hel"}}]}"#.into(),
                event: None,
                id: None,
                at_ms: 2,
            },
            Frame {
                sent: false,
                kind: "sse".into(),
                data: r#"{"choices":[{"delta":{"content":"lo"}}]}"#.into(),
                event: None,
                id: None,
                at_ms: 3,
            },
            Frame {
                sent: false,
                kind: "sse".into(),
                data: "[DONE]".into(),
                event: None,
                id: None,
                at_ms: 4,
            },
        ];
        assert_eq!(
            concat_frames(&frames, Some("choices[0].delta.content")),
            "Hello"
        );
        assert_eq!(
            concat_frames(&frames, None),
            r#"{"choices":[{"delta":{"content":"Hel"}}]}{"choices":[{"delta":{"content":"lo"}}]}[DONE]"#
        );
    }
}
