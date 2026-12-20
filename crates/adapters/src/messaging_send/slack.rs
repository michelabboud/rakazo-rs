//! Slack sends (MSG-5): `chat.postMessage` with the thread split
//! out of the native id, the three-step file upload, reactions,
//! delete, permalink, history and the hourly channel-name cache.
//! TS sources: `slack-messaging.ts` (permanent set, `already_reacted`
//! and `message_not_found` done-readings, channel-name TTL) and the
//! `@chat-adapter/slack@4.44.0` upload flow MSG-4 read from the
//! tarball. Slack answers 200 with `ok:false`; the error code in
//! the body decides (P4).

use std::time::Duration;

use serde_json::{Value, json};

use rakazo_core::messaging_connections::MessagingInstallationRecord;

use crate::messaging_registry::ResolvedThread;
use crate::messaging_rest::slack_complete_upload as rest_complete_upload;
use crate::messaging_rest::slack_get_upload_url as rest_get_upload_url;
use crate::messaging_rest::{
    PlatformConfig, RequestSpec, SLACK_API_BASE, is_slack_message_ts, slack_open_dm,
};

use super::http::{self, RawResponse};
use super::{
    HistoryMessage, PlatformSender, SendError, SendFile, SentMessage, suffix, unscope_handle,
};

/// `markdown_text` holds at most this many characters (P9);
/// structural splitting is MSG-25 — until then one truncated part
/// goes out rather than an over-limit request.
const SLACK_MARKDOWN_LIMIT: usize = 12_000;

/// Slack errors a retry cannot fix (P4).
const SLACK_PERMANENT_ERRORS: [&str; 7] = [
    "channel_not_found",
    "not_in_channel",
    "is_archived",
    "invalid_auth",
    "account_inactive",
    "token_revoked",
    "cant_delete_message",
];

/// Slack answers for a message with no link (P13).
const SLACK_MISSING_MESSAGE_ERRORS: [&str; 3] =
    ["message_not_found", "channel_not_found", "thread_not_found"];

/// How long a looked-up channel name is reused (P16).
const SLACK_CHANNEL_NAME_TTL: Duration = Duration::from_secs(60 * 60);

fn timeout() -> Duration {
    http::BOUNDED_SEND_TIMEOUT
}

fn spec(token: &str, method: &str, body: Value) -> RequestSpec {
    RequestSpec {
        provider: "slack".into(),
        method: "POST".into(),
        url: format!("{SLACK_API_BASE}/{method}"),
        headers: vec![("authorization".to_owned(), format!("Bearer {token}"))],
        body,
    }
}

/// `<channel>` or `<channel>:<thread_ts>` out of the native suffix.
fn channel_and_thread(native: &str) -> (String, Option<String>) {
    match suffix(native).split_once(':') {
        Some((channel, ts)) if !ts.is_empty() => (channel.to_owned(), Some(ts.to_owned())),
        _ => (suffix(native).to_owned(), None),
    }
}

