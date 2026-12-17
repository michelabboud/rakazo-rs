//! Stopping one conversation's runs (ORG-34): the
//! caller's-transaction half. TS source:
//! `cancelThreadRuns` in
//! `apps/api/src/threads/thread-stop.ts`.
//!
//!Cancels the thread's active runs and the background
//! helpers it started, clears its pending steering,
//! writes the terminal events and the stopped notes,
//! and reads the computer leases to tear down — all in
//! the caller's transaction, which the caller commits
//! before `finish_stop` runs the after-commit half.

use std::collections::{HashMap, HashSet};

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey, seal_message_blocks};
use serde_json::json;
use sqlx::{PgConnection, Row};

use crate::home_rows::home_memory_key;
use crate::run_teardown::{
    RunRef, StoppedWork, active_conversation_runs, cancel_runs, delete_transient_events,
};

/// The conversation to stop. `bot_ids` is the one bot of
/// a 1:1 chat or every member bot of a group chat; it
/// scopes the steering clear and the All-scope runs.
pub struct StopTarget<'a> {
    pub space_id: &'a str,
    pub thread_id: &'a str,
    pub bot_ids: &'a [String],
}

/// How far a stop reaches (TS `StopScope`): every run of
/// the conversation, or only the helper runs started by
/// one source message.
pub enum StopScope<'a> {
    All,
    HelperOf(&'a str),
}

/// One stop's database half (S8): the stopped work, the
/// last event sequence written (for the wake-up), and
/// the helper runs stopped, whose cards settle after
/// the commit.
pub struct ThreadStop {
    pub work: StoppedWork,
    pub event_seq: Option<i32>,
    pub stopped_helpers: Vec<RunRef>,
}

/// A selected run with the fields the notes and the
/// helper list read (TS `stopRunSelect`).
struct StopRunRow {
    id: String,
    bot_id: String,
    thread_id: String,
    space_id: String,
    trigger: String,
    routine_id: Option<String>,
    routine_name: Option<String>,
}

impl StopRunRow {
    /// TS `named(run)`: a routine run whose routine is
    /// still there to name.
    fn routine_name(&self) -> Option<&str> {
        if self.trigger == "routine" && self.routine_id.is_some() {
            self.routine_name.as_deref()
        } else {
            None
        }
    }

    fn as_ref(&self) -> RunRef {
        RunRef {
            id: self.id.clone(),
            bot_id: self.bot_id.clone(),
            thread_id: self.thread_id.clone(),
            space_id: self.space_id.clone(),
        }
    }
}

