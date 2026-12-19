//! Execution leases for runs (TOOL-43): taking a
//! shared computer's lease and waiting for it (T43-6),
//! renewing it with the run heartbeat (T43-5), holding
//! it for a takeover (T43-7), and letting it go. TS:
//! `waitForRunComputerLease`, `renewComputerExecutionLease`,
//! `holdComputerExecutionLeaseForTakeover` and
//! `releaseComputerExecutionLease` in
//! `computer-lifecycle.ts`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use chrono::Utc;
use sqlx::PgPool;
use tokio::sync::Notify;

use rakazo_adapters::types::AbortSignal;
use rakazo_db::computer_leases::{self, LeaseAcquire};

pub use rakazo_db::computer_leases::{ExecutionLease, OwnedRun};

/// The longest gap between looks without a database
/// signal (TS `UNSIGNALLED_COMPUTER_WAIT_MAX_MS`).
const UNSIGNALLED_WAIT_MAX_MS: u64 = 5_000;
/// The longest gap between looks with one (TS
/// `SIGNALLED_COMPUTER_WAIT_MAX_MS`).
const SIGNALLED_WAIT_MAX_MS: u64 = 30_000;

/// The realtime topic a lease release signals (TS
/// `computerLeaseTopic`).
pub fn computer_lease_topic(computer_id: &str) -> String {
    format!("computer-lease:{computer_id}")
}

/// The screen lease id for a run's lease (TS
/// `screenLeaseIdForRun`): `runId:fence` of the lease
/// when held, else of the run claim itself.
pub fn screen_lease_id_for_run(lease: Option<&ExecutionLease>, run_id: &str, fence: i64) -> String {
    match lease {
        Some(lease) => format!("{}:{}", lease.run_id, lease.fence),
        None => format!("{run_id}:{fence}"),
    }
}

/// One lease taking: the computer and bot it joins, the
/// run taking it, and the worker claim proving ownership.
pub struct RunLeaseInput<'a> {
    pub computer_id: &'a str,
    pub bot_id: &'a str,
    pub run_id: &'a str,
    pub owned: OwnedRun<'a>,
}

/// Why a lease wait ended without a lease.
#[derive(Debug)]
pub enum WaitError {
    /// The bot's computer changed under the waiter
    /// (T43-6).
    Changed,
    /// The run's signal fired during the wait.
    Cancelled,
    /// The database failed.
    Storage(rakazo_db::error::DbError),
}

impl std::fmt::Display for WaitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WaitError::Changed => {
                write!(
                    formatter,
                    "The bot's computer changed; start the task again."
                )
            }
            WaitError::Cancelled => write!(formatter, "computer lease wait cancelled"),
            WaitError::Storage(error) => write!(formatter, "computer lease wait failed: {error}"),
        }
    }
}

impl std::error::Error for WaitError {}

/// One taking attempt (T43-1, T43-4): the shared lease
/// first, the dedicated screen fence when the computer
/// is not shared. `None` means busy: try again later.
pub async fn acquire_once(
    pool: &PgPool,
    input: &RunLeaseInput<'_>,
) -> Result<Option<ExecutionLease>, rakazo_db::error::DbError> {
    let now = crate::claims::cut_to_ms(Utc::now());
    match computer_leases::acquire_execution_lease(
        pool,
        input.computer_id,
        input.bot_id,
        input.run_id,
        Some(input.owned),
        now,
    )
    .await?
    {
        LeaseAcquire::Held(lease) => Ok(Some(lease)),
        LeaseAcquire::Busy => Ok(None),
        LeaseAcquire::NotTeam => {
            match computer_leases::acquire_dedicated_screen_lease_fence(
                pool,
                input.computer_id,
                input.bot_id,
                input.run_id,
                input.owned,
                now,
            )
            .await?
            {
                LeaseAcquire::Held(lease) => Ok(Some(lease)),
                LeaseAcquire::Busy | LeaseAcquire::NotTeam => Ok(None),
            }
        }
    }
}

/// Wait for the run's lease on its bot's computer
/// (T43-3, T43-6): a person's run marks its wait so
/// background runs yield; looks back off from 250 ms,
/// doubled to the signalled or unsignalled cap, and a
/// lease signal wakes the waiter at once (the winner
/// may yield, so the rest restart their backoff).
pub async fn wait_for_run_lease(
    pool: &PgPool,
    input: &RunLeaseInput<'_>,
    signal: &AbortSignal,
) -> Result<ExecutionLease, WaitError> {
    let looks = Arc::new(AtomicU64::new(0));
    let wake = Arc::new(Notify::new());
    let demux = demux_for(pool);
    let topic = computer_lease_topic(input.computer_id);
    let subscriber = Subscriber {
        id: SUBSCRIBER_NEXT.fetch_add(1, Ordering::SeqCst),
        topic: topic.clone(),
        looks: Arc::clone(&looks),
        wake: Arc::clone(&wake),
    };
    let subscriber_id = subscriber.id;
    demux
        .subscribers
        .lock()
        .expect("lease subscribers lock")
        .push(subscriber);
    let outcome = wait_loop(pool, input, signal, &looks, &wake, &demux.signalled).await;
    demux
        .subscribers
        .lock()
        .expect("lease subscribers lock")
        .retain(|entry| entry.id != subscriber_id);
    outcome
}

/// One waiter on one topic: its backoff counter and wake.
struct Subscriber {
    id: u64,
    topic: String,
    looks: Arc<AtomicU64>,
    wake: Arc<Notify>,
}

static SUBSCRIBER_NEXT: AtomicU64 = AtomicU64::new(1);

