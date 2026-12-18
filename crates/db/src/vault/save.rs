//! Saving an item (TS `vault-save.ts`): prepare outside
//! the transaction (sealing is slow), then store under
//! the lock with every check re-read. A save the vault
//! changed under retries whole; the value written ahead
//! is cleaned up when its transaction is not.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::bots_credentials::parse_external_login_reference;
use rakazo_contracts::bots_secrets::{
    AUTHENTICATOR_KEY_UNREADABLE, BotSecretAuth, BotSecretDestination, LoginSecretValue,
    VaultPolicy, decode_card_secret, decode_contact_secret, decode_login_secret,
    encode_card_secret, encode_contact_secret, encode_login_secret, is_siteless_auth,
    validate_destination,
};
use rakazo_contracts::spaces::SettingsScope;

use crate::leases::HeldLease;
use crate::secrets::cleanup::{finish, record_in, saved_in};
use crate::secrets::{Cleanup, CleanupKind};
use crate::secrets::store::SecretStore;
use crate::settings_scope::SpaceSetting;

use super::access::{
    VaultFields, VaultItemBots, VaultRow, assert_vault_in_use, auth_type, also_on_field,
    find_row_by_name, hidden_answer, hidden_from_bot, lock_vault, policy_field, save_item_bots,
    vault_fields,
};
use super::commands::find_command_variable_conflict;
use super::values::seal_vault_value;
use super::{
    BotSecretScope, Result, SAVED_LOGIN_UNREADABLE, UNSUPPORTED_ACCESS, VAULT_CHANGED,
    VaultError,
};

pub const UNUSABLE_CREDENTIAL: &str = "Credential cannot be used with this authentication method";

/// Everything a save needs besides the pool.
pub struct SaveDeps {
    pub store: Arc<SecretStore>,
    pub ring: Option<Arc<ContentKeyRing>>,
}

/// `encodeURIComponent` fails only on unpaired surrogates;
/// Rust strings cannot hold those, so any text encodes
/// (TS `percentEncoded`).
pub fn percent_encoded(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*'
            | b'\'' | b'(' | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    Some(out)
}

/// The header pair a bearer/basic/header login sends
/// (TS `credentialHeader`): other kinds are unusable, and
/// the value must survive as a header unchanged.
pub fn credential_header(
    destination: &BotSecretDestination,
    plaintext: &str,
) -> Result<(String, String)> {
    let (name, value) = match &destination.auth {
        BotSecretAuth::Bearer => (
            "Authorization".to_string(),
            format!("Bearer {plaintext}"),
        ),
        BotSecretAuth::Basic { username } => {
            let raw = format!("{username}:{plaintext}");
            (
                "Authorization".to_string(),
                format!("Basic {}", b64_encode(raw.as_bytes())),
            )
        }
        BotSecretAuth::Header { name } => (name.clone(), plaintext.to_string()),
        _ => {
            return Err(VaultError::Refused(UNUSABLE_CREDENTIAL.to_string()));
        }
    };
    if !valid_header_name(&name) || !valid_header_value(&value) {
        return Err(VaultError::Refused(UNUSABLE_CREDENTIAL.to_string()));
    }
    Ok((name, value))
}

pub(crate) fn b64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.len();
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if n > 1 { TABLE[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if n > 2 { TABLE[(b[2] & 63) as usize] as char } else { '=' });
    }
    out
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^'
                        | b'_' | b'`' | b'|' | b'~'
                )
        })
}

fn valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (0x20..0x7f).contains(&byte) || byte >= 0x80)
}

