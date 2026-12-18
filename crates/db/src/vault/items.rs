//! Reading items (TS `vault-items.ts`): find, list with
//! previews, titles, free names, relabel, reveal for the
//! owner, and forget.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Datelike;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::bots_secrets::{
    BotSecretDestination, CardSecretValue, CardSummary, ContactFields, LoginSecretValue,
    VaultPolicy, card_expiry, card_expired, card_summary, card_title, decode_card_secret,
    decode_contact_secret, decode_login_secret,
};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};

use crate::secrets::cleanup::{finish, record_in};
use crate::secrets::{Cleanup, CleanupKind};
use crate::secrets::store::SecretStore;

use super::access::{
    VaultItemBots, VaultRow, also_on_field, assert_vault_in_use, auth_type, find_row_by_name,
    hidden_from_bot, item_bots_here, lock_vault, policy_field, save_item_bots, usable_vault_rows,
    vault_fields, vault_rows,
};
use super::save::{normalize_destination, same_destination};
use super::spaces::item_bots_in_every_space;
use super::values::open_vault_value;
use super::{BotSecretScope, Result, VaultError};

pub const CREDENTIAL_NOT_SAVED: &str = "Credential was not saved";

/// What a list shows of an item's saved value.
#[derive(Clone, Debug, Default)]
pub struct VaultPreview {
    pub username: Option<String>,
    pub otp: bool,
    pub card: Option<CardSummary>,
    pub contact: Option<ContactFields>,
}

impl VaultPreview {
    pub fn to_json(&self) -> Value {
        let mut out = serde_json::Map::new();
        if let Some(username) = &self.username {
            out.insert("username".to_string(), Value::String(username.clone()));
        }
        if self.otp {
            out.insert("otp".to_string(), Value::Bool(true));
        }
        if let Some(card) = &self.card {
            out.insert(
                "card".to_string(),
                serde_json::to_value(card).unwrap_or(Value::Null),
            );
        }
        if let Some(contact) = &self.contact {
            out.insert(
                "contact".to_string(),
                serde_json::to_value(contact).unwrap_or(Value::Null),
            );
        }
        Value::Object(out)
    }
}

async fn item_preview(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    row: &VaultRow,
) -> VaultPreview {
    let mut preview = VaultPreview::default();
    let Some(auth) = auth_type(&row.auth) else {
        return preview;
    };
    match auth.type_str() {
        "card" | "contact" | "login" => {}
        _ => return preview,
    }
    let opened = open_vault_value(pool, store, ring, scope, row).await;
    let plaintext = match opened {
        Ok(Some(text)) => text.into_string(),
        _ => {
            tracing::warn!(item_id = %row.id, "vault item could not be read for its preview");
            return preview;
        }
    };
    match auth.type_str() {
        "card" => {
            if let Ok(card) = decode_card_secret(&plaintext) {
                preview.card = Some(card_summary(&card));
            }
        }
        "contact" => {
            if let Ok(contact) = decode_contact_secret(&plaintext) {
                preview.contact = Some(contact);
            }
        }
        "login" => {
            if let Ok(login) = decode_login_secret(&plaintext) {
                preview.username = login
                    .fields
                    .iter()
                    .find(|field| !field.hidden)
                    .map(|field| field.value.clone())
                    .filter(|value| !value.is_empty());
                preview.otp = login.otp.as_deref().is_some_and(|otp| !otp.is_empty());
            }
        }
        _ => {}
    }
    preview
}

/// The credential saved under `name`, or that it hides
/// from this bot (TS `findBotSecret`).
pub enum FoundSecret {
    Hidden,
    Found {
        id: String,
        destination: BotSecretDestination,
        also_on: Vec<String>,
    },
}

pub async fn find_bot_secret(
    conn: &mut sqlx::PgConnection,
    scope: &BotSecretScope,
    name: &str,
) -> Result<Option<FoundSecret>> {
    let Some(row) = find_row_by_name(conn, scope, name).await? else {
        return Ok(None);
    };
    if hidden_from_bot(conn, scope, name).await? {
        return Ok(Some(FoundSecret::Hidden));
    }
    let destination = normalize_destination(&BotSecretDestination {
        name: row.name.clone(),
        origin: row.origin.clone(),
        auth: auth_type(&row.auth)
            .ok_or_else(|| VaultError::Database("vault row has a damaged auth".to_string()))?,
    })?;
    Ok(Some(FoundSecret::Found {
        id: row.id.clone(),
        destination,
        also_on: row.also_on.clone(),
    }))
}

