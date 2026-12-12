//! TS source: ~/projects/rakazo/packages/auth/src/directory.ts
//! (SCIM 2.0 models: packages/db/prisma/schema.prisma — ScimConnectionBinding,
//! ScimIdentityTombstone, ScimSubject, ScimUser, ScimProjectionGrant,
//! ScimGroup, ScimGroupMember)
//!
//! Shapes only: serde mirrors of the Prisma rows (DateTime fields are epoch
//! milliseconds here, matching the auth crate's clock-injected style) plus the
//! pure identity decisions from `directory.ts`. The SCIM HTTP routes and the
//! transactional plugin writes belong to the api/db slice. Messaging-email
//! detection and display-name normalization live in TS `@rakazo/core`; they
//! arrive here as caller-computed inputs until the core port lands, so no
//! behavior is silently dropped — the hook still refuses messaging addresses.

use serde::{Deserialize, Serialize};

/// The single directory connection id (TS `id: "directory"`).
pub const SCIM_CONNECTION_ID: &str = "directory";

/// The operator bearer credential id.
pub const SCIM_CREDENTIAL_ID: &str = "operator";

/// Scopes of the operator credential: users read/write, never groups.
pub const SCIM_SCOPES: [&str; 2] = ["scim.users.read", "scim.users.write"];

/// First-sync rate limit (TS `window: 60, max: 1200`, database storage,
/// production only; enforcement lives with the HTTP layer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScimRateLimit {
    pub window_seconds: u64,
    pub max_requests: u32,
}

pub const SCIM_RATE_LIMIT: ScimRateLimit = ScimRateLimit {
    window_seconds: 60,
    max_requests: 1200,
};

/// Better Auth `additionalFields` entry shared with the main auth config.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdditionalField {
    #[serde(rename = "type")]
    pub field_type: &'static str,
    pub required: bool,
    pub input: bool,
}

pub const DEACTIVATED_AT_FIELD: AdditionalField = AdditionalField {
    field_type: "date",
    required: false,
    input: false,
};

/// The directory's word on an account, inside a SCIM request that may still
/// fail: on or off, and whether that changed it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryAccountChange {
    pub user_id: String,
    pub active: bool,
    pub changed: bool,
}

/// Placeholder profile handling on link (TS `profile: "preserve"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkProfile {
    Preserve,
}

/// Outcome of resolving a directory user against existing accounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveUserOutcome {
    Create,
    Link {
        user_id: String,
        profile: LinkProfile,
    },
    Conflict {
        message: &'static str,
    },
}

pub const CONFLICT_MULTIPLE_ACCOUNTS: &str = "More than one account has this email";
pub const CONFLICT_UNVERIFIED_ACCOUNT: &str = "An unverified account has this email";

/// Pure port of `resolveUser`: `matches` holds the `emailVerified` flag of
/// each candidate account found by exact then case-insensitive email lookup
/// (capped at 2 in TS). A messaging address always resolves to `Create`
/// (creation is refused later by the user-data hook). Only a proven mailbox
/// (verified) may be linked/taken over; its name and email stay unchanged.
pub fn resolve_user_action(
    user_id_if_single: Option<&str>,
    is_messaging_email: bool,
    match_email_verified: &[bool],
) -> ResolveUserOutcome {
    if is_messaging_email {
        return ResolveUserOutcome::Create;
    }
    match match_email_verified {
        [] => ResolveUserOutcome::Create,
        [verified] => {
            if !verified {
                return ResolveUserOutcome::Conflict {
                    message: CONFLICT_UNVERIFIED_ACCOUNT,
                };
            }
            match user_id_if_single {
                Some(user_id) => ResolveUserOutcome::Link {
                    user_id: user_id.to_string(),
                    profile: LinkProfile::Preserve,
                },
                None => ResolveUserOutcome::Create,
            }
        }
        _ => ResolveUserOutcome::Conflict {
            message: CONFLICT_MULTIPLE_ACCOUNTS,
        },
    }
}

