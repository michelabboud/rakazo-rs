//! Call-events mount (ACC-1): the after-success effects for every
//! tracked procedure (E1-E7) and the auth-response audit for failed
//! sign-ins and rate limits (L1, L2). Only this module calls
//! `rpc_effects::after_success`; handlers never do.
//! TS sources: apps/api/src/routes/context.ts (after-success order),
//! apps/api/src/auth/security-audit.ts (auth response audit).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    middleware::{self, Next},
    response::Response,
};
use serde_json::{Map, Value};
use sqlx::PgPool;

use rakazo_db::security_events::{Caller, SecurityEvent};

use crate::app::MAX_RPC_REQUEST_BYTES;
use crate::auth_guard::ActorContext;
use crate::client_ip::ClientIp;
use crate::rpc_effects;

const FAILED_CREDENTIAL_PATHS: &[(&str, &str)] = &[
    ("/sign-in/email", "auth.sign_in.failed"),
    ("/sign-in/email-otp", "auth.sign_in.failed"),
    ("/passkey/verify-authentication", "auth.sign_in.failed"),
    ("/sign-up/email", "auth.sign_up.failed"),
];
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const RATE_LIMIT_KEYS_MAX: usize = 10_000;
const AUTH_BODY_AUDIT_MAX: usize = 64 * 1024;

/// `/rpc/<segments>` joined with dots (TS `path.join(".")`).
fn dotted_procedure(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/rpc/")?;
    let name = rest.trim_matches('/').replace('/', ".");
    (!name.is_empty()).then_some(name)
}

fn envelope_value(body: &[u8]) -> Value {
    serde_json::from_slice(body)
        .ok()
        .map(|value: Value| value.get("json").cloned().unwrap_or(value))
        .unwrap_or(Value::Null)
}

fn rebuild(parts: axum::http::response::Parts, bytes: axum::body::Bytes) -> Response {
    Response::from_parts(parts, Body::from(bytes))
}

/// After-success effects for tracked procedures (E6): the security
/// event is written (bounded by the checkout timeout) before the
/// answer goes out; roster and space signals follow without waiting.
/// A failed or refused call sends nothing, and nothing here changes
/// the answer (E7).
pub(crate) async fn after_call(
    State(pool): State<PgPool>,
    request: Request,
    next: Next,
) -> Response {
    let Some(procedure) =
        dotted_procedure(request.uri().path()).filter(|name| rpc_effects::tracks(name))
    else {
        return next.run(request).await;
    };
    let Some(context) = request.extensions().get::<ActorContext>().cloned() else {
        return next.run(request).await;
    };
    let client_ip = request.extensions().get::<ClientIp>().copied();
    let headers = request.headers().clone();
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_RPC_REQUEST_BYTES)
        .await
        .unwrap_or_default();
    let input = envelope_value(&bytes);
    let request = Request::from_parts(parts, Body::from(bytes));
    let response = next.run(request).await;
    if !response.status().is_success() {
        return response;
    }
    let (parts, body) = response.into_parts();
    // Tracked procedures answer JSON; TS clones the JSON response the
    // same way, so the collect is unbounded here by design.
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let output = envelope_value(&bytes);
    let caller = rpc_effects::caller(&headers, client_ip);
    let actor = context.actor;
    let waited = tokio::time::timeout(
        rakazo_db::error::CHECKOUT_TIMEOUT,
        rpc_effects::after_success(&pool, &caller, &actor, &procedure, &input, &output),
    )
    .await;
    if waited.is_err() {
        tracing::warn!(procedure = %procedure, "after-success effects timed out; answering anyway");
    }
    rebuild(parts, bytes)
}

/// Auth-response audit state (L1): pool plus the per-(address, path)
/// last-hit memory, cleared wholesale at 10,000 keys.
#[derive(Clone)]
pub(crate) struct AuthAudit {
    pool: PgPool,
    hits: Arc<Mutex<HashMap<(String, String), Instant>>>,
}

