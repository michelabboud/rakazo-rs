//! ACC-22 gated PG acceptance: the `email.lifecycle`
//! worker handler (W1-W7) — the credit-before-claim retry
//! safety, the wanted gates, the 24 h gap requeue keeping
//! its successor past the ack, and the claim staying after
//! a provider failure. The grant is a fake at the BIL-2
//! seam (its real entry assertions are BIL-2's); the
//! scheduler half is in the API suite.
//!
//! Plan tests 1-8 and 12 (test 1's due times ride the
//! scheduler enqueue asserted in the API suite).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use rakazo_adapters::EmulatorEmail;
use rakazo_contracts::account::LifecycleEmailKind;
use rakazo_db::{ClaimedJob, PgJobQueue};
use rakazo_worker::dispatch::{HandlerOutcome, JobContext, JobHandler};
use rakazo_worker::lifecycle_mail::{
    GrantModelCredit, LifecycleDeps, ModelCreditGrant, lifecycle_mail_handler,
};
use rakazo_worker::queue::WorkerQueue;

#[derive(Clone, Copy)]
enum GrantMode {
    Normal,
    Ineligible,
    Fail,
    /// Records the effective grant, then stalls: the test
    /// aborts the attempt inside the stall (plan test 3).
    SlowFirst,
}

struct FakeGrant {
    mode: GrantMode,
    entered: Arc<AtomicUsize>,
    effective: Arc<AtomicUsize>,
}

impl FakeGrant {
    fn new(mode: GrantMode) -> Self {
        Self {
            mode,
            entered: Arc::new(AtomicUsize::new(0)),
            effective: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl GrantModelCredit for FakeGrant {
    fn grant<'a>(
        &'a self,
        _organization_id: &'a str,
        _owner_user_id: &'a str,
    ) -> BoxFuture<'a, Result<ModelCreditGrant, String>> {
        Box::pin(async move {
            self.entered.fetch_add(1, Ordering::SeqCst);
            match self.mode {
                GrantMode::Ineligible => Ok(ModelCreditGrant::Ineligible),
                GrantMode::Fail => Err("grant unavailable".to_string()),
                GrantMode::Normal | GrantMode::SlowFirst => {
                    if self.effective.swap(1, Ordering::SeqCst) == 0 {
                        if matches!(self.mode, GrantMode::SlowFirst) {
                            tokio::time::sleep(Duration::from_millis(400)).await;
                        }
                        Ok(ModelCreditGrant::Granted)
                    } else {
                        Ok(ModelCreditGrant::AlreadyGranted)
                    }
                }
            }
        })
    }
}

async fn pool() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    PgJobQueue::new(pool.clone())
        .migrate()
        .await
        .expect("jobs schema");
    pool
}

fn tag() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

#[derive(Clone)]
struct Opts {
    status: &'static str,
    mode: Option<&'static str>,
    balance: i64,
    role: &'static str,
    verified: bool,
    opt_out: bool,
    deactivated: bool,
    space_deleting: bool,
    connection: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            status: "active",
            mode: Some("byok"),
            balance: 0,
            role: "owner",
            verified: true,
            opt_out: false,
            deactivated: false,
            space_deleting: false,
            connection: false,
        }
    }
}

struct Fixture {
    org: String,
    user: String,
    email: String,
}

