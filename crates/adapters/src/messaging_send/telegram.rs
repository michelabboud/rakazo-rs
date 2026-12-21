//! Telegram sends (MSG-5): `sendMessage`, photo/document file
//! posts, and the typing action. TS sources:
//! `telegram-messaging.ts` (403 blocked is the only permanent
//! failure, photo/document split) and the traps: numeric chat ids
//! may be negative, a topic is the third id part and rides
//! `message_thread_id`, the wait sits in the body's
//! `parameters.retry_after`, never a header.

use serde_json::{Value, json};

use crate::messaging_format::telegram::{
    is_markdown_parse_error, telegram_formatted, telegram_plain,
};
use crate::messaging_registry::ResolvedThread;
use crate::messaging_rest::{PlatformConfig, RequestSpec};

use super::http::{self, MultipartRequest, RawResponse};
use super::{PlatformSender, SendError, SendFile, SentMessage, suffix};

fn timeout() -> std::time::Duration {
    http::DEFAULT_SEND_TIMEOUT
}

fn bot_token(resolved: &ResolvedThread) -> Result<String, SendError> {
    match &resolved.mount.config {
        PlatformConfig::Telegram { bot_token, .. } => Ok(bot_token.clone()),
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}

fn api_spec(token: &str, method: &str, body: Value) -> RequestSpec {
    RequestSpec {
        provider: "telegram".into(),
        method: "POST".into(),
        url: format!("https://api.telegram.org/bot{token}/{method}"),
        headers: vec![("content-type".into(), "application/json".into())],
        body,
    }
}

/// Chat/topic/business parts out of the native suffix
/// (`<chat>`, `<chat>:<topic>`, `biz:<connection>:<chat>`).
struct TelegramTarget {
    chat_id: String,
    topic_id: Option<i64>,
    business_connection_id: Option<String>,
}

fn target(native: &str) -> Result<TelegramTarget, SendError> {
    let rest = suffix(native);
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.first() == Some(&"biz") {
        let (Some(biz), Some(chat)) = (parts.get(1), parts.get(2)) else {
            return Err(SendError::transient("invalid telegram thread id"));
        };
        return Ok(TelegramTarget {
            chat_id: (*chat).to_owned(),
            topic_id: None,
            business_connection_id: Some((*biz).to_owned()),
        });
    }
    let (Some(chat), topic) = (parts.first(), parts.get(1)) else {
        return Err(SendError::transient("invalid telegram thread id"));
    };
    let topic_id = match topic {
        None => None,
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_| SendError::transient("invalid telegram thread id"))?,
        ),
    };
    Ok(TelegramTarget {
        chat_id: (*chat).to_owned(),
        topic_id,
        business_connection_id: None,
    })
}

/// Telegram classification (P4): 403 (blocked bot) is permanent;
/// the wait comes from the header or `parameters.retry_after`
/// (P3); every other failure retries. Body text never copies into
/// the error message.
pub(super) fn classify_telegram(resp: &RawResponse) -> Result<Value, SendError> {
    if (200..300).contains(&resp.status)
        && resp.body.get("ok").and_then(Value::as_bool) != Some(false)
    {
        return Ok(resp.body.clone());
    }
    if resp.status == 403 {
        return Err(SendError::permanent("provider refused send: HTTP 403"));
    }
    let retry_after = http::capped_retry_after(resp.retry_after).or_else(|| {
        resp.body
            .get("parameters")
            .and_then(|p| p.get("retry_after"))
            .and_then(Value::as_f64)
            .and_then(http::capped_retry_after_seconds)
    });
    Err(SendError {
        permanent: false,
        paused: false,
        retry_after_ms: retry_after,
        message: format!("provider transient HTTP {}", resp.status),
    })
}

fn sent_handle(answer: &Value) -> String {
    answer
        .get("result")
        .and_then(|r| r.get("message_id"))
        .and_then(Value::as_i64)
        .map(|n| n.to_string())
        .unwrap_or_default()
}

