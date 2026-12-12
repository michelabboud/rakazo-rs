//! TS sources: ~/projects/rakazo/packages/auth/src/index.ts (`createAuth`:
//! `emailAndPassword` with `revokeSessionsOnPasswordReset: true`,
//! `resetPasswordTokenExpiresIn: 60 * 60`, `emailOTP` plugin with
//! `otpLength: 6, expiresIn: 600, allowedAttempts: 3, storeOTP: "hashed"`)
//! and ~/projects/rakazo/apps/api/src/app.ts:834-845 (the `/api/auth/*`
//! mount: GET|POST, path stripped of the `/api/auth` prefix, blocked paths
//! answered `{error: "Not available in version 1"}` 404 before the handler).
//! Client shapes: ~/projects/rakazo/apps/web/src/lib/auth/auth.ts
//! (`authClient.signUp.email`, `signIn.email`, `signIn.emailOtp`,
//! `emailOtp.sendVerificationOtp`, `requestPasswordReset`, `resetPassword`,
//! `signOut`, `useSession`).
//!
//! Ported subset (Wave 7): sign-up/sign-in by email+password (Argon2id via
//! `rakazo-auth` `password`), sign-out, get-session, email-OTP
//! request+verify, request/reset password (reset revokes every session,
//! the TS `revokeSessionsOnPasswordReset` semantics). Session tokens ride
//! the `better-auth.session_token` cookie; only their SHA-256 hash is
//! stored (`rakazo-auth` `sessions`). get-session omits the session token
//! (TS `withoutSessionTokens`, index.ts:1146-1158).
//!
//! Passkey (Wave 8): registration/authentication options + verify,
//! list/delete/update, and the mobile-passkey browser exchange
//! (`mobile-passkey.ts` start/page/exchange) over the in-memory store in
//! `rakazo-auth::passkey`. Ceremony finish sits behind `PasskeyVerifier`:
//! the real webauthn-rs verifier compiles under rakazo-auth's
//! `passkey-real` feature; until the binary enables it, finish answers
//! typed 501 and tests inject `FakePasskeyVerifier`.
//! Deferred, typed 501: social sign-in (`socialProviders` google/apple in
//! index.ts), SCIM directory (`apps/api/src/auth/directory-route.ts`).
//! Blocked organization/api-key paths keep the mount's 404 shape.
//!
//! Signed session cookies (Wave 8): with `BETTER_AUTH_SECRET` set, the
//! session cookie and the sign-in body token carry
//! `<token>.<base64urlnopad HMAC-SHA256>` (TS `withSignedSessionToken`),
//! and responses also set `set-auth-token` (TS bearer after-hook). The
//! guard and this store accept both signed-new and raw-legacy cookie
//! presentations; bearers require the signature when a secret is set.
//!
//! Email delivery (Wave 8): OTP and password-reset sends go through the
//! `rakazo-adapters` `EmailProvider` mailer (TS `env.email`): the
//! env-configured provider (`EMAIL_PROVIDER`) when set, else the local
//! `EmulatorEmail` twin under the TS loopback/production guards, else a
//! dev console sink. Failures are logged and never change the generic
//! HTTP answers, mirroring the TS fire-and-forget catch.
//!
//! Postgres backend (wave-8+): with `auth_store_pg::PgAuthStore`
//! installed via [`AuthStore::with_pg_backend`] (`RAKAZO_STORE=postgres`
//! in `app.rs`), the email/password + session hot paths above delegate
//! to the Better Auth user/session/account tables, OTP codes and
//! password-reset tokens persist on the `verification` table, and
//! passkey credentials + ceremony challenges persist on the
//! `passkey`/`verification` tables. Passkey mobile codes stay
//! in-memory (TS `symmetricEncrypt` at rest, mobile-passkey.ts; no
//! sealing key is wired here). Memory mode is unchanged when no PG
//! backend is installed.
//! TODO(wave-8+): signup allowlist/policy hook (`admission` in
//! index.ts); session-create bootstrap hook (first space auto-create,
//! `apps/api/src/auth/session-hooks.ts`); rate limits
//! (`authRateLimitOptions`); encrypted-at-rest mobile codes.
//!
//! Wire shapes are serde structs (Better Auth field names); `rakazo-*`
//! contracts carry no auth DTOs, so the camelCase names below are the
//! contract. Errors answer `{code, message, status}` like Better Auth's
//! `APIError` and the RPC envelope in `rpc.rs`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use rakazo_adapters::{
    ConsoleEmailProvider, EmailProviderConfig, SharedMailer, TransactionalEmail,
    configured_email_provider, email_emulator_from_env,
};
use rakazo_auth::{
    CHALLENGE_EXPIRES_IN_SECONDS, Ceremony, CredentialRecord, MAX_PASSWORD_LENGTH,
    MIN_PASSWORD_LENGTH, MOBILE_CHALLENGE_HEADER, MOBILE_CODE_EXPIRES_IN_SECONDS,
    MOBILE_CODE_HEADER, PASSKEY_CHALLENGE_COOKIE, PASSKEY_CHALLENGE_COOKIE_NAMES, PasskeyError,
    PasskeyService, StoredChallenge, StoredMobileCode, StoredOtp, generate_otp,
    generate_session_token, hash_password, hash_session_token, is_mobile_challenge,
    mobile_challenge_matches, mobile_challenge_of, otp_is_expired, random_b64url_token,
    raw_token_from_cookie, sign_or_raw, verify_password, verify_signed_value,
};
use serde::{Deserialize, Serialize};

use crate::auth_guard::{RequestAuthShape, SESSION_COOKIE_NAMES};

/// Session cookie name (Better Auth default; TS accepts the `__Secure-`
/// prefixed twin too — see `auth_guard::SESSION_COOKIE_NAMES`).
pub const SESSION_COOKIE: &str = SESSION_COOKIE_NAMES[0];

/// Session lifetime: Better Auth's default 7 days, in seconds.
pub const SESSION_EXPIRES_IN_SECONDS: i64 = 7 * 24 * 60 * 60;

/// Password-reset token lifetime (TS `resetPasswordTokenExpiresIn: 60*60`).
pub const RESET_TOKEN_EXPIRES_IN_SECONDS: i64 = 60 * 60;

/// Lookup identifier prefix for sign-in codes inside the store.
const OTP_IDENTIFIER_PREFIX: &str = "sign-in:";

// ---------------------------------------------------------------------------
// Wire DTOs (Better Auth request/response field names)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SignUpEmailRequest {
    pub email: String,
    pub password: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SignInEmailRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Deserialize)]
pub struct SendVerificationOtpRequest {
    pub email: String,
    #[serde(rename = "type")]
    pub otp_type: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SignInEmailOtpRequest {
    pub email: String,
    pub otp: String,
    /// Only used when the verify creates the account (web client comment).
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RequestPasswordResetRequest {
    pub email: String,
    #[serde(default, rename = "redirectTo")]
    pub redirect_to: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ResetPasswordRequest {
    #[serde(rename = "newPassword")]
    pub new_password: String,
    pub token: String,
}

/// Better Auth `user` object as returned by sign-up/sign-in/get-session.
#[derive(Debug, Clone, Serialize)]
pub struct AuthUser {
    pub id: String,
    pub email: String,
    pub name: String,
    #[serde(rename = "emailVerified")]
    pub email_verified: bool,
    pub image: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
}

/// Better Auth `session` object on get-session, token redacted (TS
/// `withoutSessionTokens`).
#[derive(Debug, Clone, Serialize)]
pub struct AuthSessionInfo {
    pub id: String,
    #[serde(rename = "token", skip_serializing_if = "Option::is_none")]
    pub token_redacted: Option<String>,
    #[serde(rename = "userId")]
    pub user_id: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    #[serde(rename = "ipAddress")]
    pub ip_address: Option<String>,
    #[serde(rename = "userAgent")]
    pub user_agent: Option<String>,
}

/// Sign-up / sign-in success body: `{token, user}` (Better Auth).
#[derive(Debug, Serialize)]
pub struct SignInResponse {
    pub token: String,
    pub user: AuthUser,
}

/// get-session success body: `{session, user}`.
#[derive(Debug, Serialize)]
pub struct GetSessionResponse {
    pub session: AuthSessionInfo,
    pub user: AuthUser,
}

#[derive(Debug, Serialize)]
pub struct SuccessResponse {
    pub success: bool,
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub status: bool,
    pub message: String,
}

#[derive(Debug, Serialize)]
struct AuthErrorBody<'a> {
    code: &'a str,
    message: &'a str,
    status: u16,
}

// ---------------------------------------------------------------------------
// Errors (Better Auth APIError codes)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthError {
    pub code: &'static str,
    pub message: String,
    pub status: u16,
}

impl AuthError {
    fn new(code: &'static str, message: impl Into<String>, status: u16) -> Self {
        Self {
            code,
            message: message.into(),
            status,
        }
    }

    /// Generic credential failure: unknown email and wrong password answer
    /// identically so the route does not enumerate accounts.
    pub fn invalid_email_or_password() -> Self {
        Self::new(
            "INVALID_EMAIL_OR_PASSWORD",
            "Invalid email or password",
            401,
        )
    }

    pub fn user_already_exists() -> Self {
        Self::new(
            "USER_ALREADY_EXISTS_USE",
            "An account with this email already exists. Use a different email.",
            422,
        )
    }

    pub fn invalid_email() -> Self {
        Self::new("INVALID_EMAIL", "Invalid email address", 400)
    }

    pub fn password_too_short() -> Self {
        Self::new("PASSWORD_TOO_SHORT", "Password is too short", 400)
    }

    pub fn password_too_long() -> Self {
        Self::new("PASSWORD_TOO_LONG", "Password is too long", 400)
    }

    pub fn otp_invalid() -> Self {
        Self::new("OTP_INVALID", "Invalid OTP", 401)
    }

    pub fn otp_expired() -> Self {
        Self::new("OTP_EXPIRED", "OTP has expired", 401)
    }

    pub fn otp_too_many_attempts() -> Self {
        Self::new(
            "OTP_TOO_MANY_ATTEMPTS",
            "Too many attempts. Request a new OTP.",
            429,
        )
    }

    pub fn unauthorized() -> Self {
        Self::new("UNAUTHORIZED", "Unauthorized", 401)
    }

    pub fn invalid_token() -> Self {
        Self::new("INVALID_TOKEN", "Invalid or expired token", 400)
    }

    /// Better Auth passkey error codes (`@better-auth/passkey` error-codes).
    pub fn challenge_not_found() -> Self {
        Self::new("CHALLENGE_NOT_FOUND", "Challenge not found", 400)
    }

    pub fn failed_to_verify_registration() -> Self {
        Self::new(
            "FAILED_TO_VERIFY_REGISTRATION",
            "Failed to verify registration",
            400,
        )
    }

    pub fn passkey_not_found() -> Self {
        Self::new("PASSKEY_NOT_FOUND", "Passkey not found", 401)
    }

    pub fn authentication_failed() -> Self {
        Self::new("AUTHENTICATION_FAILED", "Authentication failed", 401)
    }

    pub fn not_allowed_to_register_passkey() -> Self {
        Self::new(
            "YOU_ARE_NOT_ALLOWED_TO_REGISTER_THIS_PASSKEY",
            "You are not allowed to register this passkey",
            401,
        )
    }

    pub fn previously_registered() -> Self {
        Self::new("PREVIOUSLY_REGISTERED", "Previously registered", 400)
    }

    pub fn failed_to_update_passkey() -> Self {
        Self::new("FAILED_TO_UPDATE_PASSKEY", "Failed to update passkey", 500)
    }

    /// TS mobile-passkey `invalidCode()` (mobile-passkey.ts).
    pub fn invalid_sign_in_code() -> Self {
        Self::new(
            "INVALID_SIGN_IN_CODE",
            "This sign-in has expired. Sign in again.",
            400,
        )
    }

