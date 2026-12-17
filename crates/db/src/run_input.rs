//! Pausing a run onto a card (TOOL-11 T11-1, T11-2):
//! TS `pauseRunForInput` in
//! `packages/db/src/threads/thread-ask.ts`. One
//! transaction: thread locked, run lease-fenced into
//! `waiting_input` (canonical row and worker mirror),
//! computer leases expired, attempt parked, the card
//! message and its events written, transient events
//! deleted, handovers released, and a steering
//! continuation run started when rows are pending.
//! Nothing is notified before commit; the caller does
//! T11-2 (notify, runs change, wake, push) from the
//! returned notice.
//!
//! The worker copy must leave `running` in the same
//! transaction or the sweep would restart the run
//! while it waits (plan trap).

pub mod answer;
pub mod approval_answers;
pub mod ask_block;
pub mod text_answer;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};

use crate::run_history::{
    HistoryError, NewMessage, Role, RunWrite, add_message_in, append_event_in,
};
use crate::steering::{SteeringError, create_pending_steering_run};

/// What a committed pause hands back for notifying.
#[derive(Clone, Debug)]
pub struct ThreadNotice {
    pub thread_id: String,
    pub seq: i32,
    pub first_response_run_id: Option<String>,
}

/// The pause outcome: where a continuation run started,
/// and the notice to publish after commit.
#[derive(Clone, Debug)]
pub struct Paused {
    pub continuation_run_id: Option<String>,
    pub notify: ThreadNotice,
}

#[derive(Debug)]
pub enum RunInputError {
    /// The run is not running under this lease; nothing
    /// was written.
    RunLost,
    /// The attempt row was not in the running state the
    /// pause needs (TS throws; the transaction rolls back).
    AttemptLost,
    /// A secret answer longer than a saved value may be.
    AnswerTooLong,
    /// A conflict the answerer is told about (TS
    /// `ClientError` CONFLICT): already answered, or the
    /// approval rules changed under the answer.
    Conflict(String),
    /// Saving a standing approval failed (ACC-5 rules).
    ApprovalSettings(crate::approval_settings::ApprovalSettingsError),
    /// Sealed text that cannot be opened here.
    Unreadable,
    History(HistoryError),
    Steering(SteeringError),
    Storage(sqlx::Error),
}

impl std::fmt::Display for RunInputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunInputError::RunLost => write!(formatter, "run lost"),
            RunInputError::AttemptLost => {
                write!(formatter, "Active run attempt was not available to pause")
            }
            RunInputError::AnswerTooLong => write!(formatter, "This answer is too long."),
            RunInputError::Conflict(message) => write!(formatter, "{message}"),
            RunInputError::ApprovalSettings(error) => write!(formatter, "{error}"),
            RunInputError::Unreadable => write!(formatter, "stored text cannot be opened"),
            RunInputError::History(error) => write!(formatter, "{error}"),
            RunInputError::Steering(error) => write!(formatter, "{error}"),
            RunInputError::Storage(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for RunInputError {}

impl From<sqlx::Error> for RunInputError {
    fn from(error: sqlx::Error) -> Self {
        RunInputError::Storage(error)
    }
}

impl From<HistoryError> for RunInputError {
    fn from(error: HistoryError) -> Self {
        RunInputError::History(error)
    }
}

impl From<crate::run_turns::TurnError> for RunInputError {
    fn from(error: crate::run_turns::TurnError) -> Self {
        match error {
            crate::run_turns::TurnError::Storage(inner) => RunInputError::Storage(inner),
            _ => RunInputError::Unreadable,
        }
    }
}

impl From<SteeringError> for RunInputError {
    fn from(error: SteeringError) -> Self {
        RunInputError::Steering(error)
    }
}

impl From<crate::approval_settings::ApprovalSettingsError> for RunInputError {
    fn from(error: crate::approval_settings::ApprovalSettingsError) -> Self {
        RunInputError::ApprovalSettings(error)
    }
}

/// The lease a pause fences on.
#[derive(Clone, Copy, Debug)]
pub struct RunLeaseRef<'a> {
    pub owner: &'a str,
    pub fence: i32,
}

