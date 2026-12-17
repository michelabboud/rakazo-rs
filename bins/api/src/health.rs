//! TS source: ~/projects/rakazo/apps/api/src/http/health.ts
//! (`healthRoutes`, `databaseProbe`, `DATABASE_CHECK_TIMEOUT_MS` = 1500).
//! `/health` is public liveness with a constant body. `/ready`
//! follows H1-H4: one shared probe at a time, each caller waiting
//! at most 1500 ms, skipped while a probe has succeeded since
//! start and a product statement succeeded within the last 10 s
//! after the latest failure. `/internal/health` answers only
//! the server's own network (H6-H8). H5: with no database
//! configured the earlier degraded shape stays.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Json, Router};
use serde::Serialize;
use sqlx::PgPool;

use crate::app::AppState;

/// TS `DATABASE_CHECK_TIMEOUT_MS`: how long one `/ready` caller waits.
pub const DATABASE_CHECK_TIMEOUT_MS: u64 = 1500;
/// TS `DATABASE_RECENT_SUCCESS_MS`: the recently-healthy window.
pub const DATABASE_RECENT_SUCCESS_MS: u64 = 10_000;

/// How a probe failed: waiting for a free connection of the own
/// pool (does not revoke verification while traffic is healthy),
/// or anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFailure {
    PoolWait,
    Other,
}

/// The shared probe's settled outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    Ok,
    Failed,
}

/// One in-flight probe shared by every waiter (H2).
pub struct ProbeRun {
    outcome: tokio::sync::watch::Sender<Option<ProbeOutcome>>,
}

impl ProbeRun {
    pub async fn wait(&self) -> ProbeOutcome {
        let mut receiver = self.outcome.subscribe();
        receiver
            .wait_for(|value| value.is_some())
            .await
            .expect("probe outcome is always sent")
            .expect("probe outcome present")
    }
}

struct ReadinessInner {
    verified_once: bool,
    last_success: Option<Instant>,
    last_failure: Option<Instant>,
    in_flight: Option<Arc<ProbeRun>>,
}

/// The readiness state (H2-H4), shared by `/ready`, the probe,
/// and the session lookup's success/failure reports.
#[derive(Clone)]
pub struct Readiness {
    inner: Arc<Mutex<ReadinessInner>>,
    now: fn() -> Instant,
}

fn recently_healthy_at(inner: &ReadinessInner, now: Instant) -> bool {
    let Some(success) = inner.last_success else {
        return false;
    };
    if inner.last_failure.is_some_and(|failure| success < failure) {
        return false;
    }
    now.checked_duration_since(success)
        .is_some_and(|age| age < Duration::from_millis(DATABASE_RECENT_SUCCESS_MS))
}

impl Readiness {
    pub fn new() -> Self {
        Self::with_clock(Instant::now)
    }

