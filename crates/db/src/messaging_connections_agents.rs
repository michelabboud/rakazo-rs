//! MSG-3 A19-A23: agent connections between the caller's
//! bots (TS `messaging/connections/*` in routes/messaging.ts
//! and `crossSpaceCommunicationAllowed` in
//! packages/db/src/spaces/cross-space-communication.ts).

use sqlx::{PgConnection, PgPool};

use crate::chat_blocks;
use crate::error::Result;
use crate::messaging_accounts::shared_bot_messaging_identity_in;
use crate::messaging_outbound::{Lane, MessagingOutboundRepository, NewOutboundRow};
use crate::system_tx::{Isolation, begin as begin_tx};

/// The acceptance confirmation text (A22, TS verbatim).
pub const CONNECTION_ACCEPTED_TEXT: &str =
    "Your connection request was accepted. Your agents can now message each other.";

/// One `agent_connections` row.
#[derive(Clone, Debug)]
pub struct AgentConnectionRow {
    pub id: String,
    pub requester_bot_id: String,
    pub target_bot_id: String,
    pub status: String,
}

fn connection_from(row: &sqlx::postgres::PgRow) -> Result<AgentConnectionRow> {
    use crate::pg_row::column;
    Ok(AgentConnectionRow {
        id: column(row, "id")?,
        requester_bot_id: column(row, "requesterBotId")?,
        target_bot_id: column(row, "targetBotId")?,
        status: column(row, "status")?,
    })
}

const CONNECTION_COLUMNS: &str = r#"id, "requesterBotId", "targetBotId", status"#;

