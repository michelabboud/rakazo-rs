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
//! Email OTP, password-reset tokens, passkey challenges and passkey
//! credentials also persist here (wave-8+ bots2/auth slice): OTP rows and
//! reset tokens land on the Better Auth `verification` table (identifier
//! holds the hashed lookup key, `value` a small JSON payload — the table
//! has no attempts/JSONB column), credentials on the `passkey` table.
//! Passkey mobile codes stay in-memory only (TS encrypts the signed
//! token at rest via `symmetricEncrypt`, mobile-passkey.ts; no sealing
//! key is wired in this binary). Not covered: signed session cookies
//! (the `AuthStore` layer signs presentations over the raw tokens this
//! twin issues), bootstrap hooks.

use base64::Engine;
use chrono::{DateTime, Utc};
use rakazo_auth::{
    Ceremony, CredentialRecord, MAX_PASSWORD_LENGTH, MIN_PASSWORD_LENGTH, StoredChallenge,
    StoredOtp, generate_otp, generate_session_token, hash_password, hash_session_token,
    otp_is_expired, verify_password,
};
use sqlx::{PgPool, Row};

use crate::auth_routes::{
    AuthError, RESET_TOKEN_EXPIRES_IN_SECONDS, SESSION_EXPIRES_IN_SECONDS, SessionRecord,
    UserRecord,
};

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

/// Latest `verification` row for one lookup identifier (OTP / reset /
/// passkey-challenge rows; identifier carries the hashed lookup key).
pub const VERIFICATION_BY_IDENTIFIER_SQL: &str = r#"SELECT "id" AS id,
  "value" AS value, "expiresAt" AS expires_at
  FROM "verification" WHERE "identifier" = $1
  ORDER BY "createdAt" DESC LIMIT 1"#;

/// Insert one `verification` row.
pub const INSERT_VERIFICATION_SQL: &str = r#"INSERT INTO "verification"
  ("id", "identifier", "value", "expiresAt", "createdAt", "updatedAt")
  VALUES ($1, $2, $3, $4, $5, $6)"#;

/// Delete verification rows by lookup identifier (issue-replace, consume).
pub const DELETE_VERIFICATION_BY_IDENTIFIER_SQL: &str =
    r#"DELETE FROM "verification" WHERE "identifier" = $1"#;

/// Rewrite an OTP row's value (attempt decrement keeps the same row/expiry).
pub const UPDATE_VERIFICATION_VALUE_SQL: &str =
    r#"UPDATE "verification" SET "value" = $2, "updatedAt" = $3 WHERE "id" = $1"#;

/// Set the credential password on reset (upserted by the insert below
/// when the user has no credential account yet, e.g. OTP-only users).
pub const UPDATE_ACCOUNT_PASSWORD_SQL: &str = r#"UPDATE "account"
  SET "password" = $2, "updatedAt" = $3
  WHERE "userId" = $1 AND "providerId" = 'credential'"#;

/// Touch the user row on reset (`updatedAt` only).
pub const UPDATE_USER_UPDATED_AT_SQL: &str =
    r#"UPDATE "user" SET "updatedAt" = $2 WHERE "id" = $1"#;

/// Passkey credential projection (`passkey` table; `publicKey` holds the
/// standard-base64 form the DTO emits — TS stores `base64.encode(publicKey)`).
pub const PASSKEY_SELECT: &str = r#"SELECT "id" AS id, "name" AS name,
  "publicKey" AS public_key, "userId" AS user_id,
  "credentialID" AS credential_id, "counter" AS counter,
  "deviceType" AS device_type, "backedUp" AS backed_up,
  "transports" AS transports, "createdAt" AS created_at, "aaguid" AS aaguid
  FROM "passkey""#;

/// All credentials of one user, oldest first (memory `list_for_user` order).
pub fn list_passkeys_sql() -> String {
    format!("{PASSKEY_SELECT} WHERE \"userId\" = $1 ORDER BY \"createdAt\" ASC, \"id\" ASC")
}

/// One credential by client-facing credential id.
pub fn passkey_by_credential_id_sql() -> String {
    format!("{PASSKEY_SELECT} WHERE \"credentialID\" = $1")
}

/// One credential by row id.
pub fn passkey_by_id_sql() -> String {
    format!("{PASSKEY_SELECT} WHERE \"id\" = $1")
}

/// Insert one credential row.
pub const INSERT_PASSKEY_SQL: &str = r#"INSERT INTO "passkey"
  ("id", "name", "publicKey", "userId", "credentialID", "counter",
   "deviceType", "backedUp", "transports", "createdAt", "aaguid")
  VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"#;

