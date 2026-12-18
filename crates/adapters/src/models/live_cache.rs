//! The shared SWR lifecycle for account and API-key catalogs.
//!
//! TS source: `runtime/pi/models/pi-live-cache.ts`. A fresh entry answers
//! at once; a stale one answers while one fetch renews it; a missing one
//! waits up to `wait`. Invalidation fences in-flight writes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::types::{AbortController, AbortSignal, BoxFuture};

/// Outcome of one fetch attempt.
#[derive(Clone, Debug, PartialEq)]
pub enum CatalogFetch<T> {
    /// Nothing was attempted (no token, feature off): no failure entry.
    NotAttempted,
    /// Attempted; `None` is a failed or untrusted answer.
    Attempted(Option<Vec<T>>),
}

/// Deployment-wide live-catalog switch (`RAKAZO_LIVE_MODEL_CATALOG`).
pub fn live_model_catalog_enabled(
    raw: Option<&str>,
) -> Result<bool, String> {
    match raw.map(|value| value.trim().to_ascii_lowercase()) {
        None => Ok(true),
        Some(value) if value.is_empty() => Ok(true),
        Some(value) if ["on", "true", "1", "yes"].contains(&value.as_str()) => Ok(true),
        Some(value) if ["off", "false", "0", "no"].contains(&value.as_str()) => Ok(false),
        Some(_) => Err("RAKAZO_LIVE_MODEL_CATALOG must be on or off".to_owned()),
    }
}

/// Whether the switch is on in the process environment. An unparsable
/// value refuses (returns the error) rather than guessing.
pub fn live_model_catalog_enabled_from_env() -> Result<bool, String> {
    live_model_catalog_enabled(
        std::env::var("RAKAZO_LIVE_MODEL_CATALOG").ok().as_deref(),
    )
}

#[derive(Clone)]
struct Entry<T> {
    models: Option<Vec<T>>,
    fetched_at_ms: i64,
    expires_at_ms: i64,
}

type FetchFuture<T> = BoxFuture<'static, CatalogFetch<T>>;
/// A catalog fetch: given the deadline signal, produce the outcome.
pub type CatalogFetchFn<T> =
    Arc<dyn Fn(AbortSignal) -> FetchFuture<T> + Send + Sync>;
type FetchFn<T> = CatalogFetchFn<T>;

/// One-shot result cell for a running fetch.
struct SettledCell<T> {
    value: Mutex<Option<Option<Vec<T>>>>,
    ready: tokio::sync::Notify,
}

impl<T> SettledCell<T> {
    fn new() -> SettledCell<T> {
        SettledCell {
            value: Mutex::new(None),
            ready: tokio::sync::Notify::new(),
        }
    }

    fn set(&self, value: Option<Vec<T>>) {
        *self.value.lock().expect("cell lock") = Some(value);
        self.ready.notify_waiters();
    }

}

impl<T: Clone> SettledCell<T> {
    async fn wait(&self) -> Option<Vec<T>> {
        loop {
            if let Some(value) = self.value.lock().expect("cell lock").clone() {
                return value;
            }
            self.ready.notified().await;
        }
    }
}

struct Inflight<T> {
    token: Arc<()>,
    settled: Arc<SettledCell<T>>,
}

struct Inner<T> {
    entries: HashMap<String, Entry<T>>,
    order: Vec<String>,
    inflight: HashMap<String, Inflight<T>>,
}

/// Tunables of one cache lifecycle.
#[derive(Clone)]
pub struct LiveCatalogOptions {
    pub ttl: Duration,
    pub failure_ttl: Duration,
    pub wait: Duration,
    pub deadline: Duration,
    pub stale_max_age: Duration,
    pub max_entries: usize,
    /// Millisecond clock; injected by tests.
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl LiveCatalogOptions {
    pub fn new(
        ttl: Duration,
        failure_ttl: Duration,
        wait: Duration,
        deadline: Duration,
        stale_max_age: Duration,
        max_entries: usize,
    ) -> LiveCatalogOptions {
        LiveCatalogOptions {
            ttl,
            failure_ttl,
            wait,
            deadline,
            stale_max_age,
            max_entries,
            now: Arc::new(system_now_ms),
        }
    }
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// One bounded stale-while-revalidate cache of model lists.
pub struct LiveCatalogCache<T: Clone + Send + Sync + 'static> {
    options: LiveCatalogOptions,
    inner: Arc<Mutex<Inner<T>>>,
}

impl<T: Clone + Send + Sync + 'static> LiveCatalogCache<T> {
    pub fn new(options: LiveCatalogOptions) -> LiveCatalogCache<T> {
        LiveCatalogCache {
            options,
            inner: Arc::new(Mutex::new(Inner {
                entries: HashMap::new(),
                order: Vec::new(),
                inflight: HashMap::new(),
            })),
        }
    }

