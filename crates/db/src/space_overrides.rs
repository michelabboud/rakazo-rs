//! A member's own copies of settings in one space (ACC-6):
//! starting an override copies the account's settings in,
//! ending it deletes the copy (credentials included). One
//! SERIALIZABLE tenant transaction per change, retried on
//! serialization failure, so a copy never lands outside the
//! override in force.
//! TS source: packages/db/src/spaces/space-settings.ts.

use sqlx::{PgConnection, PgPool};

use rakazo_contracts::spaces::SpaceSetting;

use crate::{
    error::{DbError, Result as DbResult},
    settings_scope::{lock_space_settings, setting_name},
    system_tx::Isolation,
    tenant::{Tenant, TenantError},
};

#[derive(Debug, thiserror::Error)]
pub enum SpaceOverrideError {
    #[error("no active space membership")]
    NotMember,
    #[error("database operation failed: {0}")]
    Storage(#[from] DbError),
    #[error("tenant transaction failed: {0}")]
    Tenant(#[from] TenantError),
}

pub type Result<T> = std::result::Result<T, SpaceOverrideError>;

impl From<sqlx::Error> for SpaceOverrideError {
    fn from(error: sqlx::Error) -> Self {
        SpaceOverrideError::Storage(error.into())
    }
}

/// The override order (O1).
const ORDER: [SpaceSetting; 4] = [
    SpaceSetting::Models,
    SpaceSetting::Voice,
    SpaceSetting::Confirmations,
    SpaceSetting::Credentials,
];

/// The settings this member has an own copy of in this space, in
/// the fixed order; unknown stored names are left out (O1).
pub async fn list(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> DbResult<Vec<SpaceSetting>> {
    let stored: Vec<String> = sqlx::query_scalar(
        r#"SELECT setting FROM space_setting_overrides
           WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(ORDER
        .into_iter()
        .filter(|setting| stored.iter().any(|name| name == setting_name(*setting)))
        .collect())
}

async fn clear_space_copy(
    tx: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    setting: SpaceSetting,
) -> DbResult<()> {
    match setting {
        SpaceSetting::Models => {
            sqlx::query(
                r#"DELETE FROM space_model_role_choices WHERE "spaceId" = $1 AND "userId" = $2"#,
            )
            .bind(space_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        }
        SpaceSetting::Voice => {
            sqlx::query(
                r#"DELETE FROM space_voice_preferences WHERE "spaceId" = $1 AND "userId" = $2"#,
            )
            .bind(space_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        }
        SpaceSetting::Confirmations => {
            sqlx::query(
                r#"DELETE FROM action_approval_rules
                   WHERE "spaceId" = $1 AND "createdByUserId" = $2"#,
            )
            .bind(space_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                r#"DELETE FROM action_auto_review_preferences
                   WHERE "spaceId" = $1 AND "userId" = $2"#,
            )
            .bind(space_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        }
        SpaceSetting::Credentials => {
            sqlx::query(r#"DELETE FROM vault_credentials WHERE "spaceId" = $1 AND "userId" = $2"#)
                .bind(space_id)
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
        }
    }
    Ok(())
}

async fn copy_account_settings(
    tx: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    setting: SpaceSetting,
) -> DbResult<()> {
    match setting {
        SpaceSetting::Models => {
            sqlx::query(
                r#"INSERT INTO space_model_role_choices
                     ("spaceId", "userId", role, position, provider, "modelId",
                      "thinkingLevel", "creditOfferingId", "credentialId")
                   SELECT $1, "userId", role, position, provider, "modelId",
                          "thinkingLevel", "creditOfferingId", "credentialId"
                   FROM user_model_role_choices WHERE "userId" = $2"#,
            )
            .bind(space_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        }
        SpaceSetting::Voice => {
            sqlx::query(
                r#"INSERT INTO space_voice_preferences
                     (id, "spaceId", "userId", "credentialId", "voiceId", "speechModel", "isDefault", "createdAt", "updatedAt")
                   SELECT 'voice_' || gen_random_uuid(), $1, "userId", "credentialId",
                          "voiceId", "speechModel", "isDefault", now(), now()
                   FROM user_voice_preferences WHERE "userId" = $2"#,
            )
            .bind(space_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        }
        SpaceSetting::Confirmations => {
            sqlx::query(
                r#"INSERT INTO action_approval_rules
                     (id, "spaceId", "createdByUserId", effect, "matchKind", "matchValue", "createdAt")
                   SELECT 'rule_' || gen_random_uuid(), $1, "userId", effect, "matchKind", "matchValue", now()
                   FROM user_action_approval_rules WHERE "userId" = $2"#,
            )
            .bind(space_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                r#"INSERT INTO action_auto_review_preferences
                     (id, "spaceId", "userId", enabled, "skipApprovals", "createdAt", "updatedAt")
                   SELECT 'pref_' || gen_random_uuid(), $1, "userId", enabled, "skipApprovals", now(), now()
                   FROM user_action_auto_review_preferences WHERE "userId" = $2"#,
            )
            .bind(space_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        }
        SpaceSetting::Credentials => {}
    }
    Ok(())
}

fn is_serialization_failure(error: &SpaceOverrideError) -> bool {
    match error {
        SpaceOverrideError::Storage(DbError::Sqlx(sqlx::Error::Database(db))) => {
            matches!(db.code().as_deref(), Some("40001") | Some("40P01"))
        }
        SpaceOverrideError::Tenant(TenantError::Database(sqlx::Error::Database(db))) => {
            matches!(db.code().as_deref(), Some("40001") | Some("40P01"))
        }
        _ => false,
    }
}

/// Start or end one own copy (O2-O5) in one SERIALIZABLE tenant
/// transaction, at most three attempts. Already in the wanted
/// state: nothing is written. Returns the overrides list after.
pub async fn set(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    setting: SpaceSetting,
    enabled: bool,
) -> Result<Vec<SpaceSetting>> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match set_once(pool, space_id, user_id, setting, enabled).await {
            Ok(list) => return Ok(list),
            Err(error) if attempt < 3 && is_serialization_failure(&error) => continue,
            Err(error) => return Err(error),
        }
    }
}

async fn set_once(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    setting: SpaceSetting,
    enabled: bool,
) -> Result<Vec<SpaceSetting>> {
    let tenant = Tenant { space_id, user_id };
    let (mut tx, _membership) = tenant.begin_write(pool, Isolation::Serializable).await?;
    if !lock_space_settings(&mut tx, space_id, user_id).await? {
        return Err(SpaceOverrideError::NotMember);
    }
    let current: Option<String> = sqlx::query_scalar(
        r#"SELECT setting FROM space_setting_overrides
           WHERE "spaceId" = $1 AND "userId" = $2 AND setting = $3"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(setting_name(setting))
    .fetch_optional(&mut *tx)
    .await?;
    if (enabled && current.is_some()) || (!enabled && current.is_none()) {
        let list = list(&mut tx, space_id, user_id).await?;
        tx.commit().await?;
        return Ok(list);
    }
    clear_space_copy(&mut tx, space_id, user_id, setting).await?;
    if enabled {
        copy_account_settings(&mut tx, space_id, user_id, setting).await?;
        sqlx::query(
            r#"INSERT INTO space_setting_overrides ("spaceId", "userId", setting, "createdAt")
               VALUES ($1, $2, $3, now())"#,
        )
        .bind(space_id)
        .bind(user_id)
        .bind(setting_name(setting))
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            r#"DELETE FROM space_setting_overrides
               WHERE "spaceId" = $1 AND "userId" = $2 AND setting = $3"#,
        )
        .bind(space_id)
        .bind(user_id)
        .bind(setting_name(setting))
        .execute(&mut *tx)
        .await?;
    }
    let list = list(&mut tx, space_id, user_id).await?;
    tx.commit().await?;
    Ok(list)
}
