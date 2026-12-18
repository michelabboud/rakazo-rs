//! The metadata-document cache and fetch permits (CON-31 F4–F7,
//! H1–H3): one entry per client id with LRU eviction, per-id and
//! per-origin fetch pacing, global and per-origin concurrency and
//! rate caps, one shared fetch per in-flight id, and the
//! cache-header freshness computation. Stale-if-error stays off
//! (the Rakazo `cimd()` configuration sets no interval), so nothing
//! here ever serves stale data.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};

use serde_json::Value;

use super::error::OAuthFailure;

// ---------------------------------------------------------------------------
// Cache headers (H1–H3)
// ---------------------------------------------------------------------------

/// The response headers freshness is computed from (joined values).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CacheHeaders {
    pub cache_control: Option<String>,
    pub vary: Option<String>,
    pub expires: Option<String>,
    pub date: Option<String>,
    pub age: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

fn parse_directives(header: &str) -> Vec<(String, Option<String>)> {
    header
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((name, value)) => {
                let value = value.trim().trim_matches('"');
                (name.trim().to_ascii_lowercase(), Some(value.to_string()))
            }
            None => (part.to_ascii_lowercase(), None),
        })
        .collect()
}

/// Delta-seconds: `^\d+$` within the safe-integer range.
fn parse_nonnegative_seconds(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok()
}

fn parse_http_date(text: &str) -> Option<i64> {
    for format in [
        "%a, %d %b %Y %H:%M:%S GMT",
        "%A, %d-%b-%y %H:%M:%S GMT",
        "%a %b %e %H:%M:%S %Y",
    ] {
        if let Ok(parsed) = chrono::NaiveDateTime::parse_from_str(text, format) {
            return Some(parsed.and_utc().timestamp());
        }
    }
    chrono::DateTime::parse_from_rfc2822(text)
        .ok()
        .map(|parsed| parsed.timestamp())
}

impl CacheHeaders {
    /// H3: `no-store`/`private` directives (duplicates count), or a
    /// `Vary: *` field.
    pub fn is_cacheable(&self) -> bool {
        if let Some(vary) = &self.vary
            && vary.split(',').map(str::trim).any(|part| part == "*")
        {
            return false;
        }
        match &self.cache_control {
            None => true,
            Some(header) => {
                let directives = parse_directives(header);
                let blocked = directives.iter().any(|(name, _)| {
                    name == "no-store" || name == "private"
                });
                !blocked
            }
        }
    }