    fn now_ms(&self) -> i64 {
        (self.options.now)()
    }

    fn trusted(&self, entry: &Entry<T>) -> Option<Vec<T>> {
        if entry.fetched_at_ms + self.options.stale_max_age.as_millis() as i64 > self.now_ms() {
            entry.models.clone()
        } else {
            None
        }
    }

    /// Remove entries and forget running fetches with this key prefix;
    /// their late results are thrown away.
    pub fn invalidate(&self, prefix: &str) {
        let mut inner = self.inner.lock().expect("cache lock");
        inner.entries.retain(|key, _| !key.starts_with(prefix));
        inner.order.retain(|key| !key.starts_with(prefix));
        inner.inflight.retain(|key, _| !key.starts_with(prefix));
    }

    /// Read one key, starting its renewal fetch when needed. `fetch`
    /// runs at most once per key at a time and receives the deadline's
    /// abort signal; joiners' fetches are ignored.
    pub async fn read(
        &self,
        key: &str,
        fetch: FetchFn<T>,
        wait: Option<Duration>,
    ) -> Option<Vec<T>> {
        let wait = wait.unwrap_or(self.options.wait);
        let (entry, settled) = {
            let mut inner = self.inner.lock().expect("cache lock");
            let entry = inner.entries.get(key).cloned();
            if let Some(entry) = &entry
                && entry.expires_at_ms > self.now_ms()
            {
                return self.trusted(entry);
            }
            let settled = match inner.inflight.get(key) {
                Some(existing) => existing.settled.clone(),
                None => {
                    if inner.inflight.len() >= self.options.max_entries {
                        return entry.as_ref().and_then(|entry| self.trusted(entry));
                    }
                    let inflight = Inflight {
                        token: Arc::new(()),
                        settled: Arc::new(SettledCell::new()),
                    };
                    inner.inflight.insert(key.to_owned(), Inflight {
                        token: inflight.token.clone(),
                        settled: inflight.settled.clone(),
                    });
                    let settled = inflight.settled.clone();
                    self.spawn_fetch(key.to_owned(), inflight, fetch.clone());
                    settled
                }
            };
            (entry, settled)
        };
        if entry.is_some() || wait.is_zero() {
            return entry.as_ref().and_then(|entry| self.trusted(entry));
        }
        tokio::time::timeout(wait, async { settled.wait().await.clone() })
            .await
            .unwrap_or_default()
    }

    fn spawn_fetch(&self, key: String, inflight: Inflight<T>, fetch: FetchFn<T>) {
        let inner = self.inner.clone();
        let options = self.options.clone();
        let token = inflight.token.clone();
        let settled = inflight.settled.clone();
        tokio::spawn(async move {
            let controller = AbortController::new();
            let signal = controller.signal();
            let outcome = tokio::time::timeout(
                options.deadline,
                fetch(signal),
            )
            .await
            .unwrap_or_else(|_| {
                controller.abort();
                CatalogFetch::Attempted(None)
            });
            // NotAttempted folds to the outer None: waiters settle with
            // nothing and no entry is written. An attempted fetch keeps
            // its answer (None = failed or untrusted).
            let outcome = match outcome {
                CatalogFetch::Attempted(models) => {
                    Some(models.filter(|models| !models.is_empty()))
                }
                CatalogFetch::NotAttempted => None,
            };
            settle(inner, &options, key, token, outcome, settled);
        });
    }
}

