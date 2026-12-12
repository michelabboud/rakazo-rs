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
    Ceremony, CredentialRecord, DataKey, MAX_PASSWORD_LENGTH, MIN_PASSWORD_LENGTH, StoredChallenge,
    StoredOtp, generate_otp, generate_session_token, hash_password, hash_session_token,
    oauth_token_key_from_env, oauth_token_needs_sealing, otp_is_expired, seal_oauth_tokens,
    verify_password,
};
use sqlx::{PgPool, Row};
use std::sync::{Arc, Mutex};

use crate::auth_routes::{
    AuthError, OauthAccountRecord, RESET_TOKEN_EXPIRES_IN_SECONDS, SESSION_EXPIRES_IN_SECONDS,
    ScimUserRecord, SessionRecord, UserRecord, scim_external_key,
};
use rakazo_auth::DirectoryAccountChange;
use sha2::{Digest, Sha256};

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
  u."updatedAt" AS updated_at, u."image" AS image,
  u."deactivatedAt" AS deactivated_at
  FROM "user" u
  LEFT JOIN "account" a ON a."userId" = u."id" AND a."providerId" = 'credential'
  WHERE u."email" = $1"#;

/// Same projection by user id (session-join helper shape).
pub const USER_BY_ID_SQL: &str = r#"SELECT u."id" AS id, u."email" AS email,
  u."name" AS name, a."password" AS password_hash,
  u."emailVerified" AS email_verified, u."createdAt" AS created_at,
  u."updatedAt" AS updated_at, u."image" AS image,
  u."deactivatedAt" AS deactivated_at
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
  u."createdAt" AS created_at, u."updatedAt" AS updated_at,
  u."image" AS image, u."deactivatedAt" AS deactivated_at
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

/// Case-insensitive email matches (TS `resolveUser` fallback), cap 2.
pub const USERS_BY_EMAIL_INSENSITIVE_SQL: &str = r#"SELECT u."id" AS id, u."email" AS email,
  u."name" AS name, a."password" AS password_hash,
  u."emailVerified" AS email_verified, u."createdAt" AS created_at,
  u."updatedAt" AS updated_at, u."image" AS image,
  u."deactivatedAt" AS deactivated_at
  FROM "user" u
  LEFT JOIN "account" a ON a."userId" = u."id" AND a."providerId" = 'credential'
  WHERE lower(u."email") = $1 LIMIT 2"#;

/// Insert a user row with image (social/SCIM create).
pub const INSERT_USER_WITH_IMAGE_SQL: &str = r#"INSERT INTO "user"
  ("id", "name", "email", "emailVerified", "image", "createdAt", "updatedAt")
  VALUES ($1, $2, $3, $4, $5, $6, $7)"#;

/// OAuth account projection (social link rows on `account`).
pub const OAUTH_ACCOUNT_COLUMNS: &str = r#""accountId" AS account_id,
  "providerId" AS provider_id, "userId" AS user_id,
  "accessToken" AS access_token, "refreshToken" AS refresh_token,
  "idToken" AS id_token, "scope" AS scope,
  "createdAt" AS created_at, "updatedAt" AS updated_at"#;

pub const OAUTH_ACCOUNT_SQL: &str = r#"SELECT "accountId" AS account_id,
  "providerId" AS provider_id, "userId" AS user_id,
  "accessToken" AS access_token, "refreshToken" AS refresh_token,
  "idToken" AS id_token, "scope" AS scope,
  "createdAt" AS created_at, "updatedAt" AS updated_at
  FROM "account" WHERE "providerId" = $1 AND "accountId" = $2
  ORDER BY "createdAt" DESC LIMIT 1"#;

pub const OAUTH_ACCOUNTS_FOR_USER_SQL: &str = r#"SELECT "accountId" AS account_id,
  "providerId" AS provider_id, "userId" AS user_id,
  "accessToken" AS access_token, "refreshToken" AS refresh_token,
  "idToken" AS id_token, "scope" AS scope,
  "createdAt" AS created_at, "updatedAt" AS updated_at
  FROM "account" WHERE "userId" = $1 ORDER BY "createdAt" ASC"#;

pub const INSERT_OAUTH_ACCOUNT_SQL: &str = r#"INSERT INTO "account"
  ("id", "accountId", "providerId", "userId", "accessToken",
   "refreshToken", "idToken", "scope", "createdAt", "updatedAt")
  VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"#;

pub const UPDATE_OAUTH_ACCOUNT_SQL: &str = r#"UPDATE "account"
  SET "userId" = $1, "accessToken" = $2, "refreshToken" = $3,
  "idToken" = $4, "scope" = $5, "updatedAt" = $6
  WHERE "providerId" = $7 AND "accountId" = $8"#;

/// Legacy-token sweep batch (TS `encryptStoredOAuthTokens`, BATCH=100):
/// OAuth rows still holding any plaintext token, id-ordered for cursoring.
pub const OAUTH_TOKEN_SWEEP_SQL: &str = r#"SELECT "id" AS id, "userId" AS user_id,
  "providerId" AS provider_id, "accountId" AS account_id,
  "accessToken" AS access_token, "refreshToken" AS refresh_token,
  "idToken" AS id_token
  FROM "account"
  WHERE "providerId" <> 'credential'
  AND ("accessToken" IS NOT NULL OR "refreshToken" IS NOT NULL OR "idToken" IS NOT NULL)
  AND ($1::text IS NULL OR "id" > $1)
  ORDER BY "id" ASC LIMIT 100"#;

