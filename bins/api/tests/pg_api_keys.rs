//! H9a gated PG proof: one account store behind issuance and verify.
//! A key minted through `apiKeys.create` (session) authenticates against
//! the public API from the shared Postgres `api_keys` table — hash only
//! at rest — survives a router restart, and stops working on revoke.

use reqwest::{Client, Response, StatusCode, header};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const PASSWORD: &str = "correct horse battery";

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

fn session_cookie(response: &Response) -> String {
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

async fn sign_up(client: &Client, base: &str, email: &str) -> (String, String) {
    let response = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": PASSWORD, "name": "Pg Keys"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "sign-up over PG");
    let cookie = session_cookie(&response);
    let body: Value = response.json().await.unwrap();
    let user_id = body["user"]["id"].as_str().unwrap().to_owned();
    (cookie, user_id)
}

async fn confirm_identity(client: &Client, base: &str, cookie: &str) {
    let response = client
        .post(format!("{base}/api/auth/confirm-identity"))
        .header(header::COOKIE, cookie)
        .json(&json!({ "password": PASSWORD }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "confirm identity over PG");
}

async fn create_key(client: &Client, base: &str, cookie: &str) -> Response {
    client
        .post(format!("{base}/rpc/apiKeys/create"))
        .header(header::COOKIE, cookie)
        .json(&json!({ "json": { "name": "CLI" } }))
        .send()
        .await
        .unwrap()
}

async fn assert_confirmation_required(response: Response, pool: &PgPool, user_id: &str, case: &str) {
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{case}");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["json"]["code"], "IDENTITY_CONFIRMATION_REQUIRED", "{case}");
    assert_eq!(body["json"]["message"], "Confirm it's you", "{case}");
    assert_eq!(body["json"]["status"], 403, "{case}");
    assert_eq!(key_count(pool, user_id).await, 0, "{case}");
}

async fn key_count(pool: &PgPool, user_id: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM api_keys WHERE "referenceId" = $1"#)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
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
    }
    pg_test_schema::with_schema(async |pool| exercise(&url, &pool).await).await;
    // SAFETY: this test owns its process environment.
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
    }
}

async fn exercise(url: &str, pool: &PgPool) {
    let base = serve(url, pool).await;
    let client = Client::new();
    let email = "pgapikeys@example.test";
    let (cookie, user_id) = sign_up(&client, &base, email).await;
    let session_id: String = sqlx::query_scalar(r#"SELECT id FROM "session" WHERE "userId" = $1"#)
        .bind(&user_id)
        .fetch_one(pool)
        .await
        .unwrap();

    assert_confirmation_required(
        create_key(&client, &base, &cookie).await, pool, &user_id, "no confirmation",
    )
    .await;

    let sign_in = client
        .post(format!("{base}/api/auth/sign-in/email"))
        .json(&json!({ "email": email, "password": PASSWORD }))
        .send()
        .await
        .unwrap();
    assert_eq!(sign_in.status(), StatusCode::OK, "second session");
    confirm_identity(&client, &base, &session_cookie(&sign_in)).await;
    assert_confirmation_required(
        create_key(&client, &base, &cookie).await, pool, &user_id, "another session's confirmation",
    )
    .await;

    confirm_identity(&client, &base, &cookie).await;
    let (_, other_user) = sign_up(&client, &base, "other-pgapikeys@example.test").await;
    let proof_id = rakazo_auth::identity_confirmation_key(&session_id);
    let changed = sqlx::query(r#"UPDATE "verification" SET value = $2 WHERE identifier = $1"#)
        .bind(&proof_id)
        .bind(&other_user)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    assert_confirmation_required(
        create_key(&client, &base, &cookie).await, pool, &user_id, "another user's confirmation",
    )
    .await;

    let changed = sqlx::query(
        r#"UPDATE "verification" SET value = $2, "expiresAt" = 'epoch' WHERE identifier = $1"#,
    )
    .bind(&proof_id)
    .bind(&user_id)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    assert_confirmation_required(
        create_key(&client, &base, &cookie).await, pool, &user_id, "expired confirmation",
    )
    .await;

    confirm_identity(&client, &base, &cookie).await;
    let created = create_key(&client, &base, &cookie).await;
    assert_eq!(created.status(), 200, "apiKeys.create over PG");
    let created_body = created.json::<Value>().await.unwrap()["json"].clone();
    let plaintext = created_body["key"].as_str().unwrap().to_owned();
    let key_id = created_body["id"].as_str().unwrap().to_owned();
    assert!(plaintext.starts_with("rkz_"), "BA-form key");

    // Hash only at rest.
    let row = sqlx::query(r#"SELECT key, "referenceId" FROM api_keys WHERE id = $1"#)
        .bind(&key_id)
        .fetch_one(pool)
        .await
        .expect("api_keys row persisted");
    let stored = row.get::<String, _>("key");
    assert!(stored != plaintext, "plaintext never stored");
    assert!(stored == rakazo_auth::hash_api_key(&plaintext), "TS hash form");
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
    let base2 = serve(url, pool).await;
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

    sqlx::query(r#"ALTER TABLE "verification" RENAME TO "unavailable_verification""#)
        .execute(pool)
        .await
        .unwrap();
    let unavailable = create_key(&client, &base2, &cookie).await;
    assert_eq!(unavailable.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let failure: Value = unavailable.json().await.unwrap();
    assert_eq!(failure["json"]["code"], "INTERNAL_SERVER_ERROR");
    assert_eq!(key_count(pool, &user_id).await, 0);
}
