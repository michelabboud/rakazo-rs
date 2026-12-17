//! Served PostgreSQL acceptance fixtures. Run ignored tests against a test database.

use std::{process::Command, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use rakazo_api::app::{AppState, try_live_router};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use tower::ServiceExt;

#[path = "../../src/pg_test_schema.rs"]
mod pg_test_schema;

const TEST_PROCESS: &str = "RAKAZO_PG_AREA_TEST_PROCESS";
const SPACE_HEADER: &str = "x-rakazo-space-id";
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(10);
const LOCK_POLL: Duration = Duration::from_millis(25);

pub async fn with_area(deployment_board: bool, exercise: impl AsyncFnOnce(Area)) {
    let thread = std::thread::current();
    let test_name = thread.name().expect("named acceptance test");
    let database_url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .expect("requires TEST_DATABASE_URL");
    if std::env::var(TEST_PROCESS).as_deref() != Ok(test_name) {
        // Router configuration is process-wide. Each test gets its own environment.
        let status = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--ignored", "--exact", test_name])
            .env(TEST_PROCESS, test_name)
            .env("RAKAZO_STORE", "postgres")
            .env("NODE_ENV", "test")
            .env("SIGNUPS_ENABLED", "true")
            .env_remove("SIGNUP_ALLOWLIST")
            .env(
                "TICKET_BOARD_ENABLED",
                if deployment_board { "true" } else { "false" },
            )
            .status()
            .expect("start PostgreSQL acceptance test");
        assert!(
            status.success(),
            "{test_name} failed in the PostgreSQL test process"
        );
        return;
    }
    pg_test_schema::with_schema(async |pool| {
        exercise(Area::new(database_url.trim().to_owned(), pool).await).await;
    })
    .await;
}

pub struct Session {
    pub user_id: String,
    cookie: String,
}

pub struct Area {
    pub pool: PgPool,
    pub primary: String,
    pub other: String,
    pub owner: Session,
    pub member: Session,
    pub former: Session,
    pub outsider: Session,
    database_url: String,
    router: Router,
}

impl Area {
    async fn new(database_url: String, pool: PgPool) -> Self {
        let mut tx = pool.begin().await.expect("begin acceptance fixture");
        let primary = space(&mut tx, "Primary Space").await;
        let other = space(&mut tx, "Other Space").await;
        let owner = session(&mut tx, "Owner").await;
        let member = session(&mut tx, "Member").await;
        let former = session(&mut tx, "Former member").await;
        let outsider = session(&mut tx, "Outsider").await;
        join(&mut tx, &primary, &owner, "owner").await;
        join(&mut tx, &primary, &member, "member").await;
        join(&mut tx, &primary, &former, "member").await;
        join(&mut tx, &other, &former, "member").await;
        join(&mut tx, &other, &owner, "owner").await;
        join(&mut tx, &other, &outsider, "owner").await;
        tx.commit().await.expect("commit acceptance fixture");

        let router = live_router(&database_url, &pool);
        Self {
            router,
            pool,
            primary,
            other,
            owner,
            member,
            former,
            outsider,
            database_url,
        }
    }

    pub fn restart(&mut self) {
        self.router = live_router(&self.database_url, &self.pool);
    }

    pub async fn revoke_former_membership(&self) {
        let deleted =
            sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
                .bind(&self.primary)
                .bind(&self.former.user_id)
                .execute(&self.pool)
                .await
                .expect("revoke test membership");
        assert_eq!(deleted.rows_affected(), 1);
    }

    #[allow(dead_code, reason = "each area compiles its own copy of the fixture")]
    pub async fn pause_primary(&self) {
        let updated = sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&self.primary)
            .execute(&self.pool)
            .await
            .expect("pause test space");
        assert_eq!(updated.rows_affected(), 1);
    }

    pub async fn rpc(
        &self,
        session: Option<&Session>,
        space_id: &str,
        procedure: &str,
        input: Value,
    ) -> Reply {
        let mut request = Request::post(format!("/rpc/{procedure}"))
            .header("content-type", "application/json")
            .header(SPACE_HEADER, space_id);
        if let Some(session) = session {
            request = request.header("cookie", &session.cookie);
        }
        let response = self
            .router
            .clone()
            .oneshot(
                request
                    .body(Body::from(json!({"json": input}).to_string()))
                    .expect("RPC request"),
            )
            .await
            .expect("send RPC through live router");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
            .await
            .expect("read RPC response");
        let body: Value = serde_json::from_slice(&bytes).expect("RPC JSON response");
        Reply {
            procedure: procedure.to_owned(),
            status,
            envelope: body,
        }
    }

    /// Snapshot the whole affected data set, including rows owned by denied callers.
    pub async fn assert_refused<T: PartialEq>(
        &self,
        calls: &[(&str, Value)],
        snapshot: impl AsyncFn() -> T,
    ) {
        let before = snapshot().await;
        for (name, session) in [
            ("outsider", Some(&self.outsider)),
            ("former member", Some(&self.former)),
            ("signed-out caller", None),
        ] {
            for (procedure, input) in calls {
                let reply = self
                    .rpc(session, &self.primary, procedure, input.clone())
                    .await;
                reply.error(401, "UNAUTHORIZED", "Unauthorized");
                assert!(
                    snapshot().await == before,
                    "{procedure} changed rows for {name}"
                );
            }
        }
    }

    /// Exercise area-level scope with a session that passes the sign-in guard.
    pub async fn assert_scoped<T: PartialEq>(
        &self,
        session: &Session,
        space: &str,
        calls: &[(&str, Value, ExpectedReply)],
        snapshot: impl AsyncFn() -> T,
    ) {
        let before = snapshot().await;
        for (procedure, input, expected) in calls {
            let reply = self
                .rpc(Some(session), space, procedure, input.clone())
                .await;
            match expected {
                ExpectedReply::Error(status, code, message) => {
                    reply.error(*status, code, message);
                    assert!(
                        reply.envelope
                            == json!({"json": {"status": status, "code": code, "message": message}}),
                        "{procedure} returned data outside the expected error"
                    );
                }
                ExpectedReply::Ok(value) => {
                    assert_eq!(reply.status, StatusCode::OK, "{procedure}");
                    assert!(
                        reply.envelope == json!({"json": value}),
                        "{procedure} returned data outside the caller's scope"
                    );
                }
            }
            assert!(
                snapshot().await == before,
                "{procedure} changed scoped rows"
            );
        }
    }

    pub async fn bot(&self, space_id: &str, owner: &Session, mode: &str, archived: bool) -> String {
        let id = fixture_id("bot");
        let mut tx = self.pool.begin().await.expect("begin bot fixture");
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode",
                                 "archivedAt", "updatedAt")
               VALUES ($1, $2, $3, 'Acceptance bot', '#123456', $4,
                       CASE WHEN $5 THEN now() END, now())"#,
        )
        .bind(&id)
        .bind(space_id)
        .bind(&owner.user_id)
        .bind(mode)
        .bind(archived)
        .execute(&mut *tx)
        .await
        .expect("insert bot fixture");
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "botId", "userId") VALUES ($1, $2, $3, $4)"#,
        )
        .bind(fixture_id("thread"))
        .bind(space_id)
        .bind(&id)
        .bind(&owner.user_id)
        .execute(&mut *tx)
        .await
        .expect("insert bot thread");
        tx.commit().await.expect("commit bot fixture");
        id
    }
}

