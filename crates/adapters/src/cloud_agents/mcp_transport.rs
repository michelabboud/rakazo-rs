//! The streamable-HTTP MCP transport the T3 Code
//! provider speaks (TOOL-26): one initialize
//! handshake, the initialized notification, then
//! one `tools/call` or `tools/list`, over the
//! pinned-DNS safe fetch — the endpoint is named
//! by the connecting user, so the SSRF guard of
//! `safe_http` applies. TS source:
//! `mcp/remote-mcp.ts` (`callRemoteMcpTool` /
//! `listRemoteMcpTools` without the session pool;
//! T3 calls connect per operation there too).

use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::safe_http::{
    SafeHttpOptions, SafeHttpRequest, SystemResolver, fetch_safe_http_request,
};
use crate::types::AbortSignal;

/// How an MCP call failed, with the classes the
/// provider maps (TS `StreamableHTTPError` carries
/// the HTTP status; `McpError` the JSON-RPC code).
#[derive(Clone, Debug, PartialEq)]
pub enum McpCallError {
    /// An HTTP status came back.
    Http { code: u16, retry_after: Option<Duration> },
    /// The server answered a JSON-RPC error.
    Rpc { code: i64 },
    /// Network, deadline, abort, or an unreadable
    /// answer. Bodies never surface.
    Transport,
}

impl McpCallError {
    pub fn invalid_params(&self) -> bool {
        matches!(self, McpCallError::Rpc { code: -32602 })
    }
}

/// One MCP operation against one endpoint.
#[async_trait]
pub trait McpTransport: Send + Sync {
    /// `tools/list`; returns the tool objects.
    async fn list_tools(
        &self,
        endpoint: &str,
        token: Option<&str>,
        timeout: Duration,
        signal: &AbortSignal,
    ) -> Result<Vec<Value>, McpCallError>;

    /// `tools/call`; returns the result envelope
    /// (`{isError, structuredContent, content}`).
    async fn call_tool(
        &self,
        endpoint: &str,
        token: Option<&str>,
        tool: &str,
        args: &Value,
        timeout: Duration,
        signal: &AbortSignal,
    ) -> Result<Value, McpCallError>;
}

const PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// The production transport over `safe_http`
/// (system resolution, pinned per request).
pub struct SafeHttpMcpTransport;

impl SafeHttpMcpTransport {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SafeHttpMcpTransport {
    fn default() -> Self {
        Self::new()
    }
}

struct Step {
    body: Vec<u8>,
    session_id: Option<String>,
}

fn retry_after(headers: &[(String, String)]) -> Option<Duration> {
    let value = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))?
        .1
        .trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        let seconds: u64 = value.parse().ok()?;
        Some(Duration::from_millis(seconds.saturating_mul(1_000)))
    } else {
        None
    }
}

fn port_of(endpoint: &str) -> u16 {
    reqwest::Url::parse(endpoint)
        .ok()
        .and_then(|url| url.port())
        .unwrap_or(443)
}

