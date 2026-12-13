//! TS source: ~/projects/rakazo/packages/auth/src/api-keys.ts
//! (plus `ApiKey` model in packages/db/prisma/schema.prisma,
//! `API_KEY_NAME_LIMIT` in packages/contracts/src/bot-access/bot-access.ts,
//! and `start` display in apps/api/src/bot-access/api-key-routes.ts)
//!
//! Rust twin of the `@better-auth/api-key` plugin config in TS: `rkz_`-prefixed
//! keys, only a SHA-256 hash is stored, a key reaches no session
//! (`enableSessionForAPIKeys` stays false), names are required and capped, and
//! each key is limited to 60 requests per 60 s (deployment override via
//! `API_KEY_REQUESTS_PER_MINUTE`, applied by `sync_api_key_rate_limit`).
//! The in-memory limiter here is clock-injected; the Postgres-backed twin
//! belongs to the db/api slice (see `sync_api_key_rate_limit` note).

use std::collections::{HashMap, VecDeque};
use std::io::Read;

use base64::Engine;
use sha2::Digest;

/// Marks a Rakazo key in logs and secret scanners.
pub const API_KEY_PREFIX: &str = "rkz_";

/// Longest accepted key name (`API_KEY_NAME_LIMIT` in contracts).
pub const API_KEY_NAME_LIMIT: usize = 64;

/// Bytes of entropy behind one generated key (256 bits).
pub const API_KEY_ENTROPY_BYTES: usize = 32;

/// Leading plaintext shown when listing keys (`start` column).
pub const API_KEY_START_LEN: usize = 6;

/// Requests one key may make in a window; a key that runs out waits for the window to pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiKeyRateLimit {
    pub time_window_ms: u64,
    pub max_requests: u32,
}

pub const API_KEY_RATE_LIMIT: ApiKeyRateLimit = ApiKeyRateLimit {
    time_window_ms: 60_000,
    max_requests: 60,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedApiKey {
    Ok { user_id: String, key_id: String },
    Invalid,
    RateLimited { retry_after_ms: u64 },
}

/// Shape of the plugin's `verifyApiKey` answer (TS `VerifyResult`).
#[derive(Clone, Debug)]
pub struct VerifyResult {
    pub valid: bool,
    pub error_code: Option<String>,
    pub try_again_in_ms: Option<u64>,
    pub key_id: Option<String>,
    pub reference_id: Option<String>,
}

/// Reads `verifyApiKey`'s answer: an unknown, disabled or expired key is simply invalid.
pub fn verified_api_key(result: &VerifyResult) -> VerifiedApiKey {
    if result.valid
        && let (Some(key_id), Some(reference_id)) = (&result.key_id, &result.reference_id)
    {
        return VerifiedApiKey::Ok {
            user_id: reference_id.clone(),
            key_id: key_id.clone(),
        };
    }
    if result.error_code.as_deref() == Some("RATE_LIMITED") {
        return VerifiedApiKey::RateLimited {
            retry_after_ms: result
                .try_again_in_ms
                .unwrap_or(API_KEY_RATE_LIMIT.time_window_ms),
        };
    }
    VerifiedApiKey::Invalid
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ApiKeyError {
    #[error("API key name is required")]
    EmptyName,
    #[error("API key name exceeds {API_KEY_NAME_LIMIT} characters")]
    NameTooLong,
    #[error("OS entropy unavailable")]
    EntropyUnavailable,
}

/// Trims and validates a key name the way the contracts schema does
/// (`z.string().trim().min(1).max(API_KEY_NAME_LIMIT)`); the plugin also
/// requires a name (`requireName: true`).
pub fn validate_api_key_name(name: &str) -> Result<String, ApiKeyError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ApiKeyError::EmptyName);
    }
    if trimmed.chars().count() > API_KEY_NAME_LIMIT {
        return Err(ApiKeyError::NameTooLong);
    }
    Ok(trimmed.to_string())
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The only form of a key that may be stored: SHA-256 of the full
/// presented plaintext, prefix included. The TS plugin's default hasher
/// (`@better-auth/api-key`, registered with defaults in
/// `packages/auth/src/api-keys.ts`) stores base64url-no-pad, so a TS-written
/// `api_keys.key` row verifies here byte-for-byte.
pub fn hash_api_key(plaintext: &str) -> String {
    encode_key_digest(&sha2::Sha256::digest(plaintext.as_bytes()))
}

