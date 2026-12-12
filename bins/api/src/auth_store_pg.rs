//! Postgres twin of [`crate::auth_routes::AuthStore`] over the Better Auth
//! base tables (`"user"`, `"session"`, `"account"` from
//! `crates/db/migrations/0001_base.sql`) for the hot paths: user by email,
//! sign-up/sign-in (credential account), and session create / lookup /
//! delete. Method names and return shapes mirror the in-memory store so
//! the integrator can swap it behind `auth_routes` handlers; those
//! handlers still take the concrete in-memory `AuthStore`, so this twin
//! is not wired into the router yet (selection lives in `app.rs`).
//!
//! Semantics kept from the in-memory twin:
//! - Passwords are Argon2id PHC strings (`rakazo-auth`), stored on the
//!   credential `account` row (`providerId = 'credential'`,
//!   `accountId = user.id`), the Better Auth email+password shape.
//! - Only the SHA-256 hash of a session token is stored (in
//!   `session."token"`), like the in-memory `token_hash`; presented
//!   tokens are hashed before lookup. Expired sessions delete on read.
//! - Unknown email and wrong password answer identically.
//!
//! Not covered (integrator follow-ups, same as the module TODOs in
//! `auth_routes`): email OTP and password-reset rows (would land on the
//! `verification` table), signed session cookies, bootstrap hooks.

use chrono::{DateTime, Utc};
use rakazo_auth::{
    MAX_PASSWORD_LENGTH, MIN_PASSWORD_LENGTH, generate_session_token, hash_password,
    hash_session_token, verify_password,
};
use sqlx::{PgPool, Row};

use crate::auth_routes::{AuthError, SESSION_EXPIRES_IN_SECONDS, SessionRecord, UserRecord};

pub type PgAuthResult<T> = Result<T, AuthError>;

/// Mirror of the in-memory store's email shape check (trim + lowercase,
/// one `@`, dotted domain). Duplicated here because `auth_routes`
/// keeps its helpers private; keep the two in step.
fn normalize_email(email: &str) -> PgAuthResult<String> {
    let email = email.trim().to_lowercase();
    match email.split_once('@') {
        Some((local, domain))
            if !local.is_empty() && domain.contains('.') && !domain.starts_with('.') =>
        {
            Ok(email)
        }
        _ => Err(AuthError::invalid_email()),
    }
}

/// Mirror of the in-memory store's password length validation.
fn validate_password(password: &str) -> PgAuthResult<()> {
    let len = password.chars().count();
    if len < MIN_PASSWORD_LENGTH {
        return Err(AuthError::password_too_short());
    }
    if len > MAX_PASSWORD_LENGTH {
        return Err(AuthError::password_too_long());
    }
    Ok(())
}

fn new_id(prefix: &str) -> String {
    // Same shape as the in-memory store: prefix + 16 hex chars of token.
    let token = generate_session_token().unwrap_or_default();
    format!("{prefix}_{}", &token[..token.len().min(16)])
}

fn unix_to_dt(unix: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(unix, 0).unwrap_or_default()
}

fn dt_to_unix(ts: DateTime<Utc>) -> i64 {
    ts.timestamp()
}

// ---------------------------------------------------------------------------
// SQL builders (pure constants; offline tests pin table/column shapes).
// ---------------------------------------------------------------------------

/// User by email with its credential password hash (LEFT JOIN account:
/// OTP-only users have no credential row and `password_hash` is NULL).
pub const USER_BY_EMAIL_SQL: &str = r#"SELECT u."id" AS id, u."email" AS email,
  u."name" AS name, a."password" AS password_hash,
  u."emailVerified" AS email_verified, u."createdAt" AS created_at,
  u."updatedAt" AS updated_at
  FROM "user" u
  LEFT JOIN "account" a ON a."userId" = u."id" AND a."providerId" = 'credential'
  WHERE u."email" = $1"#;

/// Same projection by user id (session-join helper shape).
pub const USER_BY_ID_SQL: &str = r#"SELECT u."id" AS id, u."email" AS email,
  u."name" AS name, a."password" AS password_hash,
  u."emailVerified" AS email_verified, u."createdAt" AS created_at,
  u."updatedAt" AS updated_at
  FROM "user" u
  LEFT JOIN "account" a ON a."userId" = u."id" AND a."providerId" = 'credential'
  WHERE u."id" = $1"#;

