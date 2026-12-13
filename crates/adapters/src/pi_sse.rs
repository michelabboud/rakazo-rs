//! TS source: ~/projects/rakazo/packages/adapters/src/runtime/pi/stream/pi-runtime-stream.ts
//! Sister template: ~/projects/hermes-agent-rs/crates/hermes-llm/src/sse.rs
//! (`SseAccumulator`: byte-buffered lines, blank-line flush, multi-`data:`
//! reassembly, `[DONE]` terminal, choiceless usage chunks, split-chunk and
//! CRLF tolerance). Adapted to Rakazo's chat-completions delta shapes; the TS
//! pi-ai stream remains the spec on conflict.
//!
//! Incremental SSE parser for OpenAI-compatible `/chat/completions` streams.
//! Feed arbitrary byte chunks via [`SseAccumulator::push_bytes`]; each call
//! returns the [`SseChunk`]s completed by those bytes. Reasoning text is
//! surfaced only as a presence signal ([`SseChunk::Reasoning`]) because the
//! Rakazo `AgentRuntimeEvent::Thinking` lifecycle never carries reasoning
//! text (TS `Thinking` event doc in interfaces.ts).

use serde_json::Value;

/// One normalized piece of a chat-completions stream.
#[derive(Clone, Debug, PartialEq)]
pub enum SseChunk {
    /// `choices[].delta.content` fragment.
    Content(String),
    /// A `reasoning_content`/`reasoning` delta arrived (text suppressed).
    Reasoning,
    /// One `delta.tool_calls[]` fragment for accumulation by the caller.
    ToolDelta {
        /// Provider tool-call index within the response.
        index: u64,
        /// Tool-call id fragment (usually only on the first delta).
        id: Option<String>,
        /// Function-name fragment (usually only on the first delta).
        name: Option<String>,
        /// `function.arguments` fragment, concatenated by the caller.
        arguments: String,
    },
    /// A usage object (final choiceless chunk when `include_usage` is set).
    Usage(Value),
    /// Provider-reported stream error message (sanitization is the caller's job).
    Error(String),
    /// `finish_reason` from a choice: `stop`, `tool_calls`, `length`, ...
    Finish(String),
    /// `[DONE]` seen; nothing after it is parsed.
    Done,
}

/// Byte-buffered SSE accumulator (hermes-llm `SseAccumulator` pattern).
#[derive(Default)]
pub struct SseAccumulator {
    byte_buf: Vec<u8>,
    pending_data: Vec<String>,
    done: bool,
    finished: bool,
}

impl SseAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `[DONE]` was seen.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Feed one arbitrary byte chunk; returns chunks completed by it.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<SseChunk> {
        if self.done {
            return Vec::new();
        }
        self.byte_buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(pos) = self.byte_buf.iter().position(|b| *b == b'\n') {
            let line_bytes: Vec<u8> = self.byte_buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let line = line.trim_end_matches('\n').trim_end_matches('\r');
            out.extend(self.process_line(line));
            if self.done {
                self.byte_buf.clear();
                break;
            }
        }
        out
    }

    /// Flush at EOF: process a trailing unterminated line and any held
    /// complete payload. Idempotent; malformed held payloads are dropped.
    pub fn finish(&mut self) -> Vec<SseChunk> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let mut out = Vec::new();
        if !self.done {
            if !self.byte_buf.is_empty() {
                let line = String::from_utf8_lossy(&self.byte_buf).into_owned();
                self.byte_buf.clear();
                let line = line.trim_end_matches('\r');
                out.extend(self.process_line(line));
            }
            if !self.done && !self.pending_data.is_empty() {
                out.extend(self.flush_payload());
            }
        }
        out
    }

    fn process_line(&mut self, line: &str) -> Vec<SseChunk> {
        if line.is_empty() {
            // Blank line flushes the current event (SSE framing).
            return self.flush_payload();
        }
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.strip_prefix(' ').unwrap_or(data);
            self.pending_data.push(data.to_string());
            Vec::new()
        } else {
            // Comments (`:`), `event:`/`id:`/`retry:` lines: ignored.
            Vec::new()
        }
    }

    fn flush_payload(&mut self) -> Vec<SseChunk> {
        if self.pending_data.is_empty() {
            return Vec::new();
        }
        let payload = std::mem::take(&mut self.pending_data).join("\n");
        if payload.trim().is_empty() {
            return Vec::new(); // empty data: keepalive frame
        }
        if payload.trim() == "[DONE]" {
            self.done = true;
            return vec![SseChunk::Done];
        }
        parse_payload(&payload)
    }
}

