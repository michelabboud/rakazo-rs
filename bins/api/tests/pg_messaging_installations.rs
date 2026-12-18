//! MSG-2 acceptance: Slack workspace installations on
//! Postgres through the served routes (cases 1–15),
//! with a loopback Slack stub counting exchange calls.

#![allow(dead_code, clippy::redundant_closure)]

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Extension},
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use rakazo_adapters::EmulatorEmail;
use rakazo_adapters::slack_install::{
    SlackInstallClient, SlackInstallConfig, install_state_digest,
};
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::auth_routes::{AuthStore, auth_router_with_mailer};
use rakazo_api::auth_store_pg::PgAuthStore;
use rakazo_api::client_ip::ClientIp;
use rakazo_api::messaging_installations_pg::{InstallPgDeps, router as installations_router};
use rakazo_contracts::ids::Id;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

const SECRET: &str = "pg-msg2-secret-32chars-padding!!";
const ENCRYPTION_KEY: &str = "test-encryption-key-for-msg2";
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
    unsafe {
        std::env::set_var("ENCRYPTION_KEY", ENCRYPTION_KEY);
        std::env::set_var("BETTER_AUTH_SECRET", SECRET);
        std::env::set_var("NODE_ENV", "test");
    }
    pg_test_schema::with_schema(move |pool| exercise(pool)).await;
}

/// The scripted Slack token endpoint.
#[derive(Clone)]
enum SlackMode {
    Ok {
        team_id: String,
        team_name: String,
        token: String,
        user_id: String,
    },
    OkFalse,
    Http500,
    Malformed,
    MissingFields,
}

struct SlackStub {
    base: String,
    calls: Arc<AtomicUsize>,
    mode: Arc<std::sync::Mutex<SlackMode>>,
}

impl SlackStub {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn set_mode(&self, mode: SlackMode) {
        *self.mode.lock().unwrap() = mode;
    }
}

async fn spawn_slack_stub() -> SlackStub {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(AtomicUsize::new(0));
    let mode = Arc::new(std::sync::Mutex::new(SlackMode::Ok {
        team_id: "T1".to_owned(),
        team_name: "Team One".to_owned(),
        token: "xoxb-secret-token".to_owned(),
        user_id: "U1".to_owned(),
    }));
    let (calls2, mode2) = (calls.clone(), mode.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let (calls3, mode3) = (calls2.clone(), mode2.clone());
            tokio::spawn(async move {
                calls3.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 8192];
                let mut received: Vec<u8> = Vec::new();
                loop {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            received.extend_from_slice(&buf[..n]);
                            let text = String::from_utf8_lossy(&received).into_owned();
                            let end = text.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
                            if end > 0 {
                                let len = text[..end]
                                    .lines()
                                    .find_map(|line| {
                                        line.to_lowercase()
                                            .strip_prefix("content-length:")
                                            .and_then(|v| v.trim().parse::<usize>().ok())
                                    })
                                    .unwrap_or(0);
                                if received.len() >= end + len {
                                    break;
                                }
                            }
                        }
                    }
                }
                let (status, body) = match &*mode3.lock().unwrap() {
                    SlackMode::Ok {
                        team_id,
                        team_name,
                        token,
                        user_id,
                    } => (
                        200,
                        json!({
                            "ok": true,
                            "access_token": token,
                            "team": { "id": team_id, "name": team_name },
                            "authed_user": { "id": user_id },
                        })
                        .to_string(),
                    ),
                    SlackMode::OkFalse => (200, json!({ "ok": false, "error": "invalid_code" }).to_string()),
                    SlackMode::Http500 => (500, "boom".to_owned()),
                    SlackMode::Malformed => (200, "{not json".to_owned()),
                    SlackMode::MissingFields => (200, json!({ "ok": true }).to_string()),
                };
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });
    SlackStub {
        base: format!("http://127.0.0.1:{port}/oauth.v2.access"),
        calls,
        mode,
    }
}

struct Fx {
    pool: PgPool,
    auth: AuthStore,
}

impl Fx {
    async fn new(pool: PgPool) -> Self {
        let pg = Arc::new(PgAuthStore::new(pool.clone()));
        let auth = AuthStore::new_in_memory()
            .with_pg_backend(pg)
            .with_signup_policy(true, vec![])
            .with_secret(Some(SECRET.to_string()));
        Fx { pool, auth }
    }

    fn slack_client(&self, stub: &SlackStub) -> SlackInstallClient {
        let mut config = SlackInstallConfig::new("cid".to_owned(), "csecret".to_owned());
        config.token_base = stub.base.clone();
        config.redirect_uri =
            "http://127.0.0.1:3100/api/v1/messaging/install/slack/callback".to_owned();
        SlackInstallClient::new(config)
    }

    fn deps(&self, stub: &SlackStub) -> Arc<InstallPgDeps> {
        Arc::new(InstallPgDeps::new(
            self.pool.clone(),
            Some(self.slack_client(stub)),
            Some(ENCRYPTION_KEY.to_owned()),
            "http://localhost:3000".to_owned(),
        ))
    }

