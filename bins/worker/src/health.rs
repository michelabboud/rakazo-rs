//! TS source: ~/projects/rakazo/apps/worker/src/health.ts
//! TS source: ~/projects/rakazo/apps/worker/src/health-check.ts
//!
//! Worker heartbeat file, ported exactly: a fresh temp file (`wx` create,
//! mode 0600) renamed over `/tmp/rakazo-worker-health.json` every 30 s, so
//! an entry another process planted at the path is never written through.
//! Docker's health check runs `health-check.ts`, which exits non-zero
//! unless [`worker_health_is_fresh`] passes: heartbeat within 90 s,
//! reconciled within 300 s, and no job-runner outage older than
//! [`JOBS_DOWN_LIMIT_MS`] (5 min, longer than any database-blip relaunch).
//!
//! One field differs: TS embeds `logSinkHealth()` telemetry; the Rust
//! logging crate ports redaction only (sinks are a later wave), so the
//! field is written as null until a sink health port exists.

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::task::JoinHandle;

/// TS `WORKER_HEALTH_FILE`.
pub const WORKER_HEALTH_FILE: &str = "/tmp/rakazo-worker-health.json";
/// Longer than the relaunches a database blip causes, so those never count as down.
pub const JOBS_DOWN_LIMIT_MS: i64 = 5 * 60_000;
/// TS `setInterval(..., 30_000)`.
pub const HEALTH_INTERVAL: Duration = Duration::from_secs(30);

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Shared heartbeat state: last completed reconcile/dispatch-loop pass and
/// when the job runner last went down (None while it is up).
#[derive(Clone, Debug)]
pub struct HealthStatus {
    reconciled_ms: Arc<AtomicI64>,
    jobs_down_since_ms: Arc<Mutex<Option<i64>>>,
}

