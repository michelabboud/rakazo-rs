//! Subscription plan limits (BIL-5): how much of a
//! member's own ChatGPT or Claude sign-in allowance is
//! left, read from the provider with the member's own
//! token and cached per sign-in in process memory.
//! TS roots: `packages/adapters/src/billing/
//! plan-limits.ts` (the reader and its cache rules) and
//! `plan-limits-providers.ts` (the two provider reads
//! and parsers). The cache is per process on purpose:
//! readings are never written to the database, and an
//! expired token reads nothing (the caller starts the
//! models area's refresh instead, L4).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use tokio::sync::{Mutex, OnceCell};

use rakazo_contracts::billing::{PlanLimitPeriod, PlanLimitWindow, PlanLimitsStatus};

use crate::object_storage::BoxFuture;

/// A fresh reading is reused this long after a good
/// read; a failure or an explicit refresh is not
/// retried sooner (L6).
const FRESH_MS: i64 = 60_000;
const FAILURE_RETRY_MS: i64 = 15_000;
/// Older readings are dropped rather than shown.
const STALE_MS: i64 = 30 * 60_000;
const MAX_ENTRIES: usize = 512;

const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub const CHATGPT_PROVIDER: &str = "openai-codex";
pub const CLAUDE_PROVIDER: &str = "anthropic";

/// Providers with a subscription allowance reader, in
/// registry order (TS `PLAN_LIMIT_PROVIDERS`).
pub const PLAN_LIMIT_PROVIDERS: [&str; 2] = [CHATGPT_PROVIDER, CLAUDE_PROVIDER];

/// The parts of a stored OAuth credential a provider
/// read needs. Tokens never appear in errors or logs.
#[derive(Clone, Debug)]
pub struct PlanCredential {
    pub access: String,
    /// Expiry in milliseconds since the epoch (f64:
    /// the stored JSON number, unrounded).
    pub expires_ms: f64,
    /// The credential's stored fields, in order (the
    /// ChatGPT account id may live here).
    pub fields: Vec<(String, Value)>,
}

/// One reading, as the handler answers it.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanLimitsReading {
    pub status: PlanLimitsStatus,
    /// ISO instant of a good read; `None` when the
    /// reading is unavailable (the TS `fetchedAt: null`).
    pub fetched_at: Option<String>,
    pub windows: Vec<PlanLimitWindow>,
}

impl PlanLimitsReading {
    pub fn unavailable() -> Self {
        Self {
            status: PlanLimitsStatus::Unavailable,
            fetched_at: None,
            windows: Vec::new(),
        }
    }
}

/// The bounded JSON GET every provider read rides on
/// (P1): a redirect, a non-2xx status, an over-cap body
/// or invalid JSON is an error. Error text carries no
/// account detail.
pub trait PlanLimitsHttp: Send + Sync {
    fn get_json<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
    ) -> BoxFuture<'a, Option<Value>>;
}

/// The production executor: reqwest, redirects refused,
/// ten-second timeout, 64 KiB body cap.
pub struct ReqwestPlanLimitsHttp {
    client: reqwest::Client,
}

impl ReqwestPlanLimitsHttp {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }
}

impl Default for ReqwestPlanLimitsHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanLimitsHttp for ReqwestPlanLimitsHttp {
    fn get_json<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
    ) -> BoxFuture<'a, Option<Value>> {
        let client = self.client.clone();
        let url = url.to_owned();
        let headers = headers.to_vec();
        Box::pin(async move {
            let mut request = client
                .get(&url)
                .timeout(REQUEST_TIMEOUT)
                .header("accept", "application/json");
            for (name, value) in &headers {
                request = request.header(name.as_str(), value.as_str());
            }
            let mut resp = request.send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let mut bytes: Vec<u8> = Vec::new();
            loop {
                let chunk = resp.chunk().await.ok()?;
                match chunk {
                    Some(chunk) => {
                        bytes.extend_from_slice(&chunk);
                        if bytes.len() > MAX_RESPONSE_BYTES {
                            return None;
                        }
                    }
                    None => break,
                }
            }
            serde_json::from_slice(&bytes).ok()
        })
    }
}

fn record(value: &Value) -> Option<&serde_json::Map<String, Value>> {
    value.as_object()
}

fn percent(value: Option<&Value>) -> Option<f64> {
    let number = value.and_then(Value::as_f64)?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    Some(number.min(100.0))
}