    /// H1/H2: expiry instant (epoch seconds) for a response received
    /// at `now_ms`, under the operator lifetime cap.
    pub fn compute_expires_at(&self, now_ms: i64) -> i64 {
        const OPERATOR_LIFETIME_MS: i64 = 3_600_000;
        let now_s = now_ms / 1000;
        let directives: Vec<(String, Option<String>)> = self
            .cache_control
            .as_deref()
            .map(parse_directives)
            .unwrap_or_default();
        let find = |name: &str| -> Option<Option<String>> {
            let mut seen: Vec<Option<String>> = directives
                .iter()
                .filter(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
                .collect();
            if seen.is_empty() {
                None
            } else if seen.len() > 1 {
                Some(None) // duplicates are ignored
            } else {
                Some(seen.remove(0))
            }
        };
        let origin_lifetime_s: Option<i64> = (|| {
            if let Some(max_age) = find("s-maxage").flatten().and_then(|v| parse_nonnegative_seconds(&v)) {
                return Some(max_age);
            }
            if let Some(max_age) = find("max-age").flatten().and_then(|v| parse_nonnegative_seconds(&v)) {
                return Some(max_age);
            }
            let expires_s = self.expires.as_deref().and_then(parse_http_date);
            let date_s = self.date.as_deref().and_then(parse_http_date).unwrap_or(now_s);
            let age_s = self
                .age
                .as_deref()
                .and_then(parse_nonnegative_seconds)
                .unwrap_or(0);
            let apparent_age = (now_s - date_s).max(0);
            let corrected_age = apparent_age.max(age_s);
            let date = now_s - corrected_age;
            expires_s.map(|expires| (expires - date).max(0))
        })();
        let lifetime_ms = origin_lifetime_s
            .map(|seconds| seconds.saturating_mul(1000))
            .unwrap_or(0)
            .min(OPERATOR_LIFETIME_MS);
        now_ms + lifetime_ms
    }

    /// H1 on a 304: the merged headers' freshness.
    pub fn merged_with(&self, newer: &CacheHeaders) -> CacheHeaders {
        CacheHeaders {
            cache_control: newer.cache_control.clone().or_else(|| self.cache_control.clone()),
            vary: newer.vary.clone().or_else(|| self.vary.clone()),
            expires: newer.expires.clone().or_else(|| self.expires.clone()),
            date: newer.date.clone().or_else(|| self.date.clone()),
            age: newer.age.clone().or_else(|| self.age.clone()),
            etag: newer.etag.clone().or_else(|| self.etag.clone()),
            last_modified: newer
                .last_modified
                .clone()
                .or_else(|| self.last_modified.clone()),
        }
    }
}

pub fn headers_from_pairs(pairs: &[(String, String)]) -> CacheHeaders {
    let get = |name: &str| -> Option<String> {
        let mut found: Vec<&str> = pairs
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect();
        if found.is_empty() {
            return None;
        }
        if found.len() == 1 {
            return Some(found.remove(0).to_string());
        }
        Some(found.join(", "))
    };
    CacheHeaders {
        cache_control: get("cache-control"),
        vary: get("vary"),
        expires: get("expires"),
        date: get("date"),
        age: get("age"),
        etag: get("etag"),
        last_modified: get("last-modified"),
    }
}

// ---------------------------------------------------------------------------
// Entries, permits, in-flight fetches
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct CacheEntry {
    pub metadata: Value,
    pub expires_at_ms: i64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub headers: CacheHeaders,
    pub saved: bool,
}

impl CacheEntry {
    pub fn is_fresh(&self, now_ms: i64) -> bool {
        self.expires_at_ms > now_ms
    }
}

/// One completed fetch, shared with joiners.
#[derive(Clone, Debug)]
pub struct FetchedDocument {
    pub metadata: Value,
    pub document: super::client_document::CimDocument,
    pub next_entry: Option<CacheEntry>,
}

#[derive(Clone, Debug)]
pub struct FetchFailure {
    pub status: u16,
    pub error: &'static str,
    pub description: String,
    /// True when the failure was local capacity (DNS busy): the
    /// per-id minimum-interval mark is restored, not moved.
    pub restore_mark: bool,
}

impl FetchFailure {
    pub fn to_oauth_failure(&self) -> OAuthFailure {
        OAuthFailure::new(self.status, self.error, Some(self.description.clone()))
    }
}

#[derive(Clone, Debug)]
pub enum FetchOutcome {
    Fetched(Box<FetchedDocument>),
    Failed(FetchFailure),
}

pub struct InFlight {
    pub started_ms: i64,
    tx: tokio::sync::watch::Sender<Option<FetchOutcome>>,
    retired: AtomicBool,
}

impl InFlight {
    fn new(started_ms: i64) -> Self {
        let (tx, _) = tokio::sync::watch::channel(None);
        Self {
            started_ms,
            tx,
            retired: AtomicBool::new(false),
        }
    }

    pub fn complete(&self, outcome: FetchOutcome) {
        let _ = self.tx.send(Some(outcome));
    }

    pub fn outcome(&self) -> Option<FetchOutcome> {
        self.tx.borrow().clone()
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Option<FetchOutcome>> {
        self.tx.subscribe()
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct OriginState {
    active: u32,
    starts: VecDeque<i64>,
}

#[derive(Default)]
struct CacheInner {
    entries: VecDeque<(String, CacheEntry)>,
    in_flight: HashMap<String, Arc<InFlight>>,
    last_start_ms: HashMap<String, i64>,
    last_start_order: VecDeque<String>,
    origins: Vec<(String, OriginState)>,
    global_starts: VecDeque<i64>,
    active: u32,
}

const MAX_ENTRIES: usize = 1000;
const MAX_CLIENT_STATES: usize = 1000;
const MAX_ORIGINS: usize = 1000;
const MAX_ACTIVE: u32 = 16;
const MAX_ORIGIN_ACTIVE: u32 = 4;
const MAX_GLOBAL_STARTS_PER_MINUTE: usize = 120;
const MAX_ORIGIN_STARTS_PER_MINUTE: usize = 30;
const MIN_CLIENT_INTERVAL_MS: i64 = 1000;
const RATE_WINDOW_MS: i64 = 60_000;

pub struct DocumentCache {
    inner: Mutex<CacheInner>,
}

/// Release handle for one running fetch (F4 counters).
pub struct FetchPermit {
    cache: Arc<DocumentCache>,
    origin: String,
    released: AtomicBool,
}

impl Drop for FetchPermit {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut inner = self.cache.inner.lock().expect("cache lock");
        inner.active = inner.active.saturating_sub(1);
        if let Some((_, state)) = inner
            .origins
            .iter_mut()
            .find(|(name, _)| name == &self.origin)
        {
            state.active = state.active.saturating_sub(1);
        }
    }
}

impl Default for DocumentCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DocumentCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(CacheInner::default()),
        }
    }