    fn deps_off(&self) -> Arc<InstallPgDeps> {
        Arc::new(InstallPgDeps::new(
            self.pool.clone(),
            None,
            Some(ENCRYPTION_KEY.to_owned()),
            "http://localhost:3000".to_owned(),
        ))
    }

    /// The app for one actor; `None` is signed out.
    fn app(&self, deps: Arc<InstallPgDeps>, actor: Option<(&str, &str)>) -> Router {
        let emulator = EmulatorEmail::new();
        let mut app = Router::new()
            .nest(
                "/api/auth",
                auth_router_with_mailer(self.auth.clone(), Arc::new(emulator)),
            )
            .merge(installations_router(deps));
        if let Some((user_id, space_id)) = actor {
            app = app.layer(Extension(ActorContext {
                actor: rakazo_contracts::ids::Actor {
                    user_id: Id::new(user_id.to_owned()).unwrap(),
                    space_id: Id::new(space_id.to_owned()).unwrap(),
                    email: String::new(),
                    is_deployment_owner: false,
                },
                session_id: Some("session-test".to_owned()),
                space_paused: None,
                user_labs: Vec::new(),
                browser_session_cookie: None,
                native_session_id: None,
            }));
        }
        app
    }
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .extension(ConnectInfo(SocketAddr::from(([203, 0, 113, 31], 443))))
        .extension(ClientIp(Some(Ipv4Addr::new(203, 0, 113, 31).into())))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response: Response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn procedure(
    fx: &Fx,
    stub: &SlackStub,
    user: &str,
    space: &str,
    name: &str,
    input: Value,
) -> (StatusCode, Value) {
    let app = fx.app(fx.deps(stub), Some((user, space)));
    call(
        &app,
        Method::POST,
        &format!("/rpc/messaging/installations/{name}"),
        json!({ "json": input }).to_string().into_bytes(),
    )
    .await
}

async fn signup(fx: &Fx, email: &str) -> (String, String) {
    let app = fx.app(
        fx.deps_off(),
        None,
    );
    let (status, value) = call(
        &app,
        Method::POST,
        "/api/auth/sign-up/email",
        json!({ "email": email, "password": PASSWORD, "name": "Msg Tester" })
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sign-up: {value}");
    let user_id = value["user"]["id"].as_str().unwrap().to_owned();
    let space_id: String = sqlx::query_scalar(
        r#"SELECT "spaceId" FROM space_members WHERE "userId" = $1
           ORDER BY "createdAt" ASC LIMIT 1"#,
    )
    .bind(&user_id)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    (user_id, space_id)
}

async fn seed_bot(
    pool: &PgPool,
    bot: &str,
    space: &str,
    owner: &str,
    name: &str,
    created_secs: i64,
) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, '#101010', 'shared', now() - ($5 || ' seconds')::interval, now())"#,
    )
    .bind(bot)
    .bind(space)
    .bind(owner)
    .bind(name)
    .bind(created_secs.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_membership(pool: &PgPool, space: &str, user: &str, org: &str) {
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'member', now())
           ON CONFLICT ("organizationId", "userId") DO UPDATE SET role = EXCLUDED.role"#,
    )
    .bind(format!("mem-{org}-{user}"))
    .bind(org)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, 'member', now())
           ON CONFLICT ("spaceId", "userId") DO UPDATE SET role = EXCLUDED.role"#,
    )
    .bind(format!("member-{space}-{user}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

async fn start_install(
    fx: &Fx,
    stub: &SlackStub,
    user: &str,
    space: &str,
    input: Value,
) -> (StatusCode, Value) {
    procedure(fx, stub, user, space, "start", input).await
}

/// Starts and returns (state, authorize url).
async fn start_state(
    fx: &Fx,
    stub: &SlackStub,
    user: &str,
    space: &str,
    input: Value,
) -> String {
    let (status, value) = start_install(fx, stub, user, space, input).await;
    assert_eq!(status, StatusCode::OK, "start: {value}");
    let url = value["json"]["url"].as_str().unwrap().to_owned();
    url.split("state=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap()
        .to_owned()
}

async fn complete_install(
    fx: &Fx,
    stub: &SlackStub,
    user: &str,
    space: &str,
    state: &str,
    code: &str,
) -> (StatusCode, Value) {
    procedure(
        fx,
        stub,
        user,
        space,
        "complete",
        json!({ "state": state, "code": code }),
    )
    .await
}

async fn session_bot(pool: &PgPool, digest: &str) -> Option<String> {
    sqlx::query_scalar(r#"SELECT "botId" FROM messaging_install_sessions WHERE id = $1"#)
        .bind(digest)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn installation_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM messaging_installations")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Case 1: mode off — list answers the empty status,
/// the write procedures answer BAD_REQUEST.
#[tokio::test]
#[ignore]
async fn mode_off_answers() {
    with_database(|pool| async move {
        let fx = Fx::new(pool).await;
        let (user, space) = signup(&fx, "off@example.com").await;
        let app = fx.app(fx.deps_off(), Some((&user, &space)));
        let call_as = |name: &'static str, input: Value| {
            let app = app.clone();
            async move {
                call(
                    &app,
                    Method::POST,
                    &format!("/rpc/messaging/installations/{name}"),
                    json!({ "json": input }).to_string().into_bytes(),
                )
                .await
            }
        };
        let (status, value) = call_as("list", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["json"]["available"], false);
        assert_eq!(value["json"]["personalLinkAvailable"], false);
        assert_eq!(value["json"]["installations"], json!([]));
        for (name, input) in [
            ("start", json!({})),
            ("complete", json!({ "state": "s", "code": "c" })),
            ("remove", json!({ "id": "x" })),
            (
                "setBot",
                json!({ "id": "x", "botId": "y" }),
            ),
        ] {
            let (status, value) = call_as(name, input).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {value}");
            assert_eq!(value["code"], "BAD_REQUEST", "{name}: {value}");
        }
    })
    .await;
}

/// Case 2: start stores the digest session; complete
/// seals the token and the session is gone.
#[tokio::test]
#[ignore]
async fn start_and_complete_happy_path() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "happy@example.com").await;
        seed_bot(&pool, "bot-main", &space, &user, "Main Bot", 100).await;
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        assert_eq!(state.len(), 64);
        let digest = install_state_digest(&state);
        assert_ne!(digest, state);
        let row: (String, String, String) = sqlx::query_as(
            r#"SELECT "userId", "spaceId", "botId" FROM messaging_install_sessions WHERE id = $1"#,
        )
        .bind(&digest)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (user.clone(), space.clone(), "bot-main".to_owned()));
        let (status, value) = complete_install(&fx, &stub, &user, &space, &state, "good-code").await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(stub.calls(), 1);
        let (ciphertext, owner): (String, Option<String>) = sqlx::query_as(
            r#"SELECT ciphertext, "ownerAddress" FROM messaging_installations
               WHERE provider = 'slack' AND "workspaceId" = 'T1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!ciphertext.contains("xoxb-secret-token"));
        assert!(
            rakazo_auth::secret_seal::open_secret(ENCRYPTION_KEY, "x", &ciphertext).is_err(),
            "sealed under the installation id, not a placeholder"
        );
        let id: String =
            sqlx::query_scalar(r#"SELECT id FROM messaging_installations WHERE ciphertext = $1"#)
                .bind(&ciphertext)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            rakazo_auth::secret_seal::open_secret(ENCRYPTION_KEY, &id, &ciphertext).unwrap(),
            "xoxb-secret-token"
        );
        assert_eq!(owner.as_deref(), Some("U1"));
        assert!(session_bot(&pool, &digest).await.is_none());
        let (status, value) =
            procedure(&fx, &stub, &user, &space, "list", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let installations = value["json"]["installations"].as_array().unwrap();
        assert_eq!(installations.len(), 1);
        assert_eq!(installations[0]["workspaceName"], "Team One");
        assert_eq!(installations[0]["botName"], "Main Bot");
    })
    .await;
}

/// Case 3: start bot resolution (chosen and default),
/// refusals are Bot not found, and Slack is never called.
#[tokio::test]
#[ignore]
async fn start_bot_resolution() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "resolve@example.com").await;
        let (teammate, _teammate_space) = signup(&fx, "teammate@example.com").await;
        let org: String = sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
            .bind(&space)
            .fetch_one(&pool)
            .await
            .unwrap();
        seed_membership(&pool, &space, &teammate, &org).await;
        seed_bot(&pool, "bot-old", &space, &user, "Old", 200).await;
        seed_bot(&pool, "bot-new", &space, &user, "New", 100).await;
        seed_bot(&pool, "bot-teammate", &space, &teammate, "Mate", 50).await;
        // Default: the oldest own bot.
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        assert_eq!(
            session_bot(&pool, &install_state_digest(&state)).await.as_deref(),
            Some("bot-old")
        );
        // Chosen in another own space works.
        let other_space = format!("space-{user}-2");
        sqlx::query(
            r#"INSERT INTO spaces (id, name, "organizationId", "createdAt")
               VALUES ($1, 'Second', $2, now())"#,
        )
        .bind(&other_space)
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();
        seed_membership(&pool, &other_space, &user, &org).await;
        seed_bot(&pool, "bot-second", &other_space, &user, "Second Bot", 10).await;
        let state = start_state(
            &fx,
            &stub,
            &user,
            &space,
            json!({ "botId": "bot-second" }),
        )
        .await;
        assert_eq!(
            session_bot(&pool, &install_state_digest(&state)).await.as_deref(),
            Some("bot-second")
        );
        // Teammate's bot, archived bot, paused space's bot: not found.
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = 'bot-new'"#)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&other_space)
            .execute(&pool)
            .await
            .unwrap();
        for bot in ["bot-teammate", "bot-new", "bot-second"] {
            let (status, value) =
                start_install(&fx, &stub, &user, &space, json!({ "botId": bot })).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{bot}: {value}");
            assert_eq!(value["message"], "Bot not found", "{bot}: {value}");
        }
        assert_eq!(stub.calls(), 0);
    })
    .await;
}

