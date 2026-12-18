//! Media generation in the worker (PAG-16, PAG-17): where a run's
//! pictures and videos come from ([`source`]), the one generation
//! path both the tools and the background poll share ([`generate`]),
//! delivery to the chat ([`deliver`]), and the `media.poll` job with
//! its recovery pass ([`poll`]).
//!
//! TS roots: `packages/adapters/src/media/{media-sources,
//! media-generation-tools,media-video-poll,media-spend}.ts`.

pub mod deliver;
pub mod generate;
pub mod pictures;
pub mod poll;
pub mod source;

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use rakazo_adapters::media::{MediaProvider, MediaTransport, SafeMediaTransport};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::media_jobs::MediaJobs;
use rakazo_db::run_artifacts::FileDeps;
use rakazo_db::Job;
use sqlx::PgPool;

use crate::queue::WorkerQueue;

/// The queue task that checks one submitted video (Q1).
pub const MEDIA_POLL_TASK: &str = "media.poll";

/// Everything media work needs beside the database: the queue, the
/// shared file store, the content ring, the secret-store key, the
/// deployment's hosted provider, and the network transport.
#[derive(Clone)]
pub struct MediaDeps {
    pub pool: PgPool,
    pub jobs: MediaJobs,
    pub queue: Arc<WorkerQueue>,
    pub files: FileDeps,
    pub ring: Option<Arc<ContentKeyRing>>,
    /// The `ENCRYPTION_KEY` the secret store opens rows with.
    pub secret_key: Option<String>,
    pub hosted: Option<Arc<dyn MediaProvider>>,
    pub transport: Arc<dyn MediaTransport>,
}

impl MediaDeps {
    pub fn new(pool: PgPool, queue: Arc<WorkerQueue>, hosted: Option<Arc<dyn MediaProvider>>) -> Self {
        let ring = ContentKeyRing::from_process_env().map(Arc::new);
        let files = FileDeps::new(pool.clone(), ring.clone());
        let secret_key = std::env::var("ENCRYPTION_KEY")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        Self {
            jobs: MediaJobs::new(pool.clone()),
            pool,
            queue,
            files,
            ring,
            secret_key,
            hosted,
            transport: Arc::new(SafeMediaTransport::new()),
        }
    }

    pub fn source_deps(&self) -> source::MediaSourceDeps {
        source::MediaSourceDeps {
            pool: self.pool.clone(),
            secret_key: self.secret_key.clone(),
            transport: Arc::clone(&self.transport),
            hosted: self.hosted.clone(),
        }
    }
}

/// The `media.poll` job for one video job (Q1): payload `{jobId}`,
/// replace key `media.poll:<jobId>`.
pub fn media_poll_job(job_id: &str, available_at: DateTime<Utc>) -> Job {
    Job {
        name: MEDIA_POLL_TASK.to_owned(),
        payload: serde_json::json!({ "jobId": job_id }),
        queue_name: None,
        available_at: Some(available_at),
        max_attempts: None,
        replace_key: Some(format!("{MEDIA_POLL_TASK}:{job_id}")),
    }
}

/// When to look at a video next (Q1): soon after submission, then
/// less often as the job ages — a fifth of its age, at least 10 s,
/// at most 5 min.
pub fn next_media_poll_at(created_at: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    let age_ms = (now - created_at).num_milliseconds();
    let delay_ms = (age_ms / 5).clamp(10_000, 5 * 60_000);
    now + Duration::milliseconds(delay_ms)
}

/// Put the next look at a video into the queue (TS
/// `scheduleMediaPoll`): a queue failure is logged only — the job
/// row is the outbox and the recovery pass finds it again.
pub async fn schedule_media_poll(queue: &WorkerQueue, job_id: &str, created_at: DateTime<Utc>) {
    let job = media_poll_job(job_id, next_media_poll_at(created_at, Utc::now()));
    if let Err(error) = queue.enqueue(&job).await {
        tracing::warn!(%error, "media.job_id" = job_id, "media.poll_deferred");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    #[test]
    fn next_poll_at_waiting_times() {
        // Q1 acceptance 1: ages 0 s, 2 min, 30 min.
        assert_eq!(next_media_poll_at(at(1_000), at(1_000)), at(1_010));
        assert_eq!(next_media_poll_at(at(1_000), at(1_120)), at(1_144));
        assert_eq!(next_media_poll_at(at(1_000), at(2_800)), at(3_100));
    }
}
