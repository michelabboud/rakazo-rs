//! BIL-5 unit cases for the plan-limits reader and
//! provider parsers, ported from TS
//! `plan-limits.test.ts` titles. The acceptance suite
//! over Postgres is `pg_plan_limits_acceptance.rs`.

use std::collections::VecDeque as StdVecDeque;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};

use rakazo_adapters::object_storage::BoxFuture;
use rakazo_adapters::plan_limits::{
    PlanCredential, PlanLimitsHttp, PlanLimitsReader, PlanLimitsReading,
    oauth_credential_account_id, parse_chatgpt_plan_limits, parse_claude_plan_limits,
};
use rakazo_contracts::billing::{PlanLimitPeriod, PlanLimitWindow, PlanLimitsStatus};

fn now_ms() -> i64 {
    let ts: jiff::Timestamp = "2026-11-10T12:00:00Z".parse().unwrap();
    ts.as_millisecond()
}

fn credential(expires_ms: f64) -> PlanCredential {
    PlanCredential {
        access: "access-token".to_owned(),
        expires_ms,
        fields: vec![
            ("type".to_owned(), json!("oauth")),
            ("access".to_owned(), json!("access-token")),
            ("refresh".to_owned(), json!("refresh-token")),
        ],
    }
}

fn claude_body() -> Value {
    json!({
        "five_hour": { "utilization": 42, "resets_at": "2026-11-10T15:00:00Z" },
        "seven_day": { "utilization": 12.5, "resets_at": "2026-11-14T00:00:00Z" },
        "seven_day_opus": { "utilization": 90, "resets_at": "2026-11-14T00:00:00Z" }
    })
}

type RecordedCall = (String, Vec<(String, String)>);

struct FakeHttp {
    calls: StdMutex<Vec<RecordedCall>>,
    script: StdMutex<StdVecDeque<Option<Value>>>,
    delay_ms: u64,
}

impl FakeHttp {
    fn new(script: Vec<Option<Value>>) -> Arc<Self> {
        Arc::new(Self {
            calls: StdMutex::new(Vec::new()),
            script: StdMutex::new(script.into()),
            delay_ms: 0,
        })
    }

    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl PlanLimitsHttp for FakeHttp {
    fn get_json<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
    ) -> BoxFuture<'a, Option<Value>> {
        self.calls
            .lock()
            .unwrap()
            .push((url.to_owned(), headers.to_vec()));
        Box::pin(async move {
            if self.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            }
            self.script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Some(claude_body()))
        })
    }
}

fn reader(http: Arc<FakeHttp>, clock: Arc<StdMutex<i64>>) -> PlanLimitsReader {
    PlanLimitsReader::new(http).with_clock(Arc::new(move || *clock.lock().unwrap()))
}

#[test]
fn claude_parser_reads_shared_windows_only() {
    let windows = parse_claude_plan_limits(&claude_body()).unwrap();
    assert_eq!(
        windows,
        vec![
            PlanLimitWindow {
                period: PlanLimitPeriod::Session,
                used_percent: 42.0,
                resets_at: Some("2026-11-10T15:00:00.000Z".to_owned()),
            },
            PlanLimitWindow {
                period: PlanLimitPeriod::Week,
                used_percent: 12.5,
                resets_at: Some("2026-11-14T00:00:00.000Z".to_owned()),
            },
        ]
    );
    let sparse = parse_claude_plan_limits(
        &json!({ "five_hour": { "utilization": 3, "resets_at": null }, "seven_day": null }),
    )
    .unwrap();
    assert_eq!(sparse.len(), 1);
    assert_eq!(sparse[0].resets_at, None);
}

#[test]
fn claude_parser_rejects_negative_utilization() {
    assert!(
        parse_claude_plan_limits(&json!({ "five_hour": { "utilization": -1, "resets_at": null } }))
            .is_none()
    );
}

#[test]
fn chatgpt_parser_names_by_length_and_clamps() {
    let windows = parse_chatgpt_plan_limits(
        &json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 7,
                    "limit_window_seconds": 18_000,
                    "reset_at": 1_794_326_400
                },
                "secondary_window": {
                    "used_percent": 120,
                    "limit_window_seconds": 604_800,
                    "reset_at": null
                }
            }
        }),
        now_ms(),
    )
    .unwrap();
    assert_eq!(windows[0].period, PlanLimitPeriod::Session);
    assert_eq!(windows[0].used_percent, 7.0);
    assert_eq!(
        windows[0].resets_at.as_deref(),
        Some("2026-11-10T16:00:00.000Z")
    );
    assert_eq!(windows[1].period, PlanLimitPeriod::Week);
    assert_eq!(windows[1].used_percent, 100.0);
    assert_eq!(windows[1].resets_at, None);
}