/// The shared lease-signal demux for one pool: a single
/// `rakazo_events` listener (the pool connection it
/// holds is the only one) waking every waiter on its
/// computer's topic (TS `signalComputerLease` over the
/// realtime fanout; the API demux is the same shape).
struct Demux {
    subscribers: std::sync::Mutex<Vec<Subscriber>>,
    signalled: AtomicBool,
}

static DEMUXES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, Arc<Demux>>>,
> = std::sync::OnceLock::new();

fn demux_for(pool: &PgPool) -> Arc<Demux> {
    let options = pool.connect_options();
    let key = format!(
        "{}:{}:{}/{}",
        options.get_host(),
        options.get_port(),
        options.get_username(),
        options.get_database().unwrap_or_default()
    );
    let registry = DEMUXES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut map = registry.lock().expect("lease demux registry lock");
    if let Some(existing) = map.get(&key) {
        return Arc::clone(existing);
    }
    let demux = Arc::new(Demux {
        subscribers: std::sync::Mutex::new(Vec::new()),
        signalled: AtomicBool::new(false),
    });
    map.insert(key, Arc::clone(&demux));
    let listener_pool = pool.clone();
    let task_demux = Arc::clone(&demux);
    tokio::spawn(async move {
        loop {
            if listener_pool.is_closed() {
                return;
            }
            let mut listener = match sqlx::postgres::PgListener::connect_with(&listener_pool).await
            {
                Ok(listener) => listener,
                Err(_) => {
                    task_demux.signalled.store(false, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
            };
            if listener.listen("rakazo_events").await.is_err() {
                task_demux.signalled.store(false, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            task_demux.signalled.store(true, Ordering::SeqCst);
            loop {
                let notification = match listener.recv().await {
                    Ok(notification) => notification,
                    Err(_) => break,
                };
                let Ok(parsed) = serde_json::from_str::<serde_json::Value>(notification.payload())
                else {
                    continue;
                };
                let Some(topic) = parsed.get("topic").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let subscribers = task_demux
                    .subscribers
                    .lock()
                    .expect("lease subscribers lock");
                for entry in subscribers.iter().filter(|entry| entry.topic == topic) {
                    entry.looks.store(0, Ordering::SeqCst);
                    entry.wake.notify_waiters();
                }
            }
            task_demux.signalled.store(false, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });
    demux
}

async fn backoff(looks: &AtomicU64, wake: &Notify, signalled: &AtomicBool) {
    let cap = if signalled.load(Ordering::SeqCst) {
        SIGNALLED_WAIT_MAX_MS
    } else {
        UNSIGNALLED_WAIT_MAX_MS
    };
    let step = looks.fetch_add(1, Ordering::SeqCst).min(7);
    let wait_ms = (250u64 << step).min(cap);
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
        _ = wake.notified() => {}
    }
}

async fn wait_loop(
    pool: &PgPool,
    input: &RunLeaseInput<'_>,
    signal: &AbortSignal,
    looks: &AtomicU64,
    wake: &Notify,
    signalled: &AtomicBool,
) -> Result<ExecutionLease, WaitError> {
    let mut marked = false;
    loop {
        if signal.is_aborted() {
            return Err(WaitError::Cancelled);
        }
        if !marked {
            // Best effort: the mark only orders waiters.
            let _ = computer_leases::mark_run_waiting(
                pool,
                input.run_id,
                input.owned,
                crate::claims::cut_to_ms(Utc::now()),
            )
            .await;
            marked = true;
        }
        // A database failure mid-wait is a lost look, not
        // the end of the wait: the next look tries again
        // until the run's own signal ends it (TS pollUntil).
        let state =
            match computer_leases::bot_computer_wait_state(pool, input.bot_id, input.computer_id)
                .await
            {
                Ok(state) => state,
                Err(_) => {
                    backoff(looks, wake, signalled).await;
                    continue;
                }
            };
        if !state.bot_exists || !state.serves {
            return Err(WaitError::Changed);
        }
        if !state.switching
            && let Ok(Some(lease)) = acquire_once(pool, input).await
        {
            return Ok(lease);
        }
        backoff(looks, wake, signalled).await;
    }
}

/// Renew a held lease (T43-5): false once the fence
/// moved or the lease lapsed. A null lease renews true.
pub async fn renew_lease(
    pool: &PgPool,
    lease: Option<&ExecutionLease>,
) -> Result<bool, rakazo_db::error::DbError> {
    match lease {
        None => Ok(true),
        Some(lease) => {
            computer_leases::renew_execution_lease(
                pool,
                lease,
                crate::claims::cut_to_ms(Utc::now()),
            )
            .await
        }
    }
}

/// Hold a lease for a day while its screen stays with a
/// person (T43-7). A null lease holds true.
pub async fn hold_lease_for_takeover(
    pool: &PgPool,
    lease: Option<&ExecutionLease>,
) -> Result<bool, rakazo_db::error::DbError> {
    match lease {
        None => Ok(true),
        Some(lease) => {
            computer_leases::hold_execution_lease_for_takeover(
                pool,
                lease,
                crate::claims::cut_to_ms(Utc::now()),
            )
            .await
        }
    }
}

/// Let a lease go (T43-7): expire its row in place so
/// the fence keeps growing. A null lease is a no-op.
pub async fn release_lease(
    pool: &PgPool,
    lease: Option<&ExecutionLease>,
) -> Result<(), rakazo_db::error::DbError> {
    if let Some(lease) = lease {
        computer_leases::expire_execution_lease(pool, lease, crate::claims::cut_to_ms(Utc::now()))
            .await?;
    }
    Ok(())
}
