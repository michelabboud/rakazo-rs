//! Rows of saved model connections (D1-D5): credentials and their
//! secret rows, model preferences, and role choices. All statements
//! run on the caller's connection or transaction, with the member's id
//! in every statement.

use chrono::NaiveDateTime;
use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::models::stored_pi_provider_ids;
use sqlx::{AssertSqlSafe, PgConnection, Row};

use crate::error::Result;
use crate::settings_scope::settings_target;
use rakazo_contracts::spaces::{SettingsScope, SpaceSetting};

use super::choose::OrderedCredential;

/// One `user_model_credentials` row.
#[derive(Clone, Debug, PartialEq)]
pub struct CredentialRow {
    pub id: String,
    pub user_id: String,
    pub provider: String,
    pub label: String,
    pub secret_id: String,
    pub supports_images: bool,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

fn to_ms(value: NaiveDateTime) -> i64 {
    value.and_utc().timestamp_millis()
}

impl OrderedCredential for CredentialRow {
    fn credential_id(&self) -> &str {
        &self.id
    }
    fn credential_provider(&self) -> &str {
        &self.provider
    }
    fn credential_updated_ms(&self) -> i64 {
        to_ms(self.updated_at)
    }
    fn credential_created_ms(&self) -> i64 {
        to_ms(self.created_at)
    }
}

fn credential_from_row(row: &sqlx::postgres::PgRow) -> CredentialRow {
    CredentialRow {
        id: row.get("id"),
        user_id: row.get("userId"),
        provider: row.get("provider"),
        label: row.get("label"),
        secret_id: row.get("secretId"),
        supports_images: row.get("supportsImages"),
        created_at: row.get("createdAt"),
        updated_at: row.get("updatedAt"),
    }
}

const CREDENTIAL_COLUMNS: &str =
    r#"id, "userId", provider, label, "secretId", "supportsImages", "createdAt", "updatedAt""#;

/// All of a member's connections of one provider (every stored id that
/// canonicalizes to it), newest first.
pub async fn credentials_for_provider(
    tx: &mut PgConnection,
    user_id: &str,
    provider: &str,
) -> Result<Vec<CredentialRow>> {
    let ids = stored_pi_provider_ids(provider);
    let rows = sqlx::query(AssertSqlSafe(format!(
        r#"SELECT {CREDENTIAL_COLUMNS} FROM user_model_credentials
           WHERE "userId" = $1 AND provider = ANY($2)
           ORDER BY "updatedAt" DESC, "createdAt" DESC, id DESC"#
    )))
    .bind(user_id)
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    Ok(rows.iter().map(credential_from_row).collect())
}

/// Every connection of a member, newest first (the list order).
pub async fn credentials_of_user(
    tx: &mut PgConnection,
    user_id: &str,
) -> Result<Vec<CredentialRow>> {
    let rows = sqlx::query(AssertSqlSafe(format!(
        r#"SELECT {CREDENTIAL_COLUMNS} FROM user_model_credentials
           WHERE "userId" = $1
           ORDER BY "updatedAt" DESC, "createdAt" DESC, id DESC"#
    )))
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    Ok(rows.iter().map(credential_from_row).collect())
}

/// Labels of a member's connections (for the next-label rule).
pub async fn labels_taken(tx: &mut PgConnection, user_id: &str) -> Result<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        r#"SELECT label FROM user_model_credentials WHERE "userId" = $1"#,
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    Ok(rows)
}

/// One connection of a member by id.
pub async fn credential_by_id(
    tx: &mut PgConnection,
    id: &str,
    user_id: &str,
) -> Result<Option<CredentialRow>> {
    let row = sqlx::query(AssertSqlSafe(format!(
        r#"SELECT {CREDENTIAL_COLUMNS} FROM user_model_credentials
           WHERE id = $1 AND "userId" = $2"#
    )))
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(row.as_ref().map(credential_from_row))
}

