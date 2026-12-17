//! Live tests for the ACC-9 handlers with injected seams: a fake
//! PostHog collector, fake pending sign-ins, and the failing-grant
//! case (tests 6, 8, 9, 10, 11 and the N1/W2 parts of 13).

use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_routes::AuthStore;
use rakazo_adapters::product_events::{EventIdentity, ProductEvents};
use rakazo_contracts::ids::{Actor, Id};
use rakazo_db::security_events::Caller;

use crate::auth_guard::ActorContext;
use crate::pg_test_schema::with_schema;
use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};

type Result<T> = std::result::Result<T, RpcError>;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Ok,
    Fail,
    Redirect,
    Hang,
}

#[derive(Clone)]
struct Collector {
    bodies: Arc<Mutex<Vec<Value>>>,
    requests: Arc<Mutex<usize>>,
    mode: Arc<Mutex<Mode>>,
}

impl Collector {
    fn batches(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }
    fn request_count(&self) -> usize {
        *self.requests.lock().unwrap()
    }
    fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }
    fn events(&self) -> Vec<Value> {
        self.batches()
            .iter()
            .flat_map(|batch| batch["batch"].as_array().cloned().unwrap_or_default())
            .collect()
    }
}

async fn start_collector() -> (String, Collector) {
    use axum::response::IntoResponse as _;
    let collector = Collector {
        bodies: Arc::new(Mutex::new(Vec::new())),
        requests: Arc::new(Mutex::new(0)),
        mode: Arc::new(Mutex::new(Mode::Ok)),
    };
    let app = axum::Router::new()
        .route(
            "/batch/",
            axum::routing::post(
                |axum::extract::State(c): axum::extract::State<Collector>,
                 body: axum::body::Bytes| async move {
                    *c.requests.lock().unwrap() += 1;
                    let mode = *c.mode.lock().unwrap();
                    if mode == Mode::Hang {
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    }
                    if let Ok(value) = serde_json::from_slice::<Value>(&body) {
                        c.bodies.lock().unwrap().push(value);
                    }
                    match mode {
                        Mode::Fail => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                        Mode::Redirect => {
                            let mut response = axum::http::StatusCode::FOUND.into_response();
                            response
                                .headers_mut()
                                .insert(axum::http::header::LOCATION, "/batch/".parse().unwrap());
                            response
                        }
                        _ => axum::http::StatusCode::OK.into_response(),
                    }
                },
            ),
        )
        .with_state(collector.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), collector)
}

fn test_sender(endpoint: &str) -> ProductEvents {
    ProductEvents::from_posthog_config(
        format!("{endpoint}/batch/"),
        "key".to_owned(),
        "test-secret-for-pseudonyms".to_owned(),
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
    )
}

fn test_pg(pool: PgPool, events: ProductEvents) -> AccountPg {
    let mut pg = AccountPg::new(pool, AuthStore::new_in_memory());
    pg.keys = None;
    pg.events = events;
    pg
}

fn context() -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: Id::new("user1".to_owned()).unwrap(),
            space_id: Id::new("space1".to_owned()).unwrap(),
            email: "user1@example.test".to_owned(),
            is_deployment_owner: false,
        },
        session_id: None,
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    }
}

async fn call(pg: &AccountPg, ctx: &ActorContext, name: &str, input: Value) -> Result<Value> {
    let caller = Caller {
        ip: None,
        user_agent: None,
    };
    let call = Call {
        context: ctx,
        caller: &caller,
        input: &input,
    };
    crate::rpc_account_pg::dispatch(pg, name, &call)
        .await
        .expect("onboarding progress procedure")
}

/// SAFETY: gated tests own the process env.
unsafe fn set_billing(on: bool) {
    if on {
        unsafe {
            std::env::set_var("STRIPE_SECRET_KEY", "sk_test_dummy");
            std::env::set_var("STRIPE_WEBHOOK_SECRET", "whsec_dummy");
        }
    } else {
        unsafe {
            std::env::remove_var("STRIPE_SECRET_KEY");
            std::env::remove_var("STRIPE_WEBHOOK_SECRET");
            std::env::remove_var("BILLING_EMULATOR");
        }
    }
}

