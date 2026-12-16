//! Which copy of a member setting applies (ACC-5, ACC-6): the
//! account's, or the member's own copy in one space when a
//! `space_setting_overrides` row exists for that setting.
//! TS source: packages/db/src/spaces/space-settings.ts
//! (`settingsTarget`, `lockSpaceSettings`).

use sqlx::PgConnection;

use crate::error::Result;

/// The setting enums, re-exported so db callers name one path.
pub use rakazo_contracts::spaces::{SettingsScope, SpaceSetting};

pub(crate) fn setting_name(setting: SpaceSetting) -> &'static str {
    match setting {
        SpaceSetting::Models => "models",
        SpaceSetting::Voice => "voice",
        SpaceSetting::Confirmations => "confirmations",
        SpaceSetting::Credentials => "credentials",
    }
}

/// The copy a settings call acts on: an explicit scope wins,
/// otherwise the space's override when it has one, else the
/// account's. Runs on the caller's connection/transaction.
pub async fn settings_target(
    tx: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    setting: SpaceSetting,
    requested: Option<SettingsScope>,
) -> Result<SettingsScope> {
    if let Some(scope) = requested {
        return Ok(scope);
    }
    let row: Option<String> = sqlx::query_scalar(
        r#"SELECT setting FROM space_setting_overrides
           WHERE "spaceId" = $1 AND "userId" = $2 AND setting = $3"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(setting_name(setting))
    .fetch_optional(&mut *tx)
    .await?;
    Ok(if row.is_some() {
        SettingsScope::Space
    } else {
        SettingsScope::Account
    })
}

/// Lock the member's place in the space for the rest of the
/// caller's transaction. Starting or ending an override takes it,
/// and so does every settings write before it picks a copy, so a
/// write never lands in the copy an override change just replaced.
/// Returns whether the membership row exists (TS throws "Space
/// membership not found"; handlers answer that as 401).
pub async fn lock_space_settings(
    tx: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> Result<bool> {
    let locked: Vec<i32> = sqlx::query_scalar(
        r#"SELECT 1 FROM space_members
           WHERE "spaceId" = $1 AND "userId" = $2 FOR UPDATE"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    Ok(locked.len() == 1)
}
