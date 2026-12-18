//! Messaging workspace installations on PostgreSQL
//! (MSG-2): the repository behind
//! `messaging/installations/*`. TS source:
//! `packages/adapters/src/messaging/messaging-installations.ts`.
//! Every read runs in a system transaction (TS
//! `runAsSystem`): installations belong to their owner
//! across spaces, not to the current space's tenant.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use crate::error::DbError;
use crate::system_tx::{Isolation, begin};

/// One installation row (TS `MessagingInstallation` minus
/// the credential, which loads through `open_secret`).
#[derive(Clone, Debug, PartialEq)]
pub struct InstallationRow {
    pub id: String,
    pub provider: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub ciphertext: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub owner_address: Option<String>,
}

fn installation_row(row: &sqlx::postgres::PgRow) -> Result<InstallationRow, DbError> {
    Ok(InstallationRow {
        id: row.try_get("id")?,
        provider: row.try_get("provider")?,
        workspace_id: row.try_get("workspaceId")?,
        workspace_name: row.try_get("workspaceName")?,
        ciphertext: row.try_get("ciphertext")?,
        space_id: row.try_get("spaceId")?,
        user_id: row.try_get("userId")?,
        bot_id: row.try_get("botId")?,
        owner_address: row.try_get("ownerAddress")?,
    })
}

/// A bot a workspace can answer as, resolved at start:
/// the chosen bot in any own space, else refused (I3).
pub async fn resolve_chosen_bot(
    pool: &PgPool,
    user_id: &str,
    bot_id: &str,
) -> Result<Option<(String, String)>, DbError> {
    let mut tx = begin(pool, "resolve chosen messaging bot", Isolation::ReadCommitted).await?;
    let row = sqlx::query(
        r#"SELECT b.id, b."spaceId" FROM bots b JOIN spaces s ON s.id = b."spaceId"
           WHERE b.id = $2 AND b."userId" = $1 AND b."archivedAt" IS NULL
             AND s."pausedAt" IS NULL AND s."deletingAt" IS NULL
             AND EXISTS (SELECT 1 FROM space_members m
                         WHERE m."spaceId" = b."spaceId" AND m."userId" = $1)"#,
    )
    .bind(user_id)
    .bind(bot_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(|r| (r.get::<String, _>("id"), r.get::<String, _>("spaceId"))))
}

/// The default bot at start: the caller's oldest
/// unarchived bot in the current space (I3).
pub async fn resolve_default_bot(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
) -> Result<Option<(String, String)>, DbError> {
    let mut tx = begin(pool, "resolve default messaging bot", Isolation::ReadCommitted).await?;
    let row = sqlx::query(
        r#"SELECT id, "spaceId" FROM bots
           WHERE "spaceId" = $1 AND "userId" = $2 AND "archivedAt" IS NULL
           ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(|r| (r.get::<String, _>("id"), r.get::<String, _>("spaceId"))))
}

