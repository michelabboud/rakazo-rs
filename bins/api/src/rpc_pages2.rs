//! Wave 9 batch 2 — remaining missing `pages.*` (9), `pageReviews.*`
//! (10) and `pageApps.install` (1) procedures from the Wave-7 gap
//! inventory (rows still marked Missing in those sections).
//! TS sources: `apps/api/src/routes/pages.ts` over
//! `apps/api/src/content/{pages,page-collaboration,page-revisions,
//! page-source,page-apps,page-ask}.ts`, contracts
//! `packages/contracts/src/artifacts/{pages,page-live,page-collaboration,
//! page-apps,page-abilities,page-reader-state}.ts` and the live-binding
//! parser in `packages/page-kit/src/compile.ts` (`pageLiveBindings`).
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC `{"json": ...}`
//! envelope; errors reuse `rpc::RpcError` typed envelopes like the
//! sibling routers. Pages are a data model here: the page-kit compiler
//! stays cut, so a version's stored `code` is served as seeded and
//! abilities for a published draft are derived by a word scan for the
//! kit helpers (`askBot`/`notify`, or a `rakazo/page` star import)
//! instead of the TS token parse.
//!
//! Store: module-scoped in-memory [`Pages2Store`] seeded with fixture
//! pages/users/grants (TODO(wave-8+): swap for the Postgres twins).
//! Live-source reads have no connector offline: the binding is parsed
//! from the stored source's `page-sources` pragma exactly as TS, and
//! the reading is the seeded value for that (page, source) — none
//! seeded reads as `not_connected`. `pages.ask` has no chat runtime
//! offline, so an allowed ask streams `working` then the TS
//! task-failed outcome. AI-consent checks (`askRevision`, `ask`) are a
//! seam: the account module owns consent state and no cross-module
//! store is shared yet. The plain [`router`] answers as the fixture
//! actor; [`Pages2Store::dispatch_as`] takes an explicit actor so
//! owner/reviewer/stranger flows are testable offline.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    artifacts::{
        OkOutput, PAGE_ASK_MAX_LENGTH, PAGE_LIST_MAX_LIMIT, PAGE_LIVE_ARGS_MAX_BYTES,
        PAGE_LIVE_RESULT_MAX_BYTES, PAGE_LIVE_SOURCES_MAX, PageAbility, PageAppInstall,
        PageAppInstallInput, PageAskEvent, PageAskRevisionInput, PageAskRpcInput,
        PageCommentCreateInput, PageCommentCreateOutput, PageCommentResolveInput, PageDetail,
        PageGetInput, PageGrant, PageGrantEmailInput, PageGrantRevokeInput, PageIconColor,
        PageIdOnlyInput, PageImageInput, PageImageSource, PageImages, PageLiveBinding, PageOwner,
        PagePinInput, PagePublishOutput, PageRenameInput, PageReview, PageReviewGetInput,
        PageSaveStateInput, PageSetVisibilityInput, PageSetVisibilityOutput, PageSourceError,
        PageSourceRead, PageSourceReadInput, PageSourceTick, PageState, PageSummary,
        PageVisibility, PagesListInput, PagesListOutput,
    },
    ids::{Actor, Id, IsoDate},
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::{
    auth_guard::ActorContext,
    rpc::{ClientErrorKind, RpcError, client_error_status},
};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
const FIXTURE_USER: &str = "user_fixture";
const FIXTURE_SPACE: &str = "space_fixture";
const WEB_ORIGIN: &str = "http://localhost:3000";
const DEFAULT_LIST_LIMIT: i64 = 30;
const MAX_GRANTS: usize = 50;
const MAX_APPS_PER_USER: usize = 50;
const MAX_SIDEBAR_PINS: usize = 200;
const MAX_REVIEWER_COMMENTS_PER_HOUR: usize = 30;
const READS_PER_MINUTE: usize = 60;
const PAGE_STATE_MAX_BYTES: usize = 64 * 1024;
const PAGE_STATE_MAX_KEYS: usize = 100;
const PAGE_STATE_MAX_DEPTH: u32 = 6;
const REFRESH_MIN_SECONDS: i64 = 15;
const REFRESH_MAX_SECONDS: i64 = 86_400;
const PENDING_CUTOFF_MS: i64 = 30 * 60_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

fn iso(value: &str) -> IsoDate {
    IsoDate::new(value.to_owned()).expect("stored timestamp is a valid IsoDate")
}

fn sid(value: &str) -> Id {
    Id::new(value.to_owned()).expect("seed id is non-empty without NUL")
}

/// The actor the unguarded mount falls back to (see module doc).
pub fn fixture_actor() -> Actor {
    Actor {
        user_id: sid(FIXTURE_USER),
        space_id: sid(FIXTURE_SPACE),
        email: "fixture@example.com".into(),
        is_deployment_owner: false,
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| SEED_TIME.to_string())
}

/// Strictly increasing timestamp over `prev` (TS `updatedAt: new Date()`).
fn next_iso(prev: &str) -> String {
    let prev_ms = chrono::DateTime::parse_from_rfc3339(prev)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0);
    iso_ms(now_ms().max(prev_ms + 1))
}

fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn to_value<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("contracts value serializes")
}

fn err(code: &'static str, status: ClientErrorKind, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
        status: client_error_status(status),
    }
}

/// TS `IsolationError`: another owner's (or ungranted) record reads as gone.
fn isolation_not_found() -> RpcError {
    err("NOT_FOUND", ClientErrorKind::NotFound, "Resource not found")
}

fn conflict(message: impl Into<String>) -> RpcError {
    err("CONFLICT", ClientErrorKind::Conflict, message)
}

fn stale_revision() -> RpcError {
    conflict("The page has a newer revision")
}

fn too_many(message: impl Into<String>) -> RpcError {
    err(
        "TOO_MANY_REQUESTS",
        ClientErrorKind::TooManyRequests,
        message,
    )
}