    fn with_clock(now: fn() -> Instant) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ReadinessInner {
                verified_once: false,
                last_success: None,
                last_failure: None,
                in_flight: None,
            })),
            now,
        }
    }

    pub fn verified_once(&self) -> bool {
        self.inner.lock().unwrap().verified_once
    }

    /// A product statement succeeded just now (session lookup).
    pub fn note_success(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.last_success = Some((self.now)());
    }

    /// A product statement failed just now (session lookup).
    pub fn note_failure(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.last_failure = Some((self.now)());
    }

    /// H3's second condition: a success within the last 10 s,
    /// no earlier than the latest failure.
    pub fn recently_healthy(&self) -> bool {
        let now = (self.now)();
        recently_healthy_at(&self.inner.lock().unwrap(), now)
    }

    /// Start the shared probe if none is running, else join the
    /// running one (H2). The probe runs to completion in its own
    /// task: a caller that gives up waiting does not stop it.
    pub fn start_probe<F>(&self, make_check: impl FnOnce() -> F + Send + 'static) -> Arc<ProbeRun>
    where
        F: std::future::Future<Output = Result<(), ProbeFailure>> + Send + 'static,
    {
        let run = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(run) = &inner.in_flight {
                return run.clone();
            }
            let (outcome, _) = tokio::sync::watch::channel(None);
            let run = Arc::new(ProbeRun { outcome });
            inner.in_flight = Some(run.clone());
            run
        };
        let readiness = self.clone();
        let task_run = run.clone();
        tokio::spawn(async move {
            let result = make_check().await;
            let outcome = match result {
                Ok(()) => ProbeOutcome::Ok,
                Err(_) => ProbeOutcome::Failed,
            };
            {
                let mut inner = readiness.inner.lock().unwrap();
                let now = (readiness.now)();
                match &result {
                    Ok(()) => {
                        inner.verified_once = true;
                        inner.last_success = Some(now);
                    }
                    Err(failure) => {
                        // Health is read before this failure is
                        // recorded: the probe is not product
                        // traffic, and H4 asks whether traffic was
                        // healthy when the pool wait happened.
                        let healthy = recently_healthy_at(&inner, now);
                        inner.last_failure = Some(now);
                        // H4: a queued probe timing out on local
                        // pool saturation while traffic is healthy
                        // keeps its verification.
                        if !(matches!(failure, ProbeFailure::PoolWait) && healthy) {
                            inner.verified_once = false;
                        }
                    }
                }
                inner.in_flight = None;
            }
            let _ = task_run.outcome.send(Some(outcome));
        });
        run
    }
}

impl Default for Readiness {
    fn default() -> Self {
        Self::new()
    }
}

static READINESS: OnceLock<Arc<Readiness>> = OnceLock::new();

/// The process-wide readiness state (one per server process).
pub fn readiness() -> Arc<Readiness> {
    READINESS.get_or_init(|| Arc::new(Readiness::new())).clone()
}

/// TS `databaseProbe` check: `SET LOCAL statement_timeout = 1500`
/// then `SELECT 1`, so a stuck probe ends on the server too. A
/// failure to get a connection counts as a pool wait (H4).
async fn probe_future(pool: PgPool) -> Result<(), ProbeFailure> {
    let classify = |error: sqlx::Error| match error {
        sqlx::Error::PoolTimedOut => ProbeFailure::PoolWait,
        _ => ProbeFailure::Other,
    };
    let mut tx = pool.begin().await.map_err(classify)?;
    sqlx::query("SET LOCAL statement_timeout = 1500")
        .execute(&mut *tx)
        .await
        .map_err(classify)?;
    sqlx::query("SELECT 1")
        .execute(&mut *tx)
        .await
        .map_err(classify)?;
    tx.commit().await.map_err(classify)
}

/// Whether the secret store works without a real key (H1): with
/// no `ENCRYPTION_KEY` the sealed stores run in plaintext mode.
pub fn secrets_degraded() -> bool {
    std::env::var("ENCRYPTION_KEY").map_or(true, |value| value.trim().is_empty())
}

/// The internal-health details (H8). Parts this port does not
/// know yet are null; nothing is invented.
fn health_details() -> serde_json::Value {
    let degraded = secrets_degraded();
    let secrets = if degraded {
        serde_json::Value::Null
    } else {
        serde_json::json!({
            "id": "app-encrypted",
            "contractVersion": "1",
            "adapterVersion": "0.2.0",
            "capabilities": { "rotate": true, "degraded": false },
        })
    };
    let revision = std::env::var("GIT_SHA")
        .ok()
        .map(|sha| sha.trim().to_string())
        .filter(|sha| !sha.is_empty() && sha != "unknown");
    serde_json::json!({
        "runtime": null,
        "sandbox": std::env::var("SANDBOX_PROVIDER").ok().filter(|v| !v.trim().is_empty()),
        "integrations": [],
        "messaging": null,
        "email": null,
        "billing": null,
        "jobs": null,
        "realtime": null,
        "secrets": secrets,
        "degraded": degraded,
        "revision": revision,
    })
}

#[derive(Debug, Serialize)]
pub struct ReadyBody {
    pub ok: bool,
    pub degraded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<&'static str>,
}