async fn setup(pool: &PgPool, name: &str, opts: &Opts) -> Fixture {
    let run = tag();
    let org = format!("org-lc-{name}-{run}");
    let user = format!("user-lc-{name}-{run}");
    let email = format!("{user}@example.test");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1, $1, 'LC Org', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO billing_accounts
             ("organizationId", "customerId", status, "creditAmountCents", "updatedAt")
           VALUES ($1, $2, $3, NULL, now()) ON CONFLICT ("organizationId") DO NOTHING"#,
    )
    .bind(&org)
    .bind(format!("cus-{org}"))
    .bind(opts.status)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO model_credit_accounts
             ("organizationId", mode, "balanceMicros", "updatedAt")
           VALUES ($1, $2, $3, now()) ON CONFLICT ("organizationId") DO NOTHING"#,
    )
    .bind(&org)
    .bind(opts.mode)
    .bind(opts.balance)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user"
             ("id", "name", "email", "emailVerified", timezone,
              "marketingEmailOptOutAt", "deactivatedAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'UTC',
                   CASE WHEN $5 THEN now() END,
                   CASE WHEN $6 THEN now() END,
                   now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind("Lifecycle User")
    .bind(&email)
    .bind(opts.verified)
    .bind(opts.opt_out)
    .bind(opts.deactivated)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("member-lc-{name}-{run}"))
    .bind(&org)
    .bind(&user)
    .bind(opts.role)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "deletingAt")
           VALUES ($1, $2, 'Default', true, CASE WHEN $3 THEN now() END)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("space-lc-{name}-{run}"))
    .bind(&org)
    .bind(opts.space_deleting)
    .execute(pool)
    .await
    .unwrap();
    if opts.connection {
        sqlx::query(
            r#"INSERT INTO organization_model_connections
                 (id, "organizationId", provider, "modelId", label, "secretId", ciphertext)
               VALUES ($1, $2, 'anthropic', 'model-1', 'Key', 'secret-1', 'ct')
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(format!("conn-lc-{name}-{run}"))
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    }
    Fixture { org, user, email }
}

fn payload(kind: &str, org: &str, user: &str) -> Value {
    json!({
        "kind": kind,
        "organizationId": org,
        "userId": user,
        "message": {
            "subject": "Your model credit",
            "text": "Body text",
            "html": "<p>Body</p>",
            "headers": { "List-Unsubscribe": "<https://example.test/unsub>" },
        },
    })
}

fn claimed(payload: Value, user: &str, org: &str, kind: &str) -> ClaimedJob {
    ClaimedJob {
        id: 1,
        name: "email.lifecycle".to_string(),
        payload,
        queue_name: Some(format!("email.lifecycle:{user}")),
        attempts: 1,
        max_attempts: 5,
        replace_key: Some(format!("email.lifecycle:{kind}:{user}:{org}")),
        locked_by: "test-worker".to_string(),
    }
}

fn ctx(pool: &PgPool) -> JobContext {
    JobContext {
        worker_id: "test-worker".to_owned(),
        stopping: rakazo_adapters::AbortSignal::new(),
        drain: rakazo_adapters::AbortSignal::new(),
        queue: Arc::new(WorkerQueue::pg(PgJobQueue::new(pool.clone()))),
    }
}

fn handler(
    pool: &PgPool,
    provider: Option<Arc<EmulatorEmail>>,
    grant: Arc<FakeGrant>,
) -> JobHandler {
    lifecycle_mail_handler(LifecycleDeps {
        pool: pool.clone(),
        kinds: vec![
            LifecycleEmailKind::ModelCredit,
            LifecycleEmailKind::AgentImport,
        ],
        provider: provider.map(|mail| mail as rakazo_adapters::SharedMailer),
        queue: PgJobQueue::new(pool.clone()),
        grant,
        analytics: None,
    })
}

async fn send_rows(pool: &PgPool, user: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM email_sends WHERE "userId" = $1"#)
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Plan tests 1-2 (W4, W5): the job twice at once and once
/// more later — one credit entry (at the fake seam), one
/// mail, one claim row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_model_credit_once_despite_retries() {
    let pool = pool().await;
    let fx = setup(&pool, "once", &Opts::default()).await;
    let mail = Arc::new(EmulatorEmail::new());
    let grant = Arc::new(FakeGrant::new(GrantMode::Normal));
    let run = handler(&pool, Some(mail.clone()), grant.clone());
    let job = claimed(
        payload("model-credit", &fx.org, &fx.user),
        &fx.user,
        &fx.org,
        "model-credit",
    );
    let (a, b) = tokio::join!(run(ctx(&pool), job.clone()), run(ctx(&pool), job.clone()),);
    assert_eq!(a.unwrap(), HandlerOutcome::Ack);
    assert_eq!(b.unwrap(), HandlerOutcome::Ack);
    let third = run(ctx(&pool), job).await.unwrap();
    assert_eq!(third, HandlerOutcome::Ack);
    assert_eq!(mail.sent_count(), 1);
    assert_eq!(send_rows(&pool, &fx.user).await, 1);
    assert_eq!(grant.effective.load(Ordering::SeqCst), 1);
    assert_eq!(mail.sent()[0].to, vec![fx.email.clone()]);
}

