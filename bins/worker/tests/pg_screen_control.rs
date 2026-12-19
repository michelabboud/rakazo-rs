//! TOOL-32 screen control leases over PostgreSQL: grant /
//! renew / release CAS, expiry claim races, waiting-takeover
//! resolution, the takeover answer, and the screen-target
//! route's secret scope. All `#[ignore]`d: run with
//! `TEST_DATABASE_URL` set and `--ignored --test-threads=1`.

use std::sync::Arc;

use chrono::Utc;
use sqlx::{PgPool, Row as _};

use rakazo_adapters::computer_providers::CreatedProvider;
use rakazo_adapters::fake_sandbox::FakeSandboxProvider;
use rakazo_computers::control::{
    ControlError, expire_computer_control, release_screen_control, take_screen_control,
};
use rakazo_computers::provider_core::ProviderCore;
use rakazo_computers::router::RoutedProvider;
use rakazo_db::computer_control::{
    SpentClaim, claim_spent_lease, grant_control, lookup_bot_computer, record_computer_run_end,
    release_user_control, renew_control, waiting_takeover_run,
};
use rakazo_db::queue::PgJobQueue;
use rakazo_db::reactions::answer_takeover_request;

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

struct Fixture {
    space: String,
    user: String,
    other_user: String,
    bot: String,
    thread: String,
    computer: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fixture {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    let user = format!("user_{tag}_{run}");
    let other = format!("other_{tag}_{run}");
    let space = format!("space_{tag}_{run}");
    let bot = format!("bot_{tag}_{run}");
    let thread = format!("thread_{tag}_{run}");
    let computer = format!("computer_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    for (id, email) in [
        (&user, format!("{user}@example.test")),
        (&other, format!("{other}@example.test")),
    ] {
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(id).bind(email).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&space)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, state,
           "providerRef", "runningSince", "screenGeneration", "updatedAt")
           VALUES ($1, $2, $3, 'dedicated', $4, $5, 'fake', 'running', 'ref-1', now(), 3, now())"#,
    )
    .bind(&computer).bind(&space).bind(&user).bind(&bot).bind(&bot)
    .execute(pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", "computerId", name, color, "conversationMode", "screenGeneration", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'B', 'blue', 'shared', 2, now(), now())"#,
    )
    .bind(&bot).bind(&space).bind(&user).bind(&computer)
    .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&thread).bind(&space).bind(&user).bind(&bot).execute(pool).await.unwrap();
    Fixture {
        space,
        user,
        other_user: other,
        bot,
        thread,
        computer,
    }
}

fn fake_sandbox() -> Arc<RoutedProvider> {
    Arc::new(RoutedProvider::from(ProviderCore::Created(Arc::new(
        CreatedProvider::Fake(FakeSandboxProvider::new()),
    ))))
}