/// GET /health — TS `c.json({ ok: true })`, always.
pub async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true }))
}

/// GET /ready (H1-H5) — `{ok, degraded}`, plus
/// `database: "unreachable"` when the database is down; 200
/// when ok, else 503.
pub async fn ready(State(state): State<AppState>) -> (StatusCode, Json<ReadyBody>) {
    let Some(pool) = state.pool.clone() else {
        // H5: no (usable) database configured — the earlier shape.
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ReadyBody {
                ok: false,
                degraded: state.database_url.is_none(),
                database: Some("unreachable"),
            }),
        );
    };
    let readiness = readiness();
    let degraded = secrets_degraded();
    let database_up = if readiness.verified_once() && readiness.recently_healthy() {
        true
    } else {
        let run = readiness.start_probe(move || probe_future(pool.clone()));
        match tokio::time::timeout(Duration::from_millis(DATABASE_CHECK_TIMEOUT_MS), run.wait())
            .await
        {
            Ok(outcome) => outcome == ProbeOutcome::Ok,
            Err(_) => readiness.verified_once() && readiness.recently_healthy(),
        }
    };
    let ok = !degraded && database_up;
    (
        if ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(ReadyBody {
            ok,
            degraded,
            database: if database_up {
                None
            } else {
                Some("unreachable")
            },
        }),
    )
}

/// Cloud metadata addresses (H7): inside private ranges, yet
/// never a legitimate server address.
fn is_cloud_metadata(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(addr) => {
            addr == Ipv4Addr::new(169, 254, 169, 254)
                || addr == Ipv4Addr::new(169, 254, 170, 2)
                || addr == Ipv4Addr::new(100, 100, 100, 200)
        }
        IpAddr::V6(addr) => addr == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254),
    }
}