/// A new connection row to insert.
pub struct NewCredential {
    pub id: String,
    pub user_id: String,
    pub provider: String,
    pub label: String,
    pub secret_id: String,
    pub supports_images: bool,
}

/// Insert a connection row beside its (already inserted) secret row.
pub async fn insert_credential(
    tx: &mut PgConnection,
    input: &NewCredential,
) -> Result<CredentialRow> {
    let row = sqlx::query(AssertSqlSafe(format!(
        r#"INSERT INTO user_model_credentials
             (id, "userId", provider, label, "secretId", "supportsImages", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, now())
           RETURNING {CREDENTIAL_COLUMNS}"#
    )))
    .bind(&input.id)
    .bind(&input.user_id)
    .bind(&input.provider)
    .bind(&input.label)
    .bind(&input.secret_id)
    .bind(input.supports_images)
    .fetch_one(&mut *tx)
    .await?;
    Ok(credential_from_row(&row))
}

/// Point a connection at a new secret row (a reconnect keeps its name).
pub async fn update_credential_secret(
    tx: &mut PgConnection,
    id: &str,
    secret_id: &str,
    supports_images: Option<bool>,
) -> Result<Option<CredentialRow>> {
    let row = sqlx::query(AssertSqlSafe(format!(
        r#"UPDATE user_model_credentials
           SET "secretId" = $2,
               "supportsImages" = COALESCE($3, "supportsImages"),
               "updatedAt" = now()
           WHERE id = $1
           RETURNING {CREDENTIAL_COLUMNS}"#
    )))
    .bind(id)
    .bind(secret_id)
    .bind(supports_images)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(row.as_ref().map(credential_from_row))
}

