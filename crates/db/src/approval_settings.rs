//! Approval rules and auto-review preferences (ACC-5): the two
//! copies (account and the member's space copy), the write locks,
//! and the one-rule-per-match save. Writers run in the caller's
//! transaction on a `&mut PgConnection`, so the tool runtime and
//! ACC-23 can call them inside their own transaction.
//! TS source: packages/db/src/bots/approval-settings.ts.
//!
//! Lock order, always: member row (`lock_space_settings`), then
//! `approval-account:<user>` (mode, account copy), then
//! `approval-rule:...` (one match in one copy). Never another
//! order — the TS server on the same database takes them too.

use sqlx::PgConnection;

use rakazo_contracts::{
    approval_rule_value::{approval_rule_target_key, parse_connection_tool_rule_value},
    integrations::{
        ActionApprovalEffect, ActionApprovalMatchKind, ActionApprovalRule,
        EffectiveApprovalTarget as ExpectedTarget,
    },
    spaces::{SettingsScope, SpaceSetting},
};

use crate::{
    error::{DbError, Result as DbResult},
    pg_timestamp::utc_timestamp,
    settings_scope::{lock_space_settings, settings_target},
};

/// TS `ANY_SITE_RULE_VALUE` (contracts approvals.ts).
pub const ANY_SITE_RULE_VALUE: &str = "*";

/// The member whose settings these are, in one space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberScope<'a> {
    pub user_id: &'a str,
    pub space_id: &'a str,
}

/// One rule to save (already trimmed by the caller).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRuleInput {
    pub effect: ActionApprovalEffect,
    pub match_kind: ActionApprovalMatchKind,
    pub match_value: String,
}

/// The stored auto-review flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoReviewPreference {
    pub enabled: bool,
    pub skip_approvals: bool,
}

/// TS `defaultAutoReviewPreference` (routes/account.ts). The table
/// defaults (both false) are not the product defaults.
pub const DEFAULT_AUTO_REVIEW_PREFERENCE: AutoReviewPreference = AutoReviewPreference {
    enabled: true,
    skip_approvals: false,
};

/// The fields one `autoReview/set` changes; absent fields keep
/// their stored (or default) values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AutoReviewUpdate {
    pub enabled: Option<bool>,
    pub skip_approvals: Option<bool>,
}

#[derive(Debug, thiserror::Error)]
pub enum ApprovalSettingsError {
    /// The expected target no longer applies (W5): 409 with code
    /// `APPROVAL_RULES_CHANGED`.
    #[error("approval rules changed")]
    Changed,
    /// `always_allow` for a tool that requires approval each time
    /// (W3): 400.
    #[error("this tool requires approval each time")]
    AsksEveryTime,
    /// Standing-allow every site over a rule that asks or blocks
    /// every site (W9): 409.
    #[error("approval settings ask about every site")]
    AsksAboutEverySite,
    /// The member row is gone (lost membership): handlers answer 401.
    #[error("space membership not found")]
    NotMember,
    #[error("approval settings storage failed: {0}")]
    Storage(DbError),
}

impl From<DbError> for ApprovalSettingsError {
    fn from(error: DbError) -> Self {
        ApprovalSettingsError::Storage(error)
    }
}

impl From<sqlx::Error> for ApprovalSettingsError {
    fn from(error: sqlx::Error) -> Self {
        ApprovalSettingsError::Storage(error.into())
    }
}

pub type Result<T> = std::result::Result<T, ApprovalSettingsError>;

fn effect_text(effect: ActionApprovalEffect) -> &'static str {
    match effect {
        ActionApprovalEffect::AlwaysAllow => "always_allow",
        ActionApprovalEffect::RequireApproval => "require_approval",
        ActionApprovalEffect::Deny => "deny",
    }
}

fn effect_of(text: &str) -> DbResult<ActionApprovalEffect> {
    match text {
        "always_allow" => Ok(ActionApprovalEffect::AlwaysAllow),
        "require_approval" => Ok(ActionApprovalEffect::RequireApproval),
        "deny" => Ok(ActionApprovalEffect::Deny),
        other => Err(DbError::Message(format!("unknown approval effect {other}"))),
    }
}