/// The one login saved for exactly this HTTPS site (TS
/// `findSiteLogin`).
pub async fn find_site_login(
    conn: &mut sqlx::PgConnection,
    scope: &BotSecretScope,
    origin: &str,
) -> Result<Option<BotSecretDestination>> {
    if !origin.starts_with("https://") {
        return Ok(None);
    }
    let rows = usable_vault_rows(conn, scope).await?;
    let mut logins: Vec<BotSecretDestination> = Vec::new();
    for row in &rows {
        if row.origin != origin && !row.also_on.iter().any(|site| site == origin) {
            continue;
        }
        let Ok(destination) = (|| -> Result<BotSecretDestination> {
            Ok(BotSecretDestination {
                name: row.name.clone(),
                origin: row.origin.clone(),
                auth: auth_type(&row.auth).ok_or_else(|| {
                    VaultError::Database("vault row has a damaged auth".to_string())
                })?,
            })
        })() else {
            continue;
        };
        let Ok(destination) = normalize_destination(&destination) else {
            continue;
        };
        if destination.auth.type_str() == "login" {
            logins.push(destination);
        }
    }
    let own: Vec<&BotSecretDestination> =
        logins.iter().filter(|login| login.origin == origin).collect();
    let found: Vec<&BotSecretDestination> = if own.is_empty() {
        logins.iter().collect()
    } else {
        own
    };
    Ok(if found.len() == 1 {
        Some(found[0].clone())
    } else {
        None
    })
}

pub fn provider_login_listing(
    _auth: &Value,
    _plaintext: Option<&str>,
) -> Value {
    // ORG-25 fills the provider fields; until then a
    // stored value that is a provider reference still
    // lists without them.
    Value::Object(serde_json::Map::new())
}

fn login_hints(also_on: &[String], preview: &VaultPreview) -> Value {
    let mut out = serde_json::Map::new();
    if !also_on.is_empty() {
        out.insert(
            "alsoOn".to_string(),
            Value::Array(also_on.iter().map(|site| Value::String(site.clone())).collect()),
        );
    }
    if preview.otp {
        out.insert("authenticatorCode".to_string(), Value::Bool(true));
    }
    Value::Object(out)
}

/// What `list_secrets` shows (TS `listBotSecrets`).
pub async fn list_bot_secrets(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
) -> Result<Vec<Value>> {
    let mut conn = pool.acquire().await?;
    let rows = usable_vault_rows(&mut conn, scope).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let preview = item_preview(pool, store, ring, scope, row).await;
        let mut view = super::commands::bot_secret_tool_view(row);
        if let Value::Object(map) = &mut view {
            if let Value::Object(hints) = login_hints(&row.also_on, &preview) {
                for (key, value) in hints {
                    map.insert(key, value);
                }
            }
            if let Value::Object(listing) = provider_login_listing(&row.auth, None) {
                for (key, value) in listing {
                    map.insert(key, value);
                }
            }
            if !row.title.is_empty() {
                map.insert("title".to_string(), Value::String(row.title.clone()));
            }
            if !row.note.is_empty() {
                map.insert("note".to_string(), Value::String(row.note.clone()));
            }
            match (&preview.card, &preview.contact) {
                (Some(card), _) => {
                    let mut card_json =
                        serde_json::to_value(card).unwrap_or(Value::Null);
                    if let Value::Object(card_map) = &mut card_json {
                        card_map.insert(
                            "expiry".to_string(),
                            Value::String(card_expiry(card.exp_month, card.exp_year)),
                        );
                        let now = chrono::Utc::now();
                        if card_expired(
                            card.exp_month,
                            card.exp_year,
                            now.year() as i64,
                            now.month() as i64,
                        ) {
                            card_map.insert("expired".to_string(), Value::Bool(true));
                        }
                    }
                    map.insert("card".to_string(), card_json);
                }
                (None, Some(contact)) => {
                    map.insert(
                        "contact".to_string(),
                        serde_json::to_value(contact).unwrap_or(Value::Null),
                    );
                }
                _ => {}
            }
        }
        out.push(view);
    }
    Ok(out)
}