/// SHA-256 hex (TS `createHash("sha256")` for comment ids, share/app
/// token hashes). Small self-contained port (as in `rpc_memory2`).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(value);
        }
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub(crate) fn b64url_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64URL[(n >> 18) as usize & 63] as char);
        out.push(B64URL[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(B64URL[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(B64URL[n as usize & 63] as char);
        }
    }
    out
}

pub(crate) fn b64url_decode(value: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(value.len());
    for ch in value.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out = Vec::new();
    for chunk in vals.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let n = ((chunk[0] as u32) << 18)
            | ((chunk[1] as u32) << 12)
            | ((*chunk.get(2).unwrap_or(&0) as u32) << 6)
            | (*chunk.get(3).unwrap_or(&0) as u32);
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn b64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// TS `PageTitleSchema`: control chars and whitespace runs fold to one
/// space, then trim; result must be 1..=200 chars.
pub(crate) fn normalize_title(raw: &str) -> Result<String, RpcError> {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    if out.chars().count() == 0 || out.chars().count() > 200 {
        return Err(RpcError::bad_request("Invalid page title"));
    }
    Ok(out)
}

/// TS `pageShareUrl` slug (ASCII fold; NFKD decomposition is a seam).
fn page_share_url(title: &str, token: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true; // trims leading dashes as it builds
    for ch in title.chars().take(60) {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        format!("{WEB_ORIGIN}/p/{token}")
    } else {
        format!("{WEB_ORIGIN}/p/{slug}-{token}")
    }
}

fn review_url(page_id: &str) -> String {
    format!("{WEB_ORIGIN}/review/{page_id}")
}

/// Validated enum names for the stored icon color (TS safeParse).
fn known_icon_color(value: Option<&str>) -> Option<PageIconColor> {
    match value {
        Some("blue") => Some(PageIconColor::Blue),
        Some("indigo") => Some(PageIconColor::Indigo),
        Some("purple") => Some(PageIconColor::Purple),
        Some("pink") => Some(PageIconColor::Pink),
        Some("red") => Some(PageIconColor::Red),
        Some("orange") => Some(PageIconColor::Orange),
        Some("yellow") => Some(PageIconColor::Yellow),
        Some("green") => Some(PageIconColor::Green),
        Some("teal") => Some(PageIconColor::Teal),
        Some("gray") => Some(PageIconColor::Gray),
        _ => None,
    }
}

/// TS `knownPageAbilities`: the known list, in `ask`/`notify` order.
fn known_abilities(values: &[PageAbility]) -> Vec<PageAbility> {
    let mut out = Vec::new();
    for ability in [PageAbility::Ask, PageAbility::Notify] {
        if values.contains(&ability) && !out.contains(&ability) {
            out.push(ability);
        }
    }
    out
}

/// TS `pageLiveRefreshSeconds` on an integer binding, clamped.
fn page_live_refresh_seconds(seconds: Option<i64>) -> Option<i64> {
    seconds.map(|s| s.clamp(REFRESH_MIN_SECONDS, REFRESH_MAX_SECONDS))
}

/// Offline stand-in for page-kit `pageAbilities(source)`: word scan for
/// the helper names, plus a `rakazo/page` star import granting all.
fn derive_abilities(source: &str) -> Vec<PageAbility> {
    let star_import = source.contains("import *")
        && source
            .split("from")
            .nth(1)
            .is_some_and(|rest| rest.contains("\"rakazo/page\"") || rest.contains("'rakazo/page'"));
    if star_import {
        return vec![PageAbility::Ask, PageAbility::Notify];
    }
    let has_word = |word: &str| {
        source
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
            .any(|token| token == word)
    };
    let mut out = Vec::new();
    if has_word("askBot") {
        out.push(PageAbility::Ask);
    }
    if has_word("notify") {
        out.push(PageAbility::Notify);
    }
    out
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| {
            matches!(i, 8 | 13 | 18 | 23)
                .then_some(*b == b'-')
                .unwrap_or_else(|| b.is_ascii_hexdigit())
        })
}

fn is_plausible_email(value: &str) -> bool {
    // TS `z.email().max(254)`; offline approximation of the shape check.
    if value.chars().count() > 254 || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let mut parts = value.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

/// The JSON object of a page source's leading `page-sources` pragma
/// (page-kit `declaredObject`). Invalid JSON is an error; a missing or
/// non-object pragma declares nothing.
fn declared_object(source: &str) -> Result<Option<Map<String, Value>>, ()> {
    let text = source.strip_prefix('\u{feff}').unwrap_or(source);
    let trimmed = text.trim_start();
    let rest = trimmed.strip_prefix("/*").ok_or(())?;
    if rest.starts_with('*') {
        return Ok(None);
    }
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix("page-sources").ok_or(())?;
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .ok_or(())?;
    let end = rest.find("*/").ok_or(())?;
    let declared: Value = serde_json::from_str(&rest[..end]).map_err(|_| ())?;
    match declared {
        Value::Object(map) => Ok(Some(map)),
        _ => Ok(None),
    }
}

/// Page-kit `pageLiveBindings`: shapes, arg-size and the 8-source cap
/// are checked here; any failure reads as "no valid declaration".
fn page_live_bindings(source: &str) -> Result<BTreeMap<String, PageLiveBinding>, ()> {
    let mut bindings = BTreeMap::new();
    let Some(declared) = declared_object(source)? else {
        return Ok(bindings);
    };
    for (id, entry) in declared {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let Some(live) = entry.get("live") else {
            continue;
        };
        if id.chars().count() > 64 {
            return Err(());
        }
        let live_obj = live.as_object().ok_or(())?;
        let tool = live_obj
            .get("tool")
            .and_then(Value::as_str)
            .map(str::trim)
            .ok_or(())?;
        if tool.is_empty() || tool.chars().count() > 200 {
            return Err(());
        }
        let mut args = None;
        if let Some(args_value) = live_obj.get("args") {
            let args_obj = args_value.as_object().ok_or(())?;
            let encoded = serde_json::to_string(args_value).map_err(|_| ())?;
            if encoded.len() > PAGE_LIVE_ARGS_MAX_BYTES {
                return Err(());
            }
            args = Some(args_obj.clone());
        }
        let mut refresh_seconds = None;
        if let Some(refresh) = live_obj.get("refreshSeconds") {
            let seconds = refresh.as_i64().ok_or(())?;
            if seconds <= 0 {
                return Err(());
            }
            refresh_seconds = Some(seconds);
        }
        bindings.insert(
            id,
            PageLiveBinding {
                tool: tool.to_owned(),
                args,
                refresh_seconds,
            },
        );
    }
    if bindings.len() > PAGE_LIVE_SOURCES_MAX {
        return Err(());
    }
    Ok(bindings)
}

/// TS `REFUSALS` in page-source.ts: fixed message + stable code per error.
fn source_refuse(error: PageSourceError) -> RpcError {
    match error {
        PageSourceError::NotConnected => err(
            "PAGE_SOURCE_NOT_CONNECTED",
            ClientErrorKind::Forbidden,
            "Connect the app this page reads from to see live data.",
        ),
        PageSourceError::Forbidden => err(
            "PAGE_SOURCE_FORBIDDEN",
            ClientErrorKind::Forbidden,
            "You can't read this source.",
        ),
        PageSourceError::TooLarge => err(
            "PAGE_SOURCE_TOO_LARGE",
            ClientErrorKind::UnprocessableContent,
            "The data is too large to show live.",
        ),
        PageSourceError::RateLimited => err(
            "PAGE_SOURCE_RATE_LIMITED",
            ClientErrorKind::TooManyRequests,
            "Refreshing too often. Try again soon.",
        ),
        PageSourceError::Failed => err(
            "PAGE_SOURCE_FAILED",
            ClientErrorKind::ServiceUnavailable,
            "The live data could not be read.",
        ),
    }
}

/// Deterministic offline token material (TS `randomBytes(32)`): seeded
/// from the clock and a module counter; only hashes are kept for apps.
fn mint_token(inner: &mut Inner, prefix: &str) -> String {
    inner.next_token = inner.next_token.wrapping_add(1);
    let seed = format!("{}:{}:{}", inner.next_token, now_ms(), prefix);
    let mut material = Vec::new();
    let mut block = 0u32;
    while material.len() < 32 {
        material
            .extend_from_slice(&sha256_hex(format!("{seed}:{block}").as_bytes()).as_bytes()[..32]);
        block += 1;
    }
    format!("{}{}", prefix, b64url_encode(&material[..32]))
}

fn page_state_value_ok(value: &Value, depth: u32) -> bool {
    match value {
        Value::Null | Value::String(_) | Value::Bool(_) => true,
        Value::Number(number) => number.as_f64().is_some_and(f64::is_finite),
        Value::Array(items) => {
            depth <= PAGE_STATE_MAX_DEPTH && items.iter().all(|v| page_state_value_ok(v, depth + 1))
        }
        Value::Object(map) => {
            depth <= PAGE_STATE_MAX_DEPTH && map.values().all(|v| page_state_value_ok(v, depth + 1))
        }
    }
}

/// TS `PageStateSchema` validation for a save.
fn validate_page_state(values: &PageState) -> Result<(), RpcError> {
    let bad = |message: &str| RpcError::bad_request(message.to_owned());
    if values.len() > PAGE_STATE_MAX_KEYS {
        return Err(bad("A page saves at most 100 values for each reader"));
    }
    for key in values.keys() {
        let valid = !key.is_empty()
            && key.chars().count() <= 64
            && key != "__proto__"
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'));
        if !valid {
            return Err(bad("Invalid page state key"));
        }
    }
    if !values.values().all(|v| page_state_value_ok(v, 1)) {
        return Err(bad("Saved page values must be plain JSON"));
    }
    let bytes = serde_json::to_string(values)
        .map(|s| s.len())
        .unwrap_or(usize::MAX);
    if bytes > PAGE_STATE_MAX_BYTES {
        return Err(bad("A page saves at most 64 KB for each reader"));
    }
    Ok(())
}

/// TS db `fitPageState`: merge, then drop the oldest saved entries
/// (never the just-written ones) while over the key/byte caps.
fn fit_page_state(saved: Vec<(String, Value)>, values: &PageState) -> Vec<(String, Value)> {
    let changed = values.len();
    let mut kept: Vec<(String, Value)> = saved
        .into_iter()
        .filter(|(key, _)| !values.contains_key(key))
        .collect();
    kept.extend(values.iter().map(|(k, v)| (k.clone(), v.clone())));
    let byte_len = |entries: &Vec<(String, Value)>| {
        let map: Map<String, Value> = entries.iter().cloned().collect();
        serde_json::to_string(&Value::Object(map))
            .map(|s| s.len())
            .unwrap_or(usize::MAX)
    };
    while kept.len() > changed
        && (kept.len() > PAGE_STATE_MAX_KEYS || byte_len(&kept) > PAGE_STATE_MAX_BYTES)
    {
        kept.remove(0);
    }
    kept
}

/// Images named by `image:<name>` references in a draft source
/// (db `pageImagesNamedIn`), keeping the base version's map shape.
fn images_named_in(images: &PageImages, source: &str) -> PageImages {
    let mut named: HashSet<&str> = HashSet::new();
    let bytes = source.as_bytes();
    let mut i = 0;
    while i + 6 <= bytes.len() {
        if &bytes[i..i + 6] == b"image:" {
            let start = i + 6;
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'.' | b'-'))
            {
                end += 1;
            }
            if end > start {
                named.insert(&source[start..end]);
            }
            i = end.max(i + 6);
        } else {
            i += 1;
        }
    }
    images
        .iter()
        .filter(|(name, _)| named.contains(name.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[derive(Clone, Debug)]
struct UserRecord {
    id: String,
    name: String,
    image: Option<String>,
    email: String,
    verified: bool,
    active: bool,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // member_user_id: Postgres parity (private-chat ask guard)
struct PageRecord {
    id: String,
    space_id: String,
    user_id: String,
    title: String,
    bot_id: Option<String>,
    group_id: Option<String>,
    member_user_id: Option<String>,
    visibility: PageVisibility,
    current_version: i64,
    pinned_at: Option<String>,
    icon: Option<String>,
    icon_color: Option<String>,
    created_at: String,
    updated_at: String,
    share_token: Option<String>,
}

#[derive(Clone, Debug)]
struct VersionRecord {
    title: String,
    code: String,
    source: String,
    images: PageImages,
    abilities: Vec<PageAbility>,
}

#[derive(Clone, Debug)]
struct GrantRecord {
    id: String,
    page_id: String,
    recipient_email: String,
    user_id: Option<String>,
    bound: bool,
    first_version: i64,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // created_at: comments-list parity
struct CommentRecord {
    id: String,
    page_id: String,
    author_id: String,
    version: i64,
    section: String,
    section_occurrence: Option<i64>,
    body: String,
    created_at: String,
    created_ms: i64,
    resolved_at: Option<String>,
}

#[derive(Clone, Debug)]
struct RequestRecord {
    id: String,
    comment_id: String,
    requester_id: String,
    grant_id: Option<String>,
    retry_of: Option<String>,
    status: &'static str,
    result_version: Option<i64>,
    draft_code: Option<String>,
    draft_source: Option<String>,
    created_ms: i64,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // token-hash seam fields for the page-app routes
struct AppRecord {
    id: String,
    page_id: String,
    user_id: String,
    space_id: String,
    token_hash: String,
    abilities: Vec<PageAbility>,
}

#[derive(Clone, Debug)]
struct ImageRecord {
    page_id: String,
    mime_type: String,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct Inner {
    users: HashMap<String, UserRecord>,
    memberships: HashSet<(String, String)>,
    bots: HashMap<(String, String), bool>,
    pages: HashMap<String, PageRecord>,
    versions: BTreeMap<(String, i64), VersionRecord>,
    grants: Vec<GrantRecord>,
    comments: Vec<CommentRecord>,
    requests: Vec<RequestRecord>,
    reader_states: HashMap<(String, String), Vec<(String, Value)>>,
    sidebar_pins: HashSet<(String, String)>,
    apps: Vec<AppRecord>,
    images: HashMap<String, ImageRecord>,
    live_values: HashMap<(String, String), Value>,
    source_read_log: HashMap<(String, String, String), Vec<i64>>,
    next_grant: u64,
    next_request: u64,
    next_app: u64,
    next_token: u64,
}

/// One seeded page version (tests, scripted boot).
#[derive(Clone, Debug)]
pub struct SeedVersion {
    pub version: i64,
    pub title: String,
    pub code: String,
    pub source: String,
    pub images: PageImages,
    pub abilities: Vec<PageAbility>,
}

/// One seeded page with its versions (tests, scripted boot).
#[derive(Clone, Debug)]
pub struct SeedPage {
    pub id: String,
    pub title: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: Option<String>,
    pub group_id: Option<String>,
    pub member_user_id: Option<String>,
    pub visibility: PageVisibility,
    pub pinned_at: Option<String>,
    pub icon: Option<String>,
    pub icon_color: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub share_token: Option<String>,
    pub versions: Vec<SeedVersion>,
}

/// In-memory pages store. `TODO(wave-8+)`: swap the maps for the
/// Postgres tables behind the same seams.
#[derive(Debug)]
pub struct Pages2Store {
    inner: Mutex<Inner>,
}

impl Pages2Store {
    pub fn new_seeded() -> Self {
        let mut inner = Inner {
            users: HashMap::new(),
            memberships: HashSet::new(),
            bots: HashMap::new(),
            pages: HashMap::new(),
            versions: BTreeMap::new(),
            grants: Vec::new(),
            comments: Vec::new(),
            requests: Vec::new(),
            reader_states: HashMap::new(),
            sidebar_pins: HashSet::new(),
            apps: Vec::new(),
            images: HashMap::new(),
            live_values: HashMap::new(),
            source_read_log: HashMap::new(),
            next_grant: 0,
            next_request: 0,
            next_app: 0,
            next_token: 0,
        };
        for user in [
            UserRecord {
                id: FIXTURE_USER.into(),
                name: "Fixture User".into(),
                image: None,
                email: "fixture@example.com".into(),
                verified: true,
                active: true,
            },
            UserRecord {
                id: "user_reviewer".into(),
                name: "Reviewer".into(),
                image: None,
                email: "reviewer@example.com".into(),
                verified: true,
                active: true,
            },
            UserRecord {
                id: "user_other".into(),
                name: "Other".into(),
                image: None,
                email: "other@example.com".into(),
                verified: true,
                active: true,
            },
        ] {
            inner
                .memberships
                .insert((FIXTURE_SPACE.into(), user.id.clone()));
            inner.users.insert(user.id.clone(), user);
        }
        inner
            .bots
            .insert((FIXTURE_SPACE.into(), "bot_fixture_chief".into()), false);
        let live_source = "/* page-sources\n{\"weather\":{\"live\":{\"tool\":\"weather.current\",\"args\":{\"city\":\"Oslo\"},\"refreshSeconds\":60},\"snapshot\":null}}\n*/\nexport default function Page() { return null; }";
        let ask_source = "export default function Page() { askBot('hi'); return null; }";
        let plain_source = "export default function Page() { return null; }";
        for page in [
            SeedPage {
                id: "page_fixture_1".into(),
                title: "Weekly Report".into(),
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: Some("bot_fixture_chief".into()),
                group_id: None,
                member_user_id: None,
                visibility: PageVisibility::Link,
                pinned_at: Some("2026-12-10T09:00:00.000Z".into()),
                icon: Some("chart".into()),
                icon_color: Some("blue".into()),
                created_at: "2026-12-10T08:00:00.000Z".into(),
                updated_at: "2026-12-11T09:00:00.000Z".into(),
                share_token: Some("seed-share-token-0123456789abcdef01".into()),
                versions: vec![
                    SeedVersion {
                        version: 1,
                        title: "Weekly Report".into(),
                        code: plain_source.into(),
                        source: plain_source.into(),
                        images: BTreeMap::new(),
                        abilities: vec![PageAbility::Ask],
                    },
                    SeedVersion {
                        version: 2,
                        title: "Weekly Report".into(),
                        code: ask_source.into(),
                        source: live_source.into(),
                        images: BTreeMap::new(),
                        abilities: vec![PageAbility::Ask],
                    },
                ],
            },
            SeedPage {
                id: "page_fixture_2".into(),
                title: "Roadmap".into(),
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: None,
                group_id: None,
                member_user_id: None,
                visibility: PageVisibility::Private,
                pinned_at: None,
                icon: None,
                icon_color: None,
                created_at: "2026-12-09T08:00:00.000Z".into(),
                updated_at: "2026-12-11T08:00:00.000Z".into(),
                share_token: None,
                versions: vec![SeedVersion {
                    version: 1,
                    title: "Roadmap".into(),
                    code: plain_source.into(),
                    source: plain_source.into(),
                    images: BTreeMap::new(),
                    abilities: vec![],
                }],
            },
            SeedPage {
                id: "page_fixture_3".into(),
                title: "Shared Plan".into(),
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: Some("bot_fixture_chief".into()),
                group_id: None,
                member_user_id: None,
                visibility: PageVisibility::People,
                pinned_at: None,
                icon: None,
                icon_color: None,
                created_at: "2026-12-08T08:00:00.000Z".into(),
                updated_at: "2026-12-11T07:00:00.000Z".into(),
                share_token: None,
                versions: vec![SeedVersion {
                    version: 1,
                    title: "Shared Plan".into(),
                    code: plain_source.into(),
                    source: plain_source.into(),
                    images: BTreeMap::from([("hero".to_owned(), sid("image_fixture_1"))]),
                    abilities: vec![],
                }],
            },
        ] {
            seed_page_into(&mut inner, page);
        }
        inner
            .sidebar_pins
            .insert((FIXTURE_USER.into(), "page_fixture_1".into()));
        inner.grants.push(GrantRecord {
            id: "grant_fixture_1".into(),
            page_id: "page_fixture_3".into(),
            recipient_email: "reviewer@example.com".into(),
            user_id: Some("user_reviewer".into()),
            bound: true,
            first_version: 1,
        });
        inner.next_grant = 1;
        inner.images.insert(
            "image_fixture_1".into(),
            ImageRecord {
                page_id: "page_fixture_3".into(),
                mime_type: "image/png".into(),
                bytes: b"fixture-png-bytes".to_vec(),
            },
        );
        inner.live_values.insert(
            ("page_fixture_1".into(), "weather".into()),
            json!({"city": "Oslo", "temperatureC": 4}),
        );
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Seed/upsert a user (verified, active) and fixture-space member.
    pub fn seed_user(&self, id: &str, name: &str, email: &str, image: Option<&str>) {
        let mut inner = self.lock();
        inner.users.insert(
            id.to_owned(),
            UserRecord {
                id: id.to_owned(),
                name: name.to_owned(),
                image: image.map(str::to_owned),
                email: email.to_owned(),
                verified: true,
                active: true,
            },
        );
        inner
            .memberships
            .insert((FIXTURE_SPACE.into(), id.to_owned()));
    }

    /// Seed a bot in a space (archived flag drives revision eligibility).
    pub fn seed_bot(&self, space_id: &str, bot_id: &str, archived: bool) {
        self.lock()
            .bots
            .insert((space_id.to_owned(), bot_id.to_owned()), archived);
    }

    /// Seed a page with versions; the newest version is current.
    pub fn seed_page(&self, page: SeedPage) {
        seed_page_into(&mut self.lock(), page);
    }

    pub fn seed_image(&self, page_id: &str, image_id: &str, mime_type: &str, bytes: Vec<u8>) {
        self.lock().images.insert(
            image_id.to_owned(),
            ImageRecord {
                page_id: page_id.to_owned(),
                mime_type: mime_type.to_owned(),
                bytes,
            },
        );
    }

    /// Seed the offline reading a live source returns.
    pub fn seed_live_value(&self, page_id: &str, source_id: &str, value: Value) {
        self.lock()
            .live_values
            .insert((page_id.to_owned(), source_id.to_owned()), value);
    }

    /// Mark a revision request ready with a draft (the bot worker seam).
    pub fn seed_revision_draft(
        &self,
        request_id: &str,
        draft_code: &str,
        draft_source: &str,
    ) -> bool {
        let mut inner = self.lock();
        match inner.requests.iter_mut().find(|r| r.id == request_id) {
            Some(request) => {
                request.status = "ready";
                request.draft_code = Some(draft_code.to_owned());
                request.draft_source = Some(draft_source.to_owned());
                true
            }
            None => false,
        }
    }
}

fn seed_page_into(inner: &mut Inner, page: SeedPage) {
    let current = page.versions.iter().map(|v| v.version).max().unwrap_or(1);
    for version in &page.versions {
        inner.versions.insert(
            (page.id.clone(), version.version),
            VersionRecord {
                title: version.title.clone(),
                code: version.code.clone(),
                source: version.source.clone(),
                images: version.images.clone(),
                abilities: version.abilities.clone(),
            },
        );
    }
    inner.pages.insert(
        page.id.clone(),
        PageRecord {
            id: page.id,
            title: page.title,
            space_id: page.space_id,
            user_id: page.user_id,
            bot_id: page.bot_id,
            group_id: page.group_id,
            member_user_id: page.member_user_id,
            visibility: page.visibility,
            current_version: current,
            pinned_at: page.pinned_at,
            icon: page.icon,
            icon_color: page.icon_color,
            created_at: page.created_at,
            updated_at: page.updated_at,
            share_token: page.share_token,
        },
    );
}

fn actor_user(actor: &Actor) -> &str {
    actor.user_id.as_str()
}

fn actor_space(actor: &Actor) -> &str {
    actor.space_id.as_str()
}

fn summary_of(page: &PageRecord) -> PageSummary {
    PageSummary {
        id: sid(&page.id),
        title: page.title.clone(),
        bot_id: page.bot_id.as_deref().map(sid),
        group_id: page.group_id.as_deref().map(sid),
        visibility: page.visibility,
        current_version: page.current_version,
        pinned: page.pinned_at.is_some(),
        icon: page.icon.clone(),
        icon_color: known_icon_color(page.icon_color.as_deref()),
        created_at: iso(&page.created_at),
        updated_at: iso(&page.updated_at),
    }
}

/// TS `requirePage`: the actor's own page in their Space, else isolation.
fn require_owned(inner: &Inner, actor: &Actor, page_id: &str) -> Result<PageRecord, RpcError> {
    inner
        .pages
        .get(page_id)
        .filter(|p| p.space_id == actor_space(actor) && p.user_id == actor_user(actor))
        .cloned()
        .ok_or_else(isolation_not_found)
}

struct ReviewAccess {
    page: PageRecord,
    owner: bool,
    grant_id: Option<String>,
    first_version: i64,
}

/// TS db `pageOwnerWhere`: owner, active account, Space membership.
fn is_page_owner(inner: &Inner, actor: &Actor, page: &PageRecord) -> bool {
    page.user_id == actor_user(actor)
        && page.space_id == actor_space(actor)
        && inner.users.get(&page.user_id).is_some_and(|u| u.active)
        && inner
            .memberships
            .contains(&(page.space_id.clone(), page.user_id.clone()))
}

/// TS `reviewAccess`: owner, or a bound grant on a people-visible page.
fn review_access(
    inner: &Inner,
    actor: &Actor,
    page_id: &str,
    owner_only: bool,
) -> Result<ReviewAccess, RpcError> {
    let page = inner
        .pages
        .get(page_id)
        .cloned()
        .ok_or_else(isolation_not_found)?;
    if is_page_owner(inner, actor, &page) {
        return Ok(ReviewAccess {
            page,
            owner: true,
            grant_id: None,
            first_version: 1,
        });
    }
    if owner_only {
        return Err(isolation_not_found());
    }
    let grant = inner
        .grants
        .iter()
        .filter(|g| g.page_id == page_id && g.user_id.as_deref() == Some(actor_user(actor)))
        .find(|g| {
            g.user_id
                .as_deref()
                .and_then(|id| inner.users.get(id))
                .is_some_and(|u| u.verified && u.active)
        })
        .cloned();
    match (page.visibility, grant) {
        (PageVisibility::People, Some(grant)) => Ok(ReviewAccess {
            first_version: grant.first_version,
            grant_id: Some(grant.id),
            page,
            owner: false,
        }),
        _ => Err(isolation_not_found()),
    }
}

/// TS db `canPageRequestRevision`.
fn can_request_revision(inner: &Inner, page: &PageRecord) -> bool {
    let owner_active = inner.users.get(&page.user_id).is_some_and(|u| u.active);
    let member = inner
        .memberships
        .contains(&(page.space_id.clone(), page.user_id.clone()));
    let bot_ok = page.bot_id.as_ref().is_some_and(|bot| {
        inner
            .bots
            .get(&(page.space_id.clone(), bot.clone()))
            .is_some_and(|archived| !archived)
    });
    owner_active && member && bot_ok
}

/// TS adapters `pageRevisionAuthorized` over the stored rows.
fn revision_authorized(inner: &Inner, request: &RequestRecord) -> bool {
    let Some(comment) = inner.comments.iter().find(|c| c.id == request.comment_id) else {
        return false;
    };
    let Some(page) = inner.pages.get(&comment.page_id) else {
        return false;
    };
    if comment.resolved_at.is_some() || page.current_version != comment.version {
        return false;
    }
    if !can_request_revision(inner, page) {
        return false;
    }
    match &request.grant_id {
        None => request.requester_id == page.user_id,
        Some(grant_id) => {
            page.visibility == PageVisibility::People
                && inner.grants.iter().any(|g| {
                    &g.id == grant_id
                        && g.page_id == page.id
                        && g.user_id.as_deref() == Some(request.requester_id.as_str())
                        && g.first_version <= comment.version
                        && inner
                            .users
                            .get(&request.requester_id)
                            .is_some_and(|u| u.verified && u.active)
                })
        }
    }
}

fn reader_state(inner: &Inner, page_id: &str, user_id: &str) -> PageState {
    inner
        .reader_states
        .get(&(page_id.to_owned(), user_id.to_owned()))
        .map(|entries| entries.iter().cloned().collect())
        .unwrap_or_default()
}

fn share_url_for(page: &PageRecord) -> Option<String> {
    match page.visibility {
        PageVisibility::People => Some(review_url(&page.id)),
        PageVisibility::Link => page
            .share_token
            .as_deref()
            .map(|token| page_share_url(&page.title, token)),
        PageVisibility::Private => None,
    }
}

fn detail_of(
    inner: &Inner,
    actor: &Actor,
    page: &PageRecord,
    version_no: i64,
    stored: &VersionRecord,
    with_link: bool,
) -> PageDetail {
    let latest = version_no == page.current_version;
    let owner = inner.users.get(&page.user_id);
    PageDetail {
        summary: summary_of(page),
        version: version_no,
        code: stored.code.clone(),
        images: stored.images.clone(),
        abilities: known_abilities(&stored.abilities),
        owner: PageOwner {
            name: owner.map(|u| u.name.clone()).unwrap_or_default(),
            image: owner.and_then(|u| u.image.clone()),
        },
        share_url: if with_link { share_url_for(page) } else { None },
        print_url: with_link.then(|| {
            format!(
                "{WEB_ORIGIN}/page/{}/print?space={}",
                page.id, page.space_id
            )
        }),
        app_url: with_link
            .then(|| format!("{WEB_ORIGIN}/page/{}?space={}", page.id, page.space_id)),
        reader_state: latest.then(|| reader_state(inner, &page.id, actor_user(actor))),
    }
}

struct ListCursor {
    pinned_at: Option<String>,
    updated_at: String,
    id: String,
}

fn encode_cursor(page: &PageRecord) -> String {
    let raw = json!({
        "pinnedAt": page.pinned_at,
        "updatedAt": page.updated_at,
        "id": page.id,
    })
    .to_string();
    b64url_encode(raw.as_bytes())
}

fn decode_cursor(value: &str) -> Result<ListCursor, RpcError> {
    let bad = || RpcError::bad_request("Invalid page list cursor");
    let bytes = b64url_decode(value).ok_or_else(bad)?;
    let text = String::from_utf8(bytes).map_err(|_| bad())?;
    let parsed: Value = serde_json::from_str(&text).map_err(|_| bad())?;
    let id = parsed.get("id").and_then(Value::as_str).ok_or_else(bad)?;
    let updated_at = parsed
        .get("updatedAt")
        .and_then(Value::as_str)
        .ok_or_else(bad)?;
    let pinned_at = match parsed.get("pinnedAt") {
        Some(Value::Null) | None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(bad()),
    };
    let date_ok = |s: &str| chrono::DateTime::parse_from_rfc3339(s).is_ok();
    if id.contains('\0')
        || !date_ok(updated_at)
        || pinned_at.as_deref().is_some_and(|p| !date_ok(p))
    {
        return Err(bad());
    }
    Ok(ListCursor {
        pinned_at,
        updated_at: updated_at.to_owned(),
        id: id.to_owned(),
    })
}

/// TS `afterCursor`: rows strictly after the cursor in list order.
fn after_cursor(page: &PageRecord, cursor: &ListCursor) -> bool {
    let same_update = page.updated_at < cursor.updated_at
        || (page.updated_at == cursor.updated_at && page.id < cursor.id);
    match &cursor.pinned_at {
        None => page.pinned_at.is_none() && same_update,
        Some(pinned) => match &page.pinned_at {
            None => true,
            Some(p) => p < pinned || (p == pinned && same_update),
        },
    }
}

fn cancel_pending_requests(inner: &mut Inner, grant_ids: &[String]) {
    for request in inner.requests.iter_mut() {
        let hit = request
            .grant_id
            .as_ref()
            .is_some_and(|id| grant_ids.contains(id));
        if hit && matches!(request.status, "pending" | "ready") {
            request.status = "cancelled";
            request.draft_code = None;
            request.draft_source = None;
        }
    }
}

impl Pages2Store {
    /// Dispatch as the fixture actor (the unguarded router mount).
    pub fn dispatch(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        self.dispatch_as(&fixture_actor(), domain, procedure, input)
    }

    /// Dispatch one procedure as `actor` (tests pin owner/reviewer flows).
    /// `ask`/`followSource` answer with a JSON array of stream events;
    /// the HTTP layer frames them as SSE `data: {"json": ...}` lines.
    pub fn dispatch_as(
        &self,
        actor: &Actor,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("pages", "list") => self.pages_list(actor, input),
            ("pages", "get") => self.pages_get(actor, input),
            ("pages", "rename") => self.pages_rename(actor, input),
            ("pages", "setVisibility") => self.pages_set_visibility(actor, input),
            ("pages", "pin") => self.pages_pin(actor, input),
            ("pages", "remove") => self.pages_remove(actor, input),
            ("pages", "readSource") => self.pages_read_source(actor, input),
            ("pages", "followSource") => self.pages_follow_source(actor, input),
            ("pages", "ask") => self.pages_ask(actor, input),
            ("pageReviews", "get") => self.reviews_get(actor, input),
            ("pageReviews", "grants") => self.reviews_grants(actor, input),
            ("pageReviews", "grant") => self.reviews_grant(actor, input),
            ("pageReviews", "revoke") => self.reviews_revoke(actor, input),
            ("pageReviews", "comment") => self.reviews_comment(actor, input),
            ("pageReviews", "resolve") => self.reviews_resolve(actor, input),
            ("pageReviews", "askRevision") => self.reviews_ask_revision(actor, input),
            ("pageReviews", "publish") => self.reviews_publish(actor, input),
            ("pageReviews", "saveState") => self.reviews_save_state(actor, input),
            ("pageReviews", "image") => self.reviews_image(actor, input),
            ("pageApps", "install") => self.apps_install(actor, input),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    fn pages_list(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PagesListInput = parse(input, "pages.list")?;
        let limit = parsed.limit.unwrap_or(DEFAULT_LIST_LIMIT);
        if !(1..=PAGE_LIST_MAX_LIMIT as i64).contains(&limit) {
            return Err(RpcError::bad_request("Invalid page list limit"));
        }
        let cursor = match &parsed.cursor {
            Some(raw) => Some(decode_cursor(raw)?),
            None => None,
        };
        let query = parsed
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty());
        if let Some(q) = query {
            if q.chars().count() > 200 {
                return Err(RpcError::bad_request("Invalid page list query"));
            }
            if q.contains('\0') {
                return Ok(to_value(PagesListOutput {
                    items: vec![],
                    next_cursor: None,
                }));
            }
        }
        let inner = self.lock();
        let mut rows: Vec<PageRecord> = inner
            .pages
            .values()
            .filter(|p| p.space_id == actor_space(actor) && p.user_id == actor_user(actor))
            .filter(|p| {
                parsed
                    .group_id
                    .as_ref()
                    .is_none_or(|g| p.group_id.as_deref() == Some(g.as_str()))
            })
            .filter(|p| {
                parsed.bot_id.as_ref().is_none_or(|b| {
                    p.bot_id.as_deref() == Some(b.as_str())
                        && (parsed.group_id.is_some() || p.group_id.is_none())
                })
            })
            .filter(|p| cursor.as_ref().is_none_or(|c| after_cursor(p, c)))
            .filter(|p| query.is_none_or(|q| p.title.to_lowercase().contains(&q.to_lowercase())))
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            match (&b.pinned_at, &a.pinned_at) {
                (Some(x), Some(y)) => x.cmp(y),
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (None, None) => std::cmp::Ordering::Equal,
            }
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| b.id.cmp(&a.id))
        });
        let has_more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let next_cursor = if has_more {
            rows.last().map(encode_cursor)
        } else {
            None
        };
        Ok(to_value(PagesListOutput {
            items: rows.iter().map(summary_of).collect(),
            next_cursor,
        }))
    }

    fn pages_get(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageGetInput = parse(input, "pages.get")?;
        if parsed.version.is_some_and(|v| v <= 0) {
            return Err(RpcError::bad_request("pages.get version must be positive"));
        }
        let inner = self.lock();
        let page = require_owned(&inner, actor, parsed.page_id.as_str())?;
        let version_no = parsed.version.unwrap_or(page.current_version);
        let stored = inner
            .versions
            .get(&(page.id.clone(), version_no))
            .cloned()
            .ok_or_else(isolation_not_found)?;
        Ok(to_value(detail_of(
            &inner,
            actor,
            &page,
            version_no,
            &stored,
            parsed.link.unwrap_or(false),
        )))
    }

    fn pages_rename(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageRenameInput = parse(input, "pages.rename")?;
        let title = normalize_title(&parsed.title)?;
        let mut inner = self.lock();
        let page = require_owned(&inner, actor, parsed.page_id.as_str())?;
        let record = inner.pages.get_mut(&page.id).expect("required page exists");
        record.title = title;
        record.updated_at = next_iso(&record.updated_at.clone());
        Ok(to_value(summary_of(record)))
    }

    fn pages_set_visibility(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageSetVisibilityInput = parse(input, "pages.setVisibility")?;
        let mut inner = self.lock();
        let page = require_owned(&inner, actor, parsed.page_id.as_str())?;
        let leaving_people = page.visibility == PageVisibility::People
            && parsed.visibility != PageVisibility::People;
        // Turning link on keeps a live token; otherwise mint a fresh one
        // (turning it off broke the old link in the swap).
        if parsed.visibility == PageVisibility::Link
            && inner
                .pages
                .get(&page.id)
                .is_some_and(|p| p.share_token.is_none())
        {
            let token = mint_token(&mut inner, "");
            if let Some(record) = inner.pages.get_mut(&page.id) {
                record.share_token = Some(token);
            }
        }
        if let Some(record) = inner.pages.get_mut(&page.id) {
            record.visibility = parsed.visibility;
            if parsed.visibility != PageVisibility::Link {
                record.share_token = None;
            }
            let prev = record.updated_at.clone();
            record.updated_at = next_iso(&prev);
        }
        let share_url = inner.pages.get(&page.id).and_then(share_url_for);
        if leaving_people {
            let grant_ids: Vec<String> = inner
                .grants
                .iter()
                .filter(|g| g.page_id == page.id)
                .map(|g| g.id.clone())
                .collect();
            cancel_pending_requests(&mut inner, &grant_ids);
            inner.grants.retain(|g| g.page_id != page.id);
        }
        Ok(to_value(PageSetVisibilityOutput {
            visibility: parsed.visibility,
            share_url,
        }))
    }

    fn pages_pin(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PagePinInput = parse(input, "pages.pin")?;
        let mut inner = self.lock();
        let page = require_owned(&inner, actor, parsed.page_id.as_str())?;
        let key = (actor_user(actor).to_owned(), page.id.clone());
        if parsed.pinned {
            if !inner.sidebar_pins.contains(&key) {
                let count = inner
                    .sidebar_pins
                    .iter()
                    .filter(|(user, _)| user == actor_user(actor))
                    .count();
                if count >= MAX_SIDEBAR_PINS {
                    return Err(RpcError::bad_request(
                        "At most 200 sidebar pins are allowed",
                    ));
                }
                inner.sidebar_pins.insert(key);
            }
        } else {
            inner.sidebar_pins.remove(&key);
        }
        let record = inner.pages.get_mut(&page.id).expect("required page exists");
        if parsed.pinned && record.pinned_at.is_none() {
            let at = next_iso(&record.updated_at.clone());
            record.pinned_at = Some(at);
        } else if !parsed.pinned {
            record.pinned_at = None;
        }
        Ok(to_value(summary_of(record)))
    }

    fn pages_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageIdOnlyInput = parse(input, "pages.remove")?;
        let mut inner = self.lock();
        let page = require_owned(&inner, actor, parsed.page_id.as_str())?;
        inner.pages.remove(&page.id);
        inner.versions.retain(|(id, _), _| id != &page.id);
        inner.grants.retain(|g| g.page_id != page.id);
        let comment_ids: HashSet<String> = inner
            .comments
            .iter()
            .filter(|c| c.page_id == page.id)
            .map(|c| c.id.clone())
            .collect();
        inner.comments.retain(|c| c.page_id != page.id);
        inner
            .requests
            .retain(|r| !comment_ids.contains(&r.comment_id));
        inner.reader_states.retain(|(id, _), _| id != &page.id);
        inner.sidebar_pins.retain(|(_, id)| id != &page.id);
        inner.apps.retain(|a| a.page_id != page.id);
        inner.images.retain(|_, image| image.page_id != page.id);
        inner.live_values.retain(|(id, _), _| id != &page.id);
        Ok(to_value(OkOutput { ok: true }))
    }
}

impl Pages2Store {
    /// TS `storedPageBinding`: the declaration of one source in a version
    /// the viewer may read, parsed from the stored source; the request
    /// never carries tool or args.
    fn stored_binding(
        inner: &Inner,
        actor: &Actor,
        input: &PageSourceReadInput,
    ) -> Result<Option<PageLiveBinding>, RpcError> {
        let access = review_access(inner, actor, input.page_id.as_str(), false)?;
        let version_no = input.version.unwrap_or(access.page.current_version);
        if version_no < access.first_version {
            return Err(isolation_not_found());
        }
        let Some(stored) = inner.versions.get(&(access.page.id.clone(), version_no)) else {
            return Ok(None);
        };
        let Ok(bindings) = page_live_bindings(&stored.source) else {
            return Ok(None);
        };
        Ok(bindings.get(&input.source_id).cloned())
    }

    fn pages_read_source(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageSourceReadInput = parse(input, "pages.readSource")?;
        if parsed.source_id.is_empty() || parsed.source_id.chars().count() > 64 {
            return Err(RpcError::bad_request("Invalid source id"));
        }
        if parsed.version.is_some_and(|v| v <= 0) {
            return Err(RpcError::bad_request(
                "pages.readSource version must be positive",
            ));
        }
        let mut inner = self.lock();
        // TS: the per-viewer/page window counts before the binding lookup.
        let now = now_ms();
        let key = (
            actor_space(actor).to_owned(),
            actor_user(actor).to_owned(),
            parsed.page_id.as_str().to_owned(),
        );
        let log = inner.source_read_log.entry(key).or_default();
        log.retain(|t| now - *t < 60_000);
        log.push(now);
        if log.len() > READS_PER_MINUTE {
            return Err(source_refuse(PageSourceError::RateLimited));
        }
        let Some(binding) = Self::stored_binding(&inner, actor, &parsed)? else {
            return Err(source_refuse(PageSourceError::Forbidden));
        };
        let _ = binding; // tool/args stay server-side; offline reads are seeded
        let Some(value) = inner
            .live_values
            .get(&(parsed.page_id.as_str().to_owned(), parsed.source_id.clone()))
            .cloned()
        else {
            return Err(source_refuse(PageSourceError::NotConnected));
        };
        if serde_json::to_string(&value)
            .map(|s| s.len())
            .unwrap_or(usize::MAX)
            > PAGE_LIVE_RESULT_MAX_BYTES
        {
            return Err(source_refuse(PageSourceError::TooLarge));
        }
        Ok(to_value(PageSourceRead {
            value,
            as_of: iso(&iso_ms(now)),
        }))
    }

    fn pages_follow_source(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageSourceReadInput = parse(input, "pages.followSource")?;
        if parsed.source_id.is_empty() || parsed.source_id.chars().count() > 64 {
            return Err(RpcError::bad_request("Invalid source id"));
        }
        if parsed.version.is_some_and(|v| v <= 0) {
            return Err(RpcError::bad_request(
                "pages.followSource version must be positive",
            ));
        }
        let inner = self.lock();
        let binding = Self::stored_binding(&inner, actor, &parsed).ok().flatten();
        let every = binding
            .as_ref()
            .and_then(|b| page_live_refresh_seconds(b.refresh_seconds));
        let Some(every_seconds) = every else {
            return Err(source_refuse(PageSourceError::Forbidden));
        };
        Ok(Value::Array(vec![to_value(PageSourceTick {
            tick_type: rakazo_contracts::artifacts::PageSourceTickType::Tick,
            every_seconds: Some(every_seconds),
        })]))
    }

    fn pages_ask(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageAskRpcInput = parse(input, "pages.ask")?;
        let text = parsed.ask.text.trim();
        let nonce_len = parsed.ask.client_nonce.chars().count();
        if text.is_empty()
            || text.chars().count() > PAGE_ASK_MAX_LENGTH
            || !(8..=100).contains(&nonce_len)
        {
            return Err(RpcError::bad_request("Invalid page ask input"));
        }
        let inner = self.lock();
        let page = require_owned(&inner, actor, parsed.page_id.as_str())?;
        let stored = inner
            .versions
            .get(&(page.id.clone(), page.current_version))
            .cloned()
            .ok_or_else(isolation_not_found)?;
        let has_chat = page.group_id.is_some() || page.bot_id.is_some();
        if !has_chat || !known_abilities(&stored.abilities).contains(&PageAbility::Ask) {
            return Err(err(
                "PAGE_ASK_NOT_ALLOWED",
                ClientErrorKind::Forbidden,
                "This page can't ask its bot.",
            ));
        }
        // Offline seam: no chat runtime runs the question, so the turn
        // ends as TS does for a failed/cancelled task.
        Ok(Value::Array(vec![
            to_value(PageAskEvent::Working),
            to_value(PageAskEvent::Failed {
                message: "The bot couldn't answer.".into(),
            }),
        ]))
    }
}

impl Pages2Store {
    fn reviews_get(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageReviewGetInput = parse(input, "pageReviews.get")?;
        if parsed.version.is_some_and(|v| v <= 0) {
            return Err(RpcError::bad_request(
                "pageReviews.get version must be positive",
            ));
        }
        let inner = self.lock();
        let access = review_access(&inner, actor, parsed.access.page_id.as_str(), false)?;
        let reviewed = parsed.version.unwrap_or(access.page.current_version);
        if reviewed < access.first_version {
            return Err(isolation_not_found());
        }
        let stored = inner
            .versions
            .get(&(access.page.id.clone(), reviewed))
            .cloned()
            .ok_or_else(isolation_not_found)?;
        let latest = reviewed == access.page.current_version;
        Ok(to_value(PageReview {
            id: sid(&access.page.id),
            title: if latest {
                access.page.title.clone()
            } else {
                stored.title.clone()
            },
            code: stored.code.clone(),
            images: stored.images.clone(),
            current_version: access.page.current_version,
            version: reviewed,
            owner: access.owner,
            can_request_revision: can_request_revision(&inner, &access.page),
            reader_state: latest.then(|| reader_state(&inner, &access.page.id, actor_user(actor))),
        }))
    }

    fn reviews_grants(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: rakazo_contracts::artifacts::PageAccessInput =
            parse(input, "pageReviews.grants")?;
        let inner = self.lock();
        let access = review_access(&inner, actor, parsed.page_id.as_str(), true)?;
        if access.page.visibility != PageVisibility::People {
            return Ok(to_value(Vec::<PageGrant>::new()));
        }
        let mut grants: Vec<PageGrant> = inner
            .grants
            .iter()
            .filter(|g| g.page_id == access.page.id)
            .map(|g| PageGrant {
                id: sid(&g.id),
                email: g.recipient_email.clone(),
            })
            .collect();
        grants.sort_by(|a, b| a.email.cmp(&b.email));
        Ok(to_value(grants))
    }

    fn reviews_grant(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageGrantEmailInput = parse(input, "pageReviews.grant")?;
        if !is_plausible_email(&parsed.email) {
            return Err(RpcError::bad_request("Invalid email"));
        }
        let mut inner = self.lock();
        let access = review_access(&inner, actor, parsed.access.page_id.as_str(), true)?;
        if access.page.visibility != PageVisibility::People {
            return Err(conflict("Choose Specific people before adding someone"));
        }
        let recipient_email = parsed.email.to_lowercase();
        let existing = inner
            .grants
            .iter()
            .position(|g| g.page_id == access.page.id && g.recipient_email == recipient_email);
        if existing.is_none()
            && inner
                .grants
                .iter()
                .filter(|g| g.page_id == access.page.id)
                .count()
                >= MAX_GRANTS
        {
            return Err(conflict("This page has reached its sharing limit"));
        }
        let matches: Vec<String> = inner
            .users
            .values()
            .filter(|u| u.verified && u.active && u.email.eq_ignore_ascii_case(&recipient_email))
            .map(|u| u.id.clone())
            .collect();
        let bound_existing = existing.and_then(|idx| {
            let grant = &inner.grants[idx];
            grant.bound.then(|| grant.user_id.clone()).flatten()
        });
        let user_id = match &bound_existing {
            Some(id) => Some(id.clone()),
            None => {
                if matches.len() == 1 && matches[0] != actor_user(actor) {
                    Some(matches[0].clone())
                } else {
                    None
                }
            }
        };
        let was_bound =
            bound_existing.is_some() || existing.is_some_and(|idx| inner.grants[idx].bound);
        let binding = (
            user_id.clone(),
            was_bound || user_id.is_some(),
            bound_existing
                .as_ref()
                .and_then(|_| {
                    inner
                        .grants
                        .iter()
                        .find(|g| {
                            g.page_id == access.page.id && g.recipient_email == recipient_email
                        })
                        .map(|g| g.first_version)
                })
                .unwrap_or(access.page.current_version),
        );
        if let Some(idx) = existing {
            let old = inner.grants[idx].clone();
            if old.bound && bound_existing.is_none() && user_id.is_some() {
                cancel_pending_requests(&mut inner, std::slice::from_ref(&old.id));
            }
            let grant = &mut inner.grants[idx];
            grant.user_id = binding.0;
            grant.bound = binding.1;
            grant.first_version = binding.2;
            return Ok(to_value(PageGrant {
                id: sid(&grant.id),
                email: recipient_email,
            }));
        }
        inner.next_grant += 1;
        let id = format!("grant_{}", inner.next_grant);
        inner.grants.push(GrantRecord {
            id: id.clone(),
            page_id: access.page.id.clone(),
            recipient_email: recipient_email.clone(),
            user_id: binding.0,
            bound: binding.1,
            first_version: binding.2,
        });
        Ok(to_value(PageGrant {
            id: sid(&id),
            email: recipient_email,
        }))
    }

    fn reviews_revoke(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageGrantRevokeInput = parse(input, "pageReviews.revoke")?;
        let mut inner = self.lock();
        let access = review_access(&inner, actor, parsed.access.page_id.as_str(), true)?;
        let grant_id = parsed.grant_id.as_str().to_owned();
        if inner
            .grants
            .iter()
            .any(|g| g.id == grant_id && g.page_id == access.page.id)
        {
            cancel_pending_requests(&mut inner, std::slice::from_ref(&grant_id));
            inner
                .grants
                .retain(|g| !(g.id == grant_id && g.page_id == access.page.id));
        }
        Ok(to_value(OkOutput { ok: true }))
    }

    fn reviews_comment(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageCommentCreateInput = parse(input, "pageReviews.comment")?;
        if !is_uuid(&parsed.submission_id) {
            return Err(RpcError::bad_request("submissionId must be a uuid"));
        }
        let section = parsed.section.trim().to_owned();
        let body = parsed.body.trim().to_owned();
        if parsed.version <= 0
            || section.is_empty()
            || section.chars().count() > 200
            || parsed
                .section_occurrence
                .is_some_and(|o| !(0..=79).contains(&o))
            || body.is_empty()
            || body.chars().count() > 4000
        {
            return Err(RpcError::bad_request("Invalid page comment"));
        }
        let page_id = parsed.access.page_id.as_str().to_owned();
        let id_seed = serde_json::to_string(&vec![
            page_id.clone(),
            actor_user(actor).to_owned(),
            parsed.submission_id.clone(),
        ])
        .expect("id seed serializes");
        let id = sha256_hex(id_seed.as_bytes());
        let mut inner = self.lock();
        let access = review_access(&inner, actor, &page_id, false)?;
        if let Some(existing) = inner.comments.iter().find(|c| c.id == id) {
            let same = existing.version == parsed.version
                && existing.section == section
                && existing.section_occurrence == parsed.section_occurrence
                && existing.body == body;
            if same {
                return Ok(to_value(PageCommentCreateOutput { id: sid(&id) }));
            }
            return Err(conflict("This review comment was already posted"));
        }
        if parsed.version != access.page.current_version {
            return Err(stale_revision());
        }
        let now = now_ms();
        if !access.owner {
            let recent = inner
                .comments
                .iter()
                .filter(|c| {
                    c.page_id == page_id
                        && c.author_id == actor_user(actor)
                        && now - c.created_ms < HOUR_MS
                })
                .count();
            if recent >= MAX_REVIEWER_COMMENTS_PER_HOUR {
                return Err(too_many(
                    "You've posted too many comments on this page. Try again later.",
                ));
            }
        }
        inner.comments.push(CommentRecord {
            id: id.clone(),
            page_id,
            author_id: actor_user(actor).to_owned(),
            version: parsed.version,
            section,
            section_occurrence: parsed.section_occurrence,
            body,
            created_at: iso_ms(now),
            created_ms: now,
            resolved_at: None,
        });
        Ok(to_value(PageCommentCreateOutput { id: sid(&id) }))
    }

    fn reviews_resolve(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageCommentResolveInput = parse(input, "pageReviews.resolve")?;
        let mut inner = self.lock();
        let access = review_access(&inner, actor, parsed.access.page_id.as_str(), false)?;
        let comment_id = parsed.comment_id.as_str().to_owned();
        let found = inner.comments.iter().any(|c| {
            c.id == comment_id
                && c.page_id == access.page.id
                && c.version >= access.first_version
                && (access.owner || c.author_id == actor_user(actor))
        });
        if !found {
            return Err(isolation_not_found());
        }
        if let Some(comment) = inner.comments.iter_mut().find(|c| c.id == comment_id) {
            if comment.resolved_at.is_some() == parsed.resolved {
                return Ok(to_value(OkOutput { ok: true }));
            }
            comment.resolved_at = parsed.resolved.then(|| iso_ms(now_ms()));
        }
        if parsed.resolved {
            for request in inner
                .requests
                .iter_mut()
                .filter(|r| r.comment_id == comment_id && matches!(r.status, "pending" | "ready"))
            {
                request.status = "cancelled";
                request.draft_code = None;
                request.draft_source = None;
            }
        }
        Ok(to_value(OkOutput { ok: true }))
    }

    fn reviews_save_state(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageSaveStateInput = parse(input, "pageReviews.saveState")?;
        validate_page_state(&parsed.values)?;
        let mut inner = self.lock();
        let access = review_access(&inner, actor, parsed.access.page_id.as_str(), false)?;
        let key = (access.page.id.clone(), actor_user(actor).to_owned());
        let saved = inner.reader_states.remove(&key).unwrap_or_default();
        let fitted = fit_page_state(saved, &parsed.values);
        inner.reader_states.insert(key, fitted);
        Ok(to_value(OkOutput { ok: true }))
    }

    fn reviews_image(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageImageInput = parse(input, "pageReviews.image")?;
        if parsed.version <= 0 {
            return Err(RpcError::bad_request(
                "pageReviews.image version must be positive",
            ));
        }
        let inner = self.lock();
        let access = review_access(&inner, actor, parsed.access.page_id.as_str(), false)?;
        if parsed.version < access.first_version {
            return Err(isolation_not_found());
        }
        let stored = inner
            .versions
            .get(&(access.page.id.clone(), parsed.version))
            .cloned()
            .ok_or_else(isolation_not_found)?;
        let image_id = parsed.image_id.as_str();
        if stored.images.values().all(|id| id.as_str() != image_id) {
            return Err(isolation_not_found());
        }
        let image = inner
            .images
            .get(image_id)
            .filter(|image| image.page_id == access.page.id)
            .ok_or_else(isolation_not_found)?;
        Ok(to_value(PageImageSource {
            src: format!(
                "data:{};base64,{}",
                image.mime_type,
                b64_encode(&image.bytes)
            ),
        }))
    }
}

impl Pages2Store {
    fn reviews_ask_revision(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageAskRevisionInput = parse(input, "pageReviews.askRevision")?;
        let comment_id = parsed.comment_id.as_str().to_owned();
        let retry_of = parsed.retry_of.as_ref().map(|id| id.as_str().to_owned());
        let mut inner = self.lock();
        let access = review_access(&inner, actor, parsed.access.page_id.as_str(), false)?;
        let page = access.page.clone();
        let comment = inner
            .comments
            .iter()
            .find(|c| {
                c.id == comment_id
                    && c.page_id == page.id
                    && (access.owner || c.author_id == actor_user(actor))
            })
            .cloned()
            .ok_or_else(isolation_not_found)?;
        if comment.version < access.first_version {
            return Err(isolation_not_found());
        }
        let now = now_ms();
        let previous_idx = inner
            .requests
            .iter()
            .enumerate()
            .filter(|(_, r)| r.comment_id == comment_id)
            .max_by_key(|(_, r)| r.created_ms)
            .map(|(idx, _)| idx);
        if let Some(idx) = previous_idx {
            if retry_of.is_none() {
                return Ok(to_value(OkOutput { ok: true }));
            }
            let retry = retry_of.as_deref().expect("retry present");
            if inner.requests[idx].id != retry {
                let replay = inner
                    .requests
                    .iter()
                    .any(|r| r.comment_id == comment_id && r.retry_of.as_deref() == Some(retry));
                if replay {
                    return Ok(to_value(OkOutput { ok: true }));
                }
                return Err(conflict("The bot request changed"));
            }
        } else if retry_of.is_some() {
            return Err(conflict("The bot request changed"));
        }
        if page.current_version != comment.version {
            return Err(stale_revision());
        }
        if comment.resolved_at.is_some() {
            return Err(conflict("Reopen this comment first"));
        }
        if let Some(idx) = previous_idx {
            let previous = inner.requests[idx].clone();
            if previous.status == "published" {
                return Ok(to_value(OkOutput { ok: true }));
            }
            if matches!(previous.status, "pending" | "ready") {
                let expired =
                    previous.status == "pending" && previous.created_ms < now - PENDING_CUTOFF_MS;
                if !expired && revision_authorized(&inner, &previous) {
                    return Ok(to_value(OkOutput { ok: true }));
                }
                let request = &mut inner.requests[idx];
                request.status = if expired { "failed" } else { "cancelled" };
                request.draft_code = None;
                request.draft_source = None;
            }
        }
        let active = inner.requests.iter().any(|r| {
            let Some(other) = inner.comments.iter().find(|c| c.id == r.comment_id) else {
                return false;
            };
            other.page_id == page.id
                && other.version == comment.version
                && other.resolved_at.is_none()
                && ((r.status == "pending" && r.created_ms >= now - PENDING_CUTOFF_MS)
                    || r.status == "ready")
                && match &r.grant_id {
                    None => true,
                    Some(grant_id) => inner.grants.iter().any(|g| {
                        &g.id == grant_id
                            && g.page_id == page.id
                            && inner
                                .users
                                .get(&r.requester_id)
                                .is_some_and(|u| u.verified && u.active)
                    }),
                }
        });
        if active {
            return Err(conflict(
                "This revision already has a bot request in progress",
            ));
        }
        let recent_on_page = |inner: &Inner, requester: &RequestRecord| {
            inner
                .comments
                .iter()
                .any(|c| c.page_id == page.id && c.id == requester.comment_id)
                && now - requester.created_ms < DAY_MS
        };
        let shared_count = if access.owner {
            inner
                .requests
                .iter()
                .filter(|r| recent_on_page(&inner, r) && r.requester_id == page.user_id)
                .count()
        } else {
            inner
                .requests
                .iter()
                .filter(|r| recent_on_page(&inner, r) && r.requester_id != page.user_id)
                .count()
        };
        let shared_limit = if access.owner { 10 } else { 5 };
        if shared_count >= shared_limit {
            return Err(too_many("The daily revision limit has been reached"));
        }
        if !access.owner {
            let requested = inner
                .requests
                .iter()
                .filter(|r| recent_on_page(&inner, r) && r.requester_id == actor_user(actor))
                .count();
            if requested >= 3 {
                return Err(too_many(
                    "You've reached your daily revision limit for this page",
                ));
            }
        }
        inner.next_request += 1;
        let created_ms = previous_idx
            .map(|idx| now.max(inner.requests[idx].created_ms + 1))
            .unwrap_or(now);
        let request = RequestRecord {
            id: format!("request_{}", inner.next_request),
            comment_id: comment_id.clone(),
            requester_id: actor_user(actor).to_owned(),
            grant_id: access.grant_id.clone(),
            retry_of: retry_of.clone(),
            status: "pending",
            result_version: None,
            draft_code: None,
            draft_source: None,
            created_ms,
        };
        if !revision_authorized(&inner, &request) {
            return Err(isolation_not_found());
        }
        inner.requests.push(request);
        Ok(to_value(OkOutput { ok: true }))
    }

    fn load_request(
        inner: &Inner,
        page_id: &str,
        request_id: &str,
    ) -> Result<RequestRecord, RpcError> {
        inner
            .requests
            .iter()
            .find(|r| {
                r.id == request_id
                    && inner
                        .comments
                        .iter()
                        .any(|c| c.id == r.comment_id && c.page_id == page_id)
            })
            .cloned()
            .ok_or_else(isolation_not_found)
    }

    fn reviews_publish(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageDraftInputLike = parse(input, "pageReviews.publish")?;
        let mut inner = self.lock();
        let access = review_access(&inner, actor, parsed.page_id.as_str(), true)?;
        let page = access.page.clone();
        let request = Self::load_request(&inner, &page.id, parsed.request_id.as_str())?;
        if request.status == "published"
            && let Some(version) = request.result_version
        {
            return Ok(to_value(PagePublishOutput { version }));
        }
        let comment = inner
            .comments
            .iter()
            .find(|c| c.id == request.comment_id)
            .cloned()
            .ok_or_else(isolation_not_found)?;
        if page.current_version != comment.version {
            return Err(stale_revision());
        }
        if !revision_authorized(&inner, &request) {
            return Err(isolation_not_found());
        }
        let (draft_code, draft_source) = match (&request.draft_code, &request.draft_source) {
            (Some(code), Some(source)) if request.status == "ready" => {
                (code.clone(), source.clone())
            }
            _ => return Err(conflict("The bot draft isn't ready")),
        };
        let base_images = inner
            .versions
            .get(&(page.id.clone(), comment.version))
            .map(|v| v.images.clone())
            .unwrap_or_default();
        let images = images_named_in(&base_images, &draft_source);
        let version = page.current_version + 1;
        let abilities = derive_abilities(&draft_source);
        inner.versions.insert(
            (page.id.clone(), version),
            VersionRecord {
                title: page.title.clone(),
                code: draft_code,
                source: draft_source,
                images,
                abilities,
            },
        );
        if let Some(record) = inner.pages.get_mut(&page.id) {
            record.current_version = version;
            let prev = record.updated_at.clone();
            record.updated_at = next_iso(&prev);
        }
        if let Some(stored) = inner.requests.iter_mut().find(|r| r.id == request.id) {
            stored.status = "published";
            stored.result_version = Some(version);
            stored.draft_code = None;
            stored.draft_source = None;
        }
        if let Some(stored) = inner.comments.iter_mut().find(|c| c.id == comment.id) {
            stored.resolved_at = Some(iso_ms(now_ms()));
        }
        Ok(to_value(PagePublishOutput { version }))
    }

    fn apps_install(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PageAppInstallInput = parse(input, "pageApps.install")?;
        if parsed.abilities.len() > 2 {
            return Err(RpcError::bad_request("Invalid abilities"));
        }
        let mut seen: Vec<PageAbility> = Vec::new();
        if !parsed.abilities.iter().all(|a| {
            if seen.contains(a) {
                false
            } else {
                seen.push(*a);
                true
            }
        }) {
            return Err(RpcError::bad_request("Abilities repeat"));
        }
        let mut inner = self.lock();
        let page = require_owned(&inner, actor, parsed.page_id.as_str())?;
        let user_count = inner
            .apps
            .iter()
            .filter(|a| a.user_id == actor_user(actor))
            .count();
        if user_count >= MAX_APPS_PER_USER {
            return Err(err(
                "TOO_MANY_PAGE_APPS",
                ClientErrorKind::Conflict,
                "You can install up to 50 page apps",
            ));
        }
        let used = inner
            .versions
            .get(&(page.id.clone(), page.current_version))
            .map(|v| v.abilities.clone())
            .unwrap_or_default();
        let approved: Vec<PageAbility> = known_abilities(&parsed.abilities)
            .into_iter()
            .filter(|a| used.contains(a))
            .collect();
        let token = mint_token(&mut inner, "rkpa_");
        inner.next_app += 1;
        let app_id = format!("app_{}", inner.next_app);
        inner.apps.push(AppRecord {
            id: app_id.clone(),
            page_id: page.id.clone(),
            user_id: actor_user(actor).to_owned(),
            space_id: actor_space(actor).to_owned(),
            token_hash: sha256_hex(token.as_bytes()),
            abilities: approved,
        });
        Ok(to_value(PageAppInstall {
            app_id: sid(&app_id),
            token,
            title: page.title.clone(),
            icon: page.icon.clone(),
            icon_color: known_icon_color(page.icon_color.as_deref()),
        }))
    }
}

/// `pageReviews.publish` input (`{pageId, requestId}`).
#[derive(serde::Deserialize)]
struct PageDraftInputLike {
    #[serde(rename = "pageId")]
    page_id: Id,
    #[serde(rename = "requestId")]
    request_id: Id,
}

fn procedure_route(
    domain: &'static str,
    procedure: &'static str,
) -> MethodRouter<Arc<Pages2Store>> {
    post(
        move |State(store): State<Arc<Pages2Store>>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let input: Value = if body.is_empty() {
                Value::Null
            } else {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(value) => value.get("json").cloned().unwrap_or(value),
                    Err(err) => {
                        return error_response(RpcError::bad_request(format!(
                            "Request body is not valid JSON: {err}"
                        )));
                    }
                }
            };
            let is_stream = procedure == "ask" || procedure == "followSource";
            let actor = actor
                .map(|Extension(ctx)| ctx.actor)
                .unwrap_or_else(fixture_actor);
            match store.dispatch_as(&actor, domain, procedure, &input) {
                Ok(output) => {
                    if is_stream {
                        let events = output.as_array().cloned().unwrap_or_default();
                        let mut text = String::new();
                        for event in events {
                            text.push_str(&format!("data: {}\n\n", json!({ "json": event })));
                        }
                        ([(header::CONTENT_TYPE, "text/event-stream")], text).into_response()
                    } else {
                        Json(json!({ "json": output })).into_response()
                    }
                }
                Err(err) => error_response(err),
            }
        },
    )
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// Router for the pages2 procedures with a freshly seeded store baked in.
pub fn router() -> Router {
    router_with_store(Arc::new(Pages2Store::new_seeded()))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
pub fn router_with_store(store: Arc<Pages2Store>) -> Router {
    Router::new()
        .route("/rpc/pages/list", procedure_route("pages", "list"))
        .route("/rpc/pages/get", procedure_route("pages", "get"))
        .route("/rpc/pages/rename", procedure_route("pages", "rename"))
        .route(
            "/rpc/pages/setVisibility",
            procedure_route("pages", "setVisibility"),
        )
        .route("/rpc/pages/pin", procedure_route("pages", "pin"))
        .route("/rpc/pages/remove", procedure_route("pages", "remove"))
        .route(
            "/rpc/pages/readSource",
            procedure_route("pages", "readSource"),
        )
        .route(
            "/rpc/pages/followSource",
            procedure_route("pages", "followSource"),
        )
        .route("/rpc/pages/ask", procedure_route("pages", "ask"))
        .route(
            "/rpc/pageReviews/get",
            procedure_route("pageReviews", "get"),
        )
        .route(
            "/rpc/pageReviews/grants",
            procedure_route("pageReviews", "grants"),
        )
        .route(
            "/rpc/pageReviews/grant",
            procedure_route("pageReviews", "grant"),
        )
        .route(
            "/rpc/pageReviews/revoke",
            procedure_route("pageReviews", "revoke"),
        )
        .route(
            "/rpc/pageReviews/comment",
            procedure_route("pageReviews", "comment"),
        )
        .route(
            "/rpc/pageReviews/resolve",
            procedure_route("pageReviews", "resolve"),
        )
        .route(
            "/rpc/pageReviews/askRevision",
            procedure_route("pageReviews", "askRevision"),
        )
        .route(
            "/rpc/pageReviews/publish",
            procedure_route("pageReviews", "publish"),
        )
        .route(
            "/rpc/pageReviews/saveState",
            procedure_route("pageReviews", "saveState"),
        )
        .route(
            "/rpc/pageReviews/image",
            procedure_route("pageReviews", "image"),
        )
        .route(
            "/rpc/pageApps/install",
            procedure_route("pageApps", "install"),
        )
        .with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor(user: &str, email: &str) -> Actor {
        Actor {
            user_id: sid(user),
            space_id: sid(FIXTURE_SPACE),
            email: email.into(),
            is_deployment_owner: false,
        }
    }
    fn owner() -> Actor {
        fixture_actor()
    }
    fn reviewer() -> Actor {
        actor("user_reviewer", "reviewer@example.com")
    }
    fn stranger() -> Actor {
        actor("user_other", "other@example.com")
    }
    fn call(
        store: &Pages2Store,
        who: &Actor,
        domain: &str,
        proc: &str,
        input: Value,
    ) -> Result<Value, RpcError> {
        store.dispatch_as(who, domain, proc, &input)
    }
    const UUID1: &str = "11111111-2222-4333-8444-555555555555";
    const UUID2: &str = "11111111-2222-4333-8444-555555555556";

    #[test]
    fn list_orders_pinned_first_and_paginates() {
        let store = Pages2Store::new_seeded();
        let first = call(&store, &owner(), "pages", "list", json!({"limit": 2})).unwrap();
        let items = first["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], "page_fixture_1");
        assert_eq!(items[0]["pinned"], true);
        assert_eq!(items[1]["id"], "page_fixture_2");
        let cursor = first["nextCursor"].as_str().unwrap().to_owned();
        let second = call(
            &store,
            &owner(),
            "pages",
            "list",
            json!({"limit": 2, "cursor": cursor}),
        )
        .unwrap();
        let items = second["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], "page_fixture_3");
        assert!(second["nextCursor"].is_null());
        // Query, bot filter and bad cursor.
        let q = call(&store, &owner(), "pages", "list", json!({"query": "road"})).unwrap();
        assert_eq!(q["items"].as_array().unwrap().len(), 1);
        assert_eq!(q["items"][0]["id"], "page_fixture_2");
        let by_bot = call(
            &store,
            &owner(),
            "pages",
            "list",
            json!({"botId": "bot_fixture_chief"}),
        )
        .unwrap();
        assert_eq!(by_bot["items"].as_array().unwrap().len(), 2);
        let err = call(&store, &owner(), "pages", "list", json!({"cursor": "%%%"})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call(&store, &owner(), "pages", "list", json!({"limit": 61})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // Stranger owns nothing.
        let none = call(&store, &stranger(), "pages", "list", json!({})).unwrap();
        assert_eq!(none["items"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn get_versions_link_and_reader_state() {
        let store = Pages2Store::new_seeded();
        let latest = call(
            &store,
            &owner(),
            "pages",
            "get",
            json!({"pageId": "page_fixture_1"}),
        )
        .unwrap();
        assert_eq!(latest["version"], 2);
        assert_eq!(latest["readerState"], json!({}));
        assert!(latest.get("shareUrl").is_some_and(Value::is_null));
        assert!(latest.get("printUrl").is_none());
        let older = call(
            &store,
            &owner(),
            "pages",
            "get",
            json!({"pageId": "page_fixture_1", "version": 1}),
        )
        .unwrap();
        assert_eq!(older["version"], 1);
        assert!(older.get("readerState").is_none());
        let linked = call(
            &store,
            &owner(),
            "pages",
            "get",
            json!({"pageId": "page_fixture_1", "link": true}),
        )
        .unwrap();
        let share = linked["shareUrl"].as_str().unwrap();
        assert!(
            share.starts_with("http://localhost:3000/p/weekly-report-"),
            "{share}"
        );
        assert!(
            linked["printUrl"]
                .as_str()
                .unwrap()
                .contains("/print?space=")
        );
        assert!(
            linked["appUrl"]
                .as_str()
                .unwrap()
                .contains("/page/page_fixture_1?space=")
        );
        let err = call(
            &store,
            &stranger(),
            "pages",
            "get",
            json!({"pageId": "page_fixture_1"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = call(
            &store,
            &owner(),
            "pages",
            "get",
            json!({"pageId": "page_fixture_1", "version": 9}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn rename_pin_visibility_and_remove() {
        let store = Pages2Store::new_seeded();
        let renamed = call(
            &store,
            &owner(),
            "pages",
            "rename",
            json!({"pageId": "page_fixture_2", "title": "  Roadmap\n\t2027  "}),
        )
        .unwrap();
        assert_eq!(renamed["title"], "Roadmap 2027");
        let err = call(
            &store,
            &owner(),
            "pages",
            "rename",
            json!({"pageId": "page_fixture_2", "title": "   "}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let pinned = call(
            &store,
            &owner(),
            "pages",
            "pin",
            json!({"pageId": "page_fixture_2", "pinned": true}),
        )
        .unwrap();
        assert_eq!(pinned["pinned"], true);
        let unpinned = call(
            &store,
            &owner(),
            "pages",
            "pin",
            json!({"pageId": "page_fixture_2", "pinned": false}),
        )
        .unwrap();
        assert_eq!(unpinned["pinned"], false);
        // Link on keeps the seeded link; off breaks it; on again mints anew.
        let on = call(
            &store,
            &owner(),
            "pages",
            "setVisibility",
            json!({"pageId": "page_fixture_1", "visibility": "link"}),
        )
        .unwrap();
        let url1 = on["shareUrl"].as_str().unwrap().to_owned();
        assert!(url1.contains("seed-share-token"));
        let again = call(
            &store,
            &owner(),
            "pages",
            "setVisibility",
            json!({"pageId": "page_fixture_1", "visibility": "link"}),
        )
        .unwrap();
        assert_eq!(again["shareUrl"].as_str().unwrap(), url1);
        let off = call(
            &store,
            &owner(),
            "pages",
            "setVisibility",
            json!({"pageId": "page_fixture_1", "visibility": "private"}),
        )
        .unwrap();
        assert!(off["shareUrl"].is_null());
        let on2 = call(
            &store,
            &owner(),
            "pages",
            "setVisibility",
            json!({"pageId": "page_fixture_1", "visibility": "link"}),
        )
        .unwrap();
        let url2 = on2["shareUrl"].as_str().unwrap();
        assert_ne!(url2, url1);
        assert!(url2.starts_with("http://localhost:3000/p/weekly-report-"));
        // People URL points at the review path; leaving people drops grants.
        let people = call(
            &store,
            &owner(),
            "pages",
            "setVisibility",
            json!({"pageId": "page_fixture_3", "visibility": "people"}),
        )
        .unwrap();
        assert_eq!(
            people["shareUrl"],
            "http://localhost:3000/review/page_fixture_3"
        );
        call(
            &store,
            &owner(),
            "pages",
            "setVisibility",
            json!({"pageId": "page_fixture_3", "visibility": "private"}),
        )
        .unwrap();
        call(
            &store,
            &owner(),
            "pages",
            "setVisibility",
            json!({"pageId": "page_fixture_3", "visibility": "people"}),
        )
        .unwrap();
        let grants = call(
            &store,
            &owner(),
            "pageReviews",
            "grants",
            json!({"pageId": "page_fixture_3"}),
        )
        .unwrap();
        assert_eq!(grants.as_array().unwrap().len(), 0);
        let removed = call(
            &store,
            &owner(),
            "pages",
            "remove",
            json!({"pageId": "page_fixture_2"}),
        )
        .unwrap();
        assert_eq!(removed["ok"], true);
        let err = call(
            &store,
            &owner(),
            "pages",
            "get",
            json!({"pageId": "page_fixture_2"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn live_sources_cap_refresh_bounds_and_rate_limit() {
        let store = Pages2Store::new_seeded();
        let read = call(
            &store,
            &owner(),
            "pages",
            "readSource",
            json!({"pageId": "page_fixture_1", "sourceId": "weather"}),
        )
        .unwrap();
        assert_eq!(read["value"]["city"], "Oslo");
        assert!(read["asOf"].as_str().is_some());
        let err = call(
            &store,
            &owner(),
            "pages",
            "readSource",
            json!({"pageId": "page_fixture_1", "sourceId": "nope"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "PAGE_SOURCE_FORBIDDEN");
        let tick = call(
            &store,
            &owner(),
            "pages",
            "followSource",
            json!({"pageId": "page_fixture_1", "sourceId": "weather"}),
        )
        .unwrap();
        assert_eq!(tick[0]["type"], "tick");
        assert_eq!(tick[0]["everySeconds"], 60);
        // Refresh clamps to 15..=86400; no declared refresh refuses the stream.
        let mk = |id: &str, refresh: Option<i64>| {
            let live = match refresh {
                Some(r) => format!(r#"{{"tool":"t.x","refreshSeconds":{r}}}"#),
                None => r#"{"tool":"t.x"}"#.to_owned(),
            };
            let source =
                format!("/* page-sources\n{{\"s\":{{\"live\":{live}}}}}\n*/\nexport default 1;");
            store.seed_page(SeedPage {
                id: id.into(),
                title: "Live".into(),
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: None,
                group_id: None,
                member_user_id: None,
                visibility: PageVisibility::Private,
                pinned_at: None,
                icon: None,
                icon_color: None,
                created_at: SEED_TIME.into(),
                updated_at: SEED_TIME.into(),
                share_token: None,
                versions: vec![SeedVersion {
                    version: 1,
                    title: "Live".into(),
                    code: source.clone(),
                    source,
                    images: BTreeMap::new(),
                    abilities: vec![],
                }],
            });
        };
        mk("page_live_lo", Some(5));
        mk("page_live_hi", Some(999_999));
        mk("page_live_none", None);
        for (id, expected) in [("page_live_lo", 15), ("page_live_hi", 86_400)] {
            let tick = call(
                &store,
                &owner(),
                "pages",
                "followSource",
                json!({"pageId": id, "sourceId": "s"}),
            )
            .unwrap();
            assert_eq!(tick[0]["everySeconds"], expected, "{id}");
        }
        let err = call(
            &store,
            &owner(),
            "pages",
            "followSource",
            json!({"pageId": "page_live_none", "sourceId": "s"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "PAGE_SOURCE_FORBIDDEN");
        // Nine live sources exceed the cap: no valid declaration.
        let entries: Vec<String> = (0..9)
            .map(|i| format!(r#""s{i}":{{"live":{{"tool":"t.x"}}}}"#))
            .collect();
        let source = format!(
            "/* page-sources\n{{{}}}\n*/\nexport default 1;",
            entries.join(",")
        );
        store.seed_page(SeedPage {
            id: "page_live_nine".into(),
            title: "Nine".into(),
            space_id: FIXTURE_SPACE.into(),
            user_id: FIXTURE_USER.into(),
            bot_id: None,
            group_id: None,
            member_user_id: None,
            visibility: PageVisibility::Private,
            pinned_at: None,
            icon: None,
            icon_color: None,
            created_at: SEED_TIME.into(),
            updated_at: SEED_TIME.into(),
            share_token: None,
            versions: vec![SeedVersion {
                version: 1,
                title: "Nine".into(),
                code: source.clone(),
                source,
                images: BTreeMap::new(),
                abilities: vec![],
            }],
        });
        let err = call(
            &store,
            &owner(),
            "pages",
            "readSource",
            json!({"pageId": "page_live_nine", "sourceId": "s0"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "PAGE_SOURCE_FORBIDDEN");
        // 61st read in the minute is rate limited.
        let mut last = Ok(json!(null));
        for _ in 0..61 {
            last = call(
                &store,
                &owner(),
                "pages",
                "readSource",
                json!({"pageId": "page_fixture_1", "sourceId": "weather"}),
            );
        }
        let err = last.unwrap_err();
        assert_eq!(err.code, "PAGE_SOURCE_RATE_LIMITED");
    }

    #[test]
    fn ask_requires_ability_and_chat() {
        let store = Pages2Store::new_seeded();
        let err = call(
            &store,
            &owner(),
            "pages",
            "ask",
            json!({"pageId": "page_fixture_2", "text": "hi", "clientNonce": "nonce-1234"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "PAGE_ASK_NOT_ALLOWED");
        assert_eq!(err.status, 403);
        let events = call(
            &store,
            &owner(),
            "pages",
            "ask",
            json!({"pageId": "page_fixture_1", "text": "hi", "clientNonce": "nonce-1234"}),
        )
        .unwrap();
        assert_eq!(events[0]["kind"], "working");
        assert_eq!(events[1]["kind"], "failed");
        let err = call(
            &store,
            &owner(),
            "pages",
            "ask",
            json!({"pageId": "page_fixture_1", "text": "", "clientNonce": "nonce-1234"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call(
            &store,
            &stranger(),
            "pages",
            "ask",
            json!({"pageId": "page_fixture_1", "text": "hi", "clientNonce": "nonce-1234"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn review_comment_lifecycle() {
        let store = Pages2Store::new_seeded();
        let page = "page_fixture_3";
        let review = call(
            &store,
            &reviewer(),
            "pageReviews",
            "get",
            json!({"pageId": page}),
        )
        .unwrap();
        assert_eq!(review["owner"], false);
        assert_eq!(review["canRequestRevision"], true);
        assert_eq!(review["title"], "Shared Plan");
        let err = call(
            &store,
            &stranger(),
            "pageReviews",
            "get",
            json!({"pageId": page}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // Comment, idempotent replay, conflicting replay, stale version.
        let body = json!({"pageId": page, "submissionId": UUID1, "version": 1, "section": "Intro", "body": "Tighten this"});
        let made = call(&store, &reviewer(), "pageReviews", "comment", body.clone()).unwrap();
        let comment_id = made["id"].as_str().unwrap().to_owned();
        let replay = call(&store, &reviewer(), "pageReviews", "comment", body).unwrap();
        assert_eq!(replay["id"].as_str().unwrap(), comment_id);
        let err = call(&store, &reviewer(), "pageReviews", "comment", json!({"pageId": page, "submissionId": UUID1, "version": 1, "section": "Intro", "body": "Different"})).unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        let err = call(&store, &reviewer(), "pageReviews", "comment", json!({"pageId": page, "submissionId": UUID2, "version": 7, "section": "Intro", "body": "Stale"})).unwrap_err();
        assert_eq!(err.message, "The page has a newer revision");
        let err = call(&store, &reviewer(), "pageReviews", "comment", json!({"pageId": page, "submissionId": "nope", "version": 1, "section": "Intro", "body": "x"})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // Resolve: author can, stranger cannot, owner can reopen.
        let err = call(
            &store,
            &stranger(),
            "pageReviews",
            "resolve",
            json!({"pageId": page, "commentId": comment_id, "resolved": true}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let done = call(
            &store,
            &reviewer(),
            "pageReviews",
            "resolve",
            json!({"pageId": page, "commentId": comment_id, "resolved": true}),
        )
        .unwrap();
        assert_eq!(done["ok"], true);
        let again = call(
            &store,
            &owner(),
            "pageReviews",
            "resolve",
            json!({"pageId": page, "commentId": comment_id, "resolved": true}),
        )
        .unwrap();
        assert_eq!(again["ok"], true);
        call(
            &store,
            &owner(),
            "pageReviews",
            "resolve",
            json!({"pageId": page, "commentId": comment_id, "resolved": false}),
        )
        .unwrap();
    }

    #[test]
    fn grants_bind_revoke_and_visibility_gate() {
        let store = Pages2Store::new_seeded();
        let grants = call(
            &store,
            &owner(),
            "pageReviews",
            "grants",
            json!({"pageId": "page_fixture_3"}),
        )
        .unwrap();
        assert_eq!(grants.as_array().unwrap().len(), 1);
        assert_eq!(grants[0]["email"], "reviewer@example.com");
        let grant_id = grants[0]["id"].as_str().unwrap().to_owned();
        // Granting on a private page conflicts; bad email is a 400.
        let err = call(
            &store,
            &owner(),
            "pageReviews",
            "grant",
            json!({"pageId": "page_fixture_2", "email": "other@example.com"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        let err = call(
            &store,
            &owner(),
            "pageReviews",
            "grant",
            json!({"pageId": "page_fixture_3", "email": "not-an-email"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // A known verified account binds and can then review.
        store.seed_user("user_newbie", "Newbie", "newbie@example.com", None);
        let made = call(
            &store,
            &owner(),
            "pageReviews",
            "grant",
            json!({"pageId": "page_fixture_3", "email": "Newbie@Example.com"}),
        )
        .unwrap();
        assert_eq!(made["email"], "newbie@example.com");
        let newbie = actor("user_newbie", "newbie@example.com");
        call(
            &store,
            &newbie,
            "pageReviews",
            "get",
            json!({"pageId": "page_fixture_3"}),
        )
        .unwrap();
        // Revoke drops access immediately; unknown grant id still ok.
        call(
            &store,
            &owner(),
            "pageReviews",
            "revoke",
            json!({"pageId": "page_fixture_3", "grantId": grant_id}),
        )
        .unwrap();
        let err = call(
            &store,
            &reviewer(),
            "pageReviews",
            "get",
            json!({"pageId": "page_fixture_3"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let ok = call(
            &store,
            &owner(),
            "pageReviews",
            "revoke",
            json!({"pageId": "page_fixture_3", "grantId": "grant_missing"}),
        )
        .unwrap();
        assert_eq!(ok["ok"], true);
        // Grants list requires the owner.
        let err = call(
            &store,
            &newbie,
            "pageReviews",
            "grants",
            json!({"pageId": "page_fixture_3"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn ask_revision_and_publish_lifecycle() {
        let store = Pages2Store::new_seeded();
        let page = "page_fixture_3";
        let made = call(&store, &reviewer(), "pageReviews", "comment", json!({"pageId": page, "submissionId": UUID1, "version": 1, "section": "Intro", "body": "Needs work"})).unwrap();
        let comment_id = made["id"].as_str().unwrap().to_owned();
        call(
            &store,
            &reviewer(),
            "pageReviews",
            "askRevision",
            json!({"pageId": page, "commentId": comment_id}),
        )
        .unwrap();
        // Second ask without retryOf is a no-op (still one request).
        call(
            &store,
            &reviewer(),
            "pageReviews",
            "askRevision",
            json!({"pageId": page, "commentId": comment_id}),
        )
        .unwrap();
        let (request_id, count) = {
            let inner = store.lock();
            assert_eq!(inner.requests.len(), 1);
            (inner.requests[0].id.clone(), 1)
        };
        assert_eq!(count, 1);
        // Publish before ready conflicts; reviewer cannot publish at all.
        let err = call(
            &store,
            &owner(),
            "pageReviews",
            "publish",
            json!({"pageId": page, "requestId": request_id}),
        )
        .unwrap_err();
        assert_eq!(err.message, "The bot draft isn't ready");
        let err = call(
            &store,
            &reviewer(),
            "pageReviews",
            "publish",
            json!({"pageId": page, "requestId": request_id}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        assert!(store.seed_revision_draft(
            &request_id,
            "draft-code",
            "export default function Page() { askBot('x'); return null; }"
        ));
        let published = call(
            &store,
            &owner(),
            "pageReviews",
            "publish",
            json!({"pageId": page, "requestId": request_id}),
        )
        .unwrap();
        assert_eq!(published["version"], 2);
        // Idempotent second publish; comment resolved; new version serves.
        let again = call(
            &store,
            &owner(),
            "pageReviews",
            "publish",
            json!({"pageId": page, "requestId": request_id}),
        )
        .unwrap();
        assert_eq!(again["version"], 2);
        let detail = call(&store, &owner(), "pages", "get", json!({"pageId": page})).unwrap();
        assert_eq!(detail["currentVersion"], 2);
        assert_eq!(detail["code"], "draft-code");
        assert_eq!(detail["abilities"], json!(["ask"]));
        let inner = store.lock();
        assert!(inner.comments[0].resolved_at.is_some());
        assert_eq!(inner.requests[0].status, "published");
    }

    #[test]
    fn reader_state_and_image() {
        let store = Pages2Store::new_seeded();
        let page = "page_fixture_3";
        call(
            &store,
            &reviewer(),
            "pageReviews",
            "saveState",
            json!({"pageId": page, "values": {"tab": "spec", "scroll": 42}}),
        )
        .unwrap();
        let review = call(
            &store,
            &reviewer(),
            "pageReviews",
            "get",
            json!({"pageId": page}),
        )
        .unwrap();
        assert_eq!(review["readerState"]["tab"], "spec");
        assert_eq!(review["readerState"]["scroll"], 42);
        let err = call(
            &store,
            &reviewer(),
            "pageReviews",
            "saveState",
            json!({"pageId": page, "values": {"__proto__": 1}}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let many: serde_json::Map<String, Value> =
            (0..101).map(|i| (format!("k{i}"), json!(i))).collect();
        let err = call(
            &store,
            &reviewer(),
            "pageReviews",
            "saveState",
            json!({"pageId": page, "values": many}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let image = call(
            &store,
            &reviewer(),
            "pageReviews",
            "image",
            json!({"pageId": page, "version": 1, "imageId": "image_fixture_1"}),
        )
        .unwrap();
        assert!(
            image["src"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        let err = call(
            &store,
            &reviewer(),
            "pageReviews",
            "image",
            json!({"pageId": page, "version": 1, "imageId": "image_missing"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = call(
            &store,
            &stranger(),
            "pageReviews",
            "image",
            json!({"pageId": page, "version": 1, "imageId": "image_fixture_1"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn page_app_install_approves_only_used_abilities() {
        let store = Pages2Store::new_seeded();
        let installed = call(
            &store,
            &owner(),
            "pageApps",
            "install",
            json!({"pageId": "page_fixture_1", "abilities": ["notify", "ask"]}),
        )
        .unwrap();
        let token = installed["token"].as_str().unwrap();
        assert!(token.starts_with("rkpa_") && token.len() == 48, "{token}");
        assert_eq!(installed["title"], "Weekly Report");
        assert_eq!(installed["iconColor"], "blue");
        {
            let inner = store.lock();
            assert_eq!(inner.apps.len(), 1);
            assert_eq!(inner.apps[0].abilities, vec![PageAbility::Ask]);
            assert!(!inner.apps[0].token_hash.contains(token));
        }
        let err = call(
            &store,
            &owner(),
            "pageApps",
            "install",
            json!({"pageId": "page_fixture_1", "abilities": ["ask", "ask"]}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call(
            &store,
            &stranger(),
            "pageApps",
            "install",
            json!({"pageId": "page_fixture_1", "abilities": []}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[tokio::test]
    async fn router_envelope_and_stream_frames() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let app = router();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/pages/list")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["json"]["items"].as_array().unwrap().len(), 3);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/pages/ask")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"pageId":"page_fixture_1","text":"hi","clientNonce":"nonce-1234"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            text.contains(r#"data: {"json":{"kind":"working"}}"#),
            "{text}"
        );
        assert!(text.contains("couldn't answer"), "{text}");
    }

    /// A12 (qa-comparison): publishing a bot draft derives the stored
    /// version's abilities from its source (TS `pageAbilities` in
    /// packages/page-kit/src/validate.ts: `askBot` -> ask, `notify` ->
    /// notify, a `rakazo/page` star import -> all, in ask/notify order).
    /// Drives the real comment -> askRevision -> seed draft -> publish ->
    /// get lifecycle; the sandboxed Sucrase compile itself is not ported.
    #[test]
    fn publish_derives_abilities_from_draft_source() {
        let store = Pages2Store::new_seeded();
        let page = "page_fixture_3";
        let mut version = 1_i64;
        let mut publish_one = |n: u64, draft_source: &str, expected: Value| {
            let submission = format!("11111111-2222-4333-8444-55555555555{n}");
            let made = call(
                &store,
                &reviewer(),
                "pageReviews",
                "comment",
                json!({"pageId": page, "submissionId": submission, "version": version, "section": "Intro", "body": "Needs work"}),
            )
            .unwrap();
            let comment_id = made["id"].as_str().unwrap().to_owned();
            call(
                &store,
                &reviewer(),
                "pageReviews",
                "askRevision",
                json!({"pageId": page, "commentId": comment_id}),
            )
            .unwrap();
            let request_id = {
                let inner = store.lock();
                inner
                    .requests
                    .iter()
                    .rev()
                    .find(|r| r.comment_id == comment_id)
                    .expect("revision request created")
                    .id
                    .clone()
            };
            assert!(store.seed_revision_draft(&request_id, "draft-code", draft_source));
            let published = call(
                &store,
                &owner(),
                "pageReviews",
                "publish",
                json!({"pageId": page, "requestId": request_id}),
            )
            .unwrap();
            version += 1;
            assert_eq!(published["version"], version);
            let detail = call(&store, &owner(), "pages", "get", json!({"pageId": page})).unwrap();
            assert_eq!(detail["code"], "draft-code");
            assert_eq!(detail["abilities"], expected, "source: {draft_source}");
        };
        publish_one(
            7,
            "export default function Page() { notify('done'); return null; }",
            json!(["notify"]),
        );
        // Textual order is notify-then-ask; stored order stays ask, notify.
        publish_one(
            8,
            "export default function Page() { notify('done'); askBot('hi'); return null; }",
            json!(["ask", "notify"]),
        );
        publish_one(
            9,
            "import * as Kit from \"rakazo/page\";\nexport default function Page() { return null; }",
            json!(["ask", "notify"]),
        );
    }

    /// A12: ability helpers match as whole identifiers only (TS counts
    /// `TokenType.name` tokens equal to the helper name; `askBotExtra`
    /// or `$askBot` is a different name, `obj.askBot` is the same name).
    #[test]
    fn derive_abilities_matches_whole_identifiers_only() {
        assert_eq!(
            derive_abilities("const askBotExtra = 1; const myaskBot = 2; notify_();"),
            Vec::<PageAbility>::new()
        );
        assert_eq!(derive_abilities("$askBot();"), Vec::<PageAbility>::new());
        assert_eq!(derive_abilities("kit.askBot();"), vec![PageAbility::Ask]);
        assert_eq!(
            derive_abilities("notify(); askBot();"),
            vec![PageAbility::Ask, PageAbility::Notify]
        );
    }

    /// A12: `pageLiveBindings` edges through the real followSource path
    /// (TS packages/page-kit/src/compile.ts): a BOM-prefixed pragma is
    /// read, while invalid JSON, a non-object declaration, an empty
    /// tool, and over-limit args all read as "no valid declaration".
    #[test]
    fn live_binding_pragma_edges() {
        let store = Pages2Store::new_seeded();
        let mk = |id: &str, source: String| {
            store.seed_page(SeedPage {
                id: id.into(),
                title: "Live".into(),
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: None,
                group_id: None,
                member_user_id: None,
                visibility: PageVisibility::Private,
                pinned_at: None,
                icon: None,
                icon_color: None,
                created_at: SEED_TIME.into(),
                updated_at: SEED_TIME.into(),
                share_token: None,
                versions: vec![SeedVersion {
                    version: 1,
                    title: "Live".into(),
                    code: source.clone(),
                    source,
                    images: BTreeMap::new(),
                    abilities: vec![],
                }],
            });
        };
        let follow = |id: &str| {
            call(
                &store,
                &owner(),
                "pages",
                "followSource",
                json!({"pageId": id, "sourceId": "s"}),
            )
        };
        mk(
            "page_live_bom",
            "\u{feff}/* page-sources\n{\"s\":{\"live\":{\"tool\":\"t.x\",\"refreshSeconds\":30}}}\n*/\nexport default 1;"
                .to_owned(),
        );
        let tick = follow("page_live_bom").unwrap();
        assert_eq!(tick[0]["everySeconds"], 30);
        for (id, source) in [
            (
                "page_live_badjson",
                "/* page-sources\n{not json}\n*/\nexport default 1;",
            ),
            (
                "page_live_array",
                "/* page-sources\n[1,2]\n*/\nexport default 1;",
            ),
            (
                "page_live_notool",
                "/* page-sources\n{\"s\":{\"live\":{\"tool\":\"  \"}}}\n*/\nexport default 1;",
            ),
        ] {
            mk(id, source.to_owned());
            let err = follow(id).unwrap_err();
            assert_eq!(err.code, "PAGE_SOURCE_FORBIDDEN", "{id}");
        }
        let blob = "x".repeat(PAGE_LIVE_ARGS_MAX_BYTES);
        mk(
            "page_live_bigargs",
            format!(
                "/* page-sources\n{{\"s\":{{\"live\":{{\"tool\":\"t.x\",\"args\":{{\"blob\":\"{blob}\"}}}}}}}}\n*/\nexport default 1;"
            ),
        );
        let err = follow("page_live_bigargs").unwrap_err();
        assert_eq!(err.code, "PAGE_SOURCE_FORBIDDEN");
    }
}
