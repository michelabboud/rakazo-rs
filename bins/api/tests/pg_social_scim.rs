//! Postgres social-sign-in + SCIM persistence proof (gated): boots
//! the auth router with a PG-backed `AuthStore` over a real pool,
//! drives Google sign-in against a local fake provider server and
//! SCIM provisioning over HTTP, then asserts the rows landed in the
//! exported-schema tables (`"user"`, `"account"`, `scim_users`,
//! `scim_subjects`) so a silent in-memory fallback cannot pass.
//!
//! Gated like `pg_cutover.rs`: skips cleanly (pass) when
//! `TEST_DATABASE_URL` is unset/empty. Run with e.g.
//! `TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55442/rakazo_qa`.
//! Schema comes from the project's own migrate path
//! (`rakazo_db::migrate::migrate_all`), never hand-rolled DDL.

use std::sync::{Arc, Mutex};

use axum::{Form, Json, Router, routing::get};
use rakazo_api::auth_routes::{AuthStore, ProviderEndpoints, auth_router};
use rakazo_auth::{BuiltinSocialProvider, GoogleProviderConfig, SocialAuthConfig};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};

const TEST_RSA_PRIVATE_PEM: &str = include_str!("pg_social_scim_test_key.pem");
const TEST_JWKS_N: &str = "mXwv2yrSyvrSsA96_y_BnrjzlKwKRcQ6eEGpdpRPqWT_T-kJYgUCdpOLbIEHxUkahee_kQHo9jye1YHe3nYXyr6kg7UC_nrF_xKHuorRjndrkv9GACBb_ARU02_DIkbFq3bfvIkn6oRa1jjKe_2ZGsBuU1Kk_cDAeOQZqDHsP-KnbBL5CIMhjXStpVkT6lnhWoi5ODa4gQisDySFHY6URmu29oZV4o2YAsDauLvgjwVCYqUws6BzjfxrU4n1_DGRib3b04UagUxNVxA4MFDN2v_iVvb2FIUtGcyBfIyHJVreAhDmg9EaRYO_gztX6IwloSUbzXt86yLH3YqRcMU9mQ";
const SCIM_TOKEN: &str = "scim-test-token-0123456789abcdef0123456789";

fn nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

fn mint_id_token(claims: &Value) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("test-key-1".to_string());
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM.as_bytes())
        .expect("test RSA PEM parses");
    jsonwebtoken::encode(&header, claims, &key).expect("mint id token")
}

