//! TS source: ~/projects/rakazo/apps/cli/src/sse.ts
//!
//! Splits a server-sent event stream into events; comments and keep-alives
//! are dropped. The line grammar matches `readEvents`: a blank line
//! dispatches the pending event (only when it carries data), `data:`
//! strips exactly one leading space, `event:` trims, a stream closed
//! without the blank line still ends its last event, and a cut-off final
//! line is dropped. Same grammar as the sister template in
//! `~/projects/hermes-agent-rs/crates/hermes-llm/src/sse.rs`
//! (hermes-llm), adapted here as a small local parser fed by reqwest
//! chunks; the TS file above remains the spec.

/// One server-sent event: the `event:` name (default `"message"`) and the
/// joined `data:` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerSentEvent {
    pub(crate) event: String,
    pub(crate) data: String,
}

/// Incremental SSE parser (TS `readEvents` as a struct). Feed raw stream
/// chunks with [`SseParser::push_bytes`]; call [`SseParser::finish`] at
/// EOF to flush a pending event whose blank line never arrived.
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    /// Bytes of an UTF-8 sequence split across chunks (the TS decoder
    /// streams, so a split codepoint must not corrupt).
    pending: Vec<u8>,
    /// Text not yet terminated by `\n`.
    buffer: String,
    event: String,
    data: Vec<String>,
}

impl SseParser {
    pub(crate) fn new() -> Self {
        Self {
            event: "message".to_string(),
            ..Self::default()
        }
    }

    /// Feed one stream chunk; returns every event completed by it.
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> Vec<ServerSentEvent> {
        self.pending.extend_from_slice(bytes);
        let text = match std::str::from_utf8(&self.pending) {
            Ok(valid) => {
                let owned = valid.to_owned();
                self.pending.clear();
                owned
            }
            Err(error) if error.error_len().is_none() => {
                // Incomplete trailing sequence: decode up to it, keep the rest.
                let valid_up_to = error.valid_up_to();
                let owned = String::from_utf8_lossy(&self.pending[..valid_up_to]).into_owned();
                self.pending.drain(..valid_up_to);
                owned
            }
            Err(_) => {
                let owned = String::from_utf8_lossy(&self.pending).into_owned();
                self.pending.clear();
                owned
            }
        };
        self.push_str(&text)
    }

    fn push_str(&mut self, chunk: &str) -> Vec<ServerSentEvent> {
        let mut events = Vec::new();
        self.buffer.push_str(chunk);
        while let Some(newline) = self.buffer.find('\n') {
            let mut line: String = self.buffer.drain(..=newline).collect();
            line.pop(); // the `\n`
            if line.ends_with('\r') {
                line.pop();
            }
            if line.is_empty() {
                events.extend(self.take_event());
            } else if let Some(value) = line.strip_prefix("data:") {
                self.data
                    .push(value.strip_prefix(' ').unwrap_or(value).to_string());
            } else if let Some(value) = line.strip_prefix("event:") {
                self.event = value.trim().to_string();
            }
            // Anything else (comments, keep-alives, unknown fields) is dropped.
        }
        events
    }

    /// End of stream: a pending event still counts; a cut-off last line
    /// (still sitting in the buffer) is dropped.
    pub(crate) fn finish(&mut self) -> Vec<ServerSentEvent> {
        self.buffer.clear();
        self.pending.clear();
        self.take_event()
    }

    fn take_event(&mut self) -> Vec<ServerSentEvent> {
        let mut events = Vec::new();
        if !self.data.is_empty() {
            events.push(ServerSentEvent {
                event: std::mem::take(&mut self.event),
                data: self.data.join("\n"),
            });
        } else {
            self.event.clear();
        }
        self.event = "message".to_string();
        self.data.clear();
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(chunks: &[&str]) -> Vec<ServerSentEvent> {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.push_bytes(chunk.as_bytes()));
        }
        events.extend(parser.finish());
        events
    }

    // TS client.test.ts: joins events split across chunks, skips keep-alives.
    #[test]
    fn joins_events_split_across_chunks_and_skips_keep_alives() {
        let events = collect(&[
            "event: task\nda",
            "ta: {\"a\":1}\n\n: keep-alive\n\n",
            "data: [DONE]\r\n\r\n",
        ]);
        assert_eq!(
            events,
            [
                ServerSentEvent {
                    event: "task".to_string(),
                    data: "{\"a\":1}".to_string()
                },
                ServerSentEvent {
                    event: "message".to_string(),
                    data: "[DONE]".to_string()
                },
            ]
        );
    }

    // TS client.test.ts: EOF ends the last event; a cut-off line is dropped.
    #[test]
    fn ends_last_event_at_eof_and_drops_cut_off_line() {
        let events = collect(&["data: [DONE]\ndata: {\"cho"]);
        assert_eq!(
            events,
            [ServerSentEvent {
                event: "message".to_string(),
                data: "[DONE]".to_string()
            }]
        );
    }

    #[test]
    fn joins_multiple_data_lines_with_newline() {
        let events = collect(&["data: first\ndata: second\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "first\nsecond");
    }

    #[test]
    fn empty_stream_yields_nothing() {
        assert!(collect(&[]).is_empty());
        assert!(collect(&["\n\n: only a comment\n\n"]).is_empty());
    }
}
