//! H9a gated PG proof: one account store behind issuance and verify.
//! A key minted through `apiKeys.create` (session) authenticates against
//! the public API from the shared Postgres `api_keys` table — hash only
//! at rest — survives a router restart, and stops working on revoke.

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-api-keys-test-secret-32chars!!";

async fn serve(url: &str, pool: &PgPool) -> String {
    let state = rakazo_api::app::AppState {
        database_url: Some(url.to_owned()),
        pool: Some(pool.clone()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_account_issued_key_authenticates_public_api() {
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
    let base = serve(&url, &pool).await;
    let client = reqwest::Client::new();
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let email = format!("pgapikeys-{run}@example.com");
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Pg Keys"}))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200, "sign-up over PG");
    let signup_body = signup.json::<Value>().await.unwrap();
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");

    // Issue through the account router (session actor).
    let created = client
        .post(format!("{base}/rpc/apiKeys/create"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"name": "CLI"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "apiKeys.create over PG");
    let created_body = created.json::<Value>().await.unwrap()["json"].clone();
    let plaintext = created_body["key"].as_str().unwrap().to_owned();
    let key_id = created_body["id"].as_str().unwrap().to_owned();
    assert!(plaintext.starts_with("rkz_"), "BA-form key: {plaintext}");

    // Hash only at rest.
    let row = sqlx::query(r#"SELECT key, "referenceId" FROM api_keys WHERE id = $1"#)
        .bind(&key_id)
        .fetch_one(&pool)
        .await
        .expect("api_keys row persisted");
    let stored = row.get::<String, _>("key");
    assert_ne!(stored, plaintext, "plaintext never stored");
    assert_eq!(stored, rakazo_auth::hash_api_key(&plaintext), "TS hash form");
    assert_eq!(row.get::<String, _>("referenceId"), user_id);

    // The issued key authenticates the public API.
    let authed = client
        .get(format!("{base}/api/v1/models"))
        .header("authorization", format!("Bearer {plaintext}"))
        .send()
        .await
        .unwrap();
    assert_eq!(authed.status(), 200, "issued key opens the public API");
    let wrong = client
        .get(format!("{base}/api/v1/models"))
        .header("authorization", "Bearer rkz_wrong-wrong-wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401, "wrong key refused");

    // List shows the row without the secret.
    let listed = client
        .post(format!("{base}/rpc/apiKeys/list"))
        .header("cookie", &cookie)
        .json(&json!({"json": null}))
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200, "apiKeys.list over PG");
    let list_body = listed.json::<Value>().await.unwrap()["json"].clone();
    let entry = list_body
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["id"] == key_id)
        .expect("issued key listed");
    assert!(entry.get("key").is_none(), "list never carries the secret");

    // Restart: still authenticates from the table.
    let base2 = serve(&url, &pool).await;
    let after_restart = client
        .get(format!("{base2}/api/v1/models"))
        .header("authorization", format!("Bearer {plaintext}"))
        .send()
        .await
        .unwrap();
    assert_eq!(after_restart.status(), 200, "key survives restart");

    // Revoke closes it everywhere.
    let revoked = client
        .post(format!("{base2}/rpc/apiKeys/revoke"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"id": key_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200, "apiKeys.revoke over PG");
    let closed = client
        .get(format!("{base2}/api/v1/models"))
        .header("authorization", format!("Bearer {plaintext}"))
        .send()
        .await
        .unwrap();
    assert_eq!(closed.status(), 401, "revoked key refused");

}
