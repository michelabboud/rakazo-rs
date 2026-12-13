use super::*;

use std::{
    env::VarError,
    sync::atomic::{AtomicI64, Ordering},
};

use axum::{body::Body, http::{Request, StatusCode}};
use futures_util::future::join_all;
use tower::ServiceExt;

use crate::auth_routes::{AuthStore, auth_router_with_limits};

const FIXTURE_SECRET: &str = "test-only-shared-mailbox-limit-key";
const EMAIL: &str = "person@example.test";
const RESET: &str = "/api/auth/request-password-reset";
pub(super) const CLOCK_START_MS: i64 = 1_000_000;

fn with_clock(
    pool: Option<PgPool>,
    now: Arc<AtomicI64>,
) -> AuthRateLimits {
    let mut limits = AuthRateLimits::new(true, pool, Some(FIXTURE_SECRET)).unwrap();
    Arc::get_mut(limits.0.as_mut().unwrap()).unwrap().clock = Clock::Injected(now);
    limits
}

fn advance(now: &AtomicI64, elapsed: i64) {
    now.fetch_add(elapsed, Ordering::Relaxed);
}

async fn email_request(router: axum::Router) -> Response {
    router.oneshot(
        Request::post(RESET)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"email":"person@example.test"}"#))
            .unwrap(),
    )
    .await
    .unwrap()
}

#[test]
fn switch_recognizes_server_flags_and_invalid_values() {
    assert!(parse_enabled(Err(VarError::NotPresent)).unwrap());
    for value in ["", "   ", "TrUe", " 1 "] {
        assert!(parse_enabled(Ok(value.into())).unwrap());
    }
    for value in [" false ", "0"] {
        assert!(!parse_enabled(Ok(value.into())).unwrap());
    }
    assert!(parse_enabled(Ok("enabled".to_owned())).is_err());
    assert!(parse_enabled(Err(VarError::NotUnicode("fixture".into()))).is_err());
}

#[tokio::test]
async fn switch_disables_every_counter_even_without_a_store() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/rate_limit_test")
        .unwrap();
    pool.close().await;
    let limits = AuthRateLimits::new(false, Some(pool), None).unwrap();
    for _ in 0..PASSWORD_LIMIT.max + 1 {
        assert!(limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap().is_none());
        assert_eq!(limits.check_mail(MailKind::PasswordReset, EMAIL, &HeaderMap::new()).await, Ok(()));
    }
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    let router = axum::Router::new().nest("/api/auth", auth_router_with_limits(store, limits));
    for _ in 0..CREDENTIAL_LIMIT.max + 1 {
        assert_eq!(email_request(router.clone()).await.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn unavailable_store_blocks_the_route() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/rate_limit_test")
        .unwrap();
    pool.close().await;
    let limits = AuthRateLimits::new(true, Some(pool), Some(FIXTURE_SECRET)).unwrap();
    assert_eq!(
        limits.check_mail(MailKind::PasswordReset, EMAIL, &HeaderMap::new()).await,
        Err(LimitError::Unavailable),
    );
    assert!(matches!(limits.reserve_password(EMAIL, &HeaderMap::new()).await, Err(LimitError::Unavailable)));
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    let router = axum::Router::new().nest("/api/auth", auth_router_with_limits(store, limits));
    let response = email_request(router).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[header::RETRY_AFTER], "5");
    let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"code":"SERVICE_UNAVAILABLE","message":"Service Unavailable","status":503}),
    );
}

