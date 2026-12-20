//! Lark (Feishu/Larksuite) sends (MSG-6): tenant-token auth with
//! an in-process cache (L9), `im/v1/messages` posts with the
//! dedupe `uuid` (L10), p2p chat creation for direct threads
//! (L11), and the 28,000-byte content cap (L13; structural
//! splitting is MSG-25, so one truncated part goes out). TS
//! sources: `lark-adapter.ts` (token/direct/send/`checked`) and
//! `lark-messaging.ts` (byte limit). No failure is permanent
//! (L12).

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::messaging_registry::ResolvedThread;
use crate::messaging_rest::{
    PlatformConfig, RequestSpec, decode_lark_thread_id, encode_lark_thread_id, lark_post_content,
};

use super::http::{self, RawResponse};
use super::{PlatformSender, SendError, SentMessage};

/// Lark refuses a post request over 30 KB; TS keeps the content
/// (after JSON encoding) under this many bytes (L13).
const LARK_POST_BYTE_LIMIT: usize = 28_000;

/// Refresh the tenant token this long before its stated expiry.
const TOKEN_EXPIRY_MARGIN_SECS: u64 = 60;

struct LarkAccess {
    app_id: String,
    app_secret: String,
    host: &'static str,
}

fn access(resolved: &ResolvedThread) -> Result<LarkAccess, SendError> {
    match &resolved.mount.config {
        PlatformConfig::Lark {
            app_id,
            app_secret,
            domain,
            ..
        } => Ok(LarkAccess {
            app_id: app_id.clone(),
            app_secret: app_secret.clone(),
            host: domain.base_url(),
        }),
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}

fn access_for(mount: &crate::messaging_rest::MountedPlatform) -> Result<LarkAccess, SendError> {
    match &mount.config {
        PlatformConfig::Lark {
            app_id,
            app_secret,
            domain,
            ..
        } => Ok(LarkAccess {
            app_id: app_id.clone(),
            app_secret: app_secret.clone(),
            host: domain.base_url(),
        }),
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}

/// Lark classification (L12): any nonzero `code` (or a non-2xx
/// status) is a retryable failure; the numeric code is safe to
/// report, the vendor message never rides along.
fn classify_lark(resp: &RawResponse) -> Result<Value, SendError> {
    let code = resp.body.get("code").and_then(Value::as_i64);
    if (200..300).contains(&resp.status) && code == Some(0) {
        return Ok(resp.body.clone());
    }
    Err(SendError::transient(match code {
        Some(code) => format!("Lark API error {code}"),
        None => "Lark API error".to_owned(),
    }))
}

/// The post content fits the byte cap (L13): the JSON-encoded
/// content is measured, the markdown prefix shrinks to fit.
fn capped_lark_content(body: &str) -> String {
    let full = lark_post_content(body);
    if full.len() <= LARK_POST_BYTE_LIMIT {
        return full;
    }
    let chars: Vec<char> = body.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let prefix: String = chars[..mid].iter().collect();
        if lark_post_content(&prefix).len() <= LARK_POST_BYTE_LIMIT {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let prefix: String = chars[..lo].iter().collect();
    lark_post_content(&prefix)
}

fn dedupe_uuid(idempotency_key: &str) -> String {
    let digest = Sha256::digest(idempotency_key.as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

impl PlatformSender {
    /// The tenant access token (L9): fetched once, reused until
    /// shortly before expiry, one fetch at a time; a refused fetch
    /// is not cached, so the next send asks again.
    async fn lark_token(&self, access: &LarkAccess) -> Result<String, SendError> {
        let mut guard = self.lark_token_state.lock().await;
        let now = self.now();
        if let Some(token) = &guard.token
            && let Some(expires) = guard.expires_at
            && now < expires
        {
            return Ok(token.clone());
        }
        let spec = RequestSpec {
            provider: "lark".into(),
            method: "POST".into(),
            url: format!(
                "{}/open-apis/auth/v3/tenant_access_token/internal",
                access.host
            ),
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: json!({ "app_id": access.app_id, "app_secret": access.app_secret }),
        };
        let clear = |guard: &mut super::LarkTokenState| {
            guard.token = None;
            guard.expires_at = None;
        };
        let resp = match self
            .http()
            .execute_spec(&spec, http::DEFAULT_SEND_TIMEOUT)
            .await
        {
            Ok(resp) => resp,
            Err(_) => {
                clear(&mut guard);
                return Err(SendError::transient("provider request failed"));
            }
        };
        let refused = !(200..300).contains(&resp.status)
            || resp.body.get("code").and_then(Value::as_i64) != Some(0);
        let token = resp
            .body
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        let (Some(token), false) = (token, refused) else {
            clear(&mut guard);
            return Err(SendError::transient("Lark token request failed"));
        };
        let expire_secs = resp
            .body
            .get("expire")
            .and_then(Value::as_u64)
            .unwrap_or(7200);
        let ttl = expire_secs.saturating_sub(TOKEN_EXPIRY_MARGIN_SECS).max(1);
        guard.expires_at = Some(now + std::time::Duration::from_secs(ttl));
        guard.token = Some(token.clone());
        Ok(token)
    }

    fn lark_request(access: &LarkAccess, token: &str, path: &str, body: Value) -> RequestSpec {
        RequestSpec {
            provider: "lark".into(),
            method: "POST".into(),
            url: format!("{}{path}", access.host),
            headers: vec![
                ("authorization".to_owned(), format!("Bearer {token}")),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            body,
        }
    }

    pub(super) async fn lark_send(
        &self,
        resolved: &ResolvedThread,
        body: &str,
        idempotency_key: Option<&str>,
    ) -> Result<SentMessage, SendError> {
        let access = access(resolved)?;
        let decoded = decode_lark_thread_id(&resolved.native_thread_id)
            .map_err(|_| SendError::transient("invalid lark thread id"))?;
        // A thread reply lands only in a chat this process opened
        // as direct (L11; the in-memory set is the TS behavior).
        if decoded.thread_id.is_some()
            && !self
                .lark_direct_chats
                .lock()
                .expect("lark direct chats mutex")
                .contains(&decoded.chat_id)
        {
            return Err(SendError::permanent(
                "Lark group thread replies are not supported",
            ));
        }
        let token = self.lark_token(&access).await?;
        let mut payload = json!({
            "receive_id": decoded.chat_id,
            "msg_type": "post",
            "content": capped_lark_content(body),
        });
        if let Some(key) = idempotency_key {
            payload["uuid"] = json!(dedupe_uuid(key));
        }
        let spec = Self::lark_request(
            &access,
            &token,
            "/open-apis/im/v1/messages?receive_id_type=chat_id",
            payload,
        );
        let resp = self
            .http()
            .execute_spec(&spec, http::DEFAULT_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let answer = classify_lark(&resp)?;
        let handle = answer
            .get("data")
            .and_then(|d| d.get("message_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| SendError::transient("Lark did not return a message ID"))?;
        Ok(SentMessage {
            handle: handle.to_owned(),
            transport: None,
        })
    }

    pub(super) async fn lark_open_direct(
        &self,
        mount: &crate::messaging_rest::MountedPlatform,
        user_id: &str,
    ) -> Result<String, SendError> {
        let access = access_for(mount)?;
        let token = self.lark_token(&access).await?;
        let spec = Self::lark_request(
            &access,
            &token,
            "/open-apis/im/v1/chats?user_id_type=open_id",
            json!({ "chat_mode": "p2p", "user_id_list": [user_id] }),
        );
        let resp = self
            .http()
            .execute_spec(&spec, http::DEFAULT_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let answer = classify_lark(&resp)?;
        let chat_id = answer
            .get("data")
            .and_then(|d| d.get("chat_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| SendError::transient("Lark did not return a direct chat ID"))?
            .to_owned();
        self.lark_direct_chats
            .lock()
            .expect("lark direct chats mutex")
            .insert(chat_id.clone());
        Ok(encode_lark_thread_id(&chat_id, None))
    }
}
