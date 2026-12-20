//! Sendblue sends (MSG-5): DM and group text, DM media as a data
//! URL, and the typing indicator. TS sources:
//! `sendblue-messaging.ts` (no permanent failure class — every
//! failure retries, P4; the send reports its iMessage/SMS/RCS
//! transport, P8) and `chat-adapter-sendblue` (typing posts to
//! `/api/send-typing-indicator`, groups get none).

use base64::Engine;
use serde_json::json;

use crate::messaging_registry::ResolvedThread;
use crate::messaging_rest::{
    PlatformConfig, RequestSpec, decode_sendblue_thread_id, sendblue_send_group_message,
    sendblue_send_media_message, sendblue_send_message, sendblue_transport,
};

use super::http;
use super::{PlatformSender, SendError, SendFile, SentMessage, generic_classify};

const DEFAULT_BASE_URL: &str = "https://api.sendblue.com";

struct SendblueAccess {
    base_url: String,
    api_key_id: String,
    api_secret: String,
    phone_number: String,
}

fn access(resolved: &ResolvedThread) -> Result<SendblueAccess, SendError> {
    match &resolved.mount.config {
        PlatformConfig::Sendblue {
            api_key_id,
            api_secret,
            phone_number,
            base_url,
            ..
        } => Ok(SendblueAccess {
            base_url: base_url
                .clone()
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned()),
            api_key_id: api_key_id.clone(),
            api_secret: api_secret.clone(),
            phone_number: phone_number.clone(),
        }),
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}

fn headers(access: &SendblueAccess) -> Vec<(String, String)> {
    vec![
        ("sb-api-key-id".to_owned(), access.api_key_id.clone()),
        ("sb-api-secret-key".to_owned(), access.api_secret.clone()),
        ("content-type".to_owned(), "application/json".to_owned()),
    ]
}

impl PlatformSender {
    pub(super) async fn sendblue_send(
        &self,
        resolved: &ResolvedThread,
        body: &str,
        address: Option<&str>,
        file: Option<&SendFile>,
    ) -> Result<SentMessage, SendError> {
        let access = access(resolved)?;
        let decoded = decode_sendblue_thread_id(&resolved.native_thread_id)
            .map_err(|_| SendError::transient("invalid sendblue thread id"))?;

        if let Some(group_id) = &decoded.group_id {
            // Group media has no DM data-URL path in the adapter;
            // the text goes out without the file (MSG-4's reading).
            let spec = sendblue_send_group_message(
                &access.base_url,
                &access.api_key_id,
                &access.api_secret,
                group_id,
                body,
            );
            return self.sendblue_execute(&spec).await;
        }

        let to = address
            .map(str::to_owned)
            .or_else(|| decoded.contact_number.clone())
            .ok_or_else(|| SendError::transient("sendblue send needs a recipient"))?;

        if let Some(file) = file {
            let media_url = format!(
                "data:{};base64,{}",
                file.mime_type,
                base64::engine::general_purpose::STANDARD.encode(&file.data)
            );
            let spec = sendblue_send_media_message(
                &access.base_url,
                &access.api_key_id,
                &access.api_secret,
                &to,
                body,
                &media_url,
                Some(access.phone_number.as_str()),
            );
            return self.sendblue_execute(&spec).await;
        }

        let spec = sendblue_send_message(
            &access.base_url,
            &access.api_key_id,
            &access.api_secret,
            &to,
            body,
            Some(access.phone_number.as_str()),
        );
        self.sendblue_execute(&spec).await
    }

    async fn sendblue_execute(&self, spec: &RequestSpec) -> Result<SentMessage, SendError> {
        let resp = self
            .http()
            .execute_spec(spec, http::BOUNDED_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let answer = generic_classify(&resp)?;
        Ok(SentMessage {
            handle: spec.response_handle(&answer).unwrap_or_default(),
            transport: sendblue_transport(&answer).map(str::to_owned),
        })
    }

    /// Typing receipt (P11): DMs only; groups get none.
    pub(super) async fn sendblue_typing(&self, resolved: &ResolvedThread) -> Result<(), SendError> {
        let access = access(resolved)?;
        let decoded = decode_sendblue_thread_id(&resolved.native_thread_id)
            .map_err(|_| SendError::transient("invalid sendblue thread id"))?;
        let Some(contact) = decoded.contact_number else {
            return Ok(());
        };
        let spec = RequestSpec {
            provider: "sendblue".into(),
            method: "POST".into(),
            url: format!(
                "{}/api/send-typing-indicator",
                access.base_url.trim_end_matches('/')
            ),
            headers: headers(&access),
            body: json!({
                "number": contact,
                "from_number": access.phone_number,
            }),
        };
        let resp = self
            .http()
            .execute_spec(&spec, http::BOUNDED_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        generic_classify(&resp)?;
        Ok(())
    }
}