async fn seed_chat(pool: &PgPool) {
    sqlx::query(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ('org1', 'org1', 'Org', now())"#)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ('user1', 'User One', 'user1@example.test', now())"#)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdByUserId") VALUES ('space1', 'org1', 'Space', true, 'user1')"#)
        .execute(pool)
        .await
        .unwrap();
    // The member insert's trigger creates the default-space membership.
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ('member1', 'org1', 'user1', 'owner', now())"#)
        .execute(pool)
        .await
        .unwrap();
}

async fn seed_bot_thread(pool: &PgPool, bot: &str, thread: &str) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
           VALUES ($1, 'space1', 'user1', $1, 'blue', now())"#,
    )
    .bind(bot)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "createdAt")
           VALUES ($1, 'space1', $2, 'user1', now())"#,
    )
    .bind(thread)
    .bind(bot)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_user_message(pool: &PgPool, id: &str, thread: &str) {
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "authorUserId", "createdAt")
           VALUES ($1, $2, 0, 'user', '[{"kind":"text","text":"hi"}]'::jsonb, 'user1', now())"#,
    )
    .bind(id)
    .bind(thread)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_billing(pool: &PgPool, status: &str) {
    sqlx::query(
        r#"INSERT INTO billing_accounts ("organizationId", "customerId", status, "cancelAtPeriodEnd", "createdAt", "updatedAt")
           VALUES ('org1', 'cus_test', $1, false, now(), now())"#,
    )
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

/// Test 6 (L7): a failing grant leaves its step earned and the next
/// step still grants.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn failing_grant_keeps_step_earned() {
    with_schema(async |pool| {
        seed_chat(&pool).await;
        seed_bot_thread(&pool, "bot1", "thread1").await;
        seed_user_message(&pool, "msg-user", "thread1").await;
        seed_billing(&pool, "active").await;
        // A lot already occupies the first grant's id: its insert
        // fails inside the grant transaction.
        sqlx::query(
            r#"INSERT INTO model_credit_accounts ("organizationId", "updatedAt") VALUES ('org1', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO model_credit_lots (id, "organizationId", "amountMicros", "availableMicros")
               VALUES ('grant:onboarding:user1:first_message', 'org1', 1, 1)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO connections (id, "spaceId", "userId", provider, "displayName", status, "connectorId", "createdAt", "updatedAt")
               VALUES ('conn1', 'space1', 'user1', 'slack', 'Slack', 'connected', 'managed-x', now(), now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        // SAFETY: gated test owns the process env.
        unsafe { set_billing(true) };
        let ctx = context();
        let pg = test_pg(pool.clone(), ProductEvents::off());
        let out = call(&pg, &ctx, "onboarding/checklist", json!({}))
            .await
            .unwrap();
        assert_eq!(out["steps"][0]["id"], "first_message");
        assert_eq!(out["steps"][0]["completed"], true);
        assert_eq!(out["steps"][0]["rewardCents"], 200, "still earned in the answer");
        assert_eq!(out["earnedRewardCents"], 400);
        let first_entries: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM model_credit_entries WHERE source = 'grant:onboarding:user1:first_message'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(first_entries, 0, "the failed grant rolled back");
        let second_entries: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM model_credit_entries WHERE source = 'grant:onboarding:user1:connect_app'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(second_entries, 1, "the next step still granted");
        // SAFETY: restore a billing-off env.
        unsafe { set_billing(false) };
    })
    .await;
}

/// Test 8 (V4/V3): the event and person texts are redacted, the row
/// keeps the originals, and without billing nothing goes out.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn survey_redaction_and_billing_gate() {
    with_schema(async |pool| {
        seed_chat(&pool).await;
        let (endpoint, collector) = start_collector().await;
        // SAFETY: gated test owns the process env.
        unsafe { set_billing(true) };
        let ctx = context();
        let pg = test_pg(pool.clone(), test_sender(&endpoint));
        call(
            &pg,
            &ctx,
            "onboarding/signupSurvey",
            json!({
                "reason": "mail a.b@c.org. now",
                "use": "work",
                "teamSize": "2-10",
                "source": "friend@example.com"
            }),
        )
        .await
        .unwrap();
        pg.events.flush().await;
        let events = collector.events();
        let answered = events
            .iter()
            .find(|e| e["event"] == "signup_survey_answered")
            .expect("survey event sent");
        assert_eq!(
            answered["properties"]["reason"],
            "mail [redacted-email]. now"
        );
        assert_eq!(answered["properties"]["surveySource"], "[redacted-email]");
        assert_eq!(answered["properties"]["use"], "work");
        assert_eq!(answered["properties"]["teamSize"], "2-10");
        assert_eq!(answered["properties"]["skipped"], false);
        let set = events
            .iter()
            .find(|e| e["event"] == "$set")
            .expect("person set");
        assert_eq!(
            set["properties"]["$set"]["signupSurveyReason"],
            "mail [redacted-email]. now"
        );
        assert_eq!(
            set["properties"]["$set"]["signupSurveySource"],
            "[redacted-email]"
        );
        let row: (Option<String>, Option<String>) =
            sqlx::query_as(r#"SELECT reason, source FROM signup_surveys WHERE "userId" = 'user1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            row.0.as_deref(),
            Some("mail a.b@c.org. now"),
            "stored original"
        );
        assert_eq!(row.1.as_deref(), Some("friend@example.com"));

        // Without billing: the row saves, nothing goes out.
        // SAFETY: gated test owns the process env.
        unsafe { set_billing(false) };
        let before = collector.request_count();
        call(
            &pg,
            &ctx,
            "onboarding/signupSurvey",
            json!({ "reason": "second" }),
        )
        .await
        .unwrap();
        pg.events.flush().await;
        assert_eq!(
            collector.request_count(),
            before,
            "no batch without billing"
        );
        let row: (Option<String>,) =
            sqlx::query_as(r#"SELECT reason FROM signup_surveys WHERE "userId" = 'user1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0.as_deref(), Some("second"));
    })
    .await;
}

/// Test 9 (P4/P5): distinct_id and the identity uuid equal the
/// independently computed fixtures.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pseudonym_fixtures() {
    with_schema(async |pool| {
        seed_chat(&pool).await;
        let (endpoint, collector) = start_collector().await;
        let pg = test_pg(pool.clone(), test_sender(&endpoint));
        let at: chrono::DateTime<chrono::Utc> = "2026-01-02T03:04:05Z".parse().unwrap();
        pg.events.capture(
            "user-1",
            "signed_in",
            serde_json::Map::from_iter([("method".to_owned(), json!("password"))]),
            Some(&EventIdentity {
                id: "user-1".to_owned(),
                at,
            }),
            &[],
        );
        pg.events.flush().await;
        let events = collector.events();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0]["distinct_id"],
            "product:cd6fd9dd4554c74df9e73e422929320ccf8c52e26b0e9410800e8901a31eb124"
        );
        assert_eq!(events[0]["uuid"], "b50aaa4f-b3ba-4fc7-aa67-0d8d496f6f3e");
        assert_eq!(events[0]["timestamp"], "2026-01-02T03:04:05.000Z");
        assert_eq!(events[0]["properties"]["source"], "product");
        assert_eq!(events[0]["properties"]["$geoip_disable"], true);
        assert_eq!(events[0]["properties"]["$process_person_profile"], false);
        assert_eq!(events[0]["properties"]["method"], "password");
    })
    .await;
}

