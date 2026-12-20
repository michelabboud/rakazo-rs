//! Linq WhatsApp sends (MSG-6): text-only posts into an existing
//! chat, behind an `Idempotency-Key` header. TS source:
//! `linq-whatsapp-adapter.ts` (`postOnce`: trimmed text, empty is
//! a 400-class permanent refusal, accepted-without-id is a 502
//! retryable). Error classes (L7) come from
//! `isPermanentLinqWhatsAppSendError`: 2036 and codes 1xxx/2xxx/
//! 4xxx permanent, 3xxx/429/5xx retry, else permanent by status
//! 400/401/403/404/422. The platform is reply-only (L8): no
//! opening, no receipt, no deletion, no files — files ride the
//! text only, as the adapter drops them.

use serde_json::{Value, json};

use crate::messaging_registry::ResolvedThread;
use crate::messaging_rest::{
    LINQ_WHATSAPP_DEFAULT_BASE_URL, PlatformConfig, RequestSpec, decode_linq_whatsapp_thread_id,
    format_linq_whatsapp_idempotency_key, is_permanent_linq_whatsapp_send_error,
    parse_linq_whatsapp_api_error,
};

use super::http::{self, RawResponse};
use super::{PlatformSender, SendError, SentMessage};

struct LinqWhatsAppAccess {
    api_key: String,
    base_url: String,
}

fn access(resolved: &ResolvedThread) -> Result<LinqWhatsAppAccess, SendError> {
    match &resolved.mount.config {
        PlatformConfig::LinqWhatsApp {
            api_key, base_url, ..
        } => Ok(LinqWhatsAppAccess {
            api_key: api_key.clone(),
            base_url: base_url
                .clone()
                .unwrap_or_else(|| LINQ_WHATSAPP_DEFAULT_BASE_URL.to_owned()),
        }),
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}

/// L7 classification. The vendor's error message never rides into
/// ours; the status does.
fn classify(resp: &RawResponse) -> Result<Value, SendError> {
    if (200..300).contains(&resp.status) {
        return Ok(resp.body.clone());
    }
    let info = parse_linq_whatsapp_api_error(
        resp.status,
        &resp.body,
        resp.retry_after.map(|d| d.as_millis() as u64),
    );
    let retry_after_ms = info
        .retry_after_seconds
        .and_then(|secs| http::capped_retry_after_seconds(secs as f64));
    if is_permanent_linq_whatsapp_send_error(resp.status, info.code) {
        return Err(SendError::permanent(format!(
            "provider refused send: HTTP {}",
            resp.status
        )));
    }
    Err(SendError {
        permanent: false,
        paused: false,
        retry_after_ms,
        message: format!("provider transient HTTP {}", resp.status),
    })
}

impl PlatformSender {
    pub(super) async fn linq_whatsapp_send(
        &self,
        resolved: &ResolvedThread,
        body: &str,
        idempotency_key: Option<&str>,
    ) -> Result<SentMessage, SendError> {
        let access = access(resolved)?;
        let text = body.trim();
        if text.is_empty() {
            return Err(SendError::permanent(
                "Linq WhatsApp message text cannot be empty",
            ));
        }
        let chat_id = decode_linq_whatsapp_thread_id(&resolved.native_thread_id)
            .map_err(|_| SendError::transient("invalid linq-whatsapp thread id"))?;
        let mut headers = vec![
            (
                "authorization".to_owned(),
                format!("Bearer {}", access.api_key),
            ),
            ("content-type".to_owned(), "application/json".to_owned()),
        ];
        if let Some(key) = idempotency_key {
            headers.push((
                "idempotency-key".to_owned(),
                format_linq_whatsapp_idempotency_key(key),
            ));
        }
        let spec = RequestSpec {
            provider: "linq-whatsapp".into(),
            method: "POST".into(),
            url: format!(
                "{}/chats/{}/messages",
                access.base_url.trim_end_matches('/'),
                super::pct_encode(&chat_id)
            ),
            headers,
            body: json!({ "parts": [{ "type": "text", "body": text }] }),
        };
        let resp = self
            .http()
            .execute_spec(&spec, http::BOUNDED_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let answer = classify(&resp)?;
        // An accepted answer without an id is a retryable failure,
        // never a silent success (L6).
        let handle = answer
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| SendError::transient("Linq WhatsApp response omitted message id"))?;
        Ok(SentMessage {
            handle: handle.to_owned(),
            transport: None,
        })
    }
}
