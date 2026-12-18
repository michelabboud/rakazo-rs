//! Credential provider state (TS
//! `credential-provider-store.ts`, S1-S7): each person's
//! connections, the items each provider offers, and
//! what each vault was last mirrored from, kept as
//! account-level secret rows (`secrets`, spaceId null)
//! so no table of its own is needed. Every row is
//! sealed; the key of a connection never formats.

use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

use rakazo_auth::provider_protocol::{decode_base64url, encode_base64url};
use rakazo_contracts::bots_credentials::{
    ProviderCatalogItem, de_true_only,
};
use serde::{Deserialize, Serialize};

use crate::leases::HeldLease;
use crate::secrets::cleanup::{clean_up_unsaved, finish, record_in};
use crate::secrets::store::{PutOptions, SecretError, SecretStore};
use crate::secrets::{Cleanup, CleanupKind};
use crate::system_tx::{Isolation, begin};

use super::super::VaultError;

/// The lease a read or mirror holds, as the store writes
/// check it (TS `ProviderLease`).
pub type ProviderLease = HeldLease;

/// `credential-provider:<connection>`.
pub fn connection_kind(id: &str) -> String {
    format!("credential-provider:{id}")
}

/// `credential-provider-catalog:<connection>`.
pub fn catalog_kind(id: &str) -> String {
    format!("credential-provider-catalog:{id}")
}

/// A vault's mirror mark kind; the account vault's is
/// under "", a Space's under the Space's id.
pub fn mirror_kind(space_id: Option<&str>) -> String {
    format!("credential-provider-mirror:{}", space_id.unwrap_or(""))
}

/// Store failures and their answers (S3, S4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderStoreError {
    /// Two connections already: 400 with the limit text.
    Limit(usize),
    /// Saving a connection whose row is gone: 404.
    NotFound,
    /// The secret store itself did not answer (S1).
    Store(SecretError),
    /// Storage failure, logged never shown.
    Database(String),
}

impl ProviderStoreError {
    pub fn message(&self) -> String {
        match self {
            ProviderStoreError::Limit(max) => {
                format!("Disconnect a provider first; up to {max} can be connected.")
            }
            ProviderStoreError::NotFound => "Provider not found".to_string(),
            ProviderStoreError::Store(error) => error.to_string(),
            ProviderStoreError::Database(text) => text.clone(),
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            ProviderStoreError::Limit(_) => 400,
            ProviderStoreError::NotFound => 404,
            _ => 500,
        }
    }
}

impl std::fmt::Display for ProviderStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ProviderStoreError {}

impl From<sqlx::Error> for ProviderStoreError {
    fn from(error: sqlx::Error) -> Self {
        ProviderStoreError::Database(error.to_string())
    }
}

impl From<crate::error::DbError> for ProviderStoreError {
    fn from(error: crate::error::DbError) -> Self {
        ProviderStoreError::Database(error.to_string())
    }
}

impl From<SecretError> for ProviderStoreError {
    fn from(error: SecretError) -> Self {
        ProviderStoreError::Store(error)
    }
}

pub type Result<T> = std::result::Result<T, ProviderStoreError>;

/// One stored connection, decoded (never logged whole).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredConnection {
    pub v: i64,
    pub label: String,
    pub origin: String,
    /// The master key, base64url; absent until paired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "revokedAt")]
    pub revoked_at: Option<String>,
    /// The kind's connection id (not stored in the value).
    #[serde(skip)]
    pub id: String,
}

/// One stored catalog, decoded.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredCatalog {
    /// The pairing it was read under (S7).
    pub key_id: String,
    /// When the provider last answered; null until it does.
    pub synced_at: Option<String>,
    /// When the provider was last asked, answered or not.
    pub tried_at: String,
    pub items: Vec<ProviderCatalogItem>,
    /// The provider takes new logins (POST /v1/save).
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "de_true_only")]
    pub saves: Option<bool>,
}

/// What a vault was last mirrored from (S1 mirror rows).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredMirror {
    pub mark: String,
}

fn shape_ok_connection(value: &StoredConnection) -> bool {
    value.v == 1
}

fn shape_ok_catalog(value: &StoredCatalog) -> bool {
    value.saves != Some(false)
        && value
            .items
            .iter()
            .all(rakazo_contracts::bots_credentials::provider_catalog_item_ok)
}

