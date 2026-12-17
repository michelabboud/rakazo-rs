//! ACC-22 gated PG acceptance: the hourly referral mail
//! (R1-R7, plan tests 13-18) and the lifecycle scheduler
//! half (P1-P4, plan tests 9 and 11). The worker handler
//! half is `pg_lifecycle_mail.rs` in the worker crate.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use sqlx::PgPool;

use rakazo_adapters::email::copy::EmailCopy;
use rakazo_adapters::email::locale::EMAIL_LOCALES;
use rakazo_adapters::{
    EmailProvider, EmailProviderDescriptor, EmulatorEmail, TransactionalEmail,
    TransactionalEmailCapabilities,
};
use rakazo_api::lifecycle_mail::{LifecycleScheduler, PlanStartLive, plan_start_emails};
use rakazo_api::referral_mail::{ReferralDeps, enabled, pass, spawn};
use rakazo_contracts::account::LifecycleEmailKind;
use rakazo_db::PgJobQueue;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-referral-mail-secret!";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// The suite's clock, truncated to milliseconds: the
/// schema stores `timestamp(3)`, and the boundary cases
/// sit exactly on whole milliseconds.
fn trunc_now() -> chrono::NaiveDateTime {
    chrono::DateTime::from_timestamp_millis(chrono::Utc::now().timestamp_millis())
        .expect("now in range")
        .naive_utc()
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

/// A fresh deployment-copy directory path under the system
/// temp dir (removed by the caller at the end).
fn temp_dir() -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rakazo-pg-ref-{}-{}", std::process::id(), nonce()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// A deployment-copy directory with complete files for the
/// three ACC-22 kinds in every locale (he gets its own
/// referral texts for the rendering test).
fn copy_dir() -> PathBuf {
    let path = temp_dir();
    let per_locale = |texts: &Map<String, Value>| {
        let mut root = Map::new();
        for locale in EMAIL_LOCALES {
            root.insert(locale.to_string(), Value::Object(texts.clone()));
        }
        Value::Object(root)
    };
    let referral: Map<String, Value> = [
        ("subject", "Invite friends"),
        ("body", "Give friends {weeks} weeks free."),
        ("link", "Open Rakazo"),
        ("afterLink", "and grow together."),
        ("signature", "The Rakazo team"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
    .collect();
    std::fs::write(
        path.join("referral.json"),
        per_locale(&referral).to_string(),
    )
    .unwrap();
    let model_credit: Map<String, Value> = [
        ("subject", "A credit to try a model"),
        ("intro", "Your plan includes a one-time credit."),
        ("button", "Try a model"),
        ("connect", "Connect your own model"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
    .collect();
    std::fs::write(
        path.join("model-credit.json"),
        per_locale(&model_credit).to_string(),
    )
    .unwrap();
    let agent_import: Map<String, Value> = [
        ("subject", "Bring your assistant"),
        ("intro", "Import {assistants} in minutes."),
        ("other", "Or start fresh."),
        ("button", "Import"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
    .collect();
    std::fs::write(
        path.join("agent-import.json"),
        per_locale(&agent_import).to_string(),
    )
    .unwrap();
    path
}

fn reader(path: &std::path::Path) -> Arc<EmailCopy> {
    Arc::new(EmailCopy::new(Some(path.to_path_buf())))
}

fn deps(pool: &PgPool, mail: Arc<EmulatorEmail>, dir: &std::path::Path) -> ReferralDeps {
    ReferralDeps {
        pool: pool.clone(),
        email: mail,
        app_url: "https://example.test/app".to_string(),
        origin: "https://example.test".to_string(),
        secret: SECRET.to_string(),
        copy: reader(dir),
    }
}

struct UserOpts {
    age: chrono::Duration,
    role: &'static str,
    verified: bool,
    opt_out: bool,
    deactivated: bool,
    email: Option<String>,
    locale: Option<&'static str>,
    last_mail_ago: Option<chrono::Duration>,
    last_mail_kind: &'static str,
}

impl Default for UserOpts {
    fn default() -> Self {
        Self {
            age: chrono::Duration::hours(24),
            role: "owner",
            verified: true,
            opt_out: false,
            deactivated: false,
            email: None,
            locale: None,
            last_mail_ago: None,
            last_mail_kind: "welcome",
        }
    }
}

async fn org(pool: &PgPool) -> String {
    let org = format!("org-ref-{}", nonce());
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1, $1, 'RefOrg', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    org
}

async fn add_user(
    pool: &PgPool,
    org: &str,
    tag: &str,
    now: chrono::NaiveDateTime,
    opts: &UserOpts,
) -> String {
    let user = format!("user-ref-{tag}-{}", nonce());
    let email = opts
        .email
        .clone()
        .unwrap_or_else(|| format!("{user}@example.test"));
    sqlx::query(
        r#"INSERT INTO "user"
             ("id", "name", "email", "emailVerified", timezone, locale,
              "marketingEmailOptOutAt", "deactivatedAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'UTC', $5,
                   CASE WHEN $6 THEN $7 END,
                   CASE WHEN $8 THEN $7 END,
                   $7 - $9, $7)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(format!("Ref {tag}"))
    .bind(&email)
    .bind(opts.verified)
    .bind(opts.locale)
    .bind(opts.opt_out)
    .bind(now)
    .bind(opts.deactivated)
    .bind(opts.age)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("member-{user}"))
    .bind(org)
    .bind(&user)
    .bind(opts.role)
    .bind(now - opts.age)
    .execute(pool)
    .await
    .unwrap();
    if let Some(ago) = opts.last_mail_ago {
        sqlx::query(
            r#"INSERT INTO email_sends ("userId", kind, "sentAt") VALUES ($1, $2, $3)
               ON CONFLICT ("userId", kind) DO NOTHING"#,
        )
        .bind(&user)
        .bind(opts.last_mail_kind)
        .bind(now - ago)
        .execute(pool)
        .await
        .unwrap();
    }
    user
}

async fn referral_rows(pool: &PgPool, user: &str) -> i64 {
    sqlx::query_scalar(
        r#"SELECT count(*) FROM email_sends WHERE "userId" = $1 AND kind = 'referral-day1'"#,
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn recipients(mail: &EmulatorEmail) -> Vec<String> {
    mail.sent()
        .iter()
        .flat_map(|m| m.to.iter().cloned())
        .collect()
}

/// Plan test 13 (R3, R4): one pass over the matrix — three
/// get the mail, nine do not and hold no row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_referral_candidate_matrix() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let dir_path = copy_dir();
        let mail = Arc::new(EmulatorEmail::new());
        let deps = deps(&pool, mail.clone(), &dir_path);
        let org = org(&pool).await;
        let now = trunc_now();
        let day = chrono::Duration::hours(24);
        let ms = chrono::Duration::milliseconds(1);

        let plain = add_user(&pool, &org, "plain", now, &UserOpts::default()).await;
        let admin_owner = add_user(
            &pool,
            &org,
            "adminowner",
            now,
            &UserOpts {
                role: "admin, owner",
                ..UserOpts::default()
            },
        )
        .await;
        let exact_gap = add_user(
            &pool,
            &org,
            "exactgap",
            now,
            &UserOpts {
                last_mail_ago: Some(day),
                ..UserOpts::default()
            },
        )
        .await;

        let too_young = add_user(
            &pool,
            &org,
            "tooyoung",
            now,
            &UserOpts {
                age: day - ms,
                ..UserOpts::default()
            },
        )
        .await;
        let too_old = add_user(
            &pool,
            &org,
            "tooold",
            now,
            &UserOpts {
                age: day * 3 + ms,
                ..UserOpts::default()
            },
        )
        .await;
        let opted_out = add_user(
            &pool,
            &org,
            "optout",
            now,
            &UserOpts {
                opt_out: true,
                ..UserOpts::default()
            },
        )
        .await;
        let unverified = add_user(
            &pool,
            &org,
            "unverified",
            now,
            &UserOpts {
                verified: false,
                ..UserOpts::default()
            },
        )
        .await;
        let member = add_user(
            &pool,
            &org,
            "member",
            now,
            &UserOpts {
                role: "member",
                ..UserOpts::default()
            },
        )
        .await;
        let not_owner = add_user(
            &pool,
            &org,
            "notowner",
            now,
            &UserOpts {
                role: "not-owner",
                ..UserOpts::default()
            },
        )
        .await;
        let bad_email = add_user(
            &pool,
            &org,
            "bademail",
            now,
            &UserOpts {
                email: Some("invalid@".to_string()),
                ..UserOpts::default()
            },
        )
        .await;
        let inside_gap = add_user(
            &pool,
            &org,
            "insidegap",
            now,
            &UserOpts {
                last_mail_ago: Some(day - ms),
                ..UserOpts::default()
            },
        )
        .await;
        let deactivated = add_user(
            &pool,
            &org,
            "deactivated",
            now,
            &UserOpts {
                deactivated: true,
                ..UserOpts::default()
            },
        )
        .await;

        pass(&deps, now, &AtomicBool::new(false)).await;

        let got: Vec<String> = recipients(&mail)
            .iter()
            .map(|email| {
                [
                    (&plain, "plain"),
                    (&admin_owner, "adminowner"),
                    (&exact_gap, "exactgap"),
                ]
                .iter()
                .find(|(user, _)| email.starts_with(user.as_str()))
                .map(|(_, tag)| tag.to_string())
                .unwrap_or_else(|| email.clone())
            })
            .collect();
        let mut sorted = got.clone();
        sorted.sort();
        assert_eq!(
            sorted,
            ["adminowner", "exactgap", "plain"],
            "recipients: {got:?}"
        );
        for user in [&plain, &admin_owner, &exact_gap] {
            assert_eq!(referral_rows(&pool, user).await, 1, "{user}");
        }
        for user in [
            &too_young,
            &too_old,
            &opted_out,
            &unverified,
            &member,
            &not_owner,
            &bad_email,
            &inside_gap,
            &deactivated,
        ] {
            assert_eq!(referral_rows(&pool, user).await, 0, "{user}");
        }
    })
    .await;
}

/// Plan test 14 (R5): two passes at once and a third one
/// later — one mail each.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_referral_concurrent_passes_send_once() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let dir_path = copy_dir();
        let mail = Arc::new(EmulatorEmail::new());
        let deps = Arc::new(deps(&pool, mail.clone(), &dir_path));
        let org = org(&pool).await;
        let now = trunc_now();
        let a = add_user(&pool, &org, "conc-a", now, &UserOpts::default()).await;
        let b = add_user(&pool, &org, "conc-b", now, &UserOpts::default()).await;
        let stop = Arc::new(AtomicBool::new(false));
        let ((), ()) = tokio::join!(pass(&deps, now, &stop), pass(&deps, now, &stop),);
        pass(&deps, now, &stop).await;
        assert_eq!(mail.sent_count(), 2);
        assert_eq!(referral_rows(&pool, &a).await, 1);
        assert_eq!(referral_rows(&pool, &b).await, 1);
    })
    .await;
}

/// Plan test 15 (R6): the provider fails for the first of
/// two persons — the second gets the mail; the next pass
/// sends nothing to the first (its claim stands).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_referral_failure_claim_stands() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let dir_path = copy_dir();
        let mail = Arc::new(EmulatorEmail::new());
        let deps = deps(&pool, mail.clone(), &dir_path);
        let org = org(&pool).await;
        let now = trunc_now();
        // Oldest first: `first` is the pass's first send.
        let first = add_user(
            &pool,
            &org,
            "fail-first",
            now,
            &UserOpts {
                age: chrono::Duration::hours(30),
                ..UserOpts::default()
            },
        )
        .await;
        let second = add_user(
            &pool,
            &org,
            "fail-second",
            now,
            &UserOpts {
                age: chrono::Duration::hours(25),
                ..UserOpts::default()
            },
        )
        .await;
        mail.fail_next_sends(1);
        let stop = AtomicBool::new(false);
        pass(&deps, now, &stop).await;
        assert_eq!(mail.sent_count(), 1);
        assert_eq!(mail.sent()[0].to, vec![format!("{second}@example.test")]);
        assert_eq!(referral_rows(&pool, &first).await, 1);
        assert_eq!(referral_rows(&pool, &second).await, 1);
        // Next pass: nothing more to anyone.
        pass(&deps, now, &stop).await;
        assert_eq!(mail.sent_count(), 1);
    })
    .await;
}