#[tokio::test]
async fn client_quota_groups_ipv6_by_prefix_and_reopens_at_expiry() {
    let now = Arc::new(AtomicI64::new(CLOCK_START_MS));
    let limits = with_clock(None, now.clone());
    let route = "/sign-in/email";
    let first = "2001:db8:1:2::1111".parse().unwrap();
    let same_prefix = "2001:db8:1:2:ffff::2".parse().unwrap();
    let different_prefix = "2001:db8:1:3::1".parse().unwrap();
    for _ in 0..CREDENTIAL_LIMIT.max {
        assert_eq!(limits.check_client(route, CREDENTIAL_LIMIT, Some(first)).await, Ok(()));
        assert_eq!(limits.check_client(route, CREDENTIAL_LIMIT, None).await, Ok(()));
    }
    assert_eq!(
        limits.check_client(route, CREDENTIAL_LIMIT, Some(same_prefix)).await,
        Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS)),
    );
    assert_eq!(
        limits.check_client(route, CREDENTIAL_LIMIT, None).await,
        Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS)),
    );
    assert_eq!(limits.check_client(route, CREDENTIAL_LIMIT, Some(different_prefix)).await, Ok(()));
    advance(&now, SIGN_IN_WINDOW_MS - 1);
    assert_eq!(
        limits.check_client(route, CREDENTIAL_LIMIT, Some(same_prefix)).await,
        Err(LimitError::RetryAfter(1)),
    );
    advance(&now, 1);
    assert_eq!(limits.check_client(route, CREDENTIAL_LIMIT, Some(same_prefix)).await, Ok(()));
    assert_eq!(limits.check_client(route, CREDENTIAL_LIMIT, None).await, Ok(()));
}

#[tokio::test]
async fn mail_limits_are_independent_and_keep_a_full_window_between_batches() {
    let now = Arc::new(AtomicI64::new(CLOCK_START_MS));
    let limits = with_clock(None, now.clone());
    let inner = limits.0.as_ref().unwrap();
    let code_key = inner.email_key(MailKind::SignInCode.scope(), EMAIL);
    assert!(!code_key.contains(EMAIL));
    assert_ne!(code_key, inner.email_key(MailKind::PasswordReset.scope(), EMAIL));
    for _ in 0..MAIL_LIMIT.max - 1 {
        assert_eq!(limits.check_mail(MailKind::SignInCode, EMAIL, &HeaderMap::new()).await, Ok(()));
    }
    advance(&now, SIGN_IN_WINDOW_MS / 2);
    assert_eq!(limits.check_mail(MailKind::SignInCode, EMAIL, &HeaderMap::new()).await, Ok(()));
    assert_eq!(limits.check_mail(MailKind::Verification, EMAIL, &HeaderMap::new()).await, Ok(()));
    assert_eq!(limits.check_mail(MailKind::IdentityCode, EMAIL, &HeaderMap::new()).await, Ok(()));
    assert_eq!(limits.check_mail(MailKind::PasswordReset, EMAIL, &HeaderMap::new()).await, Ok(()));
    advance(&now, SIGN_IN_WINDOW_MS - 1);
    assert_eq!(limits.check_mail(MailKind::SignInCode, EMAIL, &HeaderMap::new()).await, Err(LimitError::RetryAfter(1)));
    advance(&now, 1);
    assert_eq!(limits.check_mail(MailKind::SignInCode, EMAIL, &HeaderMap::new()).await, Ok(()));
}

#[test]
fn full_memory_store_keeps_active_keys_and_reclaims_expired_ones() {
    let mut store = Memory::new(2);
    let now = CLOCK_START_MS;
    for _ in 0..CHALLENGE_LIMIT.max {
        assert_eq!(store.check("first", CHALLENGE_LIMIT, now), Ok(()));
    }
    assert_eq!(store.check("second", CREDENTIAL_LIMIT, now), Ok(()));
    assert_eq!(store.check("third", CREDENTIAL_LIMIT, now), Err(LimitError::Unavailable));
    assert_eq!(
        store.check("first", CHALLENGE_LIMIT, now),
        Err(LimitError::RetryAfter(CHALLENGE_WINDOW_MS)),
    );
    assert_eq!(store.check("third", CREDENTIAL_LIMIT, now + CHALLENGE_WINDOW_MS), Ok(()));
    assert_eq!(store.entries.len(), 2);
}

#[test]
fn password_identifier_failure_never_uses_counter_capacity() {
    let mut store = Memory::new(1);
    let now = CLOCK_START_MS;
    assert_eq!(
        store.reserve_password("first", now, || Err(LimitError::Unavailable)),
        Err(LimitError::Unavailable),
    );
    assert_eq!(
        store.reserve_password("second", now, || Ok("generation".to_owned())),
        Ok("generation".to_owned()),
    );
}