fn kind_text(kind: ActionApprovalMatchKind) -> &'static str {
    match kind {
        ActionApprovalMatchKind::Tool => "tool",
        ActionApprovalMatchKind::Connector => "connector",
        ActionApprovalMatchKind::Category => "category",
        ActionApprovalMatchKind::Site => "site",
        ActionApprovalMatchKind::ConnectionTool => "connection_tool",
    }
}

fn kind_of(text: &str) -> DbResult<ActionApprovalMatchKind> {
    match text {
        "tool" => Ok(ActionApprovalMatchKind::Tool),
        "connector" => Ok(ActionApprovalMatchKind::Connector),
        "category" => Ok(ActionApprovalMatchKind::Category),
        "site" => Ok(ActionApprovalMatchKind::Site),
        "connection_tool" => Ok(ActionApprovalMatchKind::ConnectionTool),
        other => Err(DbError::Message(format!(
            "unknown approval match kind {other}"
        ))),
    }
}

/// The stored form of a match value (W4): NUL becomes U+FFFD, like
/// TS `storedText` (`sanitizeUtf16ForJson`); a Rust `String` cannot
/// hold lone surrogates, so nothing else needs repair.
fn stored_text(value: &str) -> String {
    value.replace('\0', "\u{FFFD}")
}

const RULE_COLUMNS: &str = r#"id, effect, "matchKind", "matchValue", "createdAt""#;

fn rule_from_row(row: &sqlx::postgres::PgRow) -> DbResult<ActionApprovalRule> {
    Ok(ActionApprovalRule {
        id: rakazo_contracts::ids::Id::new(crate::pg_row::column::<String>(row, "id")?)
            .map_err(|_| DbError::Message("approval rule row has an invalid id".into()))?,
        effect: effect_of(&crate::pg_row::column::<String>(row, "effect")?)?,
        match_kind: kind_of(&crate::pg_row::column::<String>(row, "matchKind")?)?,
        match_value: crate::pg_row::column(row, "matchValue")?,
        created_at: utc_timestamp(row, "createdAt")?
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
    })
}

async fn list_in(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    target: SettingsScope,
) -> Result<Vec<ActionApprovalRule>> {
    let rows = match target {
        SettingsScope::Account => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"SELECT {RULE_COLUMNS} FROM user_action_approval_rules
                       WHERE "userId" = $1 ORDER BY "createdAt" ASC, id ASC"#
            )))
            .bind(scope.user_id)
            .fetch_all(&mut *tx)
            .await?
        }
        SettingsScope::Space => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"SELECT {RULE_COLUMNS} FROM action_approval_rules
                       WHERE "spaceId" = $1 AND "createdByUserId" = $2
                       ORDER BY "createdAt" ASC, id ASC"#
            )))
            .bind(scope.space_id)
            .bind(scope.user_id)
            .fetch_all(&mut *tx)
            .await?
        }
    };
    rows.iter()
        .map(rule_from_row)
        .collect::<DbResult<_>>()
        .map_err(Into::into)
}

/// The rules of one copy and the copy they came from (L1).
pub async fn list_rules(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    requested: Option<SettingsScope>,
) -> Result<(SettingsScope, Vec<ActionApprovalRule>)> {
    let target = settings_target(
        tx,
        scope.space_id,
        scope.user_id,
        SpaceSetting::Confirmations,
        requested,
    )
    .await?;
    Ok((target, list_in(tx, scope, target).await?))
}