/// Stores one install session (digest only), first
/// deleting the caller's expired sessions (I4).
pub async fn create_session(
    pool: &PgPool,
    digest: &str,
    provider: &str,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    expires_at: DateTime<Utc>,
) -> Result<(), DbError> {
    let mut tx = begin(
        pool,
        "start messaging workspace installation",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"DELETE FROM messaging_install_sessions
           WHERE "userId" = $1 AND "expiresAt" < now()"#,
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO messaging_install_sessions
           (id, provider, "expiresAt", "spaceId", "userId", "botId")
           VALUES ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(digest)
    .bind(provider)
    .bind(expires_at)
    .bind(space_id)
    .bind(user_id)
    .bind(bot_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// The session a `complete` claims: its space and bot.
/// The conditional delete is the claim — nothing back
/// means refused (wrong caller, provider, or expired) (I7).
pub async fn claim_session(
    pool: &PgPool,
    digest: &str,
    user_id: &str,
    provider: &str,
) -> Result<Option<(String, String)>, DbError> {
    let mut tx = begin(
        pool,
        "claim messaging install session",
        Isolation::ReadCommitted,
    )
    .await?;
    let row = sqlx::query(
        r#"DELETE FROM messaging_install_sessions
           WHERE id = $1 AND "userId" = $2 AND provider = $3 AND "expiresAt" > now()
           RETURNING "spaceId", "botId""#,
    )
    .bind(digest)
    .bind(user_id)
    .bind(provider)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(|r| (r.get::<String, _>("spaceId"), r.get::<String, _>("botId"))))
}

/// After the claim, before Slack: the bot is still an
/// own bot of the session's user in the session's
/// space, and the user is still a member (I8).
pub async fn bot_still_available(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
    bot_id: &str,
) -> Result<bool, DbError> {
    let mut tx = begin(
        pool,
        "recheck messaging install bot",
        Isolation::ReadCommitted,
    )
    .await?;
    let found = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (SELECT 1 FROM bots b JOIN spaces s ON s.id = b."spaceId"
           WHERE b.id = $2 AND b."spaceId" = $3 AND b."userId" = $1
             AND b."archivedAt" IS NULL AND s."pausedAt" IS NULL
             AND s."deletingAt" IS NULL
             AND EXISTS (SELECT 1 FROM space_members m
                         WHERE m."spaceId" = b."spaceId" AND m."userId" = $1))"#,
    )
    .bind(user_id)
    .bind(bot_id)
    .bind(space_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(found)
}

/// The installation for a provider workspace, across
/// owners (I12): the complete flow refuses it to a
/// different space or user.
pub async fn find_by_workspace(
    pool: &PgPool,
    provider: &str,
    workspace_id: &str,
) -> Result<Option<InstallationRow>, DbError> {
    let mut tx = begin(
        pool,
        "find messaging installation by workspace",
        Isolation::ReadCommitted,
    )
    .await?;
    let row = sqlx::query(
        r#"SELECT id, provider, "workspaceId", "workspaceName", ciphertext,
                  "spaceId", "userId", "botId", "ownerAddress"
           FROM messaging_installations
           WHERE provider = $1 AND "workspaceId" = $2"#,
    )
    .bind(provider)
    .bind(workspace_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    match row {
        Some(row) => Ok(Some(installation_row(&row)?)),
        None => Ok(None),
    }
}

/// What sealing a fresh installation needs (I13/I15).
pub struct NewInstallation {
    pub id: String,
    pub provider: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub ciphertext: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub owner_address: Option<String>,
}

/// The write half of `complete` (I14/I15): a fresh
/// installation, or a compare-and-set update of the
/// existing one with its channels moved, in one
/// transaction. A unique violation is `WorkspaceExists`.
pub enum CompleteWrite {
    Done,
    Changed,
    WorkspaceExists,
}

pub async fn write_completed_installation(
    pool: &PgPool,
    new: &NewInstallation,
    existing: Option<&InstallationRow>,
) -> Result<CompleteWrite, DbError> {
    let mut tx = begin(
        pool,
        "complete messaging workspace installation",
        Isolation::ReadCommitted,
    )
    .await?;
    let outcome = match existing {
        None => {
            match sqlx::query(
                r#"INSERT INTO messaging_installations
                   (id, provider, "workspaceId", "workspaceName", ciphertext,
                    "spaceId", "userId", "botId", "ownerAddress", "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now(), now())"#,
            )
            .bind(&new.id)
            .bind(&new.provider)
            .bind(&new.workspace_id)
            .bind(&new.workspace_name)
            .bind(&new.ciphertext)
            .bind(&new.space_id)
            .bind(&new.user_id)
            .bind(&new.bot_id)
            .bind(&new.owner_address)
            .execute(&mut *tx)
            .await
            {
                Ok(_) => CompleteWrite::Done,
                Err(error) if is_unique_violation(&error) => CompleteWrite::WorkspaceExists,
                Err(error) => return Err(error.into()),
            }
        }
        Some(previous) => {
            let updated = sqlx::query(
                r#"UPDATE messaging_installations
                   SET ciphertext = $1, "workspaceName" = $2, "ownerAddress" = $3,
                       "botId" = $4, "updatedAt" = now()
                   WHERE id = $5 AND "spaceId" = $6 AND "userId" = $7
                     AND "botId" = $8 AND ciphertext = $9"#,
            )
            .bind(&new.ciphertext)
            .bind(&new.workspace_name)
            .bind(&new.owner_address)
            .bind(&new.bot_id)
            .bind(&previous.id)
            .bind(&previous.space_id)
            .bind(&previous.user_id)
            .bind(&previous.bot_id)
            .bind(&previous.ciphertext)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 1 {
                CompleteWrite::Changed
            } else {
                move_channels(
                    &mut tx,
                    &new.provider,
                    &new.workspace_id,
                    &previous.bot_id,
                    &new.bot_id,
                )
                .await?;
                CompleteWrite::Done
            }
        }
    };
    match outcome {
        CompleteWrite::Done => {
            tx.commit().await?;
            Ok(CompleteWrite::Done)
        }
        other => {
            // Nothing was written on refusal; rolling back
            // is what the compare-and-set already guaranteed.
            tx.rollback().await?;
            Ok(other)
        }
    }
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| code == "23505")
}

/// One owned installation for `list` (I16), with the
/// answering bot's name when it still exists.
#[derive(Clone, Debug, PartialEq)]
pub struct ListedInstallation {
    pub id: String,
    pub provider: String,
    pub workspace_name: String,
    pub space_id: String,
    pub bot_id: String,
    pub bot_name: Option<String>,
}

/// The caller's installations still in spaces they
/// belong to, oldest first (I16).
pub async fn list_installations(
    pool: &PgPool,
    user_id: &str,
    provider: &str,
) -> Result<Vec<ListedInstallation>, DbError> {
    let mut tx = begin(
        pool,
        "list messaging installations",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT i.id, i.provider, i."workspaceName", i."spaceId", i."botId",
                  b.name AS bot_name
           FROM messaging_installations i
           LEFT JOIN bots b ON b.id = i."botId"
           WHERE i.provider = $1 AND i."userId" = $2
             AND EXISTS (SELECT 1 FROM space_members m
                         WHERE m."spaceId" = i."spaceId" AND m."userId" = $2)
           ORDER BY i."createdAt" ASC, i.id ASC"#,
    )
    .bind(provider)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows
        .iter()
        .map(|row| ListedInstallation {
            id: row.get("id"),
            provider: row.get("provider"),
            workspace_name: row.get("workspaceName"),
            space_id: row.get("spaceId"),
            bot_id: row.get("botId"),
            bot_name: row.get("bot_name"),
        })
        .collect())
}

/// One own bot for the pickers (I16/I17): id, name, and
/// its space's name for the regrouping sort.
#[derive(Clone, Debug, PartialEq)]
pub struct OwnBot {
    pub id: String,
    pub name: String,
    pub space_id: String,
    pub space_name: String,
}

/// The caller's own bots (I2), ordered by name (I16).
pub async fn own_bots(pool: &PgPool, user_id: &str) -> Result<Vec<OwnBot>, DbError> {
    let mut tx =
        begin(pool, "list own bots for messaging", Isolation::ReadCommitted).await?;
    let rows = sqlx::query(
        r#"SELECT b.id, b.name, b."spaceId" AS space_id, s.name AS space_name
           FROM bots b JOIN spaces s ON s.id = b."spaceId"
           WHERE b."userId" = $1 AND b."archivedAt" IS NULL
             AND s."pausedAt" IS NULL AND s."deletingAt" IS NULL
             AND EXISTS (SELECT 1 FROM space_members m
                         WHERE m."spaceId" = b."spaceId" AND m."userId" = $1)
           ORDER BY b.name ASC, b.id ASC"#,
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows
        .iter()
        .map(|row| OwnBot {
            id: row.get("id"),
            name: row.get("name"),
            space_id: row.get("space_id"),
            space_name: row.get("space_name"),
        })
        .collect())
}

/// Whether someone else's active installation in this
/// space can be linked personally (I18): the other
/// owner's bot must still answer and they must still
/// be a member.
pub async fn can_link_personal(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
    provider: &str,
) -> Result<bool, DbError> {
    let mut tx = begin(
        pool,
        "check personal messaging link",
        Isolation::ReadCommitted,
    )
    .await?;
    let found = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (
             SELECT 1 FROM messaging_installations i
             WHERE i.provider = $1 AND i."spaceId" = $2 AND i."userId" <> $3
               AND EXISTS (SELECT 1 FROM space_members mine
                           WHERE mine."spaceId" = $2 AND mine."userId" = $3)
               AND EXISTS (SELECT 1 FROM bots b
                           WHERE b.id = i."botId" AND b."spaceId" = i."spaceId"
                             AND b."userId" = i."userId" AND b."archivedAt" IS NULL)
               AND EXISTS (SELECT 1 FROM space_members owner
                           WHERE owner."spaceId" = i."spaceId"
                             AND owner."userId" = i."userId")
           )"#,
    )
    .bind(provider)
    .bind(space_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(found)
}

/// Moves a workspace's conversations from one bot to
/// another (I14/I19/I23). The key form is
/// `slack:<workspaceId>:<channelId>`; `starts_with`
/// keeps a raw `%`, `_`, or `\` in the workspace id
/// literal instead of a LIKE pattern's.
async fn move_channels(
    tx: &mut PgConnection,
    provider: &str,
    workspace_id: &str,
    from_bot_id: &str,
    to_bot_id: &str,
) -> Result<(), DbError> {
    sqlx::query(
        r#"UPDATE external_conversations SET "botId" = $1
           WHERE provider = $2 AND "workspaceId" = $3 AND "botId" = $4
             AND starts_with("externalKey", $5)"#,
    )
    .bind(to_bot_id)
    .bind(provider)
    .bind(workspace_id)
    .bind(from_bot_id)
    .bind(format!("{provider}:{workspace_id}:"))
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// The outcome of handing a workspace to another bot
/// (I19): the handler maps each to its TS error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetBotOutcome {
    Done,
    WorkspaceNotFound,
    BotNotFound,
    Changed,
}

/// `setBot` (I19): the new bot must be the caller's,
/// unarchived, in the installation's space; the update
/// is compare-and-set on the previous bot, channels
/// move in the same transaction. The same bot is a
/// no-op success.
pub async fn set_bot(
    pool: &PgPool,
    user_id: &str,
    installation_id: &str,
    new_bot_id: &str,
) -> Result<SetBotOutcome, DbError> {
    let mut tx = begin(
        pool,
        "set messaging installation bot",
        Isolation::ReadCommitted,
    )
    .await?;
    let row = sqlx::query(
        r#"SELECT i.id, i.provider, i."workspaceId", i."workspaceName",
                  i.ciphertext, i."spaceId", i."userId", i."botId", i."ownerAddress"
           FROM messaging_installations i
           WHERE i.id = $1 AND i."userId" = $2
             AND EXISTS (SELECT 1 FROM space_members m
                         WHERE m."spaceId" = i."spaceId" AND m."userId" = $2)"#
    )
    .bind(installation_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(SetBotOutcome::WorkspaceNotFound);
    };
    let installation = installation_row(&row)?;
    if installation.bot_id == new_bot_id {
        tx.rollback().await?;
        return Ok(SetBotOutcome::Done);
    }
    let bot_found = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (SELECT 1 FROM bots
           WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3
             AND "archivedAt" IS NULL)"#,
    )
    .bind(new_bot_id)
    .bind(&installation.space_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if !bot_found {
        tx.rollback().await?;
        return Ok(SetBotOutcome::BotNotFound);
    }
    let updated = sqlx::query(
        r#"UPDATE messaging_installations
           SET "botId" = $1, "updatedAt" = now()
           WHERE id = $2 AND "userId" = $3 AND "botId" = $4"#,
    )
    .bind(new_bot_id)
    .bind(installation_id)
    .bind(user_id)
    .bind(&installation.bot_id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(SetBotOutcome::Changed);
    }
    move_channels(
        &mut tx,
        &installation.provider,
        &installation.workspace_id,
        &installation.bot_id,
        new_bot_id,
    )
    .await?;
    tx.commit().await?;
    Ok(SetBotOutcome::Done)
}

/// Whether the row currently holds this credential
/// reference (the credential-cleanup job's held check).
pub async fn installation_holds_ref(
    pool: &PgPool,
    installation_id: &str,
    ciphertext: &str,
) -> Result<bool, DbError> {
    let mut tx = begin(
        pool,
        "check messaging installation credential",
        Isolation::ReadCommitted,
    )
    .await?;
    let found = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (SELECT 1 FROM messaging_installations
           WHERE id = $1 AND ciphertext = $2)"#,
    )
    .bind(installation_id)
    .bind(ciphertext)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(found)
}

/// The outcome of the owned removal (I22).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveOutcome {
    Removed,
    NotFound,
    Changed,
}