    fn touch(inner: &mut CacheInner, client_id: &str) {
        if let Some(index) = inner
            .entries
            .iter()
            .position(|(id, _)| id == client_id)
        {
            let pair = inner.entries.remove(index).expect("indexed");
            inner.entries.push_back(pair);
        }
    }

    /// The cached entry (LRU-touched), if any.
    pub fn read(&self, client_id: &str) -> Option<CacheEntry> {
        let mut inner = self.inner.lock().expect("cache lock");
        Self::touch(&mut inner, client_id);
        inner
            .entries
            .iter()
            .find(|(id, _)| id == client_id)
            .map(|(_, entry)| entry.clone())
    }

    /// Store (or, when `next` is `None`, drop) the entry, LRU-bounded.
    pub fn store(&self, client_id: &str, next: Option<CacheEntry>) {
        let mut inner = self.inner.lock().expect("cache lock");
        inner.entries.retain(|(id, _)| id != client_id);
        if let Some(entry) = next {
            while inner.entries.len() >= MAX_ENTRIES {
                inner.entries.pop_front();
            }
            inner.entries.push_back((client_id.to_string(), entry));
        }
    }

    pub fn mark_saved(&self, client_id: &str) {
        let mut inner = self.inner.lock().expect("cache lock");
        Self::touch(&mut inner, client_id);
        if let Some((_, entry)) = inner
            .entries
            .iter_mut()
            .find(|(id, _)| id == client_id)
        {
            entry.saved = true;
        }
    }

    pub fn delete_entry(&self, client_id: &str) {
        let mut inner = self.inner.lock().expect("cache lock");
        inner.entries.retain(|(id, _)| id != client_id);
    }

    fn prune_starts(starts: &mut VecDeque<i64>, now_ms: i64) {
        while starts.front().is_some_and(|start| *start <= now_ms - RATE_WINDOW_MS) {
            starts.pop_front();
        }
    }

    fn ensure_client_capacity(
        inner: &mut CacheInner,
        client_id: &str,
        now_ms: i64,
    ) -> Result<(), OAuthFailure> {
        if inner.last_start_ms.contains_key(client_id) {
            return Ok(());
        }
        while inner.last_start_ms.len() >= MAX_CLIENT_STATES {
            let Some(victim) = inner.last_start_order.iter().find(|id| {
                !inner.in_flight.contains_key(*id)
                    && inner
                        .last_start_ms
                        .get(*id)
                        .is_none_or(|start| *start <= now_ms - MIN_CLIENT_INTERVAL_MS)
            }).cloned() else {
                return Err(OAuthFailure::new(
                    429,
                    "temporarily_unavailable",
                    Some("metadata fetch client state is at capacity".to_string()),
                ));
            };
            inner.last_start_ms.remove(&victim);
            inner.last_start_order.retain(|id| id != &victim);
        }
        Ok(())
    }