async fn find_in(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    target: SettingsScope,
) -> Result<Option<AutoReviewPreference>> {
    let row = match target {
        SettingsScope::Account => {
            sqlx::query(r#"SELECT enabled, "skipApprovals" FROM user_action_auto_review_preferences WHERE "userId" = $1"#)
                .bind(scope.user_id)
                .fetch_optional(&mut *tx)
                .await?
        }
        SettingsScope::Space => {
            sqlx::query(r#"SELECT enabled, "skipApprovals" FROM action_auto_review_preferences WHERE "spaceId" = $1 AND "userId" = $2"#)
                .bind(scope.space_id)
                .bind(scope.user_id)
                .fetch_optional(&mut *tx)
                .await?
        }
    };
    use sqlx::Row;
    Ok(row.map(|row| AutoReviewPreference {
        enabled: row.get("enabled"),
        skip_approvals: row.get("skipApprovals"),
    }))
}

/// The mode row of one copy and the copy it came from (G1).
pub async fn find_preference(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    requested: Option<SettingsScope>,
) -> Result<(SettingsScope, Option<AutoReviewPreference>)> {
    let target = settings_target(
        tx,
        scope.space_id,
        scope.user_id,
        SpaceSetting::Confirmations,
        requested,
    )
    .await?;
    Ok((target, find_in(tx, scope, target).await?))
}

/// Rules and mode from the copy that applies, in the caller's
/// snapshot (E1). The caller opens the repeatable-read read-only
/// transaction.
pub async fn read_effective(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
) -> Result<(
    SettingsScope,
    Vec<ActionApprovalRule>,
    Option<AutoReviewPreference>,
)> {
    let target = settings_target(
        tx,
        scope.space_id,
        scope.user_id,
        SpaceSetting::Confirmations,
        None,
    )
    .await?;
    let rules = list_in(tx, scope, target).await?;
    let preference = find_in(tx, scope, target).await?;
    Ok((target, rules, preference))
}

/// Serialize writes to one match in one copy (W6). Take after
/// `lock_space_settings`, as every rule write does. The lock text
/// matches TS exactly, so the TS server waits on the same lock.
pub async fn lock_rule(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    target: SettingsScope,
    match_kind: ActionApprovalMatchKind,
    repaired_value: &str,
) -> Result<()> {
    let owner = match target {
        SettingsScope::Account => format!("account:{}", scope.user_id),
        SettingsScope::Space => format!("{}:{}", scope.space_id, scope.user_id),
    };
    let key = approval_rule_target_key(match_kind, repaired_value);
    let text = format!("approval-rule:{owner}:{}:{key}", kind_text(match_kind));
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&text)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Serialize writes and mode checks of the account-wide approval
/// settings (G2). Take after the member lock and before `lock_rule`.
pub async fn lock_account_approvals(tx: &mut PgConnection, user_id: &str) -> Result<()> {
    let text = format!("approval-account:{user_id}");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&text)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Which copy a write lands in (W5): a `scope` that disagrees with
/// `expectedTarget` conflicts before any lock; then the member row
/// is locked; then, with an expectation, the copy that applies now
/// must be that scope in that space.
async fn approval_write_target(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    requested: Option<SettingsScope>,
    expected: Option<&ExpectedTarget>,
) -> Result<SettingsScope> {
    if let Some(expected) = expected
        && requested.is_some_and(|requested| requested != expected.scope)
    {
        return Err(ApprovalSettingsError::Changed);
    }
    if !lock_space_settings(tx, scope.space_id, scope.user_id).await? {
        return Err(ApprovalSettingsError::NotMember);
    }
    let effective = settings_target(
        tx,
        scope.space_id,
        scope.user_id,
        SpaceSetting::Confirmations,
        if expected.is_some() { None } else { requested },
    )
    .await?;
    if let Some(expected) = expected
        && (expected.space_id.as_str() != scope.space_id || expected.scope != effective)
    {
        return Err(ApprovalSettingsError::Changed);
    }
    Ok(effective)
}

/// Save one rule (W3-W7): drops every other row of the same target
/// (other effect or other spelling), then keeps or creates the row
/// with exactly this effect and spelling. Runs in the caller's
/// transaction inside the locks above.
#[allow(clippy::too_many_arguments)]
pub async fn save_rule(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    input: &ApprovalRuleInput,
    requested: Option<SettingsScope>,
    expected: Option<&ExpectedTarget>,
    keep_stricter: bool,
) -> Result<ActionApprovalRule> {
    let value = stored_text(&input.match_value);
    if input.effect == ActionApprovalEffect::AlwaysAllow
        && input.match_kind == ActionApprovalMatchKind::Tool
        && !rakazo_core::approvals::tool_allows_standing_approval(&value)
    {
        return Err(ApprovalSettingsError::AsksEveryTime);
    }
    let target = approval_write_target(tx, scope, requested, expected).await?;
    lock_rule(tx, scope, target, input.match_kind, &value).await?;
    let key = approval_rule_target_key(input.match_kind, &value);
    // One rule per match, whatever its effect or spelling. Compared
    // in Rust after reading the rows, not with ILIKE ("_" wildcard).
    let rows: Vec<(String, String, String)> = match target {
        SettingsScope::Account => {
            sqlx::query_as(
                r#"SELECT id, effect, "matchValue" FROM user_action_approval_rules
                   WHERE "userId" = $1 AND "matchKind" = $2"#,
            )
            .bind(scope.user_id)
            .bind(kind_text(input.match_kind))
            .fetch_all(&mut *tx)
            .await?
        }
        SettingsScope::Space => {
            sqlx::query_as(
                r#"SELECT id, effect, "matchValue" FROM action_approval_rules
                   WHERE "spaceId" = $1 AND "createdByUserId" = $2 AND "matchKind" = $3"#,
            )
            .bind(scope.space_id)
            .bind(scope.user_id)
            .bind(kind_text(input.match_kind))
            .fetch_all(&mut *tx)
            .await?
        }
    };
    let mut replaced: Vec<String> = Vec::new();
    for (id, effect, stored) in &rows {
        if approval_rule_target_key(input.match_kind, stored) != key {
            continue;
        }
        if keep_stricter && effect_of(effect)? != ActionApprovalEffect::AlwaysAllow {
            return Err(ApprovalSettingsError::AsksAboutEverySite);
        }
        if effect_of(effect)? != input.effect || stored != &value {
            replaced.push(id.clone());
        }
    }
    if !replaced.is_empty() {
        match target {
            SettingsScope::Account => {
                sqlx::query("DELETE FROM user_action_approval_rules WHERE id = ANY($1)")
                    .bind(&replaced)
                    .execute(&mut *tx)
                    .await?;
            }
            SettingsScope::Space => {
                sqlx::query("DELETE FROM action_approval_rules WHERE id = ANY($1)")
                    .bind(&replaced)
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }
    match target {
        SettingsScope::Account => {
            sqlx::query(
                r#"INSERT INTO user_action_approval_rules
                     (id, "userId", effect, "matchKind", "matchValue", "createdAt")
                   VALUES ('rule_' || gen_random_uuid(), $1, $2, $3, $4, now())
                   ON CONFLICT ("userId", effect, "matchKind", "matchValue") DO NOTHING"#,
            )
            .bind(scope.user_id)
            .bind(effect_text(input.effect))
            .bind(kind_text(input.match_kind))
            .bind(&value)
            .execute(&mut *tx)
            .await?;
            let row = sqlx::query(sqlx::AssertSqlSafe(
                format!(
                    r#"SELECT {RULE_COLUMNS} FROM user_action_approval_rules
                       WHERE "userId" = $1 AND effect = $2 AND "matchKind" = $3 AND "matchValue" = $4"#
                )),
            )
            .bind(scope.user_id)
            .bind(effect_text(input.effect))
            .bind(kind_text(input.match_kind))
            .bind(&value)
            .fetch_one(&mut *tx)
            .await?;
            rule_from_row(&row).map_err(Into::into)
        }
        SettingsScope::Space => {
            sqlx::query(
                r#"INSERT INTO action_approval_rules
                     (id, "spaceId", "createdByUserId", effect, "matchKind", "matchValue", "createdAt")
                   VALUES ('rule_' || gen_random_uuid(), $1, $2, $3, $4, $5, now())
                   ON CONFLICT ("spaceId", "createdByUserId", effect, "matchKind", "matchValue") DO NOTHING"#,
            )
            .bind(scope.space_id)
            .bind(scope.user_id)
            .bind(effect_text(input.effect))
            .bind(kind_text(input.match_kind))
            .bind(&value)
            .execute(&mut *tx)
            .await?;
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"SELECT {RULE_COLUMNS} FROM action_approval_rules
                       WHERE "spaceId" = $1 AND "createdByUserId" = $2 AND effect = $3
                         AND "matchKind" = $4 AND "matchValue" = $5"#
            )))
            .bind(scope.space_id)
            .bind(scope.user_id)
            .bind(effect_text(input.effect))
            .bind(kind_text(input.match_kind))
            .bind(&value)
            .fetch_one(&mut *tx)
            .await?;
            rule_from_row(&row).map_err(Into::into)
        }
    }
}

/// Save the Always allow an approval card grants (W9): every-site
/// standing allows leave a rule that asks or blocks every site.
pub async fn save_standing(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    match_kind: ActionApprovalMatchKind,
    match_value: &str,
) -> Result<ActionApprovalRule> {
    let any_site =
        match_kind == ActionApprovalMatchKind::Site && match_value == ANY_SITE_RULE_VALUE;
    save_rule(
        tx,
        scope,
        &ApprovalRuleInput {
            effect: ActionApprovalEffect::AlwaysAllow,
            match_kind,
            match_value: match_value.to_owned(),
        },
        None,
        None,
        any_site,
    )
    .await
}

/// Delete one rule of the chosen copy (W8). With an expected target
/// and nothing deleted: `Changed`.
#[allow(clippy::too_many_arguments)]
pub async fn remove_rule(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    id: &str,
    requested: Option<SettingsScope>,
    expected: Option<&ExpectedTarget>,
) -> Result<()> {
    let target = approval_write_target(tx, scope, requested, expected).await?;
    let deleted = match target {
        SettingsScope::Account => {
            sqlx::query(r#"DELETE FROM user_action_approval_rules WHERE id = $1 AND "userId" = $2"#)
                .bind(id)
                .bind(scope.user_id)
                .execute(&mut *tx)
                .await?
        }
        SettingsScope::Space => {
            sqlx::query(
                r#"DELETE FROM action_approval_rules
                   WHERE id = $1 AND "spaceId" = $2 AND "createdByUserId" = $3"#,
            )
            .bind(id)
            .bind(scope.space_id)
            .bind(scope.user_id)
            .execute(&mut *tx)
            .await?
        }
    };
    if expected.is_some() && deleted.rows_affected() == 0 {
        return Err(ApprovalSettingsError::Changed);
    }
    Ok(())
}

/// Update the given mode fields (G2); a first save fills the rest
/// from `defaults`. The account copy also takes the account lock.
#[allow(clippy::too_many_arguments)]
pub async fn save_preference(
    tx: &mut PgConnection,
    scope: &MemberScope<'_>,
    update: AutoReviewUpdate,
    defaults: AutoReviewPreference,
    requested: Option<SettingsScope>,
    expected: Option<&ExpectedTarget>,
) -> Result<()> {
    let target = approval_write_target(tx, scope, requested, expected).await?;
    let create_enabled = update.enabled.unwrap_or(defaults.enabled);
    let create_skip = update.skip_approvals.unwrap_or(defaults.skip_approvals);
    match target {
        SettingsScope::Account => {
            lock_account_approvals(tx, scope.user_id).await?;
            sqlx::query(
                r#"INSERT INTO user_action_auto_review_preferences
                     ("userId", enabled, "skipApprovals", "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, now(), now())
                   ON CONFLICT ("userId") DO UPDATE SET
                     enabled = COALESCE($4, user_action_auto_review_preferences.enabled),
                     "skipApprovals" = COALESCE($5, user_action_auto_review_preferences."skipApprovals"),
                     "updatedAt" = now()"#,
            )
            .bind(scope.user_id)
            .bind(create_enabled)
            .bind(create_skip)
            .bind(update.enabled)
            .bind(update.skip_approvals)
            .execute(&mut *tx)
            .await?;
        }
        SettingsScope::Space => {
            sqlx::query(
                r#"INSERT INTO action_auto_review_preferences
                     (id, "spaceId", "userId", enabled, "skipApprovals", "createdAt", "updatedAt")
                   VALUES ('pref_' || gen_random_uuid(), $1, $2, $3, $4, now(), now())
                   ON CONFLICT ("spaceId", "userId") DO UPDATE SET
                     enabled = COALESCE($5, action_auto_review_preferences.enabled),
                     "skipApprovals" = COALESCE($6, action_auto_review_preferences."skipApprovals"),
                     "updatedAt" = now()"#,
            )
            .bind(scope.space_id)
            .bind(scope.user_id)
            .bind(create_enabled)
            .bind(create_skip)
            .bind(update.enabled)
            .bind(update.skip_approvals)
            .execute(&mut *tx)
            .await?;
        }
    }
    Ok(())
}

/// The connection-tool parse, kept beside the rules that store it
/// (W2); `None` means the value does not parse.
pub fn connection_tool_parses(value: &str) -> bool {
    parse_connection_tool_rule_value(value).is_some()
}
