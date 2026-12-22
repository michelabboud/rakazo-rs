//! MSG-30 V1-V3: Microsoft Teams receiving over the Bot
//! Framework protocol (`@microsoft/teams.apps`
//! `ServiceTokenValidator`, `@chat-adapter/teams`
//! `handleMessageActivity`): RS256 tokens verified
//! against the Bot Framework JWKS (issuer, audience,
//! expiry with a 300 s tolerance, and the `serviceurl`
//! claim held to the body's `serviceUrl`), keys fetched
//! over HTTPS and cached for a limited time. The SDK
//! does not check the `tid` claim, so neither does this
//! (a deviation from the plan's trap note; the tenant is
//! bound by the app id audience plus the single-tenant
//! app type). Direct messages only: the surface drops
//! group and channel activities (V1), as does this
//! decoder. Inbound markdown is bounded per webhook
//! (V3): text past the budget keeps its raw HTML, and
//! text past the converter budget keeps the adapter's
//! plain-text fallback.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use serde_json::Value;

use super::{DecodeCtx, Decoded, PlatformConfig, Refused, json_body};
use crate::messaging_twa::{
    MessagingInboundAttachment, MessagingInboundEvent, MessagingInboundMessage,
};

/// Bot Framework OpenID keys (PUBLIC cloud environment).
pub const DEFAULT_JWKS_URL: &str = "https://login.botframework.com/v1/.well-known/keys";
const TOKEN_ISSUER: &str = "https://api.botframework.com";
const CLOCK_TOLERANCE_SECS: i64 = 300;
const JWKS_CACHE_SECS: i64 = 600;
const JWKS_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

const FILE_DOWNLOAD_INFO: &str = "application/vnd.microsoft.teams.file.download.info";
const ADAPTIVE_CARD: &str = "application/vnd.microsoft.card.adaptive";

#[derive(Clone)]
struct Jwk {
    kid: String,
    n: String,
    e: String,
}

/// Signing-key cache (the SDK's jwks-rsa client): keys
/// are fetched over HTTPS and kept for ten minutes;
/// an unknown kid refreshes once.
pub struct TeamsState {
    client: reqwest::Client,
    cache: Mutex<Option<(Vec<Jwk>, i64)>>,
}

impl Default for TeamsState {
    fn default() -> Self {
        Self::new()
    }
}

impl TeamsState {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            cache: Mutex::new(None),
        }
    }

    async fn keys_for(&self, url: &str, kid: &str, now_secs: i64) -> Vec<Jwk> {
        {
            let guard = self.cache.lock().expect("teams jwks cache");
            if let Some((keys, fetched_at)) = guard.as_ref()
                && now_secs.saturating_sub(*fetched_at) < JWKS_CACHE_SECS
                && keys.iter().any(|key| key.kid == kid)
            {
                return keys.clone();
            }
        }
        let fetched = self.fetch(url).await;
        let keys = fetched.unwrap_or_default();
        if !keys.is_empty() {
            *self.cache.lock().expect("teams jwks cache") = Some((keys.clone(), now_secs));
        }
        keys
    }

    async fn fetch(&self, url: &str) -> Option<Vec<Jwk>> {
        let resp = self
            .client
            .get(url)
            .timeout(JWKS_FETCH_TIMEOUT)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body: Value = resp.json().await.ok()?;
        let mut keys = Vec::new();
        if let Some(items) = body.get("keys").and_then(Value::as_array) {
            for item in items {
                let (Some(kid), Some(n), Some(e)) = (
                    item.get("kid").and_then(Value::as_str),
                    item.get("n").and_then(Value::as_str),
                    item.get("e").and_then(Value::as_str),
                ) else {
                    continue;
                };
                keys.push(Jwk {
                    kid: kid.to_owned(),
                    n: n.to_owned(),
                    e: e.to_owned(),
                });
            }
        }
        Some(keys)
    }
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut padded = text.replace('-', "+").replace('_', "/");
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()
}

fn b64url_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn jwt_part(token: &str, index: usize) -> Option<Vec<u8>> {
    b64url_decode(token.split('.').nth(index)?)
}