/// Test 10 (P3/P6): the 256 cap, and collector 500/redirect/hang
/// never block or break the caller; the sender works after.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn collector_failures_never_block() {
    with_schema(async |pool| {
        seed_chat(&pool).await;
        let (endpoint, collector) = start_collector().await;
        let pg = test_pg(pool.clone(), test_sender(&endpoint));
        let ctx = context();
        // Cap: 300 captures, one batch of 256.
        for _ in 0..300 {
            pg.events
                .capture("user1", "run_completed", serde_json::Map::new(), None, &[]);
        }
        pg.events.flush().await;
        let batches = collector.batches();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0]["batch"].as_array().unwrap().len(), 256);

        // 500: the call answers at once; the next send still goes out.
        collector.set_mode(Mode::Fail);
        call(
            &pg,
            &ctx,
            "analytics/screen",
            json!({ "screen": "home", "surface": "web" }),
        )
        .await
        .unwrap();
        pg.events.flush().await;
        assert_eq!(collector.request_count(), 2);
        collector.set_mode(Mode::Ok);
        call(
            &pg,
            &ctx,
            "analytics/screen",
            json!({ "screen": "home", "surface": "web" }),
        )
        .await
        .unwrap();
        pg.events.flush().await;
        assert_eq!(
            collector.request_count(),
            3,
            "sender usable after a failure"
        );
        let last = collector.events().pop().expect("last event");
        assert_eq!(last["event"], "screen_viewed");

        // Redirect: not followed, batch dropped after one attempt.
        collector.set_mode(Mode::Redirect);
        call(
            &pg,
            &ctx,
            "analytics/screen",
            json!({ "screen": "home", "surface": "web" }),
        )
        .await
        .unwrap();
        pg.events.flush().await;
        assert_eq!(collector.request_count(), 4, "one attempt, no follow");

        // Hang: the 3 s send timeout bounds the flush.
        collector.set_mode(Mode::Hang);
        call(
            &pg,
            &ctx,
            "analytics/screen",
            json!({ "screen": "home", "surface": "web" }),
        )
        .await
        .unwrap();
        let started = std::time::Instant::now();
        pg.events.flush().await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "flush bounded: {:?}",
            started.elapsed()
        );
    })
    .await;
}