/// Bump the signature counter after a verified assertion (the table has
/// no `updatedAt` column; the DTO repeats `createdAt` there).
pub const UPDATE_PASSKEY_COUNTER_SQL: &str =
    r#"UPDATE "passkey" SET "counter" = $2 WHERE "credentialID" = $1"#;

/// Rename a credential (update-passkey).
pub const RENAME_PASSKEY_SQL: &str = r#"UPDATE "passkey" SET "name" = $2 WHERE "id" = $1"#;

/// Delete one credential by row id.
pub const DELETE_PASSKEY_SQL: &str = r#"DELETE FROM "passkey" WHERE "id" = $1"#;

/// OTP lookup prefix inside `verification.identifier` (mirrors
/// `auth_routes::OTP_IDENTIFIER_PREFIX` + `StoredOtp::new` hashing:
/// the identifier column holds SHA-256("sign-in:{email}"), TS
/// `storeIdentifier: "hashed"` — no raw address at rest).
pub const OTP_IDENTIFIER_PREFIX: &str = "sign-in:";

/// Password-reset lookup prefix inside `verification.identifier`
/// (identifier holds SHA-256 of the presented token, prefixed so reset
/// rows never collide with OTP/challenge rows).
pub const RESET_IDENTIFIER_PREFIX: &str = "reset-password:";