pub enum ExpectedReply {
    Error(u16, &'static str, &'static str),
    Ok(Value),
}

pub struct Reply {
    procedure: String,
    pub status: StatusCode,
    envelope: Value,
}

impl Reply {
    pub fn ok(mut self) -> Value {
        assert_eq!(self.status, StatusCode::OK, "{}", self.procedure);
        self.envelope.get_mut("json").expect("RPC envelope").take()
    }

    pub fn error(&self, status: u16, code: &str, message: &str) {
        assert_eq!(self.status.as_u16(), status, "{}", self.procedure);
        let body = self.envelope.get("json").expect("RPC envelope");
        assert!(body["code"] == code, "{} expected {code}", self.procedure);
        assert!(
            body["message"] == message,
            "{} expected {message}",
            self.procedure
        );
        assert_eq!(body["status"], status, "{}", self.procedure);
    }
}

fn live_router(database_url: &str, pool: &PgPool) -> Router {
    try_live_router(AppState {
        database_url: Some(database_url.to_owned()),
        pool: Some(pool.clone()),
    })
    .expect("build served PostgreSQL router")
}

pub fn fixture_id(prefix: &str) -> String {
    let nonce = rakazo_auth::generate_session_token().expect("fixture nonce");
    // Lowercase hex IDs also give list tests a portable lexical order.
    format!(
        "{prefix}_{}",
        &rakazo_auth::hash_session_token(&nonce)[..24]
    )
}