#[tokio::test]
async fn full_client_and_address_stores_keep_separate_capacity() {
    let mut limits = with_clock(None, Arc::new(AtomicI64::new(CLOCK_START_MS)));
    let inner = Arc::get_mut(limits.0.as_mut().unwrap()).unwrap();
    inner.backend = Backend::Memory {
        clients: Mutex::new(Memory::new(1)),
        addresses: Mutex::new(Memory::new(1)),
    };
    let headers = HeaderMap::new();
    limits.check_client("/reset-password", CREDENTIAL_LIMIT, None).await.unwrap();
    assert_eq!(
        limits.check_client("/sign-in/email", CREDENTIAL_LIMIT, None).await,
        Err(LimitError::Unavailable),
    );
    assert_eq!(limits.check_mail(MailKind::SignInCode, EMAIL, &headers).await, Ok(()));
    assert_eq!(
        limits.check_mail(MailKind::PasswordReset, EMAIL, &headers).await,
        Err(LimitError::Unavailable),
    );
    assert_eq!(limits.check_client("/reset-password", CREDENTIAL_LIMIT, None).await, Ok(()));
}

#[tokio::test]
async fn unverified_password_sign_in_has_no_browser_allowance_while_mail_is_delivered() {
    let limits = with_clock(None, Arc::new(AtomicI64::new(CLOCK_START_MS)));
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]).with_email_enabled(true);
    store.sign_up(EMAIL, "test-password", None, crate::auth_routes::now_unix()).await.unwrap();
    let router = axum::Router::new().nest("/api/auth", auth_router_with_limits(store.clone(), limits));
    let sign_in = || {
        Request::post("/api/auth/sign-in/email")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::json!({"email": EMAIL, "password": "test-password"}).to_string()))
            .unwrap()
    };
    let response = router.clone().oneshot(sign_in()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(browser_cookie(&response).is_none());

    let now = crate::auth_routes::now_unix();
    let token = store.request_password_reset(EMAIL, now).await.unwrap().unwrap();
    store.reset_password(&token, "test-password", now).await.unwrap();
    let response = router.oneshot(sign_in()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(browser_cookie(&response).is_some());
}

#[tokio::test]
async fn unverified_browser_keeps_its_allowance_when_mail_is_not_delivered() {
    let limits = with_clock(None, Arc::new(AtomicI64::new(CLOCK_START_MS)));
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]).with_email_enabled(false);
    let (user, _, _) = store.sign_up(EMAIL, "test-password", None, crate::auth_routes::now_unix()).await.unwrap();
    assert!(!user.email_verified);
    let router = axum::Router::new().nest("/api/auth", auth_router_with_limits(store, limits.clone()));
    let sign_in = |cookie: Option<String>| {
        let mut request = Request::post("/api/auth/sign-in/email").header(header::CONTENT_TYPE, "application/json");
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request
            .body(Body::from(serde_json::json!({"email": EMAIL, "password": "test-password"}).to_string()))
            .unwrap()
    };
    let response = router.clone().oneshot(sign_in(None)).await.unwrap();
    let cookie = browser_cookie(&response).expect("browser allowance").to_owned();

    for _ in 0..PASSWORD_LIMIT.max {
        let attempt = limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap();
        limits.finish_password(attempt, PasswordOutcome::Failure).await.unwrap();
    }
    let anonymous = router.clone().oneshot(sign_in(None)).await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::TOO_MANY_REQUESTS);
    let returning = router.oneshot(sign_in(Some(cookie))).await.unwrap();
    assert_eq!(returning.status(), StatusCode::OK);
}

fn browser_cookie(response: &Response) -> Option<&str> {
    response.headers().get_all(header::SET_COOKIE).iter()
        .filter_map(|cookie| cookie.to_str().ok()?.split(';').next())
        .find(|pair| pair.starts_with("rakazo.auth-browser="))
}