/// Plan test 16 (R3): 101 candidates — 100 in the first
/// pass, the last one in the second.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_referral_pass_limit() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let dir_path = copy_dir();
        let mail = Arc::new(EmulatorEmail::new());
        let deps = deps(&pool, mail.clone(), &dir_path);
        let org = org(&pool).await;
        let now = trunc_now();
        let mut users = Vec::new();
        for index in 0..101 {
            // Zero-padded ids sort in creation order at one
            // shared createdAt.
            let user = add_user(
                &pool,
                &org,
                &format!("bulk{index:03}"),
                now,
                &UserOpts {
                    age: chrono::Duration::hours(48),
                    ..UserOpts::default()
                },
            )
            .await;
            users.push(user);
        }
        let stop = AtomicBool::new(false);
        pass(&deps, now, &stop).await;
        assert_eq!(mail.sent_count(), 100);
        pass(&deps, now, &stop).await;
        assert_eq!(mail.sent_count(), 101);
        assert_eq!(referral_rows(&pool, &users[100]).await, 1);
    })
    .await;
}

/// Plan test 17, gate half (R1): each missing condition
/// means no run.
#[test]
fn referral_gate_table() {
    for provider in [false, true] {
        for copy_on in [false, true] {
            for referrals in [false, true] {
                assert_eq!(
                    enabled(provider, copy_on, referrals),
                    provider && copy_on && referrals,
                    "provider={provider} copy={copy_on} referrals={referrals}"
                );
            }
        }
    }
}

