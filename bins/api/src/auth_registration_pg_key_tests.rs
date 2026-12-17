use std::time::Duration;

use crate::{
    app::session_actor_resolver,
    auth_guard::{ActorContext, SignedInGuard},
    auth_routes::{SessionRecord, UserRecord},
    rpc_account::{self, AccountStore, MAX_API_KEYS_PER_ACCOUNT},
    store::InMemoryStore,
};
use rakazo_contracts::ids::{Actor, Id};

use super::*;

const KEY_CREATE_PATH: &str = "/rpc/apiKeys/create";
const KEY_LIST_PATH: &str = "/rpc/apiKeys/list";
const KEY_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

fn account_router(auth: &AuthStore, store: Arc<AccountStore>) -> Router {
    let resolver = session_actor_resolver(auth.clone(), Arc::new(InMemoryStore::new()));
    rpc_account::router_with_guard(store, SignedInGuard::new(resolver))
}

async fn key_request(router: &Router, path: &str, token: &str) -> Response {
    router
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"json":{"name":"Registration fixture"}}"#))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn verified_session(store: &AuthStore) -> (UserRecord, String, SessionRecord) {
    let now = now_unix();
    let code = store.issue_otp(EMAIL, now).await.unwrap();
    store.verify_otp(EMAIL, &code, None, now).await.unwrap()
}

