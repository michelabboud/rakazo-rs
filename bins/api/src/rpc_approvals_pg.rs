//! Approval rules and auto-review mode on Postgres (ACC-5): the
//! six procedures over `rakazo_db::approval_settings`, in the
//! account area mount. After each committed write the account's
//! preferences signal goes out (N1); refusals write nothing.
//! TS sources: apps/api/src/routes/account.ts (`approvalRules.*`,
//! `autoReview.*`, `loadAutoReviewSettings`).

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use rakazo_contracts::{
    approval_rule_value::{
        approval_mode_from_preference, approval_preference_from_mode,
        parse_connection_tool_rule_value,
    },
    integrations::{
        ActionApprovalMatchKind, ActionAutoReviewSettings, ApprovalEffectiveOutput,
        ApprovalRuleRemoveInput, ApprovalRuleSetInput, ApprovalRuleSetMatchKind,
        AutoReviewSetInput, EffectiveApprovalTarget,
    },
    spaces::SettingsScope,
};
use rakazo_db::approval_settings::{
    ApprovalRuleInput, ApprovalSettingsError, AutoReviewUpdate, DEFAULT_AUTO_REVIEW_PREFERENCE,
    MemberScope, find_preference, read_effective, remove_rule, save_preference, save_rule,
};

use rakazo_db::tenant::Tenant;

use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call, preferences_changed};

/// Whether some model can check actions for this member (G3). The
/// models area replaces the env-only implementation below.
pub trait ReviewerAvailability: Send + Sync {
    fn available(&self, user_id: &str, scope: Option<SettingsScope>) -> bool;
}

/// The server's own configuration only: a scripted reviewer in a
/// scripted runtime, the JEV reviewer with its deployment key, or
/// an explicit provider+model override whose deployment key is set.
/// Member credentials and model roles belong to the models area;
/// until it lands this may say false where a member's own model
/// could check (the apps then show a hint).
pub struct EnvReviewerAvailability;

impl ReviewerAvailability for EnvReviewerAvailability {
    fn available(&self, _user_id: &str, _scope: Option<SettingsScope>) -> bool {
        checker_configured_from_env()
    }
}

fn env_trimmed(name: &str) -> String {
    std::env::var(name)
        .map(|v| v.trim().to_owned())
        .unwrap_or_default()
}

fn checker_configured_from_env() -> bool {
    let provider = env_trimmed("RAKAZO_AUTO_REVIEW_PROVIDER").to_lowercase();
    if provider == "scripted" {
        return env_trimmed("AGENT_RUNTIME") == "scripted";
    }
    if provider == "jev" {
        return !env_trimmed("TYPESAFE_API_KEY").is_empty();
    }
    if provider.is_empty() || env_trimmed("RAKAZO_AUTO_REVIEW_MODEL").is_empty() {
        return false;
    }
    match provider.as_str() {
        "anthropic" => !env_trimmed("ANTHROPIC_API_KEY").is_empty(),
        "openrouter" => !env_trimmed("OPENROUTER_API_KEY").is_empty(),
        _ => false,
    }
}

/// The default reviewer for the account area mount.
pub(crate) fn env_reviewer() -> Arc<dyn ReviewerAvailability> {
    Arc::new(EnvReviewerAvailability)
}

fn storage_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Approval settings storage failed".into(),
        status: 500,
    }
}

fn map_error(error: ApprovalSettingsError) -> RpcError {
    match error {
        ApprovalSettingsError::Changed => RpcError {
            code: "APPROVAL_RULES_CHANGED",
            message: "Approval rules changed. Try again.".into(),
            status: 409,
        },
        ApprovalSettingsError::AsksEveryTime => RpcError::bad_request(
            "This tool requires approval each time and cannot be always allowed.",
        ),
        ApprovalSettingsError::AsksAboutEverySite => RpcError {
            code: "CONFLICT",
            message: "Your approval settings ask about every site. Change that rule in settings to allow every site.".into(),
            status: 409,
        },
        ApprovalSettingsError::NotMember => RpcError::unauthorized(),
        ApprovalSettingsError::Storage(error) => {
            tracing::error!("approval settings storage failed: {error}");
            storage_error()
        }
    }
}

fn parse<T: serde::de::DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