    pub fn passkey_not_configured() -> Self {
        Self::new("NOT_FOUND", "Auth route not found", 404)
    }

    /// Wave-8 deferred surface (social/SCIM).
    pub fn not_implemented(what: &str, ts_source: &str) -> Self {
        Self::new(
            "NOT_IMPLEMENTED",
            format!("{what} is not available yet; see {ts_source} (Wave 8)"),
            501,
        )
    }

    pub fn internal(detail: impl Into<String>) -> Self {
        Self::new("INTERNAL_SERVER_ERROR", detail.into(), 500)
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = AuthErrorBody {
            code: self.code,
            message: &self.message,
            status: self.status,
        };
        (status, Json(body)).into_response()
    }
}

type AuthResult<T> = Result<T, AuthError>;

// ---------------------------------------------------------------------------
// In-memory store. TODO(wave-8): Postgres twin over the Better Auth
// user/session/account/verification tables behind this same method seam.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UserRecord {
    pub id: String,
    pub email: String,
    pub name: String,
    pub password_hash: Option<String>,
    pub email_verified: bool,
    pub created_at_unix: i64,
    pub updated_at_unix: i64,
}

#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub id: String,
    pub user_id: String,
    pub token_hash: String,
    pub expires_at_unix: i64,
    pub created_at_unix: i64,
    pub updated_at_unix: i64,
}

#[derive(Debug, Clone)]
struct ResetRecord {
    user_id: String,
    expires_at_unix: i64,
}

#[derive(Default)]
struct Inner {
    users_by_email: HashMap<String, UserRecord>,
    users_by_id: HashMap<String, String>,
    sessions_by_hash: HashMap<String, SessionRecord>,
    otps: HashMap<String, StoredOtp>,
    reset_by_hash: HashMap<String, ResetRecord>,
}

/// Cloneable handle over one auth database: in-memory by default, or
/// the Postgres twin when [`AuthStore::with_pg_backend`] installs one
/// (`RAKAZO_STORE=postgres`, see `app.rs` `selected_pg_stores`).
#[derive(Clone)]
pub struct AuthStore {
    inner: Arc<Mutex<Inner>>,
    /// `BETTER_AUTH_SECRET` when configured; `None` is the unsigned
    /// legacy/dev presentation mode.
    secret: Arc<Mutex<Option<String>>>,
    passkey: Arc<Mutex<PasskeyService>>,
    /// Postgres backend: when set, sign-up/sign-in, session
    /// resolve/create/delete, user by id, OTP issue/verify, password
    /// reset, and passkey credential/challenge storage delegate to
    /// this twin (see the `auth_store_pg` module doc). Passkey mobile
    /// codes stay in the in-memory `PasskeyService` either way.
    pg: Option<Arc<crate::auth_store_pg::PgAuthStore>>,
}

impl Default for AuthStore {
    fn default() -> Self {
        Self::new_in_memory()
    }
}

impl AuthStore {
    pub fn new_in_memory() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            secret: Arc::new(Mutex::new(secret_from_env())),
            passkey: Arc::new(Mutex::new(PasskeyService::from_env())),
            pg: None,
        }
    }

    /// Builder: serve the email/password + session hot paths from the
    /// Postgres twin (`RAKAZO_STORE=postgres` selection in `app.rs`).
    pub fn with_pg_backend(self, pg: Arc<crate::auth_store_pg::PgAuthStore>) -> Self {
        Self {
            pg: Some(pg),
            ..self
        }
    }

    /// The installed Postgres backend, when any (the live session
    /// resolver in `app.rs` resolves sessions through it directly).
    pub fn pg_backend(&self) -> Option<Arc<crate::auth_store_pg::PgAuthStore>> {
        self.pg.clone()
    }

    /// Builder: set the signing secret (`BETTER_AUTH_SECRET` value).
    pub fn with_secret(self, secret: Option<String>) -> Self {
        self.set_secret(secret);
        self
    }

    pub fn set_secret(&self, secret: Option<String>) {
        *self.secret.lock().expect("auth secret poisoned") =
            secret.filter(|value| !value.is_empty());
    }

    pub fn secret(&self) -> Option<String> {
        self.secret.lock().expect("auth secret poisoned").clone()
    }

    /// Builder: install a passkey service (tests inject the fake verifier).
    pub fn with_passkey_service(self, service: PasskeyService) -> Self {
        self.set_passkey_service(service);
        self
    }

    pub fn set_passkey_service(&self, service: PasskeyService) {
        *self.passkey.lock().expect("passkey service poisoned") = service;
    }

    pub fn passkey_service(&self) -> PasskeyService {
        self.passkey
            .lock()
            .expect("passkey service poisoned")
            .clone()
    }

    /// Sign a raw session token for cookie/bearer presentation
    /// (`sign_or_raw` under the configured secret).
    pub fn sign_token(&self, raw_token: &str) -> String {
        sign_or_raw(raw_token, self.secret().as_deref())
    }

    /// Resolve a cookie-style presentation to the raw token: signed
    /// values must verify, legacy raw values pass (see guard docs).
    pub fn raw_session_token(&self, presented: &str) -> Option<String> {
        raw_token_from_cookie(presented, self.secret().as_deref())
    }

    pub async fn get_user_by_id(&self, user_id: &str) -> AuthResult<Option<UserRecord>> {
        if let Some(pg) = &self.pg {
            return pg.user_by_id(user_id).await;
        }
        let inner = self.lock();
        Ok(match inner.users_by_id.get(user_id) {
            Some(email) => inner.users_by_email.get(email).cloned(),
            None => None,
        })
    }

    /// Open a fresh session for an existing user (passkey sign-in).
    /// Returns the raw token; callers sign it for presentation.
    pub async fn create_session_for_user(
        &self,
        user_id: &str,
        now_unix: i64,
    ) -> AuthResult<(String, SessionRecord)> {
        if let Some(pg) = &self.pg {
            return pg.create_session(user_id, now_unix).await;
        }
        let mut inner = self.lock();
        create_session(&mut inner, user_id, now_unix)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("auth store poisoned")
    }

    /// Create the user and its first session (open sign-up gets a session
    /// at once, TS `emailVerification.sendOnSignUp` comment).
    pub async fn sign_up(
        &self,
        email: &str,
        password: &str,
        name: Option<&str>,
        now_unix: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
        if let Some(pg) = &self.pg {
            return pg.sign_up(email, password, name, now_unix).await;
        }
        let email = normalize_email(email)?;
        validate_password(password)?;
        let password_hash =
            hash_password(password).map_err(|e| AuthError::internal(e.to_string()))?;
        let mut inner = self.lock();
        if inner.users_by_email.contains_key(&email) {
            return Err(AuthError::user_already_exists());
        }
        let user = UserRecord {
            id: new_id("user"),
            email: email.clone(),
            name: name
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| email.split('@').next().unwrap_or("User"))
                .to_owned(),
            password_hash: Some(password_hash),
            email_verified: false,
            created_at_unix: now_unix,
            updated_at_unix: now_unix,
        };
        inner.users_by_email.insert(email, user.clone());
        inner
            .users_by_id
            .insert(user.id.clone(), user.email.clone());
        let (token, session) = create_session(&mut inner, &user.id, now_unix)?;
        Ok((user, token, session))
    }

    /// Verify credentials and open a session.
    pub async fn sign_in(
        &self,
        email: &str,
        password: &str,
        now_unix: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
        if let Some(pg) = &self.pg {
            return pg.sign_in(email, password, now_unix).await;
        }
        let email = normalize_email(email)?;
        let user = {
            let inner = self.lock();
            inner.users_by_email.get(&email).cloned()
        };
        let Some(user) = user else {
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
        let mut inner = self.lock();
        let (token, session) = create_session(&mut inner, &user.id, now_unix)?;
        Ok((user, token, session))
    }

    /// Issue a fresh 6-digit sign-in code (replaces any outstanding one).
    /// Returns the raw code for email delivery; the store keeps only its
    /// hash (`storeOTP: "hashed"`). The handler delivers it via the mailer.
    pub async fn issue_otp(&self, email: &str, now_unix: i64) -> AuthResult<String> {
        if let Some(pg) = &self.pg {
            return pg.issue_otp(email, now_unix).await;
        }
        let email = normalize_email(email)?;
        let code = generate_otp().map_err(|e| AuthError::internal(e.to_string()))?;
        let row = StoredOtp::new(&format!("{OTP_IDENTIFIER_PREFIX}{email}"), &code, now_unix);
        self.lock().otps.insert(email, row);
        Ok(code)
    }

    /// Verify a sign-in code: single-use, 3 wrong guesses kill it
    /// (`allowedAttempts: 3`). Creates the account when the email is new
    /// (the web client passes `name` for exactly that case).
    pub async fn verify_otp(
        &self,
        email: &str,
        code: &str,
        name: Option<&str>,
        now_unix: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
        if let Some(pg) = &self.pg {
            return pg.verify_otp(email, code, name, now_unix).await;
        }
        let email = normalize_email(email)?;
        let mut inner = self.lock();
        let Some(mut row) = inner.otps.get(&email).cloned() else {
            return Err(AuthError::otp_invalid());
        };
        if row.attempts_remaining == 0 {
            inner.otps.remove(&email);
            return Err(AuthError::otp_too_many_attempts());
        }
        if otp_is_expired(row.expires_at_unix, now_unix) {
            inner.otps.remove(&email);
            return Err(AuthError::otp_expired());
        }
        if !row.verifies(code, now_unix) {
            row.attempts_remaining = row.attempts_remaining.saturating_sub(1);
            if row.attempts_remaining == 0 {
                inner.otps.remove(&email);
                Err(AuthError::otp_too_many_attempts())
            } else {
                inner.otps.insert(email.clone(), row);
                Err(AuthError::otp_invalid())
            }
        } else {
            inner.otps.remove(&email);
            let user = match inner.users_by_email.get(&email).cloned() {
                Some(user) => user,
                None => {
                    let user = UserRecord {
                        id: new_id("user"),
                        email: email.clone(),
                        name: name
                            .map(str::trim)
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| email.split('@').next().unwrap_or("User"))
                            .to_owned(),
                        password_hash: None,
                        email_verified: true,
                        created_at_unix: now_unix,
                        updated_at_unix: now_unix,
                    };
                    inner.users_by_email.insert(email.clone(), user.clone());
                    inner.users_by_id.insert(user.id.clone(), email);
                    user
                }
            };
            let (token, session) = create_session(&mut inner, &user.id, now_unix)?;
            Ok((user, token, session))
        }
    }

    /// Start a password reset. Returns the raw token (for the email) when
    /// the account exists; the HTTP answer stays generic either way.
    pub async fn request_password_reset(
        &self,
        email: &str,
        now_unix: i64,
    ) -> AuthResult<Option<String>> {
        if let Some(pg) = &self.pg {
            return pg.request_password_reset(email, now_unix).await;
        }
        let email = normalize_email(email)?;
        let mut inner = self.lock();
        let Some(user) = inner.users_by_email.get(&email).cloned() else {
            return Ok(None);
        };
        let token = generate_session_token().map_err(|e| AuthError::internal(e.to_string()))?;
        inner.reset_by_hash.insert(
            hash_session_token(&token),
            ResetRecord {
                user_id: user.id,
                expires_at_unix: now_unix + RESET_TOKEN_EXPIRES_IN_SECONDS,
            },
        );
        Ok(Some(token))
    }

    /// Complete a reset: new Argon2id hash, token consumed, and every
    /// session of the user revoked (TS `revokeSessionsOnPasswordReset`).
    pub async fn reset_password(
        &self,
        token: &str,
        new_password: &str,
        now_unix: i64,
    ) -> AuthResult<()> {
        if let Some(pg) = &self.pg {
            return pg.reset_password(token, new_password, now_unix).await;
        }
        validate_password(new_password)?;
        let password_hash =
            hash_password(new_password).map_err(|e| AuthError::internal(e.to_string()))?;
        let key = hash_session_token(token);
        let mut inner = self.lock();
        let Some(record) = inner.reset_by_hash.remove(&key) else {
            return Err(AuthError::invalid_token());
        };
        if now_unix >= record.expires_at_unix {
            return Err(AuthError::invalid_token());
        }
        let Some(email) = inner.users_by_id.get(&record.user_id).cloned() else {
            return Err(AuthError::invalid_token());
        };
        if let Some(user) = inner.users_by_email.get_mut(&email) {
            user.password_hash = Some(password_hash);
            user.updated_at_unix = now_unix;
        }
        inner
            .sessions_by_hash
            .retain(|_, session| session.user_id != record.user_id);
        Ok(())
    }

    /// Resolve a presented session token (cookie value or Bearer) to its
    /// user+session. Expired sessions are dropped.
    pub async fn resolve_session_token(
        &self,
        token: &str,
        now_unix: i64,
    ) -> AuthResult<Option<(UserRecord, SessionRecord)>> {
        if let Some(pg) = &self.pg {
            // Accept signed-new and raw-legacy presentations (a
            // tampered signature never falls back to its raw prefix),
            // exactly like the in-memory branch below.
            let Some(raw) = self.raw_session_token(token) else {
                return Ok(None);
            };
            return pg.resolve_session_token(&raw, now_unix).await;
        }
        // Accept signed-new and raw-legacy presentations (a tampered
        // signature never falls back to its raw prefix).
        let Some(raw) = self.raw_session_token(token) else {
            return Ok(None);
        };
        let hash = hash_session_token(&raw);
        let mut inner = self.lock();
        let Some(session) = inner.sessions_by_hash.get(&hash).cloned() else {
            return Ok(None);
        };
        if now_unix >= session.expires_at_unix {
            inner.sessions_by_hash.remove(&hash);
            return Ok(None);
        }
        let Some(email) = inner.users_by_id.get(&session.user_id).cloned() else {
            return Ok(None);
        };
        let Some(user) = inner.users_by_email.get(&email).cloned() else {
            return Ok(None);
        };
        Ok(Some((user, session)))
    }

    /// End the presented session, if it exists. Signing out twice is fine.
    pub async fn sign_out(&self, token: &str) -> AuthResult<()> {
        if let Some(pg) = &self.pg {
            let raw = self
                .raw_session_token(token)
                .unwrap_or_else(|| token.to_owned());
            return pg.sign_out(&raw).await;
        }
        let raw = self
            .raw_session_token(token)
            .unwrap_or_else(|| token.to_owned());
        self.lock()
            .sessions_by_hash
            .remove(&hash_session_token(&raw));
        Ok(())
    }

    // -- passkey credential/challenge delegation ---------------------------
    // With a PG backend installed these delegate to the `passkey` /
    // `verification` tables; otherwise they keep serving the in-memory
    // `PasskeyService` store (mobile codes always stay there).

    pub async fn passkey_list_for_user(&self, user_id: &str) -> AuthResult<Vec<CredentialRecord>> {
        if let Some(pg) = &self.pg {
            return pg.list_passkeys_for_user(user_id).await;
        }
        Ok(self.passkey_service().store().list_for_user(user_id))
    }

    pub async fn passkey_by_credential_id(
        &self,
        credential_id: &str,
    ) -> AuthResult<Option<CredentialRecord>> {
        if let Some(pg) = &self.pg {
            return pg.get_passkey_by_credential_id(credential_id).await;
        }
        Ok(self
            .passkey_service()
            .store()
            .get_by_credential_id(credential_id))
    }

    pub async fn passkey_by_id(&self, id: &str) -> AuthResult<Option<CredentialRecord>> {
        if let Some(pg) = &self.pg {
            return pg.get_passkey_by_id(id).await;
        }
        Ok(self.passkey_service().store().get_by_id(id))
    }

    pub async fn insert_passkey_credential(&self, record: CredentialRecord) -> AuthResult<bool> {
        if let Some(pg) = &self.pg {
            return pg.insert_passkey(&record).await;
        }
        Ok(self.passkey_service().store().insert_credential(record))
    }

    pub async fn update_passkey_counter(
        &self,
        credential_id: &str,
        new_counter: u64,
        now_unix: i64,
    ) -> AuthResult<()> {
        if let Some(pg) = &self.pg {
            return pg.update_passkey_counter(credential_id, new_counter).await;
        }
        self.passkey_service()
            .store()
            .update_counter(credential_id, new_counter, now_unix);
        Ok(())
    }

    pub async fn rename_passkey(
        &self,
        id: &str,
        name: &str,
        now_unix: i64,
    ) -> AuthResult<Option<CredentialRecord>> {
        if let Some(pg) = &self.pg {
            return pg.rename_passkey(id, name).await;
        }
        Ok(self.passkey_service().store().rename(id, name, now_unix))
    }

    pub async fn delete_passkey(&self, id: &str) -> AuthResult<bool> {
        if let Some(pg) = &self.pg {
            return pg.delete_passkey(id).await;
        }
        Ok(self.passkey_service().store().delete(id))
    }

    pub async fn put_passkey_challenge(
        &self,
        token: String,
        challenge: StoredChallenge,
        now_unix: i64,
    ) -> AuthResult<()> {
        if let Some(pg) = &self.pg {
            return pg.put_challenge(&token, challenge, now_unix).await;
        }
        self.passkey_service()
            .store()
            .put_challenge(token, challenge);
        Ok(())
    }

    pub async fn consume_passkey_challenge(
        &self,
        token: &str,
        now_unix: i64,
    ) -> AuthResult<Option<StoredChallenge>> {
        if let Some(pg) = &self.pg {
            return pg.consume_challenge(token, now_unix).await;
        }
        Ok(self
            .passkey_service()
            .store()
            .consume_challenge(token, now_unix))
    }
}