/// Insert the Better Auth user row (defaults fill the profile columns).
pub const INSERT_USER_SQL: &str = r#"INSERT INTO "user"
  ("id", "name", "email", "emailVerified", "createdAt", "updatedAt")
  VALUES ($1, $2, $3, $4, $5, $6)"#;

/// Insert the credential account carrying the Argon2id PHC password.
pub const INSERT_ACCOUNT_SQL: &str = r#"INSERT INTO "account"
  ("id", "accountId", "providerId", "userId", "password", "createdAt", "updatedAt")
  VALUES ($1, $2, 'credential', $3, $4, $5, $6)"#;

/// Insert a session; `token` carries the token hash (see module doc).
pub const INSERT_SESSION_SQL: &str = r#"INSERT INTO "session"
  ("id", "expiresAt", "token", "createdAt", "updatedAt", "userId")
  VALUES ($1, $2, $3, $4, $5, $6)"#;

/// Session lookup by token hash, joined to the owning user (+ password).
pub const SESSION_BY_TOKEN_SQL: &str = r#"SELECT s."id" AS session_id,
  s."userId" AS user_id, s."token" AS token_hash,
  s."expiresAt" AS expires_at, s."createdAt" AS session_created_at,
  s."updatedAt" AS session_updated_at,
  u."id" AS id, u."email" AS email, u."name" AS name,
  a."password" AS password_hash, u."emailVerified" AS email_verified,
  u."createdAt" AS created_at, u."updatedAt" AS updated_at
  FROM "session" s
  JOIN "user" u ON u."id" = s."userId"
  LEFT JOIN "account" a ON a."userId" = u."id" AND a."providerId" = 'credential'
  WHERE s."token" = $1"#;

/// Delete one session by token hash (sign-out).
pub const DELETE_SESSION_SQL: &str = r#"DELETE FROM "session" WHERE "token" = $1"#;

/// Delete every session of a user (password-reset revocation shape).
pub const DELETE_USER_SESSIONS_SQL: &str = r#"DELETE FROM "session" WHERE "userId" = $1"#;