async fn control_row(
    pool: &PgPool,
    computer_id: &str,
) -> rakazo_db::computer_control::ComputerControlRow {
    rakazo_db::computer_control::computer_control_row(pool, computer_id)
        .await
        .unwrap()
        .expect("computer row")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn take_grants_renews_and_refuses_others() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "take").await;
        let queue = PgJobQueue::new(pool.clone());
        let sandbox = fake_sandbox();
        let grant = take_screen_control(
            &pool, &queue, None, &sandbox, &fx.space, &fx.user, &fx.bot, None,
        )
        .await
        .unwrap();
        let row = control_row(&pool, &fx.computer).await;
        assert_eq!(row.control_lease_id.as_deref(), Some(grant.lease_id.as_str()));
        assert_eq!(row.control_holder, "user");
        assert_eq!(row.control_bot_id.as_deref(), Some(fx.bot.as_str()));
        // The expiry job was scheduled.
        let jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM rakazo_jobs WHERE task = 'computer.control-expire'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(jobs >= 1, "expiry job scheduled");

        // A second take renews the held lease (same id).
        let again = take_screen_control(
            &pool, &queue, None, &sandbox, &fx.space, &fx.user, &fx.bot, None,
        )
        .await
        .unwrap();
        assert_eq!(again.lease_id, grant.lease_id);

        // Reject mode refuses to disturb a held lease.
        let error = take_screen_control(
            &pool, &queue, None, &sandbox, &fx.space, &fx.user, &fx.bot, Some("reject"),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ControlError::AlreadyHeld), "{error:?}");

        // Another person is refused while the lease is live.
        let error = take_screen_control(
            &pool, &queue, None, &sandbox, &fx.space, &fx.other_user, &fx.bot, None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ControlError::AnotherPerson), "{error:?}");

        // Release clears the holder and cancels the expiry job.
        let row = control_row(&pool, &fx.computer).await;
        let released = release_screen_control(
            &pool, &queue, None, &sandbox, &fx.space, &fx.user, &row, &fx.bot,
            "released", None, "screen.release",
        )
        .await
        .unwrap();
        assert!(released);
        let row = control_row(&pool, &fx.computer).await;
        assert_eq!(row.control_holder, "none");
        assert_eq!(row.control_lease_id, None);
        let events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM \"events\" WHERE \"threadId\" = $1 AND type = 'computer.takeover.released'",
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(events, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn release_drafts_recordings_under_the_lease() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "draft").await;
        let expires = Utc::now() + chrono::Duration::seconds(90);
        assert!(grant_control(&pool, &fx.computer, &fx.bot, &fx.user, "lease-draft", expires)
            .await
            .unwrap());
        let skill = format!("skill_{}", nonce());
        sqlx::query(
            r#"INSERT INTO taught_skills (id, "spaceId", "botId", "userId", goal, status, recording, "updatedAt")
               VALUES ($1, $2, $3, $4, 'goal', 'recording', jsonb_build_object('controlLeaseId', 'lease-draft'), now())"#,
        )
        .bind(&skill).bind(&fx.space).bind(&fx.bot).bind(&fx.user)
        .execute(&pool).await.unwrap();

        let notices = release_user_control(
            &pool, None, &fx.space, &fx.computer, Some(&fx.bot), "lease-draft", "released",
        )
        .await
        .unwrap()
        .expect("lease released");
        assert_eq!(notices.len(), 1);
        let status: String =
            sqlx::query_scalar("SELECT status FROM taught_skills WHERE id = $1")
                .bind(&skill)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "draft");
        // A second release of the same lease changes nothing.
        assert!(release_user_control(
            &pool, None, &fx.space, &fx.computer, Some(&fx.bot), "lease-draft", "released",
        )
        .await
        .unwrap()
        .is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn expiry_claim_and_renew_race() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "claim").await;
        let now = Utc::now();
        let soon = now + chrono::Duration::seconds(90);
        assert!(grant_control(&pool, &fx.computer, &fx.bot, &fx.user, "lease-race", soon)
            .await
            .unwrap());
        // Renewing a live lease works and extends it.
        let later = soon + chrono::Duration::seconds(90);
        assert!(renew_control(&pool, &fx.computer, "lease-race", later, now)
            .await
            .unwrap());
        // Claiming while live reports the renewed expiry.
        match claim_spent_lease(&pool, &fx.computer, "lease-race", now).await.unwrap() {
            SpentClaim::Renewed(expires) => {
                assert!((expires - later).num_milliseconds().abs() <= 1, "{expires} vs {later}")
            }
            other => panic!("expected Renewed, got {other:?}"),
        }
        // Once lapsed, the claim marks it spent and renewals fail.
        sqlx::query(r#"UPDATE computers SET "controlLeaseExpiresAt" = now() - interval '1 second' WHERE id = $1"#)
            .bind(&fx.computer).execute(&pool).await.unwrap();
        assert!(matches!(
            claim_spent_lease(&pool, &fx.computer, "lease-race", Utc::now()).await.unwrap(),
            SpentClaim::Spent
        ));
        assert!(!renew_control(
            &pool, &fx.computer, "lease-race", later, Utc::now()
        )
        .await
        .unwrap());
        // Expiring the spent lease revokes and clears it.
        let queue = PgJobQueue::new(pool.clone());
        let sandbox = fake_sandbox();
        assert!(expire_computer_control(
            &pool, &queue, None, &sandbox, &fx.computer, "lease-race", Utc::now(),
        )
        .await
        .unwrap());
        let row = control_row(&pool, &fx.computer).await;
        assert_eq!(row.control_lease_id, None);
    })
    .await;
}