fn iso_ms(ms: i64) -> Option<String> {
    // JS `Date` range: outside it the instant is invalid.
    if !(-8_640_000_000_000_000..=8_640_000_000_000_000).contains(&ms) {
        return None;
    }
    let days = ms.div_euclid(86_400_000);
    let within_day = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        within_day / 3_600_000,
        (within_day % 3_600_000) / 60_000,
        (within_day % 60_000) / 1_000,
        within_day % 1_000
    ))
}

/// Days since 1970-01-01 to a civil date (Howard
/// Hinnant's algorithm, as in `inbound_email`).
fn civil_from_days(days: i64) -> (i64, u8, u8) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Seconds since the epoch or an ISO string; anything
/// else is unknown (returns `None`).
fn reset_time(value: Option<&Value>) -> Option<String> {
    let ms = match value {
        Some(Value::Number(number)) => number.as_f64().map(|seconds| seconds * 1000.0)?,
        Some(Value::String(text)) => parse_iso_ms(text)?,
        _ => return None,
    };
    if !ms.is_finite() || ms <= 0.0 {
        return None;
    }
    iso_ms(ms as i64)
}

fn parse_iso_ms(text: &str) -> Option<f64> {
    let timestamp: jiff::Timestamp = text.parse().ok()?;
    Some(timestamp.as_millisecond() as f64)
}

fn reset_time_with_fallback(
    reset_at: Option<&Value>,
    reset_after_seconds: Option<&Value>,
    now_ms: i64,
) -> Option<String> {
    if let Some(absolute) = reset_time(reset_at) {
        return Some(absolute);
    }
    let seconds = reset_after_seconds.and_then(Value::as_f64)?;
    if seconds.is_finite() && seconds > 0.0 {
        let target = (now_ms as f64 + seconds * 1000.0) as i64;
        return iso_ms(target);
    }
    None
}

fn period_for(seconds: Option<&Value>) -> Option<PlanLimitPeriod> {
    let seconds = seconds.and_then(Value::as_f64)?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    if seconds <= 86_400.0 {
        Some(PlanLimitPeriod::Session)
    } else if seconds <= 8.0 * 86_400.0 {
        Some(PlanLimitPeriod::Week)
    } else {
        Some(PlanLimitPeriod::Month)
    }
}

/// Session and weekly windows; per-model weekly limits
/// do not gate the shared allowance (P2).
pub fn parse_claude_plan_limits(payload: &Value) -> Option<Vec<PlanLimitWindow>> {
    let body = record(payload)?;
    let mut windows = Vec::new();
    for (key, period) in [
        ("five_hour", PlanLimitPeriod::Session),
        ("seven_day", PlanLimitPeriod::Week),
    ] {
        let Some(window) = body.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        let window = record(window)?;
        windows.push(PlanLimitWindow {
            period,
            used_percent: percent(window.get("utilization"))?,
            resets_at: reset_time(window.get("resets_at")),
        });
    }
    Some(windows)
}

/// The account's primary and secondary windows, named
/// by their length; two windows of one period keep the
/// fuller one (P4).
pub fn parse_chatgpt_plan_limits(payload: &Value, now_ms: i64) -> Option<Vec<PlanLimitWindow>> {
    let limits = record(record(payload)?.get("rate_limit")?)?;
    let mut by_period: Vec<PlanLimitWindow> = Vec::new();
    for key in ["primary_window", "secondary_window"] {
        let Some(window) = limits.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        let window = record(window)?;
        let Some(period) = period_for(window.get("limit_window_seconds")) else {
            continue;
        };
        let parsed = PlanLimitWindow {
            period,
            used_percent: percent(window.get("used_percent"))?,
            resets_at: reset_time_with_fallback(
                window.get("reset_at"),
                window.get("reset_after_seconds"),
                now_ms,
            ),
        };
        match by_period
            .iter_mut()
            .find(|existing| existing.period == period)
        {
            Some(existing) => {
                if parsed.used_percent > existing.used_percent {
                    *existing = parsed;
                }
            }
            None => by_period.push(parsed),
        }
    }
    Some(by_period)
}

fn non_blank_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    }
}

fn decode_jwt_payload(token: &str) -> Option<serde_json::Map<String, Value>> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut padded = parts[1].replace('-', "+").replace('_', "/");
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.as_object().cloned()
}