/// Case 4: complete refusals before any Slack call.
#[tokio::test]
#[ignore]
async fn complete_refusals_never_call_slack() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "refuse@example.com").await;
        let (other, _other_space) = signup(&fx, "refuse-other@example.com").await;
        let org: String = sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
            .bind(&space)
            .fetch_one(&pool)
            .await
            .unwrap();
        seed_membership(&pool, &space, &other, &org).await;
        seed_bot(&pool, "bot-r", &space, &user, "Refuser", 100).await;

        // Unknown state.
        let (status, value) =
            complete_install(&fx, &stub, &user, &space, "nope-state", "good").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(value["message"], "Bad Request");

        // Expired session.
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        sqlx::query(
            r#"UPDATE messaging_install_sessions SET "expiresAt" = now() - interval '1 minute'
               WHERE id = $1"#,
        )
        .bind(install_state_digest(&state))
        .execute(&pool)
        .await
        .unwrap();
        let (status, _) = complete_install(&fx, &stub, &user, &space, &state, "good").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Bot archived between start and complete.
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = 'bot-r'"#)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _) = complete_install(&fx, &stub, &user, &space, &state, "good").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        sqlx::query(r#"UPDATE bots SET "archivedAt" = NULL WHERE id = 'bot-r'"#)
            .execute(&pool)
            .await
            .unwrap();

        // Space paused between start and complete.
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&space)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _) = complete_install(&fx, &stub, &user, &space, &state, "good").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = NULL WHERE id = $1"#)
            .bind(&space)
            .execute(&pool)
            .await
            .unwrap();

        // Another user's session.
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        let (status, _) = complete_install(&fx, &stub, &other, &space, &state, "good").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        assert_eq!(stub.calls(), 0);
        assert_eq!(installation_count(&pool).await, 0);
    })
    .await;
}

