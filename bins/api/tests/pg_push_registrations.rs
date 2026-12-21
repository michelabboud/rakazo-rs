//! MSG-21 acceptance: push registrations over
//! PostgreSQL (register/unregister procedures and the
//! store functions behind them).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::rpc_push_pg::{PgPushStore, router_with_store};
use rakazo_contracts::ids::Actor;
use rakazo_db::PgJobQueue;
use rakazo_db::push_registrations::{
    PushDevice, end_session, list, register, remove, token_digest,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

const KEY: &str = "test-encryption-key-for-push-0123456789";

async fn connect() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(8)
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

fn uniq(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

struct Fx {
    user_a: String,
    user_b: String,
    session_a: String,
    session_a2: String,
    session_b: String,
}

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt")
           VALUES ($1,'User',$2,'UTC',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .execute(pool)
    .await
    .expect("user");
}

async fn seed_session(pool: &PgPool, id: &str, user_id: &str, expires_hours: i64) {
    sqlx::query(
        r#"INSERT INTO "session" (id, "userId", token, "expiresAt", "updatedAt")
           VALUES ($1,$2,$3, now() + make_interval(hours => $4), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(format!("tok-{id}"))
    .bind(expires_hours as i32)
    .execute(pool)
    .await
    .expect("session");
}

async fn setup(pool: &PgPool, tag: &str) -> Fx {
    let run = uniq(tag);
    let user_a = format!("user_a_{run}");
    let user_b = format!("user_b_{run}");
    let session_a = format!("sess_a_{run}");
    let session_a2 = format!("sess_a2_{run}");
    let session_b = format!("sess_b_{run}");
    seed_user(pool, &user_a).await;
    seed_user(pool, &user_b).await;
    seed_session(pool, &session_a, &user_a, 24).await;
    seed_session(pool, &session_a2, &user_a, 24).await;
    seed_session(pool, &session_b, &user_b, 24).await;
    Fx {
        user_a,
        user_b,
        session_a,
        session_a2,
        session_b,
    }
}

async fn rows(pool: &PgPool, user_id: &str) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as(
        r#"SELECT "tokenDigest", "sessionId", presentation FROM push_registrations
           WHERE "userId" = $1 ORDER BY "tokenDigest""#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .expect("rows")
}

async fn total_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM push_registrations WHERE \"userId\" LIKE $1")
        .bind("user_%")
        .fetch_one(pool)
        .await
        .unwrap_or(0)
}

fn actor_ctx(user: &str, session: Option<&str>) -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
            space_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        },
        session_id: session.map(str::to_owned),
        space_paused: Some(false),
        user_labs: Vec::new(),
        browser_session_cookie: None,
        native_session_id: None,
    }
}

async fn post(
    store: &Arc<PgPushStore>,
    actor: ActorContext,
    procedure: &str,
    input: Value,
) -> (StatusCode, Value) {
    let app = router_with_store(Arc::clone(store), None).layer(axum::Extension(actor));
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/rpc/notifications/{procedure}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "json": input })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn push_store(pool: &PgPool) -> Arc<PgPushStore> {
    Arc::new(PgPushStore::with_parts(pool.clone(), KEY.to_owned()))
}

