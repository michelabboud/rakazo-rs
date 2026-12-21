//! WhatsApp sends (MSG-5): Graph text messages and the media
//! upload-then-send pair. TS sources: `whatsapp-messaging.ts`
//! (Meta 131047 re-engagement is permanent; the adapter refuses an
//! over-limit or empty file before uploading, also permanent) and
//! `@chat-adapter/whatsapp@4.44.0` (thread ids are
//! `whatsapp:<phoneNumberId>:<userWaId>`, media kinds by mime).

use serde_json::Value;

use crate::messaging_format::whatsapp::whatsapp_formatted;
use crate::messaging_registry::ResolvedThread;
use crate::messaging_rest::{
    PlatformConfig, whatsapp_media_upload_url, whatsapp_send_media, whatsapp_send_text,
};

use super::http::{self, MultipartRequest, RawResponse};
use super::{PlatformSender, SendError, SendFile, SentMessage, suffix};

/// Meta 131047: outside the 24-hour window only a template can
/// reach the user — retrying the same text never lands (P4).
const REENGAGEMENT_REQUIRED: i64 = 131047;

const IMAGE_MAX_BYTES: u64 = 5_000_000;
const AUDIO_VIDEO_MAX_BYTES: u64 = 16_000_000;
const DOCUMENT_MAX_BYTES: u64 = 100_000_000;

struct WhatsappAccess {
    token: String,
    api_url: Option<String>,
    phone_number_id: String,
}

fn access(resolved: &ResolvedThread) -> Result<WhatsappAccess, SendError> {
    match &resolved.mount.config {
        PlatformConfig::Whatsapp {
            access_token,
            phone_number_id,
            api_url,
            ..
        } => Ok(WhatsappAccess {
            token: access_token.clone(),
            api_url: api_url.clone(),
            phone_number_id: phone_number_id.clone(),
        }),
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}

/// The recipient wa id: the caller's address, else the thread's
/// user part (`<phoneNumberId>:<userWaId>`).
fn recipient(resolved: &ResolvedThread, address: Option<&str>) -> String {
    if let Some(address) = address {
        return address.to_owned();
    }
    let rest = suffix(&resolved.native_thread_id);
    match rest.split_once(':') {
        Some((_, user)) => user.to_owned(),
        None => rest.to_owned(),
    }
}

/// WhatsApp classification (P4): 131047 in the error body is
/// permanent; everything else retries, waits honored (P3).
pub(super) fn classify_whatsapp(resp: &RawResponse) -> Result<Value, SendError> {
    let code = resp
        .body
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_i64);
    if code == Some(REENGAGEMENT_REQUIRED) {
        return Err(SendError::permanent(format!(
            "provider refused send: HTTP {}",
            resp.status
        )));
    }
    if (200..300).contains(&resp.status) {
        return Ok(resp.body.clone());
    }
    if resp.status == 429 || resp.status == 408 || resp.status >= 500 {
        return Err(SendError::transient_retry(
            format!("provider transient HTTP {}", resp.status),
            http::capped_retry_after(resp.retry_after),
        ));
    }
    Err(SendError::transient(format!(
        "provider refused send: HTTP {}",
        resp.status
    )))
}

/// The media kind for a mime type (adapter `getWhatsAppMediaType`):
/// only JPEG/PNG post as images; other images ride as documents.
fn media_kind(mime_type: &str) -> (&'static str, u64) {
    let normalized = mime_type
        .to_ascii_lowercase()
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    if normalized == "image/jpeg" || normalized == "image/png" {
        ("image", IMAGE_MAX_BYTES)
    } else if normalized == "video/mp4" || normalized == "video/3gpp" {
        ("video", AUDIO_VIDEO_MAX_BYTES)
    } else if normalized.starts_with("audio/") {
        ("audio", AUDIO_VIDEO_MAX_BYTES)
    } else {
        ("document", DOCUMENT_MAX_BYTES)
    }
}

impl PlatformSender {
    pub(super) async fn whatsapp_send(
        &self,
        resolved: &ResolvedThread,
        body: &str,
        address: Option<&str>,
        file: Option<&SendFile>,
    ) -> Result<SentMessage, SendError> {
        let access = access(resolved)?;
        let to = recipient(resolved, address);
        if let Some(file) = file {
            return self.whatsapp_file(&access, &to, body, file).await;
        }
        let rendered = whatsapp_formatted(body);
        let spec = whatsapp_send_text(
            &access.token,
            access.api_url.as_deref(),
            &access.phone_number_id,
            &to,
            &rendered,
        );
        let resp = self
            .http()
            .execute_spec(&spec, http::DEFAULT_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let answer = classify_whatsapp(&resp)?;
        Ok(SentMessage {
            handle: spec.response_handle(&answer).unwrap_or_default(),
            transport: None,
        })
    }

    async fn whatsapp_file(
        &self,
        access: &WhatsappAccess,
        to: &str,
        body: &str,
        file: &SendFile,
    ) -> Result<SentMessage, SendError> {
        let (media_type, max_bytes) = media_kind(&file.mime_type);
        // The adapter refuses an over-limit or empty file before
        // uploading; sending it again cannot succeed (P4).
        if file.data.is_empty() || file.data.len() as u64 > max_bytes {
            return Err(SendError::permanent("WhatsApp file refused"));
        }
        let upload_resp = self
            .http()
            .execute_multipart(
                &MultipartRequest {
                    provider: "whatsapp".into(),
                    url: whatsapp_media_upload_url(
                        access.api_url.as_deref(),
                        &access.phone_number_id,
                    ),
                    headers: vec![(
                        "authorization".to_owned(),
                        format!("Bearer {}", access.token),
                    )],
                    text_fields: vec![("messaging_product".to_owned(), "whatsapp".to_owned())],
                    file_field: "file".to_owned(),
                    file_name: file.name.clone(),
                    file_mime: file.mime_type.clone(),
                    file_bytes: file.data.clone(),
                },
                http::DEFAULT_SEND_TIMEOUT,
            )
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let upload_body = classify_whatsapp(&upload_resp)?;
        let media_id = upload_body
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if media_id.is_empty() {
            return Err(SendError::transient(
                "WhatsApp API did not return a media ID for upload",
            ));
        }
        let rendered_caption;
        let caption = if media_type != "audio" && !body.is_empty() {
            rendered_caption = whatsapp_formatted(body);
            Some(rendered_caption.as_str())
        } else {
            None
        };
        let spec = whatsapp_send_media(
            &access.token,
            access.api_url.as_deref(),
            &access.phone_number_id,
            to,
            media_type,
            &media_id,
            caption,
            Some(file.name.as_str()),
        );
        let resp = self
            .http()
            .execute_spec(&spec, http::DEFAULT_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let answer = classify_whatsapp(&resp)?;
        Ok(SentMessage {
            handle: spec.response_handle(&answer).unwrap_or_default(),
            transport: None,
        })
    }
}