/// Parse one JSON chat-completion chunk into zero or more stream pieces.
/// Malformed payloads yield nothing (hermes-llm drops them the same way).
fn parse_payload(payload: &str) -> Vec<SseChunk> {
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        return Vec::new();
    };
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(error) = obj.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        out.push(SseChunk::Error(message));
        return out;
    }
    if let Some(choices) = obj.get("choices").and_then(Value::as_array) {
        for choice in choices {
            let delta = choice.get("delta").unwrap_or(&Value::Null);
            if let Some(reasoning) = delta
                .get("reasoning_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    delta
                        .get("reasoning")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
            {
                let _ = reasoning; // presence only; text never leaves this module
                out.push(SseChunk::Reasoning);
            }
            if let Some(content) = delta.get("content").and_then(Value::as_str)
                && !content.is_empty()
            {
                out.push(SseChunk::Content(content.to_string()));
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                    let function = call.get("function");
                    out.push(SseChunk::ToolDelta {
                        index,
                        id: call.get("id").and_then(Value::as_str).map(str::to_string),
                        name: function
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        arguments: function
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                }
            }
            if let Some(finish) = choice.get("finish_reason").and_then(Value::as_str)
                && !finish.is_empty()
            {
                out.push(SseChunk::Finish(finish.to_string()));
            }
        }
    }
    if let Some(usage) = obj.get("usage").filter(|u| !u.is_null()) {
        out.push(SseChunk::Usage(usage.clone()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_chunks_and_done() {
        let mut acc = SseAccumulator::new();
        assert!(
            acc.push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"Hel")
                .is_empty()
        );
        let events = acc.push_bytes(
            b"lo\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\" world\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        assert_eq!(
            events,
            vec![
                SseChunk::Content("Hello".to_string()),
                SseChunk::Content(" world".to_string()),
                SseChunk::Finish("stop".to_string()),
                SseChunk::Done,
            ]
        );
        assert!(acc.is_done());
        // Anything after [DONE] is ignored.
        assert!(
            acc.push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"late\"}}]}\n\n")
                .is_empty()
        );
    }

    #[test]
    fn reasoning_tool_and_usage_chunks() {
        let mut acc = SseAccumulator::new();
        let events = acc.push_bytes(
            b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\",\"content\":\"\"},\"finish_reason\":null}]}\n\n\
              data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"file_read\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n\
              data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"/x\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
              data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4,\"total_tokens\":13}}\n\n\
              data: [DONE]\n\n",
        );
        assert_eq!(events[0], SseChunk::Reasoning);
        assert_eq!(
            events[1],
            SseChunk::ToolDelta {
                index: 0,
                id: Some("call_1".to_string()),
                name: Some("file_read".to_string()),
                arguments: String::new(),
            }
        );
        assert_eq!(
            events[2],
            SseChunk::ToolDelta {
                index: 0,
                id: None,
                name: None,
                arguments: "{\"path\":\"/x\"}".to_string(),
            }
        );
        assert_eq!(events[3], SseChunk::Finish("tool_calls".to_string()));
        assert!(matches!(events[4], SseChunk::Usage(_)));
        assert_eq!(events[5], SseChunk::Done);
    }

    #[test]
    fn a_stop_frame_needs_no_delta() {
        let mut acc = SseAccumulator::new();
        assert_eq!(
            acc.push_bytes(b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n"),
            vec![SseChunk::Finish("stop".into())],
        );
    }

    #[test]
    fn crlf_keepalives_and_error_payloads() {
        let mut acc = SseAccumulator::new();
        let events = acc.push_bytes(
            b": ping\r\n\r\ndata:\r\n\r\ndata: {\"error\":{\"message\":\"boom\"}}\r\n\r\ndata: [DONE]\r\n\r\n",
        );
        assert_eq!(
            events,
            vec![SseChunk::Error("boom".to_string()), SseChunk::Done]
        );
    }

    #[test]
    fn finish_flushes_unterminated_line() {
        let mut acc = SseAccumulator::new();
        assert_eq!(
            acc.push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]"),
            vec![SseChunk::Content("x".to_string()), SseChunk::Finish("stop".to_string())]
        );
        assert_eq!(acc.finish(), vec![SseChunk::Done]);
        assert!(acc.finish().is_empty());
    }
}