/// Stop one conversation (S1-S7) inside the caller's
/// transaction. `note_bot` asks for the stopped note in
/// the chat when a non-routine run stopped. `masters`
/// seals the note messages and opens sealed blocks for
/// the approval denial in `cancel_runs`.
pub async fn cancel_thread_runs(
    tx: &mut PgConnection,
    target: &StopTarget<'_>,
    scope: StopScope<'_>,
    note_bot: Option<&str>,
    masters: Option<&[MasterKey]>,
) -> Result<ThreadStop, sqlx::Error> {
    // S1: the thread row first, as everywhere else. No
    // such thread here: the empty stop, nothing written.
    let locked: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE id = $1 AND "spaceId" = $2 FOR UPDATE"#,
    )
    .bind(target.thread_id)
    .bind(target.space_id)
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Ok(ThreadStop {
            work: StoppedWork::default(),
            event_seq: None,
            stopped_helpers: Vec::new(),
        });
    }
    let selected = match &scope {
        StopScope::All => {
            let refs =
                active_conversation_runs(tx, target.thread_id, Some(target.bot_ids)).await?;
            rich_rows(tx, &refs).await?
        }
        StopScope::HelperOf(message_id) => helper_rows(tx, target, message_id).await?,
    };
    let refs: Vec<RunRef> = selected.iter().map(StopRunRow::as_ref).collect();
    let work = cancel_runs(tx, &refs, masters).await?;
    let stopped: HashSet<&str> = work.run_ids.iter().map(String::as_str).collect();
    let cancelled: Vec<&StopRunRow> = selected
        .iter()
        .filter(|row| stopped.contains(row.id.as_str()))
        .collect();
    // S3: pending steering in this conversation goes,
    // unless the stop was scoped to helpers.
    if matches!(scope, StopScope::All) {
        sqlx::query(
            r#"DELETE FROM steering_messages
               WHERE "botId" = ANY($1)
                 AND "messageId" IN (SELECT id FROM messages WHERE "threadId" = $2)"#,
        )
        .bind(target.bot_ids)
        .bind(target.thread_id)
        .execute(&mut *tx)
        .await?;
    }
    // S4: one terminal event per cancelled run of this
    // thread; a helper's own thread hears none.
    let mut event_seq: Option<i32> = None;
    for row in &cancelled {
        if row.thread_id == target.thread_id {
            event_seq = Some(
                append_thread_event(
                    tx,
                    target.thread_id,
                    &row.bot_id,
                    "run.cancelled",
                    json!({}),
                    Some(&row.id),
                )
                .await?,
            );
        }
    }
    // S5, S6: routine notes (one per routine) and the
    // generic stopped note, as system messages here.
    let mut notes: Vec<(String, String)> = Vec::new();
    let mut seen_routines: HashSet<&str> = HashSet::new();
    for row in &cancelled {
        if let Some(name) = row.routine_name()
            && seen_routines.insert(row.routine_id.as_deref().expect("named has a routine"))
        {
            notes.push((
                row.bot_id.clone(),
                format!("Stopped the routine \"{name}\"."),
            ));
        }
    }
    if let Some(note_bot) = note_bot
        && cancelled.iter().any(|row| row.routine_name().is_none())
    {
        notes.push((
            note_bot.to_string(),
            rakazo_core::messaging_commands::STOPPED_NOTE.to_string(),
        ));
    }
    for (bot_id, text) in &notes {
        let blocks = json!([{"kind": "meta", "text": text}]);
        let message_id = new_message_id()?;
        let stored_blocks = match masters {
            Some(masters) => {
                let ring = ContentKeyRing::new(masters.to_vec());
                let key = home_memory_key(tx, &ring, target.space_id).await?;
                let location = ContentLocation {
                    table: "messages".to_string(),
                    column: "blocks".to_string(),
                    row_id: message_id.clone(),
                    owner: target.thread_id.to_string(),
                };
                seal_message_blocks(&key, &location, &blocks)
            }
            None => blocks.clone(),
        };
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "createdAt")
               SELECT $1, $2,
                      (SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE "threadId" = $2),
                      'system', $3::jsonb, $4, statement_timestamp()"#,
        )
        .bind(&message_id)
        .bind(target.thread_id)
        .bind(stored_blocks.to_string())
        .bind(bot_id)
        .execute(&mut *tx)
        .await?;
        event_seq = Some(
            append_thread_event(
                tx,
                target.thread_id,
                bot_id,
                "thread.message.created",
                json!({"messageId": message_id, "role": "system", "blocks": blocks}),
                None,
            )
            .await?,
        );
    }
    // S7: the transient chatter of the stopped runs goes
    // last, after the fresh events hold higher numbers.
    delete_transient_events(tx, &work.run_ids).await?;
    let stopped_helpers = cancelled
        .iter()
        .filter(|row| row.trigger == rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER)
        .map(|row| row.as_ref())
        .collect();
    Ok(ThreadStop {
        work,
        event_seq,
        stopped_helpers,
    })
}

