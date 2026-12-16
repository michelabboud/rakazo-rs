//! ACC-2 gated PG acceptance for the worker side: retention
//! pruning (P1, P2), forwarding batches, settle window, backoff
//! and single-forwarder locking (F1-F5). The receiver is a local
//! listener answering scripted statuses.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use rakazo_worker::audit_log::{AuditLogConfig, AuditLogWorker};

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn at(days_ago: i64, secs: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
        - chrono::Duration::days(days_ago)
        + chrono::Duration::seconds(secs)
}

fn naive(at: DateTime<Utc>) -> NaiveDateTime {
    at.naive_utc()
}

async fn seed_org(pool: &PgPool) {
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt")
           VALUES ('org-w-audit', 'org-w-audit', 'W', now()) ON CONFLICT DO NOTHING"#,
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_event(pool: &PgPool, id: &str, created_at: NaiveDateTime) {
    sqlx::query(
        r#"INSERT INTO audit_events
             (id, "organizationId", "actorType", action, outcome, metadata, "createdAt")
           VALUES ($1, 'org-w-audit', 'user', 'tool.call', 'success', '{}'::jsonb, $2)"#,
    )
    .bind(id)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_security(pool: &PgPool, id: &str, created_at: NaiveDateTime) {
    sqlx::query(
        r#"INSERT INTO security_events (id, type, "createdAt") VALUES ($1, 'credential.changed', $2)"#,
    )
    .bind(id)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
}

async fn exists(pool: &PgPool, table: &str, id: &str) -> bool {
    let sql = format!("SELECT count(*) FROM {table} WHERE id = $1");
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    count == 1
}

fn defaults() -> AuditLogConfig {
    AuditLogConfig::parse_with(&|_| None).unwrap()
}

fn webhook_config(url: String) -> AuditLogConfig {
    AuditLogConfig {
        webhook: Some(rakazo_worker::audit_log::Webhook {
            url,
            authorization: Some("Bearer test-token".to_owned()),
        }),
        ..defaults()
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

/// Scripted receiver: answers statuses from the queue (default
/// 200), records each request body and head.
#[derive(Clone, Default)]
struct Receiver {
    statuses: Arc<Mutex<VecDeque<u16>>>,
    bodies: Arc<Mutex<Vec<String>>>,
    heads: Arc<Mutex<Vec<String>>>,
}

impl Receiver {
    fn respond_next(&self, status: u16) {
        self.statuses.lock().unwrap().push_back(status);
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }

    fn take_bodies(&self) -> Vec<String> {
        std::mem::take(&mut *self.bodies.lock().unwrap())
    }
}

async fn serve_receiver(receiver: Receiver) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let receiver = receiver.clone();
            tokio::spawn(async move {
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 8192];
                let head_end;
                let content_length: usize;
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = find(&buf, b"\r\n\r\n") {
                        head_end = pos + 4;
                        let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
                        content_length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        receiver.heads.lock().unwrap().push(head);
                        break;
                    }
                }
                while buf.len() < head_end + content_length {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = String::from_utf8_lossy(&buf[head_end..]).into_owned();
                receiver.bodies.lock().unwrap().push(body);
                let status = receiver.statuses.lock().unwrap().pop_front().unwrap_or(200);
                let reason = match status {
                    200 => "OK",
                    302 => "Found",
                    500 => "Internal Server Error",
                    _ => "Status",
                };
                let mut response = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n"
                );
                if status == 302 {
                    response.push_str("location: http://127.0.0.1/elsewhere\r\n");
                }
                response.push_str("\r\n");
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/hook")
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn body_ids(body: &str) -> Vec<String> {
    body.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let value: Value = serde_json::from_str(line).unwrap();
            value["id"].as_str().unwrap().to_owned()
        })
        .collect()
}

async fn forward_state(pool: &PgPool) -> (Option<String>, i32, Option<NaiveDateTime>) {
    sqlx::query_as(
        r#"SELECT "lastEventId", failures, "nextAttemptAt"
           FROM audit_event_forwarding WHERE id = 'default'"#,
    )
    .fetch_optional(pool)
    .await
    .unwrap()
    .unwrap_or_default()
}

/// Acceptance 7 (P1, P2): rows past each retention are pruned at
/// the first tick, a second tick within the hour deletes nothing,
/// and bad settings refuse with the TS texts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_audit_prune_and_settings() {
    let _ = test_url();
    pg_test_schema::with_schema(async |pool| {
        seed_org(&pool).await;
        let now = at(0, 0);
        seed_event(&pool, "old-audit", naive(now - chrono::Duration::days(366))).await;
        seed_event(
            &pool,
            "edge-audit",
            naive(now - chrono::Duration::days(364)),
        )
        .await;
        seed_security(&pool, "old-sec", naive(now - chrono::Duration::days(91))).await;
        seed_security(&pool, "edge-sec", naive(now - chrono::Duration::days(89))).await;
        let http = http_client();
        let mut worker = AuditLogWorker::new(defaults());
        worker.tick(&pool, &http, now).await;
        assert!(
            !exists(&pool, "audit_events", "old-audit").await,
            "365d row pruned"
        );
        assert!(exists(&pool, "audit_events", "edge-audit").await);
        assert!(
            !exists(&pool, "security_events", "old-sec").await,
            "90d row pruned"
        );
        assert!(exists(&pool, "security_events", "edge-sec").await);
        seed_event(
            &pool,
            "old-audit-2",
            naive(now - chrono::Duration::days(400)),
        )
        .await;
        worker
            .tick(&pool, &http, now + chrono::Duration::seconds(60))
            .await;
        assert!(
            exists(&pool, "audit_events", "old-audit-2").await,
            "hourly gate holds"
        );
        worker
            .tick(&pool, &http, now + chrono::Duration::seconds(3601))
            .await;
        assert!(
            !exists(&pool, "audit_events", "old-audit-2").await,
            "pruned after the hour"
        );
        let err = AuditLogConfig::parse_with(&|name| {
            (name == "SECURITY_EVENT_RETENTION_DAYS").then(|| "0".to_owned())
        })
        .unwrap_err();
        assert_eq!(
            err,
            "SECURITY_EVENT_RETENTION_DAYS must be a whole number of days from 1 to 36500"
        );
        let err = AuditLogConfig::parse_with(&|name| {
            (name == "AUDIT_LOG_WEBHOOK_URL").then(|| "http://hooks.example.com/x".to_owned())
        })
        .unwrap_err();
        assert_eq!(err, "AUDIT_LOG_WEBHOOK_URL must be an https URL");
    })
    .await;
}

/// Acceptance 8 (F2-F4): 1,200 settled events arrive as 500/500/200,
/// a 30 s-old event is not sent, a 500 keeps the cursor with about
/// 30 s of backoff and then delivers, and a redirect fails.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_audit_forwarding() {
    let _ = test_url();
    pg_test_schema::with_schema(async |pool| {
        seed_org(&pool).await;
        let now = at(0, 0);
        let base = now - chrono::Duration::seconds(7200);
        for index in 0..1200 {
            seed_event(
                &pool,
                &format!("fwd-{index:04}"),
                naive(base + chrono::Duration::seconds(index * 5)),
            )
            .await;
        }
        seed_event(
            &pool,
            "fwd-fresh",
            naive(now - chrono::Duration::seconds(30)),
        )
        .await;
        let receiver = Receiver::default();
        let url = serve_receiver(receiver.clone()).await;
        let http = http_client();
        let mut worker = AuditLogWorker::new(webhook_config(url.clone()));
        worker.tick(&pool, &http, now).await;
        let bodies = receiver.take_bodies();
        let counts: Vec<usize> = bodies.iter().map(|b| body_ids(b).len()).collect();
        assert_eq!(counts, vec![500, 500, 200]);
        assert!(
            bodies.iter().all(|b| b.ends_with('\n')),
            "final newline per batch"
        );
        assert!(
            receiver.heads()[0]
                .to_lowercase()
                .contains("content-type: application/x-ndjson"),
            "ndjson content type"
        );
        assert!(
            receiver.heads()[0].contains("Bearer test-token"),
            "authorization header sent"
        );
        let all_ids: Vec<String> = bodies.iter().flat_map(|b| body_ids(b)).collect();
        assert!(
            !all_ids.iter().any(|id| id == "fwd-fresh"),
            "30 s-old event withheld"
        );
        assert_eq!(all_ids[0], "fwd-0000", "oldest first");
        assert_eq!(all_ids[1199], "fwd-1199");
        let (last, failures, next) = forward_state(&pool).await;
        assert_eq!(last.as_deref(), Some("fwd-1199"));
        assert_eq!(failures, 0);
        assert!(next.is_none());
        // A receiver failure keeps the cursor and backs off ~30 s.
        for index in 0..3 {
            seed_event(
                &pool,
                &format!("fwd-new-{index}"),
                naive(now - chrono::Duration::seconds(90 + index)),
            )
            .await;
        }
        receiver.respond_next(500);
        worker.tick(&pool, &http, now).await;
        assert_eq!(receiver.bodies().len(), 1, "one failed post");
        let (last, failures, next) = forward_state(&pool).await;
        assert_eq!(last.as_deref(), Some("fwd-1199"), "cursor kept");
        assert_eq!(failures, 1);
        let next = next.expect("next attempt scheduled");
        let delay = (next - naive(now)).num_seconds();
        assert!(
            (29..=31).contains(&delay),
            "backoff about 30 s, got {delay}"
        );
        worker
            .tick(&pool, &http, now + chrono::Duration::seconds(10))
            .await;
        assert_eq!(receiver.bodies().len(), 1, "backoff window sends nothing");
        receiver.take_bodies();
        worker
            .tick(&pool, &http, now + chrono::Duration::seconds(31))
            .await;
        let bodies = receiver.take_bodies();
        assert_eq!(bodies.len(), 1);
        // The 30 s-old event has settled by now, so it rides along.
        assert_eq!(body_ids(&bodies[0]).len(), 4, "delivered after backoff");
        let (last, failures, next) = forward_state(&pool).await;
        assert_eq!(last.as_deref(), Some("fwd-fresh"));
        assert_eq!(failures, 0);
        assert!(next.is_none());
        // A redirect is a failure, not a follow.
        seed_event(
            &pool,
            "fwd-redir",
            naive(now - chrono::Duration::seconds(29)),
        )
        .await;
        receiver.respond_next(302);
        worker
            .tick(&pool, &http, now + chrono::Duration::seconds(32))
            .await;
        let (last, failures, _) = forward_state(&pool).await;
        assert_eq!(
            last.as_deref(),
            Some("fwd-fresh"),
            "redirect kept the cursor"
        );
        assert_eq!(failures, 1);
    })
    .await;
}

