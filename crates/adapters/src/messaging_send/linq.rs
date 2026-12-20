//! Linq (SMS/iMessage/RCS) sends (MSG-6): `messages.create` for a
//! pending handle, `chats.messages.send` for an existing chat,
//! attachments through the two-step upload. Wire shapes come from
//! the pinned `@linqapp/chat-sdk-adapter@0.5.1` +
//! `@linqapp/sdk@0.47.0` tarballs (the TS checkout's vendor package
//! is not installed; MSG-6 open point: a live check with a test
//! line is still owed). Every send leaves from the connection's
//! own line (L1): the `from` injection rides `messages.create`,
//! exactly where TS puts it. One try, 10 s (L2); 400/401/403/404/
//! 422 permanent (L4), waits from the `Retry-After` header (L2).

use serde_json::{Map, Value, json};

use crate::messaging_registry::ResolvedThread;
use crate::messaging_rest::{
    PlatformConfig, RequestSpec, clamp_linq_idempotency_key, decode_linq_thread_id,
    is_permanent_linq_send_error, linq_create_params, linq_transport,
};

use super::http::{self, RawRequest, RawResponse};
use super::{PlatformSender, SendError, SendFile, SentMessage};

const DEFAULT_BASE_URL: &str = "https://api.linqapp.com/api/partner";

struct LinqAccess {
    api_key: String,
    line_number: String,
    base_url: String,
}