async fn seed_waiting_run(pool: &PgPool, fx: &Fixture, run_id: &str) {
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(format!("task_{run_id}")).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user)
    .execute(pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'waiting_takeover', 'user', now(), now())"#,
    )
    .bind(run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(format!("task_{run_id}")).bind(&fx.user)
    .execute(pool).await.unwrap();
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn waiting_takeover_run_resolves_and_answer_settles_cards() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "wait").await;
        let run_id = format!("run_{}", nonce());
        seed_waiting_run(&pool, &fx, &run_id).await;
        let message = format!("msg_{run_id}");
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "runId", "searchTokens", "createdAt")
               VALUES ($1, $2, 1, 'bot', $3::jsonb, $4, $5, $6, '{}', now())"#,
        )
        .bind(&message).bind(&fx.thread)
        .bind(serde_json::json!([{ "kind": "computer", "state": "Needs you" }]).to_string())
        .bind(&fx.bot).bind(&fx.user).bind(&run_id)
        .execute(&pool).await.unwrap();

        let lookup = lookup_bot_computer(&pool, &fx.space, &fx.user, &fx.bot)
            .await
            .unwrap()
            .expect("bot resolves");
        let computer = lookup.computer.clone().expect("computer resolves");
        let waiting = waiting_takeover_run(&pool, &fx.space, &fx.bot, &computer, Some(&run_id))
            .await
            .unwrap()
            .expect("waiting run resolves");
        assert_eq!(waiting, (run_id.clone(), fx.user.clone()));

        // Skipped answer: run resumes at takeover-skipped and
        // the card settles Skipped, once.
        assert!(answer_takeover_request(&pool, None, &fx.space, &fx.bot, &run_id, "skipped")
            .await
            .unwrap());
        let row = sqlx::query(r#"SELECT status, checkpoint FROM runs WHERE id = $1"#)
            .bind(&run_id).fetch_one(&pool).await.unwrap();
        assert_eq!(row.try_get::<String, _>("status").unwrap(), "queued");
        assert_eq!(row.try_get::<String, _>("checkpoint").unwrap(), "takeover-skipped");
        let blocks: serde_json::Value =
            sqlx::query_scalar("SELECT blocks FROM messages WHERE id = $1")
                .bind(&message).fetch_one(&pool).await.unwrap();
        assert_eq!(blocks[0]["state"], serde_json::json!("Skipped"));
        assert!(!answer_takeover_request(&pool, None, &fx.space, &fx.bot, &run_id, "skipped")
            .await
            .unwrap());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn screen_target_route_enforces_secret_and_scope() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt as _;

    let _url = test_url();
    // SAFETY: this test binary's other tests never read
    // SCREEN_PROXY_SECRET; restored below.
    unsafe {
        std::env::set_var(
            "SCREEN_PROXY_SECRET",
            "test-screen-proxy-secret-0123456789ab",
        )
    };
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "route").await;
        let secret = "test-screen-proxy-secret-0123456789ab";
        let scope = rakazo_core::node::screen_capability::ScreenCapabilityScope {
            bot_id: fx.bot.clone(),
            computer_id: fx.computer.clone(),
            bot_generation: 2,
            computer_generation: 3,
            control_lease_id: None,
        };
        let issued = rakazo_core::node::screen_capability::seal_screen_capability(
            "https://screen.example/vnc.html",
            secret,
            "https://app.example",
            &scope,
            Utc::now().timestamp_millis(),
            None,
            None,
        )
        .unwrap();
        let path = issued
            .strip_prefix("https://app.example")
            .unwrap()
            .split('?')
            .next()
            .unwrap()
            .to_owned();
        let app = rakazo_api::screen_target::mount(Some(pool.clone()));

        let post = |auth: Option<&str>| {
            let mut builder = Request::builder()
                .method("POST")
                .uri("/api/internal/screen-target")
                .header("content-type", "application/json");
            if let Some(auth) = auth {
                builder = builder.header("authorization", auth);
            }
            builder
                .body(Body::from(serde_json::json!({ "path": path }).to_string()))
                .unwrap()
        };
        // No bearer, wrong bearer: 403.
        assert_eq!(
            app.clone().oneshot(post(None)).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post(Some("Bearer wrong")))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        // Correct bearer and scope: 200 with the sealed target.
        let response = app
            .clone()
            .oneshot(post(Some(&format!("Bearer {secret}"))))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let target: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(target["hostname"], "screen.example");
        assert_eq!(target["protocol"], "https:");

        // A seal from another generation never opens.
        let wrong_scope = rakazo_core::node::screen_capability::ScreenCapabilityScope {
            computer_generation: 99,
            ..scope.clone()
        };
        let wrong = rakazo_core::node::screen_capability::seal_screen_capability(
            "https://screen.example/vnc.html",
            secret,
            "https://app.example",
            &wrong_scope,
            Utc::now().timestamp_millis(),
            None,
            None,
        )
        .unwrap();
        let wrong_path = wrong
            .strip_prefix("https://app.example")
            .unwrap()
            .split('?')
            .next()
            .unwrap()
            .to_owned();
        let request = Request::builder()
            .method("POST")
            .uri("/api/internal/screen-target")
            .header("authorization", format!("Bearer {secret}"))
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "path": wrong_path }).to_string(),
            ))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // An interactive seal needs the matching live lease.
        let lease_scope = rakazo_core::node::screen_capability::ScreenCapabilityScope {
            control_lease_id: Some("lease-route".to_owned()),
            ..scope.clone()
        };
        let interactive = rakazo_core::node::screen_capability::seal_screen_capability(
            "https://screen.example/vnc.html?view_only=false",
            secret,
            "https://app.example",
            &lease_scope,
            Utc::now().timestamp_millis(),
            None,
            None,
        )
        .unwrap();
        let interactive_path = interactive
            .strip_prefix("https://app.example")
            .unwrap()
            .split('?')
            .next()
            .unwrap()
            .to_owned();
        let make_request = |path: String| {
            Request::builder()
                .method("POST")
                .uri("/api/internal/screen-target")
                .header("authorization", format!("Bearer {secret}"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({ "path": path }).to_string()))
                .unwrap()
        };
        assert_eq!(
            app.clone()
                .oneshot(make_request(interactive_path.clone()))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let expires = Utc::now() + chrono::Duration::seconds(90);
        assert!(
            grant_control(
                &pool,
                &fx.computer,
                &fx.bot,
                &fx.user,
                "lease-route",
                expires
            )
            .await
            .unwrap()
        );
        assert_eq!(
            app.oneshot(make_request(interactive_path))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    })
    .await;
    // SAFETY: see the set_var above.
    unsafe { std::env::remove_var("SCREEN_PROXY_SECRET") };
    let _ = record_computer_run_end;
}