fn verify_signature(jwk: &Jwk, token: &str) -> bool {
    let (Some(n), Some(e)) = (b64url_decode(&jwk.n), b64url_decode(&jwk.e)) else {
        return false;
    };
    let Some(signature) = token.rsplit('.').next().and_then(b64url_decode) else {
        return false;
    };
    let Some(signing_input) = token.rsplit_once('.').map(|(input, _)| input) else {
        return false;
    };
    let key = ring::signature::RsaPublicKeyComponents { n: &n, e: &e };
    key.verify(
        &ring::signature::RSA_PKCS1_2048_8192_SHA256,
        signing_input.as_bytes(),
        &signature,
    )
    .is_ok()
}

/// The SDK's service-url rule: one trailing slash
/// stripped, case-insensitive.
fn normalize_service_url(value: &str) -> String {
    value
        .strip_suffix('/')
        .unwrap_or(value)
        .to_ascii_lowercase()
}

/// Validates one bearer token (SDK `JwtValidator` plus
/// the service-token `serviceurl` hold): RS256 only,
/// the Bot Framework issuer, this app in the audience,
/// expiry (and not-before) inside the clock tolerance,
/// and the service-url claim held to the body's
/// `serviceUrl` when the body names one.
async fn verify_token(
    state: &TeamsState,
    jwks_url: &str,
    token: &str,
    app_id: &str,
    body_service_url: Option<&str>,
    now_secs: i64,
) -> bool {
    let Some(header_bytes) = jwt_part(token, 0) else {
        return false;
    };
    let Ok(header) = serde_json::from_slice::<Value>(&header_bytes) else {
        return false;
    };
    if header.get("alg").and_then(Value::as_str) != Some("RS256") {
        return false;
    }
    let Some(kid) = header.get("kid").and_then(Value::as_str) else {
        return false;
    };
    let keys = state.keys_for(jwks_url, kid, now_secs).await;
    let Some(key) = keys.iter().find(|key| key.kid == kid) else {
        return false;
    };
    if !verify_signature(key, token) {
        return false;
    }
    let Some(payload_bytes) = jwt_part(token, 1) else {
        return false;
    };
    let Ok(claims) = serde_json::from_slice::<Value>(&payload_bytes) else {
        return false;
    };
    if claims.get("iss").and_then(Value::as_str) != Some(TOKEN_ISSUER) {
        return false;
    }
    let audiences = [
        app_id.to_owned(),
        format!("api://botid-{app_id}"),
        format!("api://{app_id}"),
    ];
    let audience_ok = match claims.get("aud") {
        Some(Value::String(text)) => audiences.iter().any(|expected| expected == text),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .any(|text| audiences.iter().any(|expected| expected == text)),
        _ => false,
    };
    if !audience_ok {
        return false;
    }
    if let Some(exp) = claims.get("exp").and_then(Value::as_i64)
        && now_secs > exp.saturating_add(CLOCK_TOLERANCE_SECS)
    {
        return false;
    }
    if let Some(nbf) = claims.get("nbf").and_then(Value::as_i64)
        && nbf.saturating_sub(CLOCK_TOLERANCE_SECS) > now_secs
    {
        return false;
    }
    if let Some(expected) = body_service_url {
        let Some(claim) = claims.get("serviceurl").and_then(Value::as_str) else {
            return false;
        };
        if normalize_service_url(claim) != normalize_service_url(expected) {
            return false;
        }
    }
    true
}

/// `parseConversationType`: the three conversation
/// types the adapter names.
pub fn parse_conversation_type(value: Option<&str>) -> Option<&'static str> {
    match value {
        Some("channel") => Some("channel"),
        Some("groupChat") => Some("groupChat"),
        Some("personal") => Some("personal"),
        _ => None,
    }
}

/// `conversationTypeFromActivity`: the explicit claim,
/// then the `isGroup` fallback (channel when the
/// activity names a team).
pub fn conversation_type_from_activity(activity: &Value) -> Option<&'static str> {
    let conversation = activity.get("conversation");
    let explicit = conversation
        .and_then(|value| value.get("conversationType"))
        .and_then(Value::as_str)
        .and_then(|text| parse_conversation_type(Some(text)));
    if let Some(explicit) = explicit {
        return Some(explicit);
    }
    match conversation
        .and_then(|value| value.get("isGroup"))
        .and_then(Value::as_bool)
    {
        Some(false) => Some("personal"),
        Some(true) => {
            let team_named = activity
                .get("channelData")
                .and_then(|data| data.get("team"))
                .and_then(|team| team.get("id"))
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty());
            Some(if team_named { "channel" } else { "groupChat" })
        }
        None => None,
    }
}