/// The ChatGPT account the sign-in belongs to: the
/// stored `accountId`, else the `chatgpt_account_id`
/// claim inside the access JWT's OpenAI auth namespace,
/// else the token's top-level claim (P3).
pub fn oauth_credential_account_id(credential: &PlanCredential) -> Option<String> {
    let direct = credential
        .fields
        .iter()
        .find(|(key, _)| key == "accountId")
        .and_then(|(_, value)| non_blank_string(Some(value)));
    if let Some(direct) = direct {
        return Some(direct);
    }
    let payload = decode_jwt_payload(&credential.access)?;
    let namespaced = payload
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object);
    let claim = namespaced.and_then(|claims| non_blank_string(claims.get("chatgpt_account_id")));
    claim.or_else(|| non_blank_string(payload.get("chatgpt_account_id")))
}

trait AllowanceReader: Send + Sync {
    fn name(&self) -> &'static str;
    fn read<'a>(
        &'a self,
        credential: &'a PlanCredential,
        http: &'a dyn PlanLimitsHttp,
        now_ms: i64,
    ) -> BoxFuture<'a, Option<Vec<PlanLimitWindow>>>;
}

struct ClaudeReader;

impl AllowanceReader for ClaudeReader {
    fn name(&self) -> &'static str {
        "Claude"
    }

    fn read<'a>(
        &'a self,
        credential: &'a PlanCredential,
        http: &'a dyn PlanLimitsHttp,
        _now_ms: i64,
    ) -> BoxFuture<'a, Option<Vec<PlanLimitWindow>>> {
        Box::pin(async move {
            let headers = vec![
                (
                    "authorization".to_owned(),
                    format!("Bearer {}", credential.access),
                ),
                ("anthropic-beta".to_owned(), "oauth-2025-04-20".to_owned()),
            ];
            let payload = http
                .get_json("https://api.anthropic.com/api/oauth/usage", &headers)
                .await?;
            parse_claude_plan_limits(&payload)
        })
    }
}

struct ChatGptReader;

impl AllowanceReader for ChatGptReader {
    fn name(&self) -> &'static str {
        "ChatGPT"
    }

    fn read<'a>(
        &'a self,
        credential: &'a PlanCredential,
        http: &'a dyn PlanLimitsHttp,
        now_ms: i64,
    ) -> BoxFuture<'a, Option<Vec<PlanLimitWindow>>> {
        Box::pin(async move {
            let account_id = oauth_credential_account_id(credential)?;
            let headers = vec![
                (
                    "authorization".to_owned(),
                    format!("Bearer {}", credential.access),
                ),
                ("chatgpt-account-id".to_owned(), account_id),
                ("originator".to_owned(), "rakazo".to_owned()),
            ];
            let payload = http
                .get_json("https://chatgpt.com/backend-api/wham/usage", &headers)
                .await?;
            parse_chatgpt_plan_limits(&payload, now_ms)
        })
    }
}

fn allowance_reader(provider: &str) -> Option<&'static dyn AllowanceReader> {
    match provider {
        CLAUDE_PROVIDER => Some(&ClaudeReader),
        CHATGPT_PROVIDER => Some(&ChatGptReader),
        _ => None,
    }
}

/// The subscription's own name for a provider (L11),
/// or `None` when it has no allowance reader.
pub fn plan_limit_provider_name(provider: &str) -> Option<&'static str> {
    allowance_reader(provider).map(|reader| reader.name())
}

#[derive(Clone)]
struct CacheEntry {
    windows: Vec<PlanLimitWindow>,
    read_at_ms: i64,
    retry_at_ms: i64,
    refresh_at_ms: i64,
    stale: bool,
}

/// Reads subscription allowances with the member's own
/// sign-in (L5-L10). Readings are cached per key in
/// insertion order (at most 512, the oldest written is
/// dropped); two requests for one key at once share one
/// provider call.
pub struct PlanLimitsReader {
    http: Arc<dyn PlanLimitsHttp>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    cache: Mutex<Vec<(String, CacheEntry)>>,
    pending: Mutex<HashMap<String, Arc<OnceCell<PlanLimitsReading>>>>,
}