/// A provider that takes its time (plan test 17, stop half).
struct SlowMailer {
    started: Arc<AtomicUsize>,
    sent: Arc<AtomicUsize>,
}

impl EmailProvider for SlowMailer {
    fn describe(&self) -> EmailProviderDescriptor {
        rakazo_adapters::AdapterDescriptor {
            id: "slow-test".to_string(),
            contract_version: "1".to_string(),
            adapter_version: "0.1.0".to_string(),
            capabilities: TransactionalEmailCapabilities {
                transactional: true,
            },
        }
    }
    fn send<'a>(
        &'a self,
        _message: TransactionalEmail,
    ) -> BoxFuture<'a, Result<(), rakazo_adapters::EmailError>> {
        let started = self.started.clone();
        let sent = self.sent.clone();
        Box::pin(async move {
            started.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await;
            sent.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

/// Plan test 17, stop half (R2): stopping waits for the
/// mail in work and sends no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_referral_spawn_stop_waits_for_current() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let dir_path = copy_dir();
        let org = org(&pool).await;
        let now = trunc_now();
        for index in 0..3 {
            add_user(
                &pool,
                &org,
                &format!("slow{index}"),
                now,
                &UserOpts {
                    age: chrono::Duration::hours(48),
                    ..UserOpts::default()
                },
            )
            .await;
        }
        let started = Arc::new(AtomicUsize::new(0));
        let sent = Arc::new(AtomicUsize::new(0));
        let deps = ReferralDeps {
            pool: pool.clone(),
            email: Arc::new(SlowMailer {
                started: started.clone(),
                sent: sent.clone(),
            }),
            app_url: "https://example.test/app".to_string(),
            origin: "https://example.test".to_string(),
            secret: SECRET.to_string(),
            copy: reader(&dir_path),
        };
        let stopping = Arc::new(AtomicBool::new(false));
        let handle = spawn(deps, stopping.clone());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while started.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "first send never started"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stopping.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("spawn should stop after the current person")
            .unwrap();
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    })
    .await;
}