/// A private-network address (H7): loopback, RFC 1918, CGNAT
/// 100.64/10, or IPv6 unique-local fc00::/7. Link-local and
/// cloud metadata are not.
pub fn is_private_network(ip: IpAddr) -> bool {
    if is_cloud_metadata(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(addr) => {
            let [a, b, _, _] = addr.octets();
            a == 10
                || (a == 100 && (64..=127).contains(&b))
                || a == 127
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 168)
        }
        IpAddr::V6(addr) => addr.is_loopback() || (addr.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// `::ffff:a.b.c.d` counts as `a.b.c.d` (H6).
fn unmapped(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(addr) => addr.to_ipv4_mapped().map_or(IpAddr::V6(addr), IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// GET /internal/health (H6-H8): only callers on the server's
/// own network, never through a forwarding proxy. The peer is
/// the socket peer, never the trusted-proxy `ClientIp`.
pub async fn internal_health(
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    State(_state): State<AppState>,
) -> StatusCodeOrJson {
    let forwarded = ["x-forwarded-for", "forwarded"]
        .iter()
        .any(|name| headers.get(*name).is_some_and(|v| !v.is_empty()));
    if forwarded {
        return StatusCodeOrJson::NotFound;
    }
    if let Some(Extension(ConnectInfo(addr))) = peer
        && !is_private_network(unmapped(addr.ip()))
    {
        return StatusCodeOrJson::NotFound;
    }
    let mut body = serde_json::Map::new();
    body.insert("ok".into(), serde_json::json!(true));
    if let serde_json::Value::Object(details) = health_details() {
        body.extend(details);
    }
    // Per-sink pending/dropped lines are not exposed by this
    // port's logging guard yet (H8: null, never invented).
    body.insert("telemetry".into(), serde_json::Value::Null);
    StatusCodeOrJson::Json(Json(serde_json::Value::Object(body)))
}

/// The internal-health answer: the details body, or bare 404.
pub enum StatusCodeOrJson {
    Json(Json<serde_json::Value>),
    NotFound,
}

impl axum::response::IntoResponse for StatusCodeOrJson {
    fn into_response(self) -> axum::response::Response {
        match self {
            StatusCodeOrJson::Json(body) => body.into_response(),
            StatusCodeOrJson::NotFound => StatusCode::NOT_FOUND.into_response(),
        }
    }
}

/// The health routes (public liveness, readiness, internal).
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/health", axum::routing::get(health))
        .route("/ready", axum::routing::get(ready))
        .route("/internal/health", axum::routing::get(internal_health))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NOW_MS: AtomicU64 = AtomicU64::new(0);
    static BASE: OnceLock<Instant> = OnceLock::new();

    fn fake_now() -> Instant {
        *BASE.get_or_init(Instant::now) + Duration::from_millis(NOW_MS.load(Ordering::SeqCst))
    }

    fn at(ms: u64) {
        NOW_MS.store(ms, Ordering::SeqCst);
    }

    #[test]
    fn private_network_ranges() {
        for good in [
            "127.0.0.1",
            "127.9.9.9",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.0.1",
            "::1",
            "fd00::1",
            "fc12:3456::1",
        ] {
            assert!(is_private_network(good.parse().unwrap()), "{good}");
        }
        for bad in [
            "203.0.113.5",
            "169.254.1.1",
            "169.254.169.254",
            "100.100.100.200",
            "100.128.0.1",
            "172.32.0.1",
            "8.8.8.8",
            "fe80::1",
            "fd00:ec2::254",
            "2001:db8::1",
        ] {
            assert!(!is_private_network(bad.parse().unwrap()), "{bad}");
        }
        assert_eq!(
            unmapped("::ffff:172.17.0.1".parse().unwrap()),
            "172.17.0.1".parse::<IpAddr>().unwrap()
        );
    }

    #[tokio::test]
    async fn probe_shared_and_recently_healthy() {
        at(0);
        let readiness = Readiness::with_clock(fake_now);
        let calls = Arc::new(AtomicU64::new(0));
        let counter = calls.clone();
        let make = move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };
        let first = readiness.start_probe(make);
        let second = readiness.start_probe(|| async { Ok(()) });
        assert!(std::ptr::eq(&*first, &*second), "one probe at a time");
        assert_eq!(first.wait().await, ProbeOutcome::Ok);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one probe ran");
        assert!(readiness.verified_once());
        assert!(readiness.recently_healthy());
        // A later failure newer than the success ends the shortcut.
        at(5_000);
        readiness.note_failure();
        assert!(!readiness.recently_healthy());
        at(6_000);
        readiness.note_success();
        assert!(readiness.recently_healthy());
        at(20_000);
        assert!(!readiness.recently_healthy(), "success aged out");
    }

    #[tokio::test]
    async fn hanging_probe_times_out_but_keeps_running() {
        at(0);
        let readiness = Readiness::with_clock(fake_now);
        readiness.note_success();
        let run = readiness.start_probe(|| async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        });
        let waited = tokio::time::timeout(Duration::from_millis(50), run.wait()).await;
        assert!(waited.is_err(), "caller gives up at its deadline");
        let again = readiness.start_probe(|| async { Ok(()) });
        assert!(std::ptr::eq(&*run, &*again), "still the same running probe");
    }

    #[tokio::test]
    async fn pool_wait_failure_keeps_verification_when_healthy() {
        at(0);
        let readiness = Readiness::with_clock(fake_now);
        let run = readiness.start_probe(|| async { Ok(()) });
        assert_eq!(run.wait().await, ProbeOutcome::Ok);
        readiness.note_success();
        at(2_000);
        let failed = readiness.start_probe(|| async { Err(ProbeFailure::PoolWait) });
        assert_eq!(failed.wait().await, ProbeOutcome::Failed);
        // last_failure (2s) is newer than the note_success at 0,
        // but the probe's own success at 0... note_success again
        // after the failure makes traffic healthy; verification
        // was kept because the failure was a pool wait while the
        // (then) last success at 0 was >= last failure before it.
        assert!(readiness.verified_once(), "pool wait kept verification");
        let hard = readiness.start_probe(|| async { Err(ProbeFailure::Other) });
        assert_eq!(hard.wait().await, ProbeOutcome::Failed);
        assert!(!readiness.verified_once(), "other failures revoke it");
    }
}