fn settle<T: Clone + Send + Sync + 'static>(
    inner: Arc<Mutex<Inner<T>>>,
    options: &LiveCatalogOptions,
    key: String,
    token: Arc<()>,
    outcome: Option<Option<Vec<T>>>,
    settled: Arc<SettledCell<T>>,
) {
    let attempted = outcome.is_some();
    let mut guard = inner.lock().expect("cache lock");
    let still_ours = guard
        .inflight
        .get(&key)
        .is_some_and(|current| Arc::ptr_eq(&current.token, &token));
    // A fetch forgotten by invalidate settles its waiters with nothing.
    settled.set(if still_ours { outcome.clone().flatten() } else { None });
    if !still_ours {
        return;
    }
    guard.inflight.remove(&key);
    if !attempted {
        return;
    }
    let now = (options.now)();
    let prior = guard.entries.get(&key).cloned();
    let next = match &outcome {
        Some(Some(models)) => Entry {
            models: Some(models.clone()),
            fetched_at_ms: now,
            expires_at_ms: now + options.ttl.as_millis() as i64,
        },
        _ => {
            let trusted_models = prior.as_ref().and_then(|entry| {
                if entry.fetched_at_ms + options.stale_max_age.as_millis() as i64 > now {
                    entry.models.clone()
                } else {
                    None
                }
            });
            Entry {
                models: trusted_models,
                fetched_at_ms: prior.as_ref().map(|entry| entry.fetched_at_ms).unwrap_or(now),
                expires_at_ms: now + options.failure_ttl.as_millis() as i64,
            }
        }
    };
    if !guard.entries.contains_key(&key)
        && guard.entries.len() >= options.max_entries
        && let Some(oldest) = guard.order.first().cloned()
    {
        guard.order.remove(0);
        guard.entries.remove(&oldest);
    }
    if !guard.entries.contains_key(&key) {
        guard.order.push(key.clone());
    }
    guard.entries.insert(key, next);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    fn fake_now(start: i64) -> (Arc<AtomicI64>, Arc<dyn Fn() -> i64 + Send + Sync>) {
        let now = Arc::new(AtomicI64::new(start));
        let cloned = now.clone();
        (now, Arc::new(move || cloned.load(Ordering::SeqCst)))
    }

    #[tokio::test]
    async fn fresh_stale_and_invalidate_lifecycle() {
        let (now, clock) = fake_now(1_000_000);
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Notify::new());
        let mut options = LiveCatalogOptions::new(
            Duration::from_secs(60),
            Duration::from_secs(10),
            Duration::from_millis(50),
            Duration::from_secs(5),
            Duration::from_secs(3_600),
            256,
        );
        options.now = clock;
        let calls2 = calls.clone();
        let gate2 = gate.clone();
        let cache = LiveCatalogCache::<String>::new(options);
        let fetch: FetchFn<String> = Arc::new(move |_signal: AbortSignal| {
            let calls = calls2.clone();
            let gate = gate2.clone();
            Box::pin(async move {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    gate.notified().await;
                    CatalogFetch::Attempted(Some(vec!["a".to_owned()]))
                } else {
                    CatalogFetch::Attempted(Some(vec!["b".to_owned()]))
                }
            })
        });

        // Two readers at once cause one fetch; the first wait lapses.
        let first = cache.read("k", fetch.clone(), None);
        let second = cache.read("k", fetch.clone(), None);
        let (v1, v2) = tokio::join!(first, second);
        assert_eq!(v1, None);
        assert_eq!(v2, None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        gate.notify_one();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(cache.read("k", fetch.clone(), Some(Duration::ZERO)).await, Some(vec!["a".to_owned()]));

        // Stale entry answers at once while renewing.
        now.store(1_000_000 + 61_000, Ordering::SeqCst);
        assert_eq!(cache.read("k", fetch.clone(), Some(Duration::ZERO)).await, Some(vec!["a".to_owned()]));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(cache.read("k", fetch.clone(), Some(Duration::ZERO)).await, Some(vec!["b".to_owned()]));

        // Invalidate during a fetch throws the late result away.
        now.store(1_000_000 + 61_000 + 61_000, Ordering::SeqCst);
        let cache = std::sync::Arc::new(cache);
        let pending = tokio::spawn({
            let cache_ref = cache.clone();
            let fetch = fetch.clone();
            async move { cache_ref.read("k", fetch, Some(Duration::from_millis(500))).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        cache.invalidate("k");
        let _ = pending.await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Entry was invalidated and the late write discarded: a zero-wait
        // read starts (and discards against) a new fetch rather than serving "b".
        let served = cache.read("k", fetch.clone(), Some(Duration::ZERO)).await;
        assert_ne!(served, Some(vec!["b".to_owned()]));
    }
}