/// Plan test 18 (R7): the mail in en and he — text with
/// `2` weeks, the link, both headers, no `{`.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_referral_languages() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let dir_path = copy_dir();
        let mail = Arc::new(EmulatorEmail::new());
        let deps = deps(&pool, mail.clone(), &dir_path);
        let org = org(&pool).await;
        let now = trunc_now();
        add_user(
            &pool,
            &org,
            "lang-en",
            now,
            &UserOpts {
                age: chrono::Duration::hours(30),
                ..UserOpts::default()
            },
        )
        .await;
        add_user(
            &pool,
            &org,
            "lang-he",
            now,
            &UserOpts {
                age: chrono::Duration::hours(25),
                locale: Some("he"),
                ..UserOpts::default()
            },
        )
        .await;
        pass(&deps, now, &AtomicBool::new(false)).await;
        let sent = mail.sent();
        assert_eq!(sent.len(), 2);
        for message in &sent {
            assert!(message.text.contains('2'), "weeks in {:?}", message.text);
            assert!(!message.text.contains('{'), "no placeholder in text");
            let html = message.html.clone().unwrap_or_default();
            assert!(html.contains("https://example.test/app"), "link in html");
            assert!(!html.contains("{weeks}"), "no placeholder in html");
            assert!(
                message.headers.contains_key("List-Unsubscribe"),
                "unsubscribe header"
            );
            assert!(
                message
                    .headers
                    .get("List-Unsubscribe-Post")
                    .is_some_and(|v| v.contains("One-Click")),
                "one-click header"
            );
        }
        // en first (older account).
        assert!(sent[0].text.contains("Give friends 2 weeks free."));
    })
    .await;
}

