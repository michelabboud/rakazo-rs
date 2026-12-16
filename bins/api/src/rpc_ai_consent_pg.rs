//! `aiConsent/*` on Postgres (ACC-7): status gathers the
//! recipients (see `ai_recipients`); allow and decline check the
//! asked scope/version/keys against a freshly computed list, then
//! write in one transaction; revoke deletes and answers a fresh
//! status. Consent in one space never counts in another.
//! TS source: apps/api/src/account/ai-consent.ts,
//! apps/api/src/routes/account.ts (revoke).

use serde_json::Value;
use sqlx::PgPool;

use rakazo_adapters::ai_recipient::consent_scope;
use rakazo_contracts::account::{
    AI_DISCLOSURE_VERSION, AiConsentQuery, AiDataUse, AiRecipient, VoiceOperation,
};
use rakazo_contracts::spaces::SettingsScope;
use rakazo_db::ai_consent;
use rakazo_db::system_tx::{Isolation, begin};

use crate::ai_recipients::{collect, env_trimmed};
use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};

const AI_PRIVACY_URL: &str = "https://rakazo.com/privacy/";
const CONFLICT_TEXT: &str = "AI data sharing changed. Review it again.";

fn bad_input(procedure: &str, field: &str) -> RpcError {
    RpcError::bad_request(format!("{procedure} input is invalid: {field}"))
}

fn storage_error(error: &str) -> RpcError {
    tracing::error!("ai consent storage failed: {error}");
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Account storage failed".into(),
        status: 500,
    }
}

fn conflict() -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: CONFLICT_TEXT.into(),
        status: 409,
    }
}

fn privacy_url() -> String {
    env_trimmed("PRIVACY_POLICY_URL").unwrap_or_else(|| AI_PRIVACY_URL.to_owned())
}

async fn read_tx(pool: &PgPool) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, RpcError> {
    begin(pool, "read AI data sharing", Isolation::ReadCommitted)
        .await
        .map_err(|e| storage_error(&e.to_string()))
}

fn opt_string(
    object: &serde_json::Map<String, Value>,
    procedure: &str,
    field: &str,
) -> Result<Option<String>, RpcError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(bad_input(procedure, field)),
    }
}

fn req_string(
    object: &serde_json::Map<String, Value>,
    procedure: &str,
    field: &str,
) -> Result<String, RpcError> {
    match object.get(field) {
        Some(Value::String(text)) => Ok(text.clone()),
        _ => Err(bad_input(procedure, field)),
    }
}

fn opt_scope(
    object: &serde_json::Map<String, Value>,
    procedure: &str,
    field: &str,
) -> Result<Option<SettingsScope>, RpcError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => match text.as_str() {
            "account" => Ok(Some(SettingsScope::Account)),
            "space" => Ok(Some(SettingsScope::Space)),
            _ => Err(bad_input(procedure, field)),
        },
        Some(_) => Err(bad_input(procedure, field)),
    }
}

fn parse_query(
    object: &serde_json::Map<String, Value>,
    procedure: &str,
) -> Result<AiConsentQuery, RpcError> {
    let uses = match object.get("uses") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut parsed = Vec::new();
            for item in items {
                match item.as_str() {
                    Some("model") => parsed.push(AiDataUse::Model),
                    Some("voice") => parsed.push(AiDataUse::Voice),
                    Some("memory") => parsed.push(AiDataUse::Memory),
                    _ => return Err(bad_input(procedure, "uses")),
                }
            }
            Some(parsed)
        }
        Some(_) => return Err(bad_input(procedure, "uses")),
    };
    let voice_operation = match object.get("voiceOperation") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => match text.as_str() {
            "synthesize" => Some(VoiceOperation::Synthesize),
            "transcribe" => Some(VoiceOperation::Transcribe),
            _ => return Err(bad_input(procedure, "voiceOperation")),
        },
        Some(_) => return Err(bad_input(procedure, "voiceOperation")),
    };
    Ok(AiConsentQuery {
        bot_id: opt_string(object, procedure, "botId")?,
        group_id: opt_string(object, procedure, "groupId")?,
        routine_id: opt_string(object, procedure, "routineId")?,
        page_id: opt_string(object, procedure, "pageId")?,
        uses,
        voice_operation,
        settings_scope: opt_scope(object, procedure, "settingsScope")?,
    })
}

fn object_input<'a>(
    input: &'a Value,
    procedure: &str,
) -> Result<&'a serde_json::Map<String, Value>, RpcError> {
    if input.is_null() {
        // The query schema defaults to the empty query.
        static EMPTY: std::sync::OnceLock<serde_json::Map<String, Value>> =
            std::sync::OnceLock::new();
        return Ok(EMPTY.get_or_init(serde_json::Map::new));
    }
    input
        .as_object()
        .ok_or_else(|| bad_input(procedure, "input"))
}

fn parse_keys(
    object: &serde_json::Map<String, Value>,
    procedure: &str,
) -> Result<Vec<String>, RpcError> {
    let items = match object.get("keys") {
        Some(Value::Array(items)) if (1..=200).contains(&items.len()) => items,
        _ => return Err(bad_input(procedure, "keys")),
    };
    let mut keys = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some(key) => keys.push(key.to_owned()),
            None => return Err(bad_input(procedure, "keys")),
        }
    }
    Ok(keys)
}

fn scope_of(user_id: &str, space_id: &str, page_id: Option<&str>) -> String {
    consent_scope(user_id, space_id, page_id)
}

