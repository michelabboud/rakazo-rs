use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use rakazo_adapters::AbortSignal;
use rakazo_db::ClaimedJob;

use super::JobContext;
use crate::run_store::RunStore;

pub(super) struct Heartbeat(tokio::task::JoinHandle<()>);

impl Heartbeat {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        store: &Arc<RunStore>,
        ctx: &JobContext,
        job: &ClaimedJob,
        run_id: &str,
        fence_shared: &Arc<AtomicI64>,
        lease_lost: &Arc<AtomicBool>,
        run_signal: &AbortSignal,
        renew_interval: Duration,
    ) -> Self {
        let store_hb = Arc::clone(store);
        let queue_hb = Arc::clone(&ctx.queue);
        let job_hb = job.clone();
        let lost_hb = Arc::clone(lease_lost);
        let fence_hb = Arc::clone(fence_shared);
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
                    let current = fence_hb.load(Ordering::SeqCst);
                    let touched = store_hb
                        .touch_fenced(&run_id_hb, current)
                        .await
                        .unwrap_or(false);
                    let renewed = touched && queue_hb.renew(&job_hb).await.unwrap_or(false);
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