async fn seed_conversation(
    pool: &PgPool,
    id: &str,
    space: &str,
    bot: &str,
    user: &str,
    workspace: &str,
    key: &str,
) {
    sqlx::query(
        r#"INSERT INTO external_conversations
             (id, provider, "workspaceId", "externalKey", "conversationId", "spaceId", "botId", "userId", "updatedAt")
           VALUES ($1, 'slack', $2, $3, $1, $4, $5, $6, now())"#,
    )
    .bind(id)
    .bind(workspace)
    .bind(key)
    .bind(space)
    .bind(bot)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

async fn conversation_bot(pool: &PgPool, id: &str) -> String {
    sqlx::query_scalar(r#"SELECT "botId" FROM external_conversations WHERE id = $1"#)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Case 5 (+13): completing over an existing installation
/// seals fresh and moves only its own Bot's conversations,
/// with the workspace id matched literally.
#[tokio::test]
#[ignore]
async fn complete_over_existing_moves_channels() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        stub.set_mode(SlackMode::Ok {
            team_id: "T%_X".to_owned(),
            team_name: "Percent Team".to_owned(),
            token: "xoxb-new-token".to_owned(),
            user_id: "U9".to_owned(),
        });
        let (user, space) = signup(&fx, "move@example.com").await;
        seed_bot(&pool, "bot-old", &space, &user, "Old", 200).await;
        seed_bot(&pool, "bot-new", &space, &user, "New", 100).await;
        seed_bot(&pool, "bot-third", &space, &user, "Third", 50).await;
        sqlx::query(
            r#"INSERT INTO messaging_installations
                 (id, provider, "workspaceId", "workspaceName", ciphertext, "spaceId", "userId", "botId", "createdAt", "updatedAt")
               VALUES ('inst-1', 'slack', 'T%_X', 'Old Name', 'old-sealed', $1, $2, 'bot-old', now(), now())"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        seed_conversation(&pool, "conv-1", &space, "bot-old", &user, "T%_X", "slack:T%_X:C1").await;
        seed_conversation(&pool, "conv-2", &space, "bot-third", &user, "T%_X", "slack:T%_X:C2").await;
        seed_conversation(&pool, "conv-3", &space, "bot-old", &user, "TAXB", "slack:TAXB:C1").await;
        seed_conversation(&pool, "conv-4", &space, "bot-old", &user, "T9", "slack:T9:C1").await;

        let state = start_state(
            &fx,
            &stub,
            &user,
            &space,
            json!({ "botId": "bot-new" }),
        )
        .await;
        let (status, value) = complete_install(&fx, &stub, &user, &space, &state, "good").await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let (bot_id, ciphertext, name): (String, String, String) = sqlx::query_as(
            r#"SELECT "botId", ciphertext, "workspaceName" FROM messaging_installations WHERE id = 'inst-1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(bot_id, "bot-new");
        assert_eq!(name, "Percent Team");
        assert_eq!(
            rakazo_auth::secret_seal::open_secret(ENCRYPTION_KEY, "inst-1", &ciphertext).unwrap(),
            "xoxb-new-token"
        );
        assert_eq!(conversation_bot(&pool, "conv-1").await, "bot-new");
        assert_eq!(conversation_bot(&pool, "conv-2").await, "bot-third");
        assert_eq!(conversation_bot(&pool, "conv-3").await, "bot-old");
        assert_eq!(conversation_bot(&pool, "conv-4").await, "bot-old");
    })
    .await;
}

/// Case 6: provider refusals and faults through complete.
#[tokio::test]
#[ignore]
async fn complete_provider_failures() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "faults@example.com").await;
        let (invader, _inv_space) = signup(&fx, "invader@example.com").await;
        seed_bot(&pool, "bot-f", &space, &user, "Faulty", 100).await;
        seed_bot(&pool, "bot-i", &space, &invader, "Invader", 90).await;
        let org: String = sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
            .bind(&space)
            .fetch_one(&pool)
            .await
            .unwrap();
        seed_membership(&pool, &space, &invader, &org).await;
        // An existing row owned by the first user.
        sqlx::query(
            r#"INSERT INTO messaging_installations
                 (id, provider, "workspaceId", "workspaceName", ciphertext, "spaceId", "userId", "botId", "createdAt", "updatedAt")
               VALUES ('inst-f', 'slack', 'T1', 'Team One', 'keep-me', $1, $2, 'bot-f', now(), now())"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        let kept = |pool: PgPool| async move {
            let ciphertext: String =
                sqlx::query_scalar("SELECT ciphertext FROM messaging_installations WHERE id = 'inst-f'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(ciphertext, "keep-me");
        };

        // ok:false is a refusal.
        stub.set_mode(SlackMode::OkFalse);
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        let (status, value) = complete_install(&fx, &stub, &user, &space, &state, "bad").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(value["message"], "Bad Request");
        kept(pool.clone()).await;

        // HTTP 500 is a fault with the provider's word.
        stub.set_mode(SlackMode::Http500);
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        let (status, value) = complete_install(&fx, &stub, &user, &space, &state, "bad").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{value}");
        kept(pool.clone()).await;

        // Malformed JSON is a fault.
        stub.set_mode(SlackMode::Malformed);
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        let (status, _) = complete_install(&fx, &stub, &user, &space, &state, "bad").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        kept(pool.clone()).await;

        // Missing fields are a fault in TS (the one fault message).
        stub.set_mode(SlackMode::MissingFields);
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        let (status, value) = complete_install(&fx, &stub, &user, &space, &state, "bad").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{value}");
        assert_eq!(value["message"], "Slack workspace authorization failed");
        kept(pool.clone()).await;

        // A workspace owned by someone else in the space: refused.
        stub.set_mode(SlackMode::Ok {
            team_id: "T1".to_owned(),
            team_name: "Team One".to_owned(),
            token: "xoxb-secret-token".to_owned(),
            user_id: "U1".to_owned(),
        });
        let state = start_state(
            &fx,
            &stub,
            &invader,
            &space,
            json!({ "botId": "bot-i" }),
        )
        .await;
        let (status, _) = complete_install(&fx, &stub, &invader, &space, &state, "good").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        kept(pool.clone()).await;
        assert_eq!(installation_count(&pool).await, 1);
    })
    .await;
}

