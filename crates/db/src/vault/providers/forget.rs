//! Forgetting a disconnected provider's mirrored
//! logins (TS `forgetConnectionLogins`, F1): in every
//! vault of the person, every login whose value is a
//! reference to the connection with `auto: true` is
//! deleted under the vault lock, only while its row
//! still holds the sealed text that was read. Logins
//! the person saved stay.

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::bots_credentials::parse_external_login_reference;
use sqlx::PgPool;

use crate::secrets::cleanup::{finish, record_in};
use crate::secrets::store::SecretStore;
use crate::secrets::{Cleanup, CleanupKind};
use crate::system_tx::{Isolation, begin};

use super::super::access::{VaultRow, auth_type, lock_vault, row_from_pg};
use super::super::values::open_vault_value;
use super::super::{BotSecretScope, Result};

/// Remove the connection's mirrored logins from every
/// vault of the person (F1). Returns whether any login
/// was removed; the caller signals the vault then.
/// Unreadable logins are skipped with a warning.
pub async fn forget_connection_logins(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    connection_id: &str,
) -> Result<bool> {
    let mut conn = pool.acquire().await?;
    let rows = sqlx::query(
        r#"SELECT id, "userId", "spaceId", name, origin, auth, ciphertext,
                  title, note, policy, "alsoOn", "codesStoppedAt", "createdAt", "updatedAt"
           FROM vault_credentials WHERE "userId" = $1"#,
    )
    .bind(&scope.user_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut removed_any = false;
    for raw in &rows {
        let row = row_from_pg(raw)?;
        if auth_type(&row.auth).is_none_or(|auth| auth.type_str() != "login") {
            continue;
        }
        let row_scope = BotSecretScope {
            user_id: scope.user_id.clone(),
            space_id: row.space_id.clone().unwrap_or_default(),
            vault: Some(rakazo_contracts::spaces::SettingsScope::Space),
            bot_id: None,
            every_space: false,
        };
        let opened = open_vault_value(pool, store, ring, &row_scope, &row).await;
        let plaintext = match opened {
            Ok(Some(text)) => text.into_string(),
            Ok(None) => {
                tracing::warn!(item_id = %row.id, "vault login could not be read while forgetting provider logins");
                continue;
            }
            Err(error) => return Err(error),
        };
        let Some(reference) = parse_external_login_reference(&plaintext) else {
            continue;
        };
        if reference.connection != connection_id || reference.auto != Some(true) {
            continue;
        }
        if forget_mirrored_login(pool, store, scope, &row, None).await? {
            removed_any = true;
        }
    }
    Ok(removed_any)
}

pub(crate) async fn forget_mirrored_login(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    scope: &BotSecretScope,
    login: &VaultRow,
    lease: Option<&crate::leases::HeldLease>,
) -> Result<bool> {
    let mut tx = begin(
        pool,
        "forget a mirrored provider login",
        Isolation::ReadCommitted,
    )
    .await?;
    if let Some(lease) = lease {
        crate::leases::assert_held(&mut tx, lease)
            .await
            .map_err(|error| crate::vault::VaultError::Database(error.to_string()))?;
    }
    lock_vault(&mut tx, scope).await?;
    let deleted = sqlx::query(
        r#"DELETE FROM vault_credentials
           WHERE id = $1 AND ciphertext = $2 AND "userId" = $3"#,
    )
    .bind(&login.id)
    .bind(&login.ciphertext)
    .bind(&scope.user_id)
    .execute(&mut *tx)
    .await?;
    let cleanup = Cleanup {
        kind: CleanupKind::SecretRow,
        record_id: login.id.clone(),
        reference: login.ciphertext.clone(),
    };
    if deleted.rows_affected() > 0 {
        record_in(&mut tx, store, &cleanup).await?;
    }
    tx.commit().await?;
    if deleted.rows_affected() > 0 {
        finish(pool, store, &cleanup).await;
        return Ok(true);
    }
    Ok(false)
}