/// The caller's bots that count for connections (TS
/// `ownLinkedBotIds`): bots they own and have linked a
/// chat identity to.
pub async fn own_linked_bot_ids(pool: &PgPool, user_id: &str) -> Result<Vec<String>> {
    sqlx::query_scalar(
        r#"SELECT b.id FROM bots b
           WHERE b."userId" = $1
             AND EXISTS (SELECT 1 FROM messaging_identities i
                         WHERE i."botId" = b.id AND i."userId" = $1)
           ORDER BY b.id ASC"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(crate::error::DbError::from)
}

/// Every connection touching one of the caller's bots,
/// newest change first (A19).
pub async fn list_connections(
    pool: &PgPool,
    owned_bot_ids: &[String],
) -> Result<Vec<AgentConnectionRow>> {
    if owned_bot_ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {CONNECTION_COLUMNS} FROM agent_connections \
         WHERE \"requesterBotId\" = ANY($1) OR \"targetBotId\" = ANY($1) \
         ORDER BY \"updatedAt\" DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(owned_bot_ids)
        .fetch_all(pool)
        .await?;
    rows.iter().map(connection_from).collect()
}

/// The pending connection this caller may answer (A21's
/// pre-read): target owned by the caller, still pending.
pub async fn load_pending_incoming(
    pool: &PgPool,
    connection_id: &str,
    owned_bot_ids: &[String],
) -> Result<Option<AgentConnectionRow>> {
    if owned_bot_ids.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        "SELECT {CONNECTION_COLUMNS} FROM agent_connections \
         WHERE id = $1 AND \"targetBotId\" = ANY($2) AND status = 'pending'"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(connection_id)
        .bind(owned_bot_ids)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(connection_from).transpose()
}

/// The connection this caller may revoke (A23's pre-read):
/// owner of either bot, any state.
pub async fn load_revocable(
    pool: &PgPool,
    connection_id: &str,
    owned_bot_ids: &[String],
) -> Result<Option<AgentConnectionRow>> {
    if owned_bot_ids.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        "SELECT {CONNECTION_COLUMNS} FROM agent_connections \
         WHERE id = $1 AND (\"requesterBotId\" = ANY($2) OR \"targetBotId\" = ANY($2))"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(connection_id)
        .bind(owned_bot_ids)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(connection_from).transpose()
}

/// How a respond transaction ended (A21/A22).
pub enum RespondOutcome {
    /// The updated row, plus the requester identity to
    /// drain now when a confirmation was recorded.
    Updated(AgentConnectionRow, Option<String>),
    /// Lost the claim race (revoked or already answered).
    NotFound,
    /// Accepting would cross spaces the bots do not allow.
    Forbidden,
}

/// Answers a pending connection (A21/A22) in one
/// transaction: on accept the cross-space check (both bot
/// rows locked by id order) runs first, the conditional
/// claim holds the connection row to commit, and the
/// confirmation DM replaces any earlier row under the same
/// key when the requester's platform takes unsolicited
/// direct messages.
pub async fn respond_connection(
    pool: &PgPool,
    connection: &AgentConnectionRow,
    accept: bool,
    reply_only_providers: &std::collections::HashSet<String>,
) -> Result<RespondOutcome> {
    let outbound = MessagingOutboundRepository::new(pool.clone());
    let mut tx = begin_tx(pool, "respond agent connection", Isolation::ReadCommitted).await?;
    if accept
        && !crate::messaging_commands::cross_space_communication_allowed(
            &mut tx,
            &connection.requester_bot_id,
            &connection.target_bot_id,
        )
        .await?
    {
        tx.rollback().await.ok();
        return Ok(RespondOutcome::Forbidden);
    }
    let claimed = sqlx::query(
        r#"UPDATE agent_connections SET status = $1, "updatedAt" = now()
           WHERE id = $2 AND status = 'pending'"#,
    )
    .bind(if accept { "approved" } else { "declined" })
    .bind(&connection.id)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        tx.rollback().await.ok();
        return Ok(RespondOutcome::NotFound);
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {CONNECTION_COLUMNS} FROM agent_connections WHERE id = $1"
    )))
    .bind(&connection.id)
    .fetch_one(&mut *tx)
    .await?;
    let updated = connection_from(&row)?;
    let mut notify = None;
    if accept
        && let Some(identity) =
            shared_bot_messaging_identity_in(&mut tx, &connection.requester_bot_id).await?
        && !reply_only_providers.contains(&identity.provider)
    {
        outbound
            .record_in(
                &mut tx,
                &Lane::Dm(identity.id.clone()),
                &[NewOutboundRow {
                    id: chat_blocks::new_id("out"),
                    idempotency_key: format!("command:connected:{}", connection.id),
                    kind: "dm".to_owned(),
                    identity_id: Some(identity.id.clone()),
                    thread_id: None,
                    body: CONNECTION_ACCEPTED_TEXT.to_owned(),
                    source_message_id: None,
                }],
                true,
            )
            .await?;
        notify = Some(identity.id.clone());
    }
    tx.commit().await?;
    Ok(RespondOutcome::Updated(updated, notify))
}

/// Revokes a connection (A23) in one transaction: the
/// conditional claim on the status read by the caller,
/// plus the undelivered invitation row's deletion.
pub async fn revoke_connection(pool: &PgPool, connection: &AgentConnectionRow) -> Result<bool> {
    let mut tx = begin_tx(pool, "revoke agent connection", Isolation::ReadCommitted).await?;
    let claimed = sqlx::query(
        r#"UPDATE agent_connections SET status = 'revoked', "updatedAt" = now()
           WHERE id = $1 AND status = $2"#,
    )
    .bind(&connection.id)
    .bind(&connection.status)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        tx.rollback().await.ok();
        return Ok(false);
    }
    sqlx::query(
        r#"DELETE FROM messaging_outbound
           WHERE "idempotencyKey" = $1
             AND (status IN ('pending', 'retry')
                  OR (status = 'sent' AND "providerHandle" IS NULL))"#,
    )
    .bind(format!(
        "connect:{}:{}",
        connection.requester_bot_id, connection.target_bot_id
    ))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// The connection row under a caller-held connection
/// (tests and the respond re-read share this shape).
pub async fn load_connection_in(
    tx: &mut PgConnection,
    connection_id: &str,
) -> Result<Option<AgentConnectionRow>> {
    let sql = format!("SELECT {CONNECTION_COLUMNS} FROM agent_connections WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(connection_id)
        .fetch_optional(&mut *tx)
        .await?;
    row.as_ref().map(connection_from).transpose()
}