async fn confirm_identity(auth: &AuthStore, token: &str, proof: Value) {
    let response = post_json_cookie(
        &app(auth.clone()),
        "/api/auth/confirm-identity",
        proof,
        &format!("better-auth.session_token={token}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

async fn confirm_with_email_code(
    auth: &AuthStore,
    user: &UserRecord,
    token: &str,
    session: &SessionRecord,
) {
    const CODE: &str = "424242";
    let now = chrono::Utc::now().timestamp_millis();
    auth.create_verification(
        &rakazo_auth::identity_code_key(&session.id),
        &rakazo_auth::identity_code_value(&user.id, &rakazo_auth::hash_identity_code(CODE), 0),
        now + rakazo_auth::IDENTITY_CODE_EXPIRES_MS,
        now,
    )
    .await
    .unwrap();
    confirm_identity(auth, token, json!({ "code": CODE })).await;
}

async fn confirm_with_oidc(auth: &AuthStore, user: &UserRecord, session: &SessionRecord) {
    let now = chrono::Utc::now().timestamp_millis();
    let expires = now + rakazo_auth::OIDC_FRESH_AGE_SECONDS * 1_000;
    auth.record_oidc_proof(&session.id, &user.id, expires, now)
        .await
        .unwrap();
}

pub(super) async fn lock_account(
    pool: &sqlx::PgPool,
    user_id: &str,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut tx = pool.begin().await.expect("begin account transaction");
    let _: String = sqlx::query_scalar(r#"SELECT "id" FROM "user" WHERE "id" = $1 FOR UPDATE"#)
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .expect("lock account");
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .expect("read account transaction PID");
    (tx, pid)
}

pub(super) async fn wait_for_account_lock(pool: &sqlx::PgPool, pid: i32, expected_waiters: i64) {
    tokio::time::timeout(KEY_LOCK_TIMEOUT, async {
        loop {
            // A second request can wait behind the first request's tuple lock.
            let waiters: i64 = sqlx::query_scalar(
                r#"WITH RECURSIVE waiting(pid) AS (
                    SELECT $1::integer
                    UNION
                    SELECT a.pid FROM pg_stat_activity a
                    JOIN waiting w ON w.pid = ANY(pg_blocking_pids(a.pid))
                    WHERE a.datname = current_database()
                )
                SELECT count(*) - 1 FROM waiting"#,
            )
            .bind(pid)
            .fetch_one(pool)
            .await
            .expect("inspect account lock waiters");
            if waiters >= expected_waiters {
                break;
            }
        }
    })
    .await
    .expect("key requests did not reach the account lock");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_api_key_creation_rechecks_session_after_mailbox_proof() {
    with_registration_schema(async |pool| {
        let auth = postgres_store(&pool).with_signup_policy(true, vec![]).with_secret(None);
        let (user, token, _) = auth.sign_up(EMAIL, PASSWORD, None, now_unix()).await.unwrap();
        confirm_identity(&auth, &token, json!({ "password": PASSWORD })).await;
        let store = Arc::new(AccountStore::new_seeded().with_api_key_auth(auth.clone()));
        let router = account_router(&auth, store);
        let (mut proof, pid) = lock_account(&pool, &user.id).await;

        let request = key_request(&router, KEY_CREATE_PATH, &token);
        tokio::pin!(request);
        tokio::select! {
            response = &mut request => panic!("key request completed before the proof: {}", response.status()),
            () = wait_for_account_lock(&pool, pid, 1) => {}
        }
        auth.pg_backend()
            .unwrap()
            .prove_mailbox_for_test(&mut proof, &user.id, now_unix())
            .await
            .unwrap();
        proof.commit().await.unwrap();

        let response = tokio::time::timeout(KEY_LOCK_TIMEOUT, request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let keys = rakazo_db::ApiKeyRepository::new(pool)
            .list_for_reference(&user.id).await.unwrap();
        assert!(keys.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_api_key_creation_checks_confirmation_after_account_lock() {
    with_registration_schema(async |pool| {
        let auth = postgres_store(&pool).with_signup_policy(true, vec![]).with_secret(None);
        let (user, token, session) = verified_session(&auth).await;
        confirm_with_oidc(&auth, &user, &session).await;
        let store = Arc::new(AccountStore::new_seeded().with_api_key_auth(auth.clone()));
        let router = account_router(&auth, store);
        let (mut lock, pid) = lock_account(&pool, &user.id).await;

        let request = key_request(&router, KEY_CREATE_PATH, &token);
        tokio::pin!(request);
        tokio::select! {
            response = &mut request => panic!("key request completed before the account lock was released: {}", response.status()),
            () = wait_for_account_lock(&pool, pid, 1) => {}
        }
        let changed = sqlx::query(
            r#"UPDATE "verification" SET "expiresAt" = 'epoch' WHERE "identifier" = $1"#,
        )
        .bind(rakazo_auth::oidc_proof_key(&session.id))
        .execute(&mut *lock)
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        lock.commit().await.unwrap();

        let response = tokio::time::timeout(KEY_LOCK_TIMEOUT, request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_json(response).await["json"]["code"], "IDENTITY_CONFIRMATION_REQUIRED");
        let keys = rakazo_db::ApiKeyRepository::new(pool)
            .list_for_reference(&user.id).await.unwrap();
        assert!(keys.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_api_key_creation_by_verified_account() {
    with_registration_schema(async |pool| {
        let auth = postgres_store(&pool).with_signup_policy(true, vec![]).with_secret(None);
        let (user, token, session) = verified_session(&auth).await;
        confirm_with_email_code(&auth, &user, &token, &session).await;
        let store = Arc::new(AccountStore::new_seeded().with_api_key_auth(auth.clone()));
        let router = account_router(&auth, store);

        let response = key_request(&router, KEY_CREATE_PATH, &token).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert!(body["json"]["key"].as_str().is_some_and(|value| value.starts_with("rkz_")));
        let keys = rakazo_db::ApiKeyRepository::new(pool)
            .list_for_reference(&user.id).await.unwrap();
        assert_eq!(keys.len(), 1);
        assert!(body["json"]["id"].as_str() == Some(keys[0].id.as_str()));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_parallel_api_key_creation_respects_account_limit() {
    with_registration_schema(async |pool| {
        let auth = postgres_store(&pool).with_signup_policy(true, vec![]).with_secret(None);
        let (user, token, session) = verified_session(&auth).await;
        confirm_with_oidc(&auth, &user, &session).await;
        let store = Arc::new(AccountStore::new_seeded().with_api_key_auth(auth.clone()));
        let router = account_router(&auth, store);
        for _ in 1..MAX_API_KEYS_PER_ACCOUNT {
            let response = key_request(&router, KEY_CREATE_PATH, &token).await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        let (lock, pid) = lock_account(&pool, &user.id).await;
        let requests = async {
            tokio::join!(
                key_request(&router, KEY_CREATE_PATH, &token),
                key_request(&router, KEY_CREATE_PATH, &token),
            )
        };
        tokio::pin!(requests);
        tokio::select! {
            _ = &mut requests => panic!("key requests completed before the account lock was released"),
            () = wait_for_account_lock(&pool, pid, 2) => {}
        }
        lock.commit().await.unwrap();

        let (first, second) = tokio::time::timeout(KEY_LOCK_TIMEOUT, requests).await.unwrap();
        let mut statuses = [first.status(), second.status()];
        statuses.sort_unstable();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
        let keys = rakazo_db::ApiKeyRepository::new(pool)
            .list_for_reference(&user.id).await.unwrap();
        assert_eq!(keys.len(), MAX_API_KEYS_PER_ACCOUNT);
        auth.delete_verification(&rakazo_auth::oidc_proof_key(&session.id))
            .await
            .unwrap();
        let response = key_request(&router, KEY_CREATE_PATH, &token).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    })
    .await;
}

#[tokio::test]
async fn postgres_api_key_creation_requires_an_actor_session_id() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/auth_test")
        .unwrap();
    pool.close().await;
    let auth = postgres_store(&pool);
    let store = Arc::new(AccountStore::new_seeded().with_api_key_auth(auth));
    let router = rpc_account::router_with_store(store).layer(axum::Extension(ActorContext {
        actor: Actor {
            user_id: Id::new("user_test").unwrap(),
            space_id: Id::new("space_test").unwrap(),
            email: EMAIL.to_owned(),
            is_deployment_owner: false,
        },
        session_id: None,
        space_paused: None,
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    }));
    let response = key_request(&router, KEY_CREATE_PATH, "").await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(response).await["json"]["code"], "IDENTITY_CONFIRMATION_REQUIRED");
}

#[tokio::test]
async fn memory_api_keys_follow_mailbox_proof() {
    let auth = AuthStore::new_in_memory().with_signup_policy(true, vec![]).with_secret(None);
    let (user, token, session) = auth.sign_up(EMAIL, PASSWORD, None, now_unix()).await.unwrap();
    let actor = Actor {
        user_id: Id::new(user.id.clone()).unwrap(),
        space_id: Id::new(format!("space_{}", user.id)).unwrap(),
        email: user.email,
        is_deployment_owner: false,
    };
    let store = Arc::new(AccountStore::new_seeded().with_api_key_auth(auth.clone()));
    store.set_identity_confirmed(&actor, true);
    let router = account_router(&auth, store.clone());
    assert_eq!(key_request(&router, KEY_CREATE_PATH, &token).await.status(), StatusCode::OK);

    let (_, verified_token, _) = verified_session(&auth).await;
    let old_context = ActorContext {
        actor,
        session_id: Some(session.id),
        space_paused: None,
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    };
    let authorized_before_proof =
        rpc_account::router_with_store(store).layer(axum::Extension(old_context));
    let refused = key_request(&authorized_before_proof, KEY_CREATE_PATH, &token).await;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let listed = key_request(&router, KEY_LIST_PATH, &verified_token).await;
    assert_eq!(listed.status(), StatusCode::OK);
    assert!(body_json(listed).await["json"].as_array().unwrap().is_empty());
}
