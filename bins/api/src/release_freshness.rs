//! TS source: ~/projects/rakazo/packages/adapters/src/server/
//! release-freshness.ts (review M5 slice: `releaseFreshness`).
//!
//! How far this build is behind the newest stable release of the
//! official repository, or JSON null when current, its commit is not
//! an official one, or the lookup failed. One lookup per process per
//! 6 hours, failures included (the cached promise mirrors TS), so
//! admin page views never reach out repeatedly.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::OnceCell;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const BEHIND_AFTER_DAYS: i64 = 14;
const CACHE_MS: u64 = 6 * 60 * 60 * 1000;
const TIMEOUT_MS: u64 = 5_000;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const DEFAULT_API_BASE: &str = "https://api.github.com/repos/elie222/rakazo";

fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// TS `STABLE_TAG` / `COMMIT` corpus rules.
fn is_stable_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

fn is_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// Cached lookup: expiry instant plus the shared in-flight/result cell
/// (TS caches the promise itself, failures included).
type FreshnessCache = Arc<Mutex<Option<(u64, Arc<OnceCell<Value>>)>>>;

#[derive(Clone)]
pub struct ReleaseFreshnessService {
    api_base: String,
    revision: Option<String>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    cache: FreshnessCache,
}

impl Default for ReleaseFreshnessService {
    fn default() -> Self {
        Self::from_process_env()
    }
}

impl ReleaseFreshnessService {
    /// A service with no valid revision: always JSON null, never a
    /// network call (tests and unconfigured deployments).
    pub fn disabled() -> Self {
        Self::new(DEFAULT_API_BASE.to_string(), None, Arc::new(system_now_ms))
    }

    pub fn from_process_env() -> Self {
        Self::new(
            DEFAULT_API_BASE.to_string(),
            std::env::var("GIT_SHA").ok().filter(|v| !v.trim().is_empty()),
            Arc::new(system_now_ms),
        )
    }

    pub fn new(
        api_base: String,
        revision: Option<String>,
        now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        Self {
            api_base: api_base.trim_end_matches('/').to_string(),
            revision: revision.map(|value| value.to_lowercase()),
            now,
            cache: Arc::new(Mutex::new(None)),
        }
    }

    /// The freshness verdict: `{latestRelease, daysBehind}` at 14+
    /// whole days behind the newest stable release, else JSON null.
    pub async fn freshness(&self) -> Value {
        let Some(commit) = self.revision.as_deref().filter(|r| is_commit(r)) else {
            return Value::Null;
        };
        let now = (self.now)();
        let cell = {
            let mut guard = self.cache.lock().expect("freshness cache poisoned");
            match &*guard {
                Some((expires_at, cell)) if *expires_at > now => Arc::clone(cell),
                _ => {
                    let cell = Arc::new(OnceCell::new());
                    *guard = Some((now + CACHE_MS, Arc::clone(&cell)));
                    cell
                }
            }
        };
        let commit = commit.to_string();
        cell.get_or_init(|| self.lookup(&commit))
            .await
            .clone()
    }

    async fn read_json(&self, path: &str) -> Option<Value> {
        let client = reqwest::Client::new();
        let response = client
            .get(format!("{}{path}", self.api_base))
            .header("accept", "application/vnd.github+json")
            .header("user-agent", "Rakazo")
            .timeout(Duration::from_millis(TIMEOUT_MS))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let bytes = response.bytes().await.ok()?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    }

    async fn lookup(&self, commit: &str) -> Value {
        let commit_path = format!("/git/commits/{commit}");
        let (latest, running) = tokio::join!(
            self.read_json("/releases/latest"),
            self.read_json(&commit_path),
        );
        let (Some(latest), Some(running)) = (latest, running) else {
            return Value::Null;
        };
        let tag = latest.get("tag_name").and_then(Value::as_str).unwrap_or("");
        if !is_stable_tag(tag) {
            return Value::Null;
        }
        let Some(built_at) = running
            .get("committer")
            .and_then(|c| c.get("date"))
            .and_then(Value::as_str)
            .and_then(parse_iso_ms)
        else {
            return Value::Null;
        };
        let Some(published_at) = latest
            .get("published_at")
            .and_then(Value::as_str)
            .and_then(parse_iso_ms)
        else {
            return Value::Null;
        };
        let days_behind = (published_at - built_at).div_euclid(DAY_MS);
        if days_behind >= BEHIND_AFTER_DAYS {
            json!({ "latestRelease": tag, "daysBehind": days_behind })
        } else {
            Value::Null
        }
    }
}