#[derive(Deserialize)]
struct ScopeInput {
    #[serde(default)]
    scope: Option<SettingsScope>,
}

fn parse_scope(input: &Value, procedure: &str) -> Result<Option<SettingsScope>, RpcError> {
    if input.is_null() {
        return Ok(None);
    }
    Ok(parse::<ScopeInput>(input, procedure)?.scope)
}

fn scope_of<'a>(call: &Call<'a>) -> MemberScope<'a> {
    MemberScope {
        user_id: call.context.actor.user_id.as_str(),
        space_id: call.context.actor.space_id.as_str(),
    }
}

fn to_output<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|_| storage_error())
}

/// `approvalRules/effective` (E1): target, rules and mode from one
/// repeatable-read snapshot.
pub(crate) async fn effective(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let scope = scope_of(call);
    let tenant = Tenant {
        space_id: scope.space_id,
        user_id: scope.user_id,
    };
    let (mut tx, _membership) = tenant
        .read(&pg.pool)
        .await
        .map_err(|e| crate::rpc_space_settings_pg::tenant_error(&e))?;
    let (target, rules, preference) = read_effective(&mut tx, &scope).await.map_err(map_error)?;
    let preference = preference.unwrap_or(DEFAULT_AUTO_REVIEW_PREFERENCE);
    to_output(ApprovalEffectiveOutput {
        target: EffectiveApprovalTarget {
            scope: target,
            space_id: call.context.actor.space_id.clone(),
        },
        rules,
        mode: approval_mode_from_preference(preference.enabled, preference.skip_approvals),
    })
}

/// `approvalRules/list` (L1).
pub(crate) async fn list(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let scope = scope_of(call);
    let requested = parse_scope(call.input, "approvalRules.list")?;
    let tenant = Tenant {
        space_id: scope.space_id,
        user_id: scope.user_id,
    };
    let (mut tx, _membership) = tenant
        .read(&pg.pool)
        .await
        .map_err(|e| crate::rpc_space_settings_pg::tenant_error(&e))?;
    let (_target, rules) = rakazo_db::approval_settings::list_rules(&mut tx, &scope, requested)
        .await
        .map_err(map_error)?;
    to_output(rules)
}

fn set_match_kind(kind: ApprovalRuleSetMatchKind) -> ActionApprovalMatchKind {
    match kind {
        ApprovalRuleSetMatchKind::Tool => ActionApprovalMatchKind::Tool,
        ApprovalRuleSetMatchKind::Connector => ActionApprovalMatchKind::Connector,
        ApprovalRuleSetMatchKind::Site => ActionApprovalMatchKind::Site,
        ApprovalRuleSetMatchKind::ConnectionTool => ActionApprovalMatchKind::ConnectionTool,
    }
}

/// `approvalRules/set` (W1-W7): validation first (trimmed value,
/// connection-tool parse), then one read-committed transaction.
pub(crate) async fn set(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let scope = scope_of(call);
    let parsed: ApprovalRuleSetInput = parse(call.input, "approvalRules.set")?;
    let match_value = parsed.match_value.trim().to_owned();
    if match_value.is_empty() {
        return Err(RpcError::bad_request(
            "approvalRules.set: matchValue must not be empty",
        ));
    }
    let match_kind = set_match_kind(parsed.match_kind);
    if match_kind == ActionApprovalMatchKind::ConnectionTool
        && parse_connection_tool_rule_value(&match_value).is_none()
    {
        return Err(RpcError::bad_request("Invalid connection tool"));
    }
    let input = ApprovalRuleInput {
        effect: parsed.effect,
        match_kind,
        match_value,
    };
    let tenant = Tenant {
        space_id: scope.space_id,
        user_id: scope.user_id,
    };
    let (mut tx, _membership) = tenant
        .begin_write(&pg.pool, rakazo_db::system_tx::Isolation::ReadCommitted)
        .await
        .map_err(|e| crate::rpc_space_settings_pg::tenant_error(&e))?;
    let saved = save_rule(
        &mut tx,
        &scope,
        &input,
        parsed.scope,
        parsed.expected_target.as_ref(),
        false,
    )
    .await
    .map_err(map_error)?;
    tx.commit().await.map_err(|e| {
        tracing::error!("approval settings commit failed: {e}");
        storage_error()
    })?;
    preferences_changed(pg, scope.user_id);
    to_output(saved)
}