fn create_session(
    inner: &mut Inner,
    user_id: &str,
    now_unix: i64,
) -> AuthResult<(String, SessionRecord)> {
    let token = generate_session_token().map_err(|e| AuthError::internal(e.to_string()))?;
    let session = SessionRecord {
        id: new_id("session"),
        user_id: user_id.to_owned(),
        token_hash: hash_session_token(&token),
        expires_at_unix: now_unix + SESSION_EXPIRES_IN_SECONDS,
        created_at_unix: now_unix,
        updated_at_unix: now_unix,
    };
    inner
        .sessions_by_hash
        .insert(session.token_hash.clone(), session.clone());
    Ok((token, session))
}

fn new_id(prefix: &str) -> String {
    // 8 random bytes as hex; uniqueness only needs to hold inside the store.
    let token = generate_session_token().unwrap_or_default();
    format!("{prefix}_{}", &token[..token.len().min(16)])
}

fn normalize_email(email: &str) -> AuthResult<String> {
    let email = email.trim().to_lowercase();
    // Minimal shape check (one `@`, non-empty sides); deliverability and
    // the TS admission policy are Wave-8.
    match email.split_once('@') {
        Some((local, domain))
            if !local.is_empty() && domain.contains('.') && !domain.starts_with('.') =>
        {
            Ok(email)
        }
        _ => Err(AuthError::invalid_email()),
    }
}

fn validate_password(password: &str) -> AuthResult<()> {
    // TS counts JS string length; chars vs UTF-16 units diverge only past
    // the BMP. The byte length is the conservative read for Argon2 input.
    let len = password.chars().count();
    if len < MIN_PASSWORD_LENGTH {
        return Err(AuthError::password_too_short());
    }
    if len > MAX_PASSWORD_LENGTH {
        return Err(AuthError::password_too_long());
    }
    Ok(())
}

/// `BETTER_AUTH_SECRET` (the env name TS reads for the auth secret).
fn secret_from_env() -> Option<String> {
    std::env::var("BETTER_AUTH_SECRET")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

fn iso(unix: i64) -> String {
    DateTime::<Utc>::from_timestamp(unix, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default()
}

fn user_dto(user: &UserRecord) -> AuthUser {
    AuthUser {
        id: user.id.clone(),
        email: user.email.clone(),
        name: user.name.clone(),
        email_verified: user.email_verified,
        image: None,
        created_at: iso(user.created_at_unix),
        updated_at: iso(user.updated_at_unix),
    }
}

fn session_dto(session: &SessionRecord) -> AuthSessionInfo {
    AuthSessionInfo {
        id: session.id.clone(),
        token_redacted: None,
        user_id: session.user_id.clone(),
        expires_at: iso(session.expires_at_unix),
        created_at: iso(session.created_at_unix),
        updated_at: iso(session.updated_at_unix),
        ip_address: None,
        user_agent: None,
    }
}

// ---------------------------------------------------------------------------
// Mailer wiring (TS `env.email`, apps/api email.ts `apiEmail` precedence)
// ---------------------------------------------------------------------------

/// Route state: the auth store plus the outbound mailer every code and
/// reset token leaves through.
#[derive(Clone)]
pub struct AuthState {
    pub store: AuthStore,
    pub mailer: SharedMailer,
}

/// The default mailer for `auth_router`: the env-configured provider
/// (`EMAIL_PROVIDER` / `SMTP_URL` / `EMAIL_*`) when one is set, else the
/// local emulator under the TS guards, else the dev console sink.
/// Misconfiguration is logged loudly and falls back to the console sink
/// so the process still boots (the composition root in app.rs owns the
/// fallible factory when it grows one).
pub fn default_dev_mailer() -> SharedMailer {
    match configured_email_provider(&EmailProviderConfig::from_process_env()) {
        Ok(Some(mailer)) => return mailer,
        Ok(None) => {}
        Err(error) => {
            tracing::error!(error = %error, "email provider configuration failed; falling back to the dev console sink")
        }
    }
    match email_emulator_from_env(|key| std::env::var(key).ok()) {
        Ok(Some(emulator)) => return Arc::new(emulator),
        Ok(None) => {}
        Err(error) => {
            tracing::error!(error = %error, "email emulator configuration failed; falling back to the dev console sink")
        }
    }
    Arc::new(ConsoleEmailProvider::new())
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// TS `signInCodeEmail` (packages/auth email.tsx, en copy): subject and
/// expiry line are the TS strings; locale variants are not ported here.
fn sign_in_code_email(email: &str, code: &str) -> TransactionalEmail {
    let mut message = TransactionalEmail::new(
        email,
        "Your Rakazo sign-in code",
        format!(
            "Enter this code to sign in to Rakazo:\n\n{code}\n\nThis code expires in ten minutes. If you did not request it, ignore this email."
        ),
    );
    message.html = Some(format!(
        "<p>Enter this code to sign in to Rakazo:</p><p><strong>{}</strong></p><p>This code expires in ten minutes. If you did not request it, ignore this email.</p>",
        escape_html(code)
    ));
    message
}

/// TS `passwordResetEmail` (packages/auth email.tsx, en copy).
fn password_reset_email(email: &str, reset_url: &str) -> TransactionalEmail {
    let mut message = TransactionalEmail::new(
        email,
        "Reset your Rakazo password",
        format!(
            "Reset your Rakazo password:\n\n{reset_url}\n\nThis link expires in one hour. If you did not request this, you can ignore this email."
        ),
    );
    message.html = Some(format!(
        "<p>Reset your Rakazo password:</p><p><a href=\"{}\">Reset password</a></p><p>This link expires in one hour. If you did not request this, you can ignore this email.</p>",
        escape_html(reset_url)
    ));
    message
}

/// Better Auth appends the token to the caller's redirect target; without
/// one the link targets the web reset page path.
fn password_reset_url(redirect_to: Option<&str>, token: &str) -> String {
    let base = redirect_to
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("/reset-password");
    let separator = if base.contains('?') { "&" } else { "?" };
    format!("{base}{separator}token={token}")
}

/// Deliver one message the TS way: failures are logged (a refused
/// recipient at warn level, everything else at error — apps/api
/// `emailErrorLogger`) and never change the HTTP answer, so OTP/reset
/// responses stay generic. The send is awaited (the emulator and console
/// sink are instant; live providers are deadline-bounded) where TS fires
/// and forgets, which keeps delivery deterministic for tests.
async fn deliver_email(mailer: &SharedMailer, message: TransactionalEmail) {
    if let Err(error) = mailer.send(message).await {
        if error.is_recipient_rejected() {
            tracing::warn!(error = %error, "email delivery failed");
        } else {
            tracing::error!(error = %error, "email delivery failed");
        }
    }
}

// ---------------------------------------------------------------------------
// Handlers (mounted under /api/auth by `auth_router`)
// ---------------------------------------------------------------------------

fn session_cookie_value(token: &str) -> String {
    format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_EXPIRES_IN_SECONDS}"
    )
}

fn clear_cookie_value() -> String {
    format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

fn signed_in_response(store: &AuthStore, user: UserRecord, token: String) -> Response {
    // TS `withSignedSessionToken`: the body carries the signed value
    // from the session cookie so native clients store a working bearer.
    let signed = store.sign_token(&token);
    let mut response = Json(SignInResponse {
        token: signed.clone(),
        user: user_dto(&user),
    })
    .into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&session_cookie_value(&signed)) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    // TS bearer plugin after-hook (`set-auth-token` response header).
    if let Ok(value) = axum::http::HeaderValue::from_str(&signed) {
        response.headers_mut().insert("set-auth-token", value);
    }
    response
}

fn presented_token(headers: &HeaderMap, store: &AuthStore) -> Option<String> {
    RequestAuthShape::from_headers(headers).presented_raw_token(store.secret().as_deref())
}

async fn sign_up(
    State(state): State<AuthState>,
    Json(body): Json<SignUpEmailRequest>,
) -> Result<Response, AuthError> {
    let (user, token, _session) = state
        .store
        .sign_up(
            &body.email,
            &body.password,
            body.name.as_deref(),
            now_unix(),
        )
        .await?;
    Ok(signed_in_response(&state.store, user, token))
}

async fn sign_in(
    State(state): State<AuthState>,
    Json(body): Json<SignInEmailRequest>,
) -> Result<Response, AuthError> {
    let (user, token, _session) = state
        .store
        .sign_in(&body.email, &body.password, now_unix())
        .await?;
    Ok(signed_in_response(&state.store, user, token))
}

async fn sign_out(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    if let Some(token) = presented_token(&headers, &state.store) {
        state.store.sign_out(&token).await?;
    }
    let mut response = Json(SuccessResponse { success: true }).into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&clear_cookie_value()) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    Ok(response)
}

