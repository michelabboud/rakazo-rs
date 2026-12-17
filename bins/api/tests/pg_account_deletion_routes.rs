//! ACC-25 acceptance (routes): `request-account-deletion`,
//! `delete-user` and its callback through the served auth
//! router on Postgres (cases 14–17). Production deleter
//! over the fake supervisor; mail captured by the
//! emulator. Gated like the other `pg_*` suites.

#![allow(dead_code, clippy::redundant_closure)]

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{HeaderMap, Method, Request, StatusCode, header},
    response::Response,
};
use rakazo_adapters::EmulatorEmail;
use rakazo_api::auth_routes::{
    AuthStore, DeletesAccount, PgAccountDeleter, auth_router_with_mailer_and_deletion,
};
use rakazo_api::auth_store_pg::PgAuthStore;
use rakazo_api::client_ip::ClientIp;
use rakazo_api::rpc_computer2::FakeSupervisor;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const SECRET: &str = "pg-account-deletion-routes-secret-32ch";
const PASSWORD: &str = "correct horse battery";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let _ = test_url();
    pg_test_schema::with_schema(move |pool| exercise(pool)).await;
}

struct Fixture {
    pool: PgPool,
    app: Router,
    emulator: EmulatorEmail,
    store: AuthStore,
}

fn fixture(pool: PgPool) -> Fixture {
    let emulator = EmulatorEmail::new();
    let pg = Arc::new(PgAuthStore::new(pool.clone()));
    let store = AuthStore::new_in_memory()
        .with_pg_backend(pg)
        .with_signup_policy(true, vec![])
        .with_secret(Some(SECRET.to_string()));
    store.set_email_enabled(true);
    let deleter: Arc<dyn DeletesAccount> = Arc::new(PgAccountDeleter::production(
        pool.clone(),
        Arc::new(FakeSupervisor::new()),
        None,
    ));
    let app = Router::new().nest(
        "/api/auth",
        auth_router_with_mailer_and_deletion(
            store.clone(),
            Arc::new(emulator.clone()),
            Some(deleter),
        ),
    );
    Fixture {
        pool,
        app,
        emulator,
        store,
    }
}

async fn call(
    fx: &Fixture,
    method: Method,
    path: &str,
    body: Value,
    cookie: Option<&str>,
    client: u8,
) -> (StatusCode, Value, HeaderMap) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(ConnectInfo(SocketAddr::from((
            [203, 0, 113, client],
            443,
        ))))
        .extension(ClientIp(Some(
            Ipv4Addr::new(203, 0, 113, client).into(),
        )))
        .body(Body::from(body.to_string()))
        .unwrap();
    if let Some(cookie) = cookie {
        request
            .headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
    }
    let response: Response = fx.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, headers)
}

async fn post(
    fx: &Fixture,
    path: &str,
    body: Value,
    cookie: Option<&str>,
    client: u8,
) -> (StatusCode, Value, HeaderMap) {
    call(fx, Method::POST, path, body, cookie, client).await
}

async fn get_session(fx: &Fixture, cookie: &str, client: u8) -> (StatusCode, Value) {
    let (status, value, _) = call(
        fx,
        Method::GET,
        "/api/auth/get-session",
        Value::Null,
        Some(cookie),
        client,
    )
    .await;
    (status, value)
}

