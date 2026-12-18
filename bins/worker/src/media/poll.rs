//! The `media.poll` job and its recovery pass (PAG-17): check one
//! submitted video for the chat that asked, post it when finished,
//! report it failed when expired or unreachable, and queue one
//! follow-up turn on the outcome. TS root:
//! `media-video-poll.ts` (V), registered as `media.poll` in
//! `background-job-handlers.ts` behind the paused-space hold.
//!
//! The job row is the outbox: a lost enqueue is recovered by
//! [`reconcile_media_videos`], and every state change is a
//! conditional update, so two checks at once still post, charge,
//! and wake exactly once.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rakazo_adapters::media::MediaSignal;
use rakazo_db::media_jobs::{
    MediaJobSource, MediaRunRef, close_failed_in, fail_pending_in, queue_wake, recipient_remains,
};
use serde_json::json;
use sqlx::PgConnection;

use super::deliver::{Delivery, HookError, SettledHook};
use super::generate::{GenerateError, MediaToolKind, generate_media_from_tool};
use super::source::{SourceError, media_video_provider_for_source};
use super::{MediaDeps, media_poll_job, next_media_poll_at, schedule_media_poll};
use crate::dispatch::{HandlerOutcome, JobContext, JobHandler};
use rakazo_db::ClaimedJob;

/// A short video takes minutes; one still unfinished after this is
/// reported as failed (Q9).
pub const MEDIA_POLL_DEADLINE_SECS: i64 = 60 * 60;
/// A poll lock held this long belongs to a worker that died (Q8).
const ABANDONED_POLL_LOCK_SECS: i64 = 10 * 60;
/// How long past the deadline provider errors are retried before
/// the video is reported failed (Q9).
const ERROR_GRACE_SECS: i64 = 15 * 60;
/// Longer than the widest poll interval, so a job left this long
/// lost its scheduled poll (Q11).
const STALLED_SECS: i64 = 10 * 60;
/// The paused-space recheck delay (TOOL-13 hold, Q12).
const PAUSED_HOLD_SECS: i64 = 10 * 60;
/// One look's time limit (Q5).
const POLL_LOOK_SECS: u64 = 5 * 60;

/// The follow-up prompt (TS `mediaVideoWakePrompt`, Q7).
pub fn media_video_wake_prompt(job_id: &str, completed: bool) -> String {
    if completed {
        format!("Video job {job_id} finished and is attached to the chat.")
    } else {
        format!("Video job {job_id} failed. Do not resubmit unless the user asks.")
    }
}

/// Queue one turn for the bot on the outcome, after the settling
/// transaction commits (TS `wakeRun`).
async fn enqueue_wake(deps: &MediaDeps, wake_run_id: &str) {
    let job = rakazo_db::Job {
        name: "run.continue".to_owned(),
        payload: json!({ "runId": wake_run_id }),
        queue_name: None,
        available_at: None,
        max_attempts: None,
        replace_key: Some(format!("run:{wake_run_id}")),
    };
    if let Err(error) = deps.queue.enqueue(&job).await {
        tracing::warn!(%error, run_id = wake_run_id, "media wake enqueue failed");
    }
}

/// Why a poll could not finish: a paused space waits held (Q12);
/// anything else is a handler failure the queue retries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollError {
    Paused,
    Other(String),
}

type PollResult<T> = Result<T, PollError>;

fn paused_or_other(error: &rakazo_db::DbError, what: &str) -> PollError {
    match error {
        rakazo_db::DbError::Sqlx(inner) if rakazo_db::error::is_space_paused(inner) => {
            PollError::Paused
        }
        other => PollError::Other(format!("{what}: {other}")),
    }
}