/// What a reconcile should write and report. `new_deactivated_at_ms` is the
/// value to store (epoch ms, `None` = active).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconcilePlan {
    pub change: DirectoryAccountChange,
    pub new_deactivated_at_ms: Option<i64>,
}

/// Pure port of `reconcileUser`: turning a user on clears `deactivatedAt`,
/// turning off stamps it. The change callback fires when the state changed
/// or the user is (still) off, so a retried request can finish ending access.
/// Returns `None` when the account no longer exists (TS returns early).
pub fn reconcile_plan(
    user_id: &str,
    active: bool,
    account_exists: bool,
    deactivated_at_ms: Option<i64>,
    now_ms: i64,
) -> Option<ReconcilePlan> {
    if !account_exists {
        return None;
    }
    let changed = active == deactivated_at_ms.is_some();
    let new_deactivated_at_ms = if changed {
        if active { None } else { Some(now_ms) }
    } else {
        deactivated_at_ms
    };
    Some(ReconcilePlan {
        change: DirectoryAccountChange {
            user_id: user_id.to_string(),
            active,
            changed,
        },
        new_deactivated_at_ms,
    })
}

impl DirectoryAccountChange {
    /// Whether `onAccountChange` fires for this change (TS `changed || !active`).
    pub fn should_notify(&self) -> bool {
        self.changed || !self.active
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScimValidationError {
    /// TS `APIError("BAD_REQUEST", { message: "Email is not available" })`.
    #[error("Email is not available")]
    EmailNotAvailable,
}

impl ScimValidationError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmailNotAvailable => "BAD_REQUEST",
        }
    }
}

/// Port of the `userData` database hook guard: messaging addresses belong to
/// chat-app accounts and may not be created or renamed through SCIM.
/// `is_messaging_email` is computed by the caller (TS `isMessagingEmail`).
pub fn check_user_data(
    email: Option<&str>,
    is_messaging_email: bool,
) -> Result<(), ScimValidationError> {
    if email.is_some() && is_messaging_email {
        return Err(ScimValidationError::EmailNotAvailable);
    }
    Ok(())
}

/// Static connection shape (the bearer token itself stays with the caller
/// and is never serialized here).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimConnectionConfig {
    pub id: String,
    pub credential_type: String,
    pub credential_id: String,
    pub scopes: Vec<String>,
}

impl Default for ScimConnectionConfig {
    fn default() -> Self {
        Self {
            id: SCIM_CONNECTION_ID.to_string(),
            credential_type: "bearer".to_string(),
            credential_id: SCIM_CREDENTIAL_ID.to_string(),
            scopes: SCIM_SCOPES.iter().map(|s| s.to_string()).collect(),
        }
    }
}

fn default_active_status() -> String {
    "active".to_string()
}

/// Prisma `ScimConnectionBinding` (`scim_connection_bindings`).
/// DateTime fields are epoch milliseconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimConnectionBinding {
    pub id: String,
    pub connection_id: String,
    pub connection_key: String,
    pub provisioning_domain_id: String,
    pub created_at: i64,
    pub decommissioned_at: Option<i64>,
    #[serde(default = "default_active_status")]
    pub decommission_status: String,
    pub decommission_cursor_user_id: Option<String>,
    #[serde(default)]
    pub decommission_reconciled_user_count: i64,
    #[serde(default)]
    pub decommission_batch_count: i64,
    #[serde(default)]
    pub decommission_revision: i64,
    pub decommission_completed_at: Option<i64>,
    pub decommission_lease_id: Option<String>,
    pub decommission_lease_expires_at: Option<i64>,
}

impl ScimConnectionBinding {
    pub fn is_decommissioned(&self) -> bool {
        self.decommissioned_at.is_some()
    }
}