/// Plan test 9 (J1, P1): a plan started twice queues one
/// job per kind, the later call's due time winning.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_schedule_twice_one_job_per_kind() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        PgJobQueue::new(pool.clone())
            .migrate()
            .await
            .unwrap();
        let dir_path = copy_dir();
        let copy = reader(&dir_path);
        let scheduler = LifecycleScheduler::new(
            LifecycleScheduler::kinds_with_copy(&copy),
            pool.clone(),
            PgJobQueue::new(pool.clone()),
            copy,
            "https://example.test".to_string(),
            "https://example.test".to_string(),
            SECRET.to_string(),
        );
        let org_id = org(&pool).await;
        let now = chrono::Utc::now();
        let user = format!("user-sched-{}", nonce());
        sqlx::query(
            r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
               VALUES ($1, 'Sched', $2, true, 'UTC', now(), now())"#,
        )
        .bind(&user)
        .bind(format!("{user}@example.test"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'owner', now())"#,
        )
        .bind(format!("member-{user}"))
        .bind(&org_id)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();

        let probe_due = (now + chrono::Duration::hours(24)).timestamp_millis();
        scheduler
            .schedule(LifecycleEmailKind::AgentImport, &org_id, &user, probe_due)
            .await
            .expect("direct agent-import schedule");
        assert!(
            LifecycleScheduler::kinds_with_copy(&reader(&dir_path)).len() == 2,
            "both kinds have copy"
        );
        let start1 = (now - chrono::Duration::hours(2)).timestamp_millis();
        let live1 = PlanStartLive {
            byok_plan: true,
            credit_amount_cents: None,
            current_period_starts_at_ms: Some(start1),
        };
        plan_start_emails(Some(&scheduler), true, &org_id, &live1).await;
        let start2 = start1 + 3_600_000;
        let live2 = PlanStartLive {
            current_period_starts_at_ms: Some(start2),
            ..live1.clone()
        };
        plan_start_emails(Some(&scheduler), true, &org_id, &live2).await;

        let rows: Vec<(String, f64)> = sqlx::query_as(
            r#"SELECT queue_name, EXTRACT(EPOCH FROM run_at)::float8
               FROM rakazo_jobs WHERE task = 'email.lifecycle'
               ORDER BY queue_name, key"#,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2, "one job per kind: {rows:?}");
        // Both dues moved to the second call's start + delay.
        let expect_credit = (start2 + 86_400_000) as f64 / 1000.0;
        let expect_import = (start2 + 172_800_000) as f64 / 1000.0;
        let mut epochs: Vec<f64> = rows.iter().map(|(_, epoch)| *epoch).collect();
        epochs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert!((epochs[0] - expect_credit).abs() < 2.0, "credit due {epochs:?} vs {expect_credit}");
        assert!((epochs[1] - expect_import).abs() < 2.0, "import due {epochs:?} vs {expect_import}");
            })
    .await;
}