/// Plan test 3 (W7): stopped after the credit and before
/// the claim, then again — one credit entry, one mail.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_stop_after_credit_before_claim() {
    let pool = pool().await;
    let fx = setup(&pool, "stopafter", &Opts::default()).await;
    let mail = Arc::new(EmulatorEmail::new());
    let grant = Arc::new(FakeGrant::new(GrantMode::SlowFirst));
    let run = handler(&pool, Some(mail.clone()), grant.clone());
    let job = claimed(
        payload("model-credit", &fx.org, &fx.user),
        &fx.user,
        &fx.org,
        "model-credit",
    );
    let attempt = tokio::spawn({
        let run = run.clone();
        let ctx = ctx(&pool);
        async move { run(ctx, job).await }
    });
    // Wait until the grant has recorded its effect, then
    // stop the attempt inside the stall: credited, unclaimed.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while grant.entered.load(Ordering::SeqCst) == 0 {
        assert!(std::time::Instant::now() < deadline, "grant never entered");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    attempt.abort();
    let _ = attempt.await;
    assert_eq!(send_rows(&pool, &fx.user).await, 0);
    assert_eq!(mail.sent_count(), 0);

    // The retry finds the grant ("given before") and goes on.
    let job = claimed(
        payload("model-credit", &fx.org, &fx.user),
        &fx.user,
        &fx.org,
        "model-credit",
    );
    assert_eq!(run(ctx(&pool), job).await.unwrap(), HandlerOutcome::Ack);
    assert_eq!(grant.effective.load(Ordering::SeqCst), 1);
    assert_eq!(mail.sent_count(), 1);
    assert_eq!(send_rows(&pool, &fx.user).await, 1);
}

/// Plan test 4 (W2, W3): seven ways the mail stops
/// applying — no mail, no claim row, job done, grant never
/// reached.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_wanted_gates() {
    let pool = pool().await;
    let cases: Vec<(&str, Opts)> = vec![
        (
            "connected",
            Opts {
                connection: true,
                ..Opts::default()
            },
        ),
        (
            "planended",
            Opts {
                status: "canceled",
                ..Opts::default()
            },
        ),
        (
            "optout",
            Opts {
                opt_out: true,
                ..Opts::default()
            },
        ),
        (
            "unverified",
            Opts {
                verified: false,
                ..Opts::default()
            },
        ),
        (
            "notowner",
            Opts {
                role: "member",
                ..Opts::default()
            },
        ),
        (
            "spacedeleting",
            Opts {
                space_deleting: true,
                ..Opts::default()
            },
        ),
        (
            "deactivated",
            Opts {
                deactivated: true,
                ..Opts::default()
            },
        ),
    ];
    for (name, opts) in cases {
        let fx = setup(&pool, name, &opts).await;
        let mail = Arc::new(EmulatorEmail::new());
        let grant = Arc::new(FakeGrant::new(GrantMode::Normal));
        let run = handler(&pool, Some(mail.clone()), grant.clone());
        let job = claimed(
            payload("model-credit", &fx.org, &fx.user),
            &fx.user,
            &fx.org,
            "model-credit",
        );
        let outcome = run(ctx(&pool), job).await.unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack, "case {name}");
        assert_eq!(mail.sent_count(), 0, "case {name}");
        assert_eq!(send_rows(&pool, &fx.user).await, 0, "case {name}");
        assert_eq!(
            grant.entered.load(Ordering::SeqCst),
            0,
            "case {name} reached the grant"
        );
    }
}