impl PlatformSender {
    pub(super) async fn telegram_send(
        &self,
        resolved: &ResolvedThread,
        body: &str,
        file: Option<&SendFile>,
    ) -> Result<SentMessage, SendError> {
        let token = bot_token(resolved)?;
        let target = target(&resolved.native_thread_id)?;
        if let Some(file) = file {
            return self
                .telegram_file(resolved, &token, &target, body, file)
                .await;
        }
        let formatted = telegram_formatted(body);
        let mut payload = json!({
            "chat_id": target.chat_id,
            "text": formatted.as_deref().unwrap_or(body),
        });
        if formatted.is_some() {
            payload["parse_mode"] = json!("MarkdownV2");
        }
        if let Some(topic) = target.topic_id {
            payload["message_thread_id"] = json!(topic);
        }
        if let Some(biz) = &target.business_connection_id {
            payload["business_connection_id"] = json!(biz);
        }
        let mut resp = self
            .http()
            .execute_spec(&api_spec(&token, "sendMessage", payload), timeout())
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        if formatted.is_some()
            && resp.status == 400
            && is_markdown_parse_error(
                resp.body
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
        {
            // Telegram rejected the formatting: the same
            // part goes once more as plain text (F14).
            let mut plain = json!({ "chat_id": target.chat_id, "text": telegram_plain(body) });
            if let Some(topic) = target.topic_id {
                plain["message_thread_id"] = json!(topic);
            }
            if let Some(biz) = &target.business_connection_id {
                plain["business_connection_id"] = json!(biz);
            }
            resp = self
                .http()
                .execute_spec(&api_spec(&token, "sendMessage", plain), timeout())
                .await
                .map_err(|_| SendError::transient("provider request failed"))?;
        }
        let answer = classify_telegram(&resp)?;
        Ok(SentMessage {
            handle: sent_handle(&answer),
            transport: None,
        })
    }

    /// One file is one message with the row's text as caption (P6):
    /// a common image format at or under the photo limit posts as a
    /// photo, everything else as a document.
    async fn telegram_file(
        &self,
        resolved: &ResolvedThread,
        token: &str,
        target: &TelegramTarget,
        body: &str,
        file: &SendFile,
    ) -> Result<SentMessage, SendError> {
        let outbound = resolved.mount.outbound;
        let is_photo = outbound.is_some_and(|spec| {
            spec.photo_max_bytes
                .is_some_and(|max| file.data.len() as u64 <= max)
                && spec.photo_types.contains(&file.mime_type.as_str())
        });
        let (method, field) = if is_photo {
            ("sendPhoto", "photo")
        } else {
            ("sendDocument", "document")
        };
        let has_caption = !body.trim().is_empty();
        let formatted_caption = if has_caption {
            telegram_formatted(body)
        } else {
            None
        };
        let make_fields = |caption: Option<String>, parse_mode: bool| {
            let mut fields = vec![("chat_id".to_owned(), target.chat_id.clone())];
            if let Some(topic) = target.topic_id {
                fields.push(("message_thread_id".to_owned(), topic.to_string()));
            }
            if let Some(biz) = &target.business_connection_id {
                fields.push(("business_connection_id".to_owned(), biz.clone()));
            }
            if let Some(caption) = caption {
                fields.push(("caption".to_owned(), caption));
            }
            if parse_mode {
                fields.push(("parse_mode".to_owned(), "MarkdownV2".to_owned()));
            }
            fields
        };
        let make_request = |fields: Vec<(String, String)>| MultipartRequest {
            provider: "telegram".into(),
            url: format!("https://api.telegram.org/bot{token}/{method}"),
            headers: Vec::new(),
            text_fields: fields,
            file_field: field.to_owned(),
            file_name: file.name.clone(),
            file_mime: file.mime_type.clone(),
            file_bytes: file.data.clone(),
        };
        let caption_text = if has_caption {
            Some(
                formatted_caption
                    .as_deref()
                    .unwrap_or(body)
                    .chars()
                    .take(1024)
                    .collect(),
            )
        } else {
            None
        };
        let mut resp = self
            .http()
            .execute_multipart(
                &make_request(make_fields(caption_text, formatted_caption.is_some())),
                timeout(),
            )
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        if formatted_caption.is_some()
            && resp.status == 400
            && is_markdown_parse_error(
                resp.body
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
        {
            // The caption's formatting was rejected: send
            // the file once more with the plain caption.
            let plain_caption: String = telegram_plain(body).chars().take(1024).collect();
            resp = self
                .http()
                .execute_multipart(
                    &make_request(make_fields(Some(plain_caption), false)),
                    timeout(),
                )
                .await
                .map_err(|_| SendError::transient("provider request failed"))?;
        }
        let answer = classify_telegram(&resp)?;
        Ok(SentMessage {
            handle: sent_handle(&answer),
            transport: None,
        })
    }

    /// Typing receipt: one `sendChatAction` per message (the action
    /// itself lasts about five seconds; TS sends it once).
    pub(super) async fn telegram_typing(&self, resolved: &ResolvedThread) -> Result<(), SendError> {
        let token = bot_token(resolved)?;
        let target = target(&resolved.native_thread_id)?;
        let mut payload = json!({ "chat_id": target.chat_id, "action": "typing" });
        if let Some(biz) = &target.business_connection_id {
            payload["business_connection_id"] = json!(biz);
        }
        let resp = self
            .http()
            .execute_spec(&api_spec(&token, "sendChatAction", payload), timeout())
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        classify_telegram(&resp)?;
        Ok(())
    }
}
