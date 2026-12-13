use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rakazo_adapters::AbortSignal;
use rakazo_core::runs::{RunStatus, next_fence};
use rakazo_db::ClaimedJob;
use rakazo_db::run_settlement::StartOutcome;

use super::JobContext;
use crate::run_store::{RunRecord, RunStore, StoreResult};

pub(super) async fn claim(
    store: &RunStore,
    record: &RunRecord,
    job: &ClaimedJob,
) -> StoreResult<StartOutcome> {
    match store {
        RunStore::Pg(pg) => {
            pg.start(&record.run_id, record.fence, &job.locked_by, Some(job))
                .await
        }
        RunStore::Memory(memory) => {
            let mut fence = record.fence;
            match record.status {
                RunStatus::Queued => {
                    if !memory.transition_fenced(&record.run_id, RunStatus::Leased, fence)? {
                        return Ok(StartOutcome::Unavailable);
                    }
                    fence = next_fence(fence);
                }
                RunStatus::Leased => {}
                RunStatus::Running => {
                    return Ok(memory
                        .bump_fence(&record.run_id, fence)?
                        .map_or(StartOutcome::Unavailable, StartOutcome::Started));
                }
                _ => return Ok(StartOutcome::Unavailable),
            }
            let started = memory.transition_fenced(&record.run_id, RunStatus::Running, fence)?;
            Ok(if started {
                StartOutcome::Started(next_fence(fence))
            } else {
                StartOutcome::Unavailable
            })
        }
    }
}

pub(super) struct Heartbeat(tokio::task::JoinHandle<()>);

impl Heartbeat {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        store: &Arc<RunStore>,
        ctx: &JobContext,
        job: &ClaimedJob,
        run_id: &str,
        fence: i64,
        lease_lost: &Arc<AtomicBool>,
        run_signal: &AbortSignal,
        renew_interval: Duration,
    ) -> Self {
        let store_hb = Arc::clone(store);
        let queue_hb = Arc::clone(&ctx.queue);
        let job_hb = job.clone();
        let lost_hb = Arc::clone(lease_lost);
        let signal_hb = run_signal.clone();
        let drain_hb = ctx.drain.clone();
        let run_id_hb = run_id.to_owned();
        Self(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            let mut last_renew = tokio::time::Instant::now();
            loop {
                tick.tick().await;
                if drain_hb.is_aborted() || lost_hb.load(Ordering::SeqCst) {
                    signal_hb.abort();
                    break;
                }
                if last_renew.elapsed() >= renew_interval {
                    last_renew = tokio::time::Instant::now();
                    let renewed = queue_hb.renew(&job_hb).await.unwrap_or(false);
                    let renewed = renewed
                        && match &*store_hb {
                            RunStore::Pg(pg) => pg.touch(&run_id_hb, fence, Some(&job_hb)).await,
                            RunStore::Memory(memory) => memory.touch_fenced(&run_id_hb, fence),
                        }
                        .unwrap_or(false);
                    if !renewed {
                        tracing::warn!(run_id = %run_id_hb, "lease heartbeat lost; aborting turn");
                        lost_hb.store(true, Ordering::SeqCst);
                        signal_hb.abort();
                        break;
                    }
                }
            }
        }))
    }

    pub(super) fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.abort();
    }
}