#[test]
fn chatgpt_parser_fallback_reset_and_dedupe() {
    let windows = parse_chatgpt_plan_limits(
        &json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 20,
                    "limit_window_seconds": 18_000,
                    "reset_at": null,
                    "reset_after_seconds": 3_600
                },
                "secondary_window": {
                    "used_percent": 55,
                    "limit_window_seconds": 18_000,
                    "reset_after_seconds": 7_200
                }
            }
        }),
        now_ms(),
    )
    .unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].used_percent, 55.0);
    assert_eq!(
        windows[0].resets_at.as_deref(),
        Some("2026-11-10T14:00:00.000Z")
    );
}

#[test]
fn chatgpt_parser_rejects_missing_rate_limit_and_huge_reset() {
    assert!(parse_chatgpt_plan_limits(&json!({}), now_ms()).is_none());
    let windows = parse_chatgpt_plan_limits(
        &json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 15,
                    "limit_window_seconds": 18_000,
                    "reset_at": null,
                    "reset_after_seconds": 1e20
                }
            }
        }),
        now_ms(),
    )
    .unwrap();
    assert_eq!(windows[0].used_percent, 15.0);
    assert_eq!(windows[0].resets_at, None);
}

#[tokio::test]
async fn reader_reuses_recent_reading() {
    let start = now_ms();
    let clock = Arc::new(StdMutex::new(start));
    let http = FakeHttp::new(vec![Some(claude_body())]);
    let reader = reader(http.clone(), clock.clone());
    let cred = credential((start + 3_600_000) as f64);
    let first = reader
        .read_snapshot("k", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(first.status, PlanLimitsStatus::Ok);
    assert_eq!(
        first.fetched_at.as_deref(),
        Some("2026-11-10T12:00:00.000Z")
    );
    *clock.lock().unwrap() += 30_000;
    let again = reader
        .read_snapshot("k", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(http.count(), 1);
    assert_eq!(again.windows[0].used_percent, 42.0);
    let (url, headers) = &http.calls.lock().unwrap()[0];
    assert_eq!(url, "https://api.anthropic.com/api/oauth/usage");
    assert!(
        headers
            .iter()
            .any(|(n, v)| n == "authorization" && v == "Bearer access-token")
    );
    assert!(
        headers
            .iter()
            .any(|(n, v)| n == "anthropic-beta" && v == "oauth-2025-04-20")
    );
}

#[tokio::test]
async fn reader_marks_stale_on_failure_then_drops() {
    let start = now_ms();
    let clock = Arc::new(StdMutex::new(start));
    let http = FakeHttp::new(vec![Some(claude_body()), None, None]);
    let reader = reader(http.clone(), clock.clone());
    let cred = credential((start + 3_600_000) as f64);
    let first = reader
        .read_snapshot("k", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(first.status, PlanLimitsStatus::Ok);
    *clock.lock().unwrap() += 120_000;
    let stale = reader
        .read_snapshot("k", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(stale.status, PlanLimitsStatus::Stale);
    assert_eq!(
        stale.fetched_at.as_deref(),
        Some("2026-11-10T12:00:00.000Z")
    );
    assert_eq!(stale.windows.len(), 2);
    assert_eq!(http.count(), 2);
    *clock.lock().unwrap() += 30 * 60_000;
    let expired = reader
        .read_snapshot("k", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(expired, PlanLimitsReading::unavailable());
}

#[tokio::test]
async fn reader_failure_cooldown_and_refresh_window() {
    let start = now_ms();
    let clock = Arc::new(StdMutex::new(start));
    let http = FakeHttp::new(vec![
        None,
        Some(claude_body()),
        Some(json!({
            "five_hour": { "utilization": 60, "resets_at": "2026-11-10T15:00:00Z" }
        })),
        None,
    ]);
    let reader = reader(http.clone(), clock.clone());
    let cred = credential((start + 3_600_000) as f64);
    let first = reader
        .read_snapshot("k", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(first, PlanLimitsReading::unavailable());
    *clock.lock().unwrap() += 5_000;
    assert_eq!(
        reader
            .read_snapshot("k", "anthropic", Some(&cred), false)
            .await
            .unwrap(),
        PlanLimitsReading::unavailable()
    );
    assert_eq!(http.count(), 1);
    *clock.lock().unwrap() += 15_000;
    let fresh = reader
        .read_snapshot("k", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(fresh.status, PlanLimitsStatus::Ok);
    assert_eq!(http.count(), 2);
    *clock.lock().unwrap() += 5_000;
    assert_eq!(
        reader
            .read_snapshot("k", "anthropic", Some(&cred), true)
            .await
            .unwrap(),
        fresh
    );
    assert_eq!(http.count(), 2);
    *clock.lock().unwrap() += 15_000;
    let refreshed = reader
        .read_snapshot("k", "anthropic", Some(&cred), true)
        .await
        .unwrap();
    assert_eq!(refreshed.windows[0].used_percent, 60.0);
    assert_eq!(http.count(), 3);
    *clock.lock().unwrap() += 15_000;
    let failed = reader
        .read_snapshot("k", "anthropic", Some(&cred), true)
        .await
        .unwrap();
    assert_eq!(failed.status, PlanLimitsStatus::Stale);
    *clock.lock().unwrap() += 5_000;
    let during = reader
        .read_snapshot("k", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(during.status, PlanLimitsStatus::Stale);
}

#[tokio::test]
async fn reader_skips_unknown_provider_and_expired_token() {
    let start = now_ms();
    let clock = Arc::new(StdMutex::new(start));
    let http = FakeHttp::new(vec![]);
    let reader = reader(http.clone(), clock);
    let cred = credential((start + 3_600_000) as f64);
    assert!(
        reader
            .read_snapshot("a", "openrouter", Some(&cred), false)
            .await
            .is_none()
    );
    let expired = credential((start - 1) as f64);
    let reading = reader
        .read_snapshot("b", "anthropic", Some(&expired), false)
        .await
        .unwrap();
    assert_eq!(reading, PlanLimitsReading::unavailable());
    let missing = reader
        .read_snapshot("c", "anthropic", None, false)
        .await
        .unwrap();
    assert_eq!(missing, PlanLimitsReading::unavailable());
    assert_eq!(http.count(), 0);
}

#[tokio::test]
async fn chatgpt_reader_needs_the_account_id() {
    let start = now_ms();
    let clock = Arc::new(StdMutex::new(start));
    let body = json!({
        "rate_limit": {
            "primary_window": { "used_percent": 5, "limit_window_seconds": 18_000 }
        }
    });
    let http = FakeHttp::new(vec![Some(body)]);
    let reader = reader(http.clone(), clock);
    let cred = credential((start + 3_600_000) as f64);
    let reading = reader
        .read_snapshot("a", "openai-codex", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(reading, PlanLimitsReading::unavailable());
    assert_eq!(http.count(), 0);

    let mut signed_in = cred.clone();
    signed_in
        .fields
        .push(("accountId".to_owned(), json!("acct-1")));
    let reading = reader
        .read_snapshot("b", "openai-codex", Some(&signed_in), false)
        .await
        .unwrap();
    assert_eq!(reading.windows.len(), 1);
    assert_eq!(reading.windows[0].used_percent, 5.0);
    let (url, headers) = &http.calls.lock().unwrap()[0];
    assert_eq!(url, "https://chatgpt.com/backend-api/wham/usage");
    assert!(
        headers
            .iter()
            .any(|(n, v)| n == "chatgpt-account-id" && v == "acct-1")
    );
    assert!(
        headers
            .iter()
            .any(|(n, v)| n == "originator" && v == "rakazo")
    );
}

#[test]
fn chatgpt_account_id_falls_back_to_jwt_claims() {
    let payload = json!({
        "https://api.openai.com/auth": { "chatgpt_account_id": "acct-ns" },
        "chatgpt_account_id": "acct-top"
    });
    let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&payload).unwrap());
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
    let mut cred = credential(0.0);
    cred.access = format!("{header}.{enc}.sig");
    assert_eq!(
        oauth_credential_account_id(&cred).as_deref(),
        Some("acct-ns")
    );
    let payload = json!({ "chatgpt_account_id": "acct-top" });
    let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&payload).unwrap());
    cred.access = format!("{header}.{enc}.sig");
    assert_eq!(
        oauth_credential_account_id(&cred).as_deref(),
        Some("acct-top")
    );
    cred.access = "not-a-jwt".to_owned();
    assert_eq!(oauth_credential_account_id(&cred), None);
}

#[tokio::test]
async fn reader_shares_one_call_between_concurrent_requests() {
    let start = now_ms();
    let clock = Arc::new(StdMutex::new(start));
    let http = Arc::new(FakeHttp {
        calls: StdMutex::new(Vec::new()),
        script: StdMutex::new(StdVecDeque::from(vec![Some(claude_body())])),
        delay_ms: 50,
    });
    let reader = Arc::new(reader(http.clone(), clock));
    let cred = credential((start + 3_600_000) as f64);
    let (a, b) = tokio::join!(
        reader.read_snapshot("k", "anthropic", Some(&cred), false),
        reader.read_snapshot("k", "anthropic", Some(&cred), false),
    );
    assert_eq!(a, b);
    assert_eq!(http.count(), 1);
}

#[tokio::test]
async fn reader_cache_evicts_oldest_past_512() {
    let start = now_ms();
    let clock = Arc::new(StdMutex::new(start));
    let http = FakeHttp::new(vec![]);
    let reader = reader(http.clone(), clock);
    let cred = credential((start + 3_600_000) as f64);
    for index in 0..513 {
        reader
            .read_snapshot(&format!("k{index}"), "anthropic", Some(&cred), false)
            .await
            .unwrap();
    }
    assert_eq!(http.count(), 513);
    reader
        .read_snapshot("k512", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(http.count(), 513);
    reader
        .read_snapshot("k0", "anthropic", Some(&cred), false)
        .await
        .unwrap();
    assert_eq!(http.count(), 514);
}