/// Conditional sweep update: applies only while the row still holds the
/// values that were read (TS `updateMany` where-shape).
pub const OAUTH_TOKEN_SWEEP_UPDATE_SQL: &str = r#"UPDATE "account"
  SET "accessToken" = $5, "refreshToken" = $6, "idToken" = $7, "updatedAt" = $8
  WHERE "id" = $1
  AND "accessToken" IS NOT DISTINCT FROM $2
  AND "refreshToken" IS NOT DISTINCT FROM $3
  AND "idToken" IS NOT DISTINCT FROM $4"#;

/// Atomic consume of every row for one identifier (proof/code rows are
/// singletons by construction; the latest-expiry row wins on read-back).
pub const CONSUME_VERIFICATION_SQL: &str =
    r#"DELETE FROM "verification" WHERE "identifier" = $1 RETURNING "value", "expiresAt""#;

pub const UPDATE_USER_FIELDS_SQL: &str = r#"UPDATE "user"
  SET "email" = $1, "emailVerified" = $2, "name" = $3, "image" = $4,
  "updatedAt" = $5 WHERE "id" = $6"#;

pub const UPDATE_USER_DEACTIVATED_SQL: &str = r#"UPDATE "user"
  SET "deactivatedAt" = $1, "updatedAt" = $2 WHERE "id" = $3"#;

/// SCIM user projection (`scim_users` snake-case aliases).
pub const SCIM_USER_COLUMNS: &str = r#""id" AS id, "userId" AS user_id,
  "externalId" AS external_id, "userName" AS user_name,
  "primaryEmail" AS primary_email, "displayName" AS display_name,
  "givenName" AS given_name, "familyName" AS family_name,
  "active" AS active, "createdAt" AS created_at, "updatedAt" AS updated_at"#;

pub const SCIM_USER_BY_ID_SQL: &str = r#"SELECT "id" AS id, "userId" AS user_id,
  "externalId" AS external_id, "userName" AS user_name,
  "primaryEmail" AS primary_email, "displayName" AS display_name,
  "givenName" AS given_name, "familyName" AS family_name,
  "active" AS active, "createdAt" AS created_at, "updatedAt" AS updated_at
  FROM "scim_users" WHERE "id" = $1"#;

pub const SCIM_USER_BY_EXTERNAL_SQL: &str = r#"SELECT "id" AS id, "userId" AS user_id,
  "externalId" AS external_id, "userName" AS user_name,
  "primaryEmail" AS primary_email, "displayName" AS display_name,
  "givenName" AS given_name, "familyName" AS family_name,
  "active" AS active, "createdAt" AS created_at, "updatedAt" AS updated_at
  FROM "scim_users" WHERE "externalId" = $1"#;

pub const SCIM_LIST_USERS_SQL: &str = r#"SELECT "id" AS id, "userId" AS user_id,
  "externalId" AS external_id, "userName" AS user_name,
  "primaryEmail" AS primary_email, "displayName" AS display_name,
  "givenName" AS given_name, "familyName" AS family_name,
  "active" AS active, "createdAt" AS created_at, "updatedAt" AS updated_at
  FROM "scim_users" ORDER BY "createdAt" ASC, "id" ASC"#;

pub const SCIM_INSERT_SQL: &str = r#"INSERT INTO "scim_users"
  ("id", "connectionId", "provisioningDomainId", "userId",
   "connectionUserKey", "userName", "userNameKey", "primaryEmail",
   "workEmailValueIndex", "emailValueIndex", "displayName",
   "formattedName", "givenName", "familyName", "serializedEmails",
   "externalId", "externalIdKey", "active", "orderKey", "createdAt",
   "updatedAt")
  VALUES ($1, 'directory', 'directory', $2, $3, $4, $5, $6, $7, $8,
  $9, $10, $11, $12, $13, $14, $15, $16, $1, $17, $18)"#;

pub const SCIM_REPLACE_SQL: &str = r#"UPDATE "scim_users"
  SET "userName" = $1, "userNameKey" = $2, "primaryEmail" = $3,
  "workEmailValueIndex" = $4, "emailValueIndex" = $5,
  "displayName" = $6, "formattedName" = $7, "givenName" = $8,
  "familyName" = $9, "serializedEmails" = $10, "externalId" = $11,
  "externalIdKey" = $12, "active" = $13, "updatedAt" = $14
  WHERE "id" = $15"#;

pub const SCIM_DELETE_SQL: &str = r#"DELETE FROM "scim_users" WHERE "id" = $1"#;

pub const SCIM_INSERT_TOMBSTONE_SQL: &str = r#"INSERT INTO "scim_identity_tombstones"
  ("id", "connectionId", "provisioningDomainId", "externalId",
   "externalIdKey", "userId", "profile", "deletedAt")
  VALUES ($1, 'directory', 'directory', $2, $3, $4, 'preserve', $5)
  ON CONFLICT ("externalIdKey") DO NOTHING"#;

pub const SCIM_TOMBSTONE_SQL: &str =
    r#"SELECT "userId" AS user_id FROM "scim_identity_tombstones" WHERE "externalId" = $1"#;