    fn origin_state_mut<'a>(
        inner: &'a mut CacheInner,
        origin: &str,
        now_ms: i64,
    ) -> Result<&'a mut OriginState, OAuthFailure> {
        if let Some(index) = inner.origins.iter().position(|(name, _)| name == origin) {
            let pair = inner.origins.remove(index);
            inner.origins.push(pair);
            let (_, state) = inner.origins.last_mut().expect("just pushed");
            return Ok(state);
        }
        while inner.origins.len() >= MAX_ORIGINS {
            let victim = inner
                .origins
                .iter()
                .position(|(_, state)| state.active == 0 && state.starts.is_empty());
            let Some(index) = victim else {
                return Err(OAuthFailure::new(
                    429,
                    "temporarily_unavailable",
                    Some("metadata fetch origin state is at capacity".to_string()),
                ));
            };
            inner.origins.remove(index);
        }
        let _ = now_ms;
        inner.origins.push((origin.to_string(), OriginState::default()));
        let (_, state) = inner.origins.last_mut().expect("just pushed");
        Ok(state)
    }

    /// F4: acquire a fetch permit, pacing checks in library order.
    /// The permit counts one active fetch globally and per origin;
    /// dropping it releases both. Returns the permit plus the
    /// previous per-id start mark (for Busy restoration).
    pub fn acquire_permit(
        self: &Arc<Self>,
        client_id: &str,
        origin: &str,
        now_ms: i64,
    ) -> Result<(FetchPermit, Option<i64>), OAuthFailure> {
        let mut inner = self.inner.lock().expect("cache lock");
        let previous_start = inner.last_start_ms.get(client_id).copied();
        if let Some(started) = previous_start
            && started > now_ms - MIN_CLIENT_INTERVAL_MS
        {
            return Err(OAuthFailure::new(
                429,
                "temporarily_unavailable",
                Some("metadata document fetch is within the per-client minimum interval".to_string()),
            ));
        }
        Self::ensure_client_capacity(&mut inner, client_id, now_ms)?;
        Self::origin_state_mut(&mut inner, origin, now_ms)?;
        Self::prune_starts(&mut inner.global_starts, now_ms);
        if inner.active >= MAX_ACTIVE {
            return Err(OAuthFailure::new(
                429,
                "temporarily_unavailable",
                Some("global metadata fetch concurrency limit exceeded".to_string()),
            ));
        }
        if let Some((_, state)) = inner.origins.iter().find(|(name, _)| name == origin)
            && state.active >= MAX_ORIGIN_ACTIVE
        {
            return Err(OAuthFailure::new(
                429,
                "temporarily_unavailable",
                Some("metadata fetch concurrency limit exceeded for client origin".to_string()),
            ));
        }
        if inner.global_starts.len() >= MAX_GLOBAL_STARTS_PER_MINUTE {
            return Err(OAuthFailure::new(
                429,
                "temporarily_unavailable",
                Some("global metadata fetch rate limit exceeded".to_string()),
            ));
        }
        {
            let (_, state) = inner
                .origins
                .iter_mut()
                .find(|(name, _)| name == origin)
                .expect("origin state ensured");
            Self::prune_starts(&mut state.starts, now_ms);
            if state.starts.len() >= MAX_ORIGIN_STARTS_PER_MINUTE {
                return Err(OAuthFailure::new(
                    429,
                    "temporarily_unavailable",
                    Some("metadata fetch rate limit exceeded for client origin".to_string()),
                ));
            }
            state.starts.push_back(now_ms);
            state.active += 1;
        }
        inner.active += 1;
        inner.global_starts.push_back(now_ms);
        if !inner.last_start_order.iter().any(|id| id == client_id) {
            inner.last_start_order.push_back(client_id.to_string());
        }
        inner.last_start_ms.insert(client_id.to_string(), now_ms);
        drop(inner);
        Ok((
            FetchPermit {
                cache: Arc::clone(self),
                origin: origin.to_string(),
                released: AtomicBool::new(false),
            },
            previous_start,
        ))
    }

    /// F5: a settled fetch clears the per-id start mark; a failed one
    /// moves it to the failure time (or restores the previous mark
    /// for local-capacity failures).
    pub fn settle_mark(&self, client_id: &str, outcome: &FetchOutcome, previous_start: Option<i64>, now_ms: i64) {
        let mut inner = self.inner.lock().expect("cache lock");
        match outcome {
            FetchOutcome::Fetched(_) => {
                inner.last_start_ms.remove(client_id);
                inner.last_start_order.retain(|id| id != client_id);
            }
            FetchOutcome::Failed(failure) => {
                if failure.restore_mark {
                    match previous_start {
                        Some(start) => {
                            inner.last_start_ms.insert(client_id.to_string(), start);
                        }
                        None => {
                            inner.last_start_ms.remove(client_id);
                        }
                    }
                } else {
                    inner.last_start_ms.insert(client_id.to_string(), now_ms);
                }
            }
        }
    }

    /// Register a started fetch for joiners (F6).
    pub fn begin_in_flight(&self, client_id: &str, started_ms: i64) -> Arc<InFlight> {
        let flight = Arc::new(InFlight::new(started_ms));
        let mut inner = self.inner.lock().expect("cache lock");
        inner
            .in_flight
            .insert(client_id.to_string(), Arc::clone(&flight));
        flight
    }

    pub fn join_in_flight(&self, client_id: &str) -> Option<Arc<InFlight>> {
        self.inner
            .lock()
            .expect("cache lock")
            .in_flight
            .get(client_id)
            .cloned()
    }

    /// End a fetch registration (starter finished or abandoned).
    pub fn end_in_flight(&self, client_id: &str, flight: &Arc<InFlight>) {
        let mut inner = self.inner.lock().expect("cache lock");
        if inner
            .in_flight
            .get(client_id)
            .is_some_and(|current| Arc::ptr_eq(current, flight))
        {
            inner.in_flight.remove(client_id);
        }
    }

    /// Retire a fetch whose joiner gave up (F6): the starter's result
    /// is discarded when it settles.
    pub fn retire_in_flight(&self, client_id: &str, flight: &Arc<InFlight>) {
        flight.retired.store(true, Ordering::SeqCst);
        self.end_in_flight(client_id, flight);
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_date(epoch_s: i64) -> String {
        chrono::DateTime::from_timestamp(epoch_s, 0)
            .unwrap()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string()
    }

    const NOW_MS: i64 = 1_700_000_000_000;
    const NOW_S: i64 = 1_700_000_000;

    fn headers(cache_control: Option<&str>) -> CacheHeaders {
        CacheHeaders {
            cache_control: cache_control.map(str::to_string),
            date: Some(http_date(NOW_S)),
            ..Default::default()
        }
    }

    #[test]
    fn freshness_rules() {
        // max-age runs from receipt: the library applies no age
        // correction on this path (only the Expires path corrects).
        let h = CacheHeaders {
            cache_control: Some("max-age=60".to_string()),
            date: Some(http_date(NOW_S - 10)),
            ..Default::default()
        };
        assert_eq!(h.compute_expires_at(NOW_MS), NOW_MS + 60_000);

        let mut h = headers(Some("max-age=60"));
        h.age = Some("20".to_string());
        assert_eq!(h.compute_expires_at(NOW_MS), NOW_MS + 60_000);

        // s-maxage beats max-age.
        let h = headers(Some("max-age=5, s-maxage=120"));
        assert_eq!(h.compute_expires_at(NOW_MS), NOW_MS + 120_000);

        // Duplicated directives are ignored entirely.
        let h = headers(Some("max-age=60, max-age=30"));
        assert_eq!(h.compute_expires_at(NOW_MS), NOW_MS);

        // Non-numeric max-age is ignored.
        let h = headers(Some("max-age=abc"));
        assert_eq!(h.compute_expires_at(NOW_MS), NOW_MS);

        // Operator lifetime caps at one hour.
        let h = headers(Some("max-age=7200"));
        assert_eq!(h.compute_expires_at(NOW_MS), NOW_MS + 3_600_000);

        // Expires/Date lifetime.
        let mut h = headers(None);
        h.expires = Some(http_date(NOW_S + 100));
        h.date = Some(http_date(NOW_S - 50));
        assert_eq!(h.compute_expires_at(NOW_MS), NOW_MS + 150_000);

        // No freshness information: already stale.
        let h = headers(None);
        assert_eq!(h.compute_expires_at(NOW_MS), NOW_MS);
    }

    #[test]
    fn cacheable_rules() {
        assert!(headers(Some("max-age=60")).is_cacheable());
        assert!(!headers(Some("no-store")).is_cacheable());
        assert!(!headers(Some("private")).is_cacheable());
        assert!(!headers(Some("max-age=60, no-store")).is_cacheable());
        let mut h = headers(None);
        h.vary = Some("Accept-Encoding, *".to_string());
        assert!(!h.is_cacheable());
        let mut h = headers(None);
        h.vary = Some("Accept-Encoding".to_string());
        assert!(h.is_cacheable());
    }
}