/// Deletes the workspace's identities and then the
/// installation, inside `tx` (I22/I23 shared core). The
/// row delete is compare-and-set on the credential: a
/// reconnect that landed first is `Changed`.
async fn remove_owned_in_tx(
    tx: &mut PgConnection,
    installation: &InstallationRow,
) -> Result<RemoveOutcome, DbError> {
    sqlx::query(
        r#"DELETE FROM messaging_identities
           WHERE "spaceId" = $1 AND provider = $2 AND starts_with("dmThreadId", $3)"#,
    )
    .bind(&installation.space_id)
    .bind(&installation.provider)
    .bind(format!(
        "{}:{}:",
        installation.provider, installation.workspace_id
    ))
    .execute(&mut *tx)
    .await?;
    let deleted = sqlx::query(
        r#"DELETE FROM messaging_installations
           WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3 AND ciphertext = $4"#,
    )
    .bind(&installation.id)
    .bind(&installation.space_id)
    .bind(&installation.user_id)
    .bind(&installation.ciphertext)
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() == 1 {
        Ok(RemoveOutcome::Removed)
    } else {
        Ok(RemoveOutcome::Changed)
    }
}

/// `remove` (I22): only the caller's own rows; an
/// unknown id is already gone.
pub async fn remove_installation(
    pool: &PgPool,
    user_id: &str,
    installation_id: &str,
) -> Result<RemoveOutcome, DbError> {
    let mut tx = begin(
        pool,
        "remove messaging installation",
        Isolation::ReadCommitted,
    )
    .await?;
    let row = sqlx::query(
        r#"SELECT id, provider, "workspaceId", "workspaceName", ciphertext,
                  "spaceId", "userId", "botId", "ownerAddress"
           FROM messaging_installations
           WHERE id = $1 AND "userId" = $2"#,
    )
    .bind(installation_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(RemoveOutcome::NotFound);
    };
    let installation = installation_row(&row)?;
    let outcome = remove_owned_in_tx(&mut tx, &installation).await?;
    match outcome {
        RemoveOutcome::Removed => {
            tx.commit().await?;
            Ok(RemoveOutcome::Removed)
        }
        _ => {
            tx.rollback().await?;
            Ok(outcome)
        }
    }
}