/// The poll's settled hook (TS `onSettled`): re-check the
/// recipient inside the settling transaction; queue the follow-up
/// turn there too, so message, final state, and turn commit or
/// roll back together (Q6, Q7).
struct PollHook {
    job_id: String,
    run: MediaRunRef,
    thread_generation: Option<i64>,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    wake_run_id: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl SettledHook for PollHook {
    async fn on_settled(
        &self,
        tx: &mut PgConnection,
        completed: bool,
    ) -> Result<(), HookError> {
        if !recipient_remains(tx, &self.run, self.thread_generation)
            .await
            .map_err(|error| HookError::Other(error.to_string()))?
        {
            // Undo the post; the next check finds the recipient
            // gone and closes the job (Q6). A failure needs no
            // turn when nobody is left to tell.
            if completed {
                return Err(HookError::RecipientGone);
            }
            return Ok(());
        }
        let prompt = media_video_wake_prompt(&self.job_id, completed);
        let wake = queue_wake(tx, self.ring.as_ref(), &self.job_id, &self.run, &prompt)
            .await
            .map_err(|error| match &error {
                rakazo_db::DbError::Sqlx(inner) if rakazo_db::error::is_space_paused(inner) => {
                    HookError::Paused
                }
                other => HookError::Other(other.to_string()),
            })?;
        *self.wake_run_id.lock().expect("wake cell poisoned") = wake;
        Ok(())
    }
}

async fn recipient_still_there(
    deps: &MediaDeps,
    run: &MediaRunRef,
    thread_generation: Option<i64>,
) -> PollResult<bool> {
    let mut tx = deps
        .pool
        .begin()
        .await
        .map_err(|error| PollError::Other(error.to_string()))?;
    let remains = recipient_remains(&mut tx, run, thread_generation)
        .await
        .map_err(|error| paused_or_other(&error, "media recipient check failed"))?;
    tx.rollback()
        .await
        .map_err(|error| PollError::Other(error.to_string()))?;
    Ok(remains)
}

/// Check one submitted video (Q2–Q10). `Held` means the space
/// paused: the handler waits without using an attempt.
pub async fn poll_media_video(deps: &MediaDeps, job_id: &str) -> PollResult<()> {
    let source_deps = deps.source_deps();
    let loaded = deps
        .jobs
        .load_poll_job(job_id)
        .await
        .map_err(|error| PollError::Other(error.to_string()))?;
    let Some(loaded) = loaded else {
        return Ok(());
    };
    let job = loaded.job;
    let run = loaded.run;
    let created_at = job.created_at;

    let source = MediaJobSource::from_request(&job.request);
    let provider = match &source {
        Some(source) => media_video_provider_for_source(&source_deps, &run.user_id, source)
            .await
            .map_err(|error| match error {
                SourceError::Unavailable => {
                    PollError::Other("media secret store unavailable".to_owned())
                }
                SourceError::Other(message) => PollError::Other(message),
            })?,
        None => None,
    };
    // A hosted job waits for the deployment to offer video again;
    // one whose connection is gone or whose source is unreadable
    // can never finish, so it is reported failed below (Q3).
    let lost = provider
        .as_ref()
        .is_none_or(|provider| !provider.capabilities().video);
    if lost && source == Some(MediaJobSource::Hosted) {
        return Ok(());
    }

    let thread_generation = match job.request.get("threadGeneration") {
        Some(value) => value.as_i64().or_else(|| value.as_f64().map(|n| n as i64)),
        None => None,
    };
    let now = Utc::now();
    let expired = now.signed_duration_since(created_at).num_seconds() >= MEDIA_POLL_DEADLINE_SECS;

    // Nobody is left to tell once the bot or its owner is gone or
    // the chat was cleared. A job saved before background delivery
    // existed is closed quietly once overdue (Q4).
    let silently_close = (thread_generation.is_none() && expired)
        || !recipient_still_there(deps, &run, thread_generation).await?;
    if silently_close {
        let mut tx = deps
            .pool
            .begin()
            .await
            .map_err(|error| PollError::Other(error.to_string()))?;
        close_failed_in(&mut tx, &job.id)
            .await
            .map_err(|error| paused_or_other(&error, "media job close failed"))?;
        tx.commit()
            .await
            .map_err(|error| PollError::Other(error.to_string()))?;
        return Ok(());
    }

    let wake_run_id = Arc::new(Mutex::new(None::<String>));
    let hook = Arc::new(PollHook {
        job_id: job.id.clone(),
        run: run.clone(),
        thread_generation,
        ring: deps.ring.clone(),
        wake_run_id: Arc::clone(&wake_run_id),
    });

    // Give up (Q8): pending, or polling untouched for ten minutes,
    // becomes failed with the follow-up turn in the same
    // transaction. A look in progress is left alone.
    let fail = || {
        let deps_jobs = deps.jobs.clone();
        let hook = Arc::clone(&hook);
        let job_id = job.id.clone();
        async move {
            let mut tx = deps_jobs
                .pool()
                .begin()
                .await
                .map_err(|error| PollError::Other(error.to_string()))?;
            let failed = fail_pending_in(
                &mut tx,
                &job_id,
                Utc::now() - chrono::Duration::seconds(ABANDONED_POLL_LOCK_SECS),
            )
            .await
            .map_err(|error| paused_or_other(&error, "media job give-up failed"))?;
            if failed {
                hook.on_settled(&mut tx, false).await.map_err(|error| match error {
                    HookError::Paused => PollError::Paused,
                    HookError::RecipientGone => {
                        PollError::Other("media recipient gone".to_owned())
                    }
                    HookError::Other(message) => PollError::Other(message),
                })?;
            }
            tx.commit()
                .await
                .map_err(|error| PollError::Other(error.to_string()))?;
            Ok::<bool, PollError>(failed)
        }
    };

    if source.is_none() || provider.is_none() || lost {
        if !fail().await? {
            schedule_media_poll(&deps.queue, &job.id, created_at).await;
        }
        let wake = wake_run_id.lock().expect("wake cell poisoned").clone();
        if let Some(wake) = wake {
            enqueue_wake(deps, &wake).await;
        }
        return Ok(());
    }
    let provider = provider.expect("checked above");
    let source = source.expect("checked above");

    let operation_id = format!("media.poll:{}", job.id);
    let signal = MediaSignal::new();
    let canceller = {
        let signal = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(POLL_LOOK_SECS)).await;
            signal.cancel();
        })
    };
    let delivery = Delivery {
        jobs: deps.jobs.clone(),
        files: deps.files.clone(),
        ring: deps.ring.clone(),
        run: run.clone(),
        group_id: loaded.group_id.clone(),
        operation_id: operation_id.clone(),
        after_run: true,
        provider_id: provider.id().to_owned(),
        on_settled: Some({
            let delivery_hook: Arc<dyn SettledHook> = hook.clone();
            delivery_hook
        }),
    };
    let args = json!({ "jobId": job.id });
    let result = generate_media_from_tool(
        &deps.jobs,
        &delivery,
        super::generate::GenerateRequest {
            kind: MediaToolKind::Video,
            args: &args,
            execution_id: &operation_id,
            recover_only: true,
            images: Vec::new(),
            provider,
            source,
            run: run.clone(),
            thread_generation,
            price: None,
            signal: &signal,
        },
    )
    .await;
    canceller.abort();

    let outcome = match result {
        Ok(outcome) => outcome,
        Err(GenerateError::Paused) => return Err(PollError::Paused),
        Err(GenerateError::Aborted) => {
            return Err(PollError::Other("media poll aborted".to_owned()));
        }
    };
    let mut settled = outcome.is_settled();
    // A final check that errored is no answer; keep trying a
    // little longer before giving up (Q9).
    let unanswered = outcome.is_error();
    let age_secs = Utc::now()
        .signed_duration_since(created_at)
        .num_seconds();
    if !settled
        && expired
        && (!unanswered || age_secs >= MEDIA_POLL_DEADLINE_SECS + ERROR_GRACE_SECS)
    {
        settled = fail().await?;
    }
    // Still running, briefly locked by another check, or a
    // provider error: try again later (Q10).
    if !settled {
        schedule_media_poll(&deps.queue, &job.id, created_at).await;
    }
    let wake = wake_run_id.lock().expect("wake cell poisoned").clone();
    if let Some(wake) = wake {
        enqueue_wake(deps, &wake).await;
    }
    Ok(())
}