/// Case 7: a completed state cannot be replayed.
#[tokio::test]
#[ignore]
async fn complete_replay_is_refused() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "replay@example.com").await;
        seed_bot(&pool, "bot-rp", &space, &user, "Replay", 100).await;
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        let (status, _) = complete_install(&fx, &stub, &user, &space, &state, "good").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = complete_install(&fx, &stub, &user, &space, &state, "good").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(stub.calls(), 1);
        assert_eq!(installation_count(&pool).await, 1);
    })
    .await;
}

/// Case 8: two completes at once — one wins, one row.
#[tokio::test]
#[ignore]
async fn complete_concurrent_one_wins() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "race@example.com").await;
        seed_bot(&pool, "bot-race", &space, &user, "Racer", 100).await;
        let state = start_state(&fx, &stub, &user, &space, json!({})).await;
        let app1 = fx.app(fx.deps(&stub), Some((&user, &space)));
        let app2 = fx.app(fx.deps(&stub), Some((&user, &space)));
        let body = json!({ "json": { "state": state, "code": "good" } })
            .to_string()
            .into_bytes();
        let (r1, r2) = tokio::join!(
            call(&app1, Method::POST, "/rpc/messaging/installations/complete", body.clone()),
            call(&app2, Method::POST, "/rpc/messaging/installations/complete", body),
        );
        let oks = [r1.0, r2.0]
            .iter()
            .filter(|s| **s == StatusCode::OK)
            .count();
        assert_eq!(oks, 1, "{r1:?} {r2:?}");
        assert_eq!(installation_count(&pool).await, 1);
    })
    .await;
}