/// `encodeThreadId`: base64url conversation id and
/// service URL, with the conversation type only when
/// the legacy shapes would misread it.
pub fn encode_thread_id(
    conversation_id: &str,
    service_url: &str,
    conversation_type: Option<&str>,
) -> String {
    let legacy_is_dm = !conversation_id.starts_with("19:");
    let legacy_head = conversation_id.split(';').next().unwrap_or_default();
    let legacy_is_channel = legacy_head.ends_with("@thread.tacv2");
    let explicit_is_dm = conversation_type == Some("personal");
    let type_differs = match conversation_type {
        None => false,
        Some(_) => {
            explicit_is_dm != legacy_is_dm
                || (!explicit_is_dm && (conversation_type == Some("channel")) != legacy_is_channel)
        }
    };
    let base = format!(
        "teams:{}:{}",
        b64url_encode(conversation_id.as_bytes()),
        b64url_encode(service_url.as_bytes())
    );
    match (type_differs, conversation_type) {
        (true, Some(kind)) => format!("{base}:{kind}"),
        _ => base,
    }
}

/// `decodeThreadId`: the parts back, the type checked.
pub fn decode_thread_id(thread_id: &str) -> Option<(String, String, Option<String>)> {
    let parts: Vec<&str> = thread_id.split(':').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    if parts[0] != "teams" {
        return None;
    }
    let conversation_id = String::from_utf8_lossy(&b64url_decode(parts[1])?).into_owned();
    let service_url = String::from_utf8_lossy(&b64url_decode(parts[2])?).into_owned();
    let conversation_type = match (parts.len(), parts.get(3)) {
        (_, Some(raw)) if !raw.is_empty() => Some(parse_conversation_type(Some(raw))?.to_owned()),
        _ => None,
    };
    Some((conversation_id, service_url, conversation_type))
}

/// `isDM`: the explicit type wins; legacy ids starting
/// `19:` are not direct.
pub fn is_dm(conversation_id: &str, conversation_type: Option<&str>) -> bool {
    match conversation_type {
        Some(kind) => kind == "personal",
        None => !conversation_id.starts_with("19:"),
    }
}

fn is_bot_account_id(account_id: &str, app_id: &str) -> bool {
    if app_id.is_empty() {
        return false;
    }
    let normalized = account_id.to_ascii_lowercase();
    let expected = app_id.to_ascii_lowercase();
    normalized == expected || normalized.ends_with(&format!(":{expected}"))
}

fn refused401() -> Decoded {
    Decoded::Refused(Refused::invalid_webhook())
}