fn access(resolved: &ResolvedThread) -> Result<LinqAccess, SendError> {
    match &resolved.mount.config {
        PlatformConfig::Linq {
            api_key,
            phone_number,
            base_url,
            ..
        } => {
            let base_url = base_url
                .clone()
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
            // A non-https base makes the connection unusable (L1);
            // retrying cannot fix configuration.
            let usable = reqwest::Url::parse(&base_url)
                .is_ok_and(|url| url.scheme() == "https" && url.host_str().is_some());
            if !usable {
                return Err(SendError::permanent("Linq baseUrl must use https://"));
            }
            Ok(LinqAccess {
                api_key: api_key.clone(),
                line_number: phone_number.clone(),
                base_url: base_url.trim_end_matches('/').to_owned(),
            })
        }
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}

fn auth_spec(access: &LinqAccess, url: String, body: Value) -> RequestSpec {
    RequestSpec {
        provider: "linq".into(),
        method: "POST".into(),
        url,
        headers: vec![
            (
                "authorization".to_owned(),
                format!("Bearer {}", access.api_key),
            ),
            ("content-type".to_owned(), "application/json".to_owned()),
        ],
        body,
    }
}

/// Linq classification (L4): the five permanent statuses, every
/// other failure retries with the honored wait (L2).
fn classify(resp: &RawResponse) -> Result<Value, SendError> {
    if (200..300).contains(&resp.status) {
        return Ok(resp.body.clone());
    }
    if is_permanent_linq_send_error(resp.status) {
        return Err(SendError::permanent(format!(
            "provider refused send: HTTP {}",
            resp.status
        )));
    }
    Err(SendError {
        permanent: false,
        paused: false,
        retry_after_ms: http::capped_retry_after(resp.retry_after),
        message: format!("provider transient HTTP {}", resp.status),
    })
}

fn sent_id(answer: &Value) -> String {
    match answer.get("message").and_then(|m| m.get("id")) {
        Some(Value::String(id)) => id.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

impl PlatformSender {
    pub(super) async fn linq_send(
        &self,
        resolved: &ResolvedThread,
        body: &str,
        file: Option<&SendFile>,
        idempotency_key: Option<&str>,
    ) -> Result<SentMessage, SendError> {
        let access = access(resolved)?;
        let decoded = decode_linq_thread_id(&resolved.native_thread_id)
            .map_err(|_| SendError::transient("invalid linq thread id"))?;

        let mut parts: Vec<Value> = Vec::new();
        let text = body.trim();
        if !text.is_empty() {
            parts.push(json!({ "type": "text", "value": text }));
        }
        if let Some(file) = file {
            let attachment_id = self.linq_upload(&access, file).await?;
            parts.push(json!({ "type": "media", "attachment_id": attachment_id }));
        }
        if parts.is_empty() {
            return Err(SendError::transient(
                "Linq message must include text or media",
            ));
        }
        let mut message = Map::new();
        message.insert("parts".to_owned(), Value::Array(parts));
        if let Some(key) = idempotency_key {
            message.insert(
                "idempotency_key".to_owned(),
                json!(clamp_linq_idempotency_key(key)),
            );
        }

        let spec = if let Some(handle) = &decoded.pending_handle {
            let mut params = Map::new();
            params.insert("to".to_owned(), json!([handle]));
            params.insert("message".to_owned(), Value::Object(message));
            auth_spec(
                &access,
                format!("{}/v3/messages", access.base_url),
                linq_create_params(&access.line_number, params),
            )
        } else {
            auth_spec(
                &access,
                format!(
                    "{}/v3/chats/{}/messages",
                    access.base_url,
                    super::pct_encode(&decoded.chat_id)
                ),
                json!({ "message": Value::Object(message) }),
            )
        };
        let resp = self
            .http()
            .execute_spec(&spec, http::BOUNDED_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let answer = classify(&resp)?;
        Ok(SentMessage {
            handle: sent_id(&answer),
            transport: linq_transport(&answer).map(str::to_owned),
        })
    }

    /// `attachments.create` → byte POST to the returned URL → the
    /// attachment id for the media part.
    async fn linq_upload(&self, access: &LinqAccess, file: &SendFile) -> Result<String, SendError> {
        let spec = auth_spec(
            access,
            format!("{}/v3/attachments", access.base_url),
            json!({
                "filename": file.name,
                "content_type": file.mime_type,
                "size_bytes": file.data.len(),
            }),
        );
        let resp = self
            .http()
            .execute_spec(&spec, http::BOUNDED_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let created = classify(&resp)?;
        let upload_url = created
            .get("upload_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let attachment_id = created
            .get("attachment_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let method = created
            .get("http_method")
            .and_then(Value::as_str)
            .filter(|m| matches!(m.to_ascii_uppercase().as_str(), "PUT" | "POST"))
            .map(str::to_owned)
            .unwrap_or_else(|| "PUT".to_owned());
        let required_headers: Vec<(String, String)> = created
            .get("required_headers")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|value| (k.clone(), value.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        if upload_url.is_empty() || attachment_id.is_empty() {
            return Err(SendError::transient(
                "Linq attachment upload gave no usable URL",
            ));
        }
        let put = self
            .http()
            .execute_raw(
                &RawRequest {
                    method,
                    url: upload_url,
                    headers: required_headers,
                    body: file.data.clone(),
                },
                http::BOUNDED_SEND_TIMEOUT,
            )
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        if !(200..300).contains(&put.status) {
            return Err(SendError::transient("Linq attachment upload failed"));
        }
        Ok(attachment_id)
    }

    /// Typing receipt (L4): existing chats only; a pending thread
    /// has no-chat-yet and the caller swallows the refusal.
    pub(super) async fn linq_typing(&self, resolved: &ResolvedThread) -> Result<(), SendError> {
        let access = access(resolved)?;
        let decoded = decode_linq_thread_id(&resolved.native_thread_id)
            .map_err(|_| SendError::transient("invalid linq thread id"))?;
        if decoded.pending_handle.is_some() {
            return Err(SendError::transient("linq thread has no chat yet"));
        }
        let spec = auth_spec(
            &access,
            format!(
                "{}/v3/chats/{}/typing",
                access.base_url,
                super::pct_encode(&decoded.chat_id)
            ),
            json!({}),
        );
        let resp = self
            .http()
            .execute_spec(&spec, http::BOUNDED_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        classify(&resp)?;
        Ok(())
    }
}