/// Case 9: setBot happy path, same-bot no-op, refusals.
#[tokio::test]
#[ignore]
async fn set_bot_cases() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "setbot@example.com").await;
        let (teammate, _ts) = signup(&fx, "setbot-mate@example.com").await;
        let org: String = sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
            .bind(&space)
            .fetch_one(&pool)
            .await
            .unwrap();
        seed_membership(&pool, &space, &teammate, &org).await;
        seed_bot(&pool, "bot-a", &space, &user, "A", 200).await;
        seed_bot(&pool, "bot-b", &space, &user, "B", 100).await;
        seed_bot(&pool, "bot-mate", &space, &teammate, "Mate", 90).await;
        let other_space = format!("space-{user}-paused");
        sqlx::query(
            r#"INSERT INTO spaces (id, name, "organizationId", "pausedAt", "createdAt")
               VALUES ($1, 'Paused', $2, now(), now())"#,
        )
        .bind(&other_space)
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();
        seed_membership(&pool, &other_space, &user, &org).await;
        seed_bot(&pool, "bot-paused", &other_space, &user, "Paused Bot", 80).await;
        sqlx::query(
            r#"INSERT INTO messaging_installations
                 (id, provider, "workspaceId", "workspaceName", ciphertext, "spaceId", "userId", "botId", "createdAt", "updatedAt")
               VALUES ('inst-sb', 'slack', 'T1', 'Team One', 'sealed', $1, $2, 'bot-a', now(), now())"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        seed_conversation(&pool, "conv-sb", &space, "bot-a", &user, "T1", "slack:T1:C1").await;
        let set_bot = |id: &'static str, bot: &'static str| {
            let fx = &fx;
            let stub = &stub;
            let user = user.clone();
            let space = space.clone();
            async move {
                procedure(
                    fx,
                    stub,
                    &user,
                    &space,
                    "setBot",
                    json!({ "id": id, "botId": bot }),
                )
                .await
            }
        };
        // Happy path: channels move.
        let (status, value) = set_bot("inst-sb", "bot-b").await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(conversation_bot(&pool, "conv-sb").await, "bot-b");
        // Same bot: no-op success.
        let (status, _) = set_bot("inst-sb", "bot-b").await;
        assert_eq!(status, StatusCode::OK);
        // Refusals.
        for bot in ["bot-paused", "bot-mate"] {
            let (status, value) = set_bot("inst-sb", bot).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{bot}: {value}");
            assert_eq!(value["message"], "Bot not found");
        }
        // An archived new bot is refused.
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = 'bot-a'"#)
            .execute(&pool)
            .await
            .unwrap();
        let (status, value) = set_bot("inst-sb", "bot-a").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
        assert_eq!(value["message"], "Bot not found");
        // Unknown installation.
        let (status, value) = set_bot("inst-missing", "bot-a").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
        assert_eq!(value["message"], "Workspace not found");
    })
    .await;
}

/// Case 10: list ordering and personal-link availability.
#[tokio::test]
#[ignore]
async fn list_ordering_and_personal_link() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "list@example.com").await;
        let (teammate, _ts) = signup(&fx, "list-mate@example.com").await;
        let org: String = sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
            .bind(&space)
            .fetch_one(&pool)
            .await
            .unwrap();
        seed_membership(&pool, &space, &teammate, &org).await;
        // Current bot is Zed (installed); Alpha sorts first by name.
        seed_bot(&pool, "bot-zed", &space, &user, "Zed", 200).await;
        seed_bot(&pool, "bot-alpha", &space, &user, "Alpha", 100).await;
        let (status, value) =
            procedure(&fx, &stub, &user, &space, "list", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["json"]["personalLinkAvailable"], false);
        let bots = value["json"]["bots"].as_array().unwrap();
        assert_eq!(bots[0]["name"], "Alpha", "name order before any install");

        // Teammate installs the same workspace first.
        seed_bot(&pool, "bot-mate", &space, &teammate, "Mate", 150).await;
        let state = start_state(
            &fx,
            &stub,
            &teammate,
            &space,
            json!({ "botId": "bot-mate" }),
        )
        .await;
        let (status, _) = complete_install(&fx, &stub, &teammate, &space, &state, "good").await;
        assert_eq!(status, StatusCode::OK);

        // My list: personal link available, only my (zero)
        // installations, bots still name-ordered.
        let (status, value) =
            procedure(&fx, &stub, &user, &space, "list", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["json"]["personalLinkAvailable"], true);
        assert_eq!(value["json"]["installations"], json!([]));

        // I install a different workspace (reconnect as the
        // first user over the teammate's row is refused, so
        // use a fresh team id for my own row).
        stub.set_mode(SlackMode::Ok {
            team_id: "T2".to_owned(),
            team_name: "Team Two".to_owned(),
            token: "xoxb-mine".to_owned(),
            user_id: "U2".to_owned(),
        });
        let state = start_state(
            &fx,
            &stub,
            &user,
            &space,
            json!({ "botId": "bot-zed" }),
        )
        .await;
        let (status, _) = complete_install(&fx, &stub, &user, &space, &state, "good").await;
        assert_eq!(status, StatusCode::OK);
        let (status, value) =
            procedure(&fx, &stub, &user, &space, "list", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let bots = value["json"]["bots"].as_array().unwrap();
        assert_eq!(bots[0]["name"], "Zed", "current bot first");
        assert_eq!(bots[1]["name"], "Alpha");
        let installations = value["json"]["installations"].as_array().unwrap();
        assert_eq!(installations.len(), 1);
        assert_eq!(installations[0]["botId"], "bot-zed");
    })
    .await;
}