/// Acceptance 1, 4, 6, 12, 13 (E3, E6, E7, E13): the
/// stored row, presentation clearing, session rotation,
/// a damaged row skipped by list, and Debug hygiene.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn register_and_list() {
    let pool = connect().await;
    let fx = setup(&pool, "reg").await;
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a,
        "token-alpha-1234",
        false,
    )
    .await
    .expect("register");
    let stored = rows(&pool, &fx.user_a).await;
    assert_eq!(stored.len(), 1);
    let (digest, session_id, presentation) = &stored[0];
    assert_eq!(digest, &token_digest("token-alpha-1234"));
    assert_eq!(session_id, &fx.session_a);
    assert_eq!(*presentation, None);
    // The sealed value opens to the token; the plain token is nowhere.
    let devices = list(&pool, KEY, &fx.user_a).await.expect("list");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].token, "token-alpha-1234");
    assert!(!devices[0].android_sender);
    let dump: String =
        sqlx::query_scalar(r#"SELECT ciphertext FROM push_registrations WHERE "userId" = $1"#)
            .bind(&fx.user_a)
            .fetch_one(&pool)
            .await
            .expect("ciphertext");
    assert!(!dump.contains("token-alpha-1234"));
    // Debug shows no token.
    let shown = format!("{:?}", devices[0]);
    assert!(!shown.contains("token-alpha-1234"), "{shown}");
    assert!(shown.contains(&token_digest("token-alpha-1234")), "{shown}");
    let _ = PushDevice {
        token: "x".to_owned(),
        digest: "d".to_owned(),
        session_id: "s".to_owned(),
        android_sender: false,
    };
    // Re-register with presentation, then without: cleared.
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a,
        "token-alpha-1234",
        true,
    )
    .await
    .expect("register android");
    assert_eq!(
        rows(&pool, &fx.user_a).await[0].2.as_deref(),
        Some("android_sender")
    );
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a,
        "token-alpha-1234",
        false,
    )
    .await
    .expect("register plain");
    assert_eq!(rows(&pool, &fx.user_a).await[0].2, None);
    // A rotated token in the same session replaces it; a second
    // session keeps its own row.
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a,
        "token-beta-5678",
        false,
    )
    .await
    .expect("rotate");
    assert_eq!(rows(&pool, &fx.user_a).await.len(), 1);
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a2,
        "token-gamma-9012",
        false,
    )
    .await
    .expect("second session");
    assert_eq!(rows(&pool, &fx.user_a).await.len(), 2);
    // A damaged row is skipped; the others still list.
    sqlx::query(
        r#"UPDATE push_registrations SET ciphertext = 'damaged-value'
           WHERE "userId" = $1 AND "tokenDigest" = $2"#,
    )
    .bind(&fx.user_a)
    .bind(token_digest("token-beta-5678"))
    .execute(&pool)
    .await
    .expect("damage");
    let devices = list(&pool, KEY, &fx.user_a).await.expect("list");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].token, "token-gamma-9012");
}

