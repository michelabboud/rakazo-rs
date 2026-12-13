use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use tokio::sync::Semaphore;
use tower::ServiceExt;

use crate::auth_rate_limit::AuthRateLimits;

use super::*;

const TEST_WAIT: Duration = Duration::from_secs(15);
const EMAIL: &str = "ada@example.test";
const PASSWORD: &str = "test-password";
const SIGN_IN: &str = "/api/auth/sign-in/email";

tokio::task_local! {
    pub(super) static TEST_PASSWORD_WORKERS: Arc<Semaphore>;
}

async fn run_work<T: Send + 'static>(
    work: impl FnOnce() -> AuthResult<T> + Send + 'static,
) -> AuthResult<T> {
    password_work(acquire_password_worker().await?, work).await
}

#[tokio::test]
async fn blocking_password_work_keeps_its_permit_after_the_caller_is_dropped() {
    let workers = Arc::new(Semaphore::new(1));
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let active = tokio::spawn(TEST_PASSWORD_WORKERS.scope(
        workers.clone(),
        run_work(move || {
            started.send(()).unwrap();
            let _ = blocked.recv_timeout(TEST_WAIT);
            Ok(())
        }),
    ));
    tokio::time::timeout(TEST_WAIT, running)
        .await
        .unwrap()
        .unwrap();

    let wait = TEST_PASSWORD_WORKERS.scope(workers.clone(), run_work(|| Ok(())));
    tokio::pin!(wait);
    assert!(futures_util::poll!(&mut wait).is_pending());
    active.abort();
    assert!(active.await.unwrap_err().is_cancelled());
    let error = tokio::time::timeout(TEST_WAIT, wait)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.status, 503);
    release.send(()).unwrap();

    TEST_PASSWORD_WORKERS
        .scope(workers, run_work(|| Ok(())))
        .await
        .unwrap();
}

#[tokio::test]
async fn password_worker_timeout_returns_retry_after_without_a_failed_attempt() {
    let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
    let (user, token, _) = store
        .sign_up(EMAIL, PASSWORD, None, now_unix())
        .await
        .unwrap();
    let limits = AuthRateLimits::new(true, None, Some("test-only-limit-key")).unwrap();
    let router = axum::Router::new().nest(
        "/api/auth",
        crate::auth_routes::auth_router_with_limits(store.clone(), limits.clone()),
    );
    let request = |path, payload: serde_json::Value| {
        Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::COOKIE,
                format!("better-auth.session_token={}", store.sign_token(&token)),
            )
            .body(Body::from(payload.to_string()))
            .unwrap()
    };
    let workers = Arc::new(Semaphore::new(1));
    let occupied = workers.clone().acquire_owned().await.unwrap();
    for request in [
        request(
            SIGN_IN,
            json!({"email": EMAIL, "password": "wrong password"}),
        ),
        request(
            "/api/auth/confirm-identity",
            json!({"password": "wrong password"}),
        ),
    ] {
        let response = TEST_PASSWORD_WORKERS
            .scope(workers.clone(), router.clone().oneshot(request))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "5");
    }
    drop(occupied);

    // A single failed sign-in would prevent reserving the full allowance.
    let mut attempts = Vec::new();
    for _ in 0..20 {
        attempts.push(
            limits
                .reserve_password(EMAIL, &HeaderMap::new())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    drop(attempts);
    assert!(
        store
            .find_verification(&rakazo_auth::identity_attempt_key(&user.id, 0))
            .await
            .unwrap()
            .is_none()
    );
    let response = router
        .oneshot(request(
            SIGN_IN,
            json!({"email": EMAIL, "password": PASSWORD}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
