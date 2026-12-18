//! Vault scoping, locks, and item choices (TS
//! `vault-access.ts`): which rows a call reads, the
//! write lock, the blocked-item hiding, and the per-Space
//! bot choices.

use serde_json::Value;
use sqlx::{PgConnection, PgPool, QueryBuilder};

use rakazo_contracts::bots_secrets::{BotSecretAuth, VaultPolicy};
use rakazo_contracts::spaces::SettingsScope;

use crate::settings_scope::{SpaceSetting, lock_space_settings, settings_target};

use super::{BotSecretScope, Result, UNSUPPORTED_ACCESS, VaultError};

pub const HIDDEN_ITEM: &str = super::HIDDEN_ITEM;
pub const UNKNOWN_BOTS: &str = "Choose from your bots in this Space";

/// Whether an item is limited in this Space, and to
/// which bots (TS `VaultItemBots`).
#[derive(Clone, Debug, Default)]
pub struct VaultItemBots {
    pub all_bots: Option<bool>,
    pub bot_ids: Option<Vec<String>>,
}

/// One item a bot was given, for the audit log (TS
/// `VaultItemUse`); never the value.
#[derive(Clone, Debug)]
pub struct VaultItemUse {
    pub id: String,
    pub name: String,
    pub space_id: Option<String>,
    pub kind: String,
}

/// The vault rows a call reads and writes (TS
/// `vaultFields`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultFields {
    pub user_id: String,
    pub space_id: Option<String>,
}

pub async fn vault_fields(
    conn: &mut PgConnection,
    scope: &BotSecretScope,
) -> Result<VaultFields> {
    let target = settings_target(
        conn,
        &scope.space_id,
        &scope.user_id,
        SpaceSetting::Credentials,
        scope.vault,
    )
    .await?;
    Ok(VaultFields {
        user_id: scope.user_id.clone(),
        space_id: (target == SettingsScope::Space).then(|| scope.space_id.clone()),
    })
}

pub async fn assert_vault_in_use(conn: &mut PgConnection, scope: &BotSecretScope) -> Result<()> {
    if scope.vault != Some(SettingsScope::Space) {
        return Ok(());
    }
    let target = settings_target(
        conn,
        &scope.space_id,
        &scope.user_id,
        SpaceSetting::Credentials,
        None,
    )
    .await?;
    if target != SettingsScope::Space {
        return Err(VaultError::SpaceVaultNotInUse);
    }
    Ok(())
}