/// Normalize a destination (TS `normalizeSecretDestination`):
/// validate, then strip any path to the bare origin.
pub fn normalize_destination(
    destination: &BotSecretDestination,
) -> Result<BotSecretDestination> {
    let allow_private = std::env::var("RAKAZO_SECRETS_ALLOW_PRIVATE_HTTP").as_deref() == Ok("1");
    validate_destination(destination, allow_private).map_err(|detail| {
        VaultError::Refused(format!("Invalid credential destination — {detail}"))
    })?;
    if is_siteless_auth(&destination.auth) {
        return Ok(destination.clone());
    }
    let mut normalized = destination.clone();
    if let Some((scheme, rest)) = destination.origin.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        normalized.origin = format!("{scheme}://{authority}");
    }
    Ok(normalized)
}

pub fn same_destination(
    left: &BotSecretDestination,
    right: &BotSecretDestination,
) -> bool {
    left.name == right.name
        && left.origin == right.origin
        && serde_json::to_string(&left.auth).ok() == serde_json::to_string(&right.auth).ok()
}

/// The value as it is saved (TS `canonicalSecretValue`).
pub fn canonical_secret_value(
    destination: &BotSecretDestination,
    plaintext: &str,
) -> std::result::Result<String, String> {
    match destination.auth.type_str() {
        "login" => {
            let login = decode_login_secret(plaintext).map_err(|_| {
                if plaintext.contains("otp") {
                    AUTHENTICATOR_KEY_UNREADABLE.to_string()
                } else {
                    "A website login needs a label and a value for every field".to_string()
                }
            })?;
            Ok(encode_login_secret(&login))
        }
        "card" => {
            let parsed: serde_json::Value = serde_json::from_str(plaintext)
                .map_err(|_| "Invalid card".to_string())?;
            let card = decode_card_secret(&encode_card_secret_value(&parsed)?)
                .map_err(|_| "Invalid card".to_string())?;
            Ok(encode_card_secret(&card))
        }
        "contact" => {
            let parsed: serde_json::Value = serde_json::from_str(plaintext)
                .map_err(|_| "Invalid contact".to_string())?;
            let contact = decode_contact_secret(&encode_contact_secret_value(&parsed)?)
                .map_err(|_| "Invalid contact".to_string())?;
            Ok(encode_contact_secret(&contact))
        }
        _ => Ok(plaintext.to_string()),
    }
}

fn encode_card_secret_value(parsed: &serde_json::Value) -> std::result::Result<String, String> {
    // Re-encode through the contract coder from the given
    // JSON shape (decode then encode normalizes).
    let card: rakazo_contracts::bots_secrets::CardSecretValue =
        serde_json::from_value(parsed.clone()).map_err(|_| "Invalid card".to_string())?;
    Ok(encode_card_secret(&card))
}

fn encode_contact_secret_value(parsed: &serde_json::Value) -> std::result::Result<String, String> {
    let contact: rakazo_contracts::bots_secrets::ContactFields =
        serde_json::from_value(parsed.clone()).map_err(|_| "Invalid contact".to_string())?;
    Ok(encode_contact_secret(&contact))
}

pub fn can_replace_login_site(
    saved: &BotSecretDestination,
    destination: &BotSecretDestination,
) -> bool {
    saved.auth.type_str() == "login"
        && destination.origin.starts_with("https://")
        && {
            let mut moved = saved.clone();
            moved.origin = destination.origin.clone();
            same_destination(&moved, destination)
        }
}

fn login_username(plaintext: &str) -> Result<String> {
    let login = decode_login_secret(plaintext)
        .map_err(|_| VaultError::Refused("A website login needs a label and a value for every field".to_string()))?;
    Ok(login
        .fields
        .iter()
        .find(|field| !field.hidden)
        .map(|field| field.value.clone())
        .unwrap_or_default())
}

fn vault_login_key_text(origin: &str, username: &str) -> String {
    serde_json::to_string(&vec![origin.to_string(), username.trim().to_string()])
        .expect("two strings serialize")
}

