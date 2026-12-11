//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/run-wakeup.ts (`drainRuns`, `RUN_DRAIN_MS`)
//! TS source: ~/projects/rakazo/apps/worker/src/index.ts (`RUN_DRAIN_ENABLED` gate)
//!
//! Run-drain contract: the signal a draining process's runs stop on. It
//! aborts `RUN_DRAIN_MS` (5 minutes) after the shutdown signal does, so a
//! turn in flight can end by itself first, and at once when `end()` is
//! called or when the limit is 0. The worker wires the limit from
//! `RUN_DRAIN_ENABLED === "true"` exactly as index.ts does:
//! `drainRuns(shutdown.signal, RUN_DRAIN_ENABLED ? RUN_DRAIN_MS : 0)`.
//! From the moment shutdown fires the dispatch loop claims no new jobs;
//! the drain signal is the `yield_signal` handed to the agent runtime, so
//! a run past the deadline ends its turn at the next step boundary and
//! is handed back to the queue instead of being cut mid-turn.

use std::time::Duration;

use rakazo_adapters::AbortSignal;
use tokio::task::JoinHandle;

/// TS `RUN_DRAIN_MS`: how long a stopping worker lets its runs finish.
pub const RUN_DRAIN_MS: u64 = 5 * 60_000;

/// The drain deadline for a resolved gate: enabled keeps the full
/// `RUN_DRAIN_MS`, disabled hands runs back immediately (limit 0).
pub fn run_drain_limit_ms(enabled: bool) -> u64 {
    if enabled { RUN_DRAIN_MS } else { 0 }
}

/// Sleep in short polls so a limit of 0 aborts the drain signal promptly
/// after shutdown, matching the TS `setTimeout(end, 0)` arm. [`AbortSignal`]
/// is a plain flag with no async waiter, hence the poll.
async fn wait_until_aborted(signal: &AbortSignal) {
    while !signal.is_aborted() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The drain pair from `drainRuns`: a signal for runs plus `end()`.
pub struct RunDrain {
    signal: AbortSignal,
    watcher: Option<JoinHandle<()>>,
    limit_ms: u64,
}

impl RunDrain {
    pub fn new(stopping: AbortSignal, limit_ms: u64) -> Self {
        let signal = AbortSignal::new();
        let drain_signal = signal.clone();
        let watcher = tokio::spawn(async move {
            wait_until_aborted(&stopping).await;
            if limit_ms > 0 {
                tokio::time::sleep(Duration::from_millis(limit_ms)).await;
            }
            drain_signal.abort();
        });
        Self {
            signal,
            watcher: Some(watcher),
            limit_ms,
        }
    }

    /// Signal handed to runs (`shutdownSignal` in index.ts).
    pub fn signal(&self) -> AbortSignal {
        self.signal.clone()
    }

    pub fn limit_ms(&self) -> u64 {
        self.limit_ms
    }

    /// Abort the drain signal now (TS `end()`), e.g. on a second signal.
    pub fn end(&self) {
        self.signal.abort();
    }

    pub fn is_aborted(&self) -> bool {
        self.signal.is_aborted()
    }

    /// Stop the watcher task (the signal itself stays as-is).
    pub fn shutdown(mut self) {
        if let Some(handle) = self.watcher.take() {
            handle.abort();
        }
    }
}

impl Drop for RunDrain {
    fn drop(&mut self) {
        if let Some(handle) = self.watcher.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn zero_limit_aborts_with_shutdown() {
        let stopping = AbortSignal::new();
        let drain = RunDrain::new(stopping.clone(), 0);
        assert!(!drain.is_aborted());
        stopping.abort();
        // Deadline-style wait: the watcher polls every 10 ms.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !drain.is_aborted() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(drain.is_aborted(), "zero-limit drain aborts with shutdown");
        drain.shutdown();
    }

    #[tokio::test]
    async fn positive_limit_waits_then_end_aborts_at_once() {
        let stopping = AbortSignal::new();
        let drain = RunDrain::new(stopping.clone(), RUN_DRAIN_MS);
        stopping.abort();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            !drain.is_aborted(),
            "turn in flight gets the drain window first"
        );
        drain.end();
        assert!(drain.is_aborted(), "end() aborts immediately");
        drain.shutdown();
    }

    #[test]
    fn gate_maps_to_ts_limits() {
        assert_eq!(RUN_DRAIN_MS, 300_000);
        assert_eq!(run_drain_limit_ms(true), RUN_DRAIN_MS);
        assert_eq!(run_drain_limit_ms(false), 0);
    }
}
