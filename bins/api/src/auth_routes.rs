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
//! Deferred, typed 501 (Wave 8): passkey (`packages/auth/src/passkey.ts`,
//! `mobile-passkey.ts`), social sign-in (`socialProviders` google/apple in
//! index.ts), SCIM directory (`apps/api/src/auth/directory-route.ts`).
//! Blocked organization/api-key paths keep the mount's 404 shape.
//!
//! TODO(wave-8): Postgres twin of `AuthStore` over the Better Auth
//! user/session/account/verification tables (this module's store methods
//! are the seam); email delivery for OTP/reset codes (TS sends via
//! `env.email`, fire-and-forget); signed session cookies (TS signs the
//! cookie value with the auth secret — `withSignedSessionToken` — here the
//! raw token is the cookie value and `auth_guard` accepts it as presented);
//! signup allowlist/policy hook (`admission` in index.ts); session-create
//! bootstrap hook (first space auto-create, `apps/api/src/auth/
//! session-hooks.ts`); rate limits (`authRateLimitOptions`).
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
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use rakazo_auth::{
    MAX_PASSWORD_LENGTH, MIN_PASSWORD_LENGTH, StoredOtp, generate_otp, generate_session_token,
    hash_password, hash_session_token, otp_is_expired, verify_password,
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

    /// Wave-8 deferred surface (passkey/social/SCIM).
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

/// Cloneable handle over one in-memory auth database.
#[derive(Clone)]
pub struct AuthStore {
    inner: Arc<Mutex<Inner>>,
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
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("auth store poisoned")
    }

    /// Create the user and its first session (open sign-up gets a session
    /// at once, TS `emailVerification.sendOnSignUp` comment).
    pub fn sign_up(
        &self,
        email: &str,
        password: &str,
        name: Option<&str>,
        now_unix: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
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
    pub fn sign_in(
        &self,
        email: &str,
        password: &str,
        now_unix: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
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
    /// hash (`storeOTP: "hashed"`). Email sending is the Wave-8 TODO.
    pub fn issue_otp(&self, email: &str, now_unix: i64) -> AuthResult<String> {
        let email = normalize_email(email)?;
        let code = generate_otp().map_err(|e| AuthError::internal(e.to_string()))?;
        let row = StoredOtp::new(&format!("{OTP_IDENTIFIER_PREFIX}{email}"), &code, now_unix);
        self.lock().otps.insert(email, row);
        Ok(code)
    }

    /// Verify a sign-in code: single-use, 3 wrong guesses kill it
    /// (`allowedAttempts: 3`). Creates the account when the email is new
    /// (the web client passes `name` for exactly that case).
    pub fn verify_otp(
        &self,
        email: &str,
        code: &str,
        name: Option<&str>,
        now_unix: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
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
    pub fn request_password_reset(&self, email: &str, now_unix: i64) -> AuthResult<Option<String>> {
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
    pub fn reset_password(&self, token: &str, new_password: &str, now_unix: i64) -> AuthResult<()> {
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
    pub fn resolve_session_token(
        &self,
        token: &str,
        now_unix: i64,
    ) -> Option<(UserRecord, SessionRecord)> {
        let hash = hash_session_token(token);
        let mut inner = self.lock();
        let session = inner.sessions_by_hash.get(&hash)?.clone();
        if now_unix >= session.expires_at_unix {
            inner.sessions_by_hash.remove(&hash);
            return None;
        }
        let email = inner.users_by_id.get(&session.user_id)?;
        let user = inner.users_by_email.get(email)?.clone();
        Some((user, session))
    }

    /// End the presented session, if it exists. Signing out twice is fine.
    pub fn sign_out(&self, token: &str) {
        self.lock()
            .sessions_by_hash
            .remove(&hash_session_token(token));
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

fn signed_in_response(user: UserRecord, token: String) -> Response {
    let mut response = Json(SignInResponse {
        token: token.clone(),
        user: user_dto(&user),
    })
    .into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&session_cookie_value(&token)) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

fn presented_token(headers: &HeaderMap) -> Option<String> {
    RequestAuthShape::from_headers(headers)
        .presented_credential()
        .map(|c| c.token().to_owned())
}

async fn sign_up(
    State(store): State<AuthStore>,
    Json(body): Json<SignUpEmailRequest>,
) -> Result<Response, AuthError> {
    let (user, token, _session) = store.sign_up(
        &body.email,
        &body.password,
        body.name.as_deref(),
        now_unix(),
    )?;
    Ok(signed_in_response(user, token))
}

async fn sign_in(
    State(store): State<AuthStore>,
    Json(body): Json<SignInEmailRequest>,
) -> Result<Response, AuthError> {
    let (user, token, _session) = store.sign_in(&body.email, &body.password, now_unix())?;
    Ok(signed_in_response(user, token))
}

async fn sign_out(
    State(store): State<AuthStore>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    if let Some(token) = presented_token(&headers) {
        store.sign_out(&token);
    }
    let mut response = Json(SuccessResponse { success: true }).into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&clear_cookie_value()) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    Ok(response)
}

async fn get_session(
    State(store): State<AuthStore>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let Some(token) = presented_token(&headers) else {
        return Ok(Json(serde_json::Value::Null).into_response());
    };
    match store.resolve_session_token(&token, now_unix()) {
        Some((user, session)) => Ok(Json(GetSessionResponse {
            session: session_dto(&session),
            user: user_dto(&user),
        })
        .into_response()),
        None => Ok(Json(serde_json::Value::Null).into_response()),
    }
}

async fn send_verification_otp(
    State(store): State<AuthStore>,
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
    // The raw code goes to the mailbox here in TS; delivery is Wave-8.
    let _code = store.issue_otp(&body.email, now_unix())?;
    Ok(Json(SuccessResponse { success: true }).into_response())
}

async fn sign_in_email_otp(
    State(store): State<AuthStore>,
    Json(body): Json<SignInEmailOtpRequest>,
) -> Result<Response, AuthError> {
    let (user, token, _session) =
        store.verify_otp(&body.email, &body.otp, body.name.as_deref(), now_unix())?;
    Ok(signed_in_response(user, token))
}

async fn request_password_reset(
    State(store): State<AuthStore>,
    Json(body): Json<RequestPasswordResetRequest>,
) -> Result<Response, AuthError> {
    // Generic answer whether or not the account exists; the token only
    // ever leaves by email (Wave-8 delivery).
    let _ = body.redirect_to.as_deref();
    let _token = store.request_password_reset(&body.email, now_unix())?;
    Ok(Json(StatusResponse {
        status: true,
        message: "If an account exists for this email, a password reset link has been sent."
            .to_owned(),
    })
    .into_response())
}

async fn reset_password(
    State(store): State<AuthStore>,
    Json(body): Json<ResetPasswordRequest>,
) -> Result<Response, AuthError> {
    store.reset_password(&body.token, &body.new_password, now_unix())?;
    Ok(Json(StatusResponse {
        status: true,
        message: "Password updated successfully".to_owned(),
    })
    .into_response())
}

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
        .route("/sign-in/passkey", post(not_implemented_passkey_social))
        .route("/passkey/{*rest}", get(passkey_501).post(passkey_501))
        .route(
            "/mobile-passkey/{*rest}",
            get(passkey_501).post(passkey_501),
        )
        .route("/scim/v2/{*rest}", get(scim_501).post(scim_501))
        .route("/{*rest}", get(auth_fallthrough).post(auth_fallthrough))
        .with_state(store)
}

async fn not_implemented_passkey_social() -> Result<Response, AuthError> {
    Err(AuthError::not_implemented(
        "Passkey/social sign-in",
        "packages/auth/src/index.ts + passkey.ts + social.ts",
    ))
}

async fn passkey_501() -> Result<Response, AuthError> {
    Err(AuthError::not_implemented(
        "Passkey sign-in",
        "packages/auth/src/passkey.ts + mobile-passkey.ts",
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
        assert!(store.resolve_session_token(&token1, NOW + 60).is_some());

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
            store.resolve_session_token(&token1, NOW + 120).is_none(),
            "signup session revoked"
        );
        assert!(
            store.resolve_session_token(&token2, NOW + 120).is_none(),
            "signin session revoked"
        );
        assert!(
            store
                .sign_in("ada@example.test", "old password 1", NOW + 120)
                .is_err(),
            "old password dead"
        );
        assert!(
            store
                .sign_in("ada@example.test", "new password 2", NOW + 120)
                .is_ok(),
            "new password works"
        );
        // Single use: replaying the token fails.
        assert!(
            store
                .reset_password(&reset_token, "another pw 33", NOW + 130)
                .is_err()
        );
    }

    #[test]
    fn otp_attempt_cap_kills_the_code() {
        let store = AuthStore::new_in_memory();
        let code = store.issue_otp("ada@example.test", NOW).unwrap();
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for _ in 0..2 {
            let err = store
                .verify_otp("ada@example.test", wrong, None, NOW)
                .unwrap_err();
            assert_eq!(err.code, "OTP_INVALID");
        }
        let err = store
            .verify_otp("ada@example.test", wrong, None, NOW)
            .unwrap_err();
        assert_eq!(
            err.code, "OTP_TOO_MANY_ATTEMPTS",
            "third wrong guess kills it"
        );
        let err = store
            .verify_otp("ada@example.test", &code, None, NOW)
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
        let code = store.issue_otp("new@example.test", now_unix()).unwrap();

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
        for path in [
            "/api/auth/sign-in/social",
            "/api/auth/passkey/generate-authenticate-options",
            "/api/auth/scim/v2/Users",
        ] {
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
}