/// Passkey-challenge lookup prefix inside `verification.identifier`.
pub const CHALLENGE_IDENTIFIER_PREFIX: &str = "passkey-challenge:";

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

    // -- verification rows (OTP / reset / passkey challenges) ----------------

    async fn verification_by_identifier(
        &self,
        identifier: &str,
    ) -> PgAuthResult<Option<(String, String, i64)>> {
        let row = sqlx::query(VERIFICATION_BY_IDENTIFIER_SQL)
            .bind(identifier)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => {
                let expires: DateTime<Utc> = r
                    .try_get("expires_at")
                    .map_err(|e| AuthError::internal(e.to_string()))?;
                Ok(Some((
                    r.try_get("id")
                        .map_err(|e| AuthError::internal(e.to_string()))?,
                    r.try_get("value")
                        .map_err(|e| AuthError::internal(e.to_string()))?,
                    dt_to_unix(expires),
                )))
            }
            None => Ok(None),
        }
    }

    async fn insert_verification(
        &self,
        identifier: &str,
        value: &str,
        expires_at_unix: i64,
        now_unix: i64,
    ) -> PgAuthResult<()> {
        sqlx::query(INSERT_VERIFICATION_SQL)
            .bind(new_id("verification"))
            .bind(identifier)
            .bind(value)
            .bind(unix_to_dt(expires_at_unix))
            .bind(unix_to_dt(now_unix))
            .bind(unix_to_dt(now_unix))
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(())
    }

    async fn delete_verification_by_identifier(&self, identifier: &str) -> PgAuthResult<()> {
        sqlx::query(DELETE_VERIFICATION_BY_IDENTIFIER_SQL)
            .bind(identifier)
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(())
    }

    /// Issue a fresh sign-in code (replaces any outstanding one); mirrors
    /// in-memory `issue_otp`. Only hashes reach the database.
    pub async fn issue_otp(&self, email: &str, now_unix: i64) -> PgAuthResult<String> {
        let email = normalize_email(email)?;
        let code = generate_otp().map_err(|e| AuthError::internal(e.to_string()))?;
        let row = StoredOtp::new(&format!("{OTP_IDENTIFIER_PREFIX}{email}"), &code, now_unix);
        self.delete_verification_by_identifier(&row.identifier_hash)
            .await?;
        self.insert_verification(
            &row.identifier_hash,
            &otp_value_json(&row),
            row.expires_at_unix,
            now_unix,
        )
        .await?;
        Ok(code)
    }

    /// Verify a sign-in code (single-use, 3 wrong guesses kill it);
    /// creates the account when the email is new. Mirrors in-memory
    /// `verify_otp` branch order and error codes.
    pub async fn verify_otp(
        &self,
        email: &str,
        code: &str,
        name: Option<&str>,
        now_unix: i64,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord)> {
        let email = normalize_email(email)?;
        let probe = StoredOtp::new(&format!("{OTP_IDENTIFIER_PREFIX}{email}"), code, now_unix);
        let identifier = probe.identifier_hash;
        let Some((row_id, value, expires_at)) =
            self.verification_by_identifier(&identifier).await?
        else {
            return Err(AuthError::otp_invalid());
        };
        let mut stored = otp_from_value(&identifier, &value, expires_at)?;
        if stored.attempts_remaining == 0 {
            self.delete_verification_by_identifier(&identifier).await?;
            return Err(AuthError::otp_too_many_attempts());
        }
        if otp_is_expired(stored.expires_at_unix, now_unix) {
            self.delete_verification_by_identifier(&identifier).await?;
            return Err(AuthError::otp_expired());
        }
        if !stored.verifies(code, now_unix) {
            stored.attempts_remaining = stored.attempts_remaining.saturating_sub(1);
            if stored.attempts_remaining == 0 {
                self.delete_verification_by_identifier(&identifier).await?;
                Err(AuthError::otp_too_many_attempts())
            } else {
                sqlx::query(UPDATE_VERIFICATION_VALUE_SQL)
                    .bind(&row_id)
                    .bind(otp_value_json(&stored))
                    .bind(unix_to_dt(now_unix))
                    .execute(&self.pool)
                    .await
                    .map_err(|e| AuthError::internal(e.to_string()))?;
                Err(AuthError::otp_invalid())
            }
        } else {
            self.delete_verification_by_identifier(&identifier).await?;
            let user = match self.user_by_email(&email).await? {
                Some(user) => user,
                None => {
                    let display_name = name
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| email.split('@').next().unwrap_or("User"))
                        .to_owned();
                    let user = UserRecord {
                        id: new_id("user"),
                        email: email.clone(),
                        name: display_name.clone(),
                        password_hash: None,
                        email_verified: true,
                        created_at_unix: now_unix,
                        updated_at_unix: now_unix,
                    };
                    let now = unix_to_dt(now_unix);
                    sqlx::query(INSERT_USER_SQL)
                        .bind(&user.id)
                        .bind(&display_name)
                        .bind(&email)
                        .bind(true)
                        .bind(now)
                        .bind(now)
                        .execute(&self.pool)
                        .await
                        .map_err(|e| {
                            if is_unique_violation(&e) {
                                AuthError::user_already_exists()
                            } else {
                                AuthError::internal(e.to_string())
                            }
                        })?;
                    user
                }
            };
            let (token, session) = self.create_session(&user.id, now_unix).await?;
            Ok((user, token, session))
        }
    }

    /// Start a password reset: raw token for the email when the account
    /// exists (HTTP answer stays generic). Mirrors in-memory
    /// `request_password_reset`; the row value is the user id.
    pub async fn request_password_reset(
        &self,
        email: &str,
        now_unix: i64,
    ) -> PgAuthResult<Option<String>> {
        let email = normalize_email(email)?;
        let Some(user) = self.user_by_email(&email).await? else {
            return Ok(None);
        };
        let token = generate_session_token().map_err(|e| AuthError::internal(e.to_string()))?;
        let identifier = format!("{RESET_IDENTIFIER_PREFIX}{}", hash_session_token(&token));
        self.insert_verification(
            &identifier,
            &user.id,
            now_unix + RESET_TOKEN_EXPIRES_IN_SECONDS,
            now_unix,
        )
        .await?;
        Ok(Some(token))
    }

    /// Complete a reset: new Argon2id hash, token consumed, every
    /// session revoked (`revokeSessionsOnPasswordReset`). Mirrors
    /// in-memory `reset_password`.
    pub async fn reset_password(
        &self,
        token: &str,
        new_password: &str,
        now_unix: i64,
    ) -> PgAuthResult<()> {
        validate_password(new_password)?;
        let password_hash =
            hash_password(new_password).map_err(|e| AuthError::internal(e.to_string()))?;
        let identifier = format!("{RESET_IDENTIFIER_PREFIX}{}", hash_session_token(token));
        let Some((_, user_id, expires_at)) = self.verification_by_identifier(&identifier).await?
        else {
            return Err(AuthError::invalid_token());
        };
        if now_unix >= expires_at {
            self.delete_verification_by_identifier(&identifier).await?;
            return Err(AuthError::invalid_token());
        }
        self.delete_verification_by_identifier(&identifier).await?;
        let now = unix_to_dt(now_unix);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        let updated = sqlx::query(UPDATE_ACCOUNT_PASSWORD_SQL)
            .bind(&user_id)
            .bind(&password_hash)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        if updated.rows_affected() == 0 {
            // OTP-only user: first credential account, like the
            // in-memory record gaining a password hash.
            sqlx::query(INSERT_ACCOUNT_SQL)
                .bind(new_id("account"))
                .bind(&user_id)
                .bind(&user_id)
                .bind(&password_hash)
                .bind(now)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| AuthError::internal(e.to_string()))?;
        }
        sqlx::query(UPDATE_USER_UPDATED_AT_SQL)
            .bind(&user_id)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        sqlx::query(DELETE_USER_SESSIONS_SQL)
            .bind(&user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(())
    }

    // -- passkey challenges (verification rows) ------------------------------

    /// Store a minted ceremony challenge under its cookie token.
    pub async fn put_challenge(
        &self,
        token: &str,
        challenge: StoredChallenge,
        now_unix: i64,
    ) -> PgAuthResult<()> {
        let identifier = format!("{CHALLENGE_IDENTIFIER_PREFIX}{token}");
        let value = serde_json::json!({
            "ceremony": match challenge.ceremony {
                Ceremony::Registration => "registration",
                Ceremony::Authentication => "authentication",
            },
            "expectedChallenge": challenge.expected_challenge,
            "userId": challenge.user_id,
        })
        .to_string();
        self.delete_verification_by_identifier(&identifier).await?;
        self.insert_verification(&identifier, &value, challenge.expires_at_unix, now_unix)
            .await
    }

    /// Consume a challenge exactly once; expired rows read as missing
    /// (memory `consume_challenge` semantics).
    pub async fn consume_challenge(
        &self,
        token: &str,
        now_unix: i64,
    ) -> PgAuthResult<Option<StoredChallenge>> {
        let identifier = format!("{CHALLENGE_IDENTIFIER_PREFIX}{token}");
        let Some((_, value, expires_at)) = self.verification_by_identifier(&identifier).await?
        else {
            return Ok(None);
        };
        self.delete_verification_by_identifier(&identifier).await?;
        if now_unix >= expires_at {
            return Ok(None);
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&value).map_err(|e| AuthError::internal(e.to_string()))?;
        let ceremony = match parsed.get("ceremony").and_then(|v| v.as_str()) {
            Some("registration") => Ceremony::Registration,
            Some("authentication") => Ceremony::Authentication,
            _ => return Ok(None),
        };
        Ok(Some(StoredChallenge {
            ceremony,
            expected_challenge: parsed
                .get("expectedChallenge")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned(),
            user_id: parsed
                .get("userId")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned(),
            expires_at_unix: expires_at,
        }))
    }

    // -- passkey credentials (passkey table) ---------------------------------
    // `native` webauthn-rs state has no column in the exported schema
    // (`passkey` table) and decodes as `None`; `updated_at_unix` repeats
    // `createdAt` (no `updatedAt` column). See module doc.

    /// All credentials of one user, oldest first.
    pub async fn list_passkeys_for_user(
        &self,
        user_id: &str,
    ) -> PgAuthResult<Vec<CredentialRecord>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(list_passkeys_sql()))
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        rows.iter().map(row_to_passkey).collect()
    }

    /// One credential by client-facing credential id.
    pub async fn get_passkey_by_credential_id(
        &self,
        credential_id: &str,
    ) -> PgAuthResult<Option<CredentialRecord>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(passkey_by_credential_id_sql()))
            .bind(credential_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(row_to_passkey(&r)?)),
            None => Ok(None),
        }
    }

    /// One credential by row id.
    pub async fn get_passkey_by_id(&self, id: &str) -> PgAuthResult<Option<CredentialRecord>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(passkey_by_id_sql()))
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(row_to_passkey(&r)?)),
            None => Ok(None),
        }
    }

    /// Insert a credential; `false` when the credential id exists
    /// (unique violation — TS PREVIOUSLY_REGISTERED shape).
    pub async fn insert_passkey(&self, record: &CredentialRecord) -> PgAuthResult<bool> {
        let public_key = base64::engine::general_purpose::STANDARD.encode(&record.public_key);
        let done = sqlx::query(INSERT_PASSKEY_SQL)
            .bind(&record.id)
            .bind(record.name.as_deref())
            .bind(&public_key)
            .bind(&record.user_id)
            .bind(&record.credential_id)
            .bind(record.counter as i32)
            .bind(&record.device_type)
            .bind(record.backed_up)
            .bind(&record.transports)
            .bind(unix_to_dt(record.created_at_unix))
            .bind(record.aaguid.as_deref())
            .execute(&self.pool)
            .await;
        match done {
            Ok(_) => Ok(true),
            Err(e) if is_unique_violation(&e) => Ok(false),
            Err(e) => Err(AuthError::internal(e.to_string())),
        }
    }

    /// Bump the signature counter after a verified assertion.
    pub async fn update_passkey_counter(
        &self,
        credential_id: &str,
        new_counter: u64,
    ) -> PgAuthResult<()> {
        sqlx::query(UPDATE_PASSKEY_COUNTER_SQL)
            .bind(credential_id)
            .bind(new_counter as i32)
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(())
    }

    /// Rename a credential; the re-read row (with `updatedAt` repeated
    /// from `createdAt`) when it exists.
    pub async fn rename_passkey(
        &self,
        id: &str,
        name: &str,
    ) -> PgAuthResult<Option<CredentialRecord>> {
        let done = sqlx::query(RENAME_PASSKEY_SQL)
            .bind(id)
            .bind(name)
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        if done.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_passkey_by_id(id).await
    }

    /// Delete one credential by row id; true when a row went.
    pub async fn delete_passkey(&self, id: &str) -> PgAuthResult<bool> {
        let done = sqlx::query(DELETE_PASSKEY_SQL)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }
}

