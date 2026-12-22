//! Teams sends (MSG-30 V1): Bot Framework connector
//! activities with an application token (MSAL client
//! credentials for the `api.botframework.com` scope,
//! cached until shortly before expiry), markdown text
//! activities, files as data-URI attachments, typing
//! activities, and conversation creation for direct
//! threads. No failure class is permanent in TS
//! (`handleTeamsError` maps to retryable Chat SDK
//! errors and the platform declares no permanent
//! predicate), so classification is the shared one.

use base64::Engine;
use serde_json::{Value, json};

use crate::messaging_receive::teams::{decode_thread_id, encode_thread_id};
use crate::messaging_registry::ResolvedThread;
use crate::messaging_rest::{PlatformConfig, RequestSpec};

use super::http;
use super::{PlatformSender, SendError, SendFile, SentMessage, generic_classify};

const TOKEN_URL: &str = "https://login.microsoftonline.com/botframework.com/oauth2/v2.0/token";
const TOKEN_SCOPE: &str = "https://api.botframework.com/.default";
const TOKEN_EXPIRY_MARGIN_SECS: u64 = 300;
const DEFAULT_SERVICE_URL: &str = "https://smba.trafficmanager.net/teams";

struct TeamsAccess {
    app_id: String,
    app_password: String,
    app_tenant_id: String,
    token_url: String,
}

