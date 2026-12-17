//! H9b gated PG proof: mobile-passkey handoff codes live in the shared
//! Postgres `verification` store (TS logical prefix `mobile-passkey-`,
//! value `{challenge, token}` with the token in the Better Auth symmetric
//! envelope), so a code minted before a restart exchanges after it,
//! a wrong verifier still spends the code, and concurrent exchanges
//! redeem exactly once.

use rakazo_auth::{mobile_challenge_of, seal_ts_oauth_token};
use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

async fn serve(url: &str, pool: &PgPool) -> String {
    let state = rakazo_api::app::AppState { database_url: Some(url.to_owned()), pool: Some(pool.clone()), device_hub: None, paired_computers: None };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

const SECRET: &str = "mobile-handoff-test-secret-32chars!!";

async fn seed_code(
    pool: &sqlx::PgPool,
    id: &str,
    code: &str,
    verifier: &str,
    token: &str,
    expires_in_ms: i64,
) {
    let value = json!({
        "challenge": mobile_challenge_of(verifier),
        "token": seal_ts_oauth_token(SECRET, token),
    })
    .to_string();
    sqlx::query(
        r#"INSERT INTO verification (id, identifier, value, "expiresAt", "updatedAt")
           VALUES ($1, $2, $3, now() + ($4 || ' milliseconds')::interval, now())"#,
    )
    .bind(id)
    .bind(format!("mobile-passkey-{code}"))
    .bind(value)
    .bind(expires_in_ms.to_string())
    .execute(pool)
    .await
    .expect("seed verification row");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_mobile_handoff_exchange_across_restart_and_race() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
        std::env::set_var("BETTER_AUTH_SECRET", SECRET);
    }
    pg_test_schema::with_schema(async |pool| exercise(pool, url).await).await;
    // SAFETY: this test owns its process environment.
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
        std::env::remove_var("BETTER_AUTH_SECRET");
    }
}

async fn exercise(pool: PgPool, url: String) {
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let verifier = "verifier-value-0123456789abcdef-0123456789ab";
    let code_restart = format!("restart-{run}");
    let code_spent = format!("spent-{run}");
    let code_race = format!("race-{run}");
    let code_expired = format!("expired-{run}");
    let base = serve(&url, &pool).await;
    let client = reqwest::Client::new();
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": "mobile@example.test", "password": "mobile fixture password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200);
    let signup: Value = signup.json().await.unwrap();
    let token = signup["token"].as_str().expect("issued session token");
    let user_id = signup["user"]["id"].as_str().expect("created user id");
    let space_id = format!("space_{user_id}");

    for code in [&code_restart, &code_spent, &code_race] {
        seed_code(&pool, &format!("ver_{code}"), code, verifier, token, 300_000).await;
    }
    seed_code(&pool, &format!("ver_{code_expired}"), &code_expired, verifier, token, -60_000).await;

    let exchange = |base: String, code: String, verifier: &'static str| {
        let client = client.clone();
        async move {
            client
                .post(format!("{base}/api/auth/mobile-passkey/exchange"))
                .json(&json!({ "code": code, "verifier": verifier }))
                .send()
                .await
                .unwrap()
        }
    };

    // Wrong verifier spends the code; the right one then also fails.
    let wrong = exchange(base.clone(), code_spent.clone(), "wrong-verifier-value-0123456789abcd").await;
    assert_eq!(wrong.status(), 400, "wrong verifier rejected");
    let spent = exchange(base.clone(), code_spent.clone(), verifier).await;
    assert_eq!(spent.status(), 400, "spent code stays spent");

    // Expired code rejected (and consumed).
    let expired = exchange(base.clone(), code_expired.clone(), verifier).await;
    assert_eq!(expired.status(), 400, "expired code rejected");

    // Concurrent exchanges redeem exactly once.
    let (a, b) = tokio::join!(
        exchange(base.clone(), code_race.clone(), verifier),
        exchange(base.clone(), code_race.clone(), verifier),
    );
    let statuses = [a.status(), b.status()];
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        1,
        "exactly one winner: {statuses:?}"
    );

    // Restart: a fresh router on the same database still exchanges.
    let base2 = serve(&url, &pool).await;
    let restarted = exchange(base2, code_restart.clone(), verifier).await;
    assert_eq!(restarted.status(), 200, "exchange after restart");
    let body = restarted.json::<Value>().await.unwrap();
    assert!(body["token"].as_str() == Some(token), "handoff returned the existing session");
    let resolved = client
        .get(format!("{base}/api/auth/get-session"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(resolved.status(), 200);
    let resolved: Value = resolved.json().await.unwrap();
    assert_eq!(resolved["user"]["id"], user_id);
    let counts: (i64, i64) = sqlx::query_as(r#"SELECT
        (SELECT count(*) FROM "user"), (SELECT count(*) FROM "space_members"
            WHERE "spaceId" = $1 AND "userId" = $2 AND "role" = 'owner')"#)
        .bind(&space_id)
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(counts, (1, 1), "mobile handoff reuses the account and its home");
}