pub const SCIM_SUBJECT_SQL: &str =
    r#"SELECT "profileSourceId" AS profile_source_id FROM "scim_subjects" WHERE "userId" = $1"#;

pub const SCIM_UPSERT_SUBJECT_SQL: &str = r#"INSERT INTO "scim_subjects"
  ("id", "userId", "profileSourceId", "revision", "createdAt", "updatedAt")
  VALUES ($1, $2, $3, 1, $4, $4)
  ON CONFLICT ("userId") DO UPDATE SET
  "profileSourceId" = EXCLUDED."profileSourceId",
  "revision" = "scim_subjects"."revision" + 1, "updatedAt" = EXCLUDED."updatedAt""#;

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
        image: row.try_get::<Option<String>, _>("image").unwrap_or(None),
        deactivated_at_unix: row
            .try_get::<Option<DateTime<Utc>>, _>("deactivated_at")
            .unwrap_or(None)
            .map(dt_to_unix),
        created_at_unix: dt_to_unix(created),
        updated_at_unix: dt_to_unix(updated),
    })
}

fn unix_ms_to_dt(ms: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(ms).unwrap_or_default()
}

fn ms_to_dt(ms: i64) -> DateTime<Utc> {
    unix_ms_to_dt(ms)
}

fn oauth_row_to_record(row: &sqlx::postgres::PgRow) -> PgAuthResult<OauthAccountRecord> {
    let created: DateTime<Utc> = row
        .try_get("created_at")
        .map_err(|e| AuthError::internal(e.to_string()))?;
    let updated: DateTime<Utc> = row
        .try_get("updated_at")
        .map_err(|e| AuthError::internal(e.to_string()))?;
    Ok(OauthAccountRecord {
        provider_id: row
            .try_get("provider_id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        account_id: row
            .try_get("account_id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        user_id: row
            .try_get("user_id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        access_token: row
            .try_get("access_token")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        refresh_token: row
            .try_get("refresh_token")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        id_token: row
            .try_get("id_token")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        scope: row
            .try_get("scope")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        created_at_unix: dt_to_unix(created),
        updated_at_unix: dt_to_unix(updated),
    })
}

fn scim_row_to_record(row: &sqlx::postgres::PgRow) -> PgAuthResult<ScimUserRecord> {
    let created: DateTime<Utc> = row
        .try_get("created_at")
        .map_err(|e| AuthError::internal(e.to_string()))?;
    let updated: DateTime<Utc> = row
        .try_get("updated_at")
        .map_err(|e| AuthError::internal(e.to_string()))?;
    Ok(ScimUserRecord {
        id: row
            .try_get("id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        user_id: row
            .try_get("user_id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        external_id: row
            .try_get("external_id")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        user_name: row
            .try_get("user_name")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        primary_email: row
            .try_get("primary_email")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        display_name: row
            .try_get("display_name")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        given_name: row
            .try_get("given_name")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        family_name: row
            .try_get("family_name")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        active: row
            .try_get("active")
            .map_err(|e| AuthError::internal(e.to_string()))?,
        created_at_ms: created.timestamp_millis(),
        updated_at_ms: updated.timestamp_millis(),
    })
}

/// Derived SCIM uniqueness keys (plugin `resource-key.ts` shapes are
/// internal; these stay stable and unique per connection).
fn scim_key_hash(input: &str) -> String {
    Sha256::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn scim_user_name_key(user_name: &str) -> String {
    user_name.trim().to_lowercase()
}

fn scim_external_id_key(external_id: &str) -> String {
    scim_key_hash(&scim_external_key(external_id))
}

fn scim_serialized_emails(primary_email: &str) -> String {
    serde_json::json!([{ "value": primary_email, "type": "work", "primary": true }]).to_string()
}

fn bind_scim_insert<'a>(
    query: sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments>,
    record: &'a ScimUserRecord,
) -> sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments> {
    query
        .bind(&record.id)
        .bind(&record.user_id)
        .bind(scim_key_hash(&format!(
            "directory:{}",
            scim_user_name_key(&record.user_name)
        )))
        .bind(&record.user_name)
        .bind(scim_user_name_key(&record.user_name))
        .bind(&record.primary_email)
        .bind(scim_key_hash(&record.primary_email.to_lowercase()))
        .bind(scim_key_hash(&record.primary_email.to_lowercase()))
        .bind(&record.display_name)
        .bind(&record.display_name)
        .bind(&record.given_name)
        .bind(&record.family_name)
        .bind(scim_serialized_emails(&record.primary_email))
        .bind(&record.external_id)
        .bind(record.external_id.as_deref().map(scim_external_id_key))
        .bind(record.active)
        .bind(ms_to_dt(record.created_at_ms))
        .bind(ms_to_dt(record.updated_at_ms))
}

async fn upsert_scim_subject(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    record: &ScimUserRecord,
) -> PgAuthResult<()> {
    sqlx::query(SCIM_UPSERT_SUBJECT_SQL)
        .bind(new_id("scim_subject"))
        .bind(&record.user_id)
        .bind(&record.id)
        .bind(ms_to_dt(record.updated_at_ms))
        .execute(&mut **tx)
        .await
        .map_err(|e| AuthError::internal(e.to_string()))?;
    Ok(())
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
    /// OAuth-token sealing key (`rkz1`); env-derived like the
    /// `AuthStore` twin, and synced from it by `with_pg_backend`.
    /// `None` stores tokens plaintext (TS key-absent shape).
    token_key: Arc<Mutex<Option<DataKey>>>,
}

impl PgAuthStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            token_key: Arc::new(Mutex::new(oauth_token_key_from_env(|key| {
                std::env::var(key).ok()
            }))),
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Builder: install the OAuth-token sealing key explicitly.
    pub fn with_oauth_token_key(self, key: Option<DataKey>) -> Self {
        self.set_oauth_token_key(key);
        self
    }

    pub fn set_oauth_token_key(&self, key: Option<DataKey>) {
        *self.token_key.lock().expect("pg token key poisoned") = key;
    }

    pub fn oauth_token_key(&self) -> Option<DataKey> {
        self.token_key
            .lock()
            .expect("pg token key poisoned")
            .clone()
    }

    /// Seals one account record's token columns under the configured
    /// key (plaintext pass-through when none). Owner is the record's
    /// user (the real id once `create_user_with_oauth` mints it).
    fn sealed(&self, record: &OauthAccountRecord) -> OauthAccountRecord {
        let key = self.oauth_token_key();
        let (access, refresh, id) = seal_oauth_tokens(
            key.as_ref(),
            &record.user_id,
            &record.provider_id,
            &record.account_id,
            record.access_token.clone(),
            record.refresh_token.clone(),
            record.id_token.clone(),
        );
        OauthAccountRecord {
            access_token: access,
            refresh_token: refresh,
            id_token: id,
            ..record.clone()
        }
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
            image: None,
            deactivated_at_unix: None,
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
        if user.is_deactivated() {
            return Err(AuthError::account_deactivated());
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
        if let Some(user) = self.user_by_id(user_id).await?
            && user.is_deactivated()
        {
            return Err(AuthError::account_deactivated());
        }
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
        if found.0.is_deactivated() {
            return Ok(None);
        }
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

    // -- social / SCIM delegates -----------------------------------------

    /// Case-insensitive email matches, capped at 2 like TS
    /// `resolveUser` (exact-then-insensitive lookup).
    pub async fn users_by_email_insensitive(
        &self,
        email_lower: &str,
    ) -> PgAuthResult<Vec<UserRecord>> {
        let rows = sqlx::query(USERS_BY_EMAIL_INSENSITIVE_SQL)
            .bind(email_lower)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        rows.iter().map(row_to_user).collect()
    }

    pub async fn oauth_account(
        &self,
        provider_id: &str,
        account_id: &str,
    ) -> PgAuthResult<Option<OauthAccountRecord>> {
        let row = sqlx::query(OAUTH_ACCOUNT_SQL)
            .bind(provider_id)
            .bind(account_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(oauth_row_to_record(&r)?)),
            None => Ok(None),
        }
    }

    pub async fn oauth_accounts_for_user(
        &self,
        user_id: &str,
    ) -> PgAuthResult<Vec<OauthAccountRecord>> {
        let rows = sqlx::query(OAUTH_ACCOUNTS_FOR_USER_SQL)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        rows.iter().map(oauth_row_to_record).collect()
    }

    pub async fn upsert_oauth_account(&self, record: &OauthAccountRecord) -> PgAuthResult<()> {
        // Tokens seal at rest here (idempotent when the caller sealed).
        let record = &self.sealed(record);
        let now = unix_to_dt(record.updated_at_unix);
        let updated = sqlx::query(UPDATE_OAUTH_ACCOUNT_SQL)
            .bind(&record.user_id)
            .bind(&record.access_token)
            .bind(&record.refresh_token)
            .bind(&record.id_token)
            .bind(&record.scope)
            .bind(now)
            .bind(&record.provider_id)
            .bind(&record.account_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        if updated.rows_affected() == 0 {
            self.insert_oauth_account_on_pool(record).await?;
        }
        Ok(())
    }

    async fn insert_oauth_account_on_pool(&self, record: &OauthAccountRecord) -> PgAuthResult<()> {
        sqlx::query(INSERT_OAUTH_ACCOUNT_SQL)
            .bind(new_id("account"))
            .bind(&record.account_id)
            .bind(&record.provider_id)
            .bind(&record.user_id)
            .bind(&record.access_token)
            .bind(&record.refresh_token)
            .bind(&record.id_token)
            .bind(&record.scope)
            .bind(unix_to_dt(record.created_at_unix))
            .bind(unix_to_dt(record.updated_at_unix))
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(())
    }

    /// Insert a user (image included) plus optional OAuth account in
    /// one transaction; mirrors memory `create_oauth_user`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_user_with_oauth(
        &self,
        email: String,
        name: &str,
        image: Option<&str>,
        email_verified: bool,
        oauth: Option<&OauthAccountRecord>,
        now_unix: i64,
    ) -> PgAuthResult<UserRecord> {
        if self.user_by_email(&email).await?.is_some() {
            return Err(AuthError::user_already_exists());
        }
        let user = UserRecord {
            id: new_id("user"),
            email: email.clone(),
            name: name.to_owned(),
            password_hash: None,
            email_verified,
            image: image.map(str::to_owned),
            deactivated_at_unix: None,
            created_at_unix: now_unix,
            updated_at_unix: now_unix,
        };
        let now = unix_to_dt(now_unix);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        sqlx::query(INSERT_USER_WITH_IMAGE_SQL)
            .bind(&user.id)
            .bind(name)
            .bind(&email)
            .bind(email_verified)
            .bind(image)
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
        if let Some(oauth) = oauth {
            // Seal under the minted user id (the caller's placeholder
            // user_id never reaches the AAD owner).
            let mut owned = oauth.clone();
            owned.user_id.clone_from(&user.id);
            let oauth = self.sealed(&owned);
            sqlx::query(INSERT_OAUTH_ACCOUNT_SQL)
                .bind(new_id("account"))
                .bind(&oauth.account_id)
                .bind(&oauth.provider_id)
                .bind(&user.id)
                .bind(&oauth.access_token)
                .bind(&oauth.refresh_token)
                .bind(&oauth.id_token)
                .bind(&oauth.scope)
                .bind(now)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| AuthError::internal(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(user)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_user_fields(
        &self,
        user_id: &str,
        email: Option<&str>,
        email_verified: Option<bool>,
        name: Option<&str>,
        image: Option<Option<String>>,
        now_unix: i64,
    ) -> PgAuthResult<Option<UserRecord>> {
        let Some(current) = self.user_by_id(user_id).await? else {
            return Ok(None);
        };
        let new_email = match email {
            Some(candidate) => normalize_email(candidate)?,
            None => current.email.clone(),
        };
        sqlx::query(UPDATE_USER_FIELDS_SQL)
            .bind(&new_email)
            .bind(email_verified.unwrap_or(current.email_verified))
            .bind(name.unwrap_or(&current.name))
            .bind(image.clone().unwrap_or_else(|| current.image.clone()))
            .bind(unix_to_dt(now_unix))
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(|e| {
                if is_unique_violation(&e) {
                    AuthError::user_already_exists()
                } else {
                    AuthError::internal(e.to_string())
                }
            })?;
        self.user_by_id(user_id).await
    }

    /// Directory reconcile on `"user"."deactivatedAt"`; turning off
    /// deletes every session (adapter-layer settle; run/workspace
    /// settlement lives with the account-status slice).
    pub async fn set_user_active(
        &self,
        user_id: &str,
        active: bool,
        now_unix: i64,
    ) -> PgAuthResult<Option<DirectoryAccountChange>> {
        let Some(current) = self.user_by_id(user_id).await? else {
            return Ok(None);
        };
        let Some(plan) = rakazo_auth::reconcile_plan(
            user_id,
            active,
            true,
            current.deactivated_at_unix.map(|unix| unix * 1000),
            now_unix * 1000,
        ) else {
            return Ok(None);
        };
        sqlx::query(UPDATE_USER_DEACTIVATED_SQL)
            .bind(plan.new_deactivated_at_ms.map(unix_ms_to_dt))
            .bind(unix_to_dt(now_unix))
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        if !active {
            self.delete_user_sessions(user_id).await?;
        }
        Ok(Some(plan.change))
    }

    pub async fn scim_user_by_id(&self, id: &str) -> PgAuthResult<Option<ScimUserRecord>> {
        let row = sqlx::query(SCIM_USER_BY_ID_SQL)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(scim_row_to_record(&r)?)),
            None => Ok(None),
        }
    }

    pub async fn scim_user_by_external(
        &self,
        external_id: &str,
    ) -> PgAuthResult<Option<ScimUserRecord>> {
        let row = sqlx::query(SCIM_USER_BY_EXTERNAL_SQL)
            .bind(external_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(scim_row_to_record(&r)?)),
            None => Ok(None),
        }
    }

    pub async fn scim_tombstone_user(&self, external_id: &str) -> PgAuthResult<Option<String>> {
        let row = sqlx::query(SCIM_TOMBSTONE_SQL)
            .bind(external_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(
                r.try_get("user_id")
                    .map_err(|e| AuthError::internal(e.to_string()))?,
            )),
            None => Ok(None),
        }
    }

    pub async fn scim_list_users(&self) -> PgAuthResult<Vec<ScimUserRecord>> {
        let rows = sqlx::query(SCIM_LIST_USERS_SQL)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        rows.iter().map(scim_row_to_record).collect()
    }

    pub async fn scim_profile_source(&self, user_id: &str) -> PgAuthResult<Option<String>> {
        let row = sqlx::query(SCIM_SUBJECT_SQL)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => Ok(r
                .try_get::<Option<String>, _>("profile_source_id")
                .map_err(|e| AuthError::internal(e.to_string()))?),
            None => Ok(None),
        }
    }

    pub async fn scim_insert_user(&self, record: &ScimUserRecord) -> PgAuthResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        bind_scim_insert(sqlx::query(SCIM_INSERT_SQL), record)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        upsert_scim_subject(&mut tx, record).await?;
        tx.commit()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(())
    }

    pub async fn scim_replace_user(&self, record: &ScimUserRecord) -> PgAuthResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        sqlx::query(SCIM_REPLACE_SQL)
            .bind(&record.user_name)
            .bind(scim_user_name_key(&record.user_name))
            .bind(&record.primary_email)
            .bind(scim_key_hash(&record.primary_email.to_lowercase()))
            .bind(scim_key_hash(&record.primary_email.to_lowercase()))
            .bind(&record.display_name)
            .bind(&record.display_name)
            .bind(&record.given_name)
            .bind(&record.family_name)
            .bind(scim_serialized_emails(&record.primary_email))
            .bind(&record.external_id)
            .bind(record.external_id.as_deref().map(scim_external_id_key))
            .bind(record.active)
            .bind(ms_to_dt(record.updated_at_ms))
            .bind(&record.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        upsert_scim_subject(&mut tx, record).await?;
        tx.commit()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(())
    }

    pub async fn scim_delete_user(
        &self,
        id: &str,
        now_ms: i64,
    ) -> PgAuthResult<Option<ScimUserRecord>> {
        let Some(record) = self.scim_user_by_id(id).await? else {
            return Ok(None);
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        sqlx::query(SCIM_DELETE_SQL)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        if let Some(external_id) = &record.external_id {
            sqlx::query(SCIM_INSERT_TOMBSTONE_SQL)
                .bind(new_id("scim_tombstone"))
                .bind(external_id)
                .bind(scim_external_id_key(external_id))
                .bind(&record.user_id)
                .bind(ms_to_dt(now_ms))
                .execute(&mut *tx)
                .await
                .map_err(|e| AuthError::internal(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(Some(record))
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

    // -- generic verification rows (identity proofs, TS internalAdapter) --
    // Millisecond expiries: identity-confirmation windows are sub-second
    // precise in TS (`expiresAt.getTime()`), unlike the second-based
    // OTP/reset rows above.

    async fn insert_verification_ms(
        &self,
        identifier: &str,
        value: &str,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> PgAuthResult<()> {
        let expires = DateTime::<Utc>::from_timestamp_millis(expires_at_ms).unwrap_or_default();
        let now = DateTime::<Utc>::from_timestamp_millis(now_ms).unwrap_or_default();
        sqlx::query(INSERT_VERIFICATION_SQL)
            .bind(new_id("verification"))
            .bind(identifier)
            .bind(value)
            .bind(expires)
            .bind(now)
            .bind(now)
            .execute(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(())
    }

    /// Latest row for an identifier as `(value, expires_at_ms)`; expired
    /// rows still read (callers compare expiry, TS `findVerificationValue`).
    pub async fn find_verification(&self, identifier: &str) -> PgAuthResult<Option<(String, i64)>> {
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
                    r.try_get("value")
                        .map_err(|e| AuthError::internal(e.to_string()))?,
                    expires.timestamp_millis(),
                )))
            }
            None => Ok(None),
        }
    }

    /// Replace-point create (delete + insert in one transaction), the
    /// singleton shape every proof/code identifier keeps.
    pub async fn put_verification(
        &self,
        identifier: &str,
        value: &str,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> PgAuthResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        sqlx::query(DELETE_VERIFICATION_BY_IDENTIFIER_SQL)
            .bind(identifier)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        let expires = DateTime::<Utc>::from_timestamp_millis(expires_at_ms).unwrap_or_default();
        let now = DateTime::<Utc>::from_timestamp_millis(now_ms).unwrap_or_default();
        sqlx::query(INSERT_VERIFICATION_SQL)
            .bind(new_id("verification"))
            .bind(identifier)
            .bind(value)
            .bind(expires)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        Ok(())
    }

    pub async fn delete_verification(&self, identifier: &str) -> PgAuthResult<()> {
        self.delete_verification_by_identifier(identifier).await
    }

    /// Atomic consume (TS `consumeVerificationValue`): rows are deleted
    /// before the caller judges expiry or value.
    pub async fn consume_verification(
        &self,
        identifier: &str,
    ) -> PgAuthResult<Option<(String, i64)>> {
        let row = sqlx::query(CONSUME_VERIFICATION_SQL)
            .bind(identifier)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AuthError::internal(e.to_string()))?;
        match row {
            Some(r) => {
                let expires: DateTime<Utc> = r
                    .try_get("expiresAt")
                    .map_err(|e| AuthError::internal(e.to_string()))?;
                Ok(Some((
                    r.try_get("value")
                        .map_err(|e| AuthError::internal(e.to_string()))?,
                    expires.timestamp_millis(),
                )))
            }
            None => Ok(None),
        }
    }

    /// First-writer-wins reserve (TS `reserveVerificationValue`): an
    /// unexpired holder refuses; an expired holder frees its slot.
    pub async fn reserve_verification(
        &self,
        identifier: &str,
        value: &str,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> PgAuthResult<bool> {
        if let Some((_, expires_at)) = self.find_verification(identifier).await? {
            if expires_at > now_ms {
                return Ok(false);
            }
            self.delete_verification_by_identifier(identifier).await?;
        }
        self.insert_verification_ms(identifier, value, expires_at_ms, now_ms)
            .await?;
        Ok(true)
    }

    /// Encrypts OAuth tokens written before sealing was enabled
    /// (TS `encryptStoredOAuthTokens`): idempotent batches of 100,
    /// each update conditional on the values read. Returns rows changed.
    pub async fn encrypt_stored_oauth_tokens(
        &self,
        key: &DataKey,
        now_unix: i64,
    ) -> PgAuthResult<u64> {
        let mut changed = 0u64;
        let mut cursor: Option<String> = None;
        loop {
            let rows = sqlx::query(OAUTH_TOKEN_SWEEP_SQL)
                .bind(cursor.as_deref())
                .fetch_all(&self.pool)
                .await
                .map_err(|e| AuthError::internal(e.to_string()))?;
            if rows.is_empty() {
                return Ok(changed);
            }
            let exhausted = rows.len() < 100;
            for row in &rows {
                let row_id: String = row
                    .try_get("id")
                    .map_err(|e| AuthError::internal(e.to_string()))?;
                let user_id: String = row
                    .try_get("user_id")
                    .map_err(|e| AuthError::internal(e.to_string()))?;
                let provider_id: String = row
                    .try_get("provider_id")
                    .map_err(|e| AuthError::internal(e.to_string()))?;
                let account_id: String = row
                    .try_get("account_id")
                    .map_err(|e| AuthError::internal(e.to_string()))?;
                let access: Option<String> = row.try_get("access_token").unwrap_or(None);
                let refresh: Option<String> = row.try_get("refresh_token").unwrap_or(None);
                let id_token: Option<String> = row.try_get("id_token").unwrap_or(None);
                if !oauth_token_needs_sealing(access.as_deref())
                    && !oauth_token_needs_sealing(refresh.as_deref())
                    && !oauth_token_needs_sealing(id_token.as_deref())
                {
                    continue;
                }
                let (sealed_access, sealed_refresh, sealed_id) = seal_oauth_tokens(
                    Some(key),
                    &user_id,
                    &provider_id,
                    &account_id,
                    access.clone(),
                    refresh.clone(),
                    id_token.clone(),
                );
                if sealed_access == access && sealed_refresh == refresh && sealed_id == id_token {
                    continue;
                }
                let done = sqlx::query(OAUTH_TOKEN_SWEEP_UPDATE_SQL)
                    .bind(&row_id)
                    .bind(&access)
                    .bind(&refresh)
                    .bind(&id_token)
                    .bind(&sealed_access)
                    .bind(&sealed_refresh)
                    .bind(&sealed_id)
                    .bind(unix_to_dt(now_unix))
                    .execute(&self.pool)
                    .await
                    .map_err(|e| AuthError::internal(e.to_string()))?;
                changed += done.rows_affected();
            }
            if exhausted {
                return Ok(changed);
            }
            cursor = rows
                .last()
                .and_then(|row| row.try_get::<String, _>("id").ok());
            if cursor.is_none() {
                return Ok(changed);
            }
        }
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
                        image: None,
                        deactivated_at_unix: None,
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
    use crate::auth_routes::AuthStore;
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

    /// Gated: OAuth tokens are `rkz1` ciphertext in the raw PG columns,
    /// round-trip through `AuthStore` reads, the legacy sweep seals a
    /// plaintext row, and identity-proof verification rows round-trip.
    #[tokio::test]
    async fn pg_oauth_tokens_seal_at_rest_and_proofs_roundtrip() {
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
        for ddl in [
            r#"ALTER TABLE "user" ADD COLUMN IF NOT EXISTS "image" TEXT"#,
            r#"ALTER TABLE "user" ADD COLUMN IF NOT EXISTS "deactivatedAt" TIMESTAMPTZ"#,
            r#"ALTER TABLE "account" ADD COLUMN IF NOT EXISTS "accessToken" TEXT"#,
            r#"ALTER TABLE "account" ADD COLUMN IF NOT EXISTS "refreshToken" TEXT"#,
            r#"ALTER TABLE "account" ADD COLUMN IF NOT EXISTS "idToken" TEXT"#,
            r#"ALTER TABLE "account" ADD COLUMN IF NOT EXISTS "scope" TEXT"#,
            r#"CREATE TABLE IF NOT EXISTS "verification" (
              "id" TEXT PRIMARY KEY, "identifier" TEXT NOT NULL,
              "value" TEXT NOT NULL, "expiresAt" TIMESTAMPTZ NOT NULL,
              "createdAt" TIMESTAMPTZ DEFAULT now(), "updatedAt" TIMESTAMPTZ)"#,
        ] {
            sqlx::query(ddl).execute(&pool).await.expect("token DDL");
        }
        let key =
            rakazo_auth::oauth_token_key_from_material(b"pg-test-secret").expect("key derives");
        let pg = Arc::new(PgAuthStore::new(pool.clone()));
        let store = AuthStore::new_in_memory()
            .with_oauth_token_key(Some(key))
            .with_pg_backend(pg);
        let nonce = new_id("pgtest");
        let email = format!("{nonce}@example.com");
        let now = chrono::Utc::now().timestamp();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let cleanup = |pool: PgPool, email: String| async move {
            let _ = sqlx::query(
                "DELETE FROM \"verification\" WHERE \"identifier\" = 'oidc-reauth-test-session'",
            )
            .execute(&pool)
            .await;
            // Sweep-count hygiene across reruns on a shared test DB.
            let _ = sqlx::query(
                "DELETE FROM \"account\" WHERE \"accountId\" IN ('acct-pg-1', 'legacy-1')",
            )
            .execute(&pool)
            .await;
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

        let (user, _, _) = store
            .sign_up(&email, "correct horse battery", Some("Pg User"), now)
            .await
            .expect("sign_up");
        store
            .link_oauth_account(OauthAccountRecord {
                provider_id: "oidc".into(),
                account_id: "acct-pg-1".into(),
                user_id: user.id.clone(),
                access_token: Some("pg-access-plain".into()),
                refresh_token: Some("pg-refresh-plain".into()),
                id_token: Some("pg.id.token".into()),
                scope: Some("openid".into()),
                created_at_unix: now,
                updated_at_unix: now,
            })
            .await
            .expect("link oauth account");

        // Raw columns hold rkz1 ciphertext only.
        let raw = sqlx::query(
            r#"SELECT "accessToken" AS access_token, "refreshToken" AS refresh_token,
               "idToken" AS id_token FROM "account"
               WHERE "providerId" = 'oidc' AND "accountId" = 'acct-pg-1'"#,
        )
        .fetch_one(&pool)
        .await
        .expect("raw account row");
        for (column, plain) in [
            ("access_token", "pg-access-plain"),
            ("refresh_token", "pg-refresh-plain"),
            ("id_token", "pg.id.token"),
        ] {
            let stored: Option<String> = raw.try_get(column).expect("token column");
            let stored = stored.expect("token present");
            assert!(stored.starts_with("rkz1:oauth-v1:"), "{column}: {stored}");
            assert!(!stored.contains(plain), "{column} leaks plaintext");
        }
        // AuthStore reads open the sealed values back.
        let opened = store
            .oauth_account("oidc", "acct-pg-1")
            .await
            .expect("oauth_account")
            .expect("account row");
        assert_eq!(opened.access_token.as_deref(), Some("pg-access-plain"));
        assert_eq!(opened.refresh_token.as_deref(), Some("pg-refresh-plain"));
        assert_eq!(opened.id_token.as_deref(), Some("pg.id.token"));
        let for_user = store
            .oauth_accounts_for_user(&user.id)
            .await
            .expect("oauth_accounts_for_user");
        // The PG twin also returns the credential row (TS findAccounts
        // parity); pick the OIDC row out of the list.
        let oidc_row = for_user
            .iter()
            .find(|account| account.provider_id == "oidc")
            .expect("oidc row listed");
        assert_eq!(oidc_row.access_token.as_deref(), Some("pg-access-plain"));

        // Legacy plaintext row inserted behind the store's back: the
        // sweep seals it (TS encryptStoredOAuthTokens), idempotently.
        sqlx::query(
            r#"INSERT INTO "account"
               ("id", "accountId", "providerId", "userId", "accessToken", "createdAt", "updatedAt")
               VALUES ($1, 'legacy-1', 'google', $2, 'legacy-plain', $3, $3)"#,
        )
        .bind(new_id("account"))
        .bind(&user.id)
        .bind(unix_to_dt(now))
        .execute(&pool)
        .await
        .expect("insert legacy row");
        assert_eq!(
            store
                .encrypt_stored_oauth_tokens(now + 60)
                .await
                .expect("sweep"),
            1
        );
        let raw = sqlx::query(
            r#"SELECT "accessToken" AS access_token FROM "account"
               WHERE "providerId" = 'google' AND "accountId" = 'legacy-1'"#,
        )
        .fetch_one(&pool)
        .await
        .expect("raw legacy row");
        let stored: Option<String> = raw.try_get("access_token").expect("access_token");
        assert!(stored.expect("present").starts_with("rkz1:"));
        assert_eq!(
            store
                .oauth_account("google", "legacy-1")
                .await
                .expect("legacy read")
                .expect("legacy row")
                .access_token
                .as_deref(),
            Some("legacy-plain")
        );
        assert_eq!(
            store
                .encrypt_stored_oauth_tokens(now + 120)
                .await
                .expect("sweep again"),
            0
        );

        // Identity-proof verification rows: create/find/consume/reserve.
        let identifier = "oidc-reauth-test-session";
        store
            .create_verification(identifier, &user.id, now_ms + 300_000, now_ms)
            .await
            .expect("create proof");
        let found = store
            .find_verification(identifier)
            .await
            .expect("find proof")
            .expect("proof row");
        assert_eq!(found.value, user.id);
        assert_eq!(found.expires_at_ms, now_ms + 300_000);
        assert!(
            store
                .has_recent_identity_confirmation("test-session", &user.id, now_ms)
                .await
                .expect("has_recent")
        );
        assert!(
            !store
                .has_recent_identity_confirmation("test-session", "user_other", now_ms)
                .await
                .expect("has_recent foreign")
        );
        let consumed = store
            .consume_verification(identifier)
            .await
            .expect("consume proof")
            .expect("proof row");
        assert_eq!(consumed.value, user.id);
        assert!(
            store
                .consume_verification(identifier)
                .await
                .expect("consume again")
                .is_none(),
            "consume is single-use"
        );
        assert!(
            store
                .reserve_verification(identifier, &user.id, now_ms + 60_000, now_ms)
                .await
                .expect("reserve first")
        );
        assert!(
            !store
                .reserve_verification(identifier, &user.id, now_ms + 60_000, now_ms)
                .await
                .expect("reserve second"),
            "unexpired holder refuses a second reserve"
        );
        store
            .delete_verification(identifier)
            .await
            .expect("delete proof");

        cleanup(pool.clone(), email.clone()).await;
        pool.close().await;
    }
}