fn status_value(scope: String, recipients: Vec<AiRecipient>) -> Value {
    serde_json::json!({
        "scope": scope,
        "version": AI_DISCLOSURE_VERSION,
        "privacyUrl": privacy_url(),
        "recipients": serde_json::to_value(recipients).unwrap_or(Value::Null),
    })
}

/// `aiConsent/status` (S1-S11): a page id answers only that page's
/// recipient — the page source is not connected yet, so the list
/// is empty with the page-scoped scope.
pub(crate) async fn status(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let object = object_input(call.input, "aiConsent.status")?;
    let query = parse_query(object, "aiConsent.status")?;
    status_for(pg, call, &query).await
}

async fn status_for(
    pg: &AccountPg,
    call: &Call<'_>,
    query: &AiConsentQuery,
) -> Result<Value, RpcError> {
    let user_id = call.context.actor.user_id.as_str();
    let space_id = call.context.actor.space_id.as_str();
    if let Some(page_id) = &query.page_id {
        return Ok(status_value(
            scope_of(user_id, space_id, Some(page_id)),
            Vec::new(),
        ));
    }
    let mut tx = read_tx(&pg.pool).await?;
    let recipients = collect(&mut tx, user_id, space_id, query).await?;
    tx.rollback().await.ok();
    Ok(status_value(scope_of(user_id, space_id, None), recipients))
}

fn recipients_of(value: &Value) -> Vec<AiRecipient> {
    serde_json::from_value(value["recipients"].clone()).unwrap_or_default()
}

/// `aiConsent/allow` (W1, W2): the list is recomputed with the same
/// settings copy and page; a changed scope/version or an unlisted
/// key conflicts and writes nothing.
pub(crate) async fn allow(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let object = call
        .input
        .as_object()
        .ok_or_else(|| bad_input("aiConsent.allow", "input"))?;
    let scope = req_string(object, "aiConsent.allow", "scope")?;
    let version = req_string(object, "aiConsent.allow", "version")?;
    let keys = parse_keys(object, "aiConsent.allow")?;
    let page_id = opt_string(object, "aiConsent.allow", "pageId")?;
    let settings_scope = opt_scope(object, "aiConsent.allow", "settingsScope")?;
    let query = AiConsentQuery {
        page_id: page_id.clone(),
        settings_scope,
        ..Default::default()
    };
    let current = status_for(pg, call, &query).await?;
    let current_recipients = recipients_of(&current);
    let known: std::collections::HashSet<&str> =
        current_recipients.iter().map(|r| r.key.as_str()).collect();
    if scope != current["scope"].as_str().unwrap_or_default()
        || version != AI_DISCLOSURE_VERSION
        || keys.iter().any(|key| !known.contains(key.as_str()))
    {
        return Err(conflict());
    }
    let user_id = call.context.actor.user_id.clone();
    let space_id = call.context.actor.space_id.clone();
    let mut tx = read_tx(&pg.pool).await?;
    ai_consent::allow(&mut tx, user_id.as_str(), space_id.as_str(), &keys)
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
    // Answered from a fresh list, as TS answers: the declined flag
    // the write just cleared must not ride along from the old one.
    status_for(pg, call, &query).await
}

/// `aiConsent/decline` (W3): every key must be optional in the
/// list for the named target, else the same conflict.
pub(crate) async fn decline(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let object = call
        .input
        .as_object()
        .ok_or_else(|| bad_input("aiConsent.decline", "input"))?;
    let scope = req_string(object, "aiConsent.decline", "scope")?;
    let version = req_string(object, "aiConsent.decline", "version")?;
    let keys = parse_keys(object, "aiConsent.decline")?;
    let query = AiConsentQuery {
        bot_id: opt_string(object, "aiConsent.decline", "botId")?,
        group_id: opt_string(object, "aiConsent.decline", "groupId")?,
        routine_id: opt_string(object, "aiConsent.decline", "routineId")?,
        ..Default::default()
    };
    let current = status_for(pg, call, &query).await?;
    let current_recipients = recipients_of(&current);
    let optional: std::collections::HashSet<&str> = current_recipients
        .iter()
        .filter(|r| r.optional == Some(true))
        .map(|r| r.key.as_str())
        .collect();
    if scope != current["scope"].as_str().unwrap_or_default()
        || version != AI_DISCLOSURE_VERSION
        || keys.iter().any(|key| !optional.contains(key.as_str()))
    {
        return Err(conflict());
    }
    let user_id = call.context.actor.user_id.clone();
    let space_id = call.context.actor.space_id.clone();
    let mut tx = read_tx(&pg.pool).await?;
    ai_consent::decline(&mut tx, user_id.as_str(), space_id.as_str(), &keys)
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
    Ok(serde_json::json!({ "ok": true }))
}

/// `aiConsent/revoke` (W4): delete this person's consents and
/// declines in this space (one key, or all for null), then answer
/// a fresh untargeted status.
pub(crate) async fn revoke(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let object = call
        .input
        .as_object()
        .ok_or_else(|| bad_input("aiConsent.revoke", "input"))?;
    let key = match object.get("key") {
        Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        _ => return Err(bad_input("aiConsent.revoke", "key")),
    };
    let user_id = call.context.actor.user_id.clone();
    let space_id = call.context.actor.space_id.clone();
    let mut tx = read_tx(&pg.pool).await?;
    ai_consent::revoke(&mut tx, user_id.as_str(), space_id.as_str(), key.as_deref())
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
    status_for(pg, call, &AiConsentQuery::default()).await
}