/// Case 11: remove semantics.
#[tokio::test]
#[ignore]
async fn remove_cases() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "remove@example.com").await;
        let (other, _os) = signup(&fx, "remove-other@example.com").await;
        seed_bot(&pool, "bot-rm", &space, &user, "Removable", 100).await;
        sqlx::query(
            r#"INSERT INTO messaging_installations
                 (id, provider, "workspaceId", "workspaceName", ciphertext, "spaceId", "userId", "botId", "createdAt", "updatedAt")
               VALUES ('inst-rm', 'slack', 'T1', 'Team One', 'sealed-rm', $1, $2, 'bot-rm', now(), now()),
                      ('inst-other', 'slack', 'T2', 'Team Two', 'sealed-other', $1, $3, 'bot-rm', now(), now())"#,
        )
        .bind(&space)
        .bind(&user)
        .bind(&other)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO messaging_identities
                 (id, provider, "spaceId", "dmThreadId", "botId", "userId", address, "createdAt", "updatedAt")
               VALUES ('ident-1', 'slack', $1, 'slack:T1:C9', 'bot-rm', $2, 'U1', now(), now())"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        seed_conversation(&pool, "conv-rm", &space, "bot-rm", &user, "T1", "slack:T1:C1").await;
        let exists = |id: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM messaging_installations WHERE id = $1)",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        // Unknown id: ok, nothing changes.
        let (status, value) =
            procedure(&fx, &stub, &user, &space, "remove", json!({ "id": "inst-missing" })).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(exists("inst-rm").await);
        // Another user's installation: ok, row remains.
        let (status, value) =
            procedure(&fx, &stub, &user, &space, "remove", json!({ "id": "inst-other" })).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(exists("inst-other").await);
        // Own removal: row and identities gone, conversations stay.
        let (status, value) =
            procedure(&fx, &stub, &user, &space, "remove", json!({ "id": "inst-rm" })).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(!exists("inst-rm").await);
        let identities: i64 = sqlx::query_scalar("SELECT count(*) FROM messaging_identities")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(identities, 0);
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM external_conversations WHERE id = 'conv-rm')"
        )
        .fetch_one(&pool)
        .await
        .unwrap());
        assert!(exists("inst-other").await);
    })
    .await;
}

/// Case 12: removing the answering bot frees its
/// workspaces; the others keep theirs, channels moved.
#[tokio::test]
#[ignore]
async fn remove_for_bot_cases() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let (user, space) = signup(&fx, "forbot@example.com").await;
        seed_bot(&pool, "bot-doomed", &space, &user, "Doomed", 200).await;
        seed_bot(&pool, "bot-keeper", &space, &user, "Keeper", 100).await;
        sqlx::query(
            r#"INSERT INTO messaging_installations
                 (id, provider, "workspaceId", "workspaceName", ciphertext, "spaceId", "userId", "botId", "createdAt", "updatedAt")
               VALUES ('inst-doomed', 'slack', 'T1', 'Team One', 'sealed-1', $1, $2, 'bot-doomed', now(), now()),
                      ('inst-keeper', 'slack', 'T2', 'Team Two', 'sealed-2', $1, $2, 'bot-keeper', now(), now())"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO messaging_identities
                 (id, provider, "spaceId", "dmThreadId", "botId", "userId", address, "createdAt", "updatedAt")
               VALUES ('ident-d', 'slack', $1, 'slack:T1:C9', 'bot-doomed', $2, 'U1', now(), now())"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        seed_conversation(&pool, "conv-d1", &space, "bot-doomed", &user, "T1", "slack:T1:C1").await;
        seed_conversation(&pool, "conv-k1", &space, "bot-doomed", &user, "T2", "slack:T2:C1").await;
        let mut tx = pool.begin().await.unwrap();
        rakazo_db::messaging_installations::remove_for_bot(
            &mut tx,
            "bot-doomed",
            &space,
            &user,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let remaining: Vec<String> =
            sqlx::query_scalar("SELECT id FROM messaging_installations ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(remaining, ["inst-keeper"]);
        let identities: i64 = sqlx::query_scalar("SELECT count(*) FROM messaging_identities")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(identities, 0);
        // The keeper workspace's conversations moved to its bot;
        // the doomed workspace's conversations are untouched
        // (its installation is gone, rows remain for teardown).
        assert_eq!(conversation_bot(&pool, "conv-k1").await, "bot-keeper");
        assert_eq!(conversation_bot(&pool, "conv-d1").await, "bot-doomed");
    })
    .await;
}