#[tokio::test]
async fn cookie_free_sign_ins_have_at_most_eight_browser_counter_keys() {
    let limits = with_clock(None, Arc::new(AtomicI64::new(CLOCK_START_MS)));
    let inner = limits.0.as_ref().unwrap();
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]).with_email_enabled(true);
    let now = crate::auth_routes::now_unix();
    let otp = store.issue_otp(EMAIL, now).await.unwrap();
    store.verify_otp(EMAIL, &otp, None, now).await.unwrap();
    let router = axum::Router::new().nest("/api/auth", auth_router_with_limits(store.clone(), limits.clone()));
    let anonymous = inner.browser_counter_key(PASSWORD_SCOPE, EMAIL, &HeaderMap::new());
    let mut keys = std::collections::HashSet::new();
    for client in 0..=u8::MAX {
        let otp = store.issue_otp(EMAIL, crate::auth_routes::now_unix()).await.unwrap();
        let request = Request::post("/api/auth/sign-in/email-otp")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(ClientIp(Some(std::net::Ipv4Addr::new(192, 0, 2, client).into())))
            .body(Body::from(serde_json::json!({"email": EMAIL, "otp": otp}).to_string()))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, browser_cookie(&response).unwrap().parse().unwrap());
        let key = inner.browser_counter_key(PASSWORD_SCOPE, EMAIL, &headers);
        assert!(key != anonymous, "sign-in should give a browser allowance");
        keys.insert(key);
    }
    assert!(keys.len() <= 8, "issued {} browser counter keys for one address", keys.len());
}

#[tokio::test]
async fn distinct_browser_slots_have_separate_password_and_mail_counters() {
    let limits = with_clock(None, Arc::new(AtomicI64::new(CLOCK_START_MS)));
    let inner = limits.0.as_ref().unwrap();
    let anonymous = HeaderMap::new();
    let address = inner.address_digest(browser::ADDRESS_SCOPE, EMAIL);
    let expiry = crate::auth_routes::now_unix() + chrono::TimeDelta::days(1).num_seconds();
    let first = inner.browser.signed_claim_headers(&format!("{address}:0:{expiry}"));
    let second = inner.browser.signed_claim_headers(&format!("{address}:1:{expiry}"));
    for _ in 0..PASSWORD_LIMIT.max {
        let attempt = limits.reserve_password(EMAIL, &first).await.unwrap();
        limits.finish_password(attempt, PasswordOutcome::Failure).await.unwrap();
    }
    assert!(matches!(limits.reserve_password(EMAIL, &first).await, Err(LimitError::RetryAfter(_))));
    assert!(limits.reserve_password(EMAIL, &second).await.unwrap().is_some());
    assert!(limits.reserve_password(EMAIL, &anonymous).await.unwrap().is_some());

    for kind in [MailKind::Verification, MailKind::IdentityCode, MailKind::PasswordReset, MailKind::SignInCode] {
        for _ in 0..MAIL_LIMIT.max {
            limits.check_mail(kind, EMAIL, &first).await.unwrap();
        }
        assert_eq!(limits.check_mail(kind, EMAIL, &first).await, Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS)));
        limits.check_mail(kind, EMAIL, &second).await.unwrap();
        limits.check_mail(kind, EMAIL, &anonymous).await.unwrap();
    }
}

#[tokio::test]
async fn known_and_unknown_addresses_have_identical_mail_limit_headers() {
    let limits = with_clock(None, Arc::new(AtomicI64::new(CLOCK_START_MS)));
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    store.sign_up(EMAIL, "test-password", None, crate::auth_routes::now_unix()).await.unwrap();
    let mail = crate::auth_routes::AuthMailQueue::new(Arc::new(rakazo_adapters::EmulatorEmail::new()));
    let router = mail.build_router(|| axum::Router::new().nest("/api/auth", auth_router_with_limits(store, limits)));

    let requests = |router: axum::Router, email: &'static str| async move {
        let mut headers = Vec::new();
        for count in 0..=MAIL_LIMIT.max {
            let mut request = Request::post(RESET)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::json!({ "email": email }).to_string()))
                .unwrap();
            // Use a fresh client bucket for every request so only the mailbox rule can refuse.
            let prefix = if email == EMAIL { 113 } else { 114 };
            let address = [203, 0, prefix, count as u8];
            request.extensions_mut().insert(ClientIp(Some(std::net::Ipv4Addr::from(address).into())));
            let response = router.clone().oneshot(request).await.unwrap();
            let expected = if count == MAIL_LIMIT.max { StatusCode::TOO_MANY_REQUESTS } else { StatusCode::OK };
            assert_eq!(response.status(), expected);
            headers.push(response.headers().clone());
        }
        headers
    };
    let known = requests(router.clone(), EMAIL).await;
    let unknown = requests(router, "other@example.test").await;
    assert_eq!(known, unknown);
    mail.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_reservations_preserve_pending_work_after_a_correct_password() {
    let now = Arc::new(AtomicI64::new(CLOCK_START_MS));
    let limits = with_clock(None, now.clone());
    let mut tasks = Vec::new();
    for _ in 0..PASSWORD_LIMIT.max + 4 {
        let limits = limits.clone();
        tasks.push(tokio::spawn(async move { limits.reserve_password(EMAIL, &HeaderMap::new()).await }));
    }
    let mut pending = Vec::new();
    for task in tasks {
        match task.await.unwrap() {
            Ok(Some(attempt)) => pending.push(attempt),
            Err(LimitError::RetryAfter(ms)) => assert_eq!(ms, SIGN_IN_WINDOW_MS),
            _ => panic!("unexpected reservation result"),
        }
    }
    assert_eq!(pending.len(), PASSWORD_LIMIT.max as usize);
    limits.finish_password(pending.pop(), PasswordOutcome::Verified).await.unwrap();
    let replacement = limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap();
    assert!(matches!(limits.reserve_password(EMAIL, &HeaderMap::new()).await, Err(LimitError::RetryAfter(_))));
    for attempt in pending {
        limits.finish_password(Some(attempt), PasswordOutcome::Failure).await.unwrap();
    }
    limits.finish_password(replacement, PasswordOutcome::Failure).await.unwrap();
    assert!(matches!(limits.reserve_password(EMAIL, &HeaderMap::new()).await, Err(LimitError::RetryAfter(_))));
    advance(&now, SIGN_IN_WINDOW_MS);
    assert!(limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap().is_some());
}