/// Test 11 (P1): bad settings start the sender off (and AccountPg
/// still builds); a complete config turns it on.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn bad_analytics_settings_start_off() {
    with_schema(async |pool| {
        seed_chat(&pool).await;
        let cases: &[(&[(&str, &str)], bool)] = &[
            (&[], false),
            (&[("ANALYTICS_PROVIDER", "none")], false),
            (&[("ANALYTICS_PROVIDER", "posthog")], false),
            (
                &[
                    ("ANALYTICS_PROVIDER", "posthog"),
                    ("ANALYTICS_KEY", "k"),
                    ("ANALYTICS_PSEUDONYM_SECRET", "s"),
                    ("ANALYTICS_HOST", "http://collector.example.test"),
                ],
                false,
            ),
            (
                &[
                    ("ANALYTICS_PROVIDER", "posthog"),
                    ("ANALYTICS_KEY", "k"),
                    ("ANALYTICS_PSEUDONYM_SECRET", "s"),
                    ("ANALYTICS_HOST", "https://user:pass@collector.example.test"),
                ],
                false,
            ),
            (
                &[
                    ("ANALYTICS_PROVIDER", "emulator"),
                    ("NODE_ENV", "production"),
                ],
                false,
            ),
            (&[("ANALYTICS_PROVIDER", "emulator")], true),
            (
                &[
                    ("ANALYTICS_PROVIDER", "posthog"),
                    ("ANALYTICS_KEY", "k"),
                    ("ANALYTICS_PSEUDONYM_SECRET", "s"),
                ],
                true,
            ),
        ];
        for (pairs, enabled) in cases {
            for key in [
                "ANALYTICS_PROVIDER",
                "ANALYTICS_KEY",
                "ANALYTICS_PSEUDONYM_SECRET",
                "ANALYTICS_HOST",
                "NODE_ENV",
            ] {
                // SAFETY: gated test owns the process env.
                unsafe { std::env::remove_var(key) };
            }
            for (key, value) in *pairs {
                // SAFETY: gated test owns the process env.
                unsafe { std::env::set_var(key, value) };
            }
            let pg = AccountPg::new(pool.clone(), AuthStore::new_in_memory());
            assert_eq!(pg.events.is_enabled(), *enabled, "{pairs:?}");
        }
        for key in [
            "ANALYTICS_PROVIDER",
            "ANALYTICS_KEY",
            "ANALYTICS_PSEUDONYM_SECRET",
            "ANALYTICS_HOST",
            "NODE_ENV",
        ] {
            // SAFETY: gated test owns the process env.
            unsafe { std::env::remove_var(key) };
        }
    })
    .await;
}

struct FakePending(Option<crate::rpc_onboarding_progress_pg::SignInFacts>);