/// Prisma `ScimIdentityTombstone` (`scim_identity_tombstones`): a deprovisioned
/// external identity remembered so a later create with the same external id
/// finds the (deactivated) account again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimIdentityTombstone {
    pub id: String,
    pub connection_id: String,
    pub provisioning_domain_id: String,
    pub external_id: String,
    pub external_id_key: String,
    pub user_id: String,
    pub profile: String,
    pub deleted_at: i64,
}

/// Prisma `ScimSubject` (`scim_subjects`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimSubject {
    pub id: String,
    pub user_id: String,
    pub profile_source_id: Option<String>,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Prisma `ScimUser` (`scim_users`). DateTime fields are epoch milliseconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimUser {
    pub id: String,
    pub connection_id: String,
    pub provisioning_domain_id: String,
    pub user_id: String,
    pub connection_user_key: String,
    pub user_name: String,
    pub user_name_key: String,
    pub primary_email: String,
    pub work_email_value_index: String,
    pub email_value_index: String,
    pub display_name: String,
    pub formatted_name: String,
    pub given_name: Option<String>,
    pub family_name: Option<String>,
    pub serialized_emails: String,
    pub serialized_attributes: Option<String>,
    pub external_id: Option<String>,
    pub external_id_key: Option<String>,
    pub active: bool,
    pub order_key: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Prisma `ScimProjectionGrant` (`scim_projection_grants`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimProjectionGrant {
    pub id: String,
    pub connection_id: String,
    pub provisioning_domain_id: String,
    pub scim_user_id: String,
    pub user_id: String,
    pub source_kind: String,
    pub source_id: String,
    pub source_value: Option<String>,
    pub role: String,
    pub grant_key: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Prisma `ScimGroup` (`scim_groups`). Note: the operator credential has no
/// group scopes; groups exist in the schema for plugin completeness.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimGroup {
    pub id: String,
    pub connection_id: String,
    pub provisioning_domain_id: String,
    #[serde(default)]
    pub revision: i64,
    pub display_name: String,
    pub display_name_key: String,
    pub external_id: Option<String>,
    pub external_id_key: Option<String>,
    pub order_key: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Prisma `ScimGroupMember` (`scim_group_members`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimGroupMember {
    pub id: String,
    pub connection_id: String,
    pub group_id: String,
    pub scim_user_id: String,
    pub membership_key: String,
    pub created_at: i64,
}

/// Parse a SCIM `active` value: JSON boolean or the string forms
/// providers send (`"True"`/`"False"`, any case; the plugin's
/// active-normalization accepts both, rakazo test patches with
/// `value: "True"`).
pub fn parse_scim_active(value: Option<&serde_json::Value>) -> Option<bool> {
    match value {
        Some(serde_json::Value::Bool(active)) => Some(*active),
        Some(serde_json::Value::String(text)) => match text.trim().to_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Extract the `eq` value from the list filters providers use
/// (`userName eq "x"`, `externalId eq "x"`); returns the attribute
/// (lowercased) and value. Anything else is `None` (the caller then
/// lists unfiltered or rejects as `invalidFilter`).
pub fn parse_eq_filter(filter: &str) -> Option<(String, String)> {
    let (attribute, rest) = filter.trim().split_once(char::is_whitespace)?;
    let rest = rest.trim();
    let (operator, value) = rest.split_once(char::is_whitespace)?;
    if !operator.eq_ignore_ascii_case("eq") {
        return None;
    }
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(value);
    Some((attribute.trim().to_lowercase(), value.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding() -> ScimConnectionBinding {
        ScimConnectionBinding {
            id: "b1".into(),
            connection_id: SCIM_CONNECTION_ID.into(),
            connection_key: "ck".into(),
            provisioning_domain_id: "dom1".into(),
            created_at: 1_000,
            decommissioned_at: None,
            decommission_status: "active".into(),
            decommission_cursor_user_id: None,
            decommission_reconciled_user_count: 0,
            decommission_batch_count: 0,
            decommission_revision: 0,
            decommission_completed_at: None,
            decommission_lease_id: None,
            decommission_lease_expires_at: None,
        }
    }

    #[test]
    fn binding_serde_uses_prisma_camel_case_and_defaults() {
        let json = serde_json::to_string(&binding()).unwrap();
        for field in [
            "\"connectionId\"",
            "\"connectionKey\"",
            "\"provisioningDomainId\"",
            "\"createdAt\"",
            "\"decommissionStatus\"",
            "\"decommissionCursorUserId\"",
            "\"decommissionReconciledUserCount\"",
            "\"decommissionLeaseExpiresAt\"",
        ] {
            assert!(json.contains(field), "missing {field} in {json}");
        }
        // Prisma defaults: status "active", counters 0 when fields are absent.
        let sparse = r#"{"id":"b1","connectionId":"directory","connectionKey":"ck",
            "provisioningDomainId":"dom1","createdAt":1,"decommissionedAt":null,
            "decommissionCursorUserId":null,"decommissionCompletedAt":null,
            "decommissionLeaseId":null,"decommissionLeaseExpiresAt":null}"#;
        let parsed: ScimConnectionBinding = serde_json::from_str(sparse).unwrap();
        assert_eq!(parsed.decommission_status, "active");
        assert_eq!(parsed.decommission_reconciled_user_count, 0);
        assert_eq!(parsed.decommission_batch_count, 0);
        assert_eq!(parsed.decommission_revision, 0);
        assert!(!parsed.is_decommissioned());
        let roundtrip: ScimConnectionBinding = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, binding());
    }

    #[test]
    fn tombstone_serde_roundtrip() {
        let t = ScimIdentityTombstone {
            id: "t1".into(),
            connection_id: "directory".into(),
            provisioning_domain_id: "dom1".into(),
            external_id: "ext-9".into(),
            external_id_key: "ext-9-key".into(),
            user_id: "u1".into(),
            profile: "preserve".into(),
            deleted_at: 42,
        };
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains("\"externalIdKey\""));
        assert!(json.contains("\"provisioningDomainId\""));
        assert!(json.contains("\"deletedAt\":42"));
        let back: ScimIdentityTombstone = serde_json::from_str(&json).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn scim_user_and_group_shapes_roundtrip() {
        let user = ScimUser {
            id: "su1".into(),
            connection_id: "directory".into(),
            provisioning_domain_id: "d1".into(),
            user_id: "u1".into(),
            connection_user_key: "k".into(),
            user_name: "ann@example.test".into(),
            user_name_key: "ann@example.test".into(),
            primary_email: "ann@example.test".into(),
            work_email_value_index: "w".into(),
            email_value_index: "e".into(),
            display_name: "Ann".into(),
            formatted_name: "Ann A".into(),
            given_name: Some("Ann".into()),
            family_name: None,
            serialized_emails: "[]".into(),
            serialized_attributes: None,
            external_id: Some("ext1".into()),
            external_id_key: Some("ext1k".into()),
            active: true,
            order_key: "o1".into(),
            created_at: 1,
            updated_at: 2,
        };
        let json = serde_json::to_string(&user).unwrap();
        assert!(json.contains("\"workEmailValueIndex\""));
        assert!(json.contains("\"connectionUserKey\""));
        assert!(json.contains("\"primaryEmail\""));
        let back: ScimUser = serde_json::from_str(&json).unwrap();
        assert_eq!(back, user);

        let group = ScimGroup {
            id: "g1".into(),
            connection_id: "directory".into(),
            provisioning_domain_id: "d1".into(),
            revision: 3,
            display_name: "Eng".into(),
            display_name_key: "eng".into(),
            external_id: None,
            external_id_key: None,
            order_key: "go".into(),
            created_at: 1,
            updated_at: 2,
        };
        let json = serde_json::to_string(&group).unwrap();
        assert!(json.contains("\"displayNameKey\""));
        let back: ScimGroup = serde_json::from_str(&json).unwrap();
        assert_eq!(back, group);
    }

    #[test]
    fn resolve_creates_for_unknown_and_messaging() {
        assert_eq!(
            resolve_user_action(None, false, &[]),
            ResolveUserOutcome::Create
        );
        assert_eq!(
            resolve_user_action(Some("u1"), true, &[true]),
            ResolveUserOutcome::Create
        );
    }

    #[test]
    fn resolve_links_only_verified_single_match_preserving_profile() {
        assert_eq!(
            resolve_user_action(Some("u1"), false, &[true]),
            ResolveUserOutcome::Link {
                user_id: "u1".into(),
                profile: LinkProfile::Preserve
            }
        );
    }

    #[test]
    fn resolve_conflicts_on_unverified_or_multiple_matches() {
        assert_eq!(
            resolve_user_action(Some("u1"), false, &[false]),
            ResolveUserOutcome::Conflict {
                message: CONFLICT_UNVERIFIED_ACCOUNT
            }
        );
        assert_eq!(
            resolve_user_action(None, false, &[true, true]),
            ResolveUserOutcome::Conflict {
                message: CONFLICT_MULTIPLE_ACCOUNTS
            }
        );
    }

    #[test]
    fn reconcile_activate_deactivate_and_retry_semantics() {
        // Off -> on: changed, stored value cleared, notify.
        let plan = reconcile_plan("u1", true, true, Some(100), 200).unwrap();
        assert!(plan.change.changed);
        assert!(plan.change.should_notify());
        assert_eq!(plan.new_deactivated_at_ms, None);
        // On -> off: changed, stamped now, notify.
        let plan = reconcile_plan("u1", false, true, None, 300).unwrap();
        assert!(plan.change.changed);
        assert!(plan.change.should_notify());
        assert_eq!(plan.new_deactivated_at_ms, Some(300));
        // Already on, activated again: unchanged, no notify, value kept.
        let plan = reconcile_plan("u1", true, true, None, 400).unwrap();
        assert!(!plan.change.changed);
        assert!(!plan.change.should_notify());
        assert_eq!(plan.new_deactivated_at_ms, None);
        // Already off, deactivated again (retry): unchanged but still notifies.
        let plan = reconcile_plan("u1", false, true, Some(100), 500).unwrap();
        assert!(!plan.change.changed);
        assert!(plan.change.should_notify());
        assert_eq!(plan.new_deactivated_at_ms, Some(100));
        // Missing account: no plan at all.
        assert!(reconcile_plan("u1", true, false, None, 0).is_none());
    }

    #[test]
    fn user_data_hook_refuses_messaging_email() {
        assert_eq!(
            check_user_data(Some("a@relay.test"), true),
            Err(ScimValidationError::EmailNotAvailable)
        );
        assert_eq!(ScimValidationError::EmailNotAvailable.code(), "BAD_REQUEST");
        assert_eq!(
            ScimValidationError::EmailNotAvailable.to_string(),
            "Email is not available"
        );
        assert!(check_user_data(Some("a@example.test"), false).is_ok());
        assert!(check_user_data(None, true).is_ok());
    }

    #[test]
    fn directory_config_and_constants_match_ts() {
        let cfg = ScimConnectionConfig::default();
        assert_eq!(cfg.id, "directory");
        assert_eq!(cfg.credential_type, "bearer");
        assert_eq!(cfg.credential_id, "operator");
        assert_eq!(cfg.scopes, ["scim.users.read", "scim.users.write"]);
        assert!(!cfg.scopes.iter().any(|s| s.contains("group")));
        assert_eq!(SCIM_RATE_LIMIT.window_seconds, 60);
        assert_eq!(SCIM_RATE_LIMIT.max_requests, 1200);
        assert_eq!(DEACTIVATED_AT_FIELD.field_type, "date");
        let deactivated_at = DEACTIVATED_AT_FIELD;
        assert!(!deactivated_at.required);
        assert!(!deactivated_at.input);
    }
}