/// Extra work committed with the pause, after the run
/// waits (expiry jobs, forgetting secrets).
pub type PauseExtra<'a> = &'a (dyn Fn(&mut PgConnection) -> Pin<Box<dyn Future<Output = Result<(), RunInputError>> + Send + '_>>
     + Send
     + Sync);

/// Inputs for [`pause_run_in`].
pub struct PauseInput<'a> {
    pub space_id: &'a str,
    pub thread_id: &'a str,
    pub bot_id: &'a str,
    pub run_id: &'a str,
    pub attempt_id: Option<&'a str>,
    pub lease: RunLeaseRef<'a>,
    /// The card blocks to post (bot message).
    pub blocks: Vec<Value>,
    /// Unredacted choice actions for resume; persisted
    /// only on the run checkpoint.
    pub offered_actions: Option<Vec<(String, String)>>,
    /// A helper asks in its originating chat.
    pub request_thread_id: Option<&'a str>,
}

fn is_thinking_meta(payload: &Value) -> bool {
    matches!(
        payload,
        Value::Object(object)
            if object.len() == 1
                && object.get("activity").is_some_and(|activity| {
                    matches!(
                        activity,
                        Value::Object(inner)
                            if inner.len() == 1
                                && matches!(inner.get("thinking"), Some(Value::Bool(_)))
                    )
                })
    )
}