/// Removes a workspace's installation whoever owns it
/// (the conversations teardown's entry, I22). Answers
/// whether one was there.
pub async fn remove_workspace(
    pool: &PgPool,
    provider: &str,
    workspace_id: &str,
) -> Result<bool, DbError> {
    let Some(installation) = find_by_workspace(pool, provider, workspace_id).await? else {
        return Ok(false);
    };
    let outcome = remove_installation(pool, &installation.user_id, &installation.id).await?;
    Ok(matches!(outcome, RemoveOutcome::Removed))
}

/// Frees a deleted bot's workspaces (I23): the ones it
/// answers are removed; the rest move their channels
/// to the installation's current bot. Runs inside the
/// caller's transaction (bot deletion), before the bot
/// row goes.
pub async fn remove_for_bot(
    tx: &mut PgConnection,
    bot_id: &str,
    space_id: &str,
    user_id: &str,
) -> Result<(), DbError> {
    let rows = sqlx::query(
        r#"SELECT id, provider, "workspaceId", "workspaceName", ciphertext,
                  "spaceId", "userId", "botId", "ownerAddress"
           FROM messaging_installations
           WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut installations = Vec::new();
    for row in &rows {
        installations.push(installation_row(row)?);
    }
    for installation in &installations {
        if installation.bot_id == bot_id {
            // A reconnect raced the deletion: abort the
            // whole destroy transaction so the retry sees
            // the new row, exactly as TS's per-installation
            // transaction rolling back would.
            if remove_owned_in_tx(tx, installation).await? == RemoveOutcome::Changed {
                return Err(DbError::Sqlx(sqlx::Error::Io(std::io::Error::other(
                    "messaging installation changed during removal",
                ))));
            }
        } else {
            move_channels(
                tx,
                &installation.provider,
                &installation.workspace_id,
                bot_id,
                &installation.bot_id,
            )
            .await?;
        }
    }
    Ok(())
}