impl PlanLimitsReader {
    pub fn new(http: Arc<dyn PlanLimitsHttp>) -> Self {
        Self {
            http,
            clock: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0)
            }),
            cache: Mutex::new(Vec::new()),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Test seam: inject the clock the cache reads.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    /// A freshness-aware reading, or `None` when the
    /// provider declares no subscription allowance.
    pub async fn read_snapshot(
        &self,
        key: &str,
        provider: &str,
        credential: Option<&PlanCredential>,
        refresh: bool,
    ) -> Option<PlanLimitsReading> {
        let reader = allowance_reader(provider)?;
        let now = self.now();
        let cached = {
            let cache = self.cache.lock().await;
            cache.iter().find(|(k, _)| k == key).map(|(_, e)| e.clone())
        };
        let expired = match credential {
            None => true,
            Some(credential) => credential.expires_ms <= now as f64,
        };
        // An expired token reads nothing; the caller has
        // a refresh started (L4).
        if expired {
            return Some(match &cached {
                Some(entry) => snapshot(entry, now),
                None => PlanLimitsReading::unavailable(),
            });
        }
        if let Some(entry) = &cached {
            let wait_until = if refresh {
                entry.refresh_at_ms
            } else {
                entry.retry_at_ms
            };
            if wait_until > now {
                return Some(snapshot(entry, now));
            }
        }
        let credential = credential
            .expect("non-expired credential checked above")
            .clone();
        let cell = {
            let mut pending = self.pending.lock().await;
            pending
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };
        let reading = cell
            .get_or_init(|| async move { self.read_fresh(key, reader, &credential).await })
            .await
            .clone();
        {
            let mut pending = self.pending.lock().await;
            if pending
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(current, &cell))
            {
                pending.remove(key);
            }
        }
        Some(reading)
    }

    async fn read_fresh(
        &self,
        key: &str,
        reader: &'static dyn AllowanceReader,
        credential: &PlanCredential,
    ) -> PlanLimitsReading {
        match reader
            .read(credential, self.http.as_ref(), self.now())
            .await
        {
            Some(windows) if !windows.is_empty() => {
                let at = self.now();
                let reading = PlanLimitsReading {
                    status: PlanLimitsStatus::Ok,
                    fetched_at: iso_ms(at),
                    windows: windows.clone(),
                };
                self.store(
                    key,
                    CacheEntry {
                        windows,
                        read_at_ms: at,
                        retry_at_ms: at + FRESH_MS,
                        refresh_at_ms: at + FAILURE_RETRY_MS,
                        stale: false,
                    },
                )
                .await;
                reading
            }
            Some(_) => {
                let at = self.now();
                self.store(
                    key,
                    CacheEntry {
                        windows: Vec::new(),
                        read_at_ms: 0,
                        retry_at_ms: at + FAILURE_RETRY_MS,
                        refresh_at_ms: at + FAILURE_RETRY_MS,
                        stale: true,
                    },
                )
                .await;
                PlanLimitsReading::unavailable()
            }
            None => {
                // Provider errors can carry account
                // details; keep only the last good
                // reading as stale (L9).
                let at = self.now();
                let previous = {
                    let cache = self.cache.lock().await;
                    cache.iter().find(|(k, _)| k == key).map(|(_, e)| e.clone())
                };
                match previous {
                    Some(entry)
                        if !entry.windows.is_empty() && at - entry.read_at_ms < STALE_MS =>
                    {
                        let reading = PlanLimitsReading {
                            status: PlanLimitsStatus::Stale,
                            fetched_at: iso_ms(entry.read_at_ms),
                            windows: entry.windows.clone(),
                        };
                        self.store(
                            key,
                            CacheEntry {
                                retry_at_ms: at + FAILURE_RETRY_MS,
                                refresh_at_ms: at + FAILURE_RETRY_MS,
                                stale: true,
                                ..entry
                            },
                        )
                        .await;
                        reading
                    }
                    _ => {
                        self.store(
                            key,
                            CacheEntry {
                                windows: Vec::new(),
                                read_at_ms: 0,
                                retry_at_ms: at + FAILURE_RETRY_MS,
                                refresh_at_ms: at + FAILURE_RETRY_MS,
                                stale: true,
                            },
                        )
                        .await;
                        PlanLimitsReading::unavailable()
                    }
                }
            }
        }
    }

    async fn store(&self, key: &str, entry: CacheEntry) {
        let mut cache = self.cache.lock().await;
        if let Some(at) = cache.iter().position(|(k, _)| k == key) {
            cache.remove(at);
        }
        if cache.len() >= MAX_ENTRIES {
            cache.remove(0);
        }
        cache.push((key.to_owned(), entry));
    }
}

fn snapshot(entry: &CacheEntry, now: i64) -> PlanLimitsReading {
    if entry.windows.is_empty() || entry.read_at_ms <= 0 || now - entry.read_at_ms >= STALE_MS {
        return PlanLimitsReading::unavailable();
    }
    PlanLimitsReading {
        status: if entry.stale || now - entry.read_at_ms >= FRESH_MS {
            PlanLimitsStatus::Stale
        } else {
            PlanLimitsStatus::Ok
        },
        fetched_at: iso_ms(entry.read_at_ms),
        windows: entry.windows.clone(),
    }
}