/// Acceptance 9 (F-lock): two ticks at once deliver every event
/// exactly once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_audit_forwarding_single_flight() {
    let _ = test_url();
    pg_test_schema::with_schema(async |pool| {
        seed_org(&pool).await;
        let now = at(0, 0);
        for index in 0..600 {
            seed_event(
                &pool,
                &format!("once-{index:04}"),
                naive(now - chrono::Duration::seconds(3600 - index)),
            )
            .await;
        }
        let receiver = Receiver::default();
        let url = serve_receiver(receiver.clone()).await;
        let http = http_client();
        let mut first = AuditLogWorker::new(webhook_config(url.clone()));
        let mut second = AuditLogWorker::new(webhook_config(url));
        let (r1, r2) = tokio::join!(
            first.tick(&pool, &http, now),
            second.tick(&pool, &http, now),
        );
        let _ = (r1, r2);
        let bodies = receiver.take_bodies();
        let mut ids: Vec<String> = bodies.iter().flat_map(|b| body_ids(b)).collect();
        ids.sort();
        ids.dedup();
        let total: usize = bodies.iter().map(|b| body_ids(b).len()).sum();
        assert_eq!(total, 600, "every event delivered");
        assert_eq!(ids.len(), 600, "each exactly once");
    })
    .await;
}