fn encode_key_digest(digest: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// The pre-cutover Rust form (lowercase hex). Rows minted by the old Rust
/// hasher keep verifying so a database cutover needs no key reset.
#[cfg(test)]
fn hash_api_key_legacy_hex(plaintext: &str) -> String {
    hex_lower(&sha2::Sha256::digest(plaintext.as_bytes()))
}

/// True when `stored` is either encoding of SHA-256(`presented`): the TS
/// canonical base64url-no-pad form, or the legacy Rust hex form.
fn stored_key_matches(presented: &str, stored: &str) -> bool {
    let digest = sha2::Sha256::digest(presented.as_bytes());
    hashes_equal(&encode_key_digest(&digest), stored) || hashes_equal(&hex_lower(&digest), stored)
}

/// Constant-time equality for same-length hashes (length leak is harmless:
/// stored hashes are fixed-length hex).
pub fn hashes_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// A minted key: plaintext exists only here, never in `StoredApiKey`.
#[derive(Clone, Debug)]
pub struct GeneratedApiKey {
    pub plaintext: String,
    /// Stored form of the key: base64url-no-pad SHA-256 (TS plugin form).
    pub hash: String,
    pub start: String,
}

/// Builds `rkz_` + base64url-nopad(entropy) from exactly 32 entropy bytes.
pub fn generate_api_key_from_entropy(entropy: &[u8; API_KEY_ENTROPY_BYTES]) -> GeneratedApiKey {
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(entropy);
    let plaintext = format!("{API_KEY_PREFIX}{body}");
    GeneratedApiKey {
        start: plaintext.chars().take(API_KEY_START_LEN).collect(),
        hash: hash_api_key(&plaintext),
        plaintext,
    }
}

/// Mints a key from OS entropy (`/dev/urandom` on Unix, the deployment target).
pub fn generate_api_key() -> Result<GeneratedApiKey, ApiKeyError> {
    let mut entropy = [0u8; API_KEY_ENTROPY_BYTES];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut entropy))
        .map_err(|_| ApiKeyError::EntropyUnavailable)?;
    Ok(generate_api_key_from_entropy(&entropy))
}

/// Stored form of a key (Prisma `ApiKey` model). `key` holds only the hash.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredApiKey {
    pub id: String,
    pub name: Option<String>,
    /// Display prefix of the plaintext (`start` column), never the secret.
    pub start: Option<String>,
    /// Owning user id (Prisma `referenceId`).
    pub reference_id: String,
    pub prefix: Option<String>,
    /// Base64url-no-pad SHA-256 of the full plaintext key (TS plugin
    /// form; legacy hex rows still verify); plaintext is never stored.
    pub key: String,
    #[serde(default = "default_true_opt")]
    pub enabled: Option<bool>,
    #[serde(default = "default_true_opt")]
    pub rate_limit_enabled: Option<bool>,
    pub rate_limit_time_window: Option<u64>,
    pub rate_limit_max: Option<u32>,
    #[serde(default)]
    pub request_count: Option<u64>,
    #[serde(rename = "expiresAt", default)]
    pub expires_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(rename = "lastRequest", default)]
    pub last_request_ms: Option<i64>,
}

fn default_true_opt() -> Option<bool> {
    Some(true)
}

impl StoredApiKey {
    pub fn is_enabled(&self) -> bool {
        self.enabled != Some(false)
    }

    pub fn rate_limit(&self) -> ApiKeyRateLimit {
        ApiKeyRateLimit {
            time_window_ms: self
                .rate_limit_time_window
                .unwrap_or(API_KEY_RATE_LIMIT.time_window_ms),
            max_requests: self
                .rate_limit_max
                .unwrap_or(API_KEY_RATE_LIMIT.max_requests),
        }
    }

    pub fn is_expired_at(&self, now_ms: i64) -> bool {
        self.expires_at_ms.is_some_and(|exp| exp <= now_ms)
    }
}

pub struct CreatedApiKey {
    pub record: StoredApiKey,
    /// Plaintext shown once, at creation; nowhere else.
    pub plaintext: String,
}