/// `approvalRules/remove` (W8).
pub(crate) async fn remove(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let scope = scope_of(call);
    let parsed: ApprovalRuleRemoveInput = parse(call.input, "approvalRules.remove")?;
    let tenant = Tenant {
        space_id: scope.space_id,
        user_id: scope.user_id,
    };
    let (mut tx, _membership) = tenant
        .begin_write(&pg.pool, rakazo_db::system_tx::Isolation::ReadCommitted)
        .await
        .map_err(|e| crate::rpc_space_settings_pg::tenant_error(&e))?;
    remove_rule(
        &mut tx,
        &scope,
        parsed.id.as_str(),
        parsed.scope,
        parsed.expected_target.as_ref(),
    )
    .await
    .map_err(map_error)?;
    tx.commit().await.map_err(|e| {
        tracing::error!("approval settings commit failed: {e}");
        storage_error()
    })?;
    preferences_changed(pg, scope.user_id);
    Ok(serde_json::json!({ "ok": true }))
}

fn settings_output(
    pg: &AccountPg,
    user_id: &str,
    requested: Option<SettingsScope>,
    preference: Option<rakazo_db::approval_settings::AutoReviewPreference>,
) -> Result<Value, RpcError> {
    let preference = preference.unwrap_or(DEFAULT_AUTO_REVIEW_PREFERENCE);
    to_output(ActionAutoReviewSettings {
        mode: approval_mode_from_preference(preference.enabled, preference.skip_approvals),
        enabled: preference.enabled,
        checker_available: pg.reviewer.available(user_id, requested),
        skip_approvals: preference.skip_approvals,
    })
}

/// `autoReview/get` (G1, G3).
pub(crate) async fn auto_review_get(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let scope = scope_of(call);
    let requested = parse_scope(call.input, "autoReview.get")?;
    let tenant = Tenant {
        space_id: scope.space_id,
        user_id: scope.user_id,
    };
    let (mut tx, _membership) = tenant
        .read(&pg.pool)
        .await
        .map_err(|e| crate::rpc_space_settings_pg::tenant_error(&e))?;
    let (_target, preference) = find_preference(&mut tx, &scope, requested)
        .await
        .map_err(map_error)?;
    settings_output(pg, scope.user_id, requested, preference)
}

/// `autoReview/set` (G2): `mode` wins over the flags; only given
/// fields change. The answer is re-read after the commit, like TS.
pub(crate) async fn auto_review_set(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let scope = scope_of(call);
    let parsed: AutoReviewSetInput = parse(call.input, "autoReview.set")?;
    let update = match parsed.mode {
        Some(mode) => {
            let (enabled, skip_approvals) = approval_preference_from_mode(mode);
            AutoReviewUpdate {
                enabled: Some(enabled),
                skip_approvals: Some(skip_approvals),
            }
        }
        None => AutoReviewUpdate {
            enabled: parsed.enabled,
            skip_approvals: parsed.skip_approvals,
        },
    };
    let tenant = Tenant {
        space_id: scope.space_id,
        user_id: scope.user_id,
    };
    let (mut tx, _membership) = tenant
        .begin_write(&pg.pool, rakazo_db::system_tx::Isolation::ReadCommitted)
        .await
        .map_err(|e| crate::rpc_space_settings_pg::tenant_error(&e))?;
    save_preference(
        &mut tx,
        &scope,
        update,
        DEFAULT_AUTO_REVIEW_PREFERENCE,
        parsed.scope,
        parsed.expected_target.as_ref(),
    )
    .await
    .map_err(map_error)?;
    tx.commit().await.map_err(|e| {
        tracing::error!("approval settings commit failed: {e}");
        storage_error()
    })?;
    preferences_changed(pg, scope.user_id);
    let tenant = Tenant {
        space_id: scope.space_id,
        user_id: scope.user_id,
    };
    let (mut tx, _membership) = tenant
        .read(&pg.pool)
        .await
        .map_err(|e| crate::rpc_space_settings_pg::tenant_error(&e))?;
    let (_target, preference) = find_preference(&mut tx, &scope, parsed.scope)
        .await
        .map_err(map_error)?;
    settings_output(pg, scope.user_id, parsed.scope, preference)
}