fn parse_iso_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Canned GitHub stub: answers by path, records request lines.
    async fn stub_github(
        latest_body: &'static str,
        commit_body: &'static str,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                let seen = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let request = String::from_utf8_lossy(&buf).into_owned();
                    let path = request
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    seen.lock().unwrap().push(path.clone());
                    let body = if path.contains("/releases/latest") {
                        latest_body
                    } else {
                        commit_body
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.ok();
                    socket.flush().await.ok();
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), seen)
    }

    fn service(
        base: String,
        revision: Option<&str>,
        clock: Arc<AtomicU64>,
    ) -> ReleaseFreshnessService {
        ReleaseFreshnessService::new(
            base,
            revision.map(str::to_string),
            Arc::new(move || clock.load(Ordering::SeqCst)),
        )
    }

    #[tokio::test]
    async fn fourteen_days_behind_notices_and_caches_for_six_hours() {
        let (base, seen) = stub_github(
            "{\"tag_name\":\"v1.2.3\",\"published_at\":\"2026-01-15T00:00:00Z\"}",
            "{\"committer\":{\"date\":\"2026-01-01T00:00:00Z\"}}",
        )
        .await;
        let clock = Arc::new(AtomicU64::new(1_000_000));
        let svc = service(base, Some(COMMIT), Arc::clone(&clock));
        let first = svc.freshness().await;
        assert_eq!(
            first,
            json!({ "latestRelease": "v1.2.3", "daysBehind": 14 })
        );
        let hits_after_first = seen.lock().unwrap().len();
        assert_eq!(hits_after_first, 2, "latest + commit lookups");
        // Cached (promise included): no new requests inside 6h.
        assert_eq!(svc.freshness().await, first);
        assert_eq!(seen.lock().unwrap().len(), hits_after_first);
        // Past expiry the lookup runs again.
        clock.fetch_add(CACHE_MS + 1, Ordering::SeqCst);
        assert_eq!(svc.freshness().await, first);
        assert_eq!(seen.lock().unwrap().len(), hits_after_first + 2);
    }

    #[tokio::test]
    async fn thirteen_days_behind_is_null() {
        let (base, _seen) = stub_github(
            "{\"tag_name\":\"v1.2.3\",\"published_at\":\"2026-01-14T00:00:00Z\"}",
            "{\"committer\":{\"date\":\"2026-01-01T00:00:00Z\"}}",
        )
        .await;
        let svc = service(base, Some(COMMIT), Arc::new(AtomicU64::new(0)));
        assert_eq!(svc.freshness().await, Value::Null);
    }

    #[tokio::test]
    async fn invalid_revision_skips_lookup_entirely() {
        let (base, seen) = stub_github("{}", "{}").await;
        for revision in [None, Some("unknown"), Some("abc123"), Some("XYZ")] {
            let svc = service(base.clone(), revision, Arc::new(AtomicU64::new(0)));
            assert_eq!(svc.freshness().await, Value::Null);
        }
        assert!(seen.lock().unwrap().is_empty(), "no requests for invalid revisions");
    }

    #[tokio::test]
    async fn offline_lookup_is_null_and_cached() {
        let svc = service(
            "http://127.0.0.1:9".to_string(),
            Some(COMMIT),
            Arc::new(AtomicU64::new(0)),
        );
        assert_eq!(svc.freshness().await, Value::Null);
        assert_eq!(svc.freshness().await, Value::Null);
    }

    #[tokio::test]
    async fn missing_commit_date_is_null() {
        let (base, _seen) = stub_github(
            "{\"tag_name\":\"v9.9.9\",\"published_at\":\"2026-03-01T00:00:00Z\"}",
            "{}",
        )
        .await;
        let svc = service(base, Some(COMMIT), Arc::new(AtomicU64::new(0)));
        assert_eq!(svc.freshness().await, Value::Null);
    }
}