/// Creates a hash-only record for a new key. `max_requests` is the deployment
/// override (`API_KEY_REQUESTS_PER_MINUTE`); `None` keeps the default 60.
pub fn create_api_key(
    id: &str,
    user_id: &str,
    name: &str,
    entropy: &[u8; API_KEY_ENTROPY_BYTES],
    now_ms: i64,
    max_requests: Option<u32>,
) -> Result<CreatedApiKey, ApiKeyError> {
    let name = validate_api_key_name(name)?;
    let generated = generate_api_key_from_entropy(entropy);
    let record = StoredApiKey {
        id: id.to_string(),
        name: Some(name),
        start: Some(generated.start.clone()),
        reference_id: user_id.to_string(),
        prefix: Some(API_KEY_PREFIX.to_string()),
        key: generated.hash.clone(),
        enabled: Some(true),
        rate_limit_enabled: Some(true),
        rate_limit_time_window: Some(API_KEY_RATE_LIMIT.time_window_ms),
        rate_limit_max: Some(max_requests.unwrap_or(API_KEY_RATE_LIMIT.max_requests)),
        request_count: Some(0),
        expires_at_ms: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        last_request_ms: None,
    };
    Ok(CreatedApiKey {
        record,
        plaintext: generated.plaintext,
    })
}

/// Brings existing rate-limited keys in line with the configured per-minute
/// limit (TS `syncApiKeyRateLimit`): updates rows whose limit is enabled
/// (true or null) and whose max differs (or is null); returns the count.
pub fn sync_api_key_rate_limit(records: &mut [StoredApiKey], max_requests: u32) -> usize {
    let mut count = 0;
    for record in records.iter_mut() {
        let limit_enabled = record.rate_limit_enabled != Some(false);
        let differs = record.rate_limit_max != Some(max_requests);
        if limit_enabled && differs {
            record.rate_limit_max = Some(max_requests);
            count += 1;
        }
    }
    count
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateLimitDecision {
    Allowed,
    Limited { retry_after_ms: u64 },
}

/// In-memory sliding-window limiter (assignment: 60 requests / 60 s per key).
/// Timestamps are caller-supplied (`now_ms`) so tests inject the clock.
/// Only allowed requests are recorded.
#[derive(Clone, Debug, Default)]
pub struct SlidingWindowRateLimiter {
    hits: HashMap<String, VecDeque<i64>>,
}

impl SlidingWindowRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one attempt for `key_id` at `now_ms` under the given window/limit.
    pub fn allow(
        &mut self,
        key_id: &str,
        now_ms: i64,
        window_ms: u64,
        max_requests: u32,
    ) -> RateLimitDecision {
        let window = window_ms.max(1) as i64;
        let cutoff = now_ms.saturating_sub(window);
        let queue = self.hits.entry(key_id.to_string()).or_default();
        while queue.front().is_some_and(|&ts| ts <= cutoff) {
            queue.pop_front();
        }
        if (queue.len() as u32) < max_requests {
            queue.push_back(now_ms);
            RateLimitDecision::Allowed
        } else {
            let oldest = queue.front().copied().unwrap_or(now_ms);
            RateLimitDecision::Limited {
                retry_after_ms: (oldest + window - now_ms).max(1) as u64,
            }
        }
    }

    /// Convenience: the default 60-per-60 s limit.
    pub fn allow_default(&mut self, key_id: &str, now_ms: i64) -> RateLimitDecision {
        self.allow(
            key_id,
            now_ms,
            API_KEY_RATE_LIMIT.time_window_ms,
            API_KEY_RATE_LIMIT.max_requests,
        )
    }

    /// Drops timestamps at or before `now_ms - window_ms` and empty keys.
    pub fn prune(&mut self, now_ms: i64, window_ms: u64) {
        let cutoff = now_ms.saturating_sub(window_ms.max(1) as i64);
        self.hits.retain(|_, queue| {
            while queue.front().is_some_and(|&ts| ts <= cutoff) {
                queue.pop_front();
            }
            !queue.is_empty()
        });
    }

    pub fn tracked_keys(&self) -> usize {
        self.hits.len()
    }
}

/// Verifies one presented plaintext against one stored record: unknown,
/// disabled or expired keys are simply invalid; a valid key counts against
/// its own rate limit (its stored window/max, when rate limiting is on).
pub fn verify_against_stored(
    presented: &str,
    record: &StoredApiKey,
    limiter: &mut SlidingWindowRateLimiter,
    now_ms: i64,
) -> VerifiedApiKey {
    if !record.is_enabled() || record.is_expired_at(now_ms) {
        return VerifiedApiKey::Invalid;
    }
    if !stored_key_matches(presented, &record.key) {
        return VerifiedApiKey::Invalid;
    }
    if record.rate_limit_enabled != Some(false) {
        let limit = record.rate_limit();
        if let RateLimitDecision::Limited { retry_after_ms } =
            limiter.allow(&record.id, now_ms, limit.time_window_ms, limit.max_requests)
        {
            return VerifiedApiKey::RateLimited { retry_after_ms };
        }
    }
    VerifiedApiKey::Ok {
        user_id: record.reference_id.clone(),
        key_id: record.id.clone(),
    }
}