/// Re-enqueue unfinished videos whose poll was lost, for example
/// to a worker restart (Q11). A healthy job is checked at least
/// every five minutes, so only one untouched for longer is picked
/// up; a scheduled poll is left alone.
pub async fn reconcile_media_videos(deps: &MediaDeps) {
    // Without hosted video only a connection's jobs can progress;
    // hosted ones wait, unpolled (Q3).
    let only_connection = deps
        .hosted
        .as_ref()
        .is_none_or(|hosted| !hosted.capabilities().video);
    let now = Utc::now();
    let updated_before = now - chrono::Duration::seconds(STALLED_SECS);
    let mut after: Option<(DateTime<Utc>, String)> = None;
    loop {
        let page = match deps
            .jobs
            .stalled_video_jobs(
                only_connection,
                updated_before,
                after.as_ref().map(|(at, id)| (*at, id.as_str())),
                100,
            )
            .await
        {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(%error, "media recovery scan failed");
                return;
            }
        };
        for job in &page {
            let poll = media_poll_job(&job.id, next_media_poll_at(job.created_at, now));
            if let Err(error) = deps
                .queue
                .enqueue_keep_existing(
                    &poll,
                    Some(now - chrono::Duration::seconds(ABANDONED_POLL_LOCK_SECS)),
                )
                .await
            {
                tracing::warn!(%error, "media.job_id" = job.id.as_str(), "media.poll_recovery_deferred");
            }
        }
        if page.len() < 100 {
            return;
        }
        let last = page.last().expect("full page");
        after = Some((last.updated_at, last.id.clone()));
    }
}