fn otp_value_json(row: &StoredOtp) -> String {
    serde_json::json!({
        "codeHash": row.code_hash,
        "attemptsRemaining": row.attempts_remaining,
    })
    .to_string()
}

fn otp_from_value(
    identifier_hash: &str,
    value: &str,
    expires_at_unix: i64,
) -> PgAuthResult<StoredOtp> {
    let parsed: serde_json::Value =
        serde_json::from_str(value).map_err(|e| AuthError::internal(e.to_string()))?;
    Ok(StoredOtp {
        identifier_hash: identifier_hash.to_owned(),
        code_hash: parsed
            .get("codeHash")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned(),
        expires_at_unix,
        attempts_remaining: parsed
            .get("attemptsRemaining")
            .and_then(|v| v.as_u64())
            .unwrap_or_default() as u32,
    })
}

fn row_to_passkey(row: &sqlx::postgres::PgRow) -> PgAuthResult<CredentialRecord> {
    let created: DateTime<Utc> = row
        .try_get("created_at")
        .map_err(|e| AuthError::internal(e.to_string()))?;
    let public_key_text: String = row
        .try_get("public_key")
        .map_err(|e| AuthError::internal(e.to_string()))?;
    let public_key = base64::engine::general_purpose::STANDARD
        .decode(&public_key_text)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&public_key_text))
        .unwrap_or_default();
    let counter: i32 = row
        .try_get("counter")
        .map_err(|e| AuthError::internal(e.to_string()))?;
    Ok(CredentialRecord {
        id: row
            .try_get("id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        name: row
            .try_get("name")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        user_id: row
            .try_get("user_id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        credential_id: row
            .try_get("credential_id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        public_key,
        counter: counter.max(0) as u64,
        device_type: row
            .try_get("device_type")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        backed_up: row
            .try_get("backed_up")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        transports: row
            .try_get::<Option<String>, _>("transports")
            .map_err(|e| AuthError::internal(e.to_string()))?
            .unwrap_or_default(),
        aaguid: row
            .try_get("aaguid")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        created_at_unix: dt_to_unix(created),
        updated_at_unix: dt_to_unix(created),
        native: None,
    })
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
        // OTP/reset/challenge rows ride the verification table.
        assert!(
            VERIFICATION_BY_IDENTIFIER_SQL.contains("\"verification\""),
            "{VERIFICATION_BY_IDENTIFIER_SQL}"
        );
        assert!(
            INSERT_VERIFICATION_SQL.contains("\"identifier\""),
            "{INSERT_VERIFICATION_SQL}"
        );
        assert!(
            UPDATE_ACCOUNT_PASSWORD_SQL.contains("'credential'"),
            "{UPDATE_ACCOUNT_PASSWORD_SQL}"
        );
        // Passkey credentials ride the passkey table.
        assert!(
            INSERT_PASSKEY_SQL.contains("INSERT INTO \"passkey\""),
            "{INSERT_PASSKEY_SQL}"
        );
        assert!(
            list_passkeys_sql().contains("\"userId\" = $1"),
            "{}",
            list_passkeys_sql()
        );
        assert!(
            passkey_by_credential_id_sql().contains("\"credentialID\" = $1"),
            "{}",
            passkey_by_credential_id_sql()
        );
        assert_eq!(OTP_IDENTIFIER_PREFIX, "sign-in:");
        assert_eq!(RESET_IDENTIFIER_PREFIX, "reset-password:");
        assert_eq!(CHALLENGE_IDENTIFIER_PREFIX, "passkey-challenge:");
    }

    #[test]
    fn otp_value_roundtrips_attempts_and_hash() {
        let row = StoredOtp::new("sign-in:a@example.test", "123456", 1_700_000_000);
        let restored = otp_from_value(
            &row.identifier_hash,
            &otp_value_json(&row),
            row.expires_at_unix,
        )
        .expect("otp value decodes");
        assert_eq!(restored, row);
        assert!(restored.verifies("123456", 1_700_000_000));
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