async fn read_row_text(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    kind: &str,
) -> Result<Option<String>> {
    let row = sqlx::query(
        r#"SELECT id, ciphertext FROM secrets
           WHERE "userId" = $1 AND "spaceId" IS NULL AND kind = $2
           ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(user_id)
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id: String = row.try_get("id").map_err(ProviderStoreError::from)?;
    let ciphertext: String = row
        .try_get("ciphertext")
        .map_err(ProviderStoreError::from)?;
    // A store error itself is an error; only a shape
    // failure reads as "not there" (S1).
    let text = store.load(&ciphertext, &id).await?;
    Ok(Some(text.into_string()))
}

async fn read_connection(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    kind: &str,
) -> Result<Option<StoredConnection>> {
    let Some(text) = read_row_text(pool, store, user_id, kind).await? else {
        return Ok(None);
    };
    match serde_json::from_str::<StoredConnection>(&text) {
        Ok(parsed) if shape_ok_connection(&parsed) => Ok(Some(parsed)),
        _ => {
            tracing::warn!(
                kind_prefix = kind.split(':').next().unwrap_or_default(),
                "credential provider state could not be read"
            );
            Ok(None)
        }
    }
}

async fn read_catalog(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    kind: &str,
) -> Result<Option<StoredCatalog>> {
    let Some(text) = read_row_text(pool, store, user_id, kind).await? else {
        return Ok(None);
    };
    match serde_json::from_str::<StoredCatalog>(&text) {
        Ok(parsed) if shape_ok_catalog(&parsed) => Ok(Some(parsed)),
        _ => {
            tracing::warn!(
                kind_prefix = kind.split(':').next().unwrap_or_default(),
                "credential provider state could not be read"
            );
            Ok(None)
        }
    }
}

async fn read_mirror(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    kind: &str,
) -> Result<Option<StoredMirror>> {
    let Some(text) = read_row_text(pool, store, user_id, kind).await? else {
        return Ok(None);
    };
    match serde_json::from_str::<StoredMirror>(&text) {
        Ok(parsed) => Ok(Some(parsed)),
        _ => {
            tracing::warn!(
                kind_prefix = kind.split(':').next().unwrap_or_default(),
                "credential provider state could not be read"
            );
            Ok(None)
        }
    }
}

fn new_row_id() -> String {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).expect("system random");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct WriteOptions {
    limit: Option<(String, usize)>,
    existing: bool,
    lease: Option<ProviderLease>,
}

/// Replace the row of a kind, so there is one at most
/// (S2/S3): seal first, then in one transaction the
/// lease check, the count lock and kind lock, delete
/// the old rows and insert. Replaced references are
/// forgotten after the commit; a failed transaction
/// cleans up the new value (MOD-3).
async fn write_row(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    kind: &str,
    value_json: String,
    options: WriteOptions,
) -> Result<()> {
    let id = new_row_id();
    let sealed = store
        .put(
            pool,
            &value_json,
            PutOptions {
                record_id: Some(id.clone()),
                ephemeral: false,
            },
        )
        .await?;
    let reference = sealed.reference.clone();
    let new_cleanup = Cleanup {
        kind: CleanupKind::SecretRow,
        record_id: id.clone(),
        reference: reference.clone(),
    };
    let attempt = async {
        let mut tx = begin(
            pool,
            "write credential provider state",
            Isolation::ReadCommitted,
        )
        .await?;
        if let Some(lease) = &options.lease {
            crate::leases::assert_held(&mut tx, lease)
                .await
                .map_err(|error| ProviderStoreError::Database(error.to_string()))?;
        }
        if let Some((prefix, max)) = &options.limit {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                .bind(format!("{prefix}{user_id}"))
                .execute(&mut *tx)
                .await?;
            let count: i64 = sqlx::query_scalar(
                r#"SELECT COUNT(DISTINCT kind) FROM secrets
                   WHERE "userId" = $1 AND "spaceId" IS NULL AND kind LIKE $2"#,
            )
            .bind(user_id)
            .bind(format!("{prefix}%"))
            .fetch_one(&mut *tx)
            .await?;
            if count >= *max as i64 {
                return Err(ProviderStoreError::Limit(*max));
            }
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(format!("{kind}{user_id}"))
            .execute(&mut *tx)
            .await?;
        let old: Vec<(String, String)> = sqlx::query(
            r#"SELECT id, ciphertext FROM secrets
               WHERE "userId" = $1 AND "spaceId" IS NULL AND kind = $2"#,
        )
        .bind(user_id)
        .bind(kind)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<String, _>("id")?,
                row.try_get::<String, _>("ciphertext")?,
            ))
        })
        .collect::<std::result::Result<Vec<_>, sqlx::Error>>()?;
        if options.existing && old.is_empty() {
            return Err(ProviderStoreError::NotFound);
        }
        sqlx::query(r#"DELETE FROM secrets WHERE "userId" = $1 AND "spaceId" IS NULL AND kind = $2"#)
            .bind(user_id)
            .bind(kind)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
               VALUES ($1, $2, NULL, $3, $4)"#,
        )
        .bind(&id)
        .bind(user_id)
        .bind(kind)
        .bind(&reference)
        .execute(&mut *tx)
        .await?;
        let mut replaced: Vec<Cleanup> = Vec::new();
        for (old_id, old_reference) in &old {
            let cleanup = Cleanup {
                kind: CleanupKind::SecretRow,
                record_id: old_id.clone(),
                reference: old_reference.clone(),
            };
            record_in(&mut tx, store, &cleanup).await?;
            replaced.push(cleanup);
        }
        tx.commit().await?;
        Ok::<Vec<Cleanup>, ProviderStoreError>(replaced)
    }
    .await;
    match attempt {
        Ok(replaced) => {
            for cleanup in &replaced {
                finish(pool, store, cleanup).await;
            }
            Ok(())
        }
        Err(error) => {
            clean_up_unsaved(pool, store, &new_cleanup).await;
            Err(error)
        }
    }
}