/// The first captured mail after `before` whose text
/// carries `marker` (the OTP send is queued, the
/// deletion mail awaited; either way a stale recording
/// from an earlier send must not be read again).
async fn poll_mail(fx: &Fixture, before: usize, marker: &str) -> String {
    for _ in 0..100 {
        if let Some(mail) = fx
            .emulator
            .sent()
            .iter()
            .skip(before)
            .find(|mail| mail.text.contains(marker))
        {
            return mail.text.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no new mail containing {marker:?}");
}

fn code_from(text: &str) -> String {
    text.lines()
        .find(|line| line.len() == 6 && line.bytes().all(|byte| byte.is_ascii_digit()))
        .expect("mail carries a six-digit code")
        .to_owned()
}

fn token_from(text: &str) -> String {
    text.lines()
        .find(|line| {
            line.len() == 32
                && line
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .expect("mail carries a 32-char hex token")
        .to_owned()
}

/// Sign up a password account over the router; returns
/// (cookie, user id).
async fn signup_password(fx: &Fixture, email: &str, client: u8) -> (String, String) {
    let (status, body, _) = post(
        fx,
        "/api/auth/sign-up/email",
        json!({"email": email, "password": PASSWORD, "name": "Del Tester"}),
        None,
        client,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sign-up: {body}");
    let token = body["token"].as_str().unwrap().to_owned();
    let user_id = body["user"]["id"].as_str().unwrap().to_owned();
    (format!("better-auth.session_token={token}"), user_id)
}

/// Sign in (creating if needed) a passwordless account by
/// emailed OTP; returns (cookie, user id).
async fn otp_account(fx: &Fixture, email: &str, client: u8) -> (String, String) {
    let before = fx.emulator.sent_count();
    let (status, body, _) = post(
        fx,
        "/api/auth/email-otp/send-verification-otp",
        json!({"email": email, "type": "sign-in"}),
        None,
        client,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "send otp: {body}");
    let code = code_from(&poll_mail(fx, before, "sign in to Rakazo").await);
    let (status, body, _) = post(
        fx,
        "/api/auth/sign-in/email-otp",
        json!({"email": email, "otp": code}),
        None,
        client,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "otp sign-in: {body}");
    let token = body["token"].as_str().unwrap().to_owned();
    let user_id = body["user"]["id"].as_str().unwrap().to_owned();
    (format!("better-auth.session_token={token}"), user_id)
}

/// Session ids of the user, newest first.
async fn session_ids(pool: &PgPool, user_id: &str) -> Vec<String> {
    sqlx::query_scalar(
        r#"SELECT id FROM session WHERE "userId" = $1 ORDER BY "createdAt" DESC, id DESC"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .expect("session rows")
}

/// Record the fresh OIDC proof for this session (the same
/// verification write a reauth callback makes).
async fn record_proof(pool: &PgPool, session_id: &str, user_id: &str) {
    let now = chrono::Utc::now().timestamp_millis();
    PgAuthStore::new(pool.clone())
        .put_verification(
            &rakazo_auth::oidc_proof_key(session_id),
            user_id,
            now + 300_000,
            now,
        )
        .await
        .expect("record oidc proof");
}

/// Request a deletion code; returns the token from the mail.
async fn request_deletion_token(fx: &Fixture, cookie: &str, client: u8) -> String {
    let before = fx.emulator.sent_count();
    let (status, body, _) = post(
        fx,
        "/api/auth/request-account-deletion",
        json!({}),
        Some(cookie),
        client,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "request deletion: {body}");
    token_from(&poll_mail(fx, before, "delete your account").await)
}

fn error_text(body: &Value) -> (&str, &str) {
    (
        body["code"].as_str().unwrap_or_default(),
        body["message"].as_str().unwrap_or_default(),
    )
}

/// Case 14 (R4, R5, R10): a password account deletes
/// only with the right password; the cookie clears, the
/// old session dies, and the address can sign up again.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_delete_user_password_path() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id) = signup_password(&fx, "del-pw@example.test", 21).await;

        let (status, _, _) = post(&fx, "/api/auth/delete-user", json!({}), None, 21).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no session");

        for body in [
            json!({}),
            json!({"password": ""}),
            json!({"password": "wrong wrong wrong"}),
        ] {
            let (status, body, _) =
                post(&fx, "/api/auth/delete-user", body, Some(&cookie), 21).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "refused: {body}");
            assert_eq!(error_text(&body), ("INVALID_PASSWORD", "Invalid password"));
        }

        // A fresh provider proof does not replace the password.
        let sessions = session_ids(&pool, &user_id).await;
        record_proof(&pool, &sessions[0], &user_id).await;
        let (status, body, _) = post(
            &fx,
            "/api/auth/delete-user",
            json!({"password": "wrong wrong wrong"}),
            Some(&cookie),
            21,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "proof no substitute: {body}");

        let (status, body, headers) = post(
            &fx,
            "/api/auth/delete-user",
            json!({"password": PASSWORD, "callbackURL": "https://example.test/bye"}),
            Some(&cookie),
            21,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "deleted: {body}");
        assert_eq!(body["success"], true);
        assert_eq!(body["message"], "User deleted");
        let set_cookie = headers[header::SET_COOKIE].to_str().unwrap();
        assert!(set_cookie.contains("Max-Age=0"), "cookie cleared: {set_cookie}");

        let (status, body) = get_session(&fx, &cookie, 21).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_null(), "old token dead: {body}");

        let (_cookie2, user2) = signup_password(&fx, "del-pw@example.test", 22).await;
        assert_ne!(user2, user_id, "the address signs up again as a new account");
    })
    .await;
}

/// Case 15 (R6–R8), proof path: no proof refuses, this
/// session's proof deletes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_delete_user_proof_path() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id) = otp_account(&fx, "del-proof@example.test", 23).await;

        let (status, body, _) =
            post(&fx, "/api/auth/delete-user", json!({}), Some(&cookie), 23).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "no proof: {body}");
        assert_eq!(
            error_text(&body),
            (
                "REAUTHENTICATION_REQUIRED",
                "Sign in again or use an email code to delete your account"
            )
        );
        let (status, body) = get_session(&fx, &cookie, 23).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["user"]["id"], user_id, "account stays");

        let sessions = session_ids(&pool, &user_id).await;
        record_proof(&pool, &sessions[0], &user_id).await;
        let (status, body, _) =
            post(&fx, "/api/auth/delete-user", json!({}), Some(&cookie), 23).await;
        assert_eq!(status, StatusCode::OK, "proof deletes: {body}");

        let (status, body) = get_session(&fx, &cookie, 23).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_null(), "session gone with the account: {body}");
    })
    .await;
}