/// Delete the run's transient events (progress and
/// thinking meta). Payloads are sealed at rest, so
/// candidates are opened and matched by value.
async fn delete_transient_events(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    run_id: &str,
) -> Result<(), RunInputError> {
    let rows = sqlx::query(
        r#"SELECT id, type, payload FROM events
           WHERE "threadId" = $1 AND "runId" = $2 AND type IN ('thread.progress', 'thread.meta')"#,
    )
    .bind(thread_id)
    .bind(run_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut doomed: Vec<String> = Vec::new();
    for row in rows {
        let kind: String = row.get("type");
        let transient = if kind == "thread.progress" {
            true
        } else {
            let id: String = row.get("id");
            let stored: Value = row.get("payload");
            let opened = match ring {
                Some(ring) => rakazo_auth::content_rows::open_json_located(
                    ring,
                    &rakazo_auth::content_crypto::ContentLocation {
                        table: "events".to_owned(),
                        column: "payload".to_owned(),
                        row_id: id,
                        owner: thread_id.to_owned(),
                    },
                    space_id,
                    &stored,
                )
                .unwrap_or(Value::Null),
                None => stored,
            };
            is_thinking_meta(&opened)
        };
        if transient {
            doomed.push(row.get("id"));
        }
    }
    if !doomed.is_empty() {
        sqlx::query("DELETE FROM events WHERE id = ANY($1::text[])")
            .bind(&doomed)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

/// Pause a running run onto its card, in the caller's
/// transaction. `Ok(None)`-equivalent is `RunLost`:
/// nothing was written.
pub async fn pause_run_in(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    input: PauseInput<'_>,
    extra: Option<PauseExtra<'_>>,
) -> Result<Paused, RunInputError> {
    let request_thread_id = input.request_thread_id.unwrap_or(input.thread_id);
    let locked: Option<String> =
        sqlx::query_scalar("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
            .bind(request_thread_id)
            .fetch_optional(&mut *tx)
            .await?;
    if locked.is_none() {
        return Err(RunInputError::RunLost);
    }
    let checkpoint = input
        .offered_actions
        .as_ref()
        .filter(|actions| !actions.is_empty())
        .map(|actions| ask_block::choice_checkpoint(actions));
    let paused = if input.request_thread_id.is_some() {
        sqlx::query(
            r#"UPDATE runs SET status = 'waiting_input', "leaseOwner" = NULL,
                 "leaseExpiresAt" = NULL, "wakeAt" = NULL, checkpoint = COALESCE($8, checkpoint)
               WHERE id = $1 AND "spaceId" = $2 AND "botId" = $3 AND status = 'running'
                 AND "leaseOwner" = $4 AND "leaseFence" = $5
                 AND "threadId" = $6 AND trigger = 'helper'
                 AND EXISTS (SELECT 1 FROM messages m JOIN threads t ON t.id = m."threadId"
                             WHERE m.id = runs."sourceMessageId" AND m."threadId" = $7
                               AND m."botId" = $3 AND t."spaceId" = $2)"#,
        )
        .bind(input.run_id)
        .bind(input.space_id)
        .bind(input.bot_id)
        .bind(input.lease.owner)
        .bind(input.lease.fence)
        .bind(input.thread_id)
        .bind(request_thread_id)
        .bind(checkpoint.as_deref())
        .execute(&mut *tx)
        .await?
    } else {
        sqlx::query(
            r#"UPDATE runs SET status = 'waiting_input', "leaseOwner" = NULL,
                 "leaseExpiresAt" = NULL, "wakeAt" = NULL, checkpoint = COALESCE($7, checkpoint)
               WHERE id = $1 AND "spaceId" = $2 AND "threadId" = $3 AND "botId" = $4
                 AND status = 'running' AND "leaseOwner" = $5 AND "leaseFence" = $6"#,
        )
        .bind(input.run_id)
        .bind(input.space_id)
        .bind(input.thread_id)
        .bind(input.bot_id)
        .bind(input.lease.owner)
        .bind(input.lease.fence)
        .bind(checkpoint.as_deref())
        .execute(&mut *tx)
        .await?
    };
    if paused.rows_affected() != 1 {
        return Err(RunInputError::RunLost);
    }
    // The worker copy leaves `running` in this transaction.
    sqlx::query(
        r#"UPDATE rakazo_runs SET status = 'waiting_input', updated_at = now()
           WHERE run_id = $1 AND status = 'running'"#,
    )
    .bind(input.run_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE computer_execution_leases SET "expiresAt" = '1970-01-01 00:00:00'
           WHERE "runId" = $1"#,
    )
    .bind(input.run_id)
    .execute(&mut *tx)
    .await?;
    if let Some(attempt_id) = input.attempt_id {
        let attempt = sqlx::query(
            r#"UPDATE attempts SET status = 'waiting_input', "finishedAt" = now()
               WHERE id = $1 AND "runId" = $2 AND fence = $3 AND status = 'running'"#,
        )
        .bind(attempt_id)
        .bind(input.run_id)
        .bind(input.lease.fence)
        .execute(&mut *tx)
        .await?;
        if attempt.rows_affected() != 1 {
            return Err(RunInputError::AttemptLost);
        }
    }
    if let Some(extra) = extra {
        extra(&mut *tx).await?;
    }

    let write = RunWrite {
        run_id: input.run_id,
        space_id: input.space_id,
        thread_id: request_thread_id,
        bot_id: input.bot_id,
        lease: None,
    };
    let message = NewMessage {
        role: Role::Bot,
        blocks: input.blocks.clone(),
        tool_history: None,
        mark_unread: None,
        client_nonce: None,
    };
    let written = add_message_in(&mut *tx, ring, &write, &message).await?;

    let run_user: Option<String> =
        sqlx::query_scalar(r#"SELECT "userId" FROM runs WHERE id = $1"#)
            .bind(input.run_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let mut waiting_payload = serde_json::Map::new();
    if let Some(user_id) = &run_user {
        waiting_payload.insert("userId".to_owned(), json!(user_id));
    }
    if input.request_thread_id.is_some() {
        waiting_payload.insert(
            "trigger".to_owned(),
            json!(rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER),
        );
    }
    let waiting = append_event_in(
        &mut *tx,
        ring,
        &write,
        "run.waiting_input",
        &Value::Object(waiting_payload),
    )
    .await?;

    delete_transient_events(tx, ring, input.space_id, request_thread_id, input.run_id).await?;
    sqlx::query(
        r#"UPDATE steering_messages SET "runId" = NULL
           WHERE "runId" = $1 AND "claimedAt" IS NULL AND "originTrigger" = 'routine'"#,
    )
    .bind(input.run_id)
    .execute(&mut *tx)
    .await?;

    let continuation_run_id = if input.request_thread_id.is_some() {
        None
    } else {
        create_pending_steering_run(tx, ring, input.space_id, input.thread_id, input.bot_id).await?
    };
    Ok(Paused {
        continuation_run_id,
        notify: ThreadNotice {
            thread_id: request_thread_id.to_owned(),
            seq: waiting.seq,
            first_response_run_id: written.first_response.then(|| input.run_id.to_owned()),
        },
    })
}
