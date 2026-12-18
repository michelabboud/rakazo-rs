//! The vault's own sealing (TS `vault-values.ts`): under
//! newer keys the value encrypts with the Space's newest
//! vault key; under older rows it stays in the secret
//! store. A damaged value reads as unreadable, never as
//! evidence it is gone.

use std::sync::Arc;

use rakazo_auth::content_crypto::{
    ContentLocation, ciphertext_key_id, open_text, seal_text,
};
use rakazo_auth::content_rows::ContentKeyRing;
use sqlx::{PgPool, Row};

use crate::secrets::store::{SecretError, SecretStore, SecretText};
use crate::space_keys::load_space_keys;

use super::access::VaultRow;
use super::BotSecretScope;
use super::{Result, VaultError};

/// The key scope a row's value seals under (TS
/// `vaultKeyScope`): the Space, or the account (whose
/// keys live under the member's id).
pub fn vault_key_space(scope: &BotSecretScope, row_space: Option<&str>) -> String {
    row_space
        .map(str::to_string)
        .unwrap_or_else(|| scope.user_id.clone())
}

fn vault_location(scope: &BotSecretScope, row: &VaultRow) -> ContentLocation {
    ContentLocation {
        table: "vault_credentials".to_string(),
        column: "ciphertext".to_string(),
        row_id: row.id.clone(),
        owner: vault_key_space(scope, row.space_id.as_deref()),
    }
}

/// Load one key by id into the ring, scoped (TS
/// `ContentKeyRing.load`). `None` when the ring has no
/// such key, the scope differs, or the row will not open.
pub(crate) async fn load_vault_key(
    pool: &PgPool,
    ring: &ContentKeyRing,
    space_id: &str,
    key_id: &str,
) -> Option<rakazo_auth::content_crypto::DataKey> {
    if let Some(key) = ring.key_by_id(key_id) {
        return (key.space_id == space_id).then_some(key);
    }
    let row = sqlx::query(
        r#"SELECT "version", "masterKeyId", "wrappedKey" FROM "space_keys"
           WHERE "id" = $1 AND "spaceId" = $2"#,
    )
    .bind(key_id)
    .bind(space_id)
    .fetch_optional(pool)
    .await
    .ok()??;
    let version: i32 = row.try_get("version").ok()?;
    let master_key_id: String = row.try_get("masterKeyId").ok()?;
    let wrapped_key: String = row.try_get("wrappedKey").ok()?;
    let key = ring
        .register_record(key_id, space_id, i64::from(version), &master_key_id, &wrapped_key)
        .ok()?;
    (key.space_id == space_id).then_some(key)
}

/// Seal a plaintext for a new row (TS `sealVaultValue`):
/// under the newest vault key when the ring encrypts
/// writes and the store is the local one, else the store.
pub async fn seal_vault_value(
    pool: &PgPool,
    store: &SecretStore,
    ring: Option<&ContentKeyRing>,
    scope: &BotSecretScope,
    row_space: Option<&str>,
    record_id: &str,
    plaintext: &str,
) -> Result<String> {
    if let Some(ring) = ring
        && !store.remote_configured()
    {
        let space_id = vault_key_space(scope, row_space);
        load_space_keys(pool, ring, &space_id).await?;
        if let Some(key) = ring.current_for_space(&space_id) {
            let location = ContentLocation {
                table: "vault_credentials".to_string(),
                column: "ciphertext".to_string(),
                row_id: record_id.to_string(),
                owner: space_id.clone(),
            };
            let plaintext_owned = plaintext.to_string();
            return tokio::task::spawn_blocking(move || {
                seal_text(&key, &location, &plaintext_owned)
            })
            .await
            .map_err(|_| VaultError::Database("vault sealing failed".to_string()));
        }
    }
    let stored = store
        .put(
            pool,
            plaintext,
            crate::secrets::PutOptions {
                record_id: Some(record_id.to_string()),
                ephemeral: false,
            },
        )
        .await
        .map_err(|_| VaultError::Database("vault sealing failed".to_string()))?;
    Ok(stored.reference)
}

/// Open a row's value (TS `openVaultValue`): a value under
/// a vault key opens with that key (the scope must match);
/// anything else goes to the secret store. `None` when
/// the value cannot be opened.
pub async fn open_vault_value(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    row: &VaultRow,
) -> Result<Option<SecretText>> {
    let sealed = &row.ciphertext;
    if let Some(key_id) = ciphertext_key_id(sealed) {
        let Some(ring) = ring else {
            return Ok(None);
        };
        let space_id = vault_key_space(scope, row.space_id.as_deref());
        let Some(key) = load_vault_key(pool, ring, &space_id, key_id).await else {
            return Ok(None);
        };
        let location = vault_location(scope, row);
        let sealed_owned = sealed.clone();
        let opened = tokio::task::spawn_blocking(move || {
            open_text(&key, &location, &sealed_owned)
        })
        .await
        .map_err(|_| VaultError::Database("vault opening failed".to_string()))?;
        return Ok(opened.ok().map(SecretText::new));
    }
    match store.load(sealed, &row.id).await {
        Ok(text) => Ok(Some(text)),
        Err(SecretError::Unreadable) => Ok(None),
        Err(_) => Err(VaultError::Database("vault opening failed".to_string())),
    }
}

/// Whether a ciphertext is sealed under a vault key (TS
/// `isVaultValue`).
pub fn is_vault_value(ciphertext: &str) -> bool {
    ciphertext_key_id(ciphertext).is_some()
}

/// Whether a value is damaged beyond opening (TS
/// `vaultValueUnreadable`): a keyed value whose key is
/// gone or mismatched, or text the store calls unreadable.
pub async fn vault_value_unreadable(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    row: &VaultRow,
) -> bool {
    let sealed = &row.ciphertext;
    if let Some(key_id) = ciphertext_key_id(sealed) {
        let Some(ring) = ring else {
            return true;
        };
        let space_id = vault_key_space(scope, row.space_id.as_deref());
        return load_vault_key(pool, ring, &space_id, key_id).await.is_none();
    }
    matches!(
        store.load(sealed, &row.id).await,
        Err(SecretError::Unreadable)
    )
}