/// Case 14 (+ callback): signed-out calls are
/// unauthorised; the callback redirects with the query
/// unchanged.
#[tokio::test]
#[ignore]
async fn signed_out_and_callback() {
    with_database(|pool| async move {
        let fx = Fx::new(pool.clone()).await;
        let stub = spawn_slack_stub().await;
        let (user, space) = signup(&fx, "anon@example.com").await;
        let _ = (&user, &space);
        let app = fx.app(fx.deps(&stub), None);
        for name in ["list", "start", "complete", "remove", "setBot"] {
            let (status, value) = call(
                &app,
                Method::POST,
                &format!("/rpc/messaging/installations/{name}"),
                json!({ "json": {} }).to_string().into_bytes(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}: {value}");
            assert_eq!(value["code"], "UNAUTHORIZED", "{name}: {value}");
        }
        // Callback: 302 to the web consent page, query kept.
        let request = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/messaging/install/slack/callback?code=abc&state=xyz")
            .body(Body::empty())
            .unwrap();
        let response: Response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        let location = response
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(
            location,
            "http://localhost:3000/messaging/slack/callback?code=abc&state=xyz"
        );
        // And without a query.
        let request = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/messaging/install/slack/callback")
            .body(Body::empty())
            .unwrap();
        let response: Response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        let location = response
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(location, "http://localhost:3000/messaging/slack/callback");
    })
    .await;
}

/// Case 15: the credential-cleanup job's Ack/Err split.
#[tokio::test]
#[ignore]
async fn credential_cleanup_job_cases() {
    with_database(|pool| async move {
        use rakazo_db::queue::ClaimedJob;
        use rakazo_worker::dispatch::JobContext;
        use rakazo_worker::queue::WorkerQueue;
        use std::sync::Arc as StdArc;
        let fx = Fx::new(pool.clone()).await;
        let (user, space) = signup(&fx, "job@example.com").await;
        seed_bot(&pool, "bot-job", &space, &user, "Job", 100).await;
        sqlx::query(
            r#"INSERT INTO messaging_installations
                 (id, provider, "workspaceId", "workspaceName", ciphertext, "spaceId", "userId", "botId", "createdAt", "updatedAt")
               VALUES ('inst-job', 'slack', 'T1', 'Team One', 'held-ref', $1, $2, 'bot-job', now(), now())"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        let handler =
            rakazo_worker::messaging_credential_cleanup::messaging_credential_cleanup_handler(
                pool.clone(),
            );
        let ctx = JobContext {
            worker_id: "worker-test".to_owned(),
            stopping: rakazo_adapters::AbortSignal::new(),
            drain: rakazo_adapters::AbortSignal::new(),
            queue: StdArc::new(WorkerQueue::memory()),
        };
        let run = |payload: Value| {
            let handler = handler.clone();
            let ctx = JobContext {
                worker_id: ctx.worker_id.clone(),
                stopping: rakazo_adapters::AbortSignal::new(),
                drain: rakazo_adapters::AbortSignal::new(),
                queue: ctx.queue.clone(),
            };
            async move {
                handler(
                    ctx,
                    ClaimedJob {
                        id: 1,
                        name: "messaging.credential-cleanup".to_owned(),
                        payload,
                        queue_name: None,
                        attempts: 1,
                        max_attempts: 3,
                        replace_key: None,
                        locked_by: "worker-test".to_owned(),
                    },
                )
                .await
            }
        };
        // Inline sealed reference: done.
        let outcome = run(json!({ "installationId": "inst-job", "ref": "v2:abc123" })).await;
        assert!(matches!(
            outcome,
            Ok(rakazo_worker::dispatch::HandlerOutcome::Ack)
        ));
        // Still held by the row: done.
        let outcome = run(json!({ "installationId": "inst-job", "ref": "held-ref" })).await;
        assert!(matches!(
            outcome,
            Ok(rakazo_worker::dispatch::HandlerOutcome::Ack)
        ));
        // Remote reference nobody holds: retryable error.
        let outcome = run(json!({ "installationId": "inst-job", "ref": "remote:xyz" })).await;
        assert!(outcome.is_err(), "{outcome:?}");
        // Malformed payloads: rejected.
        for payload in [
            json!({}),
            json!({ "installationId": "inst-job" }),
            json!({ "installationId": "", "ref": "v2:x" }),
            json!({ "installationId": "inst-job", "ref": "" }),
            json!({ "installationId": 7, "ref": "v2:x" }),
        ] {
            let outcome = run(payload).await;
            assert!(outcome.is_err(), "{outcome:?}");
        }
    })
    .await;
}
