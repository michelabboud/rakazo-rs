//! Approval-rule values (ACC-5): the connection-tool value parse,
//! the per-target key, and the mode mapping. Moved out of
//! `rpc_routines2` so `rakazo-db` can share them with the API.
//! TS sources: packages/contracts/src/integrations/approvals.ts
//! (`parseConnectionToolRuleValue`), packages/core/src/runs/approval/
//! approval-rule-settings.ts (`approvalRuleTargetKey`),
//! apps/api/src/routes/account.ts (`approvalModeFromPreference`,
//! `approvalPreferenceFromMode`).

use serde::Deserialize;

use crate::{
    ids::Id,
    integrations::{ActionApprovalMatchKind, ApprovalMode, ScopedBatchAction},
};

/// TS `CONNECTION_TOOL_PREFIX` (approvals.ts).
const CONNECTION_TOOL_PREFIX: &str = "connection-tool:";

/// TS `parseConnectionToolRuleValue`: `connection-tool:` + JSON
/// `ScopedBatchAction` (id <= 128, path 1..=512 without control chars,
/// name 1..=160, optional nonnegative revision).
pub fn parse_connection_tool_rule_value(value: &str) -> Option<ScopedBatchAction> {
    let json = value.strip_prefix(CONNECTION_TOOL_PREFIX)?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Raw {
        connection_id: String,
        #[serde(default)]
        connection_revision: Option<i64>,
        path: String,
        connection_name: String,
    }
    let raw: Raw = serde_json::from_str(json).ok()?;
    if raw.connection_id.is_empty()
        || raw.connection_id.chars().count() > 128
        || raw.connection_id.contains('\0')
        || raw.path.is_empty()
        || raw.path.chars().count() > 512
        || raw.path.chars().any(|c| c.is_control())
        || raw.connection_name.is_empty()
        || raw.connection_name.chars().count() > 160
        || raw.connection_revision.is_some_and(|revision| revision < 0)
    {
        return None;
    }
    Some(ScopedBatchAction {
        connection_id: Id::new(raw.connection_id).ok()?,
        connection_revision: raw.connection_revision,
        path: raw.path,
        connection_name: raw.connection_name,
    })
}

/// TS `approvalRuleTargetKey`: connection paths keep case and ignore
/// the display name; other kinds lower-case the value.
pub fn approval_rule_target_key(match_kind: ActionApprovalMatchKind, match_value: &str) -> String {
    if match_kind == ActionApprovalMatchKind::ConnectionTool
        && let Some(target) = parse_connection_tool_rule_value(match_value)
    {
        return serde_json::to_string(&[target.connection_id.as_str(), target.path.as_str()])
            .expect("target key serializes");
    }
    match_value.to_lowercase()
}

/// TS `approvalModeFromPreference`: skip wins, then enabled is auto.
pub fn approval_mode_from_preference(enabled: bool, skip_approvals: bool) -> ApprovalMode {
    if skip_approvals {
        ApprovalMode::Never
    } else if enabled {
        ApprovalMode::Auto
    } else {
        ApprovalMode::Ask
    }
}

/// TS `approvalPreferenceFromMode`.
pub fn approval_preference_from_mode(mode: ApprovalMode) -> (bool, bool) {
    (mode == ApprovalMode::Auto, mode == ApprovalMode::Never)
}