/// Plan test 5 (W4): `ineligible` — no mail, no row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_grant_ineligible() {
    let pool = pool().await;
    let fx = setup(&pool, "ineligible", &Opts::default()).await;
    let mail = Arc::new(EmulatorEmail::new());
    let grant = Arc::new(FakeGrant::new(GrantMode::Ineligible));
    let run = handler(&pool, Some(mail.clone()), grant);
    let job = claimed(
        payload("model-credit", &fx.org, &fx.user),
        &fx.user,
        &fx.org,
        "model-credit",
    );
    assert_eq!(run(ctx(&pool), job).await.unwrap(), HandlerOutcome::Ack);
    assert_eq!(mail.sent_count(), 0);
    assert_eq!(send_rows(&pool, &fx.user).await, 0);
}

/// W7: a grant failure before the claim is an error the
/// queue retries — no mail, no claim row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_grant_failure_retries() {
    let pool = pool().await;
    let fx = setup(&pool, "grantfail", &Opts::default()).await;
    let mail = Arc::new(EmulatorEmail::new());
    let grant = Arc::new(FakeGrant::new(GrantMode::Fail));
    let run = handler(&pool, Some(mail.clone()), grant);
    let job = claimed(
        payload("model-credit", &fx.org, &fx.user),
        &fx.user,
        &fx.org,
        "model-credit",
    );
    assert!(run(ctx(&pool), job).await.is_err());
    assert_eq!(mail.sent_count(), 0);
    assert_eq!(send_rows(&pool, &fx.user).await, 0);
}