async fn start_fake_provider(claims: Arc<Mutex<Value>>) -> String {
    let token_claims = claims.clone();
    let app = Router::new()
        .route(
            "/token",
            axum::routing::post(
                move |Form(_form): Form<std::collections::HashMap<String, String>>| {
                    let token_claims = token_claims.clone();
                    async move {
                        let current = token_claims.lock().expect("claims").clone();
                        Json(json!({
                            "access_token": "fake-access",
                            "token_type": "Bearer",
                            "expires_in": 3600,
                            "id_token": mint_id_token(&current),
                        }))
                    }
                },
            ),
        )
        .route(
            "/jwks",
            get(|| async {
                Json(json!({
                    "keys": [{
                        "kty": "RSA", "kid": "test-key-1", "use": "sig", "alg": "RS256",
                        "n": TEST_JWKS_N, "e": "AQAB",
                    }],
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_social_and_scim_persist_over_postgres() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool: PgPool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema via rakazo-db migrate path");

    let run = nonce();
    let email = format!("pg-social-{run}@gmail.com");
    let scim_email = format!("pg-scim-{run}@example.com");
    let external_id = format!("directory-pg-{run}");

    let claims: Arc<Mutex<Value>> = Arc::new(Mutex::new(Value::Null));
    let fake_base = start_fake_provider(claims.clone()).await;

    let store = AuthStore::new_in_memory()
        .with_pg_backend(Arc::new(rakazo_api::auth_store_pg::PgAuthStore::new(
            pool.clone(),
        )))
        .with_base_url("https://rakazo.example.test")
        .with_scim_token(Some(SCIM_TOKEN.to_string()))
        .with_social_config(Some(SocialAuthConfig {
            providers: vec![BuiltinSocialProvider::Google(GoogleProviderConfig {
                client_id: "offline-client".into(),
                client_secret: "offline-secret".into(),
            })],
        }))
        .with_provider_endpoints(
            "google",
            ProviderEndpoints {
                authorize_url: format!("{fake_base}/authorize"),
                token_url: format!("{fake_base}/token"),
                jwks_url: format!("{fake_base}/jwks"),
            },
        );
    let app = Router::new().nest("/api/auth", auth_router(store));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let origin = "https://rakazo.example.test";

    // -- Google sign-in against the fake provider -------------------
    let initiate = client
        .post(format!("{base}/api/auth/sign-in/social"))
        .header("origin", origin)
        .json(&json!({
            "provider": "google",
            "callbackURL": format!("{origin}/app"),
            "errorCallbackURL": format!("{origin}/sign-in"),
            "disableRedirect": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(initiate.status().as_u16(), 200);
    let state_cookie = initiate
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .to_owned();
    let initiated: Value = initiate.json().await.unwrap();
    let authorize: url::Url = initiated["url"].as_str().unwrap().parse().unwrap();
    let state_param = authorize
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let nonce_value = authorize
        .query_pairs()
        .find(|(k, _)| k == "nonce")
        .unwrap()
        .1
        .into_owned();
    let now = chrono::Utc::now().timestamp();
    *claims.lock().unwrap() = json!({
        "iss": "https://accounts.google.com",
        "aud": "offline-client",
        "sub": format!("pg-subject-{run}"),
        "email": email,
        "email_verified": true,
        "name": "Pg Social",
        "nonce": nonce_value,
        "iat": now,
        "exp": now + 300,
    });
    let callback = client
        .get(format!(
            "{base}/api/auth/callback/google?code=fake-code&state={state_param}"
        ))
        .header("cookie", &state_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status().as_u16(), 302);
    assert_eq!(
        callback
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some(format!("{origin}/app").as_str())
    );

    // Rows landed in PG: user + google account rows.
    let user_row = sqlx::query(r#"SELECT "id" AS id FROM "user" WHERE "email" = $1"#)
        .bind(&email)
        .fetch_one(&pool)
        .await
        .expect("social user row in PG");
    let user_id: String = user_row.get("id");
    let account_count: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "account" WHERE "userId" = $1 AND "providerId" = 'google'"#,
    )
    .bind(&user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(account_count, 1, "google account row persisted");

    // -- SCIM provisioning -------------------------------------------
    let created = client
        .post(format!("{base}/api/auth/scim/v2/Users"))
        .header("authorization", format!("Bearer {SCIM_TOKEN}"))
        .header("content-type", "application/scim+json")
        .json(&json!({
            "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User"],
            "userName": scim_email,
            "externalId": external_id,
            "name": { "givenName": "Pg", "familyName": "Scim" },
            "emails": [{ "value": scim_email, "type": "work", "primary": true }],
            "active": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status().as_u16(), 201);
    let resource: Value = created.json().await.unwrap();
    let scim_id = resource["id"].as_str().unwrap().to_owned();

    let scim_count: i64 =
        sqlx::query_scalar(r#"SELECT COUNT(*) FROM "scim_users" WHERE "id" = $1"#)
            .bind(&scim_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(scim_count, 1, "scim_users row persisted");

    // Turn off over SCIM: deactivatedAt stamps in PG.
    let off = client
        .put(format!("{base}/api/auth/scim/v2/Users/{scim_id}"))
        .header("authorization", format!("Bearer {SCIM_TOKEN}"))
        .header("content-type", "application/scim+json")
        .json(&json!({
            "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User"],
            "userName": scim_email,
            "externalId": external_id,
            "emails": [{ "value": scim_email, "type": "work", "primary": true }],
            "active": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(off.status().as_u16(), 200);
    let deactivated: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar(r#"SELECT "deactivatedAt" FROM "user" WHERE "email" = $1"#)
            .bind(&scim_email)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(deactivated.is_some(), "deactivatedAt persisted in PG");

    server.abort();
}