/// The selected runs with trigger and routine name.
async fn rich_rows(tx: &mut PgConnection, refs: &[RunRef]) -> Result<Vec<StopRunRow>, sqlx::Error> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<&str> = refs.iter().map(|r| r.id.as_str()).collect();
    let rows = sqlx::query(
        r#"SELECT r.id, r."botId", r."threadId", r."spaceId", r.trigger,
                  r."routineId", rt.name AS routine_name
           FROM runs r
           LEFT JOIN routines rt ON rt.id = r."routineId"
           WHERE r.id = ANY($1)
           ORDER BY r."createdAt" ASC, r.id ASC"#,
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    let mut by_id: std::collections::HashMap<String, StopRunRow> = HashMap::default();
    for row in rows {
        let id: String = row.try_get("id")?;
        by_id.insert(
            id.clone(),
            StopRunRow {
                id,
                bot_id: row.try_get("botId")?,
                thread_id: row.try_get("threadId")?,
                space_id: row.try_get("spaceId")?,
                trigger: row.try_get("trigger")?,
                routine_id: row.try_get("routineId")?,
                routine_name: row.try_get("routine_name")?,
            },
        );
    }
    Ok(refs
        .iter()
        .filter_map(|r| by_id.remove(&r.id))
        .collect())
}

/// The helper scope (S3): the background runs started by
/// one source message, their threads locked by id first.
async fn helper_rows(
    tx: &mut PgConnection,
    target: &StopTarget<'_>,
    source_message_id: &str,
) -> Result<Vec<StopRunRow>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT id, "botId", "threadId", "spaceId"
           FROM runs
           WHERE trigger = $3 AND "sourceMessageId" = $1
             AND status = ANY($2)
             AND ($4::text[] IS NULL OR "botId" = ANY($4))
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(source_message_id)
    .bind([
        "queued",
        "leased",
        "running",
        "waiting_input",
        "waiting_takeover",
    ])
    .bind(rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER)
    .bind(target.bot_ids)
    .fetch_all(&mut *tx)
    .await?;
    let mut refs: Vec<RunRef> = Vec::with_capacity(rows.len());
    for row in rows {
        refs.push(RunRef {
            id: row.try_get("id")?,
            bot_id: row.try_get("botId")?,
            thread_id: row.try_get("threadId")?,
            space_id: row.try_get("spaceId")?,
        });
    }
    let mut thread_ids: Vec<&str> = refs.iter().map(|r| r.thread_id.as_str()).collect();
    thread_ids.sort_unstable();
    thread_ids.dedup();
    if !thread_ids.is_empty() {
        sqlx::query(r#"SELECT id FROM threads WHERE id = ANY($1) ORDER BY id FOR UPDATE"#)
            .bind(&thread_ids)
            .fetch_all(&mut *tx)
            .await?;
    }
    rich_rows(tx, &refs).await
}

fn new_message_id() -> Result<String, sqlx::Error> {
    rakazo_auth::generate_session_token()
        .map_err(|_| sqlx::Error::Configuration("could not generate a message id".into()))
}

/// Allocate the next thread event number and write one
/// event, as `append_cancellation_event` does for its
/// fixed shape (S4, S5).
async fn append_thread_event(
    tx: &mut PgConnection,
    thread_id: &str,
    bot_id: &str,
    ty: &str,
    payload: serde_json::Value,
    run_id: Option<&str>,
) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar(
        r#"WITH numbered AS (
               UPDATE threads t
               SET "nextEventSeq" = GREATEST(t."nextEventSeq",
                   COALESCE((SELECT MAX(e.seq) + 1 FROM events e WHERE e."threadId" = t.id), 0)) + 1
               WHERE t.id = $1
               RETURNING t."spaceId", t."nextEventSeq" - 1 AS seq
           )
           INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
           SELECT 'evt_' || gen_random_uuid(), "spaceId", $1, $2, seq, $3, $4, $5
           FROM numbered RETURNING seq"#,
    )
    .bind(thread_id)
    .bind(bot_id)
    .bind(ty)
    .bind(payload)
    .bind(run_id)
    .fetch_one(&mut *tx)
    .await
}