/// Plan test 11 (P3, P4): copy missing queues nothing; a
/// failing queue never stops the caller; no owner, nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lifecycle_schedule_gates() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        PgJobQueue::new(pool.clone())
            .migrate()
            .await
            .unwrap();
        let org_id = org(&pool).await;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let live = PlanStartLive {
            byok_plan: true,
            credit_amount_cents: None,
            current_period_starts_at_ms: Some(now_ms),
        };

        // No copy at all: kinds empty, nothing queued.
        let empty = temp_dir();
        let no_copy = reader(&empty);
        assert!(LifecycleScheduler::kinds_with_copy(&no_copy).is_empty());
        let scheduler = LifecycleScheduler::new(
            vec![],
            pool.clone(),
            PgJobQueue::new(pool.clone()),
            no_copy,
            "https://example.test".to_string(),
            "https://example.test".to_string(),
            SECRET.to_string(),
        );
        plan_start_emails(Some(&scheduler), true, &org_id, &live).await;
        let jobs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE task = 'email.lifecycle'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(jobs, 0);

        // An owner exists from here on, so scheduling
        // reaches the queue.
        let owner = format!("user-gate-owner-{}", nonce());
        sqlx::query(
            r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
               VALUES ($1, 'Gate Owner', $2, true, 'UTC', now(), now())"#,
        )
        .bind(&owner)
        .bind(format!("{owner}@example.test"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'owner', now())"#,
        )
        .bind(format!("member-{owner}"))
        .bind(&org_id)
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();

        // Copy on but the queue is closed: the sync still
        // succeeds (the guarded call swallows after retries).
        let dir_path = copy_dir();
        let copy = reader(&dir_path);
        let url = test_url();
        let options: sqlx::postgres::PgConnectOptions =
            url.parse().expect("parse TEST_DATABASE_URL");
        let broken_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(options.database("rakazo_no_such_db_xyz"));
        let scheduler = LifecycleScheduler::new(
            LifecycleScheduler::kinds_with_copy(&copy),
            pool.clone(),
            PgJobQueue::new(broken_pool),
            copy,
            "https://example.test".to_string(),
            "https://example.test".to_string(),
            SECRET.to_string(),
        );
        let started = std::time::Instant::now();
        plan_start_emails(Some(&scheduler), true, &org_id, &live).await;
        assert!(started.elapsed() < Duration::from_secs(15));

        // No owner in the organization: nothing queued even
        // with copy and a working queue.
        let org_id = org(&pool).await;
        let copy = reader(&dir_path);
        let scheduler = LifecycleScheduler::new(
            LifecycleScheduler::kinds_with_copy(&copy),
            pool.clone(),
            PgJobQueue::new(pool.clone()),
            copy,
            "https://example.test".to_string(),
            "https://example.test".to_string(),
            SECRET.to_string(),
        );
        plan_start_emails(Some(&scheduler), true, &org_id, &live).await;
        let jobs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE task = 'email.lifecycle'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(jobs, 0);
    })
    .await;
}