async fn space(tx: &mut Transaction<'_, Postgres>, name: &str) -> String {
    let id = fixture_id("space");
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt") VALUES ($1, $2, $1, now())"#,
    )
    .bind(&id)
    .bind(name)
    .execute(&mut **tx)
    .await
    .expect("insert organization");
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault") VALUES ($1, $1, $2, true)"#,
    )
    .bind(&id)
    .bind(name)
    .execute(&mut **tx)
    .await
    .expect("insert space");
    id
}

async fn session(tx: &mut Transaction<'_, Postgres>, name: &str) -> Session {
    let user_id = fixture_id("user");
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", "updatedAt")
                   VALUES ($1, $2, $3, true, now())"#,
    )
    .bind(&user_id)
    .bind(name)
    .bind(format!("{user_id}@example.com"))
    .execute(&mut **tx)
    .await
    .expect("insert test user");
    let token = rakazo_auth::generate_session_token().expect("session token");
    sqlx::query(
        r#"INSERT INTO session (id, "userId", token, "expiresAt", "updatedAt")
                   VALUES ($1, $2, $3, now() + interval '1 day', now())"#,
    )
    .bind(fixture_id("session"))
    .bind(&user_id)
    .bind(&token)
    .execute(&mut **tx)
    .await
    .expect("insert test session");
    Session {
        user_id,
        cookie: format!("better-auth.session_token={token}"),
    }
}

async fn join(tx: &mut Transaction<'_, Postgres>, space_id: &str, session: &Session, role: &str) {
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $2, $3, $4, now())"#,
    )
    .bind(fixture_id("membership"))
    .bind(space_id)
    .bind(&session.user_id)
    .bind(role)
    .execute(&mut **tx)
    .await
    .expect("insert space membership");
}

pub async fn wait_for_blocked_requests(pool: &PgPool, holder: i32, expected: i64) {
    tokio::time::timeout(LOCK_WAIT, async {
        loop {
            let blocked: i64 = sqlx::query_scalar(
                r#"WITH RECURSIVE waiters(pid) AS (
                       SELECT $1::int
                       UNION
                       SELECT a.pid FROM pg_stat_activity a JOIN waiters w
                           ON w.pid = ANY(pg_blocking_pids(a.pid))
                       WHERE a.datname = current_database() AND a.wait_event_type = 'Lock'
                   )
                   SELECT count(*) - 1 FROM waiters"#,
            )
            .bind(holder)
            .fetch_one(pool)
            .await
            .expect("observe PostgreSQL lock queue");
            if blocked >= expected {
                break;
            }
            tokio::time::sleep(LOCK_POLL).await;
        }
    })
    .await
    .expect("requests are waiting for the held row");
}