pub(super) async fn decode(
    platform: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    now_secs: i64,
    ctx: &mut DecodeCtx<'_>,
) -> Decoded {
    let app_id = platform
        .options
        .get("teamsAppId")
        .map(String::as_str)
        .unwrap_or_default();
    let jwks_url = platform
        .options
        .get("teamsJwksUrl")
        .map(String::as_str)
        .unwrap_or(DEFAULT_JWKS_URL);
    let Some(raw_header) = header_value(headers, "authorization") else {
        return refused401();
    };
    let token = raw_header.strip_prefix("Bearer ").unwrap_or(raw_header);
    let body_service_url = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("serviceUrl")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        });
    if !verify_token(
        ctx.teams,
        jwks_url,
        token,
        app_id,
        body_service_url.as_deref(),
        now_secs,
    )
    .await
    {
        return refused401();
    }
    let activity = match json_body(body, "Bad Request") {
        Ok(value) => value,
        Err(decoded) => return decoded,
    };
    if activity.get("type").and_then(Value::as_str) != Some("message") {
        return Decoded::Ignore;
    }
    // Card-action submits are actions, not messages; the
    // surface subscribes to none of them.
    if activity
        .get("value")
        .and_then(|value| value.get("actionId"))
        .is_some()
    {
        return Decoded::Ignore;
    }
    let conversation_id = activity
        .get("conversation")
        .and_then(|value| value.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let service_url = activity
        .get("serviceUrl")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let conversation_type = conversation_type_from_activity(&activity);
    let thread_id = encode_thread_id(conversation_id, service_url, conversation_type);
    if !is_dm(conversation_id, conversation_type) {
        return Decoded::Ignore;
    }
    let from = activity.get("from");
    let from_id = from
        .and_then(|value| value.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if is_bot_account_id(from_id, app_id) {
        return Decoded::Ignore;
    }
    let from_name = from
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let from_label = (from_name != from_id).then(|| from_name.to_owned());
    let raw_text = activity
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = raw_text.trim();
    let content = super::teams_text::teams_message_text(text, &mut ctx.budget);
    let attachments = teams_attachments(&activity);
    let media_url = teams_media_url(&activity);
    let handle = activity
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Decoded::Events(vec![MessagingInboundEvent::Message(
        MessagingInboundMessage {
            message_type: "message".to_string(),
            provider: platform.provider.clone(),
            handle,
            thread_id,
            is_direct: true,
            from: from_id.to_owned(),
            from_label,
            content,
            media_url,
            attachments,
            ..Default::default()
        },
    )])
}

fn teams_media_url(activity: &Value) -> Option<String> {
    let items = activity.get("attachments").and_then(Value::as_array)?;
    for item in items {
        if !included_attachment(item) {
            continue;
        }
        if let Some(url) = attachment_url(item) {
            return Some(url);
        }
    }
    None
}

fn teams_attachments(activity: &Value) -> Vec<MessagingInboundAttachment> {
    let mut out = Vec::new();
    let Some(items) = activity.get("attachments").and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        if !included_attachment(item) {
            continue;
        }
        let Some(url) = attachment_url(item) else {
            continue;
        };
        let mime_type = attachment_mime_type(item);
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| classify_attachment_type(mime_type.as_deref()).to_owned());
        out.push(MessagingInboundAttachment {
            name,
            mime_type: mime_type.unwrap_or_default(),
            size: None,
            reference: Some(url),
        });
    }
    out
}

/// The adapter's filter: adaptive cards and url-less
/// HTML attachments never become message attachments.
fn included_attachment(item: &Value) -> bool {
    let content_type = item.get("contentType").and_then(Value::as_str);
    if content_type == Some(ADAPTIVE_CARD) {
        return false;
    }
    if content_type == Some("text/html")
        && item
            .get("contentUrl")
            .and_then(Value::as_str)
            .is_none_or(|url| url.is_empty())
    {
        return false;
    }
    true
}

fn attachment_url(item: &Value) -> Option<String> {
    if item.get("contentType").and_then(Value::as_str) == Some(FILE_DOWNLOAD_INFO) {
        item.get("content")
            .and_then(|content| content.get("downloadUrl"))
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
    } else {
        item.get("contentUrl")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
    }
}

fn attachment_mime_type(item: &Value) -> Option<String> {
    let content_type = item.get("contentType").and_then(Value::as_str);
    if content_type != Some(FILE_DOWNLOAD_INFO) {
        return content_type.map(str::to_owned);
    }
    let file_type = item
        .get("content")
        .and_then(|content| content.get("fileType"))
        .and_then(Value::as_str);
    let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
    Some(infer_file_mime_type(name, file_type))
}

fn infer_file_mime_type(name: &str, file_type: Option<&str>) -> String {
    let raw = file_type
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| name.rsplit('.').next().unwrap_or_default().to_owned());
    let ext = raw
        .to_ascii_lowercase()
        .strip_prefix('.')
        .unwrap_or(&raw)
        .to_owned();
    let mime = match ext.as_str() {
        "apng" => "image/apng",
        "avif" => "image/avif",
        "csv" => "text/csv",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "gif" => "image/gif",
        "jpeg" => "image/jpeg",
        "jpg" => "image/jpeg",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "svg" => "image/svg+xml",
        "txt" => "text/plain",
        "webp" => "image/webp",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    };
    mime.to_owned()
}

fn classify_attachment_type(mime_type: Option<&str>) -> &'static str {
    match mime_type {
        Some(mime) if mime.starts_with("image/") => "image",
        Some(mime) if mime.starts_with("video/") => "video",
        Some(mime) if mime.starts_with("audio/") => "audio",
        _ => "file",
    }
}