fn access(resolved: &ResolvedThread) -> Result<TeamsAccess, SendError> {
    match &resolved.mount.config {
        PlatformConfig::Teams {
            app_id,
            app_password,
            app_tenant_id,
            token_url,
            ..
        } => Ok(TeamsAccess {
            app_id: app_id.clone(),
            app_password: app_password.clone(),
            app_tenant_id: app_tenant_id.clone(),
            token_url: token_url.clone().unwrap_or_else(|| TOKEN_URL.to_owned()),
        }),
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}

fn access_from_mount(
    mount: &crate::messaging_rest::MountedPlatform,
) -> Result<TeamsAccess, SendError> {
    match &mount.config {
        PlatformConfig::Teams {
            app_id,
            app_password,
            app_tenant_id,
            token_url,
            ..
        } => Ok(TeamsAccess {
            app_id: app_id.clone(),
            app_password: app_password.clone(),
            app_tenant_id: app_tenant_id.clone(),
            token_url: token_url.clone().unwrap_or_else(|| TOKEN_URL.to_owned()),
        }),
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}

fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn normalize_service_url(service_url: &str) -> String {
    service_url.trim_end_matches('/').to_owned()
}

struct TeamsTarget {
    conversation_id: String,
    service_url: String,
    conversation_type: Option<String>,
}

fn target(native_thread_id: &str) -> Result<TeamsTarget, SendError> {
    decode_thread_id(native_thread_id)
        .map(
            |(conversation_id, service_url, conversation_type)| TeamsTarget {
                conversation_id,
                service_url,
                conversation_type,
            },
        )
        .ok_or_else(|| SendError::transient("invalid teams thread id"))
}

fn conversation_ref(target: &TeamsTarget) -> Value {
    match &target.conversation_type {
        Some(kind) => json!({ "id": target.conversation_id, "conversationType": kind }),
        None => json!({ "id": target.conversation_id }),
    }
}

impl PlatformSender {
    /// The application token: fetched once per app,
    /// reused until shortly before expiry; a refused
    /// fetch is not cached.
    async fn teams_token(&self, access: &TeamsAccess) -> Result<String, SendError> {
        let mut guard = self.teams_token_state.lock().await;
        let now = self.now();
        if guard.app_id.as_deref() == Some(access.app_id.as_str())
            && let Some(token) = &guard.token
            && let Some(expires) = guard.expires_at
            && now < expires
        {
            return Ok(token.clone());
        }
        let body = format!(
            "grant_type=client_credentials&client_id={}&client_secret={}&scope={}",
            form_encode(&access.app_id),
            form_encode(&access.app_password),
            form_encode(TOKEN_SCOPE)
        );
        let request = super::http::RawRequest {
            method: "POST".to_owned(),
            url: access.token_url.clone(),
            headers: vec![(
                "content-type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            )],
            body: body.into_bytes(),
        };
        let clear = |guard: &mut super::TeamsTokenState| {
            guard.app_id = None;
            guard.token = None;
            guard.expires_at = None;
        };
        let resp = match self
            .http()
            .execute_raw(&request, http::DEFAULT_SEND_TIMEOUT)
            .await
        {
            Ok(resp) => resp,
            Err(_) => {
                clear(&mut guard);
                return Err(SendError::transient("provider request failed"));
            }
        };
        let token = (200..300)
            .contains(&resp.status)
            .then(|| resp.body.get("access_token").and_then(Value::as_str))
            .flatten()
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let Some(token) = token else {
            clear(&mut guard);
            return Err(SendError::transient("Teams token request failed"));
        };
        let expires_in = resp
            .body
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(3600);
        let ttl = expires_in.saturating_sub(TOKEN_EXPIRY_MARGIN_SECS).max(1);
        guard.app_id = Some(access.app_id.clone());
        guard.expires_at = Some(now + std::time::Duration::from_secs(ttl));
        guard.token = Some(token.clone());
        Ok(token)
    }

    async fn teams_post_activity(
        &self,
        access: &TeamsAccess,
        target: &TeamsTarget,
        activity: Value,
    ) -> Result<Value, SendError> {
        let token = self.teams_token(access).await?;
        let url = format!(
            "{}/v3/conversations/{}/activities",
            normalize_service_url(&target.service_url),
            target.conversation_id
        );
        let spec = RequestSpec {
            provider: "teams".into(),
            method: "POST".into(),
            url,
            headers: vec![
                ("authorization".to_owned(), format!("Bearer {token}")),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            body: activity,
        };
        let resp = self
            .http()
            .execute_spec(&spec, http::BOUNDED_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        generic_classify(&resp)
    }

    pub(super) async fn teams_send(
        &self,
        resolved: &ResolvedThread,
        body: &str,
        file: Option<&SendFile>,
    ) -> Result<SentMessage, SendError> {
        let access = access(resolved)?;
        let target = target(&resolved.native_thread_id)?;
        let mut activity = json!({
            "type": "message",
            "text": body,
            "textFormat": "markdown",
            "from": { "id": access.app_id, "role": "bot" },
            "conversation": conversation_ref(&target),
        });
        if let Some(file) = file {
            activity["attachments"] = json!([{
                "contentType": file.mime_type,
                "contentUrl": format!(
                    "data:{};base64,{}",
                    file.mime_type,
                    base64::engine::general_purpose::STANDARD.encode(&file.data)
                ),
                "name": file.name,
            }]);
        }
        let answer = self.teams_post_activity(&access, &target, activity).await?;
        Ok(SentMessage {
            handle: answer
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            transport: None,
        })
    }

    /// Typing receipt (P11): a typing activity to the
    /// same conversation.
    pub(super) async fn teams_typing(&self, resolved: &ResolvedThread) -> Result<(), SendError> {
        let access = access(resolved)?;
        let target = target(&resolved.native_thread_id)?;
        let activity = json!({
            "type": "typing",
            "from": { "id": access.app_id, "role": "bot" },
            "conversation": conversation_ref(&target),
        });
        self.teams_post_activity(&access, &target, activity).await?;
        Ok(())
    }

    /// Opens a direct conversation (the adapter's
    /// `openDM` create call against the default service
    /// URL; TS first reads a per-user cached service URL
    /// written by earlier inbound activities, which this
    /// sender does not keep).
    pub(super) async fn teams_open_direct(
        &self,
        mount: &crate::messaging_rest::MountedPlatform,
        address: &str,
    ) -> Result<String, SendError> {
        let access = access_from_mount(mount)?;
        let token = self.teams_token(&access).await?;
        let url = format!(
            "{}/v3/conversations",
            normalize_service_url(DEFAULT_SERVICE_URL)
        );
        let spec = RequestSpec {
            provider: "teams".into(),
            method: "POST".into(),
            url,
            headers: vec![
                ("authorization".to_owned(), format!("Bearer {token}")),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            body: json!({
                "isGroup": false,
                "bot": { "id": access.app_id, "name": "" },
                "members": [{ "id": address, "name": "", "role": "user" }],
                "tenantId": access.app_tenant_id,
                "channelData": { "tenant": { "id": access.app_tenant_id } },
            }),
        };
        let resp = self
            .http()
            .execute_spec(&spec, http::BOUNDED_SEND_TIMEOUT)
            .await
            .map_err(|_| SendError::transient("provider request failed"))?;
        let answer = generic_classify(&resp)?;
        let conversation_id = answer
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| SendError::transient("Teams did not return a conversation ID"))?;
        Ok(encode_thread_id(
            conversation_id,
            DEFAULT_SERVICE_URL,
            Some("personal"),
        ))
    }
}