/// Finds the record whose hash matches the presented key, then applies
/// `verify_against_stored`. A miss consumes no rate-limit budget.
pub fn verify_api_key_record(
    presented: &str,
    records: &[StoredApiKey],
    limiter: &mut SlidingWindowRateLimiter,
    now_ms: i64,
) -> VerifiedApiKey {
    match records
        .iter()
        .find(|r| stored_key_matches(presented, &r.key))
    {
        Some(record) => verify_against_stored(presented, record, limiter, now_ms),
        None => VerifiedApiKey::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entropy(byte: u8) -> [u8; API_KEY_ENTROPY_BYTES] {
        [byte; API_KEY_ENTROPY_BYTES]
    }

    fn created(name: &str, now_ms: i64, max: Option<u32>) -> CreatedApiKey {
        create_api_key("k1", "u1", name, &entropy(7), now_ms, max).unwrap()
    }

    #[test]
    fn ported_constants() {
        assert_eq!(API_KEY_PREFIX, "rkz_");
        assert_eq!(API_KEY_RATE_LIMIT.max_requests, 60);
        assert_eq!(API_KEY_RATE_LIMIT.time_window_ms, 60_000);
        assert_eq!(API_KEY_NAME_LIMIT, 64);
    }

    #[test]
    fn valid_key_maps_to_ok() {
        let r = VerifyResult {
            valid: true,
            error_code: None,
            try_again_in_ms: None,
            key_id: Some("k1".into()),
            reference_id: Some("u1".into()),
        };
        assert_eq!(
            verified_api_key(&r),
            VerifiedApiKey::Ok {
                user_id: "u1".into(),
                key_id: "k1".into()
            }
        );
    }

    #[test]
    fn rate_limited_maps_with_retry() {
        let r = VerifyResult {
            valid: false,
            error_code: Some("RATE_LIMITED".into()),
            try_again_in_ms: Some(12_345),
            key_id: None,
            reference_id: None,
        };
        assert_eq!(
            verified_api_key(&r),
            VerifiedApiKey::RateLimited {
                retry_after_ms: 12_345
            }
        );
        let r2 = VerifyResult {
            try_again_in_ms: None,
            ..r.clone()
        };
        assert_eq!(
            verified_api_key(&r2),
            VerifiedApiKey::RateLimited {
                retry_after_ms: API_KEY_RATE_LIMIT.time_window_ms
            }
        );
    }

    #[test]
    fn unknown_or_keyless_valid_is_invalid() {
        let r = VerifyResult {
            valid: false,
            error_code: Some("NOT_FOUND".into()),
            try_again_in_ms: None,
            key_id: None,
            reference_id: None,
        };
        assert_eq!(verified_api_key(&r), VerifiedApiKey::Invalid);
        let keyless = VerifyResult { valid: true, ..r };
        assert_eq!(verified_api_key(&keyless), VerifiedApiKey::Invalid);
    }

    #[test]
    fn generation_is_prefix_led_deterministic_and_distinct() {
        let a = generate_api_key_from_entropy(&entropy(1));
        let b = generate_api_key_from_entropy(&entropy(1));
        let c = generate_api_key_from_entropy(&entropy(2));
        assert!(a.plaintext.starts_with("rkz_"));
        assert_eq!(a.plaintext.len(), 4 + 43);
        assert_eq!(a.plaintext, b.plaintext);
        assert_ne!(a.plaintext, c.plaintext);
        assert_eq!(a.start, "rkz_".to_string() + &a.plaintext[4..6]);
        assert_eq!(a.hash, hash_api_key(&a.plaintext));
        assert_eq!(a.hash.len(), 43, "base64url-no-pad SHA-256 (TS form)");
        let os = generate_api_key().unwrap();
        assert!(os.plaintext.starts_with("rkz_"));
        assert_eq!(os.hash, hash_api_key(&os.plaintext));
    }

    #[test]
    fn stored_record_holds_no_plaintext() {
        let c = created("batch-key", 1_000, None);
        let json = serde_json::to_string(&c.record).unwrap();
        assert!(!json.contains(&c.plaintext), "plaintext leaked: {json}");
        assert!(!json.contains(&c.plaintext[4..]), "key body leaked: {json}");
        assert_eq!(c.record.key, hash_api_key(&c.plaintext));
        assert_eq!(c.record.prefix.as_deref(), Some("rkz_"));
        assert_eq!(c.record.start.as_deref().unwrap().len(), API_KEY_START_LEN);
        assert_eq!(c.record.reference_id, "u1");
        assert_eq!(c.record.rate_limit_max, Some(60));
        assert_eq!(c.record.rate_limit_time_window, Some(60_000));
        assert_eq!(c.record.rate_limit_enabled, Some(true));
        assert_eq!(c.record.enabled, Some(true));
    }

    #[test]
    fn create_honors_configured_max_and_trims_name() {
        let c = created("  batch-key  ", 5, Some(240));
        assert_eq!(c.record.name.as_deref(), Some("batch-key"));
        assert_eq!(c.record.rate_limit_max, Some(240));
    }

    #[test]
    fn name_validation_matches_contracts_schema() {
        assert_eq!(validate_api_key_name(""), Err(ApiKeyError::EmptyName));
        assert_eq!(validate_api_key_name("   "), Err(ApiKeyError::EmptyName));
        assert_eq!(
            validate_api_key_name(&"x".repeat(65)),
            Err(ApiKeyError::NameTooLong)
        );
        assert!(validate_api_key_name(&"x".repeat(64)).is_ok());
        assert_eq!(validate_api_key_name("  k  ").unwrap(), "k");
    }

    #[test]
    fn verify_accepts_good_key_and_rejects_others() {
        let c = created("k", 0, None);
        let mut limiter = SlidingWindowRateLimiter::new();
        assert_eq!(
            verify_api_key_record(
                &c.plaintext,
                std::slice::from_ref(&c.record),
                &mut limiter,
                1_000
            ),
            VerifiedApiKey::Ok {
                user_id: "u1".into(),
                key_id: "k1".into()
            }
        );
        assert_eq!(
            verify_api_key_record(
                "rkz_wrong",
                std::slice::from_ref(&c.record),
                &mut limiter,
                1_000
            ),
            VerifiedApiKey::Invalid
        );
        assert_eq!(
            verify_api_key_record(&c.plaintext, &[], &mut limiter, 1_000),
            VerifiedApiKey::Invalid
        );
    }

    #[test]
    fn disabled_and_expired_keys_are_invalid() {
        let c = created("k", 0, None);
        let mut limiter = SlidingWindowRateLimiter::new();
        let mut disabled = c.record.clone();
        disabled.enabled = Some(false);
        assert_eq!(
            verify_against_stored(&c.plaintext, &disabled, &mut limiter, 10),
            VerifiedApiKey::Invalid
        );
        let mut expired = c.record.clone();
        expired.expires_at_ms = Some(500);
        assert_eq!(
            verify_against_stored(&c.plaintext, &expired, &mut limiter, 500),
            VerifiedApiKey::Invalid
        );
        assert_eq!(
            verify_against_stored(&c.plaintext, &expired, &mut limiter, 499),
            VerifiedApiKey::Ok {
                user_id: "u1".into(),
                key_id: "k1".into()
            }
        );
        // Null enabled (older rows) still verifies.
        let mut legacy = c.record.clone();
        legacy.enabled = None;
        assert!(matches!(
            verify_against_stored(&c.plaintext, &legacy, &mut limiter, 600),
            VerifiedApiKey::Ok { .. }
        ));
    }

    #[test]
    fn sliding_window_allows_60_then_limits_until_oldest_ages_out() {
        let mut limiter = SlidingWindowRateLimiter::new();
        for i in 0..60i64 {
            assert_eq!(
                limiter.allow_default("k1", 10_000 + i),
                RateLimitDecision::Allowed,
                "request {i}"
            );
        }
        assert_eq!(
            limiter.allow_default("k1", 20_000),
            RateLimitDecision::Limited {
                retry_after_ms: 50_000
            }
        );
        // Limited attempts do not consume budget.
        assert_eq!(
            limiter.allow_default("k1", 69_999),
            RateLimitDecision::Limited { retry_after_ms: 1 }
        );
        // At +60 s from the first hit, exactly that hit has aged out.
        assert_eq!(
            limiter.allow_default("k1", 70_000),
            RateLimitDecision::Allowed
        );
        // Other keys are unaffected.
        assert_eq!(
            limiter.allow_default("k2", 20_000),
            RateLimitDecision::Allowed
        );
    }

    #[test]
    fn verify_counts_against_per_key_limit_with_retry_after() {
        let c = created("k", 0, None);
        let mut limiter = SlidingWindowRateLimiter::new();
        for _ in 0..60 {
            assert!(matches!(
                verify_against_stored(&c.plaintext, &c.record, &mut limiter, 5_000),
                VerifiedApiKey::Ok { .. }
            ));
        }
        assert_eq!(
            verify_against_stored(&c.plaintext, &c.record, &mut limiter, 35_000),
            VerifiedApiKey::RateLimited {
                retry_after_ms: 30_000
            }
        );
        // After the window passes the same key works again.
        assert!(matches!(
            verify_against_stored(&c.plaintext, &c.record, &mut limiter, 65_000),
            VerifiedApiKey::Ok { .. }
        ));
    }

    #[test]
    fn limiter_prune_drops_aged_keys() {
        let mut limiter = SlidingWindowRateLimiter::new();
        limiter.allow_default("k1", 0);
        limiter.allow_default("k2", 90_000);
        limiter.prune(90_000, 60_000);
        assert_eq!(limiter.tracked_keys(), 1);
    }

    #[test]
    fn sync_rate_limit_updates_only_enabled_differing_rows() {
        let a = created("a", 0, Some(60)).record;
        let mut b = created("b", 0, Some(180)).record;
        b.id = "k2".into();
        let mut off = created("c", 0, Some(60)).record;
        off.id = "k3".into();
        off.rate_limit_enabled = Some(false);
        let mut legacy = created("d", 0, None).record;
        legacy.id = "k4".into();
        legacy.rate_limit_enabled = None;
        legacy.rate_limit_max = None;
        let mut rows = vec![a.clone(), b.clone(), off.clone(), legacy.clone()];
        // a: differs(60->180) update; b: already 180 skip; off: disabled skip; legacy: null max update.
        assert_eq!(sync_api_key_rate_limit(&mut rows, 180), 2);
        assert_eq!(rows[0].rate_limit_max, Some(180));
        assert_eq!(rows[1].rate_limit_max, Some(180));
        assert_eq!(rows[2].rate_limit_max, Some(60));
        assert_eq!(rows[3].rate_limit_max, Some(180));
        assert_eq!(sync_api_key_rate_limit(&mut rows, 180), 0);
    }

    #[test]
    fn ts_format_row_verifies_and_legacy_hex_row_still_verifies() {
        // A TS-written row: the plugin stores base64url-no-pad SHA-256 of
        // the full plaintext. Build that form straight from the digest
        // (not via hash_api_key) so the encoding is checked independently.
        let c = created("ts-row", 1_000, None);
        let digest = sha2::Sha256::digest(c.plaintext.as_bytes());
        let ts_stored = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        assert_eq!(ts_stored.len(), 43);
        let mut ts_record = c.record.clone();
        ts_record.key = ts_stored;
        let mut limiter = SlidingWindowRateLimiter::new();
        assert_eq!(
            verify_api_key_record(&c.plaintext, &[ts_record], &mut limiter, 2_000),
            VerifiedApiKey::Ok {
                user_id: "u1".into(),
                key_id: "k1".into()
            }
        );
        // A pre-cutover Rust row (hex) keeps verifying after the cutover.
        let mut legacy = c.record.clone();
        legacy.key = hash_api_key_legacy_hex(&c.plaintext);
        assert_eq!(legacy.key.len(), 64);
        assert!(matches!(
            verify_api_key_record(&c.plaintext, &[legacy], &mut limiter, 3_000),
            VerifiedApiKey::Ok { .. }
        ));
        // A wrong plaintext matches neither encoding.
        assert_eq!(
            verify_api_key_record("rkz_wrong", &[c.record], &mut limiter, 4_000),
            VerifiedApiKey::Invalid
        );
    }

    #[test]
    fn hashes_equal_distinguishes_values() {
        assert!(hashes_equal("ab", "ab"));
        assert!(!hashes_equal("ab", "ac"));
        assert!(!hashes_equal("ab", "abc"));
    }
}