#[tokio::test]
async fn unchecked_password_reservations_return_their_slots() {
    let now = Arc::new(AtomicI64::new(CLOCK_START_MS));
    let limits = with_clock(None, now);
    for _ in 0..PASSWORD_LIMIT.max + 1 {
        let attempt = limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap();
        limits.finish_password(attempt, PasswordOutcome::Unchecked).await.unwrap();
    }
    assert!(limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap().is_some());
}

#[tokio::test]
async fn dropped_password_requests_release_their_slots() {
    let limits = with_clock(None, Arc::new(AtomicI64::new(CLOCK_START_MS)));
    for _ in 0..PASSWORD_LIMIT.max - 1 {
        let attempt = limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap();
        limits.finish_password(attempt, PasswordOutcome::Failure).await.unwrap();
    }

    for _ in 0..2 {
        let (reserved, started) = tokio::sync::oneshot::channel();
        let limits = limits.clone();
        let request = tokio::spawn(async move {
            let attempt = limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap().unwrap();
            reserved.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(attempt);
        });
        started.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
    }

    let verified = limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap();
    limits.finish_password(verified, PasswordOutcome::Verified).await.unwrap();
    let headers = HeaderMap::new();
    let reservations = join_all((0..PASSWORD_LIMIT.max).map(|_| limits.reserve_password(EMAIL, &headers))).await;
    assert!(reservations.into_iter().all(|attempt| matches!(attempt, Ok(Some(_)))));
}

#[tokio::test]
async fn memory_expires_counters_after_a_large_backward_clock_step() {
    let now = Arc::new(AtomicI64::new(CLOCK_START_MS));
    let limits = with_clock(None, now.clone());
    for _ in 0..CREDENTIAL_LIMIT.max {
        limits.check_client("/reset-password", CREDENTIAL_LIMIT, None).await.unwrap();
    }
    advance(&now, -2 * MS_PER_SECOND);
    assert_eq!(
        limits.check_client("/reset-password", CREDENTIAL_LIMIT, None).await,
        Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS + 2 * MS_PER_SECOND)),
    );
    advance(&now, -SIGN_IN_WINDOW_MS);
    assert_eq!(limits.check_client("/reset-password", CREDENTIAL_LIMIT, None).await, Ok(()));
    advance(&now, 1);
    for _ in 1..CREDENTIAL_LIMIT.max {
        limits.check_client("/reset-password", CREDENTIAL_LIMIT, None).await.unwrap();
    }
    assert_eq!(
        limits.check_client("/reset-password", CREDENTIAL_LIMIT, None).await,
        Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS)),
    );
}