/// Rename one of the member's connections. True when a row changed.
pub async fn update_credential_label(
    tx: &mut PgConnection,
    id: &str,
    user_id: &str,
    label: &str,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE user_model_credentials
           SET label = $3, "updatedAt" = now()
           WHERE id = $1 AND "userId" = $2"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(label)
    .execute(&mut *tx)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Delete connections of a member (preferences and role choices follow
/// by foreign key; pins are set null).
pub async fn delete_credentials(
    tx: &mut PgConnection,
    user_id: &str,
    ids: &[String],
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"DELETE FROM user_model_credentials WHERE "userId" = $1 AND id = ANY($2)"#,
    )
    .bind(user_id)
    .bind(ids)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Delete a secret row once no credential (model or voice) references
/// it, ignoring `except_credential_id` itself.
pub async fn delete_secret_if_unreferenced(
    tx: &mut PgConnection,
    secret_id: &str,
    except_credential_id: Option<&str>,
) -> Result<()> {
    let model_refs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM user_model_credentials
           WHERE "secretId" = $1 AND ($2::text IS NULL OR id <> $2)"#,
    )
    .bind(secret_id)
    .bind(except_credential_id)
    .fetch_one(&mut *tx)
    .await?;
    if model_refs > 0 {
        return Ok(());
    }
    let voice_refs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM user_voice_credentials WHERE "secretId" = $1"#,
    )
    .bind(secret_id)
    .fetch_one(&mut *tx)
    .await?;
    if voice_refs > 0 {
        return Ok(());
    }
    sqlx::query(r#"DELETE FROM secrets WHERE id = $1"#)
        .bind(secret_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Insert an account secret row (kind `model`, no space).
pub async fn insert_secret(
    tx: &mut PgConnection,
    id: &str,
    user_id: &str,
    ciphertext: &str,
) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "organizationId")
           VALUES ($1, $2, NULL, 'model', $3, NULL)"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(ciphertext)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// The sealed text of one of the member's account secrets.
pub async fn secret_ciphertext(
    tx: &mut PgConnection,
    secret_id: &str,
    user_id: &str,
) -> Result<Option<String>> {
    let row: Option<String> = sqlx::query_scalar(
        r#"SELECT ciphertext FROM secrets
           WHERE id = $1 AND "userId" = $2 AND "spaceId" IS NULL"#,
    )
    .bind(secret_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(row)
}

/// Replace a secret's sealed text only while it still holds `expected`
/// (the compare-and-swap a settings save uses). True when it landed.
pub async fn update_secret_ciphertext(
    tx: &mut PgConnection,
    secret_id: &str,
    user_id: &str,
    expected_ciphertext: Option<&str>,
    new_ciphertext: &str,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE secrets SET ciphertext = $4
           WHERE id = $1 AND "userId" = $2 AND "spaceId" IS NULL
             AND ciphertext IS NOT DISTINCT FROM $3"#,
    )
    .bind(secret_id)
    .bind(user_id)
    .bind(expected_ciphertext)
    .bind(new_ciphertext)
    .execute(&mut *tx)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// One `user_model_preferences` row.
#[derive(Clone, Debug, PartialEq)]
pub struct PreferenceRow {
    pub user_id: String,
    pub credential_id: String,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
    pub updated_at: NaiveDateTime,
}

fn preference_from_row(row: &sqlx::postgres::PgRow) -> PreferenceRow {
    PreferenceRow {
        user_id: row.get("userId"),
        credential_id: row.get("credentialId"),
        model_id: row.get("modelId"),
        thinking_level: row.get("thinkingLevel"),
        updated_at: row.get("updatedAt"),
    }
}

/// Every preference row of a member.
pub async fn preferences_for_user(
    tx: &mut PgConnection,
    user_id: &str,
) -> Result<Vec<PreferenceRow>> {
    let rows = sqlx::query(
        r#"SELECT "userId", "credentialId", "modelId", "thinkingLevel", "updatedAt"
           FROM user_model_preferences WHERE "userId" = $1"#,
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    Ok(rows.iter().map(preference_from_row).collect())
}

/// One connection's preference row.
pub async fn preference_for(
    tx: &mut PgConnection,
    user_id: &str,
    credential_id: &str,
) -> Result<Option<PreferenceRow>> {
    let row = sqlx::query(
        r#"SELECT "userId", "credentialId", "modelId", "thinkingLevel", "updatedAt"
           FROM user_model_preferences WHERE "userId" = $1 AND "credentialId" = $2"#,
    )
    .bind(user_id)
    .bind(credential_id)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(row.as_ref().map(preference_from_row))
}

/// Save a connection's own model choice (kept in every Space).
pub async fn save_preference(
    tx: &mut PgConnection,
    user_id: &str,
    credential_id: &str,
    model_id: Option<&str>,
    thinking_level: Option<&str>,
) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO user_model_preferences ("userId", "credentialId", "modelId", "thinkingLevel", "updatedAt")
           VALUES ($1, $2, $3, $4, now())
           ON CONFLICT ("userId", "credentialId") DO UPDATE
             SET "modelId" = EXCLUDED."modelId",
                 "thinkingLevel" = EXCLUDED."thinkingLevel",
                 "updatedAt" = now()"#,
    )
    .bind(user_id)
    .bind(credential_id)
    .bind(model_id)
    .bind(thinking_level)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Where a role's choices live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoleTarget {
    Account,
    Space(String),
}

/// One role choice row (primary first, then backups in order).
#[derive(Clone, Debug, PartialEq)]
pub struct RoleChoiceRow {
    pub provider: String,
    pub model_id: String,
    pub thinking_level: Option<ThinkingLevel>,
    pub credential_id: Option<String>,
    pub credit_offering_id: Option<String>,
}

impl RoleChoiceRow {
    /// The identity a choice is deduplicated by.
    pub fn key(&self) -> (String, String, Option<String>, Option<String>) {
        (
            self.provider.clone(),
            self.model_id.clone(),
            self.credential_id.clone(),
            self.credit_offering_id.clone(),
        )
    }
}

fn role_table(target: &RoleTarget) -> &'static str {
    match target {
        RoleTarget::Account => "user_model_role_choices",
        RoleTarget::Space(_) => "space_model_role_choices",
    }
}

fn space_id_of(target: &RoleTarget) -> Option<&str> {
    match target {
        RoleTarget::Account => None,
        RoleTarget::Space(space_id) => Some(space_id.as_str()),
    }
}

/// All choices of one role in one copy, primary first.
pub async fn role_choices(
    tx: &mut PgConnection,
    target: &RoleTarget,
    user_id: &str,
    role: &str,
) -> Result<Vec<RoleChoiceRow>> {
    let table = role_table(target);
    let rows = match target {
        RoleTarget::Account => {
            sqlx::query(AssertSqlSafe(format!(
                r#"SELECT provider, "modelId", "thinkingLevel", "credentialId", "creditOfferingId"
                   FROM {table} WHERE "userId" = $1 AND role = $2 ORDER BY "position" ASC"#
            )))
            .bind(user_id)
            .bind(role)
            .fetch_all(&mut *tx)
            .await?
        }
        RoleTarget::Space(space_id) => {
            sqlx::query(AssertSqlSafe(format!(
                r#"SELECT provider, "modelId", "thinkingLevel", "credentialId", "creditOfferingId"
                   FROM {table} WHERE "spaceId" = $1 AND "userId" = $2 AND role = $3
                   ORDER BY "position" ASC"#
            )))
            .bind(space_id)
            .bind(user_id)
            .bind(role)
            .fetch_all(&mut *tx)
            .await?
        }
    };
    Ok(rows
        .iter()
        .map(|row| RoleChoiceRow {
            provider: row.get("provider"),
            model_id: row.get("modelId"),
            thinking_level: row.get::<Option<String>, _>("thinkingLevel").and_then(|level| {
                serde_json::from_value::<ThinkingLevel>(serde_json::Value::String(level)).ok()
            }),
            credential_id: row.get("credentialId"),
            credit_offering_id: row.get("creditOfferingId"),
        })
        .collect())
}

async fn delete_role_rows(
    tx: &mut PgConnection,
    target: &RoleTarget,
    user_id: &str,
    role: &str,
) -> Result<()> {
    let table = role_table(target);
    match target {
        RoleTarget::Account => {
            sqlx::query(AssertSqlSafe(format!(
                r#"DELETE FROM {table} WHERE "userId" = $1 AND role = $2"#
            )))
            .bind(user_id)
            .bind(role)
            .execute(&mut *tx)
            .await?;
        }
        RoleTarget::Space(space_id) => {
            sqlx::query(AssertSqlSafe(format!(
                r#"DELETE FROM {table} WHERE "spaceId" = $1 AND "userId" = $2 AND role = $3"#
            )))
            .bind(space_id)
            .bind(user_id)
            .bind(role)
            .execute(&mut *tx)
            .await?;
        }
    }
    Ok(())
}

async fn insert_role_rows(
    tx: &mut PgConnection,
    target: &RoleTarget,
    user_id: &str,
    role: &str,
    choices: &[RoleChoiceRow],
) -> Result<()> {
    let table = role_table(target);
    let space_id = space_id_of(target);
    for (position, choice) in choices.iter().enumerate() {
        let thinking: Option<String> = choice
            .thinking_level
            .and_then(|level| serde_json::to_value(level).ok())
            .and_then(|value| value.as_str().map(str::to_owned));
        let sql = if space_id.is_some() {
            format!(
                r#"INSERT INTO {table}
                     ("spaceId", "userId", role, "position", provider, "modelId", "thinkingLevel", "credentialId", "creditOfferingId")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#
            )
        } else {
            format!(
                r#"INSERT INTO {table}
                     ("userId", role, "position", provider, "modelId", "thinkingLevel", "credentialId", "creditOfferingId")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#
            )
        };
        let mut query = sqlx::query(AssertSqlSafe(sql));
        if let Some(space_id) = space_id {
            query = query.bind(space_id);
        }
        query
            .bind(user_id)
            .bind(role)
            .bind(position as i32)
            .bind(&choice.provider)
            .bind(&choice.model_id)
            .bind(thinking)
            .bind(&choice.credential_id)
            .bind(&choice.credit_offering_id)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

/// Replace a role's primary, keeping its backups (the connect slice of
/// `writeModelRole`): the new primary inherits the thinking level and
/// the single saved connection of the same choice, and backups equal
/// to it drop out.
pub async fn replace_role_primary(
    tx: &mut PgConnection,
    target: &RoleTarget,
    user_id: &str,
    role: &str,
    primary: RoleChoiceRow,
) -> Result<RoleChoiceRow> {
    let current = role_choices(tx, target, user_id, role).await?;
    let saved_thinking = current
        .iter()
        .find(|row| row.key() == primary.key())
        .and_then(|row| row.thinking_level)
        .or_else(|| {
            current
                .iter()
                .find(|row| {
                    row.provider == primary.provider && row.model_id == primary.model_id
                })
                .and_then(|row| row.thinking_level)
        });
    let mut primary = primary;
    if primary.thinking_level.is_none() {
        primary.thinking_level = saved_thinking;
    }
    if primary.credential_id.is_none() && primary.credit_offering_id.is_none() {
        let owners: Vec<&RoleChoiceRow> = current
            .iter()
            .filter(|row| {
                row.provider == primary.provider && row.model_id == primary.model_id
            })
            .collect();
        if owners.len() == 1 {
            primary.credential_id = owners[0].credential_id.clone();
        }
    }
    let mut choices = vec![primary.clone()];
    // Backups are the saved rows after the primary, minus any equal to it.
    let backups: Vec<RoleChoiceRow> = current
        .iter()
        .skip(if current.is_empty() { 0 } else { 1 })
        .filter(|row| row.key() != primary.key())
        .cloned()
        .collect();
    choices.extend(backups);
    delete_role_rows(tx, target, user_id, role).await?;
    insert_role_rows(tx, target, user_id, role, &choices).await?;
    Ok(primary)
}

/// The role choice that applies in this Space (the space copy when the
/// member has one for `models`, else the account's), primary first row.
pub async fn applied_role_primary(
    tx: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    role: &str,
) -> Result<Option<RoleChoiceRow>> {
    let scope = settings_target(tx, space_id, user_id, SpaceSetting::Models, None).await?;
    let target = match scope {
        SettingsScope::Account => RoleTarget::Account,
        SettingsScope::Space => RoleTarget::Space(space_id.to_owned()),
    };
    let choices = role_choices(tx, &target, user_id, role).await?;
    Ok(choices.into_iter().next())
}

/// Delete role choices for disconnected connections (account copy and,
/// in the same transaction, every Space copy the caller names).
pub async fn delete_role_choices_for_credentials(
    tx: &mut PgConnection,
    user_id: &str,
    credential_ids: &[String],
    providers: &[String],
    include_unpinned_provider_rows: bool,
) -> Result<()> {
    sqlx::query(
        r#"DELETE FROM user_model_role_choices
           WHERE "userId" = $1
             AND provider = ANY($2)
             AND ("credentialId" = ANY($3)
                  OR ($4 AND "credentialId" IS NULL AND "creditOfferingId" IS NULL))"#,
    )
    .bind(user_id)
    .bind(providers)
    .bind(credential_ids)
    .bind(include_unpinned_provider_rows)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"DELETE FROM space_model_role_choices
           WHERE "userId" = $1
             AND provider = ANY($2)
             AND ("credentialId" = ANY($3)
                  OR ($4 AND "credentialId" IS NULL AND "creditOfferingId" IS NULL))"#,
    )
    .bind(user_id)
    .bind(providers)
    .bind(credential_ids)
    .bind(include_unpinned_provider_rows)
    .execute(&mut *tx)
    .await?;
    Ok(())
}
