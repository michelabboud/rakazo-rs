//! Run-start reads and the `run.started` event
//! (TOOL-39 step A): the origin chain a delegated run
//! is authorized through (TS `loadRunOrigin` reads),
//! and the fenced `run.started` append written once
//! per claim before the model runs.

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::{ContentKeyRing, open_json_located};
use rakazo_core::run_origin::{
    OriginStep, is_answered_question_block, is_typed_answer_block,
};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use crate::run_history::{AppendedEvent, HistoryError, RunWrite, append_event_in_ref};
use crate::system_tx::{Isolation, begin};

/// The run whose delegation is being proved (the
/// fields the chain must match, TS `RunOrigin` pick).
pub struct OriginRunRef<'a> {
    pub bot_id: &'a str,
    pub space_id: &'a str,
    pub user_id: &'a str,
    pub delegated_from: &'a str,
}

struct OriginRow {
    id: String,
    trigger: String,
    delegated_from: Option<String>,
    status: String,
    thread_id: String,
    source_message_id: Option<String>,
}

fn open_blocks(
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    stored: &Value,
) -> Vec<Value> {
    let opened = match ring {
        Some(ring) => match open_json_located(
            ring,
            &ContentLocation {
                table: "messages".to_owned(),
                column: "blocks".to_owned(),
                row_id: message_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            space_id,
            stored,
        ) {
            Ok(opened) => opened,
            Err(_) => return Vec::new(),
        },
        None => stored.clone(),
    };
    opened.as_array().cloned().unwrap_or_default()
}

/// Whether any bot reply of `origin` carries a block
/// matching `predicate` (TS `hasBotReplyBlock`).
async fn origin_reply_matches(
    conn: &mut PgConnection,
    ring: Option<&ContentKeyRing>,
    run: &OriginRunRef<'_>,
    origin: &OriginRow,
    predicate: fn(&Value) -> bool,
) -> Result<bool, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT id, blocks FROM messages
           WHERE "runId" = $1 AND "threadId" = $2 AND role = 'bot'"#,
    )
    .bind(&origin.id)
    .bind(&origin.thread_id)
    .fetch_all(&mut *conn)
    .await?;
    for row in &rows {
        let message_id: String = row.get("id");
        let stored: Value = row.get("blocks");
        let entries = open_blocks(ring, run.space_id, &origin.thread_id, &message_id, &stored);
        if entries.iter().any(predicate) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Fetch the origin chain (at most two steps) for a
/// delegated run, in the caller's transaction (TS
/// `loadRunOrigin` reads). A step whose row does not
/// match the run's bot, space, and user is absent.
pub async fn load_origin_steps(
    conn: &mut PgConnection,
    ring: Option<&ContentKeyRing>,
    run: &OriginRunRef<'_>,
) -> Result<Vec<OriginStep>, sqlx::Error> {
    let mut steps = Vec::new();
    let mut next_id: Option<String> = Some(run.delegated_from.to_owned());
    for _ in 0..2 {
        let Some(id) = next_id.take() else {
            break;
        };
        let row = sqlx::query(
            r#"SELECT id, trigger, "delegatedFromRunId" AS delegated_from, status,
                      "threadId" AS thread_id, "sourceMessageId" AS source_message_id
               FROM runs
               WHERE id = $1 AND "botId" = $2 AND "spaceId" = $3 AND "userId" = $4"#,
        )
        .bind(&id)
        .bind(run.bot_id)
        .bind(run.space_id)
        .bind(run.user_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else {
            steps.push(OriginStep::default());
            break;
        };
        let origin = OriginRow {
            id: row.get("id"),
            trigger: row.get("trigger"),
            delegated_from: row.get("delegated_from"),
            status: row.get("status"),
            thread_id: row.get("thread_id"),
            source_message_id: row.get("source_message_id"),
        };
        // Group validity: a group thread whose group is
        // gone, archived, or no longer holds this bot
        // does not authorize delegation.
        let group_id: Option<Option<String>> = sqlx::query_scalar::<_, Option<String>>(
            r#"SELECT "groupId" FROM threads WHERE id = $1"#,
        )
        .bind(&origin.thread_id)
        .fetch_optional(&mut *conn)
        .await?;
        let group_invalid = match &group_id.flatten() {
            None => false,
            Some(group) => {
                let valid: Option<bool> = sqlx::query_scalar(
                    r#"SELECT g."archivedAt" IS NULL
                          AND EXISTS (SELECT 1 FROM chat_group_members m
                                      WHERE m."groupId" = g.id AND m."botId" = $2)
                       FROM chat_groups g WHERE g.id = $1"#,
                )
                .bind(group)
                .bind(run.bot_id)
                .fetch_optional(&mut *conn)
                .await?;
                valid != Some(true)
            }
        };
        let source_role: Option<String> = match &origin.source_message_id {
            None => None,
            Some(source_id) => {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT role FROM messages WHERE id = $1",
                )
                .bind(source_id)
                .fetch_optional(&mut *conn)
                .await?
                .flatten()
            }
        };
        let has_source = source_role.is_some();
        let cancelled = origin.status == "cancelled";
        let has_typed_answer = if cancelled {
            origin_reply_matches(conn, ring, run, &origin, is_typed_answer_block).await?
        } else {
            false
        };
        let has_answered_question =
            if origin.trigger == "user" && !has_source {
                origin_reply_matches(conn, ring, run, &origin, is_answered_question_block).await?
            } else {
                false
            };
        next_id = origin.delegated_from.clone();
        steps.push(OriginStep {
            present: true,
            id: origin.id.clone(),
            trigger: origin.trigger.clone(),
            cancelled,
            has_typed_answer,
            group_invalid,
            has_source_message: has_source,
            source_is_user: source_role.as_deref() == Some("user"),
            has_answered_question,
        });
        if origin.delegated_from.is_none() {
            break;
        }
    }
    Ok(steps)
}

/// Append the `run.started` event once for this claim
/// (TS `loadRunRecords`): a fenced write in its own
/// short transaction. A lost lease is an error.
pub async fn append_run_started(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    write: &RunWrite<'_>,
    payload: &Value,
) -> Result<AppendedEvent, HistoryError> {
    let mut tx = begin(pool, "append run.started", Isolation::ReadCommitted).await?;
    let event = match append_event_in_ref(&mut tx, ring, write, "run.started", payload).await {
        Ok(event) => event,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(error);
        }
    };
    tx.commit().await.map_err(HistoryError::Storage)?;
    Ok(event)
}