#[tokio::test]
async fn settlement_ignores_expired_generations() {
    let now = Arc::new(AtomicI64::new(CLOCK_START_MS));
    let limits = with_clock(None, now.clone());
    let stale = limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap();
    advance(&now, SIGN_IN_WINDOW_MS);
    for _ in 0..PASSWORD_LIMIT.max {
        let attempt = limits.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap();
        limits.finish_password(attempt, PasswordOutcome::Failure).await.unwrap();
    }
    limits.finish_password(stale, PasswordOutcome::Verified).await.unwrap();
    assert!(matches!(limits.reserve_password(EMAIL, &HeaderMap::new()).await, Err(LimitError::RetryAfter(_))));
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_two_stores_share_atomic_route_and_password_counters() {
    with_test_schema(async |first_pool, second_pool| {
        let now = Arc::new(AtomicI64::new(CLOCK_START_MS));
        let first = with_clock(Some(first_pool.clone()), now.clone());
        let second = with_clock(Some(second_pool), now.clone());
        let ip = Some("203.0.113.8".parse().unwrap());
        let route = "/sign-in/email";
        let attempts = join_all((0..30).map(|index| {
            let store = if index % 2 == 0 { &first } else { &second };
            store.check_client(route, CREDENTIAL_LIMIT, ip)
        })).await;
        assert_eq!(attempts.iter().filter(|result| result.is_ok()).count(), CREDENTIAL_LIMIT.max as usize);
        for result in attempts.into_iter().filter(Result::is_err) {
            assert_eq!(result, Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS)));
        }
        advance(&now, SIGN_IN_WINDOW_MS - MS_PER_SECOND);
        assert_eq!(
            second.check_client(route, CREDENTIAL_LIMIT, ip).await,
            Err(LimitError::RetryAfter(MS_PER_SECOND)),
        );
        advance(&now, MS_PER_SECOND);
        assert_eq!(second.check_client(route, CREDENTIAL_LIMIT, ip).await, Ok(()));

        let valid = first.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap();
        for _ in 0..PASSWORD_LIMIT.max - 1 {
            let attempt = second.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap();
            second.finish_password(attempt, PasswordOutcome::Failure).await.unwrap();
        }
        assert!(matches!(first.reserve_password(EMAIL, &HeaderMap::new()).await, Err(LimitError::RetryAfter(_))));
        first.finish_password(valid, PasswordOutcome::Verified).await.unwrap();
        let headers = HeaderMap::new();
        let attempts = join_all((0..30).map(|index| {
            let store = if index % 2 == 0 { &first } else { &second };
            store.reserve_password(EMAIL, &headers)
        })).await;
        assert_eq!(attempts.iter().filter(|result| result.is_ok()).count(), PASSWORD_LIMIT.max as usize);
        for result in attempts {
            match result {
                Ok(Some(attempt)) => first.finish_password(Some(attempt), PasswordOutcome::Failure).await.unwrap(),
                Err(LimitError::RetryAfter(ms)) => assert_eq!(ms, SIGN_IN_WINDOW_MS),
                _ => panic!("unexpected reservation result"),
            }
        }
        assert!(matches!(second.reserve_password(EMAIL, &HeaderMap::new()).await, Err(LimitError::RetryAfter(_))));
        for _ in 0..MAIL_LIMIT.max {
            assert_eq!(first.check_mail(MailKind::SignInCode, EMAIL, &HeaderMap::new()).await, Ok(()));
        }
        assert_eq!(
            second.check_mail(MailKind::SignInCode, EMAIL, &HeaderMap::new()).await,
            Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS)),
        );
        advance(&now, SIGN_IN_WINDOW_MS);
        assert_eq!(second.check_mail(MailKind::SignInCode, EMAIL, &HeaderMap::new()).await, Ok(()));
        assert!(second.reserve_password(EMAIL, &HeaderMap::new()).await.unwrap().is_some());
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_ignores_stale_settlement_and_releases_unchecked_reservations() {
    with_test_schema(async |pool, _| {
        let now = Arc::new(AtomicI64::new(CLOCK_START_MS));
        let limits = with_clock(Some(pool), now.clone());
        let headers = HeaderMap::new();
        let stale = limits.reserve_password(EMAIL, &headers).await.unwrap();
        advance(&now, SIGN_IN_WINDOW_MS);
        for _ in 1..PASSWORD_LIMIT.max {
            let attempt = limits.reserve_password(EMAIL, &headers).await.unwrap();
            limits.finish_password(attempt, PasswordOutcome::Failure).await.unwrap();
        }
        let pending = limits.reserve_password(EMAIL, &headers).await.unwrap();
        assert!(matches!(limits.reserve_password(EMAIL, &headers).await, Err(LimitError::RetryAfter(_))));
        limits.finish_password(stale, PasswordOutcome::Verified).await.unwrap();
        assert!(matches!(limits.reserve_password(EMAIL, &headers).await, Err(LimitError::RetryAfter(_))));
        limits.finish_password(pending, PasswordOutcome::Unchecked).await.unwrap();
        for _ in 0..PASSWORD_LIMIT.max {
            let unchecked = limits.reserve_password(EMAIL, &headers).await.unwrap();
            limits.finish_password(unchecked, PasswordOutcome::Unchecked).await.unwrap();
        }
        let failed = limits.reserve_password(EMAIL, &headers).await.unwrap();
        limits.finish_password(failed, PasswordOutcome::Failure).await.unwrap();
        assert!(matches!(limits.reserve_password(EMAIL, &headers).await, Err(LimitError::RetryAfter(_))));
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_live_clock_refusal_leaves_the_row_and_reuses_the_cached_retry() {
    with_test_schema(async |pool, _| {
        let limits = AuthRateLimits::new(true, Some(pool.clone()), Some(FIXTURE_SECRET)).unwrap();
        let clock_sql = "SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint";
        let before: i64 = sqlx::query_scalar(clock_sql).fetch_one(&pool).await.unwrap();
        let rule = Rule { max: 1, ..CREDENTIAL_LIMIT };
        limits.check_client("/reset-password", rule, None).await.unwrap();

        let row = r#"SELECT xmin::text, id, count, "lastRequest" FROM "rateLimit""#;
        let written: (String, String, i32, i64) = sqlx::query_as(row)
            .fetch_one(&pool).await.unwrap();
        assert_eq!(written.2, 1);
        assert!((written.3 - before).abs() < SIGN_IN_WINDOW_MS / 2);
        let denied = limits.check_client("/reset-password", rule, None).await;
        assert!(matches!(denied, Err(LimitError::RetryAfter(ms)) if ms > SIGN_IN_WINDOW_MS / 2));
        let untouched: (String, String, i32, i64) = sqlx::query_as(row)
            .fetch_one(&pool).await.unwrap();
        assert_eq!(written, untouched);

        pool.close().await;
        assert!(matches!(
            limits.check_client("/reset-password", rule, None).await,
            Err(LimitError::RetryAfter(ms)) if ms > SIGN_IN_WINDOW_MS / 2
        ));
        assert_eq!(limits.check_client("/sign-in/email", rule, None).await, Err(LimitError::Unavailable));
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_clock_rollback_expires_old_windows_and_cached_refusals() {
    with_test_schema(async |pool, _| {
        let now = Arc::new(AtomicI64::new(CLOCK_START_MS));
        let limits = with_clock(Some(pool), now.clone());
        let headers = HeaderMap::new();
        let rule = Rule { max: 1, ..CREDENTIAL_LIMIT };
        limits.check_client("/reset-password", rule, None).await.unwrap();
        for _ in 0..PASSWORD_LIMIT.max {
            let slot = limits.reserve_password(EMAIL, &headers).await.unwrap();
            limits.finish_password(slot, PasswordOutcome::Failure).await.unwrap();
        }
        assert!(matches!(limits.reserve_password(EMAIL, &headers).await, Err(LimitError::RetryAfter(_))));
        assert_eq!(
            limits.check_client("/reset-password", rule, None).await,
            Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS)),
        );
        advance(&now, -2 * MS_PER_SECOND);
        assert_eq!(
            limits.check_client("/reset-password", rule, None).await,
            Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS + 2 * MS_PER_SECOND)),
        );
        advance(&now, -SIGN_IN_WINDOW_MS);
        limits.check_client("/reset-password", rule, None).await.unwrap();
        assert_eq!(
            limits.check_client("/reset-password", rule, None).await,
            Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS)),
        );
        let after = limits.reserve_password(EMAIL, &headers).await.unwrap();
        limits.finish_password(after, PasswordOutcome::Unchecked).await.unwrap();
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_password_reset_clears_local_refusal_and_remote_refusal_expires() {
    with_test_schema(async |pool, other| {
        let quota_time = Arc::new(AtomicI64::new(CLOCK_START_MS));
        let limits = with_clock(Some(pool.clone()), quota_time.clone());
        let remote = with_clock(Some(other), quota_time.clone());
        let pg = Arc::new(crate::auth_store_pg::PgAuthStore::new(pool));
        let store = AuthStore::new_in_memory().with_pg_backend(pg).with_signup_policy(true, vec![]);
        let now = crate::auth_routes::now_unix();
        store.sign_up(EMAIL, "existing-test-password", None, now).await.unwrap();
        let token = store.request_password_reset(EMAIL, now).await.unwrap().unwrap();
        let headers = HeaderMap::new();
        for _ in 0..PASSWORD_LIMIT.max {
            let slot = limits.reserve_password(EMAIL, &headers).await.unwrap();
            limits.finish_password(slot, PasswordOutcome::Failure).await.unwrap();
        }
        for limiter in [&limits, &remote] {
            assert!(matches!(limiter.reserve_password(EMAIL, &headers).await, Err(LimitError::RetryAfter(_))));
        }
        let router = axum::Router::new().nest("/api/auth", auth_router_with_limits(store, limits.clone()));
        let reset = || Request::post("/api/auth/reset-password")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::json!({ "token": token, "newPassword": "updated-test-password" }).to_string()))
            .unwrap();
        let (first, second) = tokio::join!(router.clone().oneshot(reset()), router.oneshot(reset()));
        let mut statuses = [first.unwrap().status(), second.unwrap().status()];
        statuses.sort();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::BAD_REQUEST]);
        let allowed = limits.reserve_password(EMAIL, &headers).await.unwrap();
        limits.finish_password(allowed, PasswordOutcome::Verified).await.unwrap();
        assert!(matches!(remote.reserve_password(EMAIL, &headers).await, Err(LimitError::RetryAfter(_))));
        let remote_limits = remote.0.as_ref().unwrap();
        let Backend::Postgres(remote_store) = &remote_limits.backend else { unreachable!() };
        remote_store.age_refusal(&remote_limits.anonymous_password_key(EMAIL), std::time::Duration::from_secs(10));
        let reopened = remote.reserve_password(EMAIL, &headers).await.unwrap();
        remote.finish_password(reopened, PasswordOutcome::Unchecked).await.unwrap();
    }).await;
}

