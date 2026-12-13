use std::{net::{Ipv4Addr, SocketAddr}, sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use rakazo_adapters::EmulatorEmail;
use rakazo_api::{
    app::{AppState, live_router},
    auth_routes::{AuthMailQueue, AuthStore, auth_router},
    client_ip::ClientIp,
};
use serde_json::{Value, json};
use tower::ServiceExt;

const RESET: &str = "/api/auth/request-password-reset";
const COMPLETE_RESET: &str = "/api/auth/reset-password";
const OTP_ISSUE: &str = "/api/auth/email-otp/send-verification-otp";
const OTP_SIGN_IN: &str = "/api/auth/sign-in/email-otp";
const PASSWORD_SIGN_IN: &str = "/api/auth/sign-in/email";
const SIGN_UP: &str = "/api/auth/sign-up/email";
const KNOWN: &str = "member@example.test";
const UNKNOWN: &str = "guest@example.test";
const PASSWORD: &str = "test-account-password";
const WRONG_PASSWORD: &str = "different-test-password";

fn request(method: Method, path: &str, body: Value, client: u8) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(ConnectInfo(SocketAddr::from(([203, 0, 113, client], 443))))
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn post(app: &Router, path: &str, body: Value, client: u8) -> Response {
    app.clone()
        .oneshot(request(Method::POST, path, body, client))
        .await
        .unwrap()
}

async fn auth_fixture_post(app: &Router, path: &str, body: Value, client: u8) -> Response {
    browser_post(app, path, body, client, None).await
}

async fn browser_post(
    app: &Router, path: &str, body: Value, client: u8, cookie: Option<&str>,
) -> Response {
    let mut request = request(Method::POST, path, body, client);
    request.extensions_mut().insert(ClientIp(Some(Ipv4Addr::new(203, 0, 113, client).into())));
    if let Some(cookie) = cookie {
        request.headers_mut().insert(header::COOKIE, cookie.parse().unwrap());
    }
    app.clone().oneshot(request).await.unwrap()
}

fn browser_cookie(response: &Response) -> Option<&str> {
    response.headers().get_all(header::SET_COOKIE).iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .find(|pair| pair.starts_with("rakazo.auth-browser=") || pair.starts_with("__Host-rakazo.auth-browser="))
}

async fn response_body(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
}

async fn limited(response: Response) {
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry = &response.headers()[header::RETRY_AFTER];
    assert_eq!(retry, response.headers()["x-retry-after"]);
    assert!(retry.to_str().unwrap().parse::<u64>().unwrap() > 0);
    let body = response_body(response).await;
    assert_eq!(body["status"], 429);
    assert_eq!(body["code"], "TOO_MANY_REQUESTS");
}

#[tokio::test]
async fn password_reset_address_reaches_its_mail_limit() {
    let app = live_router(AppState::without_database());
    for client in 1..=5 {
        let response = post(&app, RESET, json!({"email": UNKNOWN}), client).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    limited(post(&app, RESET, json!({"email": " Guest@Example.Test "}), 6).await).await;
}

#[tokio::test]
async fn password_reset_completion_has_a_client_limit() {
    let app = live_router(AppState::without_database());
    let body = json!({"token": "invalid-fixture-token", "newPassword": PASSWORD});
    for _ in 0..10 {
        let response = post(&app, COMPLETE_RESET, body.clone(), 1).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    limited(post(&app, COMPLETE_RESET, body.clone(), 1).await).await;
    assert_eq!(
        post(&app, COMPLETE_RESET, body, 2).await.status(),
        StatusCode::BAD_REQUEST,
    );
}

#[tokio::test]
async fn password_reset_and_code_limits_return_equal_answers_for_known_and_unknown_addresses() {
    let app = live_router(AppState::without_database());
    let response = post(&app, SIGN_UP, json!({"email": KNOWN, "password": PASSWORD}), 1).await;
    assert_eq!(response.status(), StatusCode::OK);

    for path in [RESET, OTP_ISSUE] {
        for client in 1..=5 {
            let known = post(&app, path, json!({"email": KNOWN}), client).await;
            let unknown = post(&app, path, json!({"email": UNKNOWN}), client).await;
            assert_eq!(known.status(), StatusCode::OK);
            assert_eq!(known.status(), unknown.status());
            assert_eq!(response_body(known).await, response_body(unknown).await);
        }
        let known = post(&app, path, json!({"email": KNOWN}), 6).await;
        let unknown = post(&app, path, json!({"email": UNKNOWN}), 7).await;
        assert_eq!(known.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(known.status(), unknown.status());
        assert_eq!(response_body(known).await, response_body(unknown).await);
    }
}

#[tokio::test]
async fn browser_origin_is_checked_before_the_client_quota() {
    let app = live_router(AppState::without_database());
    for _ in 0..12 {
        let mut request = request(Method::POST, PASSWORD_SIGN_IN, json!({}), 1);
        request.headers_mut().insert(header::ORIGIN, "https://outside.example.test".parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response_body(response).await["code"], "INVALID_ORIGIN");
    }
    for _ in 0..10 {
        let response = post(&app, PASSWORD_SIGN_IN, json!({}), 1).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    limited(post(&app, PASSWORD_SIGN_IN, json!({}), 1).await).await;
}

#[tokio::test]
async fn forwarding_header_from_a_direct_peer_does_not_change_its_quota() {
    let app = live_router(AppState::without_database());
    for hop in 1..=10 {
        let mut request = request(Method::POST, PASSWORD_SIGN_IN, json!({}), 1);
        request.headers_mut().insert("x-forwarded-for", format!("198.51.100.{hop}").parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    let mut request = request(Method::POST, PASSWORD_SIGN_IN, json!({}), 1);
    request.headers_mut().insert("x-forwarded-for", "198.51.100.11".parse().unwrap());
    limited(app.clone().oneshot(request).await.unwrap()).await;
    assert_eq!(
        post(&app, PASSWORD_SIGN_IN, json!({}), 2).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_requests_share_one_client_quota() {
    let app = live_router(AppState::without_database());
    let tasks = (0..20).map(|_| {
        let app = app.clone();
        tokio::spawn(async move {
            post(&app, PASSWORD_SIGN_IN, json!({}), 1).await.status()
        })
    });
    let mut handler_responses = 0;
    let mut denied = 0;
    for result in futures_util::future::join_all(tasks).await {
        match result.unwrap() {
            StatusCode::UNPROCESSABLE_ENTITY => handler_responses += 1,
            StatusCode::TOO_MANY_REQUESTS => denied += 1,
            status => panic!("unexpected sign-in status {status}"),
        }
    }
    assert_eq!((handler_responses, denied), (10, 10));
}

#[tokio::test]
async fn mounted_routes_have_their_own_client_quotas() {
    let app = live_router(AppState::without_database());
    for (path, max, method) in [
        ("/confirm-identity", 10, Method::POST),
        ("/request-identity-code", 3, Method::POST),
        ("/passkey/verify-registration", 10, Method::POST),
        ("/passkey/verify-authentication", 10, Method::POST),
        ("/passkey/generate-authenticate-options", 30, Method::GET),
        ("/mobile-passkey/start", 30, Method::POST),
        ("/mobile-passkey/exchange", 10, Method::POST),
        ("/sign-up/email", 10, Method::POST),
        ("/sign-in/email-otp", 10, Method::POST),
        ("/request-password-reset", 10, Method::POST),
        ("/email-otp/send-verification-otp", 10, Method::POST),
    ] {
        let path = format!("/api/auth{path}");
        for _ in 0..max {
            let response = app.clone().oneshot(request(method.clone(), &path, json!({}), 1)).await.unwrap();
            assert_ne!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
        }
        let response = app.clone().oneshot(request(method, &path, json!({}), 1)).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
    }
    let alias = post(&app, "/api/auth/sign-in/passkey", json!({}), 1).await;
    assert_eq!(alias.status(), StatusCode::TOO_MANY_REQUESTS);
    let post_options = post(&app, "/api/auth/passkey/generate-authenticate-options", json!({}), 1).await;
    assert_eq!(post_options.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn password_limit_is_address_wide_and_email_code_sign_in_stays_available() {
    let mailer = Arc::new(EmulatorEmail::new());
    let queue = AuthMailQueue::new(mailer.clone());
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    store.sign_up(KNOWN, PASSWORD, None, chrono::Utc::now().timestamp()).await.unwrap();
    let app = queue.build_router(|| Router::new().nest("/api/auth", auth_router(store)));

    for client in 1..=20 {
        let known = auth_fixture_post(&app, PASSWORD_SIGN_IN, json!({"email": KNOWN, "password": WRONG_PASSWORD}), client).await;
        let unknown = auth_fixture_post(&app, PASSWORD_SIGN_IN, json!({"email": UNKNOWN, "password": WRONG_PASSWORD}), client).await;
        assert_eq!(known.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(known.status(), unknown.status());
        assert_eq!(response_body(known).await, response_body(unknown).await);
    }
    limited(auth_fixture_post(&app, PASSWORD_SIGN_IN, json!({"email": " MEMBER@Example.Test ", "password": PASSWORD}), 21).await).await;
    limited(auth_fixture_post(&app, PASSWORD_SIGN_IN, json!({"email": UNKNOWN, "password": WRONG_PASSWORD}), 22).await).await;

    let send = auth_fixture_post(&app, OTP_ISSUE, json!({"email": KNOWN, "type": "sign-in"}), 21).await;
    assert_eq!(send.status(), StatusCode::OK);
    queue.drain().await;
    let messages = mailer.sent();
    let code = messages[0].text.lines().find(|line| {
        line.len() == 6 && line.bytes().all(|byte| byte.is_ascii_digit())
    }).expect("delivery contains a code");
    let signed_in = auth_fixture_post(&app, OTP_SIGN_IN, json!({"email": KNOWN, "otp": code}), 21).await;
    assert_eq!(signed_in.status(), StatusCode::OK);
    assert!(browser_cookie(&signed_in).is_some());
}

#[tokio::test]
async fn correct_password_resets_failures() {
    let app = live_router(AppState::without_database());
    assert_eq!(
        post(&app, SIGN_UP, json!({"email": KNOWN, "password": PASSWORD}), 1).await.status(),
        StatusCode::OK,
    );
    for client in 1..20 {
        let denied = post(&app, PASSWORD_SIGN_IN, json!({"email": KNOWN, "password": WRONG_PASSWORD}), client).await;
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }
    let accepted = post(&app, PASSWORD_SIGN_IN, json!({"email": KNOWN, "password": PASSWORD}), 20).await;
    assert_eq!(accepted.status(), StatusCode::OK);
    for client in [21, 22] {
        let denied = post(&app, PASSWORD_SIGN_IN, json!({"email": KNOWN, "password": WRONG_PASSWORD}), client).await;
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn password_signup_and_resend_share_the_verification_mail_quota() {
    let mailer = Arc::new(EmulatorEmail::new());
    let queue = AuthMailQueue::new(mailer.clone());
    let store = AuthStore::new_in_memory()
        .with_signup_policy(true, vec!["@example.test".into()])
        .with_email_enabled(true);
    let app = queue.build_router(|| Router::new().nest("/api/auth", auth_router(store)));

    let body = json!({"email": KNOWN, "password": PASSWORD});
    assert_eq!(auth_fixture_post(&app, SIGN_UP, body.clone(), 1).await.status(), StatusCode::OK);
    for client in 2..=5 {
        let response = auth_fixture_post(&app, PASSWORD_SIGN_IN, body.clone(), client).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response_body(response).await["code"], "EMAIL_NOT_VERIFIED");
    }
    limited(auth_fixture_post(&app, PASSWORD_SIGN_IN, body.clone(), 6).await).await;
    limited(auth_fixture_post(&app, SIGN_UP, body, 7).await).await;
    queue.drain().await;
    assert_eq!(mailer.sent().len(), 5);
}

#[tokio::test]
async fn verified_returning_browser_keeps_its_password_and_mail_allowance() {
    let queue = AuthMailQueue::new(Arc::new(EmulatorEmail::new()));
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    let now = chrono::Utc::now().timestamp();
    store.sign_up(KNOWN, PASSWORD, None, now).await.unwrap();
    let reset = store.request_password_reset(KNOWN, now).await.unwrap().unwrap();
    store.reset_password(&reset, PASSWORD, now).await.unwrap();
    let app = queue.build_router(|| Router::new().nest("/api/auth", auth_router(store)));
    let credentials = json!({"email": KNOWN, "password": PASSWORD});
    let first = auth_fixture_post(&app, PASSWORD_SIGN_IN, credentials.clone(), 1).await;
    assert_eq!(first.status(), StatusCode::OK);
    let first = browser_cookie(&first).unwrap();

    for client in 1..=20 {
        let wrong = json!({"email": KNOWN, "password": WRONG_PASSWORD});
        assert_eq!(
            auth_fixture_post(&app, PASSWORD_SIGN_IN, wrong, client).await.status(),
            StatusCode::UNAUTHORIZED,
        );
    }
    let changed = format!("{first}x");
    limited(browser_post(&app, PASSWORD_SIGN_IN, credentials.clone(), 21, Some(&changed)).await).await;
    let refreshed = browser_post(&app, PASSWORD_SIGN_IN, credentials, 22, Some(first)).await;
    assert_eq!(refreshed.status(), StatusCode::OK);
    let refreshed = browser_cookie(&refreshed).unwrap();

    let body = json!({"email": KNOWN});
    for cookie in [None, Some(first)] {
        for client in 1..=5 {
            assert_eq!(browser_post(&app, RESET, body.clone(), client, cookie).await.status(), StatusCode::OK);
        }
        limited(browser_post(&app, RESET, body.clone(), 6, cookie).await).await;
    }
    limited(browser_post(&app, RESET, body, 7, Some(refreshed)).await).await;

    for client in 1..=5 {
        let foreign = json!({"email": UNKNOWN});
        assert_eq!(auth_fixture_post(&app, RESET, foreign, client).await.status(), StatusCode::OK);
    }
    limited(browser_post(&app, RESET, json!({"email": UNKNOWN}), 8, Some(refreshed)).await).await;

    let session = app.oneshot(Request::get("/api/auth/get-session")
        .header(header::COOKIE, first).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response_body(session).await, Value::Null);
    queue.drain().await;
}

#[tokio::test]
async fn successful_password_reset_clears_anonymous_failures_and_consumes_its_token() {
    let queue = AuthMailQueue::new(Arc::new(EmulatorEmail::new()));
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    let now = chrono::Utc::now().timestamp();
    store.sign_up(KNOWN, PASSWORD, None, now).await.unwrap();
    let token = store.request_password_reset(KNOWN, now).await.unwrap().unwrap();
    let app = queue.build_router(|| Router::new().nest("/api/auth", auth_router(store)));
    let wrong = json!({"email": KNOWN, "password": WRONG_PASSWORD});
    for client in 1..=20 {
        assert_eq!(
            auth_fixture_post(&app, PASSWORD_SIGN_IN, wrong.clone(), client).await.status(),
            StatusCode::UNAUTHORIZED,
        );
    }
    let invalid = json!({"token": "invalid-fixture-token", "newPassword": PASSWORD});
    assert_eq!(auth_fixture_post(&app, COMPLETE_RESET, invalid, 21).await.status(), StatusCode::BAD_REQUEST);
    limited(auth_fixture_post(&app, PASSWORD_SIGN_IN, wrong, 21).await).await;

    let reset = json!({"token": token, "newPassword": "new-test-password"});
    let (first, second) = tokio::join!(
        auth_fixture_post(&app, COMPLETE_RESET, reset.clone(), 22),
        auth_fixture_post(&app, COMPLETE_RESET, reset, 23),
    );
    let mut statuses = [first.status(), second.status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::BAD_REQUEST]);
    let credentials = json!({"email": KNOWN, "password": "new-test-password"});
    assert_eq!(
        auth_fixture_post(&app, PASSWORD_SIGN_IN, credentials, 24).await.status(),
        StatusCode::OK,
    );
}

#[tokio::test]
async fn postgres_startup_requires_the_shared_auth_secret_when_limits_are_enabled() {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rakazo-api"));
    command.env_clear()
        .env("RAKAZO_STORE", "postgres")
        .env("NODE_ENV", "test")
        .env("DATABASE_URL", "postgres://localhost/rate_limit_test")
        .env("AUTH_RATE_LIMIT_ENABLED", "true")
        .env("API_PORT", "0")
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await.unwrap().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("BETTER_AUTH_SECRET is required for shared authentication rate limits"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("api bind failed") && !stdout.contains("rakazo-api listening"));
}

#[tokio::test]
async fn invalid_limit_configuration_stops_startup_before_binding() {
    for (setting, value) in [
        ("TRUSTED_PROXIES", "10.0.0.0/33"),
        ("TRUSTED_PROXIES", "none, 127.0.0.1"),
        ("CLIENT_IP_HEADER", "invalid name"),
        ("AUTH_RATE_LIMIT_ENABLED", "enabled"),
    ] {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rakazo-api"));
        command.env_clear().env("API_PORT", "0").env(setting, value).kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(60), command.output())
            .await.unwrap().unwrap();
        assert!(!output.status.success(), "{setting}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(setting), "{setting}");
        assert!(!stdout.contains("api bind failed") && !stdout.contains("rakazo-api listening"));
    }
}