/// The recovery pass beside the other periodic passes, never twice
/// at once (Q11): a 30-second tick like the job reconciler's.
pub fn spawn_reconcile_loop(
    deps: Arc<MediaDeps>,
    stopping: rakazo_adapters::AbortSignal,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while !stopping.is_aborted() {
            reconcile_media_videos(&deps).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !stopping.is_aborted() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    })
}

/// `media.poll` behind the paused-space hold (Q12, TOOL-13): a
/// paused space waits ten minutes without using an attempt, and a
/// pause between the look and the follow-up (RKZ01) waits the same
/// way. A job without a row is done.
pub fn media_poll_handler(deps: Arc<MediaDeps>) -> JobHandler {
    Arc::new(move |_ctx: JobContext, job: ClaimedJob| {
        let deps = Arc::clone(&deps);
        Box::pin(async move {
            let Some(job_id) = job
                .payload
                .get("jobId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                return Err("media.poll payload has no jobId".to_owned());
            };
            let space_id = deps
                .jobs
                .owner_space_of_job(&job_id)
                .await
                .map_err(|error| error.to_string())?;
            let Some(space_id) = space_id else {
                return Ok(HandlerOutcome::Ack);
            };
            // A failed pause check counts as a failed attempt,
            // not as "not paused" (TOOL-13 T13-8): the error rides
            // out and the queue nacks it.
            if deps
                .jobs
                .space_paused(&space_id)
                .await
                .map_err(|error| error.to_string())?
            {
                return Ok(HandlerOutcome::Hold {
                    delay_secs: PAUSED_HOLD_SECS,
                });
            }
            match poll_media_video(&deps, &job_id).await {
                Ok(()) => Ok(HandlerOutcome::Ack),
                Err(PollError::Paused) => Ok(HandlerOutcome::Hold {
                    delay_secs: PAUSED_HOLD_SECS,
                }),
                Err(PollError::Other(message)) => Err(message),
            }
        })
    })
}