impl AuthAudit {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self {
            pool,
            hits: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// True when this (address, path) was not recorded within the window.
    fn claim_rate_limit_slot(&self, ip: &str, path: &str) -> bool {
        let mut hits = self.hits.lock().unwrap_or_else(|p| p.into_inner());
        let key = (ip.to_owned(), path.to_owned());
        let now = Instant::now();
        if let Some(last) = hits.get(&key)
            && now.duration_since(*last) < RATE_LIMIT_WINDOW
        {
            return false;
        }
        if hits.len() >= RATE_LIMIT_KEYS_MAX {
            hits.clear();
        }
        hits.insert(key, now);
        true
    }
}

fn reason_code(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let code = value.as_object()?.get("code")?.as_str()?;
    let valid = !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    valid.then(|| code.to_owned())
}

/// Audit failed credential attempts and rate-limit hits on `/api/auth`
/// answers (L1, L2). The answer is returned byte-identical.
pub(crate) async fn auth_response(
    State(audit): State<AuthAudit>,
    request: Request,
    next: Next,
) -> Response {
    // Inside the nest the uri is already stripped; OriginalUri
    // keeps the full path.
    let path = request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map(|uri| uri.0.path().to_owned())
        .unwrap_or_else(|| request.uri().path().to_owned());
    let Some(subpath) = path.strip_prefix("/api/auth") else {
        return next.run(request).await;
    };
    let subpath = subpath.to_owned();
    let ip = request
        .extensions()
        .get::<ClientIp>()
        .copied()
        .and_then(|client| client.0)
        .map(|addr| addr.to_string());
    let response = next.run(request).await;
    let status = response.status();
    if status.as_u16() == 429 {
        let key_ip = ip.clone().unwrap_or_else(|| "unknown".to_owned());
        if audit.claim_rate_limit_slot(&key_ip, &subpath) {
            let caller = Caller {
                ip: ip.clone(),
                user_agent: None,
            };
            let mut metadata = Map::new();
            metadata.insert("path".to_owned(), Value::String(subpath.clone()));
            rakazo_db::security_events::record(
                &audit.pool,
                &SecurityEvent {
                    kind: "rate_limit.hit",
                    user_id: None,
                    space_id: None,
                    caller: &caller,
                    metadata: &metadata,
                },
            )
            .await;
        }
        return response;
    }
    let Some(kind) = FAILED_CREDENTIAL_PATHS
        .iter()
        .find(|(candidate, _)| *candidate == subpath)
        .map(|(_, kind)| *kind)
    else {
        return response;
    };
    if status.as_u16() < 400 {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, AUTH_BODY_AUDIT_MAX)
        .await
        .unwrap_or_default();
    let caller = Caller {
        ip: ip.clone(),
        user_agent: None,
    };
    let mut metadata = Map::new();
    metadata.insert("path".to_owned(), Value::String(subpath));
    metadata.insert("status".to_owned(), Value::Number(status.as_u16().into()));
    metadata.insert(
        "reason".to_owned(),
        reason_code(&bytes).map_or(Value::Null, Value::String),
    );
    rakazo_db::security_events::record(
        &audit.pool,
        &SecurityEvent {
            kind,
            user_id: None,
            space_id: None,
            caller: &caller,
            metadata: &metadata,
        },
    )
    .await;
    rebuild(parts, bytes)
}

/// Mount the auth-response audit on the auth router in Postgres
/// mode; the answer bytes pass through unchanged. Outside Postgres
/// mode the router is returned as-is (no audit table to write to).
pub(crate) fn layer_auth(router: Router, pool: &Option<PgPool>) -> Router {
    match pool {
        Some(pool) => router.route_layer(middleware::from_fn_with_state(
            AuthAudit::new(pool.clone()),
            auth_response,
        )),
        None => router,
    }
}

/// Mount `after_call` around the whole router in Postgres mode,
/// with the account area inside it (the account area needs the
/// actor the guard further out resolves). Both layers sit inside
/// the product-session guard, which app.rs layers after this call,
/// so the guard runs first. Outside Postgres mode: unchanged.
pub(crate) fn mount_events(
    router: Router,
    pool: &Option<PgPool>,
    auth: crate::auth_routes::AuthStore,
    live_devices: std::sync::Arc<dyn crate::paired_devices::LiveDevices>,
) -> Router {
    match pool {
        Some(pool) => {
            let account_pg = crate::rpc_account_pg::AccountPg::new(pool.clone(), auth)
                .with_live_devices(live_devices);
            router
                .route_layer(middleware::from_fn_with_state(
                    account_pg,
                    crate::rpc_account_pg::area,
                ))
                .route_layer(middleware::from_fn_with_state(pool.clone(), after_call))
        }
        None => router,
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::str::FromStr;

    use axum::body::Body;
    use axum::extract::{Request, State};
    use axum::http::StatusCode;
    use axum::middleware::{self, Next};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use sqlx::PgPool;
    use tower::ServiceExt;

    use rakazo_contracts::ids::{Actor, Id};

    use super::*;
    use crate::client_ip::ClientIp;

    fn test_actor(user: &str, space: &str) -> ActorContext {
        ActorContext {
            actor: Actor {
                user_id: Id::new(user.to_owned()).unwrap(),
                space_id: Id::new(space.to_owned()).unwrap(),
                email: format!("{user}@example.test"),
                is_deployment_owner: false,
            },
            session_id: None,
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        }
    }

    async fn insert_test_extensions(
        State((context, ip)): State<(ActorContext, IpAddr)>,
        mut request: Request,
        next: Next,
    ) -> Response {
        request.extensions_mut().insert(context);
        request.extensions_mut().insert(ClientIp(Some(ip)));
        next.run(request).await
    }

    async fn canned(request: Request) -> Response {
        let path = request.uri().path().to_owned();
        let (_parts, body) = request.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap_or_default();
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let inner = value.get("json").unwrap_or(&value);
        if inner.get("fail").and_then(Value::as_bool) == Some(true) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"code": "BAD_REQUEST", "message": "nope"})),
            )
                .into_response();
        }
        Json(json!({"json": {"ok": true, "path": path}})).into_response()
    }

    async fn canned_auth_sign_in() -> Response {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"code": "INVALID_EMAIL_OR_PASSWORD", "message": "no"})),
        )
            .into_response()
    }

    async fn canned_auth_sign_up() -> Response {
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"code": "TOO_MANY_REQUESTS", "message": "slow down"})),
        )
            .into_response()
    }

    fn harness(pool: PgPool, context: ActorContext, with_layers: bool) -> Router {
        let ip = IpAddr::from_str("203.0.113.7").unwrap();
        let auth = Router::new()
            .route("/sign-in/email", post(canned_auth_sign_in))
            .route("/sign-up/email", post(canned_auth_sign_up));
        let auth = if with_layers {
            auth.route_layer(middleware::from_fn_with_state(
                AuthAudit::new(pool.clone()),
                auth_response,
            ))
        } else {
            auth
        };
        let mut router = Router::new()
            .route("/rpc/{domain}/{procedure}", post(canned))
            .nest("/api/auth", auth);
        if with_layers {
            let account_pg = crate::rpc_account_pg::AccountPg::new(
                pool.clone(),
                crate::auth_routes::AuthStore::new_in_memory(),
            );
            router = router
                .route_layer(middleware::from_fn_with_state(
                    account_pg,
                    crate::rpc_account_pg::area,
                ))
                .route_layer(middleware::from_fn_with_state(pool, after_call));
        }
        router.layer(middleware::from_fn_with_state(
            (context, ip),
            insert_test_extensions,
        ))
    }

    async fn call(router: &Router, path: &str, input: Value) -> (StatusCode, Value) {
        let response = router
            .clone()
            .oneshot(
                Request::post(path)
                    .header("content-type", "application/json")
                    .header("user-agent", "acc1-test")
                    .body(Body::from(json!({"json": input}).to_string()))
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

    async fn seed_space(pool: &PgPool, tag: &str) -> (String, String, String) {
        let org = format!("org_acc1_{tag}");
        let space = format!("space_acc1_{tag}");
        let user = format!("user_acc1_{tag}");
        sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, 'Org', now())"#)
            .bind(&org).execute(pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO "user" (id, email, name, "updatedAt") VALUES ($1, $2, 'User', now())"#,
        )
        .bind(&user)
        .bind(format!("{user}@example.test"))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
            .bind(format!("member-{user}")).bind(&org).bind(&user).execute(pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO "spaces" (id, "organizationId", name) VALUES ($1, $2, 'Space')"#,
        )
        .bind(&space)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(r#"INSERT INTO "space_members" (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(format!("sm-{user}")).bind(&space).bind(&org).bind(&user).execute(pool).await.unwrap();
        (org, space, user)
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn tracked_success_writes_security_audit_and_roster_once() {
        crate::pg_test_schema::with_schema(async move |pool| {
            let tag = format!(
                "{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() % 1_000_000)
                    .unwrap_or(0)
            );
            let (_org, space, user) = seed_space(&pool, &tag).await;
            let router = harness(pool.clone(), test_actor(&user, &space), true);

            // Audited: one security row + one audit row, kind
            // resolves. (apiKeys.* moved to the account area in
            // ACC-4; vault.remove stays handler-owned here.)
            let (status, _body) = call(
                &router,
                "/rpc/vault/remove",
                json!({"scope": "space", "name": "k1"}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let security: Vec<(String, Value)> = sqlx::query_as(
                r#"SELECT type, metadata FROM "security_events" WHERE "userId" = $1 ORDER BY "createdAt""#,
            )
            .bind(&user)
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(security.len(), 1, "{security:?}");
            assert_eq!(security[0].0, "credential.deleted");
            assert_eq!(security[0].1["kind"], "vault_credential");
            assert_eq!(security[0].1["name"], "k1");
            let audit: Vec<String> = sqlx::query_scalar(
                r#"SELECT action FROM "audit_events" WHERE "actorId" = $1"#,
            )
            .bind(&user)
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(audit, vec!["credential.deleted".to_owned()]);

            // Rotation: audited alone — exactly one row (ACC-1 trap).
            let (status, _) = call(
                &router,
                "/rpc/bots/rotateWebhookSecret",
                json!({"botId": "bot-1"}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let rotated: i64 = sqlx::query_scalar(
                r#"SELECT count(*) FROM "security_events" WHERE type = 'credential.changed' AND "userId" = $1"#,
            )
            .bind(&user)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(rotated, 1);

            // Roster: a pg_notify roster signal for the space, no
            // security row (E3). The signal is fire-and-forget, so the
            // listener waits for it.
            let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
                .await
                .unwrap();
            listener.listen("rakazo_events").await.unwrap();
            let (status, _) = call(&router, "/rpc/bots/create", json!({"name": "B"})).await;
            assert_eq!(status, StatusCode::OK);
            let notification = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                listener.recv(),
            )
            .await
            .expect("roster signal arrives")
            .unwrap();
            assert!(
                notification.payload().contains(&space),
                "roster envelope names the space: {}",
                notification.payload()
            );
            drop(listener);

            // spaceSettings.setOverride: security row only; its
            // space-settings signal is published by ACC-5's handler,
            // not the canonical table (E3, acceptance 2).
            let (status, _) = call(
                &router,
                "/rpc/spaceSettings/setOverride",
                json!({"setting": "confirmations", "enabled": true}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let override_rows: i64 = sqlx::query_scalar(
                r#"SELECT count(*) FROM "security_events" WHERE type = 'approval.policy.changed' AND "userId" = $1"#,
            )
            .bind(&user)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(override_rows, 1);

            // Failed call: nothing recorded.
            let before: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "security_events" WHERE "userId" = $1"#)
                .bind(&user).fetch_one(&pool).await.unwrap();
            let (status, _) = call(
                &router,
                "/rpc/vault/remove",
                json!({"scope": "space", "name": "k2", "fail": true}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let after: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "security_events" WHERE "userId" = $1"#)
                .bind(&user).fetch_one(&pool).await.unwrap();
            assert_eq!(before, after);

            // security/events is answered by the area, after_call silent.
            let (status, _body) = call(
                &router,
                "/rpc/security/events",
                json!({"type": "login"}),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            let (status, _body) = call(
                &router,
                "/rpc/security/events",
                json!({"limit": 501}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn answers_are_byte_identical_with_and_without_the_layer() {
        crate::pg_test_schema::with_schema(async move |pool| {
            let tag = format!(
                "{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() % 1_000_000)
                    .unwrap_or(0)
            );
            let (_org, space, user) = seed_space(&pool, &tag).await;
            let request = |router: Router| async move {
                let response = router
                    .oneshot(
                        Request::post("/rpc/vault/remove")
                            .header("content-type", "application/json")
                            .body(Body::from(
                                json!({"json": {"scope": "space", "name": "k1"}}).to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, bytes)
            };
            let (with_status, with_bytes) =
                request(harness(pool.clone(), test_actor(&user, &space), true)).await;
            let (without_status, without_bytes) =
                request(harness(pool.clone(), test_actor(&user, &space), false)).await;
            assert_eq!(with_status, without_status);
            assert_eq!(with_bytes, without_bytes);
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn auth_failures_and_rate_limit_are_audited_once() {
        crate::pg_test_schema::with_schema(async move |pool| {
            let tag = format!(
                "{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() % 1_000_000)
                    .unwrap_or(0)
            );
            let (_org, space, user) = seed_space(&pool, &tag).await;
            let router = harness(pool.clone(), test_actor(&user, &space), true);

            let (status, _body) = call(&router, "/api/auth/sign-in/email", json!({})).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            let rows: Vec<(String, Value)> = sqlx::query_as(
                r#"SELECT type, metadata FROM "security_events" WHERE type = 'auth.sign_in.failed' ORDER BY "createdAt""#,
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0].1["reason"], "INVALID_EMAIL_OR_PASSWORD");
            assert_eq!(rows[0].1["status"], 401);

            for _ in 0..2 {
                let (status, _body) = call(&router, "/api/auth/sign-up/email", json!({})).await;
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            }
            let limited: i64 = sqlx::query_scalar(
                r#"SELECT count(*) FROM "security_events" WHERE type = 'rate_limit.hit'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(limited, 1, "second hit inside the window is deduped");
        })
        .await;
    }
}