/// Case 15 (R7): a proof of another session does not
/// count for this one; the other session's own proof does.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_delete_user_other_session_proof() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie1, user_id) = otp_account(&fx, "del-other@example.test", 24).await;
        let sessions1 = session_ids(&pool, &user_id).await;
        let (cookie2, _) = otp_account(&fx, "del-other@example.test", 24).await;
        let sessions = session_ids(&pool, &user_id).await;
        assert_eq!(sessions.len(), 2, "two sessions stand");
        // Created-at ties make ordering unreliable; the
        // second session is the one the first sign-in
        // did not create.
        let session2 = sessions
            .iter()
            .find(|id| !sessions1.contains(id))
            .expect("the second sign-in's session");
        record_proof(&pool, session2, &user_id).await;

        let (status, body, _) =
            post(&fx, "/api/auth/delete-user", json!({}), Some(&cookie1), 24).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "foreign proof: {body}");
        assert_eq!(error_text(&body).0, "REAUTHENTICATION_REQUIRED");

        let (status, body, _) =
            post(&fx, "/api/auth/delete-user", json!({}), Some(&cookie2), 24).await;
        assert_eq!(status, StatusCode::OK, "own proof: {body}");
    })
    .await;
}

/// Case 15 (R6, R8): a mailed code deletes once — a
/// foreign attempt consumes it, the GET callback refuses
/// without consuming, and a query token counts for
/// nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_delete_user_mail_code_path() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie_a, _a) = otp_account(&fx, "del-code-a@example.test", 25).await;
        let (cookie_b, _b) = otp_account(&fx, "del-code-b@example.test", 25).await;

        let token_a = request_deletion_token(&fx, &cookie_a, 25).await;
        let (status, body, _) = post(
            &fx,
            "/api/auth/delete-user",
            json!({"token": token_a}),
            Some(&cookie_b),
            25,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "foreign token: {body}");
        assert_eq!(error_text(&body), ("INVALID_TOKEN", "Invalid token"));

        let (status, body, _) = post(
            &fx,
            "/api/auth/delete-user",
            json!({"token": token_a}),
            Some(&cookie_a),
            25,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "consumed: {body}");

        let token2 = request_deletion_token(&fx, &cookie_a, 25).await;
        let (status, _, _) = call(
            &fx,
            Method::GET,
            &format!("/api/auth/delete-user/callback?token={token2}"),
            Value::Null,
            Some(&cookie_a),
            25,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "GET callback always refuses");

        let (status, body, _) = post(
            &fx,
            &format!("/api/auth/delete-user?token={token2}"),
            json!({}),
            Some(&cookie_a),
            25,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "query token ignored: {body}");
        assert_eq!(error_text(&body).0, "REAUTHENTICATION_REQUIRED");

        let (status, body, _) = post(
            &fx,
            "/api/auth/delete-user",
            json!({"token": token2}),
            Some(&cookie_a),
            25,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body token still works: {body}");
    })
    .await;
}