/// Input to one save (TS `prepareBotSecret` options).
pub struct PrepareInput {
    pub scope: BotSecretScope,
    pub destination: BotSecretDestination,
    pub plaintext: String,
    pub create_only: bool,
    pub unchanged: Option<(String, String)>,
    pub replaces: Option<String>,
    pub title: Option<String>,
    pub note: Option<String>,
    pub policy: Option<VaultPolicy>,
    pub also_on: Option<Vec<String>>,
    pub bots: Option<VaultItemBots>,
    pub new_login_only: Option<Arc<Mutex<HashMap<String, String>>>>,
    pub expected_default_vault: Option<SettingsScope>,
    pub credential_provider: bool,
}

struct StoreData {
    destination: BotSecretDestination,
    vault: VaultFields,
    existing: Option<VaultRow>,
    plaintext: String,
    title: Option<String>,
    note: Option<String>,
    policy: Option<VaultPolicy>,
    sites: Option<Vec<String>>,
    also_on_input: Option<Vec<String>>,
    bots: Option<VaultItemBots>,
    new_login_only: Option<Arc<Mutex<HashMap<String, String>>>>,
    expected_default_vault: Option<SettingsScope>,
    bot_moves: bool,
    keeps_key: bool,
    create_only: bool,
    unchanged: Option<(String, String)>,
    replaces: Option<String>,
}

/// A prepared save, ready to store under the lock.
pub struct PreparedBotSecret {
    id: String,
    ciphertext: String,
    data: Option<Box<StoreData>>,
}

impl PreparedBotSecret {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn ciphertext(&self) -> &str {
        &self.ciphertext
    }
}

fn random_record_id() -> String {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).expect("system random");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn refused(text: &str) -> VaultError {
    VaultError::Refused(text.to_string())
}

/// The destination a saved row describes (TS
/// `normalizeSecretDestination(row)` inside prepare).
fn row_destination(row: &VaultRow) -> Result<BotSecretDestination> {
    let auth: BotSecretAuth = serde_json::from_value(row.auth.clone())
        .map_err(|_| VaultError::Database("vault row has a damaged auth".to_string()))?;
    normalize_destination(&BotSecretDestination {
        name: row.name.clone(),
        origin: row.origin.clone(),
        auth,
    })
}

fn validate_save(
    row: Option<&VaultRow>,
    destination: &BotSecretDestination,
    count: i64,
    create_only: bool,
    unchanged: &Option<(String, String)>,
    replaces: &Option<String>,
) -> Result<()> {
    if row.is_some() && create_only {
        return Err(VaultError::AlreadySaved);
    }
    if let Some((unchanged_id, unchanged_ciphertext)) = unchanged {
        let matches_row = row
            .is_some_and(|row| &row.id == unchanged_id && &row.ciphertext == unchanged_ciphertext);
        if !matches_row {
            return Err(VaultError::AlreadySaved);
        }
    }
    if let Some(row) = row {
        let saved = row_destination(row)?;
        let replaces_this = replaces.as_deref() == Some(row.id.as_str())
            && can_replace_login_site(&saved, destination);
        if !same_destination(&saved, destination) && !replaces_this {
            return Err(refused(
                "Remove the existing credential before changing its destination",
            ));
        }
    }
    if row.is_none() && count >= rakazo_contracts::bots_secrets::VAULT_ITEM_LIMIT as i64 {
        return Err(VaultError::Full);
    }
    Ok(())
}

async fn vault_count(conn: &mut PgConnection, vault: &VaultFields) -> Result<i64> {
    let count: i64 = match &vault.space_id {
        Some(space_id) => {
            sqlx::query_scalar(
                r#"SELECT COUNT(*) FROM vault_credentials WHERE "userId" = $1 AND "spaceId" = $2"#,
            )
            .bind(&vault.user_id)
            .bind(space_id)
            .fetch_one(&mut *conn)
            .await?
        }
        None => {
            sqlx::query_scalar(
                r#"SELECT COUNT(*) FROM vault_credentials WHERE "userId" = $1 AND "spaceId" IS NULL"#,
            )
            .bind(&vault.user_id)
            .fetch_one(&mut *conn)
            .await?
        }
    };
    Ok(count)
}