pub(super) async fn with_test_schema(exercise: impl AsyncFnOnce(PgPool, PgPool)) {
    use futures_util::FutureExt;
    use sqlx::postgres::PgPoolOptions;
    use std::panic::{AssertUnwindSafe, resume_unwind};

    let url = std::env::var("TEST_DATABASE_URL").expect("requires TEST_DATABASE_URL");
    assert!(!url.trim().is_empty(), "requires TEST_DATABASE_URL");
    let admin = PgPoolOptions::new().max_connections(1).connect(url.trim()).await.unwrap();
    let schema = format!("auth_limits_{}", hex_schema_suffix());
    sqlx::query(sqlx::AssertSqlSafe(format!(r#"CREATE SCHEMA "{schema}""#)))
        .execute(&admin).await.unwrap();

    let store_pool = || PgPoolOptions::new().max_connections(4).after_connect({
        let schema = schema.clone();
        move |conn, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(schema).execute(conn).await?;
                Ok(())
            })
        }
    }).connect_lazy(url.trim()).unwrap();
    let first = store_pool();
    let second = store_pool();
    let result = AssertUnwindSafe(async {
        rakazo_db::migrate::migrate_all(&first).await.unwrap();
        exercise(first.clone(), second.clone()).await;
    }).catch_unwind().await;
    first.close().await;
    second.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(r#"DROP SCHEMA "{schema}" CASCADE"#)))
        .execute(&admin).await.unwrap();
    admin.close().await;
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}

fn hex_schema_suffix() -> String {
    let randomness = rakazo_auth::generate_session_token().unwrap();
    rakazo_auth::hash_session_token(&randomness)[..24].to_owned()
}
