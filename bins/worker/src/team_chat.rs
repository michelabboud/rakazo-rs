//! MSG-14: the team-chat backup engage job and the
//! stalled-message sweep (TS `TeamChat.engageJob` and
//! `TeamChat.sweepStalled` in the adapters' team-chat
//! module): a message whose receiving process could not
//! finish is answered here, and messages whose jobs are
//! gone get their job back, one page per pass.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{NaiveDateTime, Utc};
use serde_json::json;
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::Job;
use rakazo_db::queue::PgJobQueue;
use rakazo_db::team_chat::{
    STALLED_MS, SWEEP_BATCH, TeamChatRepository, team_chat_ambient_job, team_chat_engage_job,
};
use rakazo_db::team_chat_sweep::enqueue_recover;

use crate::dispatch::{HandlerOutcome, JobHandler};

/// The backup engage task (TS `teamChatEngageJob`).
pub const ENGAGE_TASK: &str = "team_chat.engage";

/// The engage job handler: mirror the message, then
/// answer it by its status (TS `engageJob`). Failures
/// retry on the job's attempts.
pub fn engage_handler(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        let ring = ring.clone();
        Box::pin(async move {
            let raw = if job.payload.get("externalMessageId").is_some() {
                &job.payload
            } else {
                job.payload.get("json").unwrap_or(&job.payload)
            };
            let Some(external_id) = raw
                .get("externalMessageId")
                .and_then(serde_json::Value::as_str)
            else {
                return Ok(HandlerOutcome::Ack);
            };
            let external_id = external_id.to_owned();
            let repo = match ring {
                Some(ring) => TeamChatRepository::with_keyring(pool, Some(ring)),
                None => TeamChatRepository::new(pool),
            };
            repo.engage_job(&external_id)
                .await
                .map_err(|error| error.to_string())?;
            Ok(HandlerOutcome::Ack)
        })
    })
}

/// The reply job for a finished run (TS
/// `messagingReplyJob`).
fn messaging_reply_job(run_id: &str, available_at: chrono::DateTime<Utc>) -> Job {
    Job {
        name: "messaging.reply".to_owned(),
        payload: json!({ "runId": run_id }),
        queue_name: None,
        available_at: Some(available_at),
        max_attempts: None,
        replace_key: Some(format!("messaging.reply:{run_id}")),
    }
}

/// One sweep pass (TS `sweepStalled`): waiting messages
/// too long untouched get their job back, a finished run
/// gets its reply job; a job still waiting is left
/// alone, one locked past the stall line is replaced.
/// The cursor walks one page at a time so messages that
/// stay stalled cannot hide the ones behind them.
pub async fn sweep_pass(
    repo: &TeamChatRepository,
    queue: &PgJobQueue,
    cursor: &Mutex<Option<(NaiveDateTime, String)>>,
    now: chrono::DateTime<Utc>,
) -> Result<(), String> {
    let before = now - chrono::Duration::milliseconds(STALLED_MS);
    let held = cursor.lock().expect("sweep cursor lock").clone();
    let page = repo
        .sweep_page(before.naive_utc(), held)
        .await
        .map_err(|error| error.to_string())?;
    let next = if page.len() as i64 >= SWEEP_BATCH {
        page.last().map(|row| (row.updated_at, row.id.clone()))
    } else {
        None
    };
    *cursor.lock().expect("sweep cursor lock") = next;
    for row in &page {
        let job = match row.status.as_str() {
            "running" => match &row.run_id {
                Some(run_id) => messaging_reply_job(run_id, now),
                None => continue,
            },
            "observed" => team_chat_ambient_job(&row.conversation_id, now),
            _ => team_chat_engage_job(&row.id, now),
        };
        enqueue_recover(queue, &job, before)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The stalled sweep loop, one page per tick beside the
/// outbound sweep (TS rides the job reconciler).
pub fn spawn_sweep_loop(
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
    stopping: rakazo_adapters::AbortSignal,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let repo = match ring {
            Some(ring) => TeamChatRepository::with_keyring(pool.clone(), Some(ring)),
            None => TeamChatRepository::new(pool.clone()),
        };
        let queue = PgJobQueue::new(pool);
        let cursor = Mutex::new(None);
        while !stopping.is_aborted() {
            if let Err(error) = sweep_pass(&repo, &queue, &cursor, Utc::now()).await {
                tracing::warn!(error = %error, "team chat sweep failed");
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !stopping.is_aborted() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    })
}