async fn load_saved_value(
    pool: &PgPool,
    deps: &SaveDeps,
    scope: &BotSecretScope,
    row: &VaultRow,
) -> Result<Option<String>> {
    match super::values::open_vault_value(pool, &deps.store, deps.ring.as_ref(), scope, row).await
    {
        Ok(Some(text)) => Ok(Some(text.into_string())),
        Ok(None) => Ok(None),
        Err(_) => Err(VaultError::Retry(SAVED_LOGIN_UNREADABLE.to_string())),
    }
}

async fn saved_login_key(
    pool: &PgPool,
    deps: &SaveDeps,
    scope: &BotSecretScope,
    row: Option<&VaultRow>,
) -> Result<Option<String>> {
    let Some(row) = row else {
        return Ok(None);
    };
    if auth_type(&row.auth).map(|a| a.type_str()) != Some("login") {
        return Ok(None);
    }
    let Some(plaintext) = load_saved_value(pool, deps, scope, row).await? else {
        return Ok(None);
    };
    Ok(decode_login_secret(&plaintext)
        .ok()
        .and_then(|login| login.otp))
}

/// Whether a login for this site and username is already
/// saved (TS `loginSaved`).
#[allow(clippy::too_many_arguments)]
async fn login_saved(
    pool: &PgPool,
    deps: &SaveDeps,
    scope: &BotSecretScope,
    conn: &mut PgConnection,
    vault: &VaultFields,
    destination: &BotSecretDestination,
    plaintext: &str,
    usernames: &Arc<Mutex<HashMap<String, String>>>,
) -> Result<bool> {
    if destination.auth.type_str() != "login" {
        return Ok(false);
    }
    let login = vault_login_key_text(&destination.origin, &login_username(plaintext)?);
    let rows: Vec<VaultRow> = {
        let mut query = sqlx::QueryBuilder::new(
            "SELECT id, \"userId\", \"spaceId\", name, origin, auth, ciphertext, title, note, policy, \"alsoOn\", \"codesStoppedAt\", \"createdAt\", \"updatedAt\"
             FROM vault_credentials WHERE \"userId\" = ",
        );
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
            .push(r#" AND (origin = "#)
            .push_bind(destination.origin.clone())
            .push(r#" OR "alsoOn" @> ARRAY["#)
            .push_bind(destination.origin.clone())
            .push("]) AND auth->>'type' = 'login'");
        let rows = query.build().fetch_all(&mut *conn).await?;
        rows.iter().map(super::access::row_from_pg).collect::<Result<Vec<_>>>()?
    };
    for row in &rows {
        let key = format!("{}:{}", row.id, row.ciphertext);
        let saved = {
            let guard = usernames.lock().expect("usernames lock");
            guard.get(&key).cloned()
        };
        let saved = match saved {
            Some(saved) => saved,
            None => {
                let Some(opened) = load_saved_value(pool, deps, scope, row).await? else {
                    continue;
                };
                let Ok(username) = login_username(&opened) else {
                    continue;
                };
                usernames
                    .lock()
                    .expect("usernames lock")
                    .insert(key, username.clone());
                username
            }
        };
        if vault_login_key_text(&destination.origin, &saved) == login {
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn prepare_bot_secret(
    pool: &PgPool,
    deps: &SaveDeps,
    input: PrepareInput,
) -> Result<PreparedBotSecret> {
    let PrepareInput {
        scope,
        destination: raw_destination,
        plaintext: raw_plaintext,
        create_only,
        unchanged,
        replaces,
        title,
        note,
        policy: policy_input,
        also_on,
        bots,
        new_login_only,
        expected_default_vault,
        credential_provider,
    } = input;
    if raw_plaintext.encode_utf16().count() == 0
        || raw_plaintext.encode_utf16().count() > 16_384
    {
        return Err(refused("Invalid credential length"));
    }
    let destination = normalize_destination(&raw_destination)?;
    let policy = policy_field(&serde_json::to_value(&destination.auth).unwrap_or(Value::Null), policy_input)?;
    if scope.bot_id.is_some() && also_on.is_some() {
        return Err(refused(UNSUPPORTED_ACCESS));
    }
    let sites = also_on_field(
        &serde_json::to_value(&destination.auth).unwrap_or(Value::Null),
        &destination.origin,
        also_on.as_deref(),
    )?;
    let mut plaintext = raw_plaintext.clone();
    match destination.auth.type_str() {
        "login" | "card" | "contact" => {
            plaintext = if credential_provider {
                canonical_provider_login_value(&plaintext)?
            } else {
                canonical_secret_value(&destination, &plaintext).map_err(VaultError::Refused)?
            };
        }
        "command" => {
            if plaintext.contains('\0') || percent_encoded(&plaintext).is_none() {
                return Err(refused(UNUSABLE_CREDENTIAL));
            }
        }
        _ => {
            credential_header(&destination, &plaintext)?;
        }
    }

    let mut conn = pool.acquire().await?;
    assert_vault_in_use(&mut conn, &scope).await?;
    let vault = vault_fields(&mut conn, &scope).await?;
    let existing = find_row_by_name(&mut conn, &scope, &destination.name).await?;
    let bot_moves = |row: Option<&VaultRow>| -> bool {
        scope.bot_id.is_some()
            && row.is_some_and(|row| {
                row_destination(row).is_ok_and(|saved| saved.origin != destination.origin)
            })
    };
    let raw_has_otp = serde_json::from_str::<Value>(&raw_plaintext)
        .ok()
        .and_then(|value| value.as_object().map(|map| map.contains_key("otp")))
        .unwrap_or(false);
    let keeps_key = destination.auth.type_str() == "login"
        && !credential_provider
        && existing.is_some()
        && !bot_moves(existing.as_ref())
        && !raw_has_otp;
    if destination.auth.type_str() == "login"
        && !credential_provider
        && bot_moves(existing.as_ref())
    {
        let login = decode_login_secret(&plaintext).map_err(VaultError::Refused)?;
        plaintext = encode_login_secret(&LoginSecretValue {
            fields: login.fields,
            otp: None,
        });
    }
    let count = vault_count(&mut conn, &vault).await?;
    validate_save(existing.as_ref(), &destination, count, create_only, &unchanged, &replaces)?;
    if let Some(existing_row) = &existing
        && hidden_from_bot(&mut conn, &scope, &destination.name).await?
    {
        return Err(refused(&hidden_answer(Some(&existing_row.policy))));
    }
    if let Some(usernames) = &new_login_only
        && login_saved(pool, deps, &scope, &mut conn, &vault, &destination, &plaintext, usernames)
            .await?
    {
        return Err(VaultError::LoginAlreadySaved);
    }
    validate_save(existing.as_ref(), &destination, count, create_only, &unchanged, &replaces)?;
    if let Some(existing_row) = &existing {
        refuse_provider_login_overwrite(
            existing_row,
            credential_provider,
            load_saved_value(pool, deps, &scope, existing_row).await?,
        )
        .await?;
    }
    if keeps_key
        && let Some(otp) = saved_login_key(pool, deps, &scope, existing.as_ref()).await?
        && !otp.is_empty()
    {
        let mut login = decode_login_secret(&plaintext).map_err(VaultError::Refused)?;
        login.otp = Some(otp);
        plaintext = encode_login_secret(&login);
    }
    let id = existing
        .as_ref()
        .map(|row| row.id.clone())
        .unwrap_or_else(random_record_id);
    let ciphertext = seal_vault_value(
        pool,
        &deps.store,
        deps.ring.as_deref(),
        &scope,
        vault.space_id.as_deref(),
        &id,
        &plaintext,
    )
    .await?;
    let data = StoreData {
        destination: destination.clone(),
        vault: vault.clone(),
        existing: existing.clone(),
        plaintext,
        title,
        note,
        policy,
        sites,
        also_on_input: also_on,
        bots,
        new_login_only,
        expected_default_vault,
        bot_moves: bot_moves(existing.as_ref()),
        keeps_key,
        create_only,
        unchanged,
        replaces,
    };
    Ok(PreparedBotSecret {
        id,
        ciphertext,
        data: Some(Box::new(data)),
    })
}

async fn refuse_provider_login_overwrite(
    existing: &VaultRow,
    from_provider: bool,
    existing_value: Option<String>,
) -> Result<()> {
    let _ = existing_value;
    let is_provider = auth_type(&existing.auth).map(|a| a.type_str()) == Some("login")
        && existing_value
            .as_deref()
            .is_some_and(|text| parse_external_login_reference(text).is_some());
    if is_provider && !from_provider {
        return Err(VaultError::Refused(
            "This login fills from a credential provider. Change it in its settings.".to_string(),
        ));
    }
    if !is_provider && from_provider {
        return Err(VaultError::Refused(
            "A credential with this name already exists.".to_string(),
        ));
    }
    Ok(())
}

fn canonical_provider_login_value(plaintext: &str) -> Result<String> {
    // V1: the provider route only saves a reference;
    // anything else is refused as an invalid login.
    let reference = rakazo_contracts::bots_credentials::parse_external_login_reference(plaintext)
        .ok_or_else(|| VaultError::Refused("Invalid login".to_string()))?;
    Ok(rakazo_contracts::bots_credentials::encode_external_login_reference(&reference))
}

impl PreparedBotSecret {
    async fn store(
        &self,
        pool: &PgPool,
        deps: &SaveDeps,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        scope: &BotSecretScope,
    ) -> Result<String> {
        let Some(data) = &self.data else {
            return Ok(self.id.clone());
        };
        lock_vault(tx, scope).await?;
        if let Some(expected) = data.expected_default_vault {
            let actual = crate::settings_scope::settings_target(
                tx,
                &scope.space_id,
                &scope.user_id,
                SpaceSetting::Credentials,
                None,
            )
            .await?;
            if actual != expected {
                return Err(VaultError::Retry(VAULT_CHANGED.to_string()));
            }
        }
        if let Some(existing) = &data.existing {
            sqlx::query("SELECT id FROM vault_credentials WHERE id = $1 FOR UPDATE")
                .bind(&existing.id)
                .execute(&mut **tx)
                .await?;
        }
        assert_vault_in_use(tx, scope).await?;
        let current = find_row_by_name(tx, scope, &data.destination.name).await?;
        if hidden_from_bot(tx, scope, &data.destination.name).await? {
            return Err(refused(&hidden_answer(
                current.as_ref().map(|row| row.policy.as_str()),
            )));
        }
        let now_vault = vault_fields(tx, scope).await?;
        if now_vault != data.vault {
            return Err(VaultError::ConflictRetry(VAULT_CHANGED.to_string()));
        }
        if let Some(usernames) = &data.new_login_only
            && login_saved(
                pool,
                deps,
                scope,
                tx,
                &data.vault,
                &data.destination,
                &data.plaintext,
                usernames,
            )
            .await?
        {
            return Err(VaultError::LoginAlreadySaved);
        }
        validate_save(
            current.as_ref(),
            &data.destination,
            vault_count(tx, &data.vault).await?,
            data.create_only,
            &data.unchanged,
            &data.replaces,
        )?;
        if let Some(conflict) = find_command_variable_conflict(tx, scope, &data.destination).await?
        {
            return Err(refused(&format!(
                "Invalid credential destination — name: {conflict} is already exported as ${}",
                rakazo_contracts::bots_secrets::command_variable_name(&data.destination.name)
            )));
        }
        let key_drifted = match (&current, &data.existing) {
            (Some(current), Some(existing)) => {
                current.id != existing.id
                    || (data.keeps_key && current.ciphertext != existing.ciphertext)
                    || rakazo_auth::content_crypto::ciphertext_key_id(&current.ciphertext)
                        != rakazo_auth::content_crypto::ciphertext_key_id(&existing.ciphertext)
            }
            (Some(_), None) => true,
            _ => false,
        };
        if key_drifted {
            return Err(VaultError::ConflictRetry(
                "Credential changed while saving; retry".to_string(),
            ));
        }
        // The dropped value's backup is recorded in this
        // transaction before it stops being held.
        if let Some(current_row) = &current
            && current_row.ciphertext != self.ciphertext
        {
            record_in(
                tx,
                &deps.store,
                &Cleanup {
                    kind: CleanupKind::SecretRow,
                    record_id: current_row.id.clone(),
                    reference: current_row.ciphertext.clone(),
                },
            )
            .await?;
        }
        let mut set_title: Option<String> = data.title.clone();
        let mut set_note: Option<String> = data.note.clone();
        let mut set_policy: Option<VaultPolicy> = data.policy;
        let mut set_also_on: Option<Vec<String>> = data.sites.clone();
        let mut clear_codes = false;
        if let Some(current_row) = &current {
            if current_row.codes_stopped_at.is_some() && scope.bot_id.is_none() {
                clear_codes = true;
            }
            if set_title.is_none() {
                set_title = Some(current_row.title.clone());
            }
            if set_note.is_none() {
                set_note = Some(current_row.note.clone());
            }
            if set_policy.is_none() {
                set_policy = match current_row.policy.as_str() {
                    "off" => Some(VaultPolicy::Off),
                    "ask" => Some(VaultPolicy::Ask),
                    _ => Some(VaultPolicy::Allow),
                };
            }
            if data.bot_moves {
                set_also_on = Some(Vec::new());
            } else if data.also_on_input.is_none()
                && set_also_on.is_none()
                && current_row.also_on.contains(&data.destination.origin)
            {
                set_also_on = Some(
                    current_row
                        .also_on
                        .iter()
                        .filter(|site| *site != &data.destination.origin)
                        .cloned()
                        .collect(),
                );
            }
        }
        let policy_text = set_policy.map(policy_str).unwrap_or_else(|| "allow".to_string());
        if let Some(current_row) = &current {
            sqlx::query(
                r#"UPDATE vault_credentials SET origin = $1, ciphertext = $2, title = $3,
                   note = $4, policy = $5, "alsoOn" = $6,
                   "codesStoppedAt" = CASE WHEN $7 THEN NULL ELSE "codesStoppedAt" END,
                   "updatedAt" = now()
                   WHERE id = $8"#,
            )
            .bind(&data.destination.origin)
            .bind(&self.ciphertext)
            .bind(set_title.unwrap_or_default())
            .bind(set_note.unwrap_or_default())
            .bind(&policy_text)
            .bind(set_also_on.unwrap_or_default())
            .bind(clear_codes)
            .bind(&current_row.id)
            .execute(&mut **tx)
            .await?;
        } else {
            sqlx::query(
                r#"INSERT INTO vault_credentials
                   (id, "userId", "spaceId", name, origin, auth, ciphertext, title, note, policy, "alsoOn", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, now())"#,
            )
            .bind(&self.id)
            .bind(&data.vault.user_id)
            .bind(&data.vault.space_id)
            .bind(&data.destination.name)
            .bind(&data.destination.origin)
            .bind(serde_json::to_value(&data.destination.auth).unwrap_or(Value::Null))
            .bind(&self.ciphertext)
            .bind(set_title.unwrap_or_default())
            .bind(set_note.unwrap_or_default())
            .bind(&policy_text)
            .bind(set_also_on.unwrap_or_default())
            .execute(&mut **tx)
            .await?;
        }
        save_item_bots(tx, scope, &self.id, data.bots.as_ref()).await?;
        if deps.store.remote_configured() {
            saved_in(tx, &deps.store, &self.ciphertext).await?;
        }
        if let Some(usernames) = &data.new_login_only
            && data.destination.auth.type_str() == "login"
        {
            usernames
                .lock()
                .expect("usernames lock")
                .insert(
                    format!("{}:{}", self.id, self.ciphertext),
                    login_username(&data.plaintext).unwrap_or_default(),
                );
        }
        Ok(self.id.clone())
    }
}

fn policy_str(policy: VaultPolicy) -> String {
    match policy {
        VaultPolicy::Allow => "allow".to_string(),
        VaultPolicy::Off => "off".to_string(),
        VaultPolicy::Ask => "ask".to_string(),
    }
}

/// Save under the lock, retrying whole on a transaction
/// conflict (TS `storeBotSecret`).
pub async fn store_bot_secret(
    pool: &PgPool,
    deps: &SaveDeps,
    input: PrepareInput,
    lease: Option<&HeldLease>,
) -> Result<String> {
    let scope = input.scope.clone();
    let mut attempt_number = 0;
    loop {
        attempt_number += 1;
        let prepared = prepare_bot_secret(pool, deps, input_rebuilt(&input)).await?;
        let written = prepared.ciphertext.clone();
        let written_id = prepared.id.clone();
        let mut tx = crate::system_tx::begin(
            pool,
            "save a vault item",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let outcome = async {
            if let Some(lease) = lease {
                crate::leases::assert_held(&mut tx, lease)
                    .await
                    .map_err(|error| VaultError::Database(error.to_string()))?;
            }
            prepared.store(pool, deps, &mut tx, &scope).await
        }
        .await;
        match outcome {
            Ok(id) => {
                tx.commit().await?;
                cleanup_after_save(pool, deps, &prepared).await;
                return Ok(id);
            }
            Err(error) => {
                let _ = tx.rollback().await;
                if error.is_conflict_retry() && attempt_number < 3 {
                    continue;
                }
                if deps.store.remote_configured() {
                    // The written value was never saved:
                    // its backup stands and the drop runs.
                    crate::secrets::cleanup::clean_up_unsaved(
                        pool,
                        &deps.store,
                        &Cleanup {
                            kind: CleanupKind::SecretTables,
                            record_id: written_id,
                            reference: written,
                        },
                    )
                    .await;
                }
                return Err(error);
            }
        }
    }
}

fn input_rebuilt(input: &PrepareInput) -> PrepareInput {
    PrepareInput {
        scope: input.scope.clone(),
        destination: input.destination.clone(),
        plaintext: input.plaintext.clone(),
        create_only: input.create_only,
        unchanged: input.unchanged.clone(),
        replaces: input.replaces.clone(),
        title: input.title.clone(),
        note: input.note.clone(),
        policy: input.policy,
        also_on: input.also_on.clone(),
        bots: input.bots.clone(),
        new_login_only: input.new_login_only.clone(),
        expected_default_vault: input.expected_default_vault,
        credential_provider: input.credential_provider,
    }
}

async fn cleanup_after_save(pool: &PgPool, deps: &SaveDeps, prepared: &PreparedBotSecret) {
    if !deps.store.remote_configured() {
        return;
    }
    if let Some(data) = &prepared.data {
        finish(
            pool,
            &deps.store,
            &Cleanup {
                kind: CleanupKind::SecretTables,
                record_id: prepared.id.clone(),
                reference: prepared.ciphertext.clone(),
            },
        )
        .await;
        if let Some(existing) = &data.existing
            && existing.ciphertext != prepared.ciphertext
        {
            finish(
                pool,
                &deps.store,
                &Cleanup {
                    kind: CleanupKind::SecretRow,
                    record_id: existing.id.clone(),
                    reference: existing.ciphertext.clone(),
                },
            )
            .await;
        }
    }
}