/// Plan test 6 (W5, trap): `welcome` 20 h ago — the job
/// moves to +4 h under the same replace key, the credit is
/// given once, the successor survives the ack of the
/// running job, and the mail goes when due.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_gap_requeue_survives_ack() {
    let pool = pool().await;
    let fx = setup(&pool, "gap", &Opts::default()).await;
    sqlx::query(
        r#"INSERT INTO email_sends ("userId", kind, "sentAt")
           VALUES ($1, 'welcome', now() - interval '20 hours')"#,
    )
    .bind(&fx.user)
    .execute(&pool)
    .await
    .unwrap();
    let mail = Arc::new(EmulatorEmail::new());
    let grant = Arc::new(FakeGrant::new(GrantMode::Normal));
    let run = handler(&pool, Some(mail.clone()), grant.clone());
    let queue = PgJobQueue::new(pool.clone());
    let body = payload("model-credit", &fx.org, &fx.user);
    let key = format!("email.lifecycle:model-credit:{}:{}", fx.user, fx.org);
    queue
        .enqueue(&rakazo_db::Job {
            name: "email.lifecycle".to_string(),
            payload: body.clone(),
            queue_name: Some(format!("email.lifecycle:{}", fx.user)),
            available_at: Some(chrono::Utc::now()),
            max_attempts: Some(5),
            replace_key: Some(key.clone()),
        })
        .await
        .unwrap();
    let first = queue
        .claim("test-worker", Some(&format!("email.lifecycle:{}", fx.user)))
        .await
        .unwrap()
        .expect("job claimed");
    assert_eq!(
        run(ctx(&pool), first.clone()).await.unwrap(),
        HandlerOutcome::Ack
    );
    assert_eq!(mail.sent_count(), 0);

    // The successor sits about four hours out, same key.
    let run_at_epoch: f64 = sqlx::query_scalar(
        r#"SELECT EXTRACT(EPOCH FROM run_at)::float8 FROM rakazo_jobs WHERE key = $1 AND id <> $2"#,
    )
    .bind(&key)
    .bind(first.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let due_in_hours = (run_at_epoch - chrono::Utc::now().timestamp() as f64) / 3600.0;
    assert!(
        (3.0..5.0).contains(&due_in_hours),
        "successor due in {due_in_hours} h"
    );

    // Acking the running job keeps the successor (the trap).
    assert!(queue.ack(&first).await.unwrap());
    let survivors: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM rakazo_jobs WHERE key = $1"#)
        .bind(&key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(survivors, 1);

    // The welcome ages past the gap and the successor is due:
    // the mail goes, the credit still given once.
    sqlx::query(
        r#"UPDATE email_sends SET "sentAt" = now() - interval '25 hours'
           WHERE "userId" = $1 AND kind = 'welcome'"#,
    )
    .bind(&fx.user)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(r#"UPDATE rakazo_jobs SET run_at = now() WHERE key = $1"#)
        .bind(&key)
        .execute(&pool)
        .await
        .unwrap();
    let second = queue
        .claim("test-worker", Some(&format!("email.lifecycle:{}", fx.user)))
        .await
        .unwrap()
        .expect("successor claimed");
    assert_eq!(run(ctx(&pool), second).await.unwrap(), HandlerOutcome::Ack);
    assert_eq!(grant.effective.load(Ordering::SeqCst), 1);
    assert_eq!(mail.sent_count(), 1);
    assert_eq!(send_rows(&pool, &fx.user).await, 2);
}

/// Plan test 7 (W6): the provider fails — the claim stays,
/// no second attempt reaches the provider, job done.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_provider_failure_claim_stays() {
    let pool = pool().await;
    let fx = setup(&pool, "providfail", &Opts::default()).await;
    let mail = Arc::new(EmulatorEmail::new());
    mail.fail_next_sends(10);
    let grant = Arc::new(FakeGrant::new(GrantMode::Normal));
    let run = handler(&pool, Some(mail.clone()), grant);
    let job = claimed(
        payload("agent-import", &fx.org, &fx.user),
        &fx.user,
        &fx.org,
        "agent-import",
    );
    assert_eq!(
        run(ctx(&pool), job.clone()).await.unwrap(),
        HandlerOutcome::Ack
    );
    assert_eq!(mail.sent_count(), 0);
    assert_eq!(send_rows(&pool, &fx.user).await, 1);
    // Again: the claim turns the retry away before any send.
    assert_eq!(run(ctx(&pool), job).await.unwrap(), HandlerOutcome::Ack);
    assert_eq!(mail.sent_count(), 0);
    assert_eq!(send_rows(&pool, &fx.user).await, 1);
}

/// Plan test 8 (W2): the address changed after scheduling —
/// the mail goes to the new one.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_address_changed() {
    let pool = pool().await;
    let fx = setup(&pool, "addrchange", &Opts::default()).await;
    let new_email = format!("moved-{}@example.test", tag());
    sqlx::query(r#"UPDATE "user" SET email = $2 WHERE id = $1"#)
        .bind(&fx.user)
        .bind(&new_email)
        .execute(&pool)
        .await
        .unwrap();
    let mail = Arc::new(EmulatorEmail::new());
    let grant = Arc::new(FakeGrant::new(GrantMode::Normal));
    let run = handler(&pool, Some(mail.clone()), grant);
    let job = claimed(
        payload("agent-import", &fx.org, &fx.user),
        &fx.user,
        &fx.org,
        "agent-import",
    );
    assert_eq!(run(ctx(&pool), job).await.unwrap(), HandlerOutcome::Ack);
    assert_eq!(mail.sent_count(), 1);
    assert_eq!(mail.sent()[0].to, vec![new_email]);
}

/// Plan test 12 (J1 interop): payloads as TS stores them —
/// correlation sidecar and nested wrap — are handled.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_ts_payload_shapes() {
    let pool = pool().await;
    let mail = Arc::new(EmulatorEmail::new());
    let grant = Arc::new(FakeGrant::new(GrantMode::Normal));
    let run = handler(&pool, Some(mail.clone()), grant);
    for (name, wrap) in [("sidecar", 0u8), ("nested", 1u8)] {
        let fx = setup(&pool, name, &Opts::default()).await;
        let flat = payload("agent-import", &fx.org, &fx.user);
        let stored = if wrap == 0 {
            let mut object = flat.as_object().unwrap().clone();
            object.insert(
                "__rakazoLog".to_string(),
                json!({ "v": 1, "correlation": { "jobId": "j-1" } }),
            );
            Value::Object(object)
        } else {
            json!({ "v": 1, "correlation": { "jobId": "j-1" }, "payload": flat })
        };
        let job = claimed(stored, &fx.user, &fx.org, "agent-import");
        assert_eq!(
            run(ctx(&pool), job).await.unwrap(),
            HandlerOutcome::Ack,
            "shape {name}"
        );
        assert_eq!(send_rows(&pool, &fx.user).await, 1, "shape {name}");
    }
    assert_eq!(mail.sent_count(), 2);
}