async fn get_session(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let Some(token) = presented_token(&headers, &state.store) else {
        return Ok(Json(serde_json::Value::Null).into_response());
    };
    match state
        .store
        .resolve_session_token(&token, now_unix())
        .await?
    {
        Some((user, session)) => Ok(Json(GetSessionResponse {
            session: session_dto(&session),
            user: user_dto(&user),
        })
        .into_response()),
        None => Ok(Json(serde_json::Value::Null).into_response()),
    }
}

async fn send_verification_otp(
    State(state): State<AuthState>,
    Json(body): Json<SendVerificationOtpRequest>,
) -> Result<Response, AuthError> {
    // Rakazo keeps only sign-in codes open (TS `isUnusedEmailCodePath`:
    // other OTP types are blocked before the handler).
    match body.otp_type.as_deref() {
        Some("sign-in") | None => {}
        Some(other) => {
            return Err(AuthError::new(
                "NOT_IMPLEMENTED",
                format!(
                    "email-otp type {other} is not available; Rakazo uses links outside sign-in codes (packages/auth/src/index.ts, Wave 8)"
                ),
                501,
            ));
        }
    }
    // TS sends the raw code through `env.email` without awaiting
    // delivery (`sendVerificationOTP`); failures only reach the log.
    let code = state.store.issue_otp(&body.email, now_unix()).await?;
    let email = body.email.trim().to_lowercase();
    deliver_email(&state.mailer, sign_in_code_email(&email, &code)).await;
    Ok(Json(SuccessResponse { success: true }).into_response())
}

async fn sign_in_email_otp(
    State(state): State<AuthState>,
    Json(body): Json<SignInEmailOtpRequest>,
) -> Result<Response, AuthError> {
    let (user, token, _session) = state
        .store
        .verify_otp(&body.email, &body.otp, body.name.as_deref(), now_unix())
        .await?;
    Ok(signed_in_response(&state.store, user, token))
}

async fn request_password_reset(
    State(state): State<AuthState>,
    Json(body): Json<RequestPasswordResetRequest>,
) -> Result<Response, AuthError> {
    // Generic answer whether or not the account exists; the token only
    // ever leaves by email through the mailer.
    if let Some(token) = state
        .store
        .request_password_reset(&body.email, now_unix())
        .await?
    {
        let email = body.email.trim().to_lowercase();
        let url = password_reset_url(body.redirect_to.as_deref(), &token);
        deliver_email(&state.mailer, password_reset_email(&email, &url)).await;
    }
    Ok(Json(StatusResponse {
        status: true,
        message: "If an account exists for this email, a password reset link has been sent."
            .to_owned(),
    })
    .into_response())
}

async fn reset_password(
    State(state): State<AuthState>,
    Json(body): Json<ResetPasswordRequest>,
) -> Result<Response, AuthError> {
    state
        .store
        .reset_password(&body.token, &body.new_password, now_unix())
        .await?;
    Ok(Json(StatusResponse {
        status: true,
        message: "Password updated successfully".to_owned(),
    })
    .into_response())
}

