//! Items that live in the account vault rather than a
//! Space (TS `vault-spaces.ts`): the Spaces that use the
//! account vault, and the per-Space choices on both sides.

use std::collections::{HashMap, HashSet};

use sqlx::{PgConnection, Row};

use rakazo_contracts::bots_avatar::BotAvatarSet;

use super::access::{VaultItemBots, save_item_bots_here};
use super::{BotSecretScope, Result};

/// One bot of an account-vault Space, as the owner's
/// `vault/bots` list shows it (TS `AccountVaultBot`).
#[derive(Clone, Debug)]
pub struct AccountVaultBot {
    pub id: String,
    pub name: String,
    pub color: String,
    /// The stored set when it is a known one; the route
    /// omits the field otherwise (TS `BotAvatarSetSchema`
    /// safeParse).
    pub avatar_set: Option<BotAvatarSet>,
    pub archived: bool,
}

/// One Space using the person's account vault, with its
/// bots (pinned first, then position, then created).
#[derive(Clone, Debug)]
pub struct AccountVaultSpace {
    pub space_id: String,
    pub name: String,
    pub bots: Vec<AccountVaultBot>,
}

/// Every Space whose Credentials target is the account
/// vault (TS `accountVaultSpaces`): memberships in
/// member order, spaces being deleted and spaces with
/// their own credentials override excluded.
pub async fn account_vault_spaces(
    conn: &mut PgConnection,
    user_id: &str,
) -> Result<Vec<AccountVaultSpace>> {
    let memberships = sqlx::query(
        r#"SELECT m."spaceId" AS space_id, s.name AS name
           FROM space_members m JOIN spaces s ON s.id = m."spaceId"
           WHERE m."userId" = $1 AND s."deletingAt" IS NULL
           ORDER BY m."createdAt" ASC, m."spaceId" ASC"#,
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    let own: HashSet<String> = sqlx::query_scalar(
        r#"SELECT "spaceId" FROM space_setting_overrides
           WHERE "userId" = $1 AND setting = 'credentials'"#,
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let kept: Vec<(String, String)> = memberships
        .iter()
        .map(|row| {
            (
                row.try_get::<String, _>("space_id").unwrap_or_default(),
                row.try_get::<String, _>("name").unwrap_or_default(),
            )
        })
        .filter(|(space_id, _)| !own.contains(space_id))
        .collect();
    if kept.is_empty() {
        return Ok(Vec::new());
    }
    let space_ids: Vec<String> = kept.iter().map(|(id, _)| id.clone()).collect();
    let bot_rows = sqlx::query(
        r#"SELECT id, name, color, "avatarSet", "spaceId", "archivedAt"
           FROM bots WHERE "spaceId" = ANY($1)
           ORDER BY pinned DESC, position ASC, "createdAt" ASC, id ASC"#,
    )
    .bind(&space_ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut bots_by_space: HashMap<String, Vec<AccountVaultBot>> = HashMap::new();
    for row in &bot_rows {
        let avatar: Option<String> = row.try_get("avatarSet").ok();
        let bot = AccountVaultBot {
            id: row.try_get("id").unwrap_or_default(),
            name: row.try_get("name").unwrap_or_default(),
            color: row.try_get("color").unwrap_or_default(),
            avatar_set: avatar
                .as_deref()
                .and_then(|value| serde_json::from_value(serde_json::Value::String(value.to_string())).ok()),
            archived: row.try_get::<Option<chrono::NaiveDateTime>, _>("archivedAt").ok().flatten().is_some(),
        };
        let space_id: String = row.try_get("spaceId").unwrap_or_default();
        bots_by_space.entry(space_id).or_default().push(bot);
    }
    Ok(kept
        .into_iter()
        .map(|(space_id, name)| AccountVaultSpace {
            bots: bots_by_space.remove(&space_id).unwrap_or_default(),
            space_id,
            name,
        })
        .collect())
}

/// Which bots may use each account item across the Spaces
/// that use the account vault (TS `itemBotsInEverySpace`):
/// every bot when no Space limits it; otherwise those
/// chosen in each limiting Space and every active bot of
/// a Space that does not.
pub async fn item_bots_in_every_space(
    conn: &mut PgConnection,
    scope: &BotSecretScope,
    credential_ids: &[String],
) -> Result<HashMap<String, (bool, Vec<String>)>> {
    let spaces = account_vault_spaces(conn, &scope.user_id).await?;
    let space_ids: Vec<String> = spaces.iter().map(|space| space.space_id.clone()).collect();
    let empty: HashMap<String, (bool, Vec<String>)> = credential_ids
        .iter()
        .map(|id| (id.clone(), (true, Vec::new())))
        .collect();
    if space_ids.is_empty() || credential_ids.is_empty() {
        return Ok(empty);
    }
    let limit_rows = sqlx::query(
        r#"SELECT "credentialId", "spaceId" FROM vault_credential_limits
           WHERE "userId" = $1 AND "spaceId" = ANY($2) AND "credentialId" = ANY($3)"#,
    )
    .bind(&scope.user_id)
    .bind(&space_ids)
    .bind(credential_ids)
    .fetch_all(&mut *conn)
    .await?;
    let chosen_rows = sqlx::query(
        r#"SELECT "credentialId", "spaceId", "botId" FROM vault_credential_bots
           WHERE "userId" = $1 AND "spaceId" = ANY($2) AND "credentialId" = ANY($3)"#,
    )
    .bind(&scope.user_id)
    .bind(&space_ids)
    .bind(credential_ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = HashMap::with_capacity(credential_ids.len());
    for id in credential_ids {
        let limited: HashSet<String> = limit_rows
            .iter()
            .filter(|row| row.try_get::<String, _>("credentialId").ok().as_deref() == Some(id.as_str()))
            .filter_map(|row| row.try_get::<String, _>("spaceId").ok())
            .collect();
        if limited.is_empty() {
            out.insert(id.clone(), (true, Vec::new()));
            continue;
        }
        let mut bot_ids: Vec<String> = Vec::new();
        for space in &spaces {
            if limited.contains(&space.space_id) {
                for row in &chosen_rows {
                    if row.try_get::<String, _>("credentialId").ok().as_deref() == Some(id.as_str())
                        && row.try_get::<String, _>("spaceId").ok().as_deref()
                            == Some(space.space_id.as_str())
                        && let Ok(bot_id) = row.try_get::<String, _>("botId")
                    {
                        bot_ids.push(bot_id);
                    }
                }
            } else {
                bot_ids.extend(
                    space
                        .bots
                        .iter()
                        .filter(|bot| !bot.archived)
                        .map(|bot| bot.id.clone()),
                );
            }
        }
        out.insert(id.clone(), (false, bot_ids));
    }
    Ok(out)
}

/// Set an account item's choices in every Space that uses
/// the account vault (TS `saveItemBotsInEverySpace`).
pub async fn save_item_bots_in_every_space(
    tx: &mut PgConnection,
    scope: &BotSecretScope,
    credential_id: &str,
    bots: &VaultItemBots,
) -> Result<()> {
    let spaces = account_vault_spaces(tx, &scope.user_id).await?;
    for space in spaces {
        let here = BotSecretScope {
            user_id: scope.user_id.clone(),
            space_id: space.space_id,
            vault: Some(rakazo_contracts::spaces::SettingsScope::Account),
            bot_id: None,
            every_space: false,
        };
        save_item_bots_here(tx, &here, credential_id, bots).await?;
    }
    Ok(())
}