impl HealthStatus {
    pub fn new(reconciled_ms: i64) -> Self {
        Self {
            reconciled_ms: Arc::new(AtomicI64::new(reconciled_ms)),
            jobs_down_since_ms: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_reconciled(&self, ms: i64) {
        self.reconciled_ms.store(ms, Ordering::SeqCst);
    }

    pub fn reconciled(&self) -> i64 {
        self.reconciled_ms.load(Ordering::SeqCst)
    }

    /// Record the start of an outage; repeated failures keep the first
    /// timestamp so the down duration is measured from the real start.
    pub fn mark_jobs_down(&self) {
        let mut down = self
            .jobs_down_since_ms
            .lock()
            .expect("health lock poisoned");
        if down.is_none() {
            *down = Some(now_ms());
        }
    }

    pub fn mark_jobs_up(&self) {
        *self
            .jobs_down_since_ms
            .lock()
            .expect("health lock poisoned") = None;
    }

    pub fn jobs_down_since(&self) -> Option<i64> {
        *self
            .jobs_down_since_ms
            .lock()
            .expect("health lock poisoned")
    }
}

/// The heartbeat JSON body (TS `publish`): heartbeat, reconciled,
/// jobsDownSince, telemetry.
pub fn health_json(status: &HealthStatus, now: i64) -> String {
    json!({
        "heartbeat": now,
        "reconciled": status.reconciled(),
        "jobsDownSince": status.jobs_down_since(),
        "telemetry": Value::Null,
    })
    .to_string()
}

/// Write `contents` to a fresh temp file beside `file`, then rename over
/// it. `create_new` refuses a taken name and rename replaces the entry
/// itself, never following a planted symlink at the destination. The op
/// is short and synchronous; the heartbeat loop calls it inline.
pub fn write_heartbeat(file: &str, contents: &str) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let temporary = format!(
        "{file}.{:x}",
        nanos ^ unique.wrapping_mul(0x9e37_79b9) ^ ((std::process::id() as u64) << 32)
    );
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> std::io::Result<()> {
        let mut handle = options.open(&temporary)?;
        handle.write_all(contents.as_bytes())?;
        drop(handle);
        std::fs::rename(&temporary, file)
    })();
    if result.is_err() {
        // A failed write/rename would otherwise strand one temp per attempt.
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// `health-check.ts` freshness, ported exactly (90 s heartbeat, 300 s
/// reconciled, 5 s future tolerance, stale jobs-down fails).
pub fn worker_health_is_fresh(value: &Value, now: i64) -> bool {
    let Some(health) = value.as_object() else {
        return false;
    };
    if let Some(down) = health.get("jobsDownSince").and_then(Value::as_i64)
        && now - down > JOBS_DOWN_LIMIT_MS
    {
        return false;
    }
    let checks: [(&str, i64); 2] = [("heartbeat", 90_000), ("reconciled", 300_000)];
    checks.iter().all(|(key, limit)| {
        let Some(ts) = health.get(*key).and_then(Value::as_f64) else {
            return false;
        };
        ts.is_finite() && ts > 0.0 && ts <= (now + 5_000) as f64 && now as f64 - ts <= *limit as f64
    })
}

/// Handle for the background heartbeat loop; `stop` clears the interval
/// and unlinks the health file (TS stop function).
pub struct WorkerHealth {
    stopped: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    file: String,
}

impl WorkerHealth {
    pub async fn stop(mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
        remove_health_file(&self.file);
    }
}

/// Start publishing every `interval` (immediately first), calling
/// `on_jobs_down(down_ms)` when the runner has been down past the limit.
pub fn start_worker_health(
    status: HealthStatus,
    file: &str,
    interval: Duration,
    on_jobs_down: Arc<dyn Fn(i64) + Send + Sync>,
) -> WorkerHealth {
    let stopped = Arc::new(AtomicBool::new(false));
    let task_stop = Arc::clone(&stopped);
    let file = file.to_string();
    let task_file = file.clone();
    let handle = tokio::spawn(async move {
        let publish = |status: &HealthStatus| {
            let now = now_ms();
            if let Some(since) = status.jobs_down_since()
                && now - since > JOBS_DOWN_LIMIT_MS
            {
                on_jobs_down(now - since);
            }
            let body = health_json(status, now);
            if let Err(error) = write_heartbeat(&task_file, &body) {
                tracing::error!(%error, "worker heartbeat failed");
            }
        };
        publish(&status);
        while !task_stop.load(Ordering::SeqCst) {
            // Poll the stop flag during the wait (TS `clearInterval`
            // stops at once): with a 30 s interval a plain sleep would
            // strand shutdown for the rest of the period.
            let deadline = tokio::time::Instant::now() + interval;
            while !task_stop.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if task_stop.load(Ordering::SeqCst) {
                break;
            }
            publish(&status);
        }
    });
    WorkerHealth {
        stopped,
        handle: Some(handle),
        file,
    }
}

/// Remove the health file if present (part of TS stop; also used by tests).
pub fn remove_health_file(file: &str) {
    let _ = std::fs::remove_file(file);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_path(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "rakazo-worker-health-{tag}-{}.json",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn freshness_matches_health_check_rules() {
        let now = 1_000_000i64;
        let fresh =
            json!({"heartbeat": now - 1_000, "reconciled": now - 60_000, "jobsDownSince": null});
        assert!(worker_health_is_fresh(&fresh, now));
        // Stale heartbeat (past 90 s) fails.
        let stale = json!({"heartbeat": now - 91_000, "reconciled": now, "jobsDownSince": null});
        assert!(!worker_health_is_fresh(&stale, now));
        // Stale reconciled (past 300 s) fails.
        let stale = json!({"heartbeat": now, "reconciled": now - 301_000, "jobsDownSince": null});
        assert!(!worker_health_is_fresh(&stale, now));
        // Runner down past 5 min fails even with fresh timestamps.
        let down = json!({"heartbeat": now, "reconciled": now, "jobsDownSince": now - JOBS_DOWN_LIMIT_MS - 1});
        assert!(!worker_health_is_fresh(&down, now));
        // Future timestamps past the 5 s tolerance fail; non-objects fail.
        let future = json!({"heartbeat": now + 60_000, "reconciled": now, "jobsDownSince": null});
        assert!(!worker_health_is_fresh(&future, now));
        assert!(!worker_health_is_fresh(&Value::Null, now));
        assert!(!worker_health_is_fresh(&json!("nope"), now));
    }

    #[test]
    fn heartbeat_writes_fresh_json_via_temp_rename() {
        let file = test_path("write");
        remove_health_file(&file);
        let status = HealthStatus::new(now_ms());
        write_heartbeat(&file, &health_json(&status, now_ms())).expect("heartbeat write");
        let body: Value =
            serde_json::from_str(&std::fs::read_to_string(&file).expect("read back")).unwrap();
        assert!(worker_health_is_fresh(&body, now_ms()), "{body}");
        assert_eq!(body["jobsDownSince"], Value::Null);
        remove_health_file(&file);
    }

    #[tokio::test]
    async fn background_publisher_writes_and_stop_unlinks() {
        let file = test_path("loop");
        remove_health_file(&file);
        let status = HealthStatus::new(now_ms());
        let down_calls = Arc::new(AtomicI64::new(0));
        let counter = Arc::clone(&down_calls);
        let health = start_worker_health(
            status,
            &file,
            Duration::from_secs(30),
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        // Immediate publish lands without waiting for the first tick,
        // and stop returns promptly despite the 30 s interval (TS
        // clearInterval) with the file unlinked.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !std::path::Path::new(&file).exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            std::path::Path::new(&file).exists(),
            "immediate publish wrote the file"
        );
        tokio::time::timeout(Duration::from_secs(2), health.stop())
            .await
            .expect("stop completes promptly, not after the publish interval");
        assert!(
            !std::path::Path::new(&file).exists(),
            "stop unlinks the health file"
        );
        assert_eq!(down_calls.load(Ordering::SeqCst), 0);
    }
}