/// A saved login's hints for request_secret's answer.
pub async fn login_tool_hints(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    name: &str,
) -> Result<Value> {
    let mut conn = pool.acquire().await?;
    let rows = usable_vault_rows(&mut conn, scope).await?;
    let Some(row) = rows.iter().find(|row| row.name == name) else {
        return Ok(Value::Object(serde_json::Map::new()));
    };
    let preview = item_preview(pool, store, ring, scope, row).await;
    Ok(login_hints(&row.also_on, &preview))
}

pub struct VaultItemView {
    pub id: String,
    pub name: String,
    pub origin: String,
    pub auth: Value,
    pub title: String,
    pub note: String,
    pub policy: String,
    pub also_on: Vec<String>,
    pub created_at: chrono::NaiveDateTime,
    pub updated_at: chrono::NaiveDateTime,
    pub all_bots: bool,
    pub bot_ids: Vec<String>,
    pub preview: Option<VaultPreview>,
}

/// The owner's list, or one item by name (TS
/// `listVaultItems`). `with_preview` off skips decrypting.
pub async fn list_vault_items(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    name: Option<&str>,
    with_preview: bool,
) -> Result<Vec<VaultItemView>> {
    let mut conn = pool.acquire().await?;
    let mut rows = usable_vault_rows(&mut conn, scope).await?;
    if let Some(name) = name {
        rows.retain(|row| row.name == name);
    }
    let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
    let every_space = scope.every_space
        && scope.bot_id.is_none()
        && vault_fields(&mut conn, scope)
            .await
            .is_ok_and(|fields| fields.space_id.is_none());
    let choices: HashMap<String, (bool, Vec<String>)> = if every_space {
        item_bots_in_every_space(&mut conn, scope, &ids).await?
    } else {
        item_bots_here(&mut conn, scope, &ids).await?
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let preview = if with_preview {
            Some(item_preview(pool, store, ring, scope, row).await)
        } else {
            None
        };
        let (all_bots, bot_ids) = choices
            .get(&row.id)
            .cloned()
            .unwrap_or((true, Vec::new()));
        out.push(VaultItemView {
            id: row.id.clone(),
            name: row.name.clone(),
            origin: row.origin.clone(),
            auth: row.auth.clone(),
            title: vault_item_title(row, preview.as_ref()),
            note: row.note.clone(),
            policy: row.policy.clone(),
            also_on: row.also_on.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            all_bots,
            bot_ids,
            preview,
        });
    }
    Ok(out)
}

/// The owner's metadata rows (TS `listBotSecretMetadata`).
pub async fn list_bot_secret_metadata(
    conn: &mut sqlx::PgConnection,
    scope: &BotSecretScope,
) -> Result<Vec<VaultRow>> {
    vault_rows(conn, scope).await
}

/// The title an item shows (TS `vaultItemTitle`).
pub fn vault_item_title(row: &VaultRow, preview: Option<&VaultPreview>) -> String {
    if !row.title.is_empty() {
        return row.title.clone();
    }
    if let Some(preview) = preview {
        if let Some(card) = &preview.card {
            return card_title(&card.brand, &card.last4);
        }
        if let Some(contact) = &preview.contact
            && let Some(name) = &contact.name
            && !name.is_empty()
        {
            return name.clone();
        }
    }
    host_of(&row.origin).unwrap_or_else(|| row.name.clone())
}

fn host_of(origin: &str) -> Option<String> {
    let (_, rest) = origin.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()?;
    if host.is_empty() {
        return None;
    }
    Some(host.strip_prefix("www.").unwrap_or(host).to_string())
}

/// The title a new item shows when its owner gives none,
/// read from the value being saved (TS
/// `defaultVaultItemTitle`); empty when unreadable.
pub fn default_vault_item_title(destination: &BotSecretDestination, plaintext: &str) -> String {
    let canonical = super::save::canonical_secret_value(destination, plaintext)
        .unwrap_or_else(|_| plaintext.to_string());
    let mut preview = VaultPreview::default();
    match destination.auth.type_str() {
        "card" => {
            if let Ok(card) = decode_card_secret(&canonical) {
                preview.card = Some(card_summary(&card));
            }
        }
        "contact" => {
            if let Ok(contact) = decode_contact_secret(&canonical) {
                preview.contact = Some(contact);
            }
        }
        _ => {}
    }
    let row = VaultRow {
        id: String::new(),
        user_id: String::new(),
        space_id: None,
        name: String::new(),
        origin: destination.origin.clone(),
        auth: Value::Null,
        ciphertext: String::new(),
        title: String::new(),
        note: String::new(),
        policy: String::new(),
        also_on: Vec::new(),
        codes_stopped_at: None,
        created_at: chrono::NaiveDateTime::default(),
        updated_at: chrono::NaiveDateTime::default(),
    };
    vault_item_title(&row, Some(&preview))
}