/// Case 15 (R6): an expired code is refused.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_delete_user_expired_code() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id) = otp_account(&fx, "del-expired@example.test", 26).await;
        let token = request_deletion_token(&fx, &cookie, 26).await;
        let now = chrono::Utc::now().timestamp_millis();
        PgAuthStore::new(pool.clone())
            .put_verification(
                &format!("delete-account-{token}"),
                &user_id,
                now - 1_000,
                now,
            )
            .await
            .expect("expire the token row");

        let (status, body, _) = post(
            &fx,
            "/api/auth/delete-user",
            json!({"token": token}),
            Some(&cookie),
            26,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "expired: {body}");
        assert_eq!(error_text(&body), ("INVALID_TOKEN", "Invalid token"));

        let (status, body) = get_session(&fx, &cookie, 26).await;
        assert_eq!(body["user"]["id"], user_id, "account stays: {status}");
    })
    .await;
}

/// Case 16 (R1–R3): the request guards — password
/// account and no mail both 400 without a code; the
/// stored row holds no readable code; the fourth
/// request in the window is 429.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_request_account_deletion_guards() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());

        let (pw_cookie, _) = signup_password(&fx, "del-req-pw@example.test", 27).await;
        let (status, body, _) = post(
            &fx,
            "/api/auth/request-account-deletion",
            json!({}),
            Some(&pw_cookie),
            27,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "password account: {body}");
        assert_eq!(
            error_text(&body),
            ("EMAIL_DELETION_UNAVAILABLE", "Email deletion is not available")
        );

        let (cookie, user_id) = otp_account(&fx, "del-req@example.test", 28).await;
        fx.store.set_email_enabled(false);
        // A separate client bucket: the middleware counts
        // this refused request too, and the window below
        // is measured on client 28.
        let (status, body, _) = post(
            &fx,
            "/api/auth/request-account-deletion",
            json!({}),
            Some(&cookie),
            30,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "no mail: {body}");
        assert_eq!(error_text(&body).0, "EMAIL_DELETION_UNAVAILABLE");
        fx.store.set_email_enabled(true);

        let mut last_token = String::new();
        for _ in 0..3 {
            last_token = request_deletion_token(&fx, &cookie, 28).await;
        }
        assert_eq!(last_token.len(), 32, "token shape: {last_token}");

        let identifiers: Vec<String> = sqlx::query_scalar(
            r#"SELECT identifier FROM "verification""#,
        )
        .fetch_all(&pool)
        .await
        .expect("verification identifiers");
        assert!(
            identifiers.iter().all(|id| !id.contains(&last_token)),
            "no row holds the readable code: {identifiers:?}"
        );
        let holders: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM "verification" WHERE value = $1"#,
        )
        .bind(&user_id)
        .fetch_one(&pool)
        .await
        .expect("token rows for the user");
        assert!(holders >= 3, "three open codes stand: {holders}");

        let (status, body, _) = post(
            &fx,
            "/api/auth/request-account-deletion",
            json!({}),
            Some(&cookie),
            28,
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "fourth: {body}");
    })
    .await;
}

/// Case 17 (R9): when the content refuses (C4), the
/// route answers 409 with its text and the session
/// still works.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_delete_user_content_refusal_keeps_session() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id) = signup_password(&fx, "del-refused@example.test", 29).await;

        let org: String = sqlx::query_scalar(
            r#"SELECT "organizationId" FROM member
               WHERE "userId" = $1 AND role = 'owner'
               ORDER BY "createdAt" LIMIT 1"#,
        )
        .bind(&user_id)
        .fetch_one(&pool)
        .await
        .expect("the signup organization");
        sqlx::query(
            r#"INSERT INTO "user" (id, name, email, "emailVerified", "updatedAt")
               VALUES ('del-refused-other', 'Other', 'del-refused-other@example.test', true, now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, 'del-refused-other', 'member', now())"#,
        )
        .bind(format!("mem-{org}-other"))
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();

        let (status, body, _) = post(
            &fx,
            "/api/auth/delete-user",
            json!({"password": PASSWORD}),
            Some(&cookie),
            29,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "C4 refuses: {body}");
        assert_eq!(
            body["message"],
            "Remove the other members of your organization before deleting your account"
        );

        let (status, body) = get_session(&fx, &cookie, 29).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["user"]["id"], user_id, "session still works");
        let alive: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM "user" WHERE id = $1)"#,
        )
        .bind(&user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(alive, "account stays");
    })
    .await;
}