/// The short vendor error code when the body carries a sanitized one.
fn slack_error_code(resp: &RawResponse) -> Option<String> {
    resp.body
        .get("error")
        .and_then(Value::as_str)
        .filter(|code| {
            code.len() <= 64
                && !code.is_empty()
                && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .map(str::to_owned)
}

/// Slack classification (P4): envelope codes decide on any HTTP
/// status; `rate_limited` retries with the honored wait; every
/// other failure retries.
pub(super) fn classify_slack(resp: &RawResponse) -> Result<Value, SendError> {
    let ok_false = resp.body.get("ok").and_then(Value::as_bool) == Some(false);
    if (200..300).contains(&resp.status) && !ok_false {
        return Ok(resp.body.clone());
    }
    if let Some(code) = slack_error_code(resp) {
        if SLACK_PERMANENT_ERRORS.contains(&code.as_str()) {
            return Err(SendError::permanent(format!(
                "provider refused send: {code}"
            )));
        }
        if code == "rate_limited" {
            return Err(SendError::transient_retry(
                "provider rate limited",
                http::capped_retry_after(resp.retry_after),
            ));
        }
        let retry_after = http::capped_retry_after(resp.retry_after);
        return Err(SendError {
            permanent: false,
            paused: false,
            retry_after_ms: retry_after,
            message: format!("provider refused send: {code}"),
        });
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

async fn execute(sender: &PlatformSender, spec: &RequestSpec) -> Result<Value, SendError> {
    let resp = sender
        .http()
        .execute_spec(spec, timeout())
        .await
        .map_err(|_| SendError::transient("provider request failed"))?;
    classify_slack(&resp)
}

impl PlatformSender {
    pub(super) async fn slack_send(
        &self,
        resolved: &ResolvedThread,
        body: &str,
        file: Option<&SendFile>,
        broadcast: bool,
    ) -> Result<SentMessage, SendError> {
        let token = super::slack_token(&resolved.mount)?;
        let (channel, thread_ts) = channel_and_thread(&resolved.native_thread_id);
        if let Some(file) = file {
            return self
                .slack_upload(&token, &channel, thread_ts.as_deref(), body, file)
                .await;
        }
        if broadcast && thread_ts.is_none() {
            return Err(SendError::permanent("Only a thread reply can be broadcast"));
        }
        let mut payload = json!({
            "channel": channel,
            "markdown_text": body.chars().take(SLACK_MARKDOWN_LIMIT).collect::<String>(),
        });
        if let Some(ts) = &thread_ts {
            payload["thread_ts"] = json!(ts);
        }
        if broadcast {
            payload["reply_broadcast"] = json!(true);
        }
        let answer = execute(self, &spec(&token, "chat.postMessage", payload)).await?;
        Ok(SentMessage {
            handle: answer
                .get("ts")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            transport: None,
        })
    }

    /// `files.getUploadURLExternal` → raw byte POST →
    /// `files.completeUploadExternal`; with text, the adapter then
    /// posts the text separately (MSG-4's tarball reading).
    async fn slack_upload(
        &self,
        token: &str,
        channel: &str,
        thread_ts: Option<&str>,
        body: &str,
        file: &SendFile,
    ) -> Result<SentMessage, SendError> {
        let url_spec = rest_get_upload_url(token, &file.name, file.data.len() as u64);
        let url_answer = execute(self, &url_spec).await?;
        let upload_url = url_answer
            .get("upload_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let file_id = url_answer
            .get("file_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if upload_url.is_empty() || file_id.is_empty() || !valid_upload_url(&upload_url) {
            return Err(SendError::transient(
                "Slack files.getUploadURLExternal returned no usable upload URL",
            ));
        }
        let put = self
            .http()
            .execute_raw(
                &super::http::RawRequest {
                    method: "POST".to_owned(),
                    url: upload_url,
                    headers: vec![
                        ("authorization".to_owned(), format!("Bearer {token}")),
                        (
                            "content-type".to_owned(),
                            "application/octet-stream".to_owned(),
                        ),
                    ],
                    body: file.data.clone(),
                },
                timeout(),
            )
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        classify_slack(&put)?;
        let complete = rest_complete_upload(token, channel, &file_id, &file.name, thread_ts);
        let completed = execute(self, &complete).await?;
        if !body.is_empty() {
            let mut payload = json!({
                "channel": channel,
                "markdown_text": body.chars().take(SLACK_MARKDOWN_LIMIT).collect::<String>(),
            });
            if let Some(ts) = thread_ts {
                payload["thread_ts"] = json!(ts);
            }
            let answer = execute(self, &spec(token, "chat.postMessage", payload)).await?;
            return Ok(SentMessage {
                handle: answer
                    .get("ts")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                transport: None,
            });
        }
        let handle = completed
            .get("files")
            .and_then(Value::as_array)
            .and_then(|files| files.first())
            .and_then(|f| f.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("file-{file_id}"));
        Ok(SentMessage {
            handle,
            transport: None,
        })
    }

    pub(super) async fn slack_open_dm(
        &self,
        mount: &crate::messaging_rest::MountedPlatform,
        user_id: &str,
    ) -> Result<String, SendError> {
        let token = super::slack_token(mount)?;
        let answer = execute(self, &slack_open_dm(&token, user_id)).await?;
        let channel = answer
            .get("channel")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .ok_or_else(|| SendError::transient("slack open DM gave no channel"))?;
        Ok(format!("slack:{channel}"))
    }

    /// Workspace DM open (P10): address `<workspaceId>:<user>`, the
    /// installation answers, and the stored id carries its prefix.
    pub(super) async fn slack_open_workspace_direct(
        &self,
        address: &str,
        space_id: Option<&str>,
    ) -> Result<String, SendError> {
        let Some((workspace_id, user_id)) = address.split_once(':') else {
            return Err(SendError::permanent(
                "Workspace-scoped messaging address required",
            ));
        };
        if workspace_id.is_empty() {
            return Err(SendError::permanent(
                "Workspace-scoped messaging address required",
            ));
        }
        let installation = self
            .registry()
            .installation_by_workspace("slack", workspace_id, space_id)
            .await
            .map_err(super::map_registry_error)?
            .ok_or_else(|| SendError::permanent("Messaging workspace unavailable"))?;
        let signing_secret = self
            .registry()
            .slack_workspace()
            .map(|mode| mode.signing_secret().to_owned())
            .unwrap_or_default();
        let mount = installation_mount(&installation, &signing_secret);
        let channel = self.slack_open_dm(&mount, user_id).await?;
        let channel_id = suffix(&channel);
        Ok(format!("slack~{}:{channel_id}", installation.id))
    }

    pub(super) async fn slack_reaction(
        &self,
        resolved: &ResolvedThread,
        handle: &str,
    ) -> Result<(), SendError> {
        let handle = unscope_maybe(&resolved.installation, handle)?;
        let token = super::slack_token(&resolved.mount)?;
        let (channel, _) = channel_and_thread(&resolved.native_thread_id);
        let request = spec(
            &token,
            "reactions.add",
            json!({ "channel": channel, "name": "eyes", "timestamp": handle }),
        );
        let resp = self
            .http()
            .execute_spec(&request, timeout())
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        // A replayed inbound reacting twice counts as done (P11).
        if slack_error_code(&resp).as_deref() == Some("already_reacted") {
            return Ok(());
        }
        classify_slack(&resp)?;
        Ok(())
    }

    pub(super) async fn slack_delete(
        &self,
        resolved: &ResolvedThread,
        handle: &str,
    ) -> Result<(), SendError> {
        let handle = unscope_maybe(&resolved.installation, handle)?;
        if !is_slack_message_ts(handle) {
            return Err(SendError::permanent("Invalid Slack message timestamp"));
        }
        let token = super::slack_token(&resolved.mount)?;
        let (channel, _) = channel_and_thread(&resolved.native_thread_id);
        let request = spec(
            &token,
            "chat.delete",
            json!({ "channel": channel, "ts": handle }),
        );
        let resp = self
            .http()
            .execute_spec(&request, timeout())
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        // A message already gone is what the delete asked for (P12).
        if slack_error_code(&resp).as_deref() == Some("message_not_found") {
            return Ok(());
        }
        classify_slack(&resp)?;
        Ok(())
    }

    pub(super) async fn slack_message_link(
        &self,
        resolved: &ResolvedThread,
        handle: &str,
    ) -> Result<Option<String>, SendError> {
        let handle = unscope_maybe(&resolved.installation, handle)?;
        if !is_slack_message_ts(handle) {
            return Ok(None);
        }
        let token = super::slack_token(&resolved.mount)?;
        let (channel, _) = channel_and_thread(&resolved.native_thread_id);
        let request = spec(
            &token,
            "chat.getPermalink",
            json!({ "channel": channel, "message_ts": handle }),
        );
        let resp = self
            .http()
            .execute_spec(&request, timeout())
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        if let Some(code) = slack_error_code(&resp)
            && SLACK_MISSING_MESSAGE_ERRORS.contains(&code.as_str())
        {
            return Ok(None);
        }
        let answer = classify_slack(&resp)?;
        let permalink = answer
            .get("permalink")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let parsed = reqwest::Url::parse(permalink).ok();
        Ok(parsed
            .filter(|url| url.scheme() == "https")
            .map(|_| permalink.to_owned()))
    }

    pub(super) async fn slack_history(
        &self,
        resolved: &ResolvedThread,
        before: &str,
        limit: usize,
    ) -> Result<Vec<HistoryMessage>, SendError> {
        let before = unscope_maybe(&resolved.installation, before)?;
        let token = super::slack_token(&resolved.mount)?;
        let (channel, _) = channel_and_thread(&resolved.native_thread_id);
        let request = spec(
            &token,
            "conversations.history",
            json!({ "channel": channel, "limit": limit + 1 }),
        );
        let answer = execute(self, &request).await?;
        let Some(messages) = answer.get("messages").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        // The API answers newest first; the surface works
        // oldest-first (P15): everything before the given message
        // on the page, then the last `limit`. Absent → nothing.
        let chronological: Vec<&Value> = messages.iter().rev().collect();
        let Some(end) = chronological
            .iter()
            .position(|m| m.get("ts").and_then(Value::as_str) == Some(before))
        else {
            return Ok(Vec::new());
        };
        let page = &chronological[..end];
        let start = page.len().saturating_sub(limit);
        Ok(page[start..]
            .iter()
            .map(|m| HistoryMessage {
                handle: scoped_handle(&resolved.installation, m),
                author: m
                    .get("user")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                body: m
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                sent_at_ms: m
                    .get("ts")
                    .and_then(Value::as_str)
                    .and_then(parse_slack_ts_ms),
            })
            .collect())
    }

    pub(super) async fn slack_fetch_channel_name(
        &self,
        resolved: &ResolvedThread,
    ) -> Result<Option<String>, SendError> {
        let token = super::slack_token(&resolved.mount)?;
        let (channel, _) = channel_and_thread(&resolved.native_thread_id);
        if channel.starts_with('D') {
            return Ok(None);
        }
        let state = self.slack_name_state(&channel);
        let mut guard = state.lock().await;
        let now = self.now();
        if let Some(expires) = guard.expires_at
            && now < expires
        {
            return Ok(guard.name.clone());
        }
        let request = spec(&token, "conversations.info", json!({ "channel": channel }));
        let fetched = self
            .http()
            .execute_spec(&request, timeout())
            .await
            .map_err(|_| SendError::transient("provider request failed"));
        let answer = match fetched {
            Ok(resp) => match classify_slack(&resp) {
                Ok(answer) => answer,
                Err(error) => {
                    // A failure is not cached: the next message retries.
                    guard.name = None;
                    guard.expires_at = None;
                    return Err(error);
                }
            },
            Err(error) => {
                guard.name = None;
                guard.expires_at = None;
                return Err(error);
            }
        };
        let info = answer.get("channel").cloned().unwrap_or(Value::Null);
        let is_dm = info.get("is_dm").and_then(Value::as_bool) == Some(true);
        let name = if is_dm {
            None
        } else {
            info.get("name").and_then(Value::as_str).map(str::to_owned)
        };
        guard.name = name.clone();
        guard.expires_at = Some(now + SLACK_CHANNEL_NAME_TTL);
        Ok(name)
    }
}

/// The mount a Slack installation answers with (MSG-1 step 3):
/// token from the installation, signing secret from workspace mode.
pub(super) fn installation_mount(
    installation: &MessagingInstallationRecord,
    signing_secret: &str,
) -> crate::messaging_rest::MountedPlatform {
    crate::messaging_rest::MountedPlatform {
        provider: "slack".into(),
        adapter_name: "slack".into(),
        capabilities: crate::messaging_rest::SLACK_DESCRIPTOR.capabilities,
        outbound: crate::messaging_rest::SLACK_DESCRIPTOR.outbound,
        address: None,
        config: PlatformConfig::Slack {
            bot_token: installation.credential.clone(),
            signing_secret: signing_secret.to_owned(),
        },
        webhook: crate::messaging_rest::SLACK_DESCRIPTOR.webhook,
    }
}

fn unscope_maybe<'a>(
    installation: &Option<Box<MessagingInstallationRecord>>,
    handle: &'a str,
) -> Result<&'a str, SendError> {
    match installation {
        Some(inst) => unscope_handle(inst, handle),
        None => Ok(handle),
    }
}

fn scoped_handle(
    installation: &Option<Box<MessagingInstallationRecord>>,
    message: &Value,
) -> String {
    let ts = message
        .get("ts")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match installation {
        Some(inst) => format!("{}:{ts}", inst.workspace_id),
        None => ts.to_owned(),
    }
}

fn parse_slack_ts_ms(ts: &str) -> Option<i64> {
    let (secs, micros) = ts.split_once('.')?;
    let secs: i64 = secs.parse().ok()?;
    let micros: i64 = micros.parse().ok()?;
    Some(secs * 1000 + micros / 1000)
}

/// The upload address comes from Slack's answer: https on a
/// slack.com host only (MSG-5 build step 4).
fn valid_upload_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    match parsed.host_str() {
        Some(host) => host == "slack.com" || host.ends_with(".slack.com"),
        None => false,
    }
}