/// A free handle for a new item (TS `newVaultItemName`).
pub async fn new_vault_item_name(
    conn: &mut sqlx::PgConnection,
    scope: &BotSecretScope,
    base: &str,
    kind: &str,
) -> Result<String> {
    let slug = slugify(base);
    let stem = if slug.is_empty() { kind.to_string() } else { slug };
    let vault = vault_fields(conn, scope).await?;
    let taken: Vec<String> = {
        let mut query = sqlx::QueryBuilder::new("SELECT name FROM vault_credentials WHERE \"userId\" = ");
        query.push_bind(vault.user_id.clone());
        match &vault.space_id {
            Some(space_id) => {
                query.push(r#" AND "spaceId" = "#).push_bind(space_id.clone());
            }
            None => {
                query.push(r#" AND "spaceId" IS NULL"#);
            }
        }
        query
            .push(" AND name LIKE ")
            .push_bind(format!("{stem}%"));
        let rows = query.build().fetch_all(&mut *conn).await?;
        use sqlx::Row;
        rows.iter()
            .map(|row| row.try_get::<String, _>("name"))
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    if !taken.contains(&stem) {
        return Ok(stem);
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{stem}-{suffix}");
        if !taken.contains(&candidate) {
            return Ok(candidate);
        }
        suffix += 1;
    }
}

fn slugify(base: &str) -> String {
    // TS `newVaultItemName`: NFKD, lower case, every run
    // of characters outside a-z0-9 becomes one dash,
    // leading non-letters and one trailing dash go, at
    // most 56 characters (all ASCII by then).
    use unicode_normalization::UnicodeNormalization;
    let lowered: String = base.nfkd().collect::<String>().to_lowercase();
    let mut out = String::new();
    let mut pending_sep = false;
    for c in lowered.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_sep && !out.is_empty() {
                out.push('-');
            }
            pending_sep = false;
            out.push(c);
        } else {
            pending_sep = true;
        }
    }
    let trimmed = out
        .trim_start_matches(|c: char| !c.is_ascii_alphabetic())
        .trim_end_matches('-');
    trimmed.chars().take(56).collect()
}

pub struct RelabelInput {
    pub title: Option<String>,
    pub note: Option<String>,
    pub policy: Option<VaultPolicy>,
    pub bots: Option<VaultItemBots>,
    pub also_on: Option<Vec<String>>,
}

/// Change only what people call an item (TS
/// `relabelVaultItem`).
pub async fn relabel_vault_item(
    pool: &PgPool,
    scope: &BotSecretScope,
    name: &str,
    labels: RelabelInput,
) -> Result<bool> {
    let mut conn = pool.acquire().await?;
    assert_vault_in_use(&mut conn, scope).await?;
    let mut tx = crate::system_tx::begin(
        pool,
        "relabel a vault item",
        crate::system_tx::Isolation::ReadCommitted,
    )
    .await?;
    lock_vault(&mut tx, scope).await?;
    assert_vault_in_use(&mut tx, scope).await?;
    let Some(row) = find_row_by_name(&mut tx, scope, name).await? else {
        tx.rollback().await?;
        return Ok(false);
    };
    let policy = policy_field(&row.auth, labels.policy)?;
    let also_on = also_on_field(&row.auth, &row.origin, labels.also_on.as_deref())?;
    sqlx::query(
        r#"UPDATE vault_credentials SET
           title = COALESCE($1, title), note = COALESCE($2, note),
           policy = COALESCE($3, policy), "alsoOn" = COALESCE($4, "alsoOn"),
           "updatedAt" = now()
           WHERE id = $5"#,
    )
    .bind(labels.title.as_deref())
    .bind(labels.note.as_deref())
    .bind(policy.map(|p| match p {
        VaultPolicy::Allow => "allow",
        VaultPolicy::Off => "off",
        VaultPolicy::Ask => "ask",
    }))
    .bind(also_on)
    .bind(&row.id)
    .execute(&mut *tx)
    .await?;
    save_item_bots(&mut tx, scope, &row.id, labels.bots.as_ref()).await?;
    tx.commit().await?;
    Ok(true)
}

pub async fn vault_item_id(
    conn: &mut sqlx::PgConnection,
    scope: &BotSecretScope,
    name: &str,
) -> Result<Option<String>> {
    Ok(find_row_by_name(conn, scope, name).await?.map(|row| row.id))
}

/// A saved value for its owner to read (TS
/// `revealBotSecret`).
pub enum Revealed {
    Login(LoginSecretValue),
    Card(CardSecretValue),
    Value(String),
}

pub async fn reveal_bot_secret(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    name: &str,
) -> Result<Option<Revealed>> {
    let mut conn = pool.acquire().await?;
    let Some(row) = find_row_by_name(&mut conn, scope, name).await? else {
        return Ok(None);
    };
    let plaintext = open_vault_value(pool, store, ring, scope, &row)
        .await?
        .map(|text| text.into_string())
        .ok_or_else(|| VaultError::Refused(CREDENTIAL_NOT_SAVED.to_string()))?;
    Ok(Some(match auth_type(&row.auth) {
        Some(auth) if auth.type_str() == "login" => Revealed::Login(
            decode_login_secret(&plaintext)
                .map_err(|_| VaultError::Refused(CREDENTIAL_NOT_SAVED.to_string()))?,
        ),
        Some(auth) if auth.type_str() == "card" => Revealed::Card(
            decode_card_secret(&plaintext)
                .map_err(|_| VaultError::Refused(CREDENTIAL_NOT_SAVED.to_string()))?,
        ),
        _ => Revealed::Value(plaintext),
    }))
}

/// Remove an item (TS `forgetBotSecret`).
pub async fn forget_bot_secret(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    scope: &BotSecretScope,
    name: &str,
) -> Result<bool> {
    let mut tx: Transaction<'_, Postgres> = crate::system_tx::begin(
        pool,
        "remove a vault item",
        crate::system_tx::Isolation::ReadCommitted,
    )
    .await?;
    lock_vault(&mut tx, scope).await?;
    if hidden_from_bot(&mut tx, scope, name).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    let vault = vault_fields(&mut tx, scope).await?;
    let dropped: Option<(String, String)> = {
        let found = find_row_by_name(&mut tx, scope, name).await?;
        found.map(|row| (row.id, row.ciphertext))
    };
    let removed = match &vault.space_id {
        Some(space_id) => {
            sqlx::query(
                r#"DELETE FROM vault_credentials WHERE "userId" = $1 AND "spaceId" = $2 AND name = $3"#,
            )
            .bind(&vault.user_id)
            .bind(space_id)
            .bind(name)
            .execute(&mut *tx)
            .await?
            .rows_affected()
        }
        None => {
            sqlx::query(
                r#"DELETE FROM vault_credentials WHERE "userId" = $1 AND "spaceId" IS NULL AND name = $2"#,
            )
            .bind(&vault.user_id)
            .bind(name)
            .execute(&mut *tx)
            .await?
            .rows_affected()
        }
    };
    let mut dropped_cleanup: Option<Cleanup> = None;
    if removed > 0
        && let Some((id, reference)) = dropped
    {
        let cleanup = Cleanup {
            kind: CleanupKind::SecretRow,
            record_id: id,
            reference,
        };
        record_in(&mut tx, store, &cleanup).await?;
        dropped_cleanup = Some(cleanup);
    }
    tx.commit().await?;
    if let Some(cleanup) = dropped_cleanup {
        finish(pool, store, &cleanup).await;
    }
    Ok(removed > 0)
}

pub fn same_destination_value(
    left: &BotSecretDestination,
    right: &BotSecretDestination,
) -> bool {
    same_destination(left, right)
}

pub fn metadata_json(row: &VaultRow) -> Value {
    json!({
        "id": row.id,
        "name": row.name,
        "origin": row.origin,
        "auth": row.auth,
        "createdAt": row.created_at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        "updatedAt": row.updated_at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    })
}