/// Every readable connection of the person, in
/// `createdAt` order, each id once (S5).
pub async fn list_connections(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
) -> Result<Vec<StoredConnection>> {
    let prefix = connection_kind("");
    let kinds: Vec<String> = sqlx::query_scalar(
        r#"SELECT kind FROM secrets
           WHERE "userId" = $1 AND "spaceId" IS NULL AND kind LIKE $2
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(user_id)
    .bind(format!("{prefix}%"))
    .fetch_all(pool)
    .await?;
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for kind in &kinds {
        let id = &kind[prefix.len()..];
        if seen.iter().any(|seen_id| seen_id == id) {
            continue;
        }
        seen.push(id.to_string());
        if let Some(connection) = load_connection(pool, store, user_id, id).await? {
            out.push(connection);
        }
    }
    Ok(out)
}

/// One connection by id; an id outside the pairing
/// pattern, a missing row or an unreadable shape is
/// "not there" (S5).
pub async fn load_connection(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    id: &str,
) -> Result<Option<StoredConnection>> {
    if !rakazo_contracts::bots_credentials::validate_provider_connection_id(id).is_ok() {
        return Ok(None);
    }
    let Some(mut stored) = read_connection(pool, store, user_id, &connection_kind(id)).await?
    else {
        return Ok(None);
    };
    stored.id = id.to_string();
    Ok(Some(stored))
}

/// Add a connection unless the person already has
/// `max`, even when two are added at once (S3).
pub async fn create_connection(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    connection: &StoredConnection,
    max: usize,
) -> Result<()> {
    let value = serde_json::to_string(connection).map_err(|e| ProviderStoreError::Database(e.to_string()))?;
    write_row(
        pool,
        store,
        user_id,
        &connection_kind(&connection.id),
        value,
        WriteOptions {
            limit: Some((connection_kind(""), max)),
            existing: false,
            lease: None,
        },
    )
    .await
}

/// Replace a connection only while it is still there
/// (S4): one disconnected meanwhile stays gone.
pub async fn save_connection(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    connection: &StoredConnection,
) -> Result<()> {
    let value = serde_json::to_string(connection).map_err(|e| ProviderStoreError::Database(e.to_string()))?;
    write_row(
        pool,
        store,
        user_id,
        &connection_kind(&connection.id),
        value,
        WriteOptions {
            limit: None,
            existing: true,
            lease: None,
        },
    )
    .await
}

/// Delete the rows of the given kinds, then forget
/// their stored values (P5's first half).
pub async fn delete_provider_rows(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    kinds: &[String],
) -> Result<()> {
    if kinds.is_empty() {
        return Ok(());
    }
    let mut tx = begin(
        pool,
        "delete credential provider state",
        Isolation::ReadCommitted,
    )
    .await?;
    let old: Vec<(String, String)> = sqlx::query(
        r#"SELECT id, ciphertext FROM secrets
           WHERE "userId" = $1 AND "spaceId" IS NULL AND kind = ANY($2)"#,
    )
    .bind(user_id)
    .bind(kinds)
    .fetch_all(&mut *tx)
    .await?
    .iter()
    .map(|row| {
        Ok((
            row.try_get::<String, _>("id")?,
            row.try_get::<String, _>("ciphertext")?,
        ))
    })
    .collect::<std::result::Result<Vec<_>, sqlx::Error>>()?;
    sqlx::query(r#"DELETE FROM secrets WHERE "userId" = $1 AND "spaceId" IS NULL AND kind = ANY($2)"#)
        .bind(user_id)
        .bind(kinds)
        .execute(&mut *tx)
        .await?;
    let mut dropped: Vec<Cleanup> = Vec::new();
    for (old_id, old_reference) in &old {
        let cleanup = Cleanup {
            kind: CleanupKind::SecretRow,
            record_id: old_id.clone(),
            reference: old_reference.clone(),
        };
        record_in(&mut tx, store, &cleanup).await?;
        dropped.push(cleanup);
    }
    tx.commit().await?;
    for cleanup in &dropped {
        finish(pool, store, cleanup).await;
    }
    Ok(())
}

/// The connection's master key, when paired and not
/// revoked: present, not revoked, 32 bytes (S6).
pub fn connection_key(connection: &StoredConnection) -> Option<[u8; 32]> {
    if connection.revoked_at.is_some() {
        return None;
    }
    let text = connection.key.as_ref()?;
    let bytes = decode_base64url(text)?;
    <[u8; 32]>::try_from(bytes.as_slice()).ok()
}

/// Names the key a list was read under, without keeping
/// the key itself (S7): base64url of SHA-256 over the
/// text of the connection's key.
pub fn catalog_key_id(connection: &StoredConnection) -> String {
    let digest: [u8; 32] = Sha256::digest(connection.key.as_deref().unwrap_or("").as_bytes()).into();
    encode_base64url(&digest)
}

/// The connection's saved list, when it was read under
/// the connection's current key (S7).
pub async fn load_catalog(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    connection: &StoredConnection,
) -> Result<Option<StoredCatalog>> {
    let saved = read_catalog(pool, store, user_id, &catalog_kind(&connection.id)).await?;
    Ok(saved.filter(|saved| saved.key_id == catalog_key_id(connection)))
}

/// Save what the provider listed, answering under the
/// key `connection` holds (lease-checked).
pub async fn save_catalog(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    connection: &StoredConnection,
    items: Vec<ProviderCatalogItem>,
    lease: ProviderLease,
    saves: bool,
) -> Result<StoredCatalog> {
    let now = iso_now();
    let catalog = StoredCatalog {
        key_id: catalog_key_id(connection),
        synced_at: Some(now.clone()),
        tried_at: now,
        items,
        saves: saves.then_some(true),
    };
    let value = serde_json::to_string(&catalog)
        .map_err(|e| ProviderStoreError::Database(e.to_string()))?;
    write_row(
        pool,
        store,
        user_id,
        &catalog_kind(&connection.id),
        value,
        WriteOptions {
            limit: None,
            existing: false,
            lease: Some(lease),
        },
    )
    .await?;
    Ok(catalog)
}

/// Note that the provider was asked and did not answer,
/// keeping what it last listed (lease-checked).
pub async fn save_catalog_failure(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    connection: &StoredConnection,
    lease: ProviderLease,
) -> Result<()> {
    let saved = load_catalog(pool, store, user_id, connection).await?;
    let catalog = StoredCatalog {
        key_id: catalog_key_id(connection),
        synced_at: saved.as_ref().and_then(|s| s.synced_at.clone()),
        tried_at: iso_now(),
        items: saved.as_ref().map(|s| s.items.clone()).unwrap_or_default(),
        saves: saved.and_then(|s| s.saves),
    };
    let value = serde_json::to_string(&catalog)
        .map_err(|e| ProviderStoreError::Database(e.to_string()))?;
    write_row(
        pool,
        store,
        user_id,
        &catalog_kind(&connection.id),
        value,
        WriteOptions {
            limit: None,
            existing: false,
            lease: Some(lease),
        },
    )
    .await
}

/// What the vault was last mirrored from.
pub async fn load_mirror_mark(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    space_id: Option<&str>,
) -> Result<Option<String>> {
    Ok(read_mirror(
        pool,
        store,
        user_id,
        &mirror_kind(space_id),
    )
    .await?
    .map(|mirror| mirror.mark))
}

/// Save a mirror mark (lease-checked).
pub async fn save_mirror_mark(
    pool: &PgPool,
    store: &SecretStore,
    user_id: &str,
    vault_space_id: Option<&str>,
    mark: &str,
    lease: ProviderLease,
) -> Result<()> {
    let value = serde_json::to_string(&StoredMirror {
        mark: mark.to_string(),
    })
    .map_err(|e| ProviderStoreError::Database(e.to_string()))?;
    write_row(
        pool,
        store,
        user_id,
        &mirror_kind(vault_space_id),
        value,
        WriteOptions {
            limit: None,
            existing: false,
            lease: Some(lease),
        },
    )
    .await
}

fn iso_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// The vault ISO form shared with item rows.
pub fn vault_error(error: ProviderStoreError) -> VaultError {
    match error {
        ProviderStoreError::Limit(_) | ProviderStoreError::NotFound => {
            VaultError::Refused(error.message())
        }
        other => VaultError::Database(other.message()),
    }
}