impl crate::rpc_onboarding_progress_pg::PendingSignIns for FakePending {
    fn measured<'a>(
        &'a self,
        _user_id: &'a str,
        _login_id: &'a str,
    ) -> Pin<
        Box<
            dyn std::future::Future<Output = Option<crate::rpc_onboarding_progress_pg::SignInFacts>>
                + Send
                + 'a,
        >,
    > {
        let facts = self.0.clone();
        Box::pin(async move { facts })
    }
}

/// Test 13's event parts (W1/W2/N1): screen validation, the opener
/// event on choose/dismiss, and the measured sign-in steps.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn screen_validation_opener_and_signin_steps() {
    with_schema(async |pool| {
        seed_chat(&pool).await;
        seed_bot_thread(&pool, "bot1", "thread1").await;
        seed_bot_thread(&pool, "bot2", "thread2").await;
        let (endpoint, collector) = start_collector().await;
        let ctx = context();
        let mut pg = test_pg(pool.clone(), test_sender(&endpoint));

        // Extra key: refused.
        let err = call(
            &pg,
            &ctx,
            "analytics/screen",
            json!({ "screen": "home", "surface": "web", "extra": 1 }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 400);

        // promptFocus + choose (empty catalogs): opener event sent.
        call(
            &pg,
            &ctx,
            "onboarding/promptFocus",
            json!({ "botId": "bot1" }),
        )
        .await
        .unwrap();
        call(
            &pg,
            &ctx,
            "onboarding/choose",
            json!({ "botId": "bot1", "optionId": "day" }),
        )
        .await
        .unwrap();
        call(
            &pg,
            &ctx,
            "onboarding/promptFocus",
            json!({ "botId": "bot2" }),
        )
        .await
        .unwrap();
        call(
            &pg,
            &ctx,
            "onboarding/dismissFocus",
            json!({ "botId": "bot2" }),
        )
        .await
        .unwrap();
        pg.events.flush().await;
        let events = collector.events();
        let opener = events
            .iter()
            .find(|e| e["event"] == "onboarding_opener_answered")
            .expect("opener event (choose)");
        assert_eq!(opener["properties"]["opener"], "focus_choice");
        assert_eq!(opener["properties"]["method"], "option");
        assert_eq!(opener["properties"]["optionId"], "day");
        let dismissed = events
            .iter()
            .filter(|e| e["event"] == "onboarding_opener_answered")
            .nth(1)
            .expect("opener event (dismiss)");
        assert_eq!(dismissed["properties"]["method"], "dismissed");
        assert!(dismissed["properties"].get("optionId").is_none());

        // W2: a measured pending sign-in reports its step.
        pg.pending_signins = Arc::new(FakePending(Some(
            crate::rpc_onboarding_progress_pg::SignInFacts {
                mode: "device-code".to_owned(),
                provider: Some("anthropic".to_owned()),
                surface: Some("ios".to_owned()),
                attempt: Some(2),
            },
        )));
        call(
            &pg,
            &ctx,
            "analytics/modelSignInStep",
            json!({ "loginId": "login-1", "step": "page_opened" }),
        )
        .await
        .unwrap();
        call(
            &pg,
            &ctx,
            "analytics/modelSignInStep",
            json!({ "loginId": "login-1", "step": "code_copied" }),
        )
        .await
        .unwrap();
        pg.events.flush().await;
        let events = collector.events();
        let opened = events
            .iter()
            .find(|e| e["event"] == "model_connect_page_opened")
            .expect("page opened event");
        assert_eq!(opened["properties"]["method"], "oauth");
        assert_eq!(opened["properties"]["provider"], "anthropic");
        assert_eq!(opened["properties"]["surface"], "ios");
        assert_eq!(opened["properties"]["attempt"], 2);
        assert_eq!(opened["properties"]["flow"], "device_code");
        assert!(
            events
                .iter()
                .any(|e| e["event"] == "model_connect_code_copied")
        );

        // No pending sign-in there: nothing, still ok.
        pg.pending_signins = Arc::new(FakePending(None));
        let before = collector.request_count();
        call(
            &pg,
            &ctx,
            "analytics/modelSignInStep",
            json!({ "loginId": "login-1", "step": "page_opened" }),
        )
        .await
        .unwrap();
        pg.events.flush().await;
        assert_eq!(collector.request_count(), before);
    })
    .await;
}