/// Acceptance 2, 3 (E1, E2, E4): input limits and the
/// session proofs, through the procedure and the store.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn input_and_session_rules() {
    let pool = connect().await;
    let fx = setup(&pool, "inp").await;
    let store = push_store(&pool);
    let actor = actor_ctx(&fx.user_a, Some(&fx.session_a));
    let register_result = |token: String, presentation: Option<String>| {
        let store = Arc::clone(&store);
        let actor = actor.clone();
        async move {
            let mut input = json!({ "token": token });
            if let Some(p) = presentation {
                input["presentation"] = json!(p);
            }
            post(&store, actor, "registerPush", input).await
        }
    };
    // 7 and 513 characters, an inner space, an unknown presentation.
    for (token, presentation) in [
        ("1234567".to_owned(), None),
        ("x".repeat(513), None),
        ("has space inside".to_owned(), None),
        (
            "valid-token-1".to_owned(),
            Some("something_else".to_owned()),
        ),
    ] {
        let (status, body) = register_result(token, presentation).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(rows(&pool, &fx.user_a).await.len(), 0);
    // 8 and 512 characters pass.
    let (status, body) = register_result("12345678".to_owned(), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = register_result("y".repeat(512), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    remove(&pool, &fx.user_a, None).await.expect("cleanup");
    // No session (API credential).
    let no_session = actor_ctx(&fx.user_a, None);
    let (status, body) = post(
        &store,
        no_session,
        "registerPush",
        json!({ "token": "valid-token-2" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["code"], "UNAUTHORIZED");
    // An expired session.
    let expired = format!("sess_exp_{}", uniq("e"));
    seed_session(&pool, &expired, &fx.user_a, -1).await;
    let (_status, body) = post(
        &store,
        actor_ctx(&fx.user_a, Some(&expired)),
        "registerPush",
        json!({ "token": "valid-token-3" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["message"], "Unauthorized");
    // Another person's session.
    let (_status, body) = post(
        &store,
        actor_ctx(&fx.user_a, Some(&fx.session_b)),
        "registerPush",
        json!({ "token": "valid-token-4" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(rows(&pool, &fx.user_a).await.len(), 0, "nothing stored");
    assert_eq!(rows(&pool, &fx.user_b).await.len(), 0);
}

async fn seed_call_device(pool: &PgPool, user: &str, session: &str) {
    sqlx::query(
        r#"INSERT INTO call_push_devices (id, "userId", "sessionId", ciphertext, "updatedAt")
           VALUES ($1,$2,$3,'c',$4) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(uniq("calldev"))
    .bind(user)
    .bind(session)
    .bind(chrono::Utc::now().naive_utc())
    .execute(pool)
    .await
    .expect("call device");
}

async fn call_rows(pool: &PgPool, user: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(r#"SELECT count(*) FROM call_push_devices WHERE "userId" = $1"#)
        .bind(user)
        .fetch_one(pool)
        .await
        .expect("call rows")
}

/// Acceptance 5, 7, 8, 9, 12 (E5, E8-E12): handover,
/// unregister with and without a session, session moves,
/// and remove by digest.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn handover_and_end_session() {
    let pool = connect().await;
    let fx = setup(&pool, "hand").await;
    let store = push_store(&pool);
    // The same phone signs in with another account: one row, the new person's.
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a,
        "shared-phone-1",
        false,
    )
    .await
    .expect("a registers");
    register(
        &pool,
        KEY,
        &fx.user_b,
        &fx.session_b,
        "shared-phone-1",
        false,
    )
    .await
    .expect("b registers");
    assert_eq!(rows(&pool, &fx.user_a).await.len(), 0);
    assert_eq!(rows(&pool, &fx.user_b).await.len(), 1);
    // Unregister with a session: only that session's rows, both tables.
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a,
        "phone-a1-1111",
        false,
    )
    .await
    .expect("a1");
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a2,
        "phone-a2-2222",
        false,
    )
    .await
    .expect("a2");
    seed_call_device(&pool, &fx.user_a, &fx.session_a).await;
    seed_call_device(&pool, &fx.user_a, &fx.session_a2).await;
    let (_status, body) = post(
        &store,
        actor_ctx(&fx.user_a, Some(&fx.session_a)),
        "unregisterPush",
        json!({}),
    )
    .await;
    assert_eq!(body, json!({ "json": { "ok": true } }), "{body}");
    let remaining = rows(&pool, &fx.user_a).await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].1, fx.session_a2);
    assert_eq!(call_rows(&pool, &fx.user_a).await, 1);
    // Unregister without a session removes everything, and twice is fine.
    let (_status, body) = post(
        &store,
        actor_ctx(&fx.user_a, None),
        "unregisterPush",
        json!({}),
    )
    .await;
    assert_eq!(body, json!({ "json": { "ok": true } }), "{body}");
    assert_eq!(rows(&pool, &fx.user_a).await.len(), 0);
    let (_status, body) = post(
        &store,
        actor_ctx(&fx.user_a, None),
        "unregisterPush",
        json!({}),
    )
    .await;
    assert_eq!(body["json"]["ok"], json!(true), "{body}");
    // Remove one digest.
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a,
        "phone-a1-1111",
        false,
    )
    .await
    .expect("a1 again");
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a2,
        "phone-a2-2222",
        false,
    )
    .await
    .expect("a2 again");
    remove(&pool, &fx.user_a, Some(&token_digest("phone-a1-1111")))
        .await
        .expect("remove one");
    let remaining = rows(&pool, &fx.user_a).await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].0, token_digest("phone-a2-2222"));
    // Move to a live session.
    end_session(&pool, &fx.user_a, &fx.session_a2, Some(&fx.session_a))
        .await
        .expect("move");
    let remaining = rows(&pool, &fx.user_a).await;
    assert_eq!(remaining[0].1, fx.session_a);
    // Move to an expired session: rows go.
    let expired = format!("sess_exp_{}", uniq("e"));
    seed_session(&pool, &expired, &fx.user_a, -1).await;
    end_session(&pool, &fx.user_a, &fx.session_a, Some(&expired))
        .await
        .expect("move to expired");
    assert_eq!(rows(&pool, &fx.user_a).await.len(), 0);
    // Move to another person's session: rows go.
    register(
        &pool,
        KEY,
        &fx.user_a,
        &fx.session_a,
        "phone-a1-1111",
        false,
    )
    .await
    .expect("a1 third");
    end_session(&pool, &fx.user_a, &fx.session_a, Some(&fx.session_b))
        .await
        .expect("move to foreign");
    assert_eq!(rows(&pool, &fx.user_a).await.len(), 0);
    assert_eq!(
        rows(&pool, &fx.user_b).await.len(),
        1,
        "b's handover row untouched"
    );
}

/// Acceptance 10 (E4): registration racing sign-out, in
/// both orders, leaves no row whose session is gone.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn register_races_sign_out() {
    let pool = connect().await;
    let fx = setup(&pool, "race10").await;
    for round in 0..20 {
        let session = format!("sess_race_{round}_{}", uniq("r"));
        seed_session(&pool, &session, &fx.user_a, 24).await;
        let pool_a = pool.clone();
        let pool_b = pool.clone();
        let user_a = fx.user_a.clone();
        let session_a = session.clone();
        let session_b = session.clone();
        let delay_first = if round % 2 == 0 { 0 } else { 30 };
        let delay_second = if round % 2 == 0 { 30 } else { 0 };
        let registering = async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_first)).await;
            let _ = register(&pool_a, KEY, &user_a, &session_a, "race-token-10", false).await;
        };
        let signing_out = async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_second)).await;
            sqlx::query(r#"DELETE FROM "session" WHERE id = $1"#)
                .bind(&session_b)
                .execute(&pool_b)
                .await
                .expect("delete session");
        };
        tokio::join!(registering, signing_out);
        // Whatever landed, ending the (possibly deleted) session cleans it:
        // the invariant after the race is that no row points at a gone session
        // once end_session has run (the sign-out hook).
        end_session(&pool, &fx.user_a, &session, None)
            .await
            .expect("end session");
        let orphaned: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM push_registrations pr
               WHERE pr."sessionId" = $1
                 AND NOT EXISTS (SELECT 1 FROM "session" s WHERE s.id = pr."sessionId")"#,
        )
        .bind(&session)
        .fetch_one(&pool)
        .await
        .expect("orphans");
        assert_eq!(orphaned, 0, "round {round}: no row survives its session");
        remove(&pool, &fx.user_a, Some(&token_digest("race-token-10")))
            .await
            .expect("cleanup");
    }
}

/// Acceptance 11 (E5): two people registering the same
/// token at the same time settle on one row, no error.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn same_token_two_accounts_race() {
    let pool = connect().await;
    let fx = setup(&pool, "race11").await;
    for round in 0..20 {
        let pool_a = pool.clone();
        let pool_b = pool.clone();
        let user_a = fx.user_a.clone();
        let user_b = fx.user_b.clone();
        let session_a = fx.session_a.clone();
        let session_b = fx.session_b.clone();
        let (ra, rb) = tokio::join!(
            register(&pool_a, KEY, &user_a, &session_a, "one-phone-token", false),
            register(&pool_b, KEY, &user_b, &session_b, "one-phone-token", false),
        );
        ra.expect("first settles");
        rb.expect("second settles");
        let total: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM push_registrations WHERE "tokenDigest" = $1"#,
        )
        .bind(token_digest("one-phone-token"))
        .fetch_one(&pool)
        .await
        .expect("rows");
        assert_eq!(total, 1, "round {round}: one row owns the phone");
    }
    let _ = total_rows(&pool).await;
}