impl SafeHttpMcpTransport {
    async fn post(
        &self,
        endpoint: &str,
        token: Option<&str>,
        payload: &Value,
        session_id: Option<&str>,
        deadline: Instant,
        signal: &AbortSignal,
    ) -> Result<Step, McpCallError> {
        if signal.is_aborted() {
            return Err(McpCallError::Transport);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(McpCallError::Transport);
        }
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream".parse().map_err(|_| McpCallError::Transport)?,
        );
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "application/json".parse().map_err(|_| McpCallError::Transport)?,
        );
        if let Some(token) = token.filter(|text| !text.is_empty()) {
            headers.insert(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {token}").parse().map_err(|_| McpCallError::Transport)?,
            );
        }
        if let Some(session_id) = session_id {
            headers.insert(
                "Mcp-Session-Id",
                session_id.parse().map_err(|_| McpCallError::Transport)?,
            );
            headers.insert(
                "MCP-Protocol-Version",
                PROTOCOL_VERSION.parse().map_err(|_| McpCallError::Transport)?,
            );
        }
        let port = port_of(endpoint);
        let response = fetch_safe_http_request(
            endpoint,
            SafeHttpRequest {
                method: reqwest::Method::POST,
                headers,
                body: Some(payload.to_string().into_bytes()),
            },
            SafeHttpOptions {
                allowed_ports: &[port],
                timeout: remaining,
                max_response_bytes: MAX_RESPONSE_BYTES,
            },
            &SystemResolver,
        )
        .await
        .map_err(|_| McpCallError::Transport)?;
        if response.truncated {
            return Err(McpCallError::Transport);
        }
        let status = response.status.as_u16();
        if !(200..300).contains(&status) {
            return Err(McpCallError::Http {
                code: status,
                retry_after: retry_after(&response.headers),
            });
        }
        let session_id = response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("mcp-session-id"))
            .map(|(_, value)| value.clone());
        Ok(Step {
            body: response.body,
            session_id,
        })
    }

    async fn operate(
        &self,
        endpoint: &str,
        token: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
        signal: &AbortSignal,
    ) -> Result<Value, McpCallError> {
        let deadline = Instant::now() + timeout;
        let initialized = self
            .post(
                endpoint,
                token,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": PROTOCOL_VERSION,
                        "capabilities": {},
                        "clientInfo": { "name": "rakazo", "version": "0.1.0" },
                    },
                }),
                None,
                deadline,
                signal,
            )
            .await?;
        let session_id = initialized.session_id.clone();
        // The handshake result itself must parse.
        let _ = rpc_result(&initialized.body, 1)?;
        self.post(
            endpoint,
            token,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            session_id.as_deref(),
            deadline,
            signal,
        )
        .await?;
        let step = self
            .post(
                endpoint,
                token,
                &json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params }),
                session_id.as_deref(),
                deadline,
                signal,
            )
            .await?;
        rpc_result(&step.body, 2)
    }
}

/// One JSON-RPC answer out of a JSON body or an
/// SSE stream: an `error` maps to its code, a
/// `result` is returned, anything else is unreadable.
fn rpc_result(body: &[u8], id: i64) -> Result<Value, McpCallError> {
    let text = std::str::from_utf8(body).map_err(|_| McpCallError::Transport)?;
    let mut candidates: Vec<Value> = Vec::new();
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        candidates.push(value);
    } else {
        for line in text.lines() {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(data) {
                candidates.push(value);
            }
        }
    }
    for value in &candidates {
        if value.get("id").and_then(Value::as_i64) != Some(id) && !candidates.is_empty() {
            // Responses for other ids are skipped;
            // a lone answer without an id still counts.
            if value.get("id").is_some() {
                continue;
            }
        }
        if let Some(error) = value.get("error") {
            let code = error
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            return Err(McpCallError::Rpc { code });
        }
        if let Some(result) = value.get("result") {
            return Ok(result.clone());
        }
        return Err(McpCallError::Transport);
    }
    Err(McpCallError::Transport)
}

#[async_trait]
impl McpTransport for SafeHttpMcpTransport {
    async fn list_tools(
        &self,
        endpoint: &str,
        token: Option<&str>,
        timeout: Duration,
        signal: &AbortSignal,
    ) -> Result<Vec<Value>, McpCallError> {
        let result = self
            .operate(endpoint, token, "tools/list", json!({}), timeout, signal)
            .await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or(McpCallError::Transport)?;
        Ok(tools.clone())
    }

    async fn call_tool(
        &self,
        endpoint: &str,
        token: Option<&str>,
        tool: &str,
        args: &Value,
        timeout: Duration,
        signal: &AbortSignal,
    ) -> Result<Value, McpCallError> {
        let mut result = self
            .operate(
                endpoint,
                token,
                "tools/call",
                json!({ "name": tool, "arguments": args }),
                timeout,
                signal,
            )
            .await?;
        // The SDK result defaults `isError` to
        // false when the server omits it.
        if let Some(object) = result.as_object_mut()
            && !object.contains_key("isError")
        {
            object.insert("isError".to_owned(), Value::Bool(false));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_errors_and_sse_parse() {
        assert_eq!(
            rpc_result(br#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"x"}}"#, 2),
            Err(McpCallError::Rpc { code: -32602 })
        );
        let sse = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(rpc_result(sse, 2), Ok(json!({ "ok": true })));
        assert_eq!(rpc_result(b"not json", 2), Err(McpCallError::Transport));
    }
}