/// Orders a vault write after any change of vault and
/// after every other write by the member (TS `lockVault`).
pub async fn lock_vault(tx: &mut PgConnection, scope: &BotSecretScope) -> Result<()> {
    let locked = lock_space_settings(tx, &scope.space_id, &scope.user_id).await?;
    if !locked {
        return Err(VaultError::Database(
            "Space membership not found".to_string(),
        ));
    }
    sqlx::query(r#"SELECT id FROM "user" WHERE id = $1 FOR UPDATE"#)
        .bind(&scope.user_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

const ROW_COLUMNS: &str = r#"id, "userId", "spaceId", name, origin, auth, ciphertext,
    title, note, policy, "alsoOn", "codesStoppedAt", "createdAt", "updatedAt""#;

/// One vault_credentials row.
#[derive(Clone, Debug)]
pub struct VaultRow {
    pub id: String,
    pub user_id: String,
    pub space_id: Option<String>,
    pub name: String,
    pub origin: String,
    pub auth: Value,
    pub ciphertext: String,
    pub title: String,
    pub note: String,
    pub policy: String,
    pub also_on: Vec<String>,
    pub codes_stopped_at: Option<chrono::NaiveDateTime>,
    pub created_at: chrono::NaiveDateTime,
    pub updated_at: chrono::NaiveDateTime,
}

impl VaultRow {
    pub fn use_ref(&self, kind: &str) -> VaultItemUse {
        VaultItemUse {
            id: self.id.clone(),
            name: self.name.clone(),
            space_id: self.space_id.clone(),
            kind: kind.to_string(),
        }
    }
}

pub fn row_from_pg(row: &sqlx::postgres::PgRow) -> Result<VaultRow> {
    use sqlx::Row;
    Ok(VaultRow {
        id: row.try_get("id").map_err(VaultError::from)?,
        user_id: row.try_get("userId").map_err(VaultError::from)?,
        space_id: row.try_get("spaceId").map_err(VaultError::from)?,
        name: row.try_get("name").map_err(VaultError::from)?,
        origin: row.try_get("origin").map_err(VaultError::from)?,
        auth: row.try_get("auth").map_err(VaultError::from)?,
        ciphertext: row.try_get("ciphertext").map_err(VaultError::from)?,
        title: row.try_get("title").map_err(VaultError::from)?,
        note: row.try_get("note").map_err(VaultError::from)?,
        policy: row.try_get("policy").map_err(VaultError::from)?,
        also_on: row.try_get("alsoOn").map_err(VaultError::from)?,
        codes_stopped_at: row.try_get("codesStoppedAt").map_err(VaultError::from)?,
        created_at: row.try_get("createdAt").map_err(VaultError::from)?,
        updated_at: row.try_get("updatedAt").map_err(VaultError::from)?,
    })
}

/// Push the vault's own rows (`userId` and the Space, or
/// no Space for the account vault) onto a query.
fn push_vault_where<'q>(
    query: &'q mut QueryBuilder<sqlx::Postgres>,
    vault: &VaultFields,
) -> &'q mut QueryBuilder<sqlx::Postgres> {
    query.push(r#""userId" = "#).push_bind(vault.user_id.clone());
    match &vault.space_id {
        Some(space_id) => {
            query.push(r#" AND "spaceId" = "#).push_bind(space_id.clone());
        }
        None => {
            query.push(r#" AND "spaceId" IS NULL"#);
        }
    }
    query
}

/// Find one row by name in the resolved vault (no
/// bot-usability filter).
pub async fn find_row_by_name(
    conn: &mut PgConnection,
    scope: &BotSecretScope,
    name: &str,
) -> Result<Option<VaultRow>> {
    let vault = vault_fields(conn, scope).await?;
    let mut query = QueryBuilder::new(format!(
        "SELECT {ROW_COLUMNS} FROM vault_credentials WHERE "
    ));
    push_vault_where(&mut query, &vault);
    query.push(" AND name = ").push_bind(name.to_string());
    query.push(" LIMIT 1");
    let row = query.build().fetch_optional(&mut *conn).await?;
    row.as_ref().map(row_from_pg).transpose()
}

/// Every row of the resolved vault, by name.
pub async fn vault_rows(
    conn: &mut PgConnection,
    scope: &BotSecretScope,
) -> Result<Vec<VaultRow>> {
    let vault = vault_fields(conn, scope).await?;
    let mut query = QueryBuilder::new(format!(
        "SELECT {ROW_COLUMNS} FROM vault_credentials WHERE "
    ));
    push_vault_where(&mut query, &vault);
    query.push(" ORDER BY name ASC");
    let rows = query.build().fetch_all(&mut *conn).await?;
    rows.iter().map(row_from_pg).collect()
}

/// Rows a bot in this scope may use (TS `usableVaultFields`
/// as a query): policy not off, and unlimited here or
/// chosen here. The owner (no bot) reads the whole vault.
pub async fn usable_vault_rows(
    conn: &mut PgConnection,
    scope: &BotSecretScope,
) -> Result<Vec<VaultRow>> {
    let vault = vault_fields(conn, scope).await?;
    let mut query = QueryBuilder::new(format!(
        "SELECT {ROW_COLUMNS} FROM vault_credentials WHERE "
    ));
    push_vault_where(&mut query, &vault);
    if let Some(bot_id) = &scope.bot_id {
        query
            .push(
                r#" AND policy <> 'off' AND (
                    NOT EXISTS (SELECT 1 FROM vault_credential_limits l
                        WHERE l."credentialId" = vault_credentials.id AND l."userId" = "#,
            )
            .push_bind(scope.user_id.clone())
            .push(r#" AND l."spaceId" = "#)
            .push_bind(scope.space_id.clone())
            .push(
                r#") OR EXISTS (SELECT 1 FROM vault_credential_bots b
                        WHERE b."credentialId" = vault_credentials.id AND b."userId" = "#,
            )
            .push_bind(scope.user_id.clone())
            .push(r#" AND b."spaceId" = "#)
            .push_bind(scope.space_id.clone())
            .push(r#" AND b."botId" = "#)
            .push_bind(bot_id.clone())
            .push("))");
    }
    query.push(" ORDER BY name ASC");
    let rows = query.build().fetch_all(&mut *conn).await?;
    rows.iter().map(row_from_pg).collect()
}

/// Whether a name is held by an item this bot may not use
/// (TS `hiddenFromBot`).
pub async fn hidden_from_bot(
    conn: &mut PgConnection,
    scope: &BotSecretScope,
    name: &str,
) -> Result<bool> {
    if scope.bot_id.is_none() {
        return Ok(false);
    }
    let all = find_row_by_name(conn, scope, name).await?;
    let Some(_) = all else {
        return Ok(false);
    };
    let usable = usable_vault_rows(conn, scope).await?;
    Ok(!usable.iter().any(|row| row.name == name))
}

/// What the person answering for a bot is told of an item
/// it can't use (TS `hiddenAnswer`).
pub fn hidden_answer(policy: Option<&str>) -> String {
    if policy == Some("off") {
        rakazo_contracts::bots_secrets::BLOCKED_ITEM_ANSWER.to_string()
    } else {
        rakazo_contracts::bots_secrets::UNCHOSEN_ITEM_ANSWER.to_string()
    }
}

pub fn auth_type(auth: &Value) -> Option<BotSecretAuth> {
    serde_json::from_value(auth.clone()).ok()
}

/// The policy column for a save (TS `policyField`): a
/// contact never carries one, and only a login may ask.
pub fn policy_field(
    auth: &Value,
    policy: Option<VaultPolicy>,
) -> Result<Option<VaultPolicy>> {
    let Some(policy) = policy else {
        return Ok(None);
    };
    let auth_type = auth_type(auth).map(|a| a.type_str());
    if auth_type == Some("contact") || (policy == VaultPolicy::Ask && auth_type != Some("login")) {
        return Err(VaultError::Refused(UNSUPPORTED_ACCESS.to_string()));
    }
    Ok(Some(policy))
}

/// A login's other sites as saved (TS `alsoOnField`):
/// HTTPS origins, each once, without its own site.
pub fn also_on_field(
    auth: &Value,
    origin: &str,
    also_on: Option<&[String]>,
) -> Result<Option<Vec<String>>> {
    let Some(also_on) = also_on else {
        return Ok(None);
    };
    if !also_on.is_empty() && auth_type(auth).map(|a| a.type_str()) != Some("login") {
        return Err(VaultError::Refused(UNSUPPORTED_ACCESS.to_string()));
    }
    let mut sites: Vec<String> = Vec::new();
    for site in also_on {
        let Some(site) = other_site_origin(site.trim()) else {
            return Err(VaultError::Refused(
                "Invalid credential destination — every other site must be an HTTPS address a login can be saved for"
                    .to_string(),
            ));
        };
        if !sites.contains(&site) {
            sites.push(site);
        }
    }
    sites.retain(|site| site != origin);
    Ok(Some(sites))
}

/// TS `otherSiteOrigin`: an HTTPS origin with no userinfo
/// or wildcard host, at most 2048 chars as typed. The URL
/// is split by hand (scheme, authority); default ports
/// drop out of the origin as `url.origin` reports them.
pub fn other_site_origin(site: &str) -> Option<String> {
    if site.chars().count() > 2048
        || site.bytes().any(|b| b <= b' ' || b == 0x7f)
    {
        return None;
    }
    let (scheme, rest) = site.split_once("://")?;
    if scheme.is_empty()
        || !scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|authority| !authority.is_empty())?;
    // Any userinfo (even empty) refuses the site.
    if authority.contains('@') {
        return None;
    }
    let (host, port) = split_host_port(authority)?;
    if host.is_empty() || host.contains('*') {
        return None;
    }
    let origin = match port {
        Some(port)
            if (scheme == "https" && port == 443) || (scheme == "http" && port == 80) =>
        {
            format!("{scheme}://{host}")
        }
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    rakazo_contracts::bots_secrets::validate_one_time_code_target_schema(
        &rakazo_contracts::bots_secrets::OneTimeCodeTarget {
            origin: origin.clone(),
        },
    )
    .ok()?;
    Some(origin)
}

fn split_host_port(authority: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if !host.is_empty() {
            // IPv6 literal kept whole.
            let bracketed = format!("[{host}]");
            return match tail.strip_prefix(':') {
                Some(port) => Some((bracketed, Some(port.parse().ok()?))),
                None if tail.is_empty() => Some((bracketed, None)),
                _ => None,
            };
        }
        None
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                Some((host.to_string(), Some(port.parse().ok()?)))
            }
            _ => Some((authority.to_string(), None)),
        }
    }
}

/// Set whether an item is limited in this Space and the
/// bots chosen here (TS `saveItemBots`).
pub async fn save_item_bots(
    tx: &mut PgConnection,
    scope: &BotSecretScope,
    credential_id: &str,
    bots: Option<&VaultItemBots>,
) -> Result<()> {
    let Some(bots) = bots else {
        return Ok(());
    };
    if scope.bot_id.is_some() {
        return Ok(());
    }
    if scope.every_space {
        let vault = vault_fields(tx, scope).await?;
        if vault.space_id.is_none() {
            return super::spaces::save_item_bots_in_every_space(tx, scope, credential_id, bots)
                .await;
        }
    }
    save_item_bots_here(tx, scope, credential_id, bots).await
}

pub async fn save_item_bots_here(
    tx: &mut PgConnection,
    scope: &BotSecretScope,
    credential_id: &str,
    bots: &VaultItemBots,
) -> Result<()> {
    let owner_user = &scope.user_id;
    let owner_space = &scope.space_id;
    if bots.all_bots == Some(true) {
        sqlx::query(
            r#"DELETE FROM vault_credential_limits WHERE "userId" = $1 AND "spaceId" = $2 AND "credentialId" = $3"#,
        )
        .bind(owner_user)
        .bind(owner_space)
        .bind(credential_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"DELETE FROM vault_credential_bots WHERE "userId" = $1 AND "spaceId" = $2 AND "credentialId" = $3"#,
        )
        .bind(owner_user)
        .bind(owner_space)
        .bind(credential_id)
        .execute(&mut *tx)
        .await?;
        return Ok(());
    }
    if bots.all_bots.is_none() && bots.bot_ids.is_none() {
        return Ok(());
    }
    let limited = sqlx::query(
        r#"INSERT INTO vault_credential_limits (id, "credentialId", "userId", "spaceId")
           VALUES (gen_random_uuid()::text, $1, $2, $3)
           ON CONFLICT ("credentialId", "spaceId") DO NOTHING"#,
    )
    .bind(credential_id)
    .bind(owner_user)
    .bind(owner_space)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if limited && bots.bot_ids.is_none() {
        sqlx::query(
            r#"DELETE FROM vault_credential_bots WHERE "userId" = $1 AND "spaceId" = $2 AND "credentialId" = $3"#,
        )
        .bind(owner_user)
        .bind(owner_space)
        .bind(credential_id)
        .execute(&mut *tx)
        .await?;
        return Ok(());
    }
    let Some(bot_ids) = &bots.bot_ids else {
        return Ok(());
    };
    let mut unique: Vec<String> = Vec::new();
    for id in bot_ids {
        if !unique.contains(id) {
            unique.push(id.clone());
        }
    }
    if !unique.is_empty() {
        let owner_scope = BotSecretScope {
            user_id: scope.user_id.clone(),
            space_id: scope.space_id.clone(),
            vault: scope.vault,
            bot_id: None,
            every_space: false,
        };
        let here = vault_fields(tx, &owner_scope).await?;
        let item = vault_fields(tx, scope).await?;
        let found: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM bots WHERE "spaceId" = $1 AND id = ANY($2)"#,
        )
        .bind(owner_space)
        .bind(&unique)
        .fetch_one(&mut *tx)
        .await?;
        if here.space_id != item.space_id || found as usize != unique.len() {
            return Err(VaultError::Refused(UNKNOWN_BOTS.to_string()));
        }
    }
    sqlx::query(
        r#"DELETE FROM vault_credential_bots
           WHERE "userId" = $1 AND "spaceId" = $2 AND "credentialId" = $3 AND NOT ("botId" = ANY($4))"#,
    )
    .bind(owner_user)
    .bind(owner_space)
    .bind(credential_id)
    .bind(&unique)
    .execute(&mut *tx)
    .await?;
    for bot_id in &unique {
        sqlx::query(
            r#"INSERT INTO vault_credential_bots (id, "credentialId", "botId", "userId", "spaceId")
               VALUES (gen_random_uuid()::text, $1, $2, $3, $4)
               ON CONFLICT ("credentialId", "botId") DO NOTHING"#,
        )
        .bind(credential_id)
        .bind(bot_id)
        .bind(owner_user)
        .bind(owner_space)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Whether each item is limited in this Space, and the
/// bots chosen here (TS `itemBotsHere`).
pub async fn item_bots_here(
    conn: &mut PgConnection,
    scope: &BotSecretScope,
    credential_ids: &[String],
) -> Result<std::collections::HashMap<String, (bool, Vec<String>)>> {
    let mut out: std::collections::HashMap<String, (bool, Vec<String>)> = credential_ids
        .iter()
        .map(|id| (id.clone(), (true, Vec::new())))
        .collect();
    let limited: Vec<String> = sqlx::query_scalar(
        r#"SELECT "credentialId" FROM vault_credential_limits
           WHERE "userId" = $1 AND "spaceId" = $2 AND "credentialId" = ANY($3)"#,
    )
    .bind(&scope.user_id)
    .bind(&scope.space_id)
    .bind(credential_ids)
    .fetch_all(&mut *conn)
    .await?;
    for id in &limited {
        if let Some(entry) = out.get_mut(id) {
            entry.0 = false;
        }
    }
    if limited.is_empty() {
        return Ok(out);
    }
    let chosen: Vec<(String, String)> = sqlx::query_as(
        r#"SELECT "credentialId", "botId" FROM vault_credential_bots
           WHERE "userId" = $1 AND "spaceId" = $2 AND "credentialId" = ANY($3)"#,
    )
    .bind(&scope.user_id)
    .bind(&scope.space_id)
    .bind(credential_ids)
    .fetch_all(&mut *conn)
    .await?;
    for (credential_id, bot_id) in chosen {
        if let Some(entry) = out.get_mut(&credential_id)
            && !entry.0
        {
            entry.1.push(bot_id);
        }
    }
    Ok(out)
}

/// Pool convenience for read paths (TS prisma client reads).
pub async fn vault_fields_pool(
    pool: &PgPool,
    scope: &BotSecretScope,
) -> Result<VaultFields> {
    let mut conn = pool.acquire().await?;
    vault_fields(&mut conn, scope).await
}