// ---------------------------------------------------------------------------
// Passkey handlers (@better-auth/passkey routes; mobile-passkey.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct GenerateOptionsQuery {
    #[serde(rename = "authenticatorAttachment", default)]
    pub authenticator_attachment: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct VerifyRegistrationRequest {
    pub response: serde_json::Value,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "createSession", default)]
    pub create_session: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct VerifyAuthenticationRequest {
    pub response: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct DeletePasskeyRequest {
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdatePasskeyRequest {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct MobilePasskeyChallengeQuery {
    #[serde(default)]
    pub challenge: Option<String>,
}

/// Resolve the required session user (TS `sensitiveSessionMiddleware`):
/// no resolvable session is a typed 401.
async fn require_session_user(store: &AuthStore, headers: &HeaderMap) -> AuthResult<UserRecord> {
    let token = presented_token(headers, store).ok_or_else(AuthError::unauthorized)?;
    store
        .resolve_session_token(&token, now_unix())
        .await?
        .map(|(user, _session)| user)
        .ok_or_else(AuthError::unauthorized)
}

async fn optional_session_user(store: &AuthStore, headers: &HeaderMap) -> Option<UserRecord> {
    let token = presented_token(headers, store)?;
    store
        .resolve_session_token(&token, now_unix())
        .await
        .ok()
        .flatten()
        .map(|(user, _)| user)
}

/// The signed challenge-cookie value (`better-auth-passkey=<token>.<sig>`;
/// unsigned in dev mode without a secret, TS `setSignedCookie`).
fn challenge_cookie_value(store: &AuthStore, token: &str) -> String {
    format!(
        "{PASSKEY_CHALLENGE_COOKIE}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={CHALLENGE_EXPIRES_IN_SECONDS}",
        store.sign_token(token)
    )
}

/// Read back the verification token from the challenge cookie. With a
/// secret configured the signature must verify (TS `getSignedCookie`).
fn challenge_token_from_headers(headers: &HeaderMap, store: &AuthStore) -> Option<String> {
    let cookie = headers.get("cookie")?.to_str().ok()?;
    let mut presented: Option<&str> = None;
    for part in cookie.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        if PASSKEY_CHALLENGE_COOKIE_NAMES.contains(&name.trim()) {
            let value = value.trim();
            if !value.is_empty() {
                presented = Some(value);
            }
        }
    }
    let presented = presented?;
    match store.secret() {
        Some(secret) => verify_signed_value(presented, &secret),
        None => Some(presented.to_owned()),
    }
}

/// Mint + store a ceremony challenge; returns the `Set-Cookie` value.
async fn issue_challenge(
    store: &AuthStore,
    ceremony: Ceremony,
    expected_challenge: &str,
    user_id: &str,
) -> AuthResult<String> {
    let token = random_b64url_token().map_err(|e| AuthError::internal(e.to_string()))?;
    let now = now_unix();
    store
        .put_passkey_challenge(
            token.clone(),
            StoredChallenge {
                ceremony,
                expected_challenge: expected_challenge.to_owned(),
                user_id: user_id.to_owned(),
                expires_at_unix: now + CHALLENGE_EXPIRES_IN_SECONDS,
            },
            now,
        )
        .await?;
    Ok(challenge_cookie_value(store, &token))
}

/// Consume the challenge cookie's row, enforcing the ceremony binding
/// (TS: a registration challenge never finishes an authentication).
async fn consume_challenge(
    store: &AuthStore,
    headers: &HeaderMap,
    ceremony: Ceremony,
) -> AuthResult<StoredChallenge> {
    let token =
        challenge_token_from_headers(headers, store).ok_or_else(AuthError::challenge_not_found)?;
    let stored = store
        .consume_passkey_challenge(&token, now_unix())
        .await?
        .ok_or_else(AuthError::challenge_not_found)?;
    if stored.ceremony != ceremony {
        return Err(AuthError::challenge_not_found());
    }
    Ok(stored)
}

fn passkey_generate_error(error: PasskeyError) -> AuthError {
    match error {
        PasskeyError::Unavailable => AuthError::passkey_not_configured(),
        other => AuthError::internal(other.to_string()),
    }
}

fn registration_finish_error(error: PasskeyError) -> AuthError {
    match error {
        PasskeyError::Unavailable => AuthError::not_implemented(
            "Passkey verification",
            "@better-auth/passkey verify-registration (enable rakazo-auth/passkey-real)",
        ),
        PasskeyError::Internal(detail) => AuthError::internal(detail),
        PasskeyError::InvalidResponse(_) | PasskeyError::VerificationFailed => {
            AuthError::failed_to_verify_registration()
        }
    }
}

fn authentication_finish_error(error: PasskeyError) -> AuthError {
    match error {
        PasskeyError::Unavailable => AuthError::not_implemented(
            "Passkey verification",
            "@better-auth/passkey verify-authentication (enable rakazo-auth/passkey-real)",
        ),
        PasskeyError::Internal(detail) => AuthError::internal(detail),
        PasskeyError::InvalidResponse(_) | PasskeyError::VerificationFailed => {
            AuthError::authentication_failed()
        }
    }
}

fn with_set_cookie(mut response: Response, cookie: &str) -> Response {
    if let Ok(value) = axum::http::HeaderValue::from_str(cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

fn session_cookie_and_bearer(
    mut response: Response,
    store: &AuthStore,
    raw_token: &str,
) -> Response {
    let signed = store.sign_token(raw_token);
    if let Ok(value) = axum::http::HeaderValue::from_str(&session_cookie_value(&signed)) {
        response
            .headers_mut()
            .insert(header::SET_COOKIE, value.clone());
    }
    if let Ok(value) = axum::http::HeaderValue::from_str(&signed) {
        response.headers_mut().insert("set-auth-token", value);
    }
    response
}

/// Full session JSON for passkey verify responses: TS returns the raw
/// session (token included) and the after-hook swaps in the signed
/// value, so the token here is the signed presentation.
fn session_json_with_token(
    store: &AuthStore,
    session: &SessionRecord,
    raw_token: &str,
) -> serde_json::Value {
    serde_json::json!({
        "id": session.id,
        "token": store.sign_token(raw_token),
        "userId": session.user_id,
        "expiresAt": iso(session.expires_at_unix),
        "createdAt": iso(session.created_at_unix),
        "updatedAt": iso(session.updated_at_unix),
        "ipAddress": null,
        "userAgent": null,
    })
}

fn credential_dto_json(record: &CredentialRecord) -> serde_json::Value {
    serde_json::to_value(record.dto(&iso(record.created_at_unix), &iso(record.updated_at_unix)))
        .unwrap_or(serde_json::Value::Null)
}

/// GET|POST /passkey/generate-register-options (TS path; the
/// `generate-registration-options` spelling is aliased to the same
/// handler). Requires a fresh session (TS plugin default).
async fn generate_registration_options(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Query(query): Query<GenerateOptionsQuery>,
) -> Result<Response, AuthError> {
    let service = state.store.passkey_service();
    if service.config().is_none() {
        return Err(AuthError::passkey_not_configured());
    }
    let user = require_session_user(&state.store, &headers).await?;
    if let Some(attachment) = query.authenticator_attachment.as_deref()
        && !matches!(attachment, "platform" | "cross-platform")
    {
        return Err(AuthError::new(
            "BAD_REQUEST",
            "authenticatorAttachment must be platform or cross-platform",
            400,
        ));
    }
    let exclude_ids: Vec<String> = state
        .store
        .passkey_list_for_user(&user.id)
        .await?
        .into_iter()
        .map(|row| row.credential_id)
        .collect();
    // TS: userName falls back to the query `name`, then the user name/id.
    let user_name = query
        .name
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&user.name);
    let (options, challenge) = service
        .generate_registration_options(
            &user.id,
            user_name,
            &user.name,
            &exclude_ids,
            query.authenticator_attachment.as_deref(),
        )
        .map_err(passkey_generate_error)?;
    let cookie =
        issue_challenge(&state.store, Ceremony::Registration, &challenge, &user.id).await?;
    Ok(with_set_cookie(Json(options).into_response(), &cookie))
}

/// GET|POST /passkey/generate-authenticate-options. No session required;
/// a signed-in caller gets its own credentials as `allowCredentials`.
async fn generate_authentication_options(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let service = state.store.passkey_service();
    if service.config().is_none() {
        return Err(AuthError::passkey_not_configured());
    }
    let user = optional_session_user(&state.store, &headers).await;
    let credentials = match &user {
        Some(user) => state.store.passkey_list_for_user(&user.id).await?,
        None => Vec::new(),
    };
    let (options, challenge) = service
        .generate_authentication_options(&credentials)
        .map_err(passkey_generate_error)?;
    let cookie = issue_challenge(
        &state.store,
        Ceremony::Authentication,
        &challenge,
        user.as_ref().map(|u| u.id.as_str()).unwrap_or(""),
    )
    .await?;
    Ok(with_set_cookie(Json(options).into_response(), &cookie))
}

/// POST /passkey/verify-registration: consume the challenge, verify the
/// attestation behind the verifier seam, store the credential.
async fn verify_registration(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<VerifyRegistrationRequest>,
) -> Result<Response, AuthError> {
    let service = state.store.passkey_service();
    if service.config().is_none() {
        return Err(AuthError::passkey_not_configured());
    }
    let user = require_session_user(&state.store, &headers).await?;
    let stored = consume_challenge(&state.store, &headers, Ceremony::Registration).await?;
    if stored.user_id != user.id {
        return Err(AuthError::not_allowed_to_register_passkey());
    }
    let verified = service
        .finish_registration(&stored.expected_challenge, &body.response)
        .map_err(registration_finish_error)?;
    let transports = body
        .response
        .pointer("/response/transports")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let now = now_unix();
    let record = CredentialRecord {
        id: new_id("passkey"),
        name: body
            .name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        user_id: user.id.clone(),
        credential_id: verified.credential_id,
        public_key: verified.public_key,
        counter: verified.counter,
        device_type: verified.device_type,
        backed_up: verified.backed_up,
        transports,
        aaguid: verified.aaguid,
        created_at_unix: now,
        updated_at_unix: now,
        native: verified.native,
    };
    if !state
        .store
        .insert_passkey_credential(record.clone())
        .await?
    {
        return Err(AuthError::previously_registered());
    }
    if body.create_session == Some(true) {
        let (raw_token, session) = state.store.create_session_for_user(&user.id, now).await?;
        let payload = serde_json::json!({
            "session": session_json_with_token(&state.store, &session, &raw_token),
            "user": user_dto(&user),
        });
        let mut merged = credential_dto_json(&record)
            .as_object()
            .cloned()
            .unwrap_or_default();
        if let serde_json::Value::Object(map) = payload {
            merged.extend(map);
        }
        let response = Json(serde_json::Value::Object(merged)).into_response();
        return Ok(session_cookie_and_bearer(
            response,
            &state.store,
            &raw_token,
        ));
    }
    Ok(Json(credential_dto_json(&record)).into_response())
}

/// POST /passkey/verify-authentication: consume the challenge, verify
/// the assertion, bump the counter, open a session (signed cookie).
/// The mobile-passkey after-hook also lives here: a valid
/// `x-mobile-passkey-challenge` header mints the one-time code.
async fn verify_authentication(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<VerifyAuthenticationRequest>,
) -> Result<Response, AuthError> {
    let service = state.store.passkey_service();
    if service.config().is_none() {
        return Err(AuthError::passkey_not_configured());
    }
    let stored = consume_challenge(&state.store, &headers, Ceremony::Authentication).await?;
    let credential_id = body
        .response
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(AuthError::passkey_not_found)?;
    let record = state
        .store
        .passkey_by_credential_id(credential_id)
        .await?
        .ok_or_else(AuthError::passkey_not_found)?;
    let verified = service
        .finish_authentication(&stored.expected_challenge, &body.response, &record)
        .map_err(authentication_finish_error)?;
    let now = now_unix();
    state
        .store
        .update_passkey_counter(&record.credential_id, verified.new_counter, now)
        .await?;
    let user = state
        .store
        .get_user_by_id(&record.user_id)
        .await?
        .ok_or_else(|| AuthError::internal("User not found"))?;
    let (raw_token, session) = state.store.create_session_for_user(&user.id, now).await?;
    let payload = serde_json::json!({
        "session": session_json_with_token(&state.store, &session, &raw_token),
        "user": user_dto(&user),
    });
    let mut response =
        session_cookie_and_bearer(Json(payload).into_response(), &state.store, &raw_token);
    // mobile-passkey.ts after-hook on /passkey/verify-authentication.
    if let Some(challenge) = headers
        .get(MOBILE_CHALLENGE_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| is_mobile_challenge(value))
    {
        let code = random_b64url_token().map_err(|e| AuthError::internal(e.to_string()))?;
        service.store().put_mobile_code(
            code.clone(),
            StoredMobileCode {
                challenge: challenge.to_owned(),
                signed_token: state.store.sign_token(&raw_token),
                expires_at_unix: now + MOBILE_CODE_EXPIRES_IN_SECONDS,
            },
        );
        if let Ok(value) = axum::http::HeaderValue::from_str(&code) {
            response.headers_mut().insert(MOBILE_CODE_HEADER, value);
        }
    }
    Ok(response)
}

/// GET /passkey/list-user-passkeys.
async fn list_passkeys(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let user = require_session_user(&state.store, &headers).await?;
    let rows: Vec<serde_json::Value> = state
        .store
        .passkey_list_for_user(&user.id)
        .await?
        .iter()
        .map(credential_dto_json)
        .collect();
    Ok(Json(rows).into_response())
}

async fn owned_passkey(
    store: &AuthStore,
    user: &UserRecord,
    id: &str,
    wrong_owner: AuthError,
) -> AuthResult<CredentialRecord> {
    let record = store
        .passkey_by_id(id)
        .await?
        .ok_or_else(AuthError::passkey_not_found)?;
    if record.user_id != user.id {
        return Err(wrong_owner);
    }
    Ok(record)
}

/// POST /passkey/delete-passkey -> `{status: true}`.
async fn delete_passkey(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<DeletePasskeyRequest>,
) -> Result<Response, AuthError> {
    let user = require_session_user(&state.store, &headers).await?;
    let record = owned_passkey(
        &state.store,
        &user,
        &body.id,
        AuthError::passkey_not_found(),
    )
    .await?;
    state.store.delete_passkey(&record.id).await?;
    Ok(Json(serde_json::json!({ "status": true })).into_response())
}

/// POST /passkey/update-passkey -> `{passkey}`.
async fn update_passkey(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<UpdatePasskeyRequest>,
) -> Result<Response, AuthError> {
    let user = require_session_user(&state.store, &headers).await?;
    let name = body.name.trim();
    if name.is_empty() {
        return Err(AuthError::new("BAD_REQUEST", "name is required", 400));
    }
    let record = owned_passkey(
        &state.store,
        &user,
        &body.id,
        AuthError::not_allowed_to_register_passkey(),
    )
    .await?;
    let updated = state
        .store
        .rename_passkey(&record.id, name, now_unix())
        .await?
        .ok_or_else(AuthError::failed_to_update_passkey)?;
    Ok(Json(serde_json::json!({ "passkey": credential_dto_json(&updated) })).into_response())
}

// ---------------------------------------------------------------------------
// Mobile-passkey browser flow (mobile-passkey.ts)
// ---------------------------------------------------------------------------

/// POST /mobile-passkey/start -> `{url, verifier}` (PKCE pair).
async fn start_mobile_passkey(State(state): State<AuthState>) -> Result<Response, AuthError> {
    let service = state.store.passkey_service();
    let config = service
        .config()
        .ok_or_else(AuthError::passkey_not_configured)?;
    let verifier = random_b64url_token().map_err(|e| AuthError::internal(e.to_string()))?;
    let url = format!(
        "{}/api/auth/mobile-passkey?challenge={}",
        config.web_origin.trim_end_matches('/'),
        mobile_challenge_of(&verifier)
    );
    Ok(Json(serde_json::json!({ "url": url, "verifier": verifier })).into_response())
}

/// POST /mobile-passkey/exchange `{code, verifier}` -> `{token}`.
/// Consuming is atomic: a wrong verifier spends the code too.
async fn exchange_mobile_passkey(
    State(state): State<AuthState>,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, AuthError> {
    let code = body.get("code").and_then(serde_json::Value::as_str);
    let verifier = body.get("verifier").and_then(serde_json::Value::as_str);
    let (Some(code), Some(verifier)) = (code, verifier) else {
        return Err(AuthError::invalid_sign_in_code());
    };
    if code.is_empty() || verifier.is_empty() {
        return Err(AuthError::invalid_sign_in_code());
    }
    let service = state.store.passkey_service();
    let stored = service
        .store()
        .consume_mobile_code(code, now_unix())
        .ok_or_else(AuthError::invalid_sign_in_code)?;
    if !mobile_challenge_matches(&stored.challenge, verifier) {
        return Err(AuthError::invalid_sign_in_code());
    }
    Ok(Json(serde_json::json!({ "token": stored.signed_token })).into_response())
}

const MOBILE_PASSKEY_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'";

/// GET /mobile-passkey?challenge=… — the browser sign-in page.
async fn mobile_passkey_page(Query(query): Query<MobilePasskeyChallengeQuery>) -> Response {
    let valid = query
        .challenge
        .as_deref()
        .map(is_mobile_challenge)
        .unwrap_or(false);
    if !valid {
        return (
            StatusCode::BAD_REQUEST,
            [
                ("content-type", "text/plain; charset=utf-8"),
                ("cache-control", "no-store"),
            ],
            "Invalid sign-in request",
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            ("content-type", "text/html; charset=utf-8"),
            ("content-security-policy", MOBILE_PASSKEY_CSP),
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
        ],
        MOBILE_PASSKEY_HTML,
    )
        .into_response()
}

async fn mobile_passkey_css() -> Response {
    (
        StatusCode::OK,
        [
            ("content-type", "text/css; charset=utf-8"),
            ("cache-control", "no-store"),
        ],
        MOBILE_PASSKEY_CSS,
    )
        .into_response()
}

async fn mobile_passkey_js() -> Response {
    (
        StatusCode::OK,
        [
            ("content-type", "application/javascript; charset=utf-8"),
            ("cache-control", "no-store"),
        ],
        MOBILE_PASSKEY_JS,
    )
        .into_response()
}

const MOBILE_PASSKEY_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>Sign in to Rakazo</title>
<link rel="stylesheet" href="/api/auth/mobile-passkey.css">
</head>
<body>
<main>
  <h1>Sign in to Rakazo</h1>
  <button id="continue" type="button">Continue with passkey</button>
  <p id="error" role="alert" hidden></p>
</main>
<script src="/api/auth/mobile-passkey.js" defer></script>
</body>
</html>"#;

const MOBILE_PASSKEY_CSS: &str = r#":root{color-scheme:light dark}
*{box-sizing:border-box}
body{margin:0;min-height:100dvh;display:grid;place-items:center;padding:24px;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:#fff;color:#111}
main{width:100%;max-width:340px;text-align:center}
h1{margin:0 0 24px;font-size:28px;font-weight:500;letter-spacing:-.02em}
button{width:100%;min-height:48px;padding:12px 20px;border:0;border-radius:999px;background:#111;color:#fff;font:inherit;font-size:16px;font-weight:600;cursor:pointer}
button:disabled{opacity:.5;cursor:default}
#error{margin:16px 0 0;font-size:14px;color:#c62828}
@media(prefers-color-scheme:dark){
  body{background:#111;color:#f5f5f5}
  button{background:#fff;color:#111}
  #error{color:#f87171}
}"#;

const MOBILE_PASSKEY_JS: &str = r#"(() => {
  const button = document.getElementById("continue");
  const errorEl = document.getElementById("error");
  const challenge = new URLSearchParams(window.location.search).get("challenge") || "";
  const CANCELLED_ERRORS = new Set(["NotAllowedError", "AbortError"]);
  let busy = false;

  async function readJson(response) {
    try {
      return await response.json();
    } catch {
      return null;
    }
  }

  function showError(message) {
    errorEl.textContent = message;
    errorEl.hidden = !message;
  }

  function fromBase64Url(value) {
    const padded = value.replace(/-/g, "+").replace(/_/g, "/") + "=".repeat((4 - (value.length % 4)) % 4);
    const binary = atob(padded);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
    return bytes;
  }

  function toBase64Url(buffer) {
    const bytes = new Uint8Array(buffer);
    let binary = "";
    for (let i = 0; i < bytes.length; i += 1) binary += String.fromCharCode(bytes[i]);
    return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }

  async function run(auto) {
    if (busy) return;
    if (!window.PublicKeyCredential || !navigator.credentials) {
      showError("Passkeys are not supported in this browser.");
      button.disabled = true;
      return;
    }
    busy = true;
    button.disabled = true;
    showError("");
    try {
      const optRes = await fetch("/api/auth/passkey/generate-authenticate-options", {
        credentials: "include",
      });
      const options = await readJson(optRes);
      if (!optRes.ok || !options || typeof options.challenge !== "string") {
        throw new Error((options && options.message) || "Could not continue");
      }
      const publicKey = {
        ...options,
        challenge: fromBase64Url(options.challenge),
        ...(Array.isArray(options.allowCredentials)
          ? {
              allowCredentials: options.allowCredentials.map((cred) => ({
                ...cred,
                id: fromBase64Url(cred.id),
              })),
            }
          : {}),
      };
      const cred = await navigator.credentials.get({ publicKey });
      if (!cred || !cred.response) return;
      const assertion = {
        id: cred.id,
        rawId: toBase64Url(cred.rawId),
        type: cred.type,
        authenticatorAttachment: cred.authenticatorAttachment || undefined,
        clientExtensionResults: cred.getClientExtensionResults ? cred.getClientExtensionResults() : {},
        response: {
          authenticatorData: toBase64Url(cred.response.authenticatorData),
          clientDataJSON: toBase64Url(cred.response.clientDataJSON),
          signature: toBase64Url(cred.response.signature),
          ...(cred.response.userHandle
            ? { userHandle: toBase64Url(cred.response.userHandle) }
            : {}),
        },
      };
      const verifyRes = await fetch("/api/auth/passkey/verify-authentication", {
        method: "POST",
        credentials: "include",
        headers: {
          "content-type": "application/json",
          "x-mobile-passkey-challenge": challenge,
        },
        body: JSON.stringify({ response: assertion }),
      });
      const code = verifyRes.headers.get("x-mobile-passkey-code");
      if (!verifyRes.ok || !code) {
        const body = await readJson(verifyRes);
        throw new Error((body && body.message) || "Could not continue");
      }
      window.location.replace("rakazo://sign-in?code=" + encodeURIComponent(code));
    } catch (err) {
      const name = err && typeof err === "object" ? err.name : "";
      if (CANCELLED_ERRORS.has(name)) {
        if (!auto) showError("");
      } else {
        showError(err && err.message ? err.message : "Could not continue");
      }
    } finally {
      busy = false;
      button.disabled = false;
    }
  }

  button.addEventListener("click", () => {
    void run(false);
  });
  void run(true);
})();"#;

/// Mount-parity fallthrough (app.ts:837-839): blocked organization/api-key
/// paths answer the mount's 404 body; anything else is a typed 404.
async fn auth_fallthrough(Path(rest): Path<String>) -> Response {
    if rest.starts_with("organization/") || rest.starts_with("api-key/") {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Not available in version 1" })),
        )
            .into_response();
    }
    AuthError::new("NOT_FOUND", "Auth route not found", 404).into_response()
}

/// The `/api/auth/*` mount (app.ts:834): paths here are written with the
/// prefix already stripped by the router nest, exactly as the TS mount
/// strips `/api/auth` from the pathname before the handler sees it.
pub fn auth_router(store: AuthStore) -> Router {
    auth_router_with_mailer(store, default_dev_mailer())
}

/// [`auth_router`] with an explicit mailer (tests inject the emulator).
pub fn auth_router_with_mailer(store: AuthStore, mailer: SharedMailer) -> Router {
    Router::new()
        .route("/sign-up/email", post(sign_up))
        .route("/sign-in/email", post(sign_in))
        .route("/sign-out", post(sign_out))
        .route("/get-session", get(get_session))
        .route(
            "/email-otp/send-verification-otp",
            post(send_verification_otp),
        )
        .route("/sign-in/email-otp", post(sign_in_email_otp))
        .route("/request-password-reset", post(request_password_reset))
        .route("/reset-password", post(reset_password))
        .route("/sign-in/social", post(not_implemented_passkey_social))
        .route("/link-social", post(not_implemented_passkey_social))
        // Compat alias: the passkey client drives generate+verify; a
        // direct assertion POST here lands on the same finish handler.
        .route("/sign-in/passkey", post(verify_authentication))
        .route(
            "/passkey/generate-register-options",
            get(generate_registration_options).post(generate_registration_options),
        )
        .route(
            "/passkey/generate-registration-options",
            get(generate_registration_options).post(generate_registration_options),
        )
        .route(
            "/passkey/generate-authenticate-options",
            get(generate_authentication_options).post(generate_authentication_options),
        )
        .route("/passkey/verify-registration", post(verify_registration))
        .route(
            "/passkey/verify-authentication",
            post(verify_authentication),
        )
        .route("/passkey/list-user-passkeys", get(list_passkeys))
        .route("/passkey/delete-passkey", post(delete_passkey))
        .route("/passkey/update-passkey", post(update_passkey))
        .route("/mobile-passkey/start", post(start_mobile_passkey))
        .route("/mobile-passkey/exchange", post(exchange_mobile_passkey))
        .route("/mobile-passkey", get(mobile_passkey_page))
        .route("/mobile-passkey.css", get(mobile_passkey_css))
        .route("/mobile-passkey.js", get(mobile_passkey_js))
        .route("/scim/v2/{*rest}", get(scim_501).post(scim_501))
        .route("/{*rest}", get(auth_fallthrough).post(auth_fallthrough))
        .with_state(AuthState { store, mailer })
}

async fn not_implemented_passkey_social() -> Result<Response, AuthError> {
    Err(AuthError::not_implemented(
        "Social sign-in",
        "packages/auth/src/index.ts + social.ts",
    ))
}

async fn scim_501() -> Result<Response, AuthError> {
    Err(AuthError::not_implemented(
        "SCIM directory",
        "apps/api/src/auth/directory-route.ts",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    const NOW: i64 = 1_700_000_000;

    fn app(store: AuthStore) -> Router {
        Router::new().nest("/api/auth", auth_router(store))
    }

    fn app_with_mailer(
        store: AuthStore,
        mailer: std::sync::Arc<dyn rakazo_adapters::EmailProvider>,
    ) -> Router {
        Router::new().nest("/api/auth", auth_router_with_mailer(store, mailer))
    }

    async fn body_json(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        serde_json::from_slice(&bytes).expect("body is JSON")
    }

    async fn post_json(router: &Router, path: &str, body: Value) -> Response {
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn post_json_cookie(router: &Router, path: &str, body: Value, cookie: &str) -> Response {
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/json")
                    .header("cookie", cookie)
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn get_cookie(router: &Router, path: &str, cookie: Option<&str>) -> Response {
        let mut builder = Request::builder().method("GET").uri(path);
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        router
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn signup_signin_get_session_signout_flow() {
        let router = app(AuthStore::new_in_memory());

        let sign_up = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "Ada@Example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;
        assert_eq!(sign_up.status(), StatusCode::OK);
        let set_cookie = sign_up
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            set_cookie.starts_with("better-auth.session_token="),
            "session cookie: {set_cookie}"
        );
        let body = body_json(sign_up).await;
        assert_eq!(body["user"]["email"], "ada@example.test", "normalized");
        assert_eq!(body["user"]["name"], "Ada");
        assert_eq!(body["user"]["emailVerified"], false);
        let token = body["token"].as_str().expect("token").to_owned();
        let cookie = format!("better-auth.session_token={token}");

        let session = get_cookie(&router, "/api/auth/get-session", Some(&cookie)).await;
        assert_eq!(session.status(), StatusCode::OK);
        let body = body_json(session).await;
        assert_eq!(body["user"]["email"], "ada@example.test");
        assert!(body["session"]["id"].is_string());
        assert!(
            body["session"].get("token").is_none(),
            "get-session redacts the token (TS withoutSessionTokens)"
        );

        let sign_out = post_json_cookie(&router, "/api/auth/sign-out", json!({}), &cookie).await;
        assert_eq!(sign_out.status(), StatusCode::OK);
        assert_eq!(body_json(sign_out).await, json!({ "success": true }));

        let after = get_cookie(&router, "/api/auth/get-session", Some(&cookie)).await;
        assert_eq!(after.status(), StatusCode::OK);
        assert_eq!(
            body_json(after).await,
            Value::Null,
            "signed-out session is gone"
        );

        // Sign-in still works with the password and opens a fresh session.
        let sign_in = post_json(
            &router,
            "/api/auth/sign-in/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1" }),
        )
        .await;
        assert_eq!(sign_in.status(), StatusCode::OK);
        let token2 = body_json(sign_in).await["token"]
            .as_str()
            .expect("token")
            .to_owned();
        assert_ne!(token, token2);
    }

    #[tokio::test]
    async fn wrong_password_and_unknown_email_look_identical() {
        let router = app(AuthStore::new_in_memory());
        post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;

        let wrong = post_json(
            &router,
            "/api/auth/sign-in/email",
            json!({ "email": "ada@example.test", "password": "wrong horse 99" }),
        )
        .await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(body_json(wrong).await["code"], "INVALID_EMAIL_OR_PASSWORD");

        let unknown = post_json(
            &router,
            "/api/auth/sign-in/email",
            json!({ "email": "nobody@example.test", "password": "correct horse 1" }),
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            body_json(unknown).await["code"],
            "INVALID_EMAIL_OR_PASSWORD"
        );

        let dup = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;
        assert_eq!(dup.status().as_u16(), 422);

        let short = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "bob@example.test", "password": "short", "name": "Bob" }),
        )
        .await;
        assert_eq!(short.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(short).await["code"], "PASSWORD_TOO_SHORT");
    }

    #[tokio::test]
    async fn password_reset_revokes_every_session() {
        let store = AuthStore::new_in_memory();
        let router = app(store.clone());
        let sign_up = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "old password 1", "name": "Ada" }),
        )
        .await;
        let token1 = body_json(sign_up).await["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let sign_in = post_json(
            &router,
            "/api/auth/sign-in/email",
            json!({ "email": "ada@example.test", "password": "old password 1" }),
        )
        .await;
        let token2 = body_json(sign_in).await["token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            store
                .resolve_session_token(&token1, NOW + 60)
                .await
                .unwrap()
                .is_some()
        );

        // Request is generic; the raw token only exists for the email.
        let request = post_json(
            &router,
            "/api/auth/request-password-reset",
            json!({ "email": "ada@example.test", "redirectTo": "http://localhost/reset" }),
        )
        .await;
        assert_eq!(request.status(), StatusCode::OK);
        let reset_token = store
            .request_password_reset("ada@example.test", now_unix())
            .await
            .unwrap()
            .expect("reset token issued");

        let reset = post_json(
            &router,
            "/api/auth/reset-password",
            json!({ "newPassword": "new password 2", "token": reset_token }),
        )
        .await;
        assert_eq!(reset.status(), StatusCode::OK);

        assert!(
            store
                .resolve_session_token(&token1, NOW + 120)
                .await
                .unwrap()
                .is_none(),
            "signup session revoked"
        );
        assert!(
            store
                .resolve_session_token(&token2, NOW + 120)
                .await
                .unwrap()
                .is_none(),
            "signin session revoked"
        );
        assert!(
            store
                .sign_in("ada@example.test", "old password 1", NOW + 120)
                .await
                .is_err(),
            "old password dead"
        );
        assert!(
            store
                .sign_in("ada@example.test", "new password 2", NOW + 120)
                .await
                .is_ok(),
            "new password works"
        );
        // Single use: replaying the token fails.
        assert!(
            store
                .reset_password(&reset_token, "another pw 33", NOW + 130)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn otp_attempt_cap_kills_the_code() {
        let store = AuthStore::new_in_memory();
        let code = store.issue_otp("ada@example.test", NOW).await.unwrap();
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for _ in 0..2 {
            let err = store
                .verify_otp("ada@example.test", wrong, None, NOW)
                .await
                .unwrap_err();
            assert_eq!(err.code, "OTP_INVALID");
        }
        let err = store
            .verify_otp("ada@example.test", wrong, None, NOW)
            .await
            .unwrap_err();
        assert_eq!(
            err.code, "OTP_TOO_MANY_ATTEMPTS",
            "third wrong guess kills it"
        );
        let err = store
            .verify_otp("ada@example.test", &code, None, NOW)
            .await
            .unwrap_err();
        assert_eq!(
            err.code, "OTP_INVALID",
            "correct code is dead after the cap"
        );
    }

    #[tokio::test]
    async fn otp_signin_creates_account_and_is_single_use() {
        let store = AuthStore::new_in_memory();
        let router = app(store.clone());
        let code = store
            .issue_otp("new@example.test", now_unix())
            .await
            .unwrap();

        let verify = post_json(
            &router,
            "/api/auth/sign-in/email-otp",
            json!({ "email": "new@example.test", "otp": code, "name": "New User" }),
        )
        .await;
        assert_eq!(verify.status(), StatusCode::OK);
        let body = body_json(verify).await;
        assert_eq!(body["user"]["email"], "new@example.test");
        assert_eq!(body["user"]["emailVerified"], true);

        let replay = post_json(
            &router,
            "/api/auth/sign-in/email-otp",
            json!({ "email": "new@example.test", "otp": code }),
        )
        .await;
        assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn deferred_surfaces_are_typed_501_and_blocked_paths_404() {
        let router = app(AuthStore::new_in_memory());
        for path in ["/api/auth/sign-in/social", "/api/auth/scim/v2/Users"] {
            let response = post_json(&router, path, json!({})).await;
            assert_eq!(response.status().as_u16(), 501, "{path}");
            let body = body_json(response).await;
            assert_eq!(body["code"], "NOT_IMPLEMENTED", "{path}");
            assert_eq!(body["status"], 501, "{path}");
        }

        let blocked = post_json(&router, "/api/auth/organization/create", json!({})).await;
        assert_eq!(blocked.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(blocked).await,
            json!({ "error": "Not available in version 1" }),
            "mount-parity blocked body (app.ts:838)"
        );
    }

    #[tokio::test]
    async fn otp_flow_runs_through_emulator_mailer() {
        let emulator = rakazo_adapters::EmulatorEmail::new();
        let router = app_with_mailer(
            AuthStore::new_in_memory(),
            std::sync::Arc::new(emulator.clone()),
        );

        let send = post_json(
            &router,
            "/api/auth/email-otp/send-verification-otp",
            json!({ "email": "New@Example.test", "type": "sign-in" }),
        )
        .await;
        assert_eq!(send.status(), StatusCode::OK);
        assert_eq!(body_json(send).await, json!({ "success": true }));

        let sent = emulator.sent();
        assert_eq!(sent.len(), 1, "the OTP left through the mailer");
        assert_eq!(sent[0].to, vec!["new@example.test".to_string()]);
        assert_eq!(sent[0].subject, "Your Rakazo sign-in code");
        let code = sent[0]
            .text
            .lines()
            .find(|line| line.len() == 6 && line.bytes().all(|b| b.is_ascii_digit()))
            .expect("code line in the email body")
            .to_owned();

        // The mailed code drives the real sign-in flow end to end.
        let verify = post_json(
            &router,
            "/api/auth/sign-in/email-otp",
            json!({ "email": "new@example.test", "otp": code, "name": "New User" }),
        )
        .await;
        assert_eq!(verify.status(), StatusCode::OK);
        assert_eq!(body_json(verify).await["user"]["email"], "new@example.test");
    }

    #[tokio::test]
    async fn password_reset_runs_through_emulator_mailer() {
        let emulator = rakazo_adapters::EmulatorEmail::new();
        let store = AuthStore::new_in_memory();
        let router = app_with_mailer(store.clone(), std::sync::Arc::new(emulator.clone()));

        let sign_up = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "old password 1", "name": "Ada" }),
        )
        .await;
        let session_token = body_json(sign_up).await["token"]
            .as_str()
            .unwrap()
            .to_owned();

        let request = post_json(
            &router,
            "/api/auth/request-password-reset",
            json!({ "email": "ada@example.test", "redirectTo": "http://localhost/reset" }),
        )
        .await;
        assert_eq!(request.status(), StatusCode::OK);
        assert_eq!(
            body_json(request).await["message"],
            "If an account exists for this email, a password reset link has been sent."
        );

        let sent = emulator.sent();
        assert_eq!(sent.len(), 1, "the reset token left through the mailer");
        assert_eq!(sent[0].subject, "Reset your Rakazo password");
        let token = sent[0]
            .text
            .split("token=")
            .nth(1)
            .expect("token in the reset link")
            .split_whitespace()
            .next()
            .expect("token value")
            .to_owned();

        let reset = post_json(
            &router,
            "/api/auth/reset-password",
            json!({ "newPassword": "new password 2", "token": token }),
        )
        .await;
        assert_eq!(reset.status(), StatusCode::OK);
        assert!(
            store
                .resolve_session_token(&session_token, now_unix() + 60)
                .await
                .unwrap()
                .is_none(),
            "reset revoked the signup session"
        );
        assert!(
            store
                .sign_in("ada@example.test", "new password 2", now_unix() + 60)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn mailer_failure_keeps_generic_auth_answers() {
        let emulator = rakazo_adapters::EmulatorEmail::new();
        emulator.fail_next_sends(1);
        let router = app_with_mailer(
            AuthStore::new_in_memory(),
            std::sync::Arc::new(emulator.clone()),
        );

        // TS fire-and-forget: a failed send never reaches the client.
        let send = post_json(
            &router,
            "/api/auth/email-otp/send-verification-otp",
            json!({ "email": "ada@example.test", "type": "sign-in" }),
        )
        .await;
        assert_eq!(send.status(), StatusCode::OK);
        assert_eq!(body_json(send).await, json!({ "success": true }));
        assert_eq!(emulator.sent_count(), 0, "the failed send was not recorded");

        let reset = post_json(
            &router,
            "/api/auth/request-password-reset",
            json!({ "email": "nobody@example.test" }),
        )
        .await;
        assert_eq!(reset.status(), StatusCode::OK);
        assert_eq!(
            body_json(reset).await["message"],
            "If an account exists for this email, a password reset link has been sent."
        );
        assert_eq!(emulator.sent_count(), 0, "unknown accounts mail nothing");
    }

    // -- Wave 8: signed session cookies + passkey ceremonies ---------------

    const TEST_SECRET: &str = "test-secret-0123456789abcdef";

    fn b64url_encode(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk.len();
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(ALPHABET[(triple >> 18) as usize & 63] as char);
            out.push(ALPHABET[(triple >> 12) as usize & 63] as char);
            if n > 1 {
                out.push(ALPHABET[(triple >> 6) as usize & 63] as char);
            }
            if n > 2 {
                out.push(ALPHABET[triple as usize & 63] as char);
            }
        }
        out
    }

    fn client_data_b64url(challenge: &str, kind: &str) -> String {
        b64url_encode(
            serde_json::to_string(&json!({
                "type": kind,
                "challenge": challenge,
                "origin": "http://localhost:5173",
                "crossOrigin": false,
            }))
            .unwrap()
            .as_bytes(),
        )
    }

    /// `name=value` pair from a Set-Cookie header (what a jar echoes back).
    fn cookie_pair(set_cookie: &str) -> String {
        set_cookie
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    fn seeded_store() -> AuthStore {
        AuthStore::new_in_memory()
            .with_secret(Some(TEST_SECRET.to_owned()))
            .with_passkey_service(PasskeyService::with_verifier(std::sync::Arc::new(
                rakazo_auth::FakePasskeyVerifier,
            )))
    }

    async fn get_headers(
        router: &Router,
        path: &str,
        cookie: Option<&str>,
        extra: &[(&str, &str)],
    ) -> Response {
        let mut builder = Request::builder().method("GET").uri(path);
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        for (name, value) in extra {
            builder = builder.header(*name, *value);
        }
        router
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn post_json_headers(
        router: &Router,
        path: &str,
        body: Value,
        cookie: Option<&str>,
        extra: &[(&str, &str)],
    ) -> Response {
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        for (name, value) in extra {
            builder = builder.header(*name, *value);
        }
        router
            .clone()
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn signed_session_cookie_round_trips_and_tamper_fails() {
        let router = app(seeded_store());
        let sign_up = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;
        assert_eq!(sign_up.status(), StatusCode::OK);
        let set_auth_token = sign_up
            .headers()
            .get("set-auth-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            sign_up.headers().contains_key("set-auth-token"),
            "bearer after-hook header"
        );
        let set_cookie = sign_up
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let body = body_json(sign_up).await;
        let signed_token = body["token"].as_str().unwrap().to_owned();
        let (raw_token, signature) = signed_token.split_once('.').expect("signed token");
        assert!(!signature.is_empty());
        assert!(
            set_cookie.contains(&format!("better-auth.session_token={signed_token}")),
            "cookie carries the signed value: {set_cookie}"
        );
        assert_eq!(
            set_auth_token, signed_token,
            "set-auth-token mirrors the signed cookie value"
        );

        // Signed cookie resolves.
        let signed_cookie = format!("better-auth.session_token={signed_token}");
        let session = get_cookie(&router, "/api/auth/get-session", Some(&signed_cookie)).await;
        assert_eq!(
            body_json(session).await["user"]["email"],
            "ada@example.test"
        );

        // Legacy raw cookie still resolves (cutover tolerance).
        let raw_cookie = format!("better-auth.session_token={raw_token}");
        let session = get_cookie(&router, "/api/auth/get-session", Some(&raw_cookie)).await;
        assert_eq!(
            body_json(session).await["user"]["email"],
            "ada@example.test"
        );

        // Tampered signature: no session (never the raw prefix).
        let tampered = format!("better-auth.session_token={signed_token}X");
        let session = get_cookie(&router, "/api/auth/get-session", Some(&tampered)).await;
        assert_eq!(body_json(session).await, Value::Null);

        // Signed bearer resolves; raw bearer refuses (requireSignature).
        let bearer = get_headers(
            &router,
            "/api/auth/get-session",
            None,
            &[("authorization", &format!("Bearer {signed_token}"))],
        )
        .await;
        assert_eq!(body_json(bearer).await["user"]["email"], "ada@example.test");
        let bearer_raw = get_headers(
            &router,
            "/api/auth/get-session",
            None,
            &[("authorization", &format!("Bearer {raw_token}"))],
        )
        .await;
        assert_eq!(body_json(bearer_raw).await, Value::Null);
    }

    #[tokio::test]
    async fn passkey_registration_options_and_verify_flow() {
        let router = app(seeded_store());
        let sign_up = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;
        let signed = body_json(sign_up).await["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let session_cookie = format!("better-auth.session_token={signed}");

        // No session -> typed 401.
        let anon = get_cookie(&router, "/api/auth/passkey/generate-register-options", None).await;
        assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(body_json(anon).await["code"], "UNAUTHORIZED");

        // Options: shape + challenge cookie.
        let options_resp = get_cookie(
            &router,
            "/api/auth/passkey/generate-register-options",
            Some(&session_cookie),
        )
        .await;
        assert_eq!(options_resp.status(), StatusCode::OK);
        let challenge_cookie = cookie_pair(
            options_resp
                .headers()
                .get("set-cookie")
                .and_then(|v| v.to_str().ok())
                .unwrap(),
        );
        assert!(
            challenge_cookie.starts_with("better-auth.better-auth-passkey="),
            "{challenge_cookie}"
        );
        let options = body_json(options_resp).await;
        let challenge = options["challenge"].as_str().unwrap().to_owned();
        assert_eq!(options["rp"]["id"], "localhost");
        // TS userName falls back to the account name (query `name` wins).
        assert_eq!(options["user"]["name"], "Ada");
        assert_eq!(options["attestation"], "none");

        // Verify with the fake verifier.
        let both_cookies = format!("{session_cookie}; {challenge_cookie}");
        let registration = json!({
            "id": "cred-1",
            "rawId": "cred-1",
            "type": "public-key",
            "response": {
                "clientDataJSON": client_data_b64url(&challenge, "webauthn.create"),
                "attestationObject": b64url_encode(b"attested"),
                "transports": ["internal"],
            },
        });
        let verify = post_json_cookie(
            &router,
            "/api/auth/passkey/verify-registration",
            json!({ "response": registration, "name": "Laptop" }),
            &both_cookies,
        )
        .await;
        assert_eq!(verify.status(), StatusCode::OK);
        let created = body_json(verify).await;
        assert_eq!(created["credentialID"], "cred-1");
        assert_eq!(created["name"], "Laptop");
        assert_eq!(created["transports"], "internal");

        // Challenge is single-use.
        let replay = post_json_cookie(
            &router,
            "/api/auth/passkey/verify-registration",
            json!({ "response": { "id": "cred-2", "response": { "clientDataJSON": client_data_b64url(&challenge, "webauthn.create") } } }),
            &both_cookies,
        )
        .await;
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(replay).await["code"], "CHALLENGE_NOT_FOUND");

        // List shows the credential; alias spelling also generates.
        let list = get_cookie(
            &router,
            "/api/auth/passkey/list-user-passkeys",
            Some(&session_cookie),
        )
        .await;
        let list = body_json(list).await;
        assert_eq!(list.as_array().unwrap().len(), 1);
        let alias = get_cookie(
            &router,
            "/api/auth/passkey/generate-registration-options",
            Some(&session_cookie),
        )
        .await;
        assert_eq!(alias.status(), StatusCode::OK);
        assert_eq!(
            body_json(alias).await["excludeCredentials"][0]["id"],
            "cred-1"
        );
    }

    #[tokio::test]
    async fn passkey_sign_in_flow_with_mobile_exchange() {
        let store = seeded_store();
        let router = app(store.clone());
        post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;
        // Seed a credential directly, then drive sign-in over HTTP.
        let user_id = store
            .sign_in("ada@example.test", "correct horse 1", NOW)
            .await
            .unwrap()
            .0
            .id;
        let now = now_unix();
        assert!(
            store
                .passkey_service()
                .store()
                .insert_credential(CredentialRecord {
                    id: "passkey_seed".to_owned(),
                    name: Some("Laptop".to_owned()),
                    user_id: user_id.clone(),
                    credential_id: "cred-1".to_owned(),
                    public_key: b"attested".to_vec(),
                    counter: 0,
                    device_type: "singleDevice".to_owned(),
                    backed_up: false,
                    transports: "internal".to_owned(),
                    aaguid: None,
                    created_at_unix: now,
                    updated_at_unix: now,
                    native: None,
                })
        );

        // Mobile start: PKCE pair shape per mobile-passkey.ts.
        let start = post_json(&router, "/api/auth/mobile-passkey/start", json!({})).await;
        assert_eq!(start.status(), StatusCode::OK);
        let start_body = body_json(start).await;
        let verifier = start_body["verifier"].as_str().unwrap().to_owned();
        let url = start_body["url"].as_str().unwrap().to_owned();
        assert!(
            url.starts_with("http://localhost:5173/api/auth/mobile-passkey?challenge="),
            "{url}"
        );
        let mobile_challenge = rakazo_auth::mobile_challenge_of(&verifier);

        let assertion_for = |challenge: &str| {
            json!({ "response": {
                "id": "cred-1",
                "rawId": "cred-1",
                "type": "public-key",
                "response": {
                    "clientDataJSON": client_data_b64url(challenge, "webauthn.get"),
                    "authenticatorData": b64url_encode(b"auth-data"),
                    "signature": b64url_encode(b"sig"),
                },
            }})
        };

        // Discoverable options (no session): no allowCredentials.
        let options_resp = get_cookie(
            &router,
            "/api/auth/passkey/generate-authenticate-options",
            None,
        )
        .await;
        assert_eq!(options_resp.status(), StatusCode::OK);
        let challenge_cookie = cookie_pair(
            options_resp
                .headers()
                .get("set-cookie")
                .and_then(|v| v.to_str().ok())
                .unwrap(),
        );
        let options = body_json(options_resp).await;
        assert!(options.get("allowCredentials").is_none());
        let challenge = options["challenge"].as_str().unwrap().to_owned();

        // Verify with the mobile challenge header -> code minted.
        let verify = post_json_headers(
            &router,
            "/api/auth/passkey/verify-authentication",
            assertion_for(&challenge),
            Some(&challenge_cookie),
            &[("x-mobile-passkey-challenge", &mobile_challenge)],
        )
        .await;
        assert_eq!(verify.status(), StatusCode::OK);
        let code = verify
            .headers()
            .get("x-mobile-passkey-code")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let signed_session = body_json(verify).await["session"]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            signed_session.contains('.'),
            "signed session token: {signed_session}"
        );
        assert_eq!(
            store
                .passkey_service()
                .store()
                .get_by_credential_id("cred-1")
                .unwrap()
                .counter,
            1,
            "counter bumped by the fake verifier outcome"
        );

        // Exchange: correct verifier returns the signed token, once.
        let exchange = post_json(
            &router,
            "/api/auth/mobile-passkey/exchange",
            json!({ "code": code, "verifier": verifier }),
        )
        .await;
        assert_eq!(exchange.status(), StatusCode::OK);
        assert_eq!(body_json(exchange).await["token"], signed_session);
        let replay = post_json(
            &router,
            "/api/auth/mobile-passkey/exchange",
            json!({ "code": code, "verifier": verifier }),
        )
        .await;
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(replay).await["code"], "INVALID_SIGN_IN_CODE");

        // A wrong verifier spends the code (consume-first semantics).
        let options_resp = get_cookie(
            &router,
            "/api/auth/passkey/generate-authenticate-options",
            None,
        )
        .await;
        let challenge_cookie2 = cookie_pair(
            options_resp
                .headers()
                .get("set-cookie")
                .and_then(|v| v.to_str().ok())
                .unwrap(),
        );
        let challenge2 = body_json(options_resp).await["challenge"]
            .as_str()
            .unwrap()
            .to_owned();
        let verify2 = post_json_headers(
            &router,
            "/api/auth/passkey/verify-authentication",
            assertion_for(&challenge2),
            Some(&challenge_cookie2),
            &[("x-mobile-passkey-challenge", &mobile_challenge)],
        )
        .await;
        let code2 = verify2
            .headers()
            .get("x-mobile-passkey-code")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let wrong = post_json(
            &router,
            "/api/auth/mobile-passkey/exchange",
            json!({ "code": code2, "verifier": "wrong-verifier-value" }),
        )
        .await;
        assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
        let spent = post_json(
            &router,
            "/api/auth/mobile-passkey/exchange",
            json!({ "code": code2, "verifier": verifier }),
        )
        .await;
        assert_eq!(
            spent.status(),
            StatusCode::BAD_REQUEST,
            "code spent by wrong verifier"
        );
    }

    #[tokio::test]
    async fn passkey_guards_and_mobile_page() {
        // Disabled RP (TS mounts no plugin): generate answers typed 404.
        let disabled = AuthStore::new_in_memory()
            .with_secret(Some(TEST_SECRET.to_owned()))
            .with_passkey_service(PasskeyService::disabled());
        let router = app(disabled);
        let response = get_cookie(
            &router,
            "/api/auth/passkey/generate-authenticate-options",
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // Hand-rolled verifier (no real attestation): options generate,
        // unknown credentials still answer PASSKEY_NOT_FOUND first.
        let store = AuthStore::new_in_memory()
            .with_secret(Some(TEST_SECRET.to_owned()))
            .with_passkey_service(PasskeyService::with_verifier(std::sync::Arc::new(
                rakazo_auth::HandRolledOptionsVerifier,
            )));
        let router = app(store);
        let options_resp = get_cookie(
            &router,
            "/api/auth/passkey/generate-authenticate-options",
            None,
        )
        .await;
        assert_eq!(options_resp.status(), StatusCode::OK);
        let cookie = cookie_pair(
            options_resp
                .headers()
                .get("set-cookie")
                .and_then(|v| v.to_str().ok())
                .unwrap(),
        );
        let challenge = body_json(options_resp).await["challenge"]
            .as_str()
            .unwrap()
            .to_owned();
        let verify = post_json_cookie(
            &router,
            "/api/auth/passkey/verify-authentication",
            json!({ "response": { "id": "cred-x", "response": { "clientDataJSON": client_data_b64url(&challenge, "webauthn.get") } } }),
            &cookie,
        )
        .await;
        assert_eq!(verify.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(body_json(verify).await["code"], "PASSKEY_NOT_FOUND");

        // Mobile page challenge validation.
        let bad = get_cookie(&router, "/api/auth/mobile-passkey", None).await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let good_challenge = rakazo_auth::mobile_challenge_of("some-verifier");
        let page = get_cookie(
            &router,
            &format!("/api/auth/mobile-passkey?challenge={good_challenge}"),
            None,
        )
        .await;
        assert_eq!(page.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(page.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("Sign in to Rakazo"));
    }
}