fn row_to_user(row: &sqlx::postgres::PgRow) -> PgAuthResult<UserRecord> {
    let created: DateTime<Utc> = row
        .try_get("created_at")
        .map_err(|e| AuthError::internal(format!("user createdAt: {e}")))?;
    let updated: DateTime<Utc> = row
        .try_get("updated_at")
        .map_err(|e| AuthError::internal(format!("user updatedAt: {e}")))?;
    Ok(UserRecord {
        id: row
            .try_get("id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        email: row
            .try_get("email")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        name: row
            .try_get("name")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        password_hash: row
            .try_get("password_hash")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        email_verified: row
            .try_get("email_verified")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        created_at_unix: dt_to_unix(created),
        updated_at_unix: dt_to_unix(updated),
    })
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    err.as_database_error().and_then(|db| db.code()).as_deref() == Some("23505")
}

// ---------------------------------------------------------------------------
// PgAuthStore
// ---------------------------------------------------------------------------

/// Postgres-backed auth store mirroring `AuthStore`'s hot-path methods
/// (async; errors are the wire `AuthError`s the handlers already map).
#[derive(Clone)]
pub struct PgAuthStore {
    pool: PgPool,
}

impl PgAuthStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// User by (normalized) email, with credential password hash if any.
    pub async fn user_by_email(&self, email: &str) -> PgAuthResult<Option<UserRecord>> {
        let email = normalize_email(email)?;
        let row = sqlx::query(USER_BY_EMAIL_SQL)
            .bind(&email)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(row_to_user(&r)?)),
            None => Ok(None),
        }
    }

    /// User by id (same projection as [`Self::user_by_email`]).
    pub async fn user_by_id(&self, user_id: &str) -> PgAuthResult<Option<UserRecord>> {
        let row = sqlx::query(USER_BY_ID_SQL)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(row_to_user(&r)?)),
            None => Ok(None),
        }
    }

    /// Create the user, its credential account, and its first session in
    /// one transaction (mirrors in-memory `sign_up`).
    pub async fn sign_up(
        &self,
        email: &str,
        password: &str,
        name: Option<&str>,
        now_unix: i64,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord)> {
        let email = normalize_email(email)?;
        validate_password(password)?;
        let password_hash =
            hash_password(password).map_err(|e| AuthError::internal(e.to_string()))?;
        if self.user_by_email(&email).await?.is_some() {
            return Err(AuthError::user_already_exists());
        }
        let display_name = name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| email.split('@').next().unwrap_or("User"))
            .to_owned();
        let user = UserRecord {
            id: new_id("user"),
            email: email.clone(),
            name: display_name.clone(),
            password_hash: Some(password_hash.clone()),
            email_verified: false,
            created_at_unix: now_unix,
            updated_at_unix: now_unix,
        };
        let now = unix_to_dt(now_unix);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        sqlx::query(INSERT_USER_SQL)
            .bind(&user.id)
            .bind(&display_name)
            .bind(&email)
            .bind(false)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                if is_unique_violation(&e) {
                    AuthError::user_already_exists()
                } else {
                    AuthError::internal(e.to_string())
                }
            })?;
        sqlx::query(INSERT_ACCOUNT_SQL)
            .bind(new_id("account"))
            .bind(&user.id)
            .bind(&user.id)
            .bind(&password_hash)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        let (token, session) = self.insert_session_on(&mut tx, &user.id, now_unix).await?;
        tx.commit()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok((user, token, session))
    }

    /// Verify credentials and open a session (mirrors in-memory `sign_in`).
    pub async fn sign_in(
        &self,
        email: &str,
        password: &str,
        now_unix: i64,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord)> {
        let Some(user) = self.user_by_email(email).await? else {
            return Err(AuthError::invalid_email_or_password());
        };
        let Some(stored) = user.password_hash.as_deref() else {
            return Err(AuthError::invalid_email_or_password());
        };
        let ok =
            verify_password(password, stored).map_err(|e| AuthError::internal(e.to_string()))?;
        if !ok {
            return Err(AuthError::invalid_email_or_password());
        }
        let (token, session) = self.create_session(&user.id, now_unix).await?;
        Ok((user, token, session))
    }

    /// Open a session for a user: returns the raw token (presented once)
    /// and the stored record (hash only).
    pub async fn create_session(
        &self,
        user_id: &str,
        now_unix: i64,
    ) -> PgAuthResult<(String, SessionRecord)> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        self.insert_session_on(&mut conn, user_id, now_unix).await
    }

    /// Shared INSERT used by both the pool connection and the sign-up tx.
    async fn insert_session_on(
        &self,
        conn: &mut sqlx::PgConnection,
        user_id: &str,
        now_unix: i64,
    ) -> PgAuthResult<(String, SessionRecord)> {
        let token = generate_session_token().map_err(|e| AuthError::internal(e.to_string()))?;
        let session = SessionRecord {
            id: new_id("session"),
            user_id: user_id.to_owned(),
            token_hash: hash_session_token(&token),
            expires_at_unix: now_unix + SESSION_EXPIRES_IN_SECONDS,
            created_at_unix: now_unix,
            updated_at_unix: now_unix,
        };
        sqlx::query(INSERT_SESSION_SQL)
            .bind(&session.id)
            .bind(unix_to_dt(session.expires_at_unix))
            .bind(&session.token_hash)
            .bind(unix_to_dt(session.created_at_unix))
            .bind(unix_to_dt(session.updated_at_unix))
            .bind(&session.user_id)
            .execute(&mut *conn)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok((token, session))
    }

    /// Resolve a presented session token to user+session. Expired rows
    /// are deleted and answer `None` (mirrors in-memory resolve).
    pub async fn resolve_session_token(
        &self,
        token: &str,
        now_unix: i64,
    ) -> PgAuthResult<Option<(UserRecord, SessionRecord)>> {
        let Some(found) = self.session_by_token(token).await? else {
            return Ok(None);
        };
        if now_unix >= found.1.expires_at_unix {
            let _ = self.delete_session(token).await;
            return Ok(None);
        }
        Ok(Some(found))
    }

    /// Session lookup by presented (raw) token, without the expiry
    /// sweep `resolve_session_token` applies.
    pub async fn session_by_token(
        &self,
        token: &str,
    ) -> PgAuthResult<Option<(UserRecord, SessionRecord)>> {
        let row = sqlx::query(SESSION_BY_TOKEN_SQL)
            .bind(hash_session_token(token))
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        let Some(r) = row else {
            return Ok(None);
        };
        let user = row_to_user(&r)?;
        let created: DateTime<Utc> = r
            .try_get("session_created_at")
            .map_err(|e| AuthError::internal(e.to_string()))?;
        let updated: DateTime<Utc> = r
            .try_get("session_updated_at")
            .map_err(|e| AuthError::internal(e.to_string()))?;
        let expires: DateTime<Utc> = r
            .try_get("expires_at")
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(Some((
            user,
            SessionRecord {
                id: r
                    .try_get("session_id")
                    .map_err(|e| AuthError::internal(e.to_string()))?,
                user_id: r
                    .try_get("user_id")
                    .map_err(|e| AuthError::internal(e.to_string()))?,
                token_hash: r
                    .try_get("token_hash")
                    .map_err(|e| AuthError::internal(e.to_string()))?,
                expires_at_unix: dt_to_unix(expires),
                created_at_unix: dt_to_unix(created),
                updated_at_unix: dt_to_unix(updated),
            },
        )))
    }

    /// Delete the session for a presented token; true when a row went.
    pub async fn delete_session(&self, token: &str) -> PgAuthResult<bool> {
        let done = sqlx::query(DELETE_SESSION_SQL)
            .bind(hash_session_token(token))
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }

    /// Sign out (delete-by-token twin of in-memory `sign_out`); signing
    /// out twice is fine, so a missing row is not an error.
    pub async fn sign_out(&self, token: &str) -> PgAuthResult<()> {
        self.delete_session(token).await?;
        Ok(())
    }

    /// Revoke every session of a user (reset-password shape).
    pub async fn delete_user_sessions(&self, user_id: &str) -> PgAuthResult<u64> {
        let done = sqlx::query(DELETE_USER_SESSIONS_SQL)
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(done.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_shapes_use_better_auth_tables() {
        assert!(
            USER_BY_EMAIL_SQL.contains("FROM \"user\" u"),
            "{USER_BY_EMAIL_SQL}"
        );
        assert!(
            USER_BY_EMAIL_SQL.contains("\"providerId\" = 'credential'"),
            "{USER_BY_EMAIL_SQL}"
        );
        assert!(
            USER_BY_EMAIL_SQL.contains("u.\"email\" = $1"),
            "{USER_BY_EMAIL_SQL}"
        );
        assert!(
            INSERT_SESSION_SQL.contains("INSERT INTO \"session\""),
            "{INSERT_SESSION_SQL}"
        );
        assert!(
            SESSION_BY_TOKEN_SQL.contains("s.\"token\" = $1"),
            "{SESSION_BY_TOKEN_SQL}"
        );
        assert!(
            SESSION_BY_TOKEN_SQL.contains("JOIN \"user\""),
            "{SESSION_BY_TOKEN_SQL}"
        );
        assert!(
            DELETE_SESSION_SQL.contains("DELETE FROM \"session\""),
            "{DELETE_SESSION_SQL}"
        );
        assert!(
            DELETE_USER_SESSIONS_SQL.contains("\"userId\" = $1"),
            "{DELETE_USER_SESSIONS_SQL}"
        );
        assert!(
            INSERT_ACCOUNT_SQL.contains("'credential'"),
            "{INSERT_ACCOUNT_SQL}"
        );
    }

    #[test]
    fn email_and_password_validation_mirror_memory_store() {
        assert_eq!(
            normalize_email("  A@Example.COM ").unwrap(),
            "a@example.com"
        );
        assert!(normalize_email("no-at-sign").is_err());
        assert!(normalize_email("@example.com").is_err());
        assert!(normalize_email("a@nodot").is_err());
        assert!(validate_password("short").is_err());
        assert!(validate_password(&"x".repeat(72)).is_ok());
    }

    #[test]
    fn unix_roundtrip_and_ids() {
        assert_eq!(dt_to_unix(unix_to_dt(1_700_000_000)), 1_700_000_000);
        let a = new_id("user");
        let b = new_id("user");
        assert!(a.starts_with("user_") && a.len() == 5 + 16 && a != b);
    }
}

/// Gated Postgres integration test (skip-pass when `TEST_DATABASE_URL`
/// is unset). Installs the Better Auth subset shapes and drives
/// sign-up -> user-by-email -> sign-in -> resolve -> sign-out.
#[cfg(test)]
mod pg_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    const SUBSET_DDL: &[&str] = &[
        r#"CREATE TABLE IF NOT EXISTS "user" (
          "id" TEXT PRIMARY KEY, "name" TEXT NOT NULL, "email" TEXT NOT NULL,
          "emailVerified" BOOLEAN NOT NULL DEFAULT FALSE,
          "createdAt" TIMESTAMPTZ NOT NULL DEFAULT now(),
          "updatedAt" TIMESTAMPTZ NOT NULL,
          CONSTRAINT "user_email_key" UNIQUE ("email"))"#,
        r#"CREATE TABLE IF NOT EXISTS "account" (
          "id" TEXT PRIMARY KEY, "accountId" TEXT NOT NULL,
          "providerId" TEXT NOT NULL, "userId" TEXT NOT NULL,
          "password" TEXT, "createdAt" TIMESTAMPTZ NOT NULL DEFAULT now(),
          "updatedAt" TIMESTAMPTZ NOT NULL)"#,
        r#"CREATE TABLE IF NOT EXISTS "session" (
          "id" TEXT PRIMARY KEY, "expiresAt" TIMESTAMPTZ NOT NULL,
          "token" TEXT NOT NULL, "createdAt" TIMESTAMPTZ NOT NULL DEFAULT now(),
          "updatedAt" TIMESTAMPTZ NOT NULL, "userId" TEXT NOT NULL,
          CONSTRAINT "session_token_key" UNIQUE ("token"))"#,
    ];

    #[tokio::test]
    async fn pg_sign_up_sign_in_session_lifecycle() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("skipping: TEST_DATABASE_URL unset");
            return;
        };
        if url.trim().is_empty() {
            eprintln!("skipping: TEST_DATABASE_URL empty");
            return;
        }
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .expect("connect TEST_DATABASE_URL");
        for ddl in SUBSET_DDL {
            sqlx::query(*ddl).execute(&pool).await.expect("subset DDL");
        }
        let store = PgAuthStore::new(pool.clone());
        let nonce = new_id("pgtest");
        let email = format!("{nonce}@example.com");
        let now = chrono::Utc::now().timestamp();
        let cleanup = |pool: PgPool, email: String| async move {
            let _ = sqlx::query(
                "DELETE FROM \"session\" WHERE \"userId\" IN \
                 (SELECT \"id\" FROM \"user\" WHERE \"email\" = $1)",
            )
            .bind(&email)
            .execute(&pool)
            .await;
            let _ = sqlx::query(
                "DELETE FROM \"account\" WHERE \"userId\" IN \
                 (SELECT \"id\" FROM \"user\" WHERE \"email\" = $1)",
            )
            .bind(&email)
            .execute(&pool)
            .await;
            let _ = sqlx::query("DELETE FROM \"user\" WHERE \"email\" = $1")
                .bind(&email)
                .execute(&pool)
                .await;
        };
        cleanup(pool.clone(), email.clone()).await;

        let (user, token, session) = store
            .sign_up(&email, "correct horse battery", Some("Pg User"), now)
            .await
            .expect("sign_up");
        // Store normalizes emails (trim + lowercase), like auth_routes.
        assert_eq!(user.email, email.to_lowercase());
        assert_eq!(user.name, "Pg User");
        assert!(user.password_hash.is_some());
        assert_eq!(session.user_id, user.id);

        let dup = store
            .sign_up(&email, "correct horse battery", None, now)
            .await;
        assert_eq!(dup.unwrap_err().code, "USER_ALREADY_EXISTS_USE");

        let by_email = store
            .user_by_email(&email)
            .await
            .expect("user_by_email")
            .expect("user row");
        assert_eq!(by_email.id, user.id);
        assert_eq!(by_email.password_hash, user.password_hash);

        let wrong = store.sign_in(&email, "wrong password!", now).await;
        assert_eq!(wrong.unwrap_err().code, "INVALID_EMAIL_OR_PASSWORD");

        let (_, token2, _) = store
            .sign_in(&email, "correct horse battery", now)
            .await
            .expect("sign_in");
        let (resolved_user, resolved_session) = store
            .resolve_session_token(&token2, now)
            .await
            .expect("resolve")
            .expect("session live");
        assert_eq!(resolved_user.id, user.id);
        assert_eq!(resolved_session.user_id, user.id);
        assert!(
            store
                .resolve_session_token(&token, now)
                .await
                .expect("resolve first")
                .is_some()
        );

        // Expired lookup answers None and sweeps the row.
        let future = now + SESSION_EXPIRES_IN_SECONDS + 1;
        assert!(
            store
                .resolve_session_token(&token2, future)
                .await
                .expect("resolve expired")
                .is_none()
        );
        assert!(
            store
                .session_by_token(&token2)
                .await
                .expect("lookup swept")
                .is_none()
        );

        store.sign_out(&token).await.expect("sign_out");
        assert!(
            store
                .resolve_session_token(&token, now)
                .await
                .expect("resolve out")
                .is_none()
        );
        store
            .sign_out(&token)
            .await
            .expect("sign_out twice is fine");

        cleanup(pool.clone(), email.clone()).await;
        pool.close().await;
    }
}
