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
//! `passkey-real` feature (enabled by this binary); production wiring
//! that cannot build a real verifier stays disabled (404) instead of
//! generating options it cannot finish, and a credential with no
//! usable native key fails verification with the Better Auth error
//! (`AUTHENTICATION_FAILED`), never 501. Tests inject
//! `FakePasskeyVerifier` for ceremony plumbing.
//! Social sign-in + SCIM directory (wave social-scim): google/apple
//! (+ deployment OIDC) initiation, callback verification (RS256/JWKS
//! behind the `SocialGateway` seam), account linking/creation per
//! `validateUserInfo`, and SCIM user provisioning when
//! `SCIM_BEARER_TOKEN` is set. Unconfigured providers answer Better
//! Auth's `PROVIDER_NOT_FOUND` 404; unconfigured SCIM falls through
//! to the mount 404 (directory unmounted in TS). Blocked
//! organization/api-key paths keep the mount's 404 shape.
//!
//! Identity confirmation + OAuth token sealing: `/confirm-identity`,
//! `/request-identity-code` and `/account-security` port
//! identity-confirmation.ts/account-security.ts over `verification`
//! rows (`identity-confirmed-*`, `oidc-reauth-*`, `identity-code-*`,
//! `identity-attempt-*`); a fresh OIDC reauth callback mints the
//! `oidc-reauth-*` proof for the new session (index.ts session-after
//! hook, oidc.ts `auth_time` freshness). OAuth access/refresh/ID
//! tokens seal at rest under the `rkz1` content cipher when a data
//! key is configured (`ENCRYPTION_KEY`, else `BETTER_AUTH_SECRET`,
//! else plaintext — the TS key-absent shape), and open on every
//! `AuthStore` read path.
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
//! TODO(wave-8+): session-create bootstrap hook (first space auto-create,
//! `apps/api/src/auth/session-hooks.ts`); encrypted-at-rest mobile codes.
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
    body::Bytes,
    extract::{Form, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use rakazo_adapters::{
    ConsoleEmailProvider, EmailProviderConfig, SharedMailer, TransactionalEmail,
    configured_email_provider, email_emulator_from_env,
};
use rakazo_auth::{
    APPLE_AUTHORIZE_URL, APPLE_CLIENT_SECRET_LIFETIME_SECONDS, APPLE_JWKS_URL, APPLE_TOKEN_URL,
    AppleProviderConfig, CHALLENGE_EXPIRES_IN_SECONDS, Ceremony, CredentialRecord, DataKey,
    DirectoryAccountChange, GOOGLE_AUTHORIZE_URL, GOOGLE_JWKS_URL, GOOGLE_TOKEN_URL,
    IDENTITY_CODE_ATTEMPTS, IDENTITY_CODE_EXPIRES_MS, IDENTITY_CONFIRMATION_MS,
    IDENTITY_PASSWORD_FAILURES, IDENTITY_PASSWORD_LOCKOUT_MS, MAX_PASSWORD_LENGTH,
    MIN_PASSWORD_LENGTH, MOBILE_CHALLENGE_HEADER, MOBILE_CODE_EXPIRES_IN_SECONDS,
    MOBILE_CODE_HEADER, PASSKEY_CHALLENGE_COOKIE, PASSKEY_CHALLENGE_COOKIE_NAMES, PasskeyError,
    PasskeyService, ResolveUserOutcome, SocialAuthConfig, StoredAppleUser, StoredChallenge,
    StoredOtp, apple_user_info, display_name, generate_otp, generate_session_token,
    google_email_verified, hash_identity_code, hash_session_token,
    identity_attempt_key, identity_code_hash_matches, identity_code_key, identity_code_value,
    identity_confirmation_key, is_builtin_authorization_url, is_current_oidc_account,
    is_messaging_email, is_mobile_challenge, is_ts_ciphertext, mobile_challenge_matches,
    mobile_challenge_of, oauth_token_key_from_env, oidc_account_subject, oidc_auth_time_fresh,
    oidc_email_verified, oidc_from_env_vars, oidc_proof_expiry_ms, oidc_proof_key,
    open_oauth_tokens_with_ts_secret, open_ts_oauth_token, otp_is_expired, parse_eq_filter,
    parse_identity_code_value, parse_scim_active, pkce_s256_challenge, proof_is_current,
    public_sign_in_providers, random_b64url_token, raw_token_from_cookie, reconcile_plan,
    resolve_user_action, seal_oauth_tokens, seal_ts_oauth_token, sign_apple_client_secret,
    sign_or_raw, social_from_env_vars, strict_true, ts_oauth_secret_from_env, verify_password,
    verify_signed_value,
};
use rakazo_auth::{OidcConfig, check_user_data};
use serde::{Deserialize, Serialize};

use crate::{
    app::set_database_retry_after,
    auth_guard::{AuthGuardError, RequestAuthShape, SESSION_COOKIE_NAMES},
    auth_rate_limit::{AuthRateLimits, AuthRouteError, MailKind},
};

#[path = "auth_mounts.rs"]
mod mounts;
use mounts::auth_router_with_queue;

#[path = "auth_account_deletion.rs"]
mod account_deletion_handlers;
pub use account_deletion_handlers::{DeletesAccount, PgAccountDeleter};

#[path = "auth_mail.rs"]
mod mail;

pub use mail::AuthMailQueue;

#[path = "auth_registration.rs"]
mod registration;

#[path = "auth_redirects.rs"]
mod redirects;
use redirects::{AuthRedirects, RESET_PASSWORD_PATH, password_reset_url};

#[path = "auth_password_registration.rs"]
mod password_registration;

#[path = "auth_social_registration.rs"]
mod social_registration;

pub(crate) use social_registration::{
    SocialAdmission, admit_existing_social, refresh_oidc_email, validate_social_link,
};

pub(crate) use password_registration::{
    EmailVerification, PasswordRegistration, PasswordSignIn, VerificationBrowser, check_password,
    new_password_hash, password_user,
};
pub(crate) use registration::{AdmittedEmail, SignupPolicy};
use registration::{DirectoryAccess, DirectoryAuthError};

/// Validate registration settings before the API starts listening.
pub fn validate_registration_config() -> Result<(), &'static str> {
    SignupPolicy::validate_startup(|name| std::env::var(name))
}

/// Session cookie name (Better Auth default; TS accepts the `__Secure-`
/// prefixed twin too — see `auth_guard::SESSION_COOKIE_NAMES`).
pub const SESSION_COOKIE: &str = SESSION_COOKIE_NAMES[0];

const SESSION_ID_RANDOM_LENGTH: usize = 16;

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
    const INVALID_CREDENTIALS_CODE: &str = "INVALID_EMAIL_OR_PASSWORD";
    const ACCOUNT_DEACTIVATED_CODE: &str = "ACCOUNT_DEACTIVATED";

    pub(crate) fn new(code: &'static str, message: impl Into<String>, status: u16) -> Self {
        Self {
            code,
            message: message.into(),
            status,
        }
    }

    pub(crate) fn unavailable() -> Self {
        let error = AuthGuardError::StorageUnavailable;
        Self::new(error.code(), error.message(), error.status().as_u16())
    }

    /// Generic credential failure: unknown email and wrong password answer
    /// identically so the route does not enumerate accounts.
    pub fn invalid_email_or_password() -> Self {
        Self::new(
            Self::INVALID_CREDENTIALS_CODE,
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
        Self::new("INVALID_OTP", "Invalid OTP", 400)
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

    /// Better Auth unconfigured-provider answer (`PROVIDER_NOT_FOUND`,
    /// "Provider not found", 404; better-auth 1.7.30 sign-in.ts).
    pub fn provider_not_found() -> Self {
        Self::new("PROVIDER_NOT_FOUND", "Provider not found", 404)
    }

    /// Rakazo hook: direct id-token sign-in for google/apple is refused
    /// (index.ts:613-618).
    pub fn browser_sign_in_required() -> Self {
        Self::new("FORBIDDEN", "Browser sign-in required", 403)
    }

    /// TS identity-confirmation `invalidPassword()` (:77-78).
    pub fn invalid_password() -> Self {
        Self::new("INVALID_PASSWORD", "Invalid password", 400)
    }

    /// TS identity-confirmation `expiredCode()` (:79-80): missing,
    /// consumed, expired or foreign-session email codes.
    pub fn identity_code_expired() -> Self {
        Self::new("OTP_EXPIRED", "Request a new code", 400)
    }

    /// TS identity-confirmation wrong-code answer (:161).
    pub fn identity_code_invalid() -> Self {
        Self::new("INVALID_OTP", "Invalid code", 400)
    }

    /// TS identity-confirmation exhausted-code answer (:151-154).
    pub fn identity_code_too_many_attempts() -> Self {
        Self::new("TOO_MANY_ATTEMPTS", "Request a new code", 400)
    }

    /// TS identity-confirmation password lockout (:129-132).
    pub fn identity_too_many_requests() -> Self {
        Self::new(
            "TOO_MANY_REQUESTS",
            "Too many attempts. Try again later.",
            429,
        )
    }

    /// TS `/request-identity-code` unavailable guard (:100-103).
    pub fn email_code_unavailable() -> Self {
        Self::new(
            "EMAIL_CODE_UNAVAILABLE",
            "Email codes are not available",
            400,
        )
    }

    /// TS `/request-account-deletion` unavailable guard
    /// (account-security.ts:63-76): no mail delivery, or the
    /// account has a password.
    pub fn email_deletion_unavailable() -> Self {
        Self::new(
            "EMAIL_DELETION_UNAVAILABLE",
            "Email deletion is not available",
            400,
        )
    }

    /// R6: an unknown, expired, used or foreign deletion token.
    pub fn invalid_deletion_token() -> Self {
        Self::new("INVALID_TOKEN", "Invalid token", 404)
    }

    /// R7: no password, no token, and no fresh provider proof.
    pub fn reauthentication_required() -> Self {
        Self::new(
            "REAUTHENTICATION_REQUIRED",
            "Sign in again or use an email code to delete your account",
            403,
        )
    }

    pub fn forbidden_plain() -> Self {
        Self::new("FORBIDDEN", "Forbidden", 403)
    }

    /// OIDC discovery unavailable (oidc.ts `unavailable()`).
    pub fn sso_unavailable() -> Self {
        Self::new(
            "SSO_UNAVAILABLE",
            "SSO is temporarily unavailable. Try again.",
            503,
        )
    }

    /// Session-create hook for directory-deactivated accounts
    /// (index.ts session hook `ACCOUNT_DEACTIVATED`).
    pub fn account_deactivated() -> Self {
        Self::new(Self::ACCOUNT_DEACTIVATED_CODE, "This account is deactivated", 403)
    }

    pub fn registration_closed() -> Self {
        Self::new("REGISTRATION_CLOSED", "Registration is closed", 400)
    }

    pub fn email_not_allowed() -> Self {
        Self::new("EMAIL_NOT_ALLOWED", "Email is not allowed to register", 400)
    }

    pub(crate) fn oauth_account_already_linked() -> Self {
        Self::new(
            "ACCOUNT_ALREADY_LINKED",
            "The provider account is already linked",
            409,
        )
    }

    pub fn email_verification_required() -> Self {
        Self::new(
            "EMAIL_VERIFICATION_REQUIRED",
            "Email verification required",
            403,
        )
    }

    /// TS `isUnusedEmailCodePath` block: Better Auth `APIError("NOT_FOUND")`
    /// before the handler (index.ts:693).
    pub fn route_not_found() -> Self {
        Self::new("NOT_FOUND", "Not found", 404)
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
        let mut response = (status, Json(body)).into_response();
        if status == StatusCode::SERVICE_UNAVAILABLE {
            set_database_retry_after(response.headers_mut());
        }
        response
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
    pub image: Option<String>,
    /// Directory deactivation stamp (TS `deactivatedAt` additional
    /// field, directory.ts `DEACTIVATED_AT_FIELD`); `None` is active.
    pub deactivated_at_unix: Option<i64>,
    pub created_at_unix: i64,
    pub updated_at_unix: i64,
}

impl UserRecord {
    pub fn is_deactivated(&self) -> bool {
        self.deactivated_at_unix.is_some()
    }
}

/// One linked OAuth provider account (Better Auth `account` row for
/// google/apple/oidc). Records handed to and returned from
/// [`AuthStore`] carry plaintext tokens; the stored form seals them
/// under the configured data key (`rkz1`, TS `encryptOAuthTokens` +
/// `sealIdToken`).
#[derive(Debug, Clone)]
pub struct OauthAccountRecord {
    pub provider_id: String,
    pub account_id: String,
    pub user_id: String,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub scope: Option<String>,
    pub created_at_unix: i64,
    pub updated_at_unix: i64,
}

/// SCIM user projection (TS `ScimUser` row, directory provisioning).
#[derive(Debug, Clone)]
pub struct ScimUserRecord {
    pub id: String,
    pub user_id: String,
    pub external_id: Option<String>,
    pub user_name: String,
    pub primary_email: String,
    pub display_name: String,
    pub given_name: Option<String>,
    pub family_name: Option<String>,
    pub active: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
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
    email: String,
    expires_at_unix: i64,
}

/// One generic `verification` row (identity proofs/codes/attempts,
/// TS `internalAdapter` verification values) as the store carries it.
#[derive(Debug, Clone)]
pub struct VerificationRecord {
    pub value: String,
    pub expires_at_ms: i64,
}

#[derive(Default)]
struct Inner {
    users_by_email: HashMap<String, UserRecord>,
    users_by_id: HashMap<String, String>,
    sessions_by_hash: HashMap<String, SessionRecord>,
    otps: HashMap<String, StoredOtp>,
    reset_by_hash: HashMap<String, ResetRecord>,
    verifications: HashMap<String, VerificationRecord>,
    oauth_accounts: HashMap<(String, String), OauthAccountRecord>,
    scim_users: HashMap<String, ScimUserRecord>,
    scim_by_external: HashMap<String, String>,
    scim_tombstones: HashMap<String, String>,
    scim_subjects: HashMap<String, Option<String>>,
    directory_signed_in: std::collections::HashSet<String>,
    api_keys: Vec<rakazo_auth::api_keys::StoredApiKey>,
}

impl Inner {
    fn insert_scim_user(&mut self, record: ScimUserRecord) -> AuthResult<()> {
        if let Some(external_id) = &record.external_id {
            let key = scim_external_key(external_id);
            if self.scim_by_external.contains_key(&key) {
                return Err(AuthError::new(
                    "CONFLICT",
                    "A SCIM user with this externalId already exists",
                    409,
                ));
            }
            self.scim_tombstones.remove(&key);
            self.scim_by_external.insert(key, record.id.clone());
        }
        self.scim_subjects
            .insert(record.user_id.clone(), Some(record.id.clone()));
        self.scim_users.insert(record.id.clone(), record);
        Ok(())
    }

    fn user_by_id(&self, user_id: &str) -> Option<&UserRecord> {
        self.users_by_id
            .get(user_id)
            .and_then(|email| self.users_by_email.get(email))
    }

    fn insert_session(&mut self, session: &SessionRecord) {
        if self.scim_subjects.get(&session.user_id).is_some_and(Option::is_some) {
            self.directory_signed_in.insert(session.user_id.clone());
        }
        self.sessions_by_hash
            .insert(session.token_hash.clone(), session.clone());
    }

    fn revoke_user_sessions(&mut self, user_id: &str) {
        self.sessions_by_hash
            .retain(|_, session| session.user_id != user_id);
    }

    fn insert_user(&mut self, user: &UserRecord) {
        self.users_by_id.insert(user.id.clone(), user.email.clone());
        self.users_by_email.insert(user.email.clone(), user.clone());
    }
}

pub(crate) fn otp_user(email: AdmittedEmail, name: Option<&str>, now_unix: i64) -> UserRecord {
    let email = email.into_string();
    UserRecord {
        id: new_id("user"),
        name: name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| email.split('@').next().unwrap_or("User"))
            .to_owned(),
        email,
        password_hash: None,
        email_verified: true,
        image: None,
        deactivated_at_unix: None,
        created_at_unix: now_unix,
        updated_at_unix: now_unix,
    }
}

/// User data for a provider registration, built only from an admitted email.
pub(crate) struct ExternalUser(UserRecord);

impl ExternalUser {
    pub(crate) fn into_record(self) -> UserRecord {
        self.0
    }
}

fn external_user(
    email: AdmittedEmail,
    name: String,
    image: Option<String>,
    email_verified: bool,
    now: i64,
) -> ExternalUser {
    let email = email.into_string();
    let name = if name.is_empty() {
        email.split('@').next().unwrap_or("User").to_owned()
    } else {
        name
    };
    ExternalUser(UserRecord {
        id: new_id("user"),
        email,
        name,
        password_hash: None,
        email_verified,
        image,
        deactivated_at_unix: None,
        created_at_unix: now,
        updated_at_unix: now,
    })
}

/// One in-flight OAuth authorization request (Better Auth state +
/// rakazo `identity-callback-*` marker, consumed at callback).
#[derive(Debug, Clone)]
pub struct PendingOAuth {
    pub provider_id: String,
    pub code_verifier: String,
    pub nonce: Option<String>,
    pub callback_url: String,
    pub error_url: Option<String>,
    pub new_user_url: Option<String>,
    pub link_user_id: Option<String>,
    pub link_session_id: Option<String>,
    pub reauth_user_id: Option<String>,
    /// Raw token of the session that started reauth
    /// (TS `reauthSessionToken` server context).
    pub reauth_session_token: Option<String>,
    /// Current OIDC account ids at initiation
    /// (TS `reauthAccountIds` server context).
    pub reauth_account_ids: Vec<String>,
    pub reauth_started_at_unix: Option<i64>,
    pub expires_at_unix: i64,
}

/// Provider endpoint triple (prod defaults in `rakazo_auth` social
/// constants; tests point these at a local fake provider server).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEndpoints {
    pub authorize_url: String,
    pub token_url: String,
    pub jwks_url: String,
}

/// A provider ready for initiation/exchange (config + endpoints).
#[derive(Clone)]
pub struct ResolvedProvider {
    pub id: String,
    pub name: String,
    pub client_id: String,
    /// Static client secret (google/oidc); `None` for Apple, whose
    /// secret is a signed JWT minted per exchange.
    pub client_secret: Option<String>,
    pub apple: Option<AppleProviderConfig>,
    pub authorize_url: String,
    pub token_url: String,
    pub jwks_url: String,
    pub issuers: Vec<String>,
    pub audience: String,
    pub scopes: Vec<String>,
    /// OIDC fallback `email_verified` claim name (oidc.ts).
    pub email_verified_claim: Option<String>,
}

/// Tokens from a provider code exchange (Better Auth `OAuth2Tokens`).
#[derive(Debug, Clone, Default)]
pub struct OAuthTokens {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub scope: Option<String>,
}

/// Provider HTTP seam: code exchange, JWKS fetch, OIDC discovery.
/// Production uses [`ReqwestSocialGateway`]; tests inject fakes or
/// point the reqwest gateway at a local fake provider server.
#[async_trait::async_trait]
pub trait SocialGateway: Send + Sync {
    async fn exchange_code(
        &self,
        provider: &ResolvedProvider,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
        now_unix: i64,
    ) -> Result<OAuthTokens, String>;
    async fn fetch_jwks(
        &self,
        provider: &ResolvedProvider,
    ) -> Result<Vec<serde_json::Value>, String>;
    async fn fetch_discovery(&self, issuer: &str) -> Result<serde_json::Value, String>;
}

/// Reqwest-backed [`SocialGateway`] (8 s timeout like TS OIDC
/// discovery; redirects refused like `fetchRefusingRedirects`).
pub struct ReqwestSocialGateway {
    client: reqwest::Client,
}

impl Default for ReqwestSocialGateway {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestSocialGateway {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self { client }
    }
}

#[async_trait::async_trait]
impl SocialGateway for ReqwestSocialGateway {
    async fn exchange_code(
        &self,
        provider: &ResolvedProvider,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
        now_unix: i64,
    ) -> Result<OAuthTokens, String> {
        let client_secret = if let Some(apple) = &provider.apple {
            sign_apple_client_secret(apple, now_unix, APPLE_CLIENT_SECRET_LIFETIME_SECONDS)?
        } else {
            provider.client_secret.clone().unwrap_or_default()
        };
        let form = [
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", redirect_uri.to_string()),
            ("code_verifier", code_verifier.to_string()),
            ("client_id", provider.client_id.clone()),
            ("client_secret", client_secret),
        ];
        let encoded = form
            .iter()
            .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let response = self
            .client
            .post(&provider.token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(encoded)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("token endpoint status {}", response.status()));
        }
        let body: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
        Ok(OAuthTokens {
            access_token: body
                .get("access_token")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            refresh_token: body
                .get("refresh_token")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            id_token: body
                .get("id_token")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            scope: body
                .get("scope")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
        })
    }

    async fn fetch_jwks(
        &self,
        provider: &ResolvedProvider,
    ) -> Result<Vec<serde_json::Value>, String> {
        let response = self
            .client
            .get(&provider.jwks_url)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("jwks endpoint status {}", response.status()));
        }
        let body: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
        Ok(body
            .get("keys")
            .and_then(|keys| keys.as_array())
            .cloned()
            .unwrap_or_default())
    }

    async fn fetch_discovery(&self, issuer: &str) -> Result<serde_json::Value, String> {
        let url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("discovery status {}", response.status()));
        }
        response.json().await.map_err(|error| error.to_string())
    }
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
    signup_cookie_key: Arc<Mutex<Option<String>>>,
    passkey: Arc<Mutex<PasskeyService>>,
    /// Postgres backend: when set, sign-up/sign-in, session
    /// resolve/create/delete, user by id, OTP issue/verify, password
    /// reset, and passkey credential/challenge storage delegate to
    /// this twin (see the `auth_store_pg` module doc). Passkey mobile
    /// codes stay in the in-memory `PasskeyService` either way.
    pg: Option<Arc<crate::auth_store_pg::PgAuthStore>>,
    /// Enabled builtin social providers (env `GOOGLE_*`/`APPLE_*`).
    social: Arc<Mutex<Option<SocialAuthConfig>>>,
    /// Deployment OIDC provider (env `OIDC_*`), when configured.
    oidc: Arc<Mutex<Option<OidcConfig>>>,
    /// SCIM operator bearer token (env `SCIM_BEARER_TOKEN`).
    scim_token: Arc<Mutex<Option<String>>>,
    /// Auth base URL for redirect URIs (env `BETTER_AUTH_URL`).
    base_url: Arc<Mutex<String>>,
    /// Provider HTTP seam (exchange/JWKS/discovery).
    gateway: Arc<Mutex<Arc<dyn SocialGateway>>>,
    /// Per-provider endpoint overrides (tests: fake provider server).
    endpoints: Arc<Mutex<HashMap<String, ProviderEndpoints>>>,
    /// Cached OIDC discovery endpoints by issuer.
    oidc_discovery: Arc<Mutex<HashMap<String, ProviderEndpoints>>>,
    /// In-flight OAuth states (memory in both modes, like mobile
    /// passkey codes; TS stores them on `verification`).
    pending_oauth: Arc<Mutex<HashMap<String, PendingOAuth>>>,
    /// Signup policy (env `SIGNUPS_ENABLED`/`SIGNUP_ALLOWLIST`,
    /// TS `signupPolicyFromEnv`).
    signup_policy: SignupPolicy,
    /// OAuth-token sealing key (`rkz1`): derived from `ENCRYPTION_KEY`
    /// else `BETTER_AUTH_SECRET`; `None` stores plaintext (TS
    /// key-absent shape). Synced into the PG twin by
    /// [`Self::with_pg_backend`].
    token_key: Arc<Mutex<Option<DataKey>>>,
    /// Whether account mail can be delivered (TS `Boolean(env.email)`:
    /// configured provider or local emulator; the dev console sink
    /// does not count).
    email_enabled: Arc<Mutex<bool>>,
}

impl Default for AuthStore {
    fn default() -> Self {
        Self::new_in_memory()
    }
}

impl AuthStore {
    pub fn new_in_memory() -> Self {
        let social = match social_from_env_vars(|key| std::env::var(key).ok()) {
            Ok(config) => config,
            Err(error) => {
                tracing::error!(error = %error, "social provider configuration failed; social sign-in disabled");
                None
            }
        };
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            secret: Arc::new(Mutex::new(secret_from_env())),
            signup_cookie_key: Arc::new(Mutex::new(None)),
            passkey: Arc::new(Mutex::new(PasskeyService::from_env())),
            pg: None,
            social: Arc::new(Mutex::new(social)),
            oidc: Arc::new(Mutex::new(oidc_from_env_vars(|key| {
                std::env::var(key).ok()
            }))),
            scim_token: Arc::new(Mutex::new(scim_token_from_env())),
            base_url: Arc::new(Mutex::new(base_url_from_env())),
            gateway: Arc::new(Mutex::new(Arc::new(ReqwestSocialGateway::new()))),
            endpoints: Arc::new(Mutex::new(HashMap::new())),
            oidc_discovery: Arc::new(Mutex::new(HashMap::new())),
            pending_oauth: Arc::new(Mutex::new(HashMap::new())),
            signup_policy: SignupPolicy::from_process(),
            token_key: Arc::new(Mutex::new(oauth_token_key_from_env(|key| {
                std::env::var(key).ok()
            }))),
            email_enabled: Arc::new(Mutex::new(email_enabled_from_env())),
        }
    }

    /// Builder: set enabled builtin social providers.
    pub fn with_social_config(self, config: Option<SocialAuthConfig>) -> Self {
        *self.social.lock().expect("social config poisoned") = config;
        self
    }

    pub fn set_social_config(&self, config: Option<SocialAuthConfig>) {
        *self.social.lock().expect("social config poisoned") = config;
    }

    pub fn social_config(&self) -> Option<SocialAuthConfig> {
        self.social.lock().expect("social config poisoned").clone()
    }

    /// Builder: set the deployment OIDC provider.
    pub fn with_oidc_config(self, config: Option<OidcConfig>) -> Self {
        if let Some(pg) = &self.pg {
            pg.set_oidc_signup_bypass(config.as_ref().is_some_and(|oidc| oidc.allow_signup_bypass));
        }
        *self.oidc.lock().expect("oidc config poisoned") = config;
        self
    }

    fn oidc_bypasses_allowlist(&self, provider: &str) -> bool {
        provider == "oidc"
            && self
                .oidc
                .lock()
                .expect("oidc config poisoned")
                .as_ref()
                .is_some_and(|oidc| oidc.allow_signup_bypass)
    }

    pub fn oidc_config(&self) -> Option<OidcConfig> {
        self.oidc.lock().expect("oidc config poisoned").clone()
    }

    /// Builder: set the SCIM operator bearer token.
    pub fn with_scim_token(self, token: Option<String>) -> Self {
        self.set_scim_token(token);
        self
    }

    pub fn set_scim_token(&self, token: Option<String>) {
        *self.scim_token.lock().expect("scim token poisoned") =
            token.filter(|value| !value.trim().is_empty());
    }

    pub fn scim_token(&self) -> Option<String> {
        self.scim_token.lock().expect("scim token poisoned").clone()
    }

    /// Builder: set the auth base URL used for OAuth redirect URIs.
    pub fn with_base_url(self, base_url: impl Into<String>) -> Self {
        *self.base_url.lock().expect("base url poisoned") =
            base_url.into().trim_end_matches('/').to_owned();
        self
    }

    pub fn base_url(&self) -> String {
        self.base_url.lock().expect("base url poisoned").clone()
    }

    /// Builder: install a provider HTTP gateway (tests inject fakes).
    pub fn with_gateway(self, gateway: Arc<dyn SocialGateway>) -> Self {
        self.set_gateway(gateway);
        self
    }

    pub fn set_gateway(&self, gateway: Arc<dyn SocialGateway>) {
        *self.gateway.lock().expect("gateway poisoned") = gateway;
    }

    pub fn gateway(&self) -> Arc<dyn SocialGateway> {
        self.gateway.lock().expect("gateway poisoned").clone()
    }

    /// Builder: point one provider at custom endpoints (fake server).
    pub fn with_provider_endpoints(self, provider_id: &str, endpoints: ProviderEndpoints) -> Self {
        self.endpoints
            .lock()
            .expect("endpoints poisoned")
            .insert(provider_id.to_string(), endpoints);
        self
    }

    pub fn provider_endpoint_override(&self, provider_id: &str) -> Option<ProviderEndpoints> {
        self.endpoints
            .lock()
            .expect("endpoints poisoned")
            .get(provider_id)
            .cloned()
    }

    /// Builder: set the signup policy (TS `signupPolicyFromEnv`).
    pub fn with_signup_policy(mut self, enabled: bool, allowlist: Vec<String>) -> Self {
        self.signup_policy = self.signup_policy.with_rules(enabled, allowlist);
        if let Some(pg) = &mut self.pg {
            Arc::make_mut(pg).set_signup_policy(self.signup_policy.clone());
        }
        self
    }

    /// Builder: serve the email/password + session hot paths from the
    /// Postgres twin (`RAKAZO_STORE=postgres` selection in `app.rs`).
    /// The OAuth-token sealing key is unified across both twins: an
    /// explicitly set key on either side wins and is synced into the
    /// other, so rows sealed by one twin open through the other.
    pub fn with_pg_backend(self, mut pg: Arc<crate::auth_store_pg::PgAuthStore>) -> Self {
        let key = self.oauth_token_key().or_else(|| pg.oauth_token_key());
        pg.set_oauth_token_key(key.clone());
        self.set_oauth_token_key(key);
        Arc::make_mut(&mut pg).set_signup_policy(self.signup_policy.clone());
        pg.set_oidc_signup_bypass(self.oidc_bypasses_allowlist("oidc"));
        Self {
            pg: Some(pg),
            ..self
        }
    }

    /// Builder: install the OAuth-token sealing key (`rkz1` data key).
    pub fn with_oauth_token_key(self, key: Option<DataKey>) -> Self {
        self.set_oauth_token_key(key);
        self
    }

    pub fn set_oauth_token_key(&self, key: Option<DataKey>) {
        *self.token_key.lock().expect("oauth token key poisoned") = key.clone();
        if let Some(pg) = &self.pg {
            pg.set_oauth_token_key(key);
        }
    }

    pub fn oauth_token_key(&self) -> Option<DataKey> {
        self.token_key
            .lock()
            .expect("oauth token key poisoned")
            .clone()
    }

    /// Builder: declare account mail deliverable (TS `env.email` set).
    pub fn with_email_enabled(self, enabled: bool) -> Self {
        self.set_email_enabled(enabled);
        self
    }

    pub fn set_email_enabled(&self, enabled: bool) {
        *self
            .email_enabled
            .lock()
            .expect("email capability poisoned") = enabled;
    }

    pub fn email_enabled(&self) -> bool {
        *self
            .email_enabled
            .lock()
            .expect("email capability poisoned")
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
        if !self.signup_policy.password_enabled() {
            return PasskeyService::disabled();
        }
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
        let user = inner
            .user_by_id(user_id)
            .ok_or_else(AuthError::email_verification_required)?;
        let (token, session) = create_session(&self.signup_policy, user, false, now_unix)?;
        inner.insert_session(&session);
        Ok((token, session))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("auth store poisoned")
    }

    /// Issue a fresh 6-digit sign-in code (replaces any outstanding one).
    /// Returns the raw code for email delivery; the store keeps only its
    /// hash (`storeOTP: "hashed"`). The handler delivers it via the mailer.
    pub async fn issue_otp(&self, email: &str, now_unix: i64) -> AuthResult<String> {
        self.request_otp(email, now_unix, None)
            .await?
            .ok_or_else(AuthError::otp_invalid)
    }

    async fn request_otp(
        &self,
        email: &str,
        now_unix: i64,
        headers: Option<&HeaderMap>,
    ) -> AuthResult<Option<String>> {
        self.signup_policy.require_password_auth()?;
        if let Some(pg) = &self.pg {
            return pg.request_otp(email, now_unix, headers).await;
        }
        SignupPolicy::check_address(email)?;
        let email = normalize_email(email)?;
        let mut inner = self.lock();
        if !inner.users_by_email.contains_key(&email)
            && self
                .signup_policy
                .admit_email_code(&email, headers)
                .is_err()
        {
            return Ok(None);
        }
        let code = generate_otp().map_err(|_| AuthError::internal("Could not issue email code"))?;
        let row = StoredOtp::new(&format!("{OTP_IDENTIFIER_PREFIX}{email}"), &code, now_unix);
        inner.otps.insert(email, row);
        Ok(Some(code))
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
        self.verify_otp_request(email, code, name, now_unix, None)
            .await
            .map(|(user, token, session, _)| (user, token, session))
    }

    async fn verify_otp_request(
        &self,
        email: &str,
        code: &str,
        name: Option<&str>,
        now_unix: i64,
        headers: Option<&HeaderMap>,
    ) -> AuthResult<(UserRecord, String, SessionRecord, bool)> {
        self.signup_policy.require_password_auth()?;
        if let Some(pg) = &self.pg {
            return pg
                .verify_otp_request(email, code, name, now_unix, headers)
                .await;
        }
        SignupPolicy::check_address(email)?;
        let email = normalize_email(email)?;
        let mut inner = self.lock();
        let existing = inner.users_by_email.get(&email).cloned();
        let admitted = if existing.is_none() {
            Some(self.signup_policy.admit_email_code(&email, headers)?)
        } else {
            None
        };
        let Some(mut row) = inner.otps.get(&email).cloned() else {
            return Err(AuthError::otp_invalid());
        };
        if row.attempts_remaining == 0 {
            inner.otps.remove(&email);
            return Err(self.signup_policy.otp_attempts_exhausted(&email, headers));
        }
        if otp_is_expired(row.expires_at_unix, now_unix) {
            inner.otps.remove(&email);
            return Err(AuthError::otp_expired());
        }
        if !row.verifies(code, now_unix) {
            row.attempts_remaining = row.attempts_remaining.saturating_sub(1);
            if row.attempts_remaining == 0 {
                inner.otps.remove(&email);
                Err(self.signup_policy.otp_attempts_exhausted(&email, headers))
            } else {
                inner.otps.insert(email.clone(), row);
                Err(AuthError::otp_invalid())
            }
        } else {
            let existing_account = admitted.is_none();
            let mut user = match admitted {
                Some(email) => otp_user(email, name, now_unix),
                None => existing.ok_or_else(AuthError::otp_invalid)?,
            };
            if user.is_deactivated() {
                inner.otps.remove(&email);
                return Err(AuthError::account_deactivated());
            }
            // Prepare the session before changing credentials or consuming the proof.
            let was_verified = user.email_verified;
            user.email_verified = true;
            let (token, session) = create_session(&self.signup_policy, &user, false, now_unix)?;
            if !was_verified {
                self.revoke_unproven_credentials(&mut inner, &mut user, now_unix);
            }
            inner.otps.remove(&email);
            inner.insert_user(&user);
            inner.insert_session(&session);
            Ok((user, token, session, existing_account))
        }
    }

    fn revoke_unproven_credentials(&self, inner: &mut Inner, user: &mut UserRecord, now: i64) {
        inner.revoke_user_sessions(&user.id);
        inner.api_keys.retain(|key| key.reference_id != user.id);
        inner
            .oauth_accounts
            .retain(|_, account| account.user_id != user.id);
        self.passkey_service().store().delete_for_user(&user.id);
        user.password_hash = None;
        user.updated_at_unix = now;
    }

    /// Start a password reset. Returns the raw token (for the email) when
    /// the account exists; the HTTP answer stays generic either way.
    pub async fn request_password_reset(
        &self,
        email: &str,
        now_unix: i64,
    ) -> AuthResult<Option<String>> {
        self.signup_policy.require_password_auth()?;
        if let Some(pg) = &self.pg {
            return pg.request_password_reset(email, now_unix).await;
        }
        SignupPolicy::check_address(email)?;
        let email = normalize_email(email)?;
        let mut inner = self.lock();
        let Some(user) = inner
            .users_by_email
            .get(&email)
            .filter(|user| !user.is_deactivated())
        else {
            return Ok(None);
        };
        let token = generate_session_token().map_err(|_| AuthError::internal("Could not issue password reset"))?;
        let user_id = user.id.clone();
        inner.reset_by_hash.insert(
            hash_session_token(&token),
            ResetRecord {
                user_id,
                email,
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
        self.reset_password_with_limits(token, new_password, || now_unix, &AuthRateLimits::default())
            .await
            .map_err(AuthRouteError::into_auth_error)
    }

    async fn reset_password_with_limits(
        &self,
        token: &str,
        new_password: &str,
        clock: impl Fn() -> i64,
        limits: &AuthRateLimits,
    ) -> Result<(), AuthRouteError> {
        self.signup_policy.require_password_auth()?;
        if let Some(pg) = &self.pg {
            return pg.reset_password_with_limits(token, new_password, clock, limits).await;
        }
        validate_password(new_password)?;
        let key = hash_session_token(token);
        {
            let mut inner = self.lock();
            let record = inner.reset_by_hash.get(&key).ok_or_else(AuthError::invalid_token)?;
            if clock() >= record.expires_at_unix {
                inner.reset_by_hash.remove(&key);
                return Err(AuthError::invalid_token().into());
            }
        }
        let password_hash = new_password_hash(new_password).await?;
        let mut inner = self.lock();
        let now_unix = clock();
        let record = inner
            .reset_by_hash
            .get(&key)
            .ok_or_else(AuthError::invalid_token)?;
        if now_unix >= record.expires_at_unix {
            inner.reset_by_hash.remove(&key);
            return Err(AuthError::invalid_token().into());
        }
        let mut user = inner
            .user_by_id(&record.user_id)
            .filter(|user| user.email == record.email && !user.is_deactivated())
            .cloned()
            .ok_or_else(AuthError::invalid_token)?;
        limits.clear_memory_password(&user.email)?;
        if !user.email_verified {
            self.revoke_unproven_credentials(&mut inner, &mut user, now_unix);
            user.email_verified = true;
        } else {
            inner.revoke_user_sessions(&user.id);
        }
        user.password_hash = Some(password_hash);
        user.updated_at_unix = now_unix;
        inner.insert_user(&user);
        inner.reset_by_hash.remove(&key);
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
        if !self.session_owner_allowed(&inner, &user) {
            return Ok(None);
        }
        Ok(Some((user, session)))
    }

    fn session_owner_allowed(&self, inner: &Inner, user: &UserRecord) -> bool {
        let bypass = !user.email_verified
            && self.oidc_bypasses_allowlist("oidc")
            && inner
                .oauth_accounts
                .values()
                .any(|account| account.user_id == user.id && account.provider_id == "oidc");
        self.signup_policy.check_session(user, bypass).is_ok()
    }

    fn require_live_session(
        &self,
        inner: &Inner,
        user_id: &str,
        session_id: &str,
        now: i64,
    ) -> AuthResult<UserRecord> {
        let user = inner
            .user_by_id(user_id)
            .filter(|user| self.session_owner_allowed(inner, user))
            .ok_or_else(AuthError::unauthorized)?;
        if !inner.sessions_by_hash.values().any(|session| {
            session.id == session_id && session.user_id == user_id && session.expires_at_unix > now
        }) {
            return Err(AuthError::unauthorized());
        }
        Ok(user.clone())
    }

    pub(crate) fn with_session_api_keys<T>(
        &self,
        user_id: &str,
        session_id: &str,
        use_keys: impl FnOnce(&mut Vec<rakazo_auth::api_keys::StoredApiKey>) -> T,
    ) -> AuthResult<T> {
        let mut inner = self.lock();
        self.require_live_session(&inner, user_id, session_id, now_unix())?;
        Ok(use_keys(&mut inner.api_keys))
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
        self.signup_policy.require_passkey_auth()?;
        if let Some(pg) = &self.pg {
            return pg.list_passkeys_for_user(user_id).await;
        }
        Ok(self.passkey_service().store().list_for_user(user_id))
    }

    pub async fn passkey_by_credential_id(
        &self,
        credential_id: &str,
    ) -> AuthResult<Option<CredentialRecord>> {
        self.signup_policy.require_passkey_auth()?;
        if let Some(pg) = &self.pg {
            return pg.get_passkey_by_credential_id(credential_id).await;
        }
        Ok(self
            .passkey_service()
            .store()
            .get_by_credential_id(credential_id))
    }

    pub async fn passkey_by_id(&self, id: &str) -> AuthResult<Option<CredentialRecord>> {
        self.signup_policy.require_passkey_auth()?;
        if let Some(pg) = &self.pg {
            return pg.get_passkey_by_id(id).await;
        }
        Ok(self.passkey_service().store().get_by_id(id))
    }

    pub async fn insert_passkey_credential(&self, record: CredentialRecord) -> AuthResult<bool> {
        self.signup_policy.require_passkey_auth()?;
        if let Some(pg) = &self.pg {
            return pg.insert_passkey(&record).await;
        }
        Ok(self.passkey_service().store().insert_credential(record))
    }

    async fn register_session_passkey(
        &self,
        record: &CredentialRecord,
        session_id: &str,
        open_session: bool,
        now: i64,
    ) -> AuthResult<Option<(String, SessionRecord)>> {
        self.signup_policy.require_passkey_auth()?;
        if let Some(pg) = &self.pg {
            return pg
                .register_session_passkey(record, session_id, open_session, now)
                .await;
        }
        let mut inner = self.lock();
        let user = self.require_live_session(&inner, &record.user_id, session_id, now_unix())?;
        let session = open_session
            .then(|| create_session(&self.signup_policy, &user, false, now))
            .transpose()?;
        if !self
            .passkey_service()
            .store()
            .insert_credential(record.clone())
        {
            return Err(AuthError::previously_registered());
        }
        if let Some((_, session)) = &session {
            inner.insert_session(session);
        }
        Ok(session)
    }

    async fn sign_in_with_passkey(
        &self,
        record: &CredentialRecord,
        new_counter: u64,
        now: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
        self.signup_policy.require_passkey_auth()?;
        if let Some(pg) = &self.pg {
            return pg.sign_in_with_passkey(record, new_counter, now).await;
        }
        let mut inner = self.lock();
        let user = inner
            .user_by_id(&record.user_id)
            .cloned()
            .ok_or_else(AuthError::passkey_not_found)?;
        let (token, session) = create_session(&self.signup_policy, &user, false, now)?;
        if !self
            .passkey_service()
            .store()
            .advance_verified_counter(record, new_counter, now)
        {
            return Err(AuthError::passkey_not_found());
        }
        inner.insert_session(&session);
        Ok((user, token, session))
    }

    pub async fn update_passkey_counter(
        &self,
        credential_id: &str,
        new_counter: u64,
        now_unix: i64,
    ) -> AuthResult<()> {
        self.signup_policy.require_passkey_auth()?;
        if let Some(pg) = &self.pg {
            return pg.update_passkey_counter(credential_id, new_counter).await;
        }
        self.passkey_service()
            .store()
            .update_counter(credential_id, new_counter, now_unix);
        Ok(())
    }

    async fn rename_passkey(
        &self,
        id: &str,
        name: &str,
        session: &SessionRecord,
        now: i64,
    ) -> AuthResult<Option<CredentialRecord>> {
        self.signup_policy.require_passkey_auth()?;
        if let Some(pg) = &self.pg {
            return pg.rename_passkey(id, name, session).await;
        }
        let inner = self.lock();
        self.require_live_session(&inner, &session.user_id, &session.id, now_unix())?;
        let service = self.passkey_service();
        let store = service.store();
        if !store.get_by_id(id).is_some_and(|key| key.user_id == session.user_id) {
            return Ok(None);
        }
        Ok(store.rename(id, name, now))
    }

    pub async fn delete_passkey(&self, id: &str) -> AuthResult<bool> {
        self.signup_policy.require_passkey_auth()?;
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
        self.signup_policy.require_passkey_auth()?;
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
        self.signup_policy.require_passkey_auth()?;
        if let Some(pg) = &self.pg {
            return pg.consume_challenge(token, now_unix).await;
        }
        Ok(self
            .passkey_service()
            .store()
            .consume_challenge(token, now_unix))
    }

    // -- generic verification rows (identity proofs) ---------------------
    // TS `internalAdapter` verification values over the `verification`
    // table (PG) or the in-memory map. Expiries are millisecond-precise.

    pub async fn find_verification(
        &self,
        identifier: &str,
    ) -> AuthResult<Option<VerificationRecord>> {
        if let Some(pg) = &self.pg {
            return Ok(pg
                .find_verification(identifier)
                .await?
                .map(|(value, expires_at_ms)| VerificationRecord {
                    value,
                    expires_at_ms,
                }));
        }
        Ok(self.lock().verifications.get(identifier).cloned())
    }

    /// Replace-point create (identity flows delete before creating;
    /// this keeps exactly one live row per identifier either way).
    pub async fn create_verification(
        &self,
        identifier: &str,
        value: &str,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> AuthResult<()> {
        if let Some(pg) = &self.pg {
            return pg
                .put_verification(identifier, value, expires_at_ms, now_ms)
                .await;
        }
        self.lock().verifications.insert(
            identifier.to_string(),
            VerificationRecord {
                value: value.to_string(),
                expires_at_ms,
            },
        );
        Ok(())
    }

    pub async fn delete_verification(&self, identifier: &str) -> AuthResult<()> {
        if let Some(pg) = &self.pg {
            return pg.delete_verification(identifier).await;
        }
        self.lock().verifications.remove(identifier);
        Ok(())
    }

    /// Atomic consume: the row is gone before the caller judges it
    /// (TS `consumeVerificationValue`, single-use codes).
    pub async fn consume_verification(
        &self,
        identifier: &str,
    ) -> AuthResult<Option<VerificationRecord>> {
        if let Some(pg) = &self.pg {
            return Ok(pg
                .consume_verification(identifier)
                .await?
                .map(|(value, expires_at_ms)| VerificationRecord {
                    value,
                    expires_at_ms,
                }));
        }
        Ok(self.lock().verifications.remove(identifier))
    }

    /// First-writer-wins reserve (TS `reserveVerificationValue`).
    pub async fn reserve_verification(
        &self,
        identifier: &str,
        value: &str,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> AuthResult<bool> {
        if let Some(pg) = &self.pg {
            return pg
                .reserve_verification(identifier, value, expires_at_ms, now_ms)
                .await;
        }
        let mut inner = self.lock();
        if let Some(held) = inner.verifications.get(identifier)
            && held.expires_at_ms > now_ms
        {
            return Ok(false);
        }
        inner.verifications.insert(
            identifier.to_string(),
            VerificationRecord {
                value: value.to_string(),
                expires_at_ms,
            },
        );
        Ok(true)
    }

    /// TS `hasRecentIdentityConfirmation`: password/email confirmation
    /// or fresh OIDC reauth proof for this session+user within window.
    pub async fn has_recent_identity_confirmation(
        &self,
        session_id: &str,
        user_id: &str,
        now_ms: i64,
    ) -> AuthResult<bool> {
        let mut proofs = Vec::new();
        for key in [
            identity_confirmation_key(session_id),
            oidc_proof_key(session_id),
        ] {
            if let Some(row) = self.find_verification(&key).await? {
                proofs.push((row.value, row.expires_at_ms));
            }
        }
        Ok(rakazo_auth::has_recent_identity_confirmation(
            &proofs, user_id, now_ms,
        ))
    }

    /// TS `/account-security` `freshOidcAuth`: only the OIDC proof
    /// counts there, not a password/email confirmation.
    pub async fn fresh_oidc_auth(
        &self,
        session_id: &str,
        user_id: &str,
        now_ms: i64,
    ) -> AuthResult<bool> {
        Ok(
            match self.find_verification(&oidc_proof_key(session_id)).await? {
                Some(row) => proof_is_current(&row.value, row.expires_at_ms, user_id, now_ms),
                None => false,
            },
        )
    }

    /// Mints the OIDC reauth proof for a fresh callback session
    /// (index.ts session-after hook).
    pub async fn record_oidc_proof(
        &self,
        session_id: &str,
        user_id: &str,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> AuthResult<()> {
        self.create_verification(&oidc_proof_key(session_id), user_id, expires_at_ms, now_ms)
            .await
    }

    /// Encrypts OAuth tokens stored before sealing was enabled
    /// (TS `encryptStoredOAuthTokens`). Safe to rerun; rows changed.
    pub async fn encrypt_stored_oauth_tokens(&self, now_unix: i64) -> AuthResult<u64> {
        let Some(key) = self.oauth_token_key() else {
            return Ok(0);
        };
        if let Some(pg) = &self.pg {
            return pg.encrypt_stored_oauth_tokens(&key, now_unix).await;
        }
        let mut changed = 0u64;
        let mut inner = self.lock();
        for record in inner.oauth_accounts.values_mut() {
            let sealed = seal_oauth_tokens(
                Some(&key),
                &record.user_id.clone(),
                &record.provider_id.clone(),
                &record.account_id.clone(),
                record.access_token.clone(),
                record.refresh_token.clone(),
                record.id_token.clone(),
            );
            if sealed.0 != record.access_token
                || sealed.1 != record.refresh_token
                || sealed.2 != record.id_token
            {
                record.access_token = sealed.0;
                record.refresh_token = sealed.1;
                record.id_token = sealed.2;
                record.updated_at_unix = now_unix;
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Seals a record's tokens for storage (identity for already-sealed
    /// values and when no key is configured).
    fn seal_oauth_record(&self, record: &OauthAccountRecord) -> OauthAccountRecord {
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

    /// Opens a stored record's tokens for callers; legacy plaintext
    /// passes through, unopenable ciphertext reads as absent. Rows
    /// sealed by the TS server (Better Auth format) open under the
    /// raw `BETTER_AUTH_SECRET` when configured.
    fn open_oauth_record(&self, record: &OauthAccountRecord) -> OauthAccountRecord {
        let key = self.oauth_token_key();
        let ts_secret = ts_oauth_secret_from_env(|name| std::env::var(name).ok());
        let (access, refresh, id) = open_oauth_tokens_with_ts_secret(
            key.as_ref(),
            ts_secret.as_deref(),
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

    // -- social / SCIM ---------------------------------------------------
    // Memory implementations; PG mode delegates user/account/scim rows
    // to `auth_store_pg` (see module doc). Pending OAuth states stay
    // in memory in both modes (like passkey mobile codes).

    /// Users matching an email exactly (lowercased store key), then
    /// case-insensitively (TS `resolveUser` exact-then-insensitive).
    pub async fn users_by_email_matches(&self, email: &str) -> AuthResult<Vec<UserRecord>> {
        let normalized = email.trim().to_lowercase();
        if let Some(pg) = &self.pg {
            return pg.users_by_email_insensitive(&normalized).await;
        }
        let inner = self.lock();
        if let Some(user) = inner.users_by_email.get(&normalized) {
            return Ok(vec![user.clone()]);
        }
        let matches: Vec<UserRecord> = inner
            .users_by_email
            .values()
            .filter(|user| user.email.to_lowercase() == normalized)
            .cloned()
            .collect();
        Ok(matches)
    }

    pub async fn oauth_account(
        &self,
        provider_id: &str,
        account_id: &str,
    ) -> AuthResult<Option<OauthAccountRecord>> {
        let stored = if let Some(pg) = &self.pg {
            pg.oauth_account(provider_id, account_id).await?
        } else {
            self.lock()
                .oauth_accounts
                .get(&(provider_id.to_string(), account_id.to_string()))
                .cloned()
        };
        Ok(stored.map(|record| self.open_oauth_record(&record)))
    }

    pub async fn oauth_accounts_for_user(
        &self,
        user_id: &str,
    ) -> AuthResult<Vec<OauthAccountRecord>> {
        let stored = if let Some(pg) = &self.pg {
            pg.oauth_accounts_for_user(user_id).await?
        } else {
            self.lock()
                .oauth_accounts
                .values()
                .filter(|account| account.user_id == user_id)
                .cloned()
                .collect()
        };
        Ok(stored
            .iter()
            .map(|record| self.open_oauth_record(record))
            .collect())
    }

    pub async fn link_oauth_account(&self, record: OauthAccountRecord) -> AuthResult<()> {
        let record = self.seal_oauth_record(&record);
        if let Some(pg) = &self.pg {
            return pg.upsert_oauth_account(&record).await;
        }
        let key = (record.provider_id.clone(), record.account_id.clone());
        let mut inner = self.lock();
        if inner
            .oauth_accounts
            .get(&key)
            .is_some_and(|account| account.user_id != record.user_id)
        {
            return Err(AuthError::oauth_account_already_linked());
        }
        inner.oauth_accounts.insert(key, record);
        Ok(())
    }

    async fn create_social_user(
        &self,
        profile: &OAuthProfile,
        email: &str,
        headers: &HeaderMap,
        now: i64,
    ) -> Result<(UserRecord, String, SessionRecord), SocialCallbackError> {
        let builtin = matches!(profile.provider_id.as_str(), "google" | "apple");
        let bypass = self.oidc_bypasses_allowlist(&profile.provider_id);
        let email = self
            .signup_policy
            .admit_social(
                email,
                Some(headers),
                builtin,
                bypass,
                profile.email_verified,
            )
            .map_err(|error| SocialCallbackError(error.code))?;
        let name = display_name(Some(&profile.name), "");
        let user = external_user(
            email,
            name,
            profile.image.clone(),
            profile.email_verified,
            now,
        );
        let record = Self::oauth_record(profile, &user.0.id, now);
        let result = match &self.pg {
            Some(pg) => pg.create_user_with_oauth(user, &record, now).await,
            None => self.insert_social_user(user, record, now),
        };
        result.map_err(|_| SocialCallbackError("unable_to_get_user_info"))
    }

    fn insert_social_user(
        &self,
        user: ExternalUser,
        oauth: OauthAccountRecord,
        now: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
        let user = user.into_record();
        let mut inner = self.lock();
        let key = (oauth.provider_id.clone(), oauth.account_id.clone());
        if inner.users_by_email.contains_key(&user.email) || inner.oauth_accounts.contains_key(&key)
        {
            return Err(AuthError::user_already_exists());
        }
        let oauth = self.seal_oauth_record(&oauth);
        let bypass = self.oidc_bypasses_allowlist(&oauth.provider_id);
        let (token, session) = create_session(&self.signup_policy, &user, bypass, now)?;
        inner.insert_user(&user);
        inner.insert_session(&session);
        inner.oauth_accounts.insert(key, oauth);
        Ok((user, token, session))
    }

    async fn create_directory_user(
        &self,
        access: &DirectoryAccess,
        email: &str,
        name: String,
        now: i64,
        make_record: impl FnOnce(&str) -> ScimUserRecord,
    ) -> AuthResult<ScimUserRecord> {
        let email = access.admit(email)?;
        let user = external_user(email, name, None, false, now);
        let record = make_record(&user.0.id);
        if let Some(pg) = &self.pg {
            pg.create_directory_user(user, &record, now).await?;
        } else {
            let mut user = user.into_record();
            let mut inner = self.lock();
            if inner.users_by_email.contains_key(&user.email) {
                return Err(AuthError::user_already_exists());
            }
            if !record.active {
                user.deactivated_at_unix = Some(now);
            }
            inner.insert_scim_user(record.clone())?;
            inner.insert_user(&user);
        }
        Ok(record)
    }

    /// Update mutable user fields (social sign-in refresh, SCIM PUT).
    #[allow(clippy::too_many_arguments)]
    pub async fn update_user_fields(
        &self,
        user_id: &str,
        email: Option<&str>,
        email_verified: Option<bool>,
        name: Option<&str>,
        image: Option<Option<String>>,
        now_unix: i64,
    ) -> AuthResult<Option<UserRecord>> {
        if let Some(pg) = &self.pg {
            return pg
                .update_user_fields(user_id, email, email_verified, name, image, now_unix)
                .await;
        }
        let mut inner = self.lock();
        let Some(old_email) = inner.users_by_id.get(user_id).cloned() else {
            return Ok(None);
        };
        let mut user = match inner.users_by_email.get(&old_email).cloned() {
            Some(user) => user,
            None => return Ok(None),
        };
        let new_email = match email {
            Some(candidate) => Some(normalize_email(candidate)?),
            None => None,
        };
        if let Some(new_email) = &new_email
            && *new_email != old_email
            && inner.users_by_email.contains_key(new_email)
        {
            return Err(AuthError::user_already_exists());
        }
        let email_changed = new_email.as_ref().is_some_and(|email| email != &old_email);
        user.email_verified = email_verified.unwrap_or(user.email_verified && !email_changed);
        if let Some(name) = name {
            user.name = name.to_owned();
        }
        if let Some(image) = &image {
            user.image.clone_from(image);
        }
        user.updated_at_unix = now_unix;
        if let Some(new_email) = &new_email
            && *new_email != old_email
        {
            user.email.clone_from(new_email);
            inner.users_by_email.remove(&old_email);
            inner.users_by_email.insert(new_email.clone(), user.clone());
            inner
                .users_by_id
                .insert(user_id.to_string(), new_email.clone());
        } else {
            inner.users_by_email.insert(old_email, user.clone());
        }
        Ok(Some(user))
    }

    /// Directory reconcile (TS `reconcileUser`): stamp/clear
    /// `deactivatedAt`; turning off ends every session. Returns the
    /// change report (`changed || !active` notifies, caller decides).
    pub async fn set_user_active(
        &self,
        user_id: &str,
        active: bool,
        now_unix: i64,
    ) -> AuthResult<Option<DirectoryAccountChange>> {
        if let Some(pg) = &self.pg {
            return pg.set_user_active(user_id, active, now_unix).await;
        }
        let mut inner = self.lock();
        let Some(email) = inner.users_by_id.get(user_id).cloned() else {
            return Ok(None);
        };
        let Some(user) = inner.users_by_email.get_mut(&email) else {
            return Ok(None);
        };
        let plan = reconcile_plan(
            user_id,
            active,
            true,
            user.deactivated_at_unix.map(|unix| unix * 1000),
            now_unix * 1000,
        );
        let Some(plan) = plan else {
            return Ok(None);
        };
        user.deactivated_at_unix = plan.new_deactivated_at_ms.map(|ms| ms / 1000);
        user.updated_at_unix = now_unix;
        if !active {
            inner
                .sessions_by_hash
                .retain(|_, session| session.user_id != user_id);
        }
        Ok(Some(plan.change))
    }

    pub async fn scim_user_by_id(&self, id: &str) -> AuthResult<Option<ScimUserRecord>> {
        if let Some(pg) = &self.pg {
            return pg.scim_user_by_id(id).await;
        }
        Ok(self.lock().scim_users.get(id).cloned())
    }

    pub async fn scim_user_by_external(
        &self,
        external_id: &str,
    ) -> AuthResult<Option<ScimUserRecord>> {
        if let Some(pg) = &self.pg {
            return pg.scim_user_by_external(external_id).await;
        }
        let inner = self.lock();
        Ok(inner
            .scim_by_external
            .get(&scim_external_key(external_id))
            .and_then(|id| inner.scim_users.get(id))
            .cloned())
    }

    pub async fn scim_tombstone_user(&self, external_id: &str) -> AuthResult<Option<String>> {
        if let Some(pg) = &self.pg {
            return pg.scim_tombstone_user(external_id).await;
        }
        Ok(self
            .lock()
            .scim_tombstones
            .get(&scim_external_key(external_id))
            .cloned())
    }

    pub async fn scim_list_users(&self) -> AuthResult<Vec<ScimUserRecord>> {
        if let Some(pg) = &self.pg {
            return pg.scim_list_users().await;
        }
        let mut rows: Vec<ScimUserRecord> = self.lock().scim_users.values().cloned().collect();
        rows.sort_by(|a, b| a.created_at_ms.cmp(&b.created_at_ms).then(a.id.cmp(&b.id)));
        Ok(rows)
    }

    async fn scim_insert_user(&self, record: ScimUserRecord, link_existing: bool) -> AuthResult<()> {
        if let Some(pg) = &self.pg {
            return pg.scim_insert_user(&record, link_existing).await;
        }
        let mut inner = self.lock();
        let user = inner.user_by_id(&record.user_id).ok_or_else(AuthError::user_already_exists)?;
        if link_existing {
            check_scim_link_address(user, &record)?;
        }
        let user_id = record.user_id.clone();
        inner.insert_scim_user(record)?;
        if link_existing {
            inner.directory_signed_in.insert(user_id);
        }
        Ok(())
    }

    pub async fn scim_replace_user(&self, record: ScimUserRecord) -> AuthResult<()> {
        if let Some(pg) = &self.pg {
            return pg.scim_replace_user(&record).await;
        }
        let mut inner = self.lock();
        if let Some(old) = inner.scim_users.get(&record.id).cloned()
            && let Some(old_external) = &old.external_id
            && old_external != record.external_id.as_ref().unwrap_or(&String::new())
        {
            inner
                .scim_by_external
                .remove(&scim_external_key(old_external));
        }
        if let Some(external_id) = &record.external_id {
            inner
                .scim_by_external
                .insert(scim_external_key(external_id), record.id.clone());
        }
        inner
            .scim_subjects
            .insert(record.user_id.clone(), Some(record.id.clone()));
        inner.scim_users.insert(record.id.clone(), record);
        Ok(())
    }

    /// Delete a SCIM user, leaving a tombstone so a later create with
    /// the same external id finds the (deactivated) account again.
    pub async fn scim_delete_user(
        &self,
        id: &str,
        now_ms: i64,
    ) -> AuthResult<Option<ScimUserRecord>> {
        if let Some(pg) = &self.pg {
            return pg.scim_delete_user(id, now_ms).await;
        }
        let mut inner = self.lock();
        let Some(record) = inner.scim_users.remove(id) else {
            return Ok(None);
        };
        if let Some(external_id) = &record.external_id {
            let key = scim_external_key(external_id);
            inner.scim_by_external.remove(&key);
            inner.scim_tombstones.insert(key, record.user_id.clone());
        }
        Ok(Some(record))
    }

    /// The directory subject's profile source for a user, when known
    /// (TS `claimable` reads `scimSubject.profileSourceId`).
    pub async fn scim_profile_source(&self, user_id: &str) -> AuthResult<Option<String>> {
        if let Some(pg) = &self.pg {
            return pg.scim_profile_source(user_id).await;
        }
        Ok(self.lock().scim_subjects.get(user_id).cloned().flatten())
    }

    /// Pending OAuth state helpers (marker consumed exactly once).
    pub fn put_pending_oauth(&self, state: String, pending: PendingOAuth) {
        self.pending_oauth
            .lock()
            .expect("pending oauth poisoned")
            .insert(state, pending);
    }

    pub fn take_pending_oauth(&self, state: &str, now_unix: i64) -> Option<PendingOAuth> {
        let mut pending = self.pending_oauth.lock().expect("pending oauth poisoned");
        let record = pending.remove(state)?;
        if now_unix >= record.expires_at_unix {
            None
        } else {
            Some(record)
        }
    }

    pub fn peek_pending_oauth(&self, state: &str, now_unix: i64) -> Option<PendingOAuth> {
        let pending = self.pending_oauth.lock().expect("pending oauth poisoned");
        pending
            .get(state)
            .cloned()
            .filter(|record| now_unix < record.expires_at_unix)
    }

    pub fn cached_oidc_endpoints(&self, issuer: &str) -> Option<ProviderEndpoints> {
        self.oidc_discovery
            .lock()
            .expect("oidc discovery poisoned")
            .get(issuer)
            .cloned()
    }

    pub fn cache_oidc_endpoints(&self, issuer: &str, endpoints: ProviderEndpoints) {
        self.oidc_discovery
            .lock()
            .expect("oidc discovery poisoned")
            .insert(issuer.to_string(), endpoints);
    }
}

pub fn scim_external_key(external_id: &str) -> String {
    format!("directory:{external_id}")
}

/// Verified provider profile handed to account resolution
/// (Better Auth `handleOAuthUserInfo` inputs after rakazo mapping).
#[derive(Debug, Clone)]
pub struct OAuthProfile {
    pub provider_id: String,
    /// Account key: provider subject (google/apple) or hashed
    /// issuer+subject (oidc).
    pub account_id: String,
    pub email: Option<String>,
    pub name: String,
    pub image: Option<String>,
    pub email_verified: bool,
    /// Provider-hosted mailbox proof (googleEmailVerified / Apple
    /// managed mailbox): the only implicit-link authority (index.ts
    /// `providerHostedClaim`).
    pub provider_hosted_verified: bool,
    pub tokens: OAuthTokens,
}

/// Callback failure code (redirect `?error=<code>` values from
/// `validateUserInfo` + Better Auth `OAUTH_CALLBACK_ERROR_CODES`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocialCallbackError(pub &'static str);

pub enum SocialOutcome {
    SignedIn {
        user: UserRecord,
        raw_token: String,
        session: SessionRecord,
        new_user: bool,
    },
    Linked {
        user: UserRecord,
    },
}

impl AuthStore {
    /// Resolve the configured provider for an id, applying endpoint
    /// overrides and (for OIDC) cached discovery. `Err(())` is the
    /// unconfigured case; OIDC discovery failure is also `Err` here
    /// and mapped to 503 by the initiation handler via
    /// [`Self::oidc_discovery_failed`] marker config presence.
    pub async fn resolve_provider(
        &self,
        provider_id: &str,
    ) -> Result<Option<ResolvedProvider>, String> {
        let endpoints_for = |default_authorize: &str,
                             default_token: &str,
                             default_jwks: &str|
         -> (String, String, String) {
            match self.provider_endpoint_override(provider_id) {
                Some(endpoints) => (
                    endpoints.authorize_url,
                    endpoints.token_url,
                    endpoints.jwks_url,
                ),
                None => (
                    default_authorize.to_string(),
                    default_token.to_string(),
                    default_jwks.to_string(),
                ),
            }
        };
        match provider_id {
            "google" => {
                let Some(config) = self.social_config().and_then(|s| s.google().cloned()) else {
                    return Ok(None);
                };
                let (authorize_url, token_url, jwks_url) =
                    endpoints_for(GOOGLE_AUTHORIZE_URL, GOOGLE_TOKEN_URL, GOOGLE_JWKS_URL);
                Ok(Some(ResolvedProvider {
                    id: "google".into(),
                    name: "Google".into(),
                    client_id: config.client_id,
                    client_secret: Some(config.client_secret),
                    apple: None,
                    authorize_url,
                    token_url,
                    jwks_url,
                    issuers: vec![
                        "https://accounts.google.com".into(),
                        "accounts.google.com".into(),
                    ],
                    audience: self
                        .social_config()
                        .and_then(|s| s.google().map(|g| g.client_id.clone()))
                        .unwrap_or_default(),
                    scopes: vec!["email".into(), "profile".into(), "openid".into()],
                    email_verified_claim: None,
                }))
            }
            "apple" => {
                let Some(config) = self.social_config().and_then(|s| s.apple().cloned()) else {
                    return Ok(None);
                };
                let (authorize_url, token_url, jwks_url) =
                    endpoints_for(APPLE_AUTHORIZE_URL, APPLE_TOKEN_URL, APPLE_JWKS_URL);
                Ok(Some(ResolvedProvider {
                    id: "apple".into(),
                    name: "Apple".into(),
                    client_id: config.client_id.clone(),
                    client_secret: None,
                    audience: config.client_id.clone(),
                    apple: Some(config),
                    authorize_url,
                    token_url,
                    jwks_url,
                    issuers: vec!["https://appleid.apple.com".into()],
                    scopes: vec!["email".into(), "name".into()],
                    email_verified_claim: None,
                }))
            }
            "oidc" => {
                let Some(config) = self.oidc_config() else {
                    return Ok(None);
                };
                let endpoints = match self.cached_oidc_endpoints(&config.issuer) {
                    Some(cached) => cached,
                    None => {
                        let discovery = self.gateway().fetch_discovery(&config.issuer).await?;
                        let discovered_issuer = discovery
                            .get("issuer")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&config.issuer)
                            .trim_end_matches('/')
                            .to_string();
                        if discovered_issuer != config.issuer {
                            return Err("discovery issuer mismatch".to_string());
                        }
                        let endpoints = ProviderEndpoints {
                            authorize_url: discovery
                                .get("authorization_endpoint")
                                .and_then(|v| v.as_str())
                                .ok_or_else(|| {
                                    "discovery missing authorization_endpoint".to_string()
                                })?
                                .to_string(),
                            token_url: discovery
                                .get("token_endpoint")
                                .and_then(|v| v.as_str())
                                .ok_or_else(|| "discovery missing token_endpoint".to_string())?
                                .to_string(),
                            jwks_url: discovery
                                .get("jwks_uri")
                                .and_then(|v| v.as_str())
                                .ok_or_else(|| "discovery missing jwks_uri".to_string())?
                                .to_string(),
                        };
                        self.cache_oidc_endpoints(&config.issuer, endpoints.clone());
                        endpoints
                    }
                };
                let (authorize_url, token_url, jwks_url) =
                    match self.provider_endpoint_override("oidc") {
                        Some(overridden) => (
                            overridden.authorize_url,
                            overridden.token_url,
                            overridden.jwks_url,
                        ),
                        None => (
                            endpoints.authorize_url,
                            endpoints.token_url,
                            endpoints.jwks_url,
                        ),
                    };
                Ok(Some(ResolvedProvider {
                    id: "oidc".into(),
                    name: config.name.clone(),
                    client_id: config.client_id.clone(),
                    client_secret: Some(config.client_secret.clone()),
                    apple: None,
                    authorize_url,
                    token_url,
                    jwks_url,
                    issuers: vec![config.issuer.clone()],
                    audience: config.client_id.clone(),
                    scopes: config.scopes.clone(),
                    email_verified_claim: config.email_verified_claim.clone(),
                }))
            }
            _ => Ok(None),
        }
    }
}

pub(crate) fn create_session(
    policy: &SignupPolicy,
    user: &UserRecord,
    bypass_allowlist: bool,
    now_unix: i64,
) -> AuthResult<(String, SessionRecord)> {
    policy.check_session(user, bypass_allowlist)?;
    let token = generate_session_token()
        .map_err(|_| AuthError::internal("Could not generate session token"))?;
    let id = generate_session_token()
        .map_err(|_| AuthError::internal("Could not generate session ID"))?;
    let session = SessionRecord {
        id: format!("session_{}", &id[..SESSION_ID_RANDOM_LENGTH]),
        user_id: user.id.clone(),
        token_hash: hash_session_token(&token),
        expires_at_unix: now_unix + SESSION_EXPIRES_IN_SECONDS,
        created_at_unix: now_unix,
        updated_at_unix: now_unix,
    };
    Ok((token, session))
}

fn new_id(prefix: &str) -> String {
    // 8 random bytes as hex; uniqueness only needs to hold inside the store.
    let token = generate_session_token().unwrap_or_default();
    format!("{prefix}_{}", &token[..token.len().min(16)])
}

pub(crate) fn normalize_email(email: &str) -> AuthResult<String> {
    let email = email.trim().to_lowercase();
    match email.split_once('@') {
        Some((local, domain))
            if !local.is_empty()
                && !domain.contains('@')
                && domain.contains('.')
                && !domain.starts_with('.')
                && !email.chars().any(char::is_whitespace) =>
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

/// Whether account mail exists at all (TS `Boolean(env.email)` =
/// configured provider or local emulator, apps/api email.ts
/// `apiEmail`; the dev console sink is not delivery).
fn email_enabled_from_env() -> bool {
    let configured = configured_email_provider(&EmailProviderConfig::from_process_env())
        .map(|provider| provider.is_some())
        .unwrap_or(false);
    configured
        || email_emulator_from_env(|key| std::env::var(key).ok())
            .map(|emulator| emulator.is_some())
            .unwrap_or(false)
}

/// `BETTER_AUTH_SECRET` (the env name TS reads for the auth secret).
fn secret_from_env() -> Option<String> {
    std::env::var("BETTER_AUTH_SECRET")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// `SCIM_BEARER_TOKEN` (apps/api `env.ts:330`: at least 32 chars, no
/// spaces; TS throws at boot, this port logs and disables SCIM).
fn scim_token_from_env() -> Option<String> {
    let token = std::env::var("SCIM_BEARER_TOKEN").ok()?;
    let token = token.trim().to_owned();
    if token.is_empty() {
        return None;
    }
    if token.len() < 32 || token.contains(char::is_whitespace) {
        tracing::error!(
            "SCIM_BEARER_TOKEN must be at least 32 characters with no spaces; SCIM disabled"
        );
        return None;
    }
    Some(token)
}

/// `BETTER_AUTH_URL` (TS `env.authUrl`); default matches the TS API
/// dev origin (`API_URL` fallback `http://127.0.0.1:3100`).
fn base_url_from_env() -> String {
    std::env::var("BETTER_AUTH_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:3100".to_string())
}

fn iso_ms(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default()
}

pub(crate) fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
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
        image: user.image.clone(),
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
    mail: AuthMailQueue,
    redirects: AuthResult<AuthRedirects>,
    pub(crate) limits: AuthRateLimits,
    /// ACC-25: the account deleter the sign-in routes hand
    /// their work to; absent in memory mode, where the
    /// deletion routes answer 404 as before.
    pub(crate) account_deletion: Option<Arc<dyn DeletesAccount>>,
}

impl AuthState {
    pub(crate) fn check_request_origin(&self, headers: &HeaderMap) -> AuthResult<()> {
        self.redirects()?.check_request_origin(headers)
    }

    fn redirects(&self) -> AuthResult<&AuthRedirects> {
        self.redirects.as_ref().map_err(Clone::clone)
    }
}

/// The state an auxiliary `/api/auth` router (CON-29 MCP OAuth) layers
/// the shared sign-in counters with: the same store, limits and
/// origin rules as the main auth router, no mail or deletion duties.
pub(crate) fn mcp_oauth_auth_state(store: AuthStore, limits: AuthRateLimits) -> AuthState {
    AuthState {
        redirects: AuthRedirects::from_process(&store.base_url()),
        mail: AuthMailQueue::new(default_dev_mailer()),
        store,
        limits,
        account_deletion: None,
    }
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
            mail::log_mail_failure(&error);
        }
    }
    match email_emulator_from_env(|key| std::env::var(key).ok()) {
        Ok(Some(emulator)) => return Arc::new(emulator),
        Ok(None) => {}
        Err(error) => {
            mail::log_mail_failure(&error);
        }
    }
    Arc::new(ConsoleEmailProvider::new())
}

pub(crate) fn escape_html(value: &str) -> String {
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

/// TS `identityCodeEmail` (packages/auth email.tsx, en copy).
fn identity_code_email(email: &str, code: &str) -> TransactionalEmail {
    let mut message = TransactionalEmail::new(
        email,
        "Your Rakazo confirmation code",
        format!(
            "Enter this code in Rakazo to confirm it's you:\n\n{code}\n\nThis code expires in ten minutes. If you did not request it, ignore this email."
        ),
    );
    message.html = Some(format!(
        "<p>Enter this code in Rakazo to confirm it's you:</p><p><strong>{}</strong></p><p>This code expires in ten minutes. If you did not request it, ignore this email.</p>",
        escape_html(code)
    ));
    message
}

// ---------------------------------------------------------------------------
// Handlers (mounted under /api/auth by `auth_router`)
// ---------------------------------------------------------------------------

pub(crate) fn secure_cookie_suffix(store: &AuthStore) -> &'static str {
    if store
        .base_url()
        .parse::<url::Url>()
        .is_ok_and(|url| url.scheme() == "https")
    {
        "; Secure"
    } else {
        ""
    }
}

fn session_cookie_value(store: &AuthStore, token: &str) -> String {
    format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_EXPIRES_IN_SECONDS}{}",
        secure_cookie_suffix(store),
    )
}

pub(crate) fn clear_cookie_value(store: &AuthStore) -> String {
    format!(
        "{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{}",
        secure_cookie_suffix(store),
    )
}

fn signed_in_response(store: &AuthStore, user: &UserRecord, token: String) -> Response {
    // TS `withSignedSessionToken`: the body carries the signed value
    // from the session cookie so native clients store a working bearer.
    let signed = store.sign_token(&token);
    let mut response = Json(SignInResponse {
        token: signed.clone(),
        user: user_dto(user),
    })
    .into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&session_cookie_value(store, &signed)) {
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

/// TS `reservePasswordAttempt` (identity-confirmation.ts:27-49): each
/// slot is claimed first-writer-wins before the password is checked;
/// an expired attempt frees its slot.
async fn reserve_password_attempt(
    store: &AuthStore,
    user_id: &str,
    now_ms: i64,
) -> AuthResult<bool> {
    for slot in 0..IDENTITY_PASSWORD_FAILURES {
        let identifier = identity_attempt_key(user_id, slot);
        if let Some(held) = store.find_verification(&identifier).await?
            && held.expires_at_ms <= now_ms
        {
            store.delete_verification(&identifier).await?;
        }
        if store
            .reserve_verification(
                &identifier,
                user_id,
                now_ms + IDENTITY_PASSWORD_LOCKOUT_MS,
                now_ms,
            )
            .await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The shared session-password check (confirm-identity and,
/// ACC-25 R5/R11, account deletion): reserve an attempt slot
/// first, verify through the bounded worker, and clear the
/// slots on success. A wrong password keeps its reserved
/// attempt until lockout; a capacity timeout reserves none.
pub(crate) async fn check_session_password(
    store: &AuthStore,
    user_id: &str,
    hash: &str,
    password: &str,
    now_ms: i64,
) -> AuthResult<()> {
    // A capacity timeout must leave the password lockout untouched.
    let permit = password_registration::acquire_password_worker().await?;
    if !reserve_password_attempt(store, user_id, now_ms).await? {
        return Err(AuthError::identity_too_many_requests());
    }
    let password = password.to_owned();
    let hash = hash.to_owned();
    let ok = password_registration::password_work(permit, move || {
        verify_password(&password, &hash)
            .map_err(|_| AuthError::internal("Could not verify the password"))
    })
    .await?;
    if !ok {
        return Err(AuthError::invalid_password());
    }
    for slot in 0..IDENTITY_PASSWORD_FAILURES {
        store
            .delete_verification(&identity_attempt_key(user_id, slot))
            .await?;
    }
    Ok(())
}

/// `POST /confirm-identity` (identity-confirmation.ts:117-178).
/// Password accounts confirm with their password; accounts without
/// one consume a single-use emailed code. Either way the session
/// gains the `identity-confirmed-*` proof for five minutes.
async fn confirm_identity(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, AuthError> {
    let (user, session) = require_session(&state.store, &headers).await?;
    let now = now_ms();
    if let Some(hash) = &user.password_hash {
        let password = body
            .get("password")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(AuthError::invalid_password)?;
        check_session_password(&state.store, &user.id, hash, password, now).await?;
    } else {
        let code = body
            .get("code")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or("");
        if code.is_empty() {
            return Err(AuthError::identity_code_expired());
        }
        let code_key = identity_code_key(&session.id);
        // Consuming first makes each stored code single-use.
        let stored = state.store.consume_verification(&code_key).await?;
        let Some(stored) = stored else {
            return Err(AuthError::identity_code_expired());
        };
        let Some((code_user_id, code_hash, attempts)) = parse_identity_code_value(&stored.value)
        else {
            return Err(AuthError::identity_code_expired());
        };
        if stored.expires_at_ms <= now || code_user_id != user.id {
            return Err(AuthError::identity_code_expired());
        }
        if !identity_code_hash_matches(&code_hash, code) {
            let next = attempts + 1;
            if next >= IDENTITY_CODE_ATTEMPTS {
                return Err(AuthError::identity_code_too_many_attempts());
            }
            state
                .store
                .create_verification(
                    &code_key,
                    &identity_code_value(&code_user_id, &code_hash, next),
                    stored.expires_at_ms,
                    now,
                )
                .await?;
            return Err(AuthError::identity_code_invalid());
        }
    }
    let confirmation_key = identity_confirmation_key(&session.id);
    state.store.delete_verification(&confirmation_key).await?;
    state
        .store
        .create_verification(
            &confirmation_key,
            &user.id,
            now + IDENTITY_CONFIRMATION_MS,
            now,
        )
        .await?;
    Ok(Json(SuccessResponse { success: true }).into_response())
}

/// `POST /request-identity-code` (identity-confirmation.ts:93-116):
/// only passwordless accounts with mail delivery may take a code.
async fn request_identity_code(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthRouteError> {
    let (user, session) = require_session(&state.store, &headers).await?;
    if !state.store.email_enabled() || user.password_hash.is_some() {
        return Err(AuthError::email_code_unavailable().into());
    }
    let email = normalize_email(&user.email)?;
    state.limits.check_mail(MailKind::IdentityCode, &email, &headers).await?;
    let delivery = state.mail.reserve_identity()?;
    let now = now_ms();
    let code = generate_otp().map_err(|error| AuthError::internal(error.to_string()))?;
    let code_key = identity_code_key(&session.id);
    state.store.delete_verification(&code_key).await?;
    state
        .store
        .create_verification(
            &code_key,
            &identity_code_value(&user.id, &hash_identity_code(&code), 0),
            now + IDENTITY_CODE_EXPIRES_MS,
            now,
        )
        .await?;
    delivery
        .deliver(identity_code_email(&user.email, &code))
        .await?;
    Ok(Json(SuccessResponse { success: true }).into_response())
}

/// `GET /account-security` (account-security.ts:28-62).
async fn account_security(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let (user, session) = require_session(&state.store, &headers).await?;
    let now = now_ms();
    let fresh = state
        .store
        .fresh_oidc_auth(&session.id, &user.id, now)
        .await?;
    let accounts = state.store.oauth_accounts_for_user(&user.id).await?;
    let issuer = state.store.oidc_config().map(|config| config.issuer);
    let sso_linked = accounts.iter().any(|account| {
        account.provider_id == "oidc"
            && is_current_oidc_account(
                &account.account_id,
                account.id_token.as_deref(),
                issuer.as_deref(),
            )
    });
    let mut linked_provider_ids: Vec<String> = Vec::new();
    for account in &accounts {
        if !linked_provider_ids.contains(&account.provider_id) {
            linked_provider_ids.push(account.provider_id.clone());
        }
    }
    Ok(Json(serde_json::json!({
        "freshOidcAuth": fresh,
        "ssoLinked": sso_linked,
        "linkedProviderIds": linked_provider_ids,
        "hasPassword": user.password_hash.is_some(),
        "passwordChangeEnabled": state.store.signup_policy.password_enabled(),
        "emailDeletion": state.store.email_enabled(),
        "sso": state.store.oidc_config().map(|config| serde_json::json!({ "name": config.name })),
    }))
    .into_response())
}

async fn sign_out(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    if let Some(token) = presented_token(&headers, &state.store) {
        state.store.sign_out(&token).await?;
    }
    let mut response = Json(SuccessResponse { success: true }).into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&clear_cookie_value(&state.store)) {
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
    headers: HeaderMap,
    Json(body): Json<SendVerificationOtpRequest>,
) -> Result<Response, AuthRouteError> {
    // Rakazo keeps only sign-in codes open (TS `isUnusedEmailCodePath`,
    // index.ts:185-188 + hook :693): every other type is blocked with
    // Better Auth's NOT_FOUND before the handler — TS parity, not 501.
    match body.otp_type.as_deref() {
        Some("sign-in") | None => {}
        Some(_) => {
            return Err(AuthError::route_not_found().into());
        }
    }
    SignupPolicy::check_address(&body.email)?;
    let email = normalize_email(&body.email)?;
    state.limits.check_mail(MailKind::SignInCode, &email, &headers).await?;
    if let Ok(delivery) = state.mail.reserve() {
        let code = state
            .store
            .request_otp(&email, now_unix(), Some(&headers))
            .await?;
        delivery.submit(code.map(|code| sign_in_code_email(&email, &code)));
    }
    Ok(Json(SuccessResponse { success: true }).into_response())
}

async fn sign_in_email_otp(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<SignInEmailOtpRequest>,
) -> Result<Response, AuthError> {
    let (user, token, _, existing_account) = state
        .store
        .verify_otp_request(
            &body.email,
            &body.otp,
            body.name.as_deref(),
            now_unix(),
            Some(&headers),
        )
        .await?;
    let response = signed_in_response(&state.store, &user, token);
    if existing_account {
        return Ok(state.limits.with_browser_cookie(response, &state.store, &user, &headers, now_unix()));
    }
    Ok(response)
}

async fn request_password_reset(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<RequestPasswordResetRequest>,
) -> Result<Response, AuthRouteError> {
    let redirects = state.redirects()?;
    let target = match body.redirect_to.as_deref() {
        None | Some("") => redirects.web_url(RESET_PASSWORD_PATH)?,
        Some(value) => redirects
            .target(value)
            .ok_or_else(|| AuthError::new("INVALID_REDIRECT_URL", "Invalid redirectURL", 403))?,
    };
    SignupPolicy::check_address(&body.email)?;
    let email = normalize_email(&body.email)?;
    state.limits.check_mail(MailKind::PasswordReset, &email, &headers).await?;
    if let Ok(delivery) = state.mail.reserve() {
        let token = state
            .store
            .request_password_reset(&email, now_unix())
            .await?;
        delivery.submit(token.map(|token| {
            let url = password_reset_url(target, &token);
            password_reset_email(&email, url.as_str())
        }));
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
) -> Result<Response, AuthRouteError> {
    // Finish invalidating the local refusal even if the response is dropped.
    tokio::spawn(async move {
        state.store.reset_password_with_limits(&body.token, &body.new_password, now_unix, &state.limits).await
    }).await.map_err(|_| {
        tracing::error!("password reset task failed");
        AuthError::internal("Password reset task failed")
    })??;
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

pub(crate) async fn optional_session_user(
    store: &AuthStore,
    headers: &HeaderMap,
) -> Option<UserRecord> {
    let token = presented_token(headers, store)?;
    store
        .resolve_session_token(&token, now_unix())
        .await
        .ok()
        .flatten()
        .map(|(user, _)| user)
}

/// Session + user + raw token when the request carries a live one
/// (TS `sessionForAuthHook` shape for the reauth initiation guard).
async fn optional_session(
    store: &AuthStore,
    headers: &HeaderMap,
) -> Option<(UserRecord, SessionRecord, String)> {
    let token = presented_token(headers, store)?;
    let (user, session) = store
        .resolve_session_token(&token, now_unix())
        .await
        .ok()
        .flatten()?;
    Some((user, session, token))
}

pub(crate) async fn require_session(
    store: &AuthStore,
    headers: &HeaderMap,
) -> AuthResult<(UserRecord, SessionRecord)> {
    let token = presented_token(headers, store).ok_or_else(AuthError::unauthorized)?;
    store
        .resolve_session_token(&token, now_unix())
        .await?
        .ok_or_else(AuthError::unauthorized)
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

/// Finish failures answer with the Better Auth plugin's own errors,
/// never 501: whatever the verifier could not finish (options-only
/// verifier, or a stored credential with no usable native key) is a
/// failed verification from the client's point of view. The
/// unconfigured-plugin 404 stays with the `config().is_none()` guards
/// in the handlers, which run before finish is ever attempted.
fn registration_finish_error(error: PasskeyError) -> AuthError {
    match error {
        PasskeyError::Internal(detail) => AuthError::internal(detail),
        PasskeyError::InvalidResponse(_)
        | PasskeyError::VerificationFailed
        | PasskeyError::Unavailable => AuthError::failed_to_verify_registration(),
    }
}

fn authentication_finish_error(error: PasskeyError) -> AuthError {
    match error {
        PasskeyError::Internal(detail) => AuthError::internal(detail),
        PasskeyError::InvalidResponse(_)
        | PasskeyError::VerificationFailed
        | PasskeyError::Unavailable => AuthError::authentication_failed(),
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
    if let Ok(value) = axum::http::HeaderValue::from_str(&session_cookie_value(store, &signed)) {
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
    let (user, authorized) = require_session(&state.store, &headers).await?;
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
    let session = state
        .store
        .register_session_passkey(
            &record,
            &authorized.id,
            body.create_session == Some(true),
            now,
        )
        .await?;
    if let Some((raw_token, session)) = session {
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
    let (user, raw_token, session) = state
        .store
        .sign_in_with_passkey(&record, verified.new_counter, now)
        .await?;
    let payload = serde_json::json!({
        "session": session_json_with_token(&state.store, &session, &raw_token),
        "user": user_dto(&user),
    });
    let response = session_cookie_and_bearer(Json(payload).into_response(), &state.store, &raw_token);
    let mut response = state.limits.with_browser_cookie(response, &state.store, &user, &headers, now_unix());
    // mobile-passkey.ts after-hook on /passkey/verify-authentication.
    if let Some(challenge) = headers
        .get(MOBILE_CHALLENGE_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| is_mobile_challenge(value))
    {
        let code = random_b64url_token().map_err(|e| AuthError::internal(e.to_string()))?;
        // Durable handoff (H9b): the code lives in the shared verification
        // store under the TS logical prefix, value `{challenge, token}`
        // with the token in the Better Auth symmetric envelope. The
        // `x-mobile-passkey-code` header publishes only after the durable
        // create succeeds, so a client can never hold an unstored code.
        let signed_token = state.store.sign_token(&raw_token);
        let sealed_token = match ts_oauth_secret_from_env(|name| std::env::var(name).ok()) {
            Some(secret) => seal_ts_oauth_token(&secret, &signed_token),
            None => signed_token,
        };
        let value = serde_json::json!({
            "challenge": challenge,
            "token": sealed_token,
        })
        .to_string();
        state
            .store
            .create_verification(
                &format!("mobile-passkey-{code}"),
                &value,
                (now + MOBILE_CODE_EXPIRES_IN_SECONDS) * 1000,
                now * 1000,
            )
            .await?;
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
    let (user, session) = require_session(&state.store, &headers).await?;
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
        .rename_passkey(&record.id, name, &session, now_unix())
        .await?
        .ok_or_else(AuthError::failed_to_update_passkey)?;
    Ok(Json(serde_json::json!({ "passkey": credential_dto_json(&updated) })).into_response())
}

// ---------------------------------------------------------------------------
// Mobile-passkey browser flow (mobile-passkey.ts)
// ---------------------------------------------------------------------------

const MOBILE_PASSKEY_PATH: &str = "/api/auth/mobile-passkey";

/// POST /mobile-passkey/start -> `{url, verifier}` (PKCE pair).
async fn start_mobile_passkey(State(state): State<AuthState>) -> Result<Response, AuthError> {
    let service = state.store.passkey_service();
    let config = service
        .config()
        .ok_or_else(AuthError::passkey_not_configured)?;
    let verifier = random_b64url_token().map_err(|e| AuthError::internal(e.to_string()))?;
    let url = format!(
        "{}{MOBILE_PASSKEY_PATH}?challenge={}",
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
    // Atomic consume from the shared verification store (H9b): the row is
    // gone before expiry/challenge are judged, so a wrong verifier or an
    // expired code still spends it — TS `consumeVerificationValue`.
    let record = state
        .store
        .consume_verification(&format!("mobile-passkey-{code}"))
        .await?
        .ok_or_else(AuthError::invalid_sign_in_code)?;
    if record.expires_at_ms <= now_unix() * 1000 {
        return Err(AuthError::invalid_sign_in_code());
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&record.value).map_err(|_| AuthError::invalid_sign_in_code())?;
    let challenge = parsed
        .get("challenge")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(AuthError::invalid_sign_in_code)?;
    if !mobile_challenge_matches(challenge, verifier) {
        return Err(AuthError::invalid_sign_in_code());
    }
    let token_field = parsed
        .get("token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(AuthError::invalid_sign_in_code)?;
    let token = if is_ts_ciphertext(token_field) {
        let secret = ts_oauth_secret_from_env(|name| std::env::var(name).ok())
            .ok_or_else(AuthError::invalid_sign_in_code)?;
        open_ts_oauth_token(token_field, &secret)
            .ok_or_else(AuthError::invalid_sign_in_code)?
    } else {
        token_field.to_owned()
    };
    Ok(Json(serde_json::json!({ "token": token })).into_response())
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

// ---------------------------------------------------------------------------
// Social sign-in / account linking (social.ts, index.ts hooks,
// social-callback-protection.ts; Better Auth 1.7.30 core routes)
// ---------------------------------------------------------------------------

const OAUTH_STATE_COOKIE: &str = "better-auth.oauth_state";
const OAUTH_STATE_TTL_SECONDS: i64 = 10 * 60;
const SCIM_USER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const SCIM_GROUP_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
const SCIM_LIST_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
const SCIM_ERROR_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:Error";
#[allow(dead_code)]
const SCIM_PATCH_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:PatchOp";

#[derive(Debug, Deserialize)]
pub struct SocialInitiateQuery {
    #[serde(default)]
    pub provider: Option<String>,
}

fn body_str<'a>(body: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    body.get(key).and_then(|value| value.as_str())
}

fn redirect_uri_for(store: &AuthStore, provider_id: &str) -> String {
    format!(
        "{}/api/auth/callback/{}",
        store.base_url().trim_end_matches('/'),
        provider_id
    )
}

fn append_error_param(base: &str, error: &str) -> String {
    let (base, fragment) = base
        .split_once('#')
        .map_or((base, None), |(base, fragment)| (base, Some(fragment)));
    let separator = if base.contains('?') { '&' } else { '?' };
    let mut url = format!("{base}{separator}error={}", form_encode(error));
    if let Some(fragment) = fragment {
        url.push('#');
        url.push_str(fragment);
    }
    url
}

fn form_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn redirect_response(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

fn redirect_on_error(error_url: Option<&str>, error: &str) -> Response {
    let base = error_url
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "/api/auth/error".to_string());
    redirect_response(&append_error_param(&base, error))
}

/// Shared initiation for `/sign-in/social` and `/link-social`
/// (Better Auth handlers + rakazo before-hooks, index.ts:611-652).
async fn social_initiate(
    state: &AuthState,
    headers: &HeaderMap,
    body: &serde_json::Value,
    link: bool,
) -> Result<Response, AuthError> {
    let Some(provider_id) = body_str(body, "provider") else {
        return Err(AuthError::new("BAD_REQUEST", "Validation Error", 400));
    };
    let provider_id = provider_id.to_owned();
    // Rakazo hook: browser sign-in required for google/apple idToken.
    if body.get("idToken").is_some() && matches!(provider_id.as_str(), "google" | "apple") {
        return Err(AuthError::browser_sign_in_required());
    }
    // TS binds reauth server context only on `/sign-in/social`
    // (index.ts:627-652); `/link-social` ignores the flag.
    let reauthenticate = !link
        && body
            .pointer("/additionalData/reauthenticate")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
    if reauthenticate && provider_id != "oidc" {
        return Err(AuthError::forbidden_plain());
    }
    let mut reauth_user_id: Option<String> = None;
    let mut reauth_session_token: Option<String> = None;
    let mut reauth_account_ids: Vec<String> = Vec::new();
    if reauthenticate {
        let Some((session_user, _session, raw_token)) =
            optional_session(&state.store, headers).await
        else {
            return Err(AuthError::unauthorized());
        };
        if is_messaging_email(&session_user.email) {
            return Err(AuthError::unauthorized());
        }
        // Only currently-bound OIDC accounts may reauthenticate
        // (TS `isCurrentOidcAccount` over decrypted stored tokens).
        let accounts = state
            .store
            .oauth_accounts_for_user(&session_user.id)
            .await?;
        let issuer = state.store.oidc_config().map(|config| config.issuer);
        let current: Vec<String> = accounts
            .iter()
            .filter(|account| {
                account.provider_id == "oidc"
                    && is_current_oidc_account(
                        &account.account_id,
                        account.id_token.as_deref(),
                        issuer.as_deref(),
                    )
            })
            .map(|account| account.account_id.clone())
            .collect();
        if current.is_empty() || body.get("idToken").is_some() {
            return Err(AuthError::forbidden_plain());
        }
        reauth_user_id = Some(session_user.id.clone());
        reauth_session_token = Some(raw_token);
        reauth_account_ids = current;
    }
    let (link_user_id, link_session_id) = if link {
        let (user, session) = require_session(&state.store, headers).await?;
        (Some(user.id), Some(session.id))
    } else {
        (None, None)
    };
    let resolved = match state.store.resolve_provider(&provider_id).await {
        Ok(Some(resolved)) => resolved,
        Ok(None) => return Err(AuthError::provider_not_found()),
        Err(_) => {
            return Err(if provider_id == "oidc" {
                AuthError::sso_unavailable()
            } else {
                AuthError::provider_not_found()
            });
        }
    };
    // Direct OIDC id-token sign-in (google/apple blocked above).
    if let Some(id_token_body) = body.get("idToken") {
        return social_id_token_sign_in(state, &resolved, id_token_body, headers).await;
    }
    let redirects = state.redirects()?;
    let callback = |key| -> AuthResult<Option<String>> {
        body_str(body, key)
            .filter(|value| !value.is_empty())
            .map(|value| {
                redirects
                    .target(value)
                    .map(|url| url.to_string())
                    .ok_or_else(|| {
                        AuthError::new("INVALID_CALLBACK_URL", "Invalid callbackURL", 403)
                    })
            })
            .transpose()
    };
    let callback_url = callback("callbackURL")?.unwrap_or_else(|| state.store.base_url());
    let error_url = callback("errorCallbackURL")?;
    let new_user_url = callback("newUserCallbackURL")?;
    if let Some(params) = body.get("additionalParams").and_then(|v| v.as_object()) {
        const RESERVED: &[&str] = &[
            "client_id",
            "code_challenge",
            "code_challenge_method",
            "nonce",
            "redirect_uri",
            "request",
            "request_uri",
            "response_mode",
            "response_type",
            "scope",
            "state",
        ];
        if params
            .keys()
            .any(|key| RESERVED.contains(&key.to_lowercase().as_str()))
        {
            return Err(AuthError::new("BAD_REQUEST", "Validation Error", 400));
        }
    }
    let now = now_unix();
    let state_token = generate_session_token().map_err(|e| AuthError::internal(e.to_string()))?;
    let code_verifier = format!(
        "{}{}{}",
        random_b64url_token().map_err(|e| AuthError::internal(e.to_string()))?,
        random_b64url_token().map_err(|e| AuthError::internal(e.to_string()))?,
        random_b64url_token().map_err(|e| AuthError::internal(e.to_string()))?
    );
    let nonce = random_b64url_token().map_err(|e| AuthError::internal(e.to_string()))?;
    let pending = PendingOAuth {
        provider_id: provider_id.clone(),
        code_verifier: code_verifier.clone(),
        nonce: Some(nonce.clone()),
        callback_url: callback_url.clone(),
        error_url,
        new_user_url,
        link_user_id,
        link_session_id,
        reauth_user_id,
        reauth_session_token,
        reauth_account_ids,
        reauth_started_at_unix: if reauthenticate { Some(now) } else { None },
        expires_at_unix: now + OAUTH_STATE_TTL_SECONDS,
    };
    state.store.put_pending_oauth(state_token.clone(), pending);
    let redirect_uri = redirect_uri_for(&state.store, &provider_id);
    let mut params: Vec<(String, String)> = vec![
        ("client_id".into(), resolved.client_id.clone()),
        ("redirect_uri".into(), redirect_uri),
        ("state".into(), state_token.clone()),
        ("code_challenge".into(), pkce_s256_challenge(&code_verifier)),
        ("code_challenge_method".into(), "S256".into()),
        ("nonce".into(), nonce),
    ];
    let scopes = body
        .get("scopes")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| resolved.scopes.clone());
    params.push(("scope".into(), scopes.join(" ")));
    match provider_id.as_str() {
        "apple" => {
            params.push(("response_type".into(), "code id_token".into()));
            params.push(("response_mode".into(), "form_post".into()));
        }
        "google" => {
            params.push(("response_type".into(), "code".into()));
            params.push(("include_granted_scopes".into(), "true".into()));
        }
        "oidc" => {
            params.push(("response_type".into(), "code".into()));
            if reauthenticate {
                params.push(("prompt".into(), "login".into()));
                params.push(("max_age".into(), "0".into()));
            }
        }
        _ => params.push(("response_type".into(), "code".into())),
    }
    if let Some(login_hint) = body_str(body, "loginHint") {
        params.push(("login_hint".into(), login_hint.to_owned()));
    }
    if let Some(extra) = body.get("additionalParams").and_then(|v| v.as_object()) {
        for (key, value) in extra {
            if let Some(text) = value.as_str() {
                params.push((key.clone(), text.to_owned()));
            }
        }
    }
    let query = params
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!("{}?{}", resolved.authorize_url.trim_end_matches('?'), query);
    let disable_redirect = body
        .get("disableRedirect")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut response = Json(serde_json::json!({
        "url": url,
        "redirect": !disable_redirect,
    }))
    .into_response();
    let signed_state = state.store.sign_token(&state_token);
    if let Ok(value) = axum::http::HeaderValue::from_str(&format!(
        "{OAUTH_STATE_COOKIE}={signed_state}; Path=/; HttpOnly; SameSite=Lax; Max-Age={OAUTH_STATE_TTL_SECONDS}"
    )) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    if !disable_redirect && let Ok(value) = axum::http::HeaderValue::from_str(&url) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    Ok(response)
}

async fn sign_in_social(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, AuthError> {
    social_initiate(&state, &headers, &body, false).await
}

async fn link_social(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, AuthError> {
    social_initiate(&state, &headers, &body, true).await
}

/// OIDC direct id-token sign-in (the one id-token branch rakazo does
/// not block; core remaps link errors to 401 `OAUTH_LINK_ERROR`).
async fn social_id_token_sign_in(
    state: &AuthState,
    resolved: &ResolvedProvider,
    id_token_body: &serde_json::Value,
    headers: &HeaderMap,
) -> Result<Response, AuthError> {
    let token = id_token_body
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let expected_nonce = id_token_body.get("nonce").and_then(|v| v.as_str());
    let Some(claims) = verify_id_token(
        state.store.gateway().as_ref(),
        resolved,
        &token,
        expected_nonce,
        now_unix(),
        false,
    )
    .await
    else {
        return Err(AuthError::new("UNAUTHORIZED", "Invalid token", 401));
    };
    let profile = profile_from_claims(
        resolved,
        &claims,
        &OAuthTokens {
            id_token: Some(token),
            access_token: id_token_body
                .get("accessToken")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            refresh_token: id_token_body
                .get("refreshToken")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            scope: None,
        },
        false,
        None,
        None,
    );
    let Some(profile) = profile else {
        return Err(AuthError::new(
            "UNAUTHORIZED",
            "Failed to get user info",
            401,
        ));
    };
    if profile.email.is_none() {
        return Err(AuthError::new("UNAUTHORIZED", "User email not found", 401));
    }
    match state
        .store
        .complete_oauth(&profile, None, now_unix(), headers)
        .await
    {
        Ok(SocialOutcome::SignedIn {
            user, raw_token, new_user, ..
        }) => {
            let signed = state.store.sign_token(&raw_token);
            let mut response = Json(serde_json::json!({
                "redirect": false,
                "token": signed,
                "user": user_dto(&user),
            }))
            .into_response();
            response = session_cookie_and_bearer(response, &state.store, &raw_token);
            if !new_user {
                response = state.limits.with_browser_cookie(response, &state.store, &user, headers, now_unix());
            }
            Ok(response)
        }
        Ok(SocialOutcome::Linked { .. }) => Err(AuthError::internal("unexpected link outcome")),
        Err(error) => {
            if error.0 == "EMAIL_VERIFICATION_REQUIRED" {
                Err(AuthError::new(
                    "EMAIL_NOT_VERIFIED",
                    "Email not verified",
                    403,
                ))
            } else {
                Err(AuthError::new("OAUTH_LINK_ERROR", error.0, 401))
            }
        }
    }
}

/// Verify an RS256 id token against the provider JWKS (signature,
/// issuer, audience, expiry, nonce; Apple allows sha256 nonce form).
async fn verify_id_token(
    gateway: &dyn SocialGateway,
    provider: &ResolvedProvider,
    token: &str,
    expected_nonce: Option<&str>,
    now_unix: i64,
    apple_nonce_forms: bool,
) -> Option<serde_json::Value> {
    let claims = decode_jwt_payload(token)?;
    let header = decode_jwt_header(token)?;
    if header.get("alg").and_then(|v| v.as_str()) != Some("RS256") {
        return None;
    }
    let keys = gateway.fetch_jwks(provider).await.ok()?;
    let kid = header.get("kid").and_then(|v| v.as_str());
    let signature_ok = keys.iter().any(|key| {
        if let Some(kid) = kid
            && key.get("kid").and_then(|v| v.as_str()) != Some(kid)
        {
            return false;
        }
        verify_rs256(key, token)
    });
    if !signature_ok {
        return None;
    }
    let issuer = claims.get("iss")?.as_str()?;
    if !provider.issuers.iter().any(|expected| expected == issuer) {
        return None;
    }
    let audience = claims.get("aud");
    let audience_ok = match audience {
        Some(serde_json::Value::String(text)) => text == &provider.audience,
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .any(|item| item.as_str() == Some(provider.audience.as_str())),
        _ => false,
    };
    if !audience_ok {
        return None;
    }
    let exp = claims.get("exp")?.as_i64()?;
    if now_unix >= exp {
        return None;
    }
    if let Some(expected) = expected_nonce {
        let nonce = claims.get("nonce").and_then(|v| v.as_str())?;
        let exact = nonce == expected;
        let hashed = if apple_nonce_forms {
            let digest = {
                use sha2::{Digest, Sha256};
                Sha256::digest(expected.as_bytes())
            };
            use base64::Engine;
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest) == nonce
        } else {
            false
        };
        if !exact && !hashed {
            return None;
        }
    }
    Some(claims)
}

fn decode_jwt_part(token: &str, index: usize) -> Option<Vec<u8>> {
    use base64::Engine;
    let part = token.split('.').nth(index)?;
    let mut padded = part.replace('-', "+").replace('_', "/");
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()
}

fn decode_jwt_header(token: &str) -> Option<serde_json::Value> {
    serde_json::from_slice(&decode_jwt_part(token, 0)?).ok()
}

fn decode_jwt_payload(token: &str) -> Option<serde_json::Value> {
    serde_json::from_slice(&decode_jwt_part(token, 1)?).ok()
}

fn verify_rs256(jwk: &serde_json::Value, token: &str) -> bool {
    use base64::Engine;
    let Some(n_text) = jwk.get("n").and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(e_text) = jwk.get("e").and_then(|v| v.as_str()) else {
        return false;
    };
    let decode = |text: &str| -> Option<Vec<u8>> {
        let mut padded = text.replace('-', "+").replace('_', "/");
        while !padded.len().is_multiple_of(4) {
            padded.push('=');
        }
        base64::engine::general_purpose::STANDARD
            .decode(padded)
            .ok()
    };
    let (Some(n), Some(e)) = (decode(n_text), decode(e_text)) else {
        return false;
    };
    let Some(signature_part) = token.rsplit('.').next() else {
        return false;
    };
    let Some(signature) = decode(signature_part) else {
        return false;
    };
    let signing_input = token.rsplit_once('.').map(|(input, _)| input.to_owned());
    let Some(signing_input) = signing_input else {
        return false;
    };
    let key = ring::signature::RsaPublicKeyComponents { n: &n, e: &e };
    key.verify(
        &ring::signature::RSA_PKCS1_2048_8192_SHA256,
        signing_input.as_bytes(),
        &signature,
    )
    .is_ok()
}

/// Map verified claims to a profile per provider (google
/// `mapProfileToUser`, Apple `appleUserInfo`, OIDC claims).
fn profile_from_claims(
    provider: &ResolvedProvider,
    claims: &serde_json::Value,
    tokens: &OAuthTokens,
    authenticated_link: bool,
    apple_user_param: Option<&serde_json::Value>,
    _stored: Option<&StoredAppleUser>,
) -> Option<OAuthProfile> {
    let provider_id = provider.id.as_str();
    let text = |key: &str| {
        claims
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    match provider_id {
        "google" => {
            let subject = text("sub")?;
            let raw_verified = strict_true(claims.get("email_verified"));
            let hosted = google_email_verified(
                claims.get("email").and_then(|v| v.as_str()),
                raw_verified,
                claims.get("hd").and_then(|v| v.as_str()),
            );
            let email_verified = hosted || (raw_verified && authenticated_link);
            Some(OAuthProfile {
                provider_id: "google".into(),
                account_id: subject,
                email: text("email"),
                name: text("name").unwrap_or_default(),
                image: text("picture"),
                email_verified,
                provider_hosted_verified: hosted,
                tokens: tokens.clone(),
            })
        }
        "apple" => {
            // Stored lookup is applied by the caller before this
            // helper via `apple_profile_with_stored`; the plain path
            // (shared with id-token branch rejection) resolves here.
            let info = apple_user_info(claims, apple_user_param, None, authenticated_link)?;
            Some(OAuthProfile {
                provider_id: "apple".into(),
                account_id: info.subject,
                email: info.email,
                name: info.name,
                image: None,
                email_verified: info.email_verified,
                provider_hosted_verified: info.email_verified,
                tokens: tokens.clone(),
            })
        }
        "oidc" => {
            let subject = text("sub")?;
            let issuer = provider.issuers.first().cloned().unwrap_or_default();
            let account_id = oidc_account_subject(&issuer, &subject);
            Some(OAuthProfile {
                provider_id: "oidc".into(),
                account_id,
                email: text("email"),
                name: text("name").unwrap_or_default(),
                image: text("picture"),
                email_verified: oidc_email_verified(
                    claims,
                    provider.email_verified_claim.as_deref(),
                ),
                provider_hosted_verified: false,
                tokens: tokens.clone(),
            })
        }
        _ => None,
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct OAuthCallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub iss: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
}

fn oauth_state_cookie(headers: &HeaderMap, store: &AuthStore) -> Option<String> {
    let cookie = headers.get("cookie")?.to_str().ok()?;
    for part in cookie.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        if name.trim() == OAUTH_STATE_COOKIE || name.trim() == "__Secure-better-auth.oauth_state" {
            let value = value.trim();
            if !value.is_empty() {
                return store.raw_session_token(value);
            }
        }
    }
    None
}

/// POST callback bounce (Apple `form_post`): Better Auth redirects
/// POST to GET on the same callback path with merged params.
async fn oauth_callback_post(
    Path(provider_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if !matches!(provider_id.as_str(), "apple" | "google" | "oidc") {
        return AuthError::provider_not_found().into_response();
    }
    let mut params = form;
    for (key, value) in query {
        params.insert(key, value);
    }
    let encoded = params
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    redirect_response(&format!("/api/auth/callback/{provider_id}?{encoded}"))
}

/// GET callback: consume state+marker once, exchange the code,
/// verify the id token, resolve the account, redirect.
async fn oauth_callback(
    State(state): State<AuthState>,
    Path(provider_id): Path<String>,
    Query(query): Query<OAuthCallbackQuery>,
    headers: HeaderMap,
) -> Response {
    let now = now_unix();
    let Some(state_token) = query.state.clone() else {
        return redirect_on_error(None, "state_not_found");
    };
    // State cookie must match the state param (Better Auth generic
    // state security binding; the mobile proxy forwards it).
    if let Some(cookie_state) = oauth_state_cookie(&headers, &state.store)
        && cookie_state != state_token
    {
        return redirect_on_error(None, "state_mismatch");
    }
    let Some(pending) = state.store.take_pending_oauth(&state_token, now) else {
        return redirect_on_error(None, "state_not_found");
    };
    if let Some(error) = &query.error {
        let code = match error.as_str() {
            "access_denied" => "access_denied",
            "temporarily_unavailable" => "temporarily_unavailable",
            _ => "oauth_provider_error",
        };
        return redirect_on_error(pending.error_url.as_deref(), code);
    }
    let Some(code) = query.code.clone() else {
        return redirect_on_error(pending.error_url.as_deref(), "no_code");
    };
    if pending.provider_id != provider_id {
        return redirect_on_error(pending.error_url.as_deref(), "oauth_provider_not_found");
    }
    let resolved = match state.store.resolve_provider(&provider_id).await {
        Ok(Some(resolved)) => resolved,
        _ => {
            return redirect_on_error(pending.error_url.as_deref(), "oauth_provider_not_found");
        }
    };
    if let (Some(iss), Some(expected)) = (&query.iss, resolved.issuers.first())
        && iss != expected
    {
        return redirect_on_error(pending.error_url.as_deref(), "issuer_mismatch");
    }
    // Nonce-binding marker (social-callback-protection): pending
    // state consumption above is the single-use claim.
    let Some(expected_nonce) = pending.nonce.clone() else {
        return redirect_on_error(pending.error_url.as_deref(), "nonce_binding_missing");
    };
    let redirect_uri = redirect_uri_for(&state.store, &provider_id);
    let tokens = match state
        .store
        .gateway()
        .exchange_code(&resolved, &code, &pending.code_verifier, &redirect_uri, now)
        .await
    {
        Ok(tokens) => tokens,
        Err(_) => {
            return redirect_on_error(pending.error_url.as_deref(), "invalid_code");
        }
    };
    let Some(id_token) = tokens.id_token.clone() else {
        return redirect_on_error(pending.error_url.as_deref(), "unable_to_get_user_info");
    };
    let Some(claims) = verify_id_token(
        state.store.gateway().as_ref(),
        &resolved,
        &id_token,
        Some(&expected_nonce),
        now,
        provider_id == "apple",
    )
    .await
    else {
        return redirect_on_error(pending.error_url.as_deref(), "unable_to_get_user_info");
    };
    // OIDC reauthentication (oidc.ts getUserInfo): the verified
    // subject must name a currently-bound account of the session
    // that started this flow, that session must still be live, and
    // the signed auth_time must be fresh for this request. The
    // proof expiry rides on auth_time, skew-capped (see below).
    let mut reauth_expires_at_ms: Option<i64> = None;
    if provider_id == "oidc"
        && let Some(expected_user) = pending.reauth_user_id.as_deref()
    {
        let account_id = claims
            .get("sub")
            .and_then(|v| v.as_str())
            .filter(|sub| !sub.trim().is_empty())
            .map(|sub| {
                oidc_account_subject(
                    resolved
                        .issuers
                        .first()
                        .map(String::as_str)
                        .unwrap_or_default(),
                    sub,
                )
            });
        let account_ok = match &account_id {
            Some(account_id) => {
                pending.reauth_account_ids.iter().any(|id| id == account_id)
                    && matches!(
                        state.store.oauth_account("oidc", account_id).await,
                        Ok(Some(account)) if account.user_id == expected_user
                    )
            }
            None => false,
        };
        let session_ok = match &pending.reauth_session_token {
            Some(token) => matches!(
                state.store.resolve_session_token(token, now).await,
                Ok(Some((user, _))) if user.id == expected_user
            ),
            None => false,
        };
        let auth_time = claims
            .get("auth_time")
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite());
        let fresh = match (pending.reauth_started_at_unix, auth_time) {
            (Some(started_at), Some(auth_time)) => oidc_auth_time_fresh(auth_time, started_at, now),
            _ => false,
        };
        if !account_ok || !session_ok || !fresh {
            return redirect_on_error(pending.error_url.as_deref(), "unable_to_get_user_info");
        }
        reauth_expires_at_ms =
            auth_time.map(|auth_time| oidc_proof_expiry_ms(auth_time, now as f64));
    }
    let authenticated_link = pending.link_user_id.is_some();
    let profile = if provider_id == "apple" {
        match apple_profile_for_callback(
            &state,
            &claims,
            &tokens,
            query.user.as_deref(),
            authenticated_link,
        )
        .await
        {
            Some(profile) => profile,
            None => {
                return redirect_on_error(pending.error_url.as_deref(), "unable_to_get_user_info");
            }
        }
    } else {
        match profile_from_claims(&resolved, &claims, &tokens, authenticated_link, None, None) {
            Some(profile) => profile,
            None => {
                return redirect_on_error(pending.error_url.as_deref(), "unable_to_get_user_info");
            }
        }
    };
    if profile.email.is_none() {
        return redirect_on_error(pending.error_url.as_deref(), "email_not_found");
    }
    let outcome = match (
        pending.link_user_id.as_deref(),
        pending.link_session_id.as_deref(),
    ) {
        (Some(user_id), Some(session_id)) => {
            state
                .store
                .complete_oauth_link(&profile, user_id, Some(session_id), now)
                .await
        }
        (None, None) => {
            state
                .store
                .complete_oauth(&profile, None, now, &headers)
                .await
        }
        _ => Err(SocialCallbackError("unable_to_link_account")),
    };
    match outcome {
        Ok(SocialOutcome::SignedIn {
            user,
            raw_token,
            session,
            new_user,
            ..
        }) => {
            // Fresh-reauth proof for the new session (index.ts
            // session-after hook): only a sign-in landing on the
            // user who started the flow, inside the auth_time window.
            // Fail closed on record error: no proof row, sensitive
            // routes refuse.
            if let (Some(expires_at_ms), Some(expected_user)) =
                (reauth_expires_at_ms, pending.reauth_user_id.as_deref())
                && user.id == expected_user
                && expires_at_ms > now_ms()
                && let Err(error) = state
                    .store
                    .record_oidc_proof(&session.id, &user.id, expires_at_ms, now_ms())
                    .await
            {
                tracing::error!(code = error.code, "failed to record OIDC reauth proof");
            }
            let target = if new_user {
                pending
                    .new_user_url
                    .clone()
                    .unwrap_or_else(|| pending.callback_url.clone())
            } else {
                pending.callback_url.clone()
            };
            let response = session_cookie_and_bearer(redirect_response(&target), &state.store, &raw_token);
            if new_user {
                response
            } else {
                state.limits.with_browser_cookie(response, &state.store, &user, &headers, now_unix())
            }
        }
        Ok(SocialOutcome::Linked { .. }) => redirect_response(&pending.callback_url),
        Err(SocialCallbackError(code)) => redirect_on_error(pending.error_url.as_deref(), code),
    }
}

async fn apple_profile_for_callback(
    state: &AuthState,
    claims: &serde_json::Value,
    tokens: &OAuthTokens,
    user_json: Option<&str>,
    authenticated_link: bool,
) -> Option<OAuthProfile> {
    let subject = claims.get("sub")?.as_str()?.trim().to_owned();
    if subject.is_empty() {
        return None;
    }
    let user_param: Option<serde_json::Value> =
        user_json.and_then(|text| serde_json::from_str(text).ok());
    // Stored fallback only when the claim omits the email
    // (social.ts): look the subject's account up by provider+subject.
    let stored = if claims
        .get("email")
        .and_then(|v| v.as_str())
        .is_none_or(|e| e.trim().is_empty())
    {
        match state.store.oauth_account("apple", &subject).await {
            Ok(Some(account)) => match state.store.get_user_by_id(&account.user_id).await {
                Ok(Some(user)) => Some(StoredAppleUser {
                    email: user.email,
                    email_verified: user.email_verified,
                    name: user.name,
                }),
                _ => None,
            },
            _ => None,
        }
    } else {
        None
    };
    let info = apple_user_info(
        claims,
        user_param.as_ref(),
        stored.as_ref(),
        authenticated_link,
    )?;
    Some(OAuthProfile {
        provider_id: "apple".into(),
        account_id: info.subject,
        email: info.email,
        name: info.name,
        image: None,
        email_verified: info.email_verified,
        provider_hosted_verified: info.email_verified,
        tokens: tokens.clone(),
    })
}

#[derive(Debug, Deserialize)]
pub struct ExpoProxyQuery {
    #[serde(rename = "authorizationURL", default)]
    pub authorization_url: Option<String>,
    #[serde(default)]
    pub oauth_state: Option<String>,
}

const EXPO_PROXY_HTML: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<title>Continue signing in</title></head>
<body><p><a id="continue" href="#">Continue signing in</a></p>
<script>document.getElementById("continue").href=new URLSearchParams(location.search).get("authorizationURL")||"#";location.replace(document.getElementById("continue").href);</script>
</body></html>"##;

/// Mobile expo authorization proxy: only a configured provider's
/// real authorization endpoint may be opened (index.ts hook:
/// `BAD_REQUEST "Invalid authorizationURL"`).
async fn expo_authorization_proxy(
    State(state): State<AuthState>,
    Query(query): Query<ExpoProxyQuery>,
) -> Result<Response, AuthError> {
    let authorization_url = query.authorization_url.unwrap_or_default();
    let actual = redirects::absolute_url(&authorization_url)
        .ok_or_else(|| AuthError::new("BAD_REQUEST", "Invalid authorizationURL", 400))?;
    let mut valid = false;
    let social = state.store.social_config();
    if let Some(social) = &social {
        for provider in &social.providers {
            if is_builtin_authorization_url(provider.id(), &authorization_url) {
                valid = true;
            }
        }
    }
    if !valid
        && state.store.oidc_config().is_some()
        && let Ok(Some(resolved)) = state.store.resolve_provider("oidc").await
    {
        valid = redirects::absolute_url(&resolved.authorize_url).is_some_and(|expected| {
            actual.origin() == expected.origin() && actual.path() == expected.path()
        });
    }
    if !valid {
        return Err(AuthError::new(
            "BAD_REQUEST",
            "Invalid authorizationURL",
            400,
        ));
    }
    let mut response = (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        EXPO_PROXY_HTML,
    )
        .into_response();
    if let Some(oauth_state) = query.oauth_state.filter(|value| !value.trim().is_empty()) {
        let signed = state.store.sign_token(oauth_state.trim());
        if let Ok(value) = axum::http::HeaderValue::from_str(&format!(
            "{OAUTH_STATE_COOKIE}={signed}; Path=/; HttpOnly; SameSite=Lax; Max-Age={OAUTH_STATE_TTL_SECONDS}"
        )) {
            response.headers_mut().insert(header::SET_COOKIE, value);
        }
    }
    Ok(response)
}

/// `GET /capabilities` (apps/api `auth-capabilities.ts`): providers
/// are the social surface; remaining fields mirror the TS defaults
/// for the options enabled by the deployment.
async fn auth_capabilities(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> AuthResult<Response> {
    let oidc = state.store.oidc_config();
    let providers = public_sign_in_providers(
        state.store.social_config().as_ref(),
        oidc.as_ref().map(|config| config.name.as_str()),
    );
    let password_enabled = state.store.signup_policy.password_enabled();
    let password_mail = password_enabled && state.store.email_enabled();
    let passkeys = state.store.passkey_service();
    let rp = passkeys.config();
    let passkey_sign_in_url = rp
        .map(|config| {
            redirects::absolute_url(&config.web_origin)
                .and_then(|url| url.join(MOBILE_PASSKEY_PATH).ok())
                .ok_or_else(|| AuthError::internal("Invalid passkey web origin"))
        })
        .transpose()?;
    let reset_url = if password_mail {
        Some(state.redirects()?.web_url(RESET_PASSWORD_PATH)?)
    } else {
        None
    };
    let mut capabilities = serde_json::json!({
        "sso": oidc.map(|config| serde_json::json!({ "name": config.name, "availability": "available" })),
        "providers": providers,
        "passwordAuth": password_enabled,
        "passwordReset": password_mail,
        "resetUrl": reset_url.as_ref().map(url::Url::as_str),
        "emailCode": password_mail,
        "billing": false,
        "passkeyRpId": rp.map(|config| config.rp_id.as_str()),
        "passkeySignInUrl": passkey_sign_in_url.as_ref().map(url::Url::as_str),
        "crispWebsiteId": serde_json::Value::Null,
        "demoAccount": serde_json::Value::Null,
    });
    if state.store.signup_policy.is_desktop() {
        capabilities["registrationOpen"] =
            state.store.signup_policy.enabled_for(Some(&headers)).into();
    }
    Ok(Json(capabilities).into_response())
}

// ---------------------------------------------------------------------------
// SCIM 2.0 directory (directory.ts + @better-auth/scim routes;
// operator token scopes: users read/write only)
// ---------------------------------------------------------------------------

fn scim_error_response(
    status: u16,
    detail: &str,
    scim_type: Option<&str>,
    extra_headers: &[(axum::http::HeaderName, axum::http::HeaderValue)],
) -> Response {
    let mut body = serde_json::json!({
        "schemas": [SCIM_ERROR_SCHEMA],
        "status": status.to_string(),
        "detail": detail,
    });
    if let Some(scim_type) = scim_type {
        body["scimType"] = serde_json::json!(scim_type);
    }
    let mut response = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        [(header::CONTENT_TYPE, "application/scim+json")],
        Json(body),
    )
        .into_response();
    for (name, value) in extra_headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

fn scim_json_response(status: StatusCode, body: serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/scim+json")],
        Json(body),
    )
        .into_response()
}

fn scim_resource_json(store: &AuthStore, record: &ScimUserRecord) -> serde_json::Value {
    let mut name = serde_json::json!({ "formatted": record.display_name });
    if let Some(given) = &record.given_name {
        name["givenName"] = serde_json::json!(given);
    }
    if let Some(family) = &record.family_name {
        name["familyName"] = serde_json::json!(family);
    }
    let mut resource = serde_json::json!({
        "schemas": [SCIM_USER_SCHEMA],
        "id": record.id,
        "userName": record.user_name,
        "name": name,
        "displayName": record.display_name,
        "emails": [{ "value": record.primary_email, "type": "work", "primary": true }],
        "active": record.active,
        "meta": {
            "resourceType": "User",
            "created": iso_ms(record.created_at_ms),
            "lastModified": iso_ms(record.updated_at_ms),
            "location": format!("{}/api/auth/scim/v2/Users/{}", store.base_url().trim_end_matches('/'), record.id),
        },
    });
    if let Some(external_id) = &record.external_id {
        resource["externalId"] = serde_json::json!(external_id);
    }
    resource
}

fn scim_primary_email(body: &serde_json::Value) -> Option<String> {
    let emails = body.get("emails").and_then(|v| v.as_array())?;
    let primary = emails
        .iter()
        .find(|entry| entry.get("primary").and_then(|v| v.as_bool()) == Some(true))
        .or_else(|| emails.first())?;
    primary
        .get("value")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn scim_display_name(
    body: &serde_json::Value,
    user_name: &str,
) -> (String, Option<String>, Option<String>) {
    let given = body
        .pointer("/name/givenName")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let family = body
        .pointer("/name/familyName")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let formatted = body
        .pointer("/name/formatted")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let from_parts = match (&given, &family) {
        (Some(g), Some(f)) => format!("{g} {f}"),
        (Some(g), None) => g.clone(),
        (None, Some(f)) => f.clone(),
        (None, None) => String::new(),
    };
    let raw = body
        .get("displayName")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .or_else(|| formatted.clone())
        .filter(|value| !value.is_empty())
        .unwrap_or(from_parts);
    let display = display_name(Some(&raw), "");
    let display = if display.is_empty() {
        user_name.split('@').next().unwrap_or(user_name).to_string()
    } else {
        display
    };
    (display, given, family)
}

async fn scim_apply_active(
    store: &AuthStore,
    user_id: &str,
    active: bool,
    now_unix: i64,
) -> AuthResult<()> {
    store.set_user_active(user_id, active, now_unix).await?;
    Ok(())
}

/// Apply a replacement email (PUT/PATCH): changed address drops the
/// verified flag until proven again (rakazo directory test).
async fn scim_apply_email_change(
    store: &AuthStore,
    user: &UserRecord,
    new_email: &str,
    now_unix: i64,
) -> Result<(), Response> {
    let normalized = new_email.trim().to_lowercase();
    if is_messaging_email(&normalized) {
        return Err(scim_error_response(
            400,
            "Email is not available",
            Some("invalidValue"),
            &[],
        ));
    }
    if normalize_email(&normalized).is_err() {
        return Err(scim_error_response(
            400,
            "Invalid email address",
            Some("invalidValue"),
            &[],
        ));
    }
    if normalized == user.email.to_lowercase() {
        return Ok(());
    }
    let collisions = store.users_by_email_matches(&normalized).await;
    match collisions {
        Ok(matches) if matches.iter().any(|other| other.id != user.id) => {
            return Err(scim_error_response(
                409,
                "The email is already in use",
                Some("uniqueness"),
                &[],
            ));
        }
        Ok(_) => {}
        Err(error) => return Err(error.into_response()),
    }
    match store
        .update_user_fields(
            &user.id,
            Some(&normalized),
            Some(false),
            None,
            None,
            now_unix,
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if error.code == "USER_ALREADY_EXISTS_USE" => Err(scim_error_response(
            409,
            "The email is already in use",
            Some("uniqueness"),
            &[],
        )),
        Err(error) => Err(error.into_response()),
    }
}

fn parse_pagination(query: &HashMap<String, String>) -> (usize, usize) {
    let start_index: usize = query
        .get("startIndex")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    let count: usize = query
        .get("count")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100)
        .min(100);
    (start_index, count)
}

async fn scim_dispatch(
    state: &AuthState,
    method: axum::http::Method,
    rest: &str,
    query: &HashMap<String, String>,
    body_bytes: &[u8],
    headers: &HeaderMap,
) -> Response {
    let store = &state.store;
    let www_authenticate = [(
        header::WWW_AUTHENTICATE,
        axum::http::HeaderValue::from_static("Bearer realm=\"SCIM\""),
    )];
    let access = match DirectoryAccess::authenticate(store, headers) {
        Ok(access) => access,
        Err(DirectoryAuthError::Disabled) => {
            return AuthError::new("NOT_FOUND", "Auth route not found", 404).into_response();
        }
        Err(DirectoryAuthError::MissingToken) => {
            return scim_error_response(
                401,
                "SCIM bearer token is required",
                None,
                &www_authenticate,
            );
        }
        Err(DirectoryAuthError::InvalidToken) => {
            return scim_error_response(401, "Invalid SCIM bearer token", None, &www_authenticate);
        }
    };
    let is_group = rest.contains("Groups");
    let write = !matches!(method, axum::http::Method::GET | axum::http::Method::HEAD);
    let required_scope = match (is_group, write) {
        (true, true) => "scim.groups.write",
        (true, false) => "scim.groups.read",
        (false, true) => "scim.users.write",
        (false, false) => "scim.users.read",
    };
    if is_group {
        return scim_error_response(
            403,
            &format!("The SCIM bearer token is missing the {required_scope} scope"),
            None,
            &[],
        );
    }
    // Media + JSON gate for body mutations (plugin onRequest);
    // DELETE carries no body.
    let mut json_body: Option<serde_json::Value> = None;
    let has_body = matches!(
        method,
        axum::http::Method::POST | axum::http::Method::PUT | axum::http::Method::PATCH
    );
    if has_body {
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_lowercase();
        if !content_type.contains("application/scim+json")
            && !content_type.contains("application/json")
        {
            return scim_error_response(
                415,
                "SCIM requests must use application/scim+json or application/json",
                None,
                &[],
            );
        }
        match serde_json::from_slice(body_bytes) {
            Ok(value) => json_body = Some(value),
            Err(_) => {
                return scim_error_response(
                    400,
                    "SCIM request body must contain valid JSON",
                    Some("invalidSyntax"),
                    &[],
                );
            }
        }
    }
    let now = now_unix();
    let now_ms = now * 1000;
    let base = store.base_url().trim_end_matches('/').to_string();
    match (method.as_str(), rest) {
        ("GET", "ServiceProviderConfig") => scim_json_response(
            StatusCode::OK,
            serde_json::json!({
                "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ServiceProviderConfig"],
                "patch": { "supported": true },
                "bulk": { "supported": false, "maxOperations": 0, "maxPayloadSize": 0 },
                "filter": { "supported": true, "maxResults": 100 },
                "changePassword": { "supported": false },
                "sort": { "supported": false },
                "etag": { "supported": false },
                "authenticationSchemes": [{
                    "name": "OAuth Bearer Token",
                    "description": "Authentication using a bearer token in the Authorization header.",
                    "specUri": "https://www.rfc-editor.org/info/rfc6750",
                    "type": "oauthbearertoken",
                    "primary": true,
                }],
                "meta": {
                    "resourceType": "ServiceProviderConfig",
                    "location": format!("{base}/api/auth/scim/v2/ServiceProviderConfig"),
                },
            }),
        ),
        ("GET", "ResourceTypes") => scim_json_response(
            StatusCode::OK,
            serde_json::json!({
                "schemas": [SCIM_LIST_SCHEMA],
                "totalResults": 2,
                "startIndex": 1,
                "itemsPerPage": 2,
                "Resources": [
                    { "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ResourceType"], "id": "User", "name": "User", "endpoint": "/Users", "description": "User Account", "schema": SCIM_USER_SCHEMA, "schemaExtensions": [], "meta": { "resourceType": "ResourceType", "location": format!("{base}/api/auth/scim/v2/ResourceTypes/User") } },
                    { "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ResourceType"], "id": "Group", "name": "Group", "endpoint": "/Groups", "description": "Group", "schema": SCIM_GROUP_SCHEMA, "schemaExtensions": [], "meta": { "resourceType": "ResourceType", "location": format!("{base}/api/auth/scim/v2/ResourceTypes/Group") } },
                ],
            }),
        ),
        ("GET", _) if rest.starts_with("ResourceTypes/") => {
            let id = rest.trim_start_matches("ResourceTypes/");
            let known = match id {
                "User" => Some(("User", "/Users", "User Account", SCIM_USER_SCHEMA)),
                "Group" => Some(("Group", "/Groups", "Group", SCIM_GROUP_SCHEMA)),
                _ => None,
            };
            match known {
                Some((name, endpoint, description, schema)) => scim_json_response(
                    StatusCode::OK,
                    serde_json::json!({
                        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ResourceType"],
                        "id": name, "name": name, "endpoint": endpoint,
                        "description": description, "schema": schema,
                        "schemaExtensions": [],
                        "meta": { "resourceType": "ResourceType", "location": format!("{base}/api/auth/scim/v2/ResourceTypes/{name}") },
                    }),
                ),
                None => scim_error_response(404, "Resource type not found", None, &[]),
            }
        }
        ("GET", "Schemas") => scim_json_response(
            StatusCode::OK,
            serde_json::json!({
                "schemas": [SCIM_LIST_SCHEMA],
                "totalResults": 2,
                "startIndex": 1,
                "itemsPerPage": 2,
                "Resources": [
                    { "schemas": ["urn:ietf:params:scim:schemas:core:2.0:Schema"], "id": SCIM_USER_SCHEMA, "name": "User", "description": "User Account", "attributes": [], "meta": { "resourceType": "Schema", "location": format!("{base}/api/auth/scim/v2/Schemas/{SCIM_USER_SCHEMA}") } },
                    { "schemas": ["urn:ietf:params:scim:schemas:core:2.0:Schema"], "id": SCIM_GROUP_SCHEMA, "name": "Group", "description": "Group", "attributes": [], "meta": { "resourceType": "Schema", "location": format!("{base}/api/auth/scim/v2/Schemas/{SCIM_GROUP_SCHEMA}") } },
                ],
            }),
        ),
        ("GET", _) if rest.starts_with("Schemas/") => {
            let id = rest.trim_start_matches("Schemas/");
            let known = match id {
                SCIM_USER_SCHEMA => Some("User"),
                SCIM_GROUP_SCHEMA => Some("Group"),
                _ => None,
            };
            match known {
                Some(name) => scim_json_response(
                    StatusCode::OK,
                    serde_json::json!({
                        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:Schema"],
                        "id": id, "name": name, "description": name, "attributes": [],
                        "meta": { "resourceType": "Schema", "location": format!("{base}/api/auth/scim/v2/Schemas/{id}") },
                    }),
                ),
                None => scim_error_response(404, "Schema not found", None, &[]),
            }
        }
        ("POST", "Users") => {
            let body = json_body.unwrap_or(serde_json::Value::Null);
            scim_create_user(state, &access, &body, now, now_ms).await
        }
        ("GET", "Users") => {
            let all = match store.scim_list_users().await {
                Ok(rows) => rows,
                Err(error) => return error.into_response(),
            };
            let filtered: Vec<ScimUserRecord> = match query.get("filter") {
                Some(filter) => match parse_eq_filter(filter) {
                    Some((attribute, value)) => all
                        .into_iter()
                        .filter(|record| match attribute.as_str() {
                            "username" => record.user_name.eq_ignore_ascii_case(&value),
                            "externalid" => record
                                .external_id
                                .as_deref()
                                .map(|ext| ext.eq_ignore_ascii_case(&value))
                                .unwrap_or(false),
                            "id" => record.id == value,
                            _ => false,
                        })
                        .collect(),
                    None => {
                        return scim_error_response(
                            400,
                            "Invalid filter",
                            Some("invalidFilter"),
                            &[],
                        );
                    }
                },
                None => all,
            };
            let (start_index, count) = parse_pagination(query);
            let total = filtered.len();
            let page: Vec<ScimUserRecord> = filtered
                .into_iter()
                .skip(start_index.saturating_sub(1))
                .take(count.max(1))
                .collect();
            let resources: Vec<serde_json::Value> = page
                .iter()
                .map(|record| scim_resource_json(store, record))
                .collect();
            scim_json_response(
                StatusCode::OK,
                serde_json::json!({
                    "schemas": [SCIM_LIST_SCHEMA],
                    "totalResults": total,
                    "startIndex": start_index,
                    "itemsPerPage": resources.len(),
                    "Resources": resources,
                }),
            )
        }
        ("GET", _) if rest.starts_with("Users/") => {
            let id = rest.trim_start_matches("Users/");
            match store.scim_user_by_id(&percent_decode(id)).await {
                Ok(Some(record)) => {
                    scim_json_response(StatusCode::OK, scim_resource_json(store, &record))
                }
                Ok(None) => scim_error_response(404, "User not found", None, &[]),
                Err(error) => error.into_response(),
            }
        }
        ("PUT", _) if rest.starts_with("Users/") => {
            let id = percent_decode(rest.trim_start_matches("Users/"));
            let body = json_body.unwrap_or(serde_json::Value::Null);
            scim_replace_user(state, &id, &body, now, now_ms).await
        }
        ("PATCH", _) if rest.starts_with("Users/") => {
            let id = percent_decode(rest.trim_start_matches("Users/"));
            let body = json_body.unwrap_or(serde_json::Value::Null);
            scim_patch_user(state, &id, &body, now).await
        }
        ("DELETE", _) if rest.starts_with("Users/") => {
            let id = percent_decode(rest.trim_start_matches("Users/"));
            match store.scim_delete_user(&id, now_ms).await {
                Ok(Some(record)) => {
                    if let Err(error) = scim_apply_active(store, &record.user_id, false, now).await
                    {
                        return error.into_response();
                    }
                    StatusCode::NO_CONTENT.into_response()
                }
                Ok(None) => scim_error_response(404, "User not found", None, &[]),
                Err(error) => error.into_response(),
            }
        }
        _ => scim_error_response(404, "Not found", None, &[]),
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                decoded.push(byte);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

async fn scim_create_user(
    state: &AuthState,
    access: &DirectoryAccess,
    body: &serde_json::Value,
    now: i64,
    now_ms: i64,
) -> Response {
    let store = &state.store;
    let user_name = body
        .get("userName")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or_default()
        .to_owned();
    if user_name.is_empty() {
        return scim_error_response(400, "userName is required", Some("invalidValue"), &[]);
    }
    let primary_email = scim_primary_email(body).unwrap_or_else(|| user_name.to_lowercase());
    let external_id = body
        .get("externalId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let active = parse_scim_active(body.get("active")).unwrap_or(true);
    let (display, given, family) = scim_display_name(body, &user_name);

    // Re-create after delete: the tombstone finds the account again.
    if let Some(external) = &external_id {
        match store.scim_user_by_external(external).await {
            Ok(Some(_)) => {
                return scim_error_response(
                    409,
                    "A SCIM user with this externalId already exists",
                    Some("uniqueness"),
                    &[],
                );
            }
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
        if let Ok(Some(user_id)) = store.scim_tombstone_user(external).await
            && let Ok(Some(_user)) = store.get_user_by_id(&user_id).await
        {
            let record = ScimUserRecord {
                id: new_id("scimuser"),
                user_id: user_id.clone(),
                external_id: external_id.clone(),
                user_name: user_name.clone(),
                primary_email: primary_email.clone(),
                display_name: display.clone(),
                given_name: given.clone(),
                family_name: family.clone(),
                active,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };
            if let Err(error) = store.scim_insert_user(record.clone(), false).await {
                return error.into_response();
            }
            if let Err(error) = scim_apply_active(store, &user_id, active, now).await {
                return error.into_response();
            }
            return scim_created(store, &record);
        }
    }

    // TS `resolveUser` (directory.ts:52-78) via the pure port.
    let candidates = match store.users_by_email_matches(&primary_email).await {
        Ok(rows) => rows,
        Err(error) => return error.into_response(),
    };
    let verified_flags: Vec<bool> = candidates.iter().map(|u| u.email_verified).collect();
    let single_id = if candidates.len() == 1 {
        Some(candidates[0].id.clone())
    } else {
        None
    };
    let outcome = resolve_user_action(
        single_id.as_deref(),
        is_messaging_email(&primary_email),
        &verified_flags,
    );
    let make_record = |user_id: &str| ScimUserRecord {
        id: new_id("scimuser"),
        user_id: user_id.to_owned(),
        external_id: external_id.clone(),
        user_name: user_name.clone(),
        primary_email: primary_email.clone(),
        display_name: display.clone(),
        given_name: given.clone(),
        family_name: family.clone(),
        active,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    };
    let user = match outcome {
        ResolveUserOutcome::Create => {
            // User-data hook refuses messaging addresses on write.
            if let Err(error) =
                check_user_data(Some(&primary_email), is_messaging_email(&primary_email))
            {
                return scim_error_response(400, &error.to_string(), Some("invalidValue"), &[]);
            }
            let created_name = display_name(Some(&display), "");
            return match store
                .create_directory_user(access, &primary_email, created_name, now, make_record)
                .await
            {
                Ok(record) => scim_created(store, &record),
                Err(error) if error.status == 409 || error.status == 422 => {
                    scim_error_response(409, &error.message, Some("uniqueness"), &[])
                }
                Err(error) => error.into_response(),
            };
        }
        ResolveUserOutcome::Link { user_id, .. } => match store.get_user_by_id(&user_id).await {
            Ok(Some(user)) => user,
            Ok(None) => {
                return scim_error_response(409, "More than one account has this email", None, &[]);
            }
            Err(error) => return error.into_response(),
        },
        ResolveUserOutcome::Conflict { message } => {
            return scim_error_response(409, message, None, &[]);
        }
    };
    let record = make_record(&user.id);
    if let Err(error) = store.scim_insert_user(record.clone(), true).await {
        return error.into_response();
    }
    if !active && let Err(error) = scim_apply_active(store, &user.id, false, now).await {
        return error.into_response();
    }
    scim_created(store, &record)
}

pub(crate) fn check_scim_link_address(user: &UserRecord, record: &ScimUserRecord) -> AuthResult<()> {
    if user.email_verified && user.email.eq_ignore_ascii_case(&record.primary_email) {
        return Ok(());
    }
    Err(AuthError::new("CONFLICT", "Account email could not be linked", 409))
}

fn scim_created(store: &AuthStore, record: &ScimUserRecord) -> Response {
    let resource = scim_resource_json(store, record);
    let location = format!(
        "{}/api/auth/scim/v2/Users/{}",
        store.base_url().trim_end_matches('/'),
        record.id
    );
    let mut response = scim_json_response(StatusCode::CREATED, resource);
    if let Ok(value) = axum::http::HeaderValue::from_str(&location) {
        response
            .headers_mut()
            .insert(header::LOCATION, value.clone());
        response.headers_mut().insert("content-location", value);
    }
    response
}

async fn scim_replace_user(
    state: &AuthState,
    id: &str,
    body: &serde_json::Value,
    now: i64,
    now_ms: i64,
) -> Response {
    let store = &state.store;
    let existing = match store.scim_user_by_id(id).await {
        Ok(Some(record)) => record,
        Ok(None) => return scim_error_response(404, "User not found", None, &[]),
        Err(error) => return error.into_response(),
    };
    let user = match store.get_user_by_id(&existing.user_id).await {
        Ok(Some(user)) => user,
        Ok(None) => return scim_error_response(404, "User not found", None, &[]),
        Err(error) => return error.into_response(),
    };
    let user_name = body
        .get("userName")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| existing.user_name.clone());
    let primary_email = scim_primary_email(body).unwrap_or_else(|| existing.primary_email.clone());
    let external_id = body
        .get("externalId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .or_else(|| existing.external_id.clone());
    let active = parse_scim_active(body.get("active")).unwrap_or(existing.active);
    let (display, given, family) =
        if body.get("name").is_some() || body.get("displayName").is_some() {
            scim_display_name(body, &user_name)
        } else {
            (
                existing.display_name.clone(),
                existing.given_name.clone(),
                existing.family_name.clone(),
            )
        };
    if let Err(response) = scim_apply_email_change(store, &user, &primary_email, now).await {
        return response;
    }
    let new_name = display_name(Some(&display), "");
    if let Err(error) = store
        .update_user_fields(&existing.user_id, None, None, Some(&new_name), None, now)
        .await
    {
        return error.into_response();
    }
    if let Err(error) = scim_apply_active(store, &existing.user_id, active, now).await {
        return error.into_response();
    }
    let record = ScimUserRecord {
        external_id,
        user_name,
        primary_email,
        display_name: display,
        given_name: given,
        family_name: family,
        active,
        updated_at_ms: now_ms,
        ..existing
    };
    match store.scim_replace_user(record.clone()).await {
        Ok(()) => scim_json_response(StatusCode::OK, scim_resource_json(store, &record)),
        Err(error) => error.into_response(),
    }
}

async fn scim_patch_user(
    state: &AuthState,
    id: &str,
    body: &serde_json::Value,
    now: i64,
) -> Response {
    let store = &state.store;
    let existing = match store.scim_user_by_id(id).await {
        Ok(Some(record)) => record,
        Ok(None) => return scim_error_response(404, "User not found", None, &[]),
        Err(error) => return error.into_response(),
    };
    let operations = body
        .get("Operations")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut user_name = existing.user_name.clone();
    let mut primary_email = existing.primary_email.clone();
    let mut display = existing.display_name.clone();
    let mut given = existing.given_name.clone();
    let mut family = existing.family_name.clone();
    let mut active = existing.active;
    let mut touched_name = false;
    for operation in &operations {
        let op = operation
            .get("op")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        if op != "replace" && op != "add" {
            return scim_error_response(
                400,
                "Unsupported patch operation",
                Some("invalidSyntax"),
                &[],
            );
        }
        let path = operation.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let value = operation.get("value");
        match path.to_lowercase().as_str() {
            "active" => match parse_scim_active(value) {
                Some(parsed) => active = parsed,
                None => {
                    return scim_error_response(
                        400,
                        "Invalid active value",
                        Some("invalidValue"),
                        &[],
                    );
                }
            },
            "username" => {
                if let Some(text) = value.and_then(|v| v.as_str()) {
                    user_name = text.trim().to_owned();
                }
            }
            "emails" => {
                let synthetic = serde_json::json!({ "emails": value.cloned().unwrap_or(serde_json::Value::Null) });
                if let Some(email) = scim_primary_email(&synthetic) {
                    primary_email = email;
                }
            }
            "displayname" => {
                if let Some(text) = value.and_then(|v| v.as_str()) {
                    display = text.trim().to_owned();
                    touched_name = true;
                }
            }
            "name" => {
                if let Some(name_value) = value {
                    let merged = serde_json::json!({ "name": name_value, "displayName": display });
                    let (new_display, new_given, new_family) =
                        scim_display_name(&merged, &user_name);
                    display = new_display;
                    given = new_given;
                    family = new_family;
                    touched_name = true;
                }
            }
            "" => {
                // Whole-object replace value.
                if let Some(object) = value {
                    if let Some(parsed) = parse_scim_active(object.get("active")) {
                        active = parsed;
                    }
                    if let Some(text) = object.get("userName").and_then(|v| v.as_str()) {
                        user_name = text.trim().to_owned();
                    }
                    if let Some(email) = scim_primary_email(object) {
                        primary_email = email;
                    }
                    if object.get("name").is_some() || object.get("displayName").is_some() {
                        let (new_display, new_given, new_family) =
                            scim_display_name(object, &user_name);
                        display = new_display;
                        given = new_given;
                        family = new_family;
                        touched_name = true;
                    }
                }
            }
            other => {
                return scim_error_response(
                    400,
                    &format!("Unsupported patch path: {other}"),
                    Some("invalidPath"),
                    &[],
                );
            }
        }
    }
    let _ = touched_name;
    let now_ms = now * 1000;
    match store.get_user_by_id(&existing.user_id).await {
        Ok(Some(user)) => {
            if let Err(response) = scim_apply_email_change(store, &user, &primary_email, now).await
            {
                return response;
            }
        }
        Ok(None) => return scim_error_response(404, "User not found", None, &[]),
        Err(error) => return error.into_response(),
    }
    let new_name = display_name(Some(&display), "");
    if let Err(error) = store
        .update_user_fields(&existing.user_id, None, None, Some(&new_name), None, now)
        .await
    {
        return error.into_response();
    }
    if let Err(error) = scim_apply_active(store, &existing.user_id, active, now).await {
        return error.into_response();
    }
    let record = ScimUserRecord {
        user_name,
        primary_email,
        display_name: display,
        given_name: given,
        family_name: family,
        active,
        updated_at_ms: now_ms,
        ..existing
    };
    match store.scim_replace_user(record.clone()).await {
        Ok(()) => scim_json_response(StatusCode::OK, scim_resource_json(store, &record)),
        Err(error) => error.into_response(),
    }
}

/// Mount-parity fallthrough (app.ts:837-839): blocked organization/api-key
/// paths answer the mount's 404 body; anything else is a typed 404.
async fn auth_fallthrough(State(state): State<AuthState>, Path(rest): Path<String>) -> Response {
    if matches!(rest.as_str(), "change-password" | "set-password")
        && let Err(error) = state.store.signup_policy.require_password_auth()
    {
        return error.into_response();
    }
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
    let limits = configured_limits(&store);
    auth_router_with_limits(store, limits)
}

/// [`auth_router`] with an explicit mailer (tests inject the emulator).
pub fn auth_router_with_mailer(store: AuthStore, mailer: SharedMailer) -> Router {
    auth_router_with_mailer_and_deletion(store, mailer, None)
}

/// [`auth_router_with_mailer`] carrying the ACC-25 account
/// deleter the deletion routes hand their work to.
pub fn auth_router_with_mailer_and_deletion(
    store: AuthStore,
    mailer: SharedMailer,
    account_deletion: Option<Arc<dyn DeletesAccount>>,
) -> Router {
    let limits = configured_limits(&store);
    auth_router_with_queue(store, AuthMailQueue::new(mailer), limits, account_deletion)
}

fn configured_limits(store: &AuthStore) -> AuthRateLimits {
    AuthRateLimits::from_process(store).unwrap_or_else(|error| panic!("{error}"))
}

pub(crate) fn auth_router_with_limits(store: AuthStore, limits: AuthRateLimits) -> Router {
    auth_router_with_limits_and_deletion(store, limits, None)
}

/// [`auth_router_with_limits`] with the production
/// ACC-25 deleter when a pool is present (the `app.rs`
/// PostgreSQL branch): the same supervisor and billing
/// the other routers use, billing joining only when a
/// provider is configured, as the admin command wires it.
pub(crate) fn auth_router_with_limits_and_production_deletion(
    store: AuthStore,
    limits: AuthRateLimits,
    pool: Option<sqlx::PgPool>,
    supervisor: Arc<dyn crate::rpc_computer2::ComputerSupervisor>,
    billing: &Option<crate::billing_pg::BillingPg>,
) -> Router {
    let account_deletion = pool.map(|pool| {
        let billing = billing.as_ref().filter(|b| b.enabled()).cloned();
        Arc::new(PgAccountDeleter::production(pool, supervisor, billing))
            as Arc<dyn DeletesAccount>
    });
    auth_router_with_limits_and_deletion(store, limits, account_deletion)
}

/// [`auth_router_with_limits`] carrying the ACC-25 account
/// deleter (the PostgreSQL app build in `app.rs`).
pub(crate) fn auth_router_with_limits_and_deletion(
    store: AuthStore,
    limits: AuthRateLimits,
    account_deletion: Option<Arc<dyn DeletesAccount>>,
) -> Router {
    auth_router_with_queue(
        store,
        AuthMailQueue::for_router(default_dev_mailer),
        limits,
        account_deletion,
    )
}

async fn scim_handler(
    State(state): State<AuthState>,
    Path(rest): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    method: axum::http::Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    scim_dispatch(&state, method, &rest, &query, &body, &headers).await
}

#[cfg(test)]
#[path = "auth_registration_tests.rs"]
mod registration_tests;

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

    pub(super) fn app(store: AuthStore) -> Router {
        Router::new().nest("/api/auth", auth_router(store))
    }

    pub(super) fn app_with_mailer(
        store: AuthStore,
        mailer: std::sync::Arc<dyn rakazo_adapters::EmailProvider>,
    ) -> Router {
        Router::new().nest("/api/auth", auth_router_with_mailer(store, mailer))
    }

    pub(super) async fn body_json(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        serde_json::from_slice(&bytes).expect("body is JSON")
    }

    pub(super) async fn post_json(router: &Router, path: &str, body: Value) -> Response {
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

    pub(super) async fn post_json_cookie(
        router: &Router,
        path: &str,
        body: Value,
        cookie: &str,
    ) -> Response {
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

    pub(super) async fn get_cookie(router: &Router, path: &str, cookie: Option<&str>) -> Response {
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
            json!({ "email": "ada@example.test", "redirectTo": "/reset" }),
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
            assert_eq!(err.code, "INVALID_OTP");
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
            err.code, "INVALID_OTP",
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
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unconfigured_social_and_scim_match_ts_and_blocked_paths_404() {
        let store = AuthStore::new_in_memory().with_scim_token(None);
        let router = app(store);
        // Unconfigured social provider: Better Auth 1.7.30 answers
        // 404 {code: PROVIDER_NOT_FOUND, message: "Provider not found"}.
        for path in ["/api/auth/sign-in/social", "/api/auth/link-social"] {
            // link-social without a session answers 401 first
            // (sensitiveSessionMiddleware), like TS.
            let response = post_json(&router, path, json!({ "provider": "google" })).await;
            if path.ends_with("link-social") {
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
                continue;
            }
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(
                body_json(response).await,
                json!({ "code": "PROVIDER_NOT_FOUND", "message": "Provider not found", "status": 404 }),
                "{path}"
            );
        }
        // Unconfigured SCIM: directory unmounted in TS, so the mount
        // fallthrough 404 answers (existing Rust shape).
        let scim = post_json(&router, "/api/auth/scim/v2/Users", json!({})).await;
        assert_eq!(scim.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(scim).await["code"], "NOT_FOUND");

        // Capabilities advertise no providers when unconfigured.
        let capabilities = get_cookie(&router, "/api/auth/capabilities", None).await;
        assert_eq!(capabilities.status(), StatusCode::OK);
        let body = body_json(capabilities).await;
        assert_eq!(body["providers"], json!([]));
        assert_eq!(body["sso"], Value::Null);

        let blocked = post_json(&router, "/api/auth/organization/create", json!({})).await;
        assert_eq!(blocked.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(blocked).await,
            json!({ "error": "Not available in version 1" }),
            "mount-parity blocked body (app.ts:838)"
        );

        // OTP non-sign-in types are blocked by TS itself with
        // NOT_FOUND (isUnusedEmailCodePath), not 501.
        let otp = post_json(
            &router,
            "/api/auth/email-otp/send-verification-otp",
            json!({ "email": "ada@example.test", "type": "email-verification" }),
        )
        .await;
        assert_eq!(otp.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(otp).await["code"], "NOT_FOUND");
    }

    const TEST_RSA_PRIVATE_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQCZfC/bKtLK+tKw
D3r/L8GeuPOUrApFxDp4Qal2lE+pZP9P6QliBQJ2k4tsgQfFSRqF57+RAej2PJ7V
gd7edhfKvqSDtQL+esX/Eoe6itGOd2uS/0YAIFv8BFTTb8MiRsWrdt+8iSfqhFrW
OMp7/ZkawG5TUqT9wMB45BmoMew/4qdsEvkIgyGNdK2lWRPqWeFaiLk4NriBCKwP
JIUdjpRGa7b2hlXijZgCwNq4u+CPBUJipTCzoHON/GtTifX8MZGJvdvThRqBTE1X
EDgwUM3a/+JW9vYUhS0ZzIF8jIclWt4CEOaD0RpFg7+DO1fojCWhJRvNe3zrIsfd
ipFwxT2ZAgMBAAECggEAA3R1Lt90O+zJr8NSVVjeL6l3P4XSGHybS+LNm6HTsMk8
4ujTbcyjvFUgWcKUdIhPERaS7+ZY/uShxVRcgWKO6eDdYg2XJ1RrDThFAagSE0t0
pwFueWWWaOzcCNib+KT+hPvkXvbcTCjLNqlCKD3nsdE9+L2ESJfEfV7SaQdiNiLJ
l/AwartMqRVo36kd3QFSKwklCHkLozPiT4rRvFBAi0kES75kqQ4MSH6L4Yx3foZh
vqX8Si25rx5/pDhgCphIFPdGcZPbI9gDYT6sd/eNuUHiJSgN7t4oBCRZ8zjxOrlt
j/2ORm00xG5EZZr+JiDLLr1lBovJcM9JasjUQNzARQKBgQDSO6Tbetfob/tBHTkp
g6u/Gw0Zf6TmGRB6p8CIeXdPROdU+4gzu2qIRBMoV9AXQial23MipiRCtlKPOZSa
9qf7oR2qUv1P4h41Uiy4pL+dcSoYuUs3U0KrjYqJwJbyqXu28BQkBbLDm3gq+P0T
JH9kpUdFsmwyBQqFjw+q+G9DFwKBgQC65fbbFavyEtaKox7Sc5/pnUCSdr+TssSp
M+fhuGV7CSbTG5gBqbkb6er3SxeHTR9ZsXzvgGtX5SXrcL3Mf41mzLiq54mxB5AG
LXKT7iFQW2dU0jeAPRbQqnJPRNZ6TLX5uYrCnITc7R6VRolHDwG/gMUZspFFb15E
6p4BWBiyzwKBgAl1v5xUscR2zYKHkxvoHeFSkUtVcBEejZxHUiWR+alqe1Jaoy1Y
wJlzHr2Q/f8d7elGr66edUE/PQXO3H4AnVx4SoJwi499qEhT80k3uJuYDQHhzJ2n
tHdNvi8mqGQw9i0sLmvUic+9fjHI1HJ5EPZxbXyYY7/4dBnAbz8NQMxvAoGAZaQU
mNbzWMXH6UOGyprY95pueHid/Tv2WbKBw66decjjVWGnTBg6NCUFhJFQ7WMSzpuI
v1NOjVFwStdYUPN5OdPSBhe/OQhM2h8zNaIGegYLbwSX7GTMmJRpcBSWs5IuUO4H
uYiXdPJ7dGEU3REbOUNVbYFAIcvML5yMa1y2qd8CgYALdT4GCDXd+40cxgjF6lF5
4ONA3ajFvq5ElvmxDWE8/InuI2wGSdczaAO2UeWou22di7+6azbpkXsLL8P1baTp
FPbbh+n9Ccs62zOChZv/jMzQRq2WhEcSkI9dqTLpGzXVx3NbyS7eoQpViLWz+2NR
AQamIY4FCjPCPIckwY66AA==
-----END PRIVATE KEY-----
";
    pub(super) const TEST_JWKS_N: &str = "mXwv2yrSyvrSsA96_y_BnrjzlKwKRcQ6eEGpdpRPqWT_T-kJYgUCdpOLbIEHxUkahee_kQHo9jye1YHe3nYXyr6kg7UC_nrF_xKHuorRjndrkv9GACBb_ARU02_DIkbFq3bfvIkn6oRa1jjKe_2ZGsBuU1Kk_cDAeOQZqDHsP-KnbBL5CIMhjXStpVkT6lnhWoi5ODa4gQisDySFHY6URmu29oZV4o2YAsDauLvgjwVCYqUws6BzjfxrU4n1_DGRib3b04UagUxNVxA4MFDN2v_iVvb2FIUtGcyBfIyHJVreAhDmg9EaRYO_gztX6IwloSUbzXt86yLH3YqRcMU9mQ";

    struct FakeProvider {
        base_url: String,
        claims: std::sync::Arc<Mutex<Value>>,
        handle: tokio::task::AbortHandle,
    }

    pub(super) fn mint_fake_id_token(claims: &Value) -> String {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some("test-key-1".to_string());
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM.as_bytes())
            .expect("test RSA PEM parses");
        jsonwebtoken::encode(&header, claims, &key).expect("mint fake id token")
    }

    async fn start_fake_provider() -> FakeProvider {
        let claims: std::sync::Arc<Mutex<Value>> = std::sync::Arc::new(Mutex::new(Value::Null));
        let claims_for_token = claims.clone();
        let token_route = axum::routing::post(
            move |axum::extract::Form(_form): axum::extract::Form<
                std::collections::HashMap<String, String>,
            >| {
                let claims_for_token = claims_for_token.clone();
                async move {
                    let current = claims_for_token.lock().expect("fake claims").clone();
                    axum::Json(json!({
                        "access_token": "fake-access",
                        "refresh_token": "fake-refresh",
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "id_token": mint_fake_id_token(&current),
                    }))
                }
            },
        );
        // Discovery document for OIDC tests; the issuer is the bound
        // address, filled in right after bind below.
        let issuer_cell: std::sync::Arc<Mutex<String>> =
            std::sync::Arc::new(Mutex::new(String::new()));
        let issuer_for_discovery = issuer_cell.clone();
        let discovery_route = move || {
            let issuer = issuer_for_discovery.lock().expect("issuer cell").clone();
            async move {
                axum::Json(json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}/token"),
                    "jwks_uri": format!("{issuer}/jwks"),
                }))
            }
        };
        let app = Router::new()
            .route("/token", token_route)
            .route(
                "/.well-known/openid-configuration",
                axum::routing::get(discovery_route),
            )
            .route(
                "/jwks",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "keys": [{
                            "kty": "RSA", "kid": "test-key-1", "use": "sig", "alg": "RS256",
                            "n": TEST_JWKS_N, "e": "AQAB",
                        }],
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        *issuer_cell.lock().expect("issuer cell") = format!("http://{addr}");
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        FakeProvider {
            base_url: format!("http://{addr}"),
            claims,
            handle: handle.abort_handle(),
        }
    }

    fn google_store(fake_base: &str) -> AuthStore {
        AuthStore::new_in_memory()
            .with_base_url("https://rakazo.example.test")
            .with_social_config(Some(SocialAuthConfig {
                providers: vec![rakazo_auth::BuiltinSocialProvider::Google(
                    rakazo_auth::GoogleProviderConfig {
                        client_id: "offline-client".into(),
                        client_secret: "offline-secret".into(),
                    },
                )],
            }))
            .with_provider_endpoints(
                "google",
                ProviderEndpoints {
                    authorize_url: format!("{fake_base}/authorize"),
                    token_url: format!("{fake_base}/token"),
                    jwks_url: format!("{fake_base}/jwks"),
                },
            )
    }

    fn fake_google_claims(nonce: &str, sub: &str, email: &str) -> Value {
        let now = now_unix();
        json!({
            "iss": "https://accounts.google.com",
            "aud": "offline-client",
            "sub": sub,
            "email": email,
            "email_verified": true,
            "name": "Ada Lovelace",
            "picture": "https://example.test/ada.png",
            "nonce": nonce,
            "iat": now,
            "exp": now + 300,
        })
    }

    /// Drive initiation -> fake provider claims -> callback; returns
    /// (callback response, authorize url, oauth-state cookie value).
    async fn drive_social_callback<F>(
        router: &Router,
        fake: &FakeProvider,
        claims_for_nonce: F,
        initiate_path: &str,
        cookie: Option<&str>,
        callback_url: &str,
    ) -> (Response, url::Url, String)
    where
        F: Fn(&str) -> Value,
    {
        let mut request = Request::builder()
            .method("POST")
            .uri(format!(
                "https://rakazo.example.test/api/auth{initiate_path}"
            ))
            .header("content-type", "application/json")
            .header("origin", "https://rakazo.example.test");
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        let body = json!({
            "provider": "google",
            "callbackURL": callback_url,
            "errorCallbackURL": "https://rakazo.example.test/sign-in",
            "disableRedirect": true,
        });
        let initiate = router
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(
            initiate.status(),
            StatusCode::OK,
            "initiate {initiate_path}"
        );
        let state_cookie = initiate
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .to_owned();
        let body = body_json(initiate).await;
        assert_eq!(body["redirect"], false);
        let authorize: url::Url = body["url"].as_str().unwrap().parse().unwrap();
        let state_param = authorize
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let nonce = authorize
            .query_pairs()
            .find(|(k, _)| k == "nonce")
            .unwrap()
            .1
            .into_owned();
        *fake.claims.lock().expect("fake claims") = claims_for_nonce(&nonce);
        let callback = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "https://rakazo.example.test/api/auth/callback/google?code=fake-code&state={state_param}"
                    ))
                    .header("cookie", &state_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        (callback, authorize, state_cookie)
    }

    #[tokio::test]
    async fn google_sign_in_end_to_end_against_fake_provider() {
        let fake = start_fake_provider().await;
        let store = google_store(&fake.base_url);
        let router = app(store.clone());

        let (callback, authorize, _cookie) = drive_social_callback(
            &router,
            &fake,
            |nonce| fake_google_claims(nonce, "google-subject-1", "ada@gmail.com"),
            "/sign-in/social",
            None,
            "https://rakazo.example.test/app",
        )
        .await;
        assert_eq!(
            authorize
                .query_pairs()
                .find(|(k, _)| k == "code_challenge_method")
                .unwrap()
                .1,
            "S256"
        );
        assert_eq!(callback.status(), StatusCode::FOUND);
        assert_eq!(
            callback
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("https://rakazo.example.test/app")
        );
        let set_cookie = callback
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            set_cookie.contains("better-auth.session_token="),
            "{set_cookie}"
        );
        let session_cookie = set_cookie.split(';').next().unwrap().to_owned();

        // Account + session landed end to end through the router.
        let session = get_cookie(&router, "/api/auth/get-session", Some(&session_cookie)).await;
        assert_eq!(session.status(), StatusCode::OK);
        let body = body_json(session).await;
        assert_eq!(body["user"]["email"], "ada@gmail.com");
        assert_eq!(body["user"]["emailVerified"], true);
        let user_id = body["user"]["id"].as_str().unwrap().to_owned();

        // Direct id-token sign-in stays blocked for google (TS hook).
        let direct = post_json(
            &router,
            "/api/auth/sign-in/social",
            json!({ "provider": "google", "idToken": { "token": "offline" }, "callbackURL": "https://rakazo.example.test/app" }),
        )
        .await;
        assert_eq!(direct.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            body_json(direct).await["message"],
            "Browser sign-in required"
        );

        // Second sign-in reuses the same account via the link.
        let (callback2, _, _) = drive_social_callback(
            &router,
            &fake,
            |nonce| fake_google_claims(nonce, "google-subject-1", "ada@gmail.com"),
            "/sign-in/social",
            None,
            "https://rakazo.example.test/app",
        )
        .await;
        assert_eq!(callback2.status(), StatusCode::FOUND);
        let set_cookie2 = callback2
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let cookie2 = set_cookie2.split(';').next().unwrap().to_owned();
        let session2 = get_cookie(&router, "/api/auth/get-session", Some(&cookie2)).await;
        assert_eq!(body_json(session2).await["user"]["id"], user_id.as_str());
        fake.handle.abort();
    }

    #[tokio::test]
    async fn google_unproven_mailbox_and_link_rules_match_ts() {
        let fake = start_fake_provider().await;
        let store = google_store(&fake.base_url);
        let router = app(store.clone());

        // Third-party mailbox claimed verified by Google's raw flag:
        // rakazo only trusts hosted mailboxes, so creation refuses.
        let (callback, _, _) = drive_social_callback(
            &router,
            &fake,
            |nonce| fake_google_claims(nonce, "former-owner", "former@example.test"),
            "/sign-in/social",
            None,
            "https://rakazo.example.test/app",
        )
        .await;
        assert_eq!(callback.status(), StatusCode::FOUND);
        let location = callback
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            location.contains("error=EMAIL_VERIFICATION_REQUIRED"),
            "{location}"
        );
        assert!(
            store
                .users_by_email_matches("former@example.test")
                .await
                .unwrap()
                .is_empty()
        );

        // Local verified account + explicit link with matching email.
        let signup = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "owner@gmail.com", "password": "test-password-123", "name": "Owner" }),
        )
        .await;
        let signup_body = body_json(signup).await;
        let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
        let session_cookie = format!(
            "better-auth.session_token={}",
            signup_body["token"].as_str().unwrap()
        );
        store
            .update_user_fields(&user_id, None, Some(true), None, None, now_unix())
            .await
            .unwrap();

        // Unauthenticated link initiation is 401.
        let unauth = post_json(
            &router,
            "/api/auth/link-social",
            json!({ "provider": "google", "callbackURL": "https://rakazo.example.test/app" }),
        )
        .await;
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let (linked, _, _) = drive_social_callback(
            &router,
            &fake,
            |nonce| fake_google_claims(nonce, "owner-subject", "owner@gmail.com"),
            "/link-social",
            Some(&session_cookie),
            "https://rakazo.example.test/app",
        )
        .await;
        assert_eq!(linked.status(), StatusCode::FOUND);
        assert_eq!(
            linked
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("https://rakazo.example.test/app")
        );
        let accounts = store.oauth_accounts_for_user(&user_id).await.unwrap();
        assert!(
            accounts
                .iter()
                .any(|a| a.provider_id == "google" && a.account_id == "owner-subject")
        );

        // Mismatched provider email cannot link to this account.
        let (mismatched, _, _) = drive_social_callback(
            &router,
            &fake,
            |nonce| fake_google_claims(nonce, "other-subject", "other@gmail.com"),
            "/link-social",
            Some(&session_cookie),
            "https://rakazo.example.test/app",
        )
        .await;
        let location = mismatched
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            location.contains("error=email_does_not_match"),
            "{location}"
        );
        fake.handle.abort();
    }

    const SCIM_TOKEN: &str = "scim-test-token-0123456789abcdef0123456789";

    async fn scim_request(
        router: &Router,
        method: &str,
        path: &str,
        body: Option<Value>,
        bearer: Option<&str>,
    ) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(format!(
                "https://rakazo.example.test/api/auth/scim/v2{path}"
            ))
            .header("content-type", "application/scim+json");
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let payload = body.map(|value| value.to_string()).unwrap_or_default();
        router
            .clone()
            .oneshot(builder.body(Body::from(payload)).unwrap())
            .await
            .unwrap()
    }

    fn scim_user_body(user_name: &str, external_id: &str, active: bool) -> Value {
        json!({
            "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User"],
            "userName": user_name,
            "externalId": external_id,
            "name": { "givenName": "Ada", "familyName": "Lovelace" },
            "emails": [{ "value": user_name, "type": "work", "primary": true }],
            "active": active,
        })
    }

    #[tokio::test]
    async fn scim_directory_lifecycle_matches_ts() {
        let store = AuthStore::new_in_memory()
            .with_scim_token(Some(SCIM_TOKEN.to_string()))
            .with_base_url("https://rakazo.example.test");
        let router = app(store.clone());

        // Auth: missing/wrong token 401, groups scope 403.
        assert_eq!(
            scim_request(&router, "GET", "/Users", None, None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            scim_request(
                &router,
                "GET",
                "/Users",
                None,
                Some("wrong-token-0123456789abcdef01234")
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            scim_request(&router, "GET", "/Users", None, Some(SCIM_TOKEN))
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            scim_request(&router, "GET", "/Groups", None, Some(SCIM_TOKEN))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            scim_request(
                &router,
                "GET",
                "/ServiceProviderConfig",
                None,
                Some(SCIM_TOKEN)
            )
            .await
            .status(),
            StatusCode::OK
        );

        // Create provisions an unverified, active account.
        let created = scim_request(
            &router,
            "POST",
            "/Users",
            Some(scim_user_body("ada@example.test", "directory-ada", true)),
            Some(SCIM_TOKEN),
        )
        .await;
        assert_eq!(created.status(), StatusCode::CREATED);
        let resource = body_json(created).await;
        assert_eq!(resource["active"], true);
        let scim_id = resource["id"].as_str().unwrap().to_owned();
        let users = store
            .users_by_email_matches("ada@example.test")
            .await
            .unwrap();
        assert_eq!(users.len(), 1);
        assert!(!users[0].email_verified);
        assert!(
            store
                .scim_profile_source(&users[0].id)
                .await
                .unwrap()
                .is_some()
        );

        // Filtered list finds her.
        let filter = format!("/Users?filter={}", urlencoding_user_name());
        let found = scim_request(&router, "GET", &filter, None, Some(SCIM_TOKEN)).await;
        assert_eq!(found.status(), StatusCode::OK);
        let found = body_json(found).await;
        assert_eq!(found["totalResults"], 1);
        assert_eq!(found["Resources"][0]["id"], scim_id.as_str());

        // Full replace off: sessions die, deactivated refuses sign-in.
        let off = scim_request(
            &router,
            "PUT",
            &format!("/Users/{scim_id}"),
            Some(scim_user_body("ada@example.test", "directory-ada", false)),
            Some(SCIM_TOKEN),
        )
        .await;
        assert_eq!(off.status(), StatusCode::OK);
        assert_eq!(body_json(off).await["active"], false);
        let after_off = store.get_user_by_id(&users[0].id).await.unwrap().unwrap();
        assert!(after_off.is_deactivated());
        let code = store
            .issue_otp("ada@example.test", now_unix())
            .await
            .unwrap();
        let refused = post_json(
            &router,
            "/api/auth/sign-in/email-otp",
            json!({ "email": "ada@example.test", "otp": code }),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_json(refused).await["code"], "ACCOUNT_DEACTIVATED");

        // String-boolean patch back on.
        let on = scim_request(
            &router,
            "PATCH",
            &format!("/Users/{scim_id}"),
            Some(json!({
                "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
                "Operations": [{ "op": "Replace", "path": "active", "value": "True" }],
            })),
            Some(SCIM_TOKEN),
        )
        .await;
        assert_eq!(on.status(), StatusCode::OK);
        assert!(
            !store
                .get_user_by_id(&users[0].id)
                .await
                .unwrap()
                .unwrap()
                .is_deactivated()
        );

        // Unverified squatted account is left to the operator (409).
        post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "squatted@example.test", "password": "test-password-123", "name": "X" }),
        )
        .await;
        let refused_create = scim_request(
            &router,
            "POST",
            "/Users",
            Some(scim_user_body(
                "squatted@example.test",
                "directory-squatted",
                true,
            )),
            Some(SCIM_TOKEN),
        )
        .await;
        assert_eq!(refused_create.status(), StatusCode::CONFLICT);

        // Delete keeps the account; re-create with same external id
        // finds it again, active.
        let deleted = scim_request(
            &router,
            "DELETE",
            &format!("/Users/{scim_id}"),
            None,
            Some(SCIM_TOKEN),
        )
        .await;
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        let gone = scim_request(
            &router,
            "GET",
            &format!("/Users/{scim_id}"),
            None,
            Some(SCIM_TOKEN),
        )
        .await;
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
        let recreated = scim_request(
            &router,
            "POST",
            "/Users",
            Some(scim_user_body("ada@example.test", "directory-ada", true)),
            Some(SCIM_TOKEN),
        )
        .await;
        assert_eq!(recreated.status(), StatusCode::CREATED);
        let recreated_users = store
            .users_by_email_matches("ada@example.test")
            .await
            .unwrap();
        assert_eq!(recreated_users.len(), 1);
        assert_eq!(recreated_users[0].id, users[0].id);
        assert!(!recreated_users[0].is_deactivated());

        // Messaging addresses are refused.
        let chat = scim_request(
            &router,
            "POST",
            "/Users",
            Some(scim_user_body(
                "someone@messaging.invalid",
                "directory-chat",
                true,
            )),
            Some(SCIM_TOKEN),
        )
        .await;
        assert!(chat.status().as_u16() >= 400 && chat.status().as_u16() < 500);
        assert!(
            store
                .users_by_email_matches("someone@messaging.invalid")
                .await
                .unwrap()
                .is_empty()
        );
    }

    fn urlencoding_user_name() -> String {
        "userName%20eq%20%22ada%40example.test%22".to_string()
    }

    pub(super) async fn wait_for_auth_mail(mailer: &rakazo_adapters::EmulatorEmail, count: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while mailer.sent_count() < count {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("authentication mail was delivered");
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

        wait_for_auth_mail(&emulator, 1).await;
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
            json!({ "email": "ada@example.test", "redirectTo": "/reset" }),
        )
        .await;
        assert_eq!(request.status(), StatusCode::OK);
        assert_eq!(
            body_json(request).await["message"],
            "If an account exists for this email, a password reset link has been sent."
        );

        wait_for_auth_mail(&emulator, 1).await;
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

    #[tokio::test]
    async fn passkey_authentication_with_unusable_native_key_is_authentication_failed() {
        // Real verifier + a stored credential with no native blob and
        // a public key that is not rebuildable COSE JSON (legacy /
        // foreign row): finish must answer the Better Auth
        // `AUTHENTICATION_FAILED` 401, never the old 501.
        let config = rakazo_auth::PasskeyConfig::localhost();
        let store = AuthStore::new_in_memory()
            .with_secret(Some(TEST_SECRET.to_owned()))
            .with_passkey_service(PasskeyService::with_verifier(std::sync::Arc::new(
                rakazo_auth::WebauthnPasskeyVerifier::new(&config).unwrap(),
            )));
        let router = app(store.clone());
        post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;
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
                    id: "passkey_legacy".to_owned(),
                    name: None,
                    user_id: user_id.clone(),
                    credential_id: "cred-legacy".to_owned(),
                    public_key: b"public-key-bytes".to_vec(),
                    counter: 0,
                    device_type: "singleDevice".to_owned(),
                    backed_up: false,
                    transports: String::new(),
                    aaguid: None,
                    created_at_unix: now,
                    updated_at_unix: now,
                    native: None,
                })
        );

        // Real-verifier options are bare (Better Auth shape): the
        // challenge sits at the top level, no `publicKey` wrapper.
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
        assert!(options.get("publicKey").is_none(), "{options}");
        let challenge = options["challenge"].as_str().unwrap().to_owned();

        let verify = post_json_cookie(
            &router,
            "/api/auth/passkey/verify-authentication",
            json!({ "response": {
                "id": "cred-legacy",
                "rawId": "cred-legacy",
                "type": "public-key",
                "response": {
                    "clientDataJSON": client_data_b64url(&challenge, "webauthn.get"),
                    "authenticatorData": b64url_encode(b"auth-data"),
                    "signature": b64url_encode(b"sig"),
                },
            }}),
            &challenge_cookie,
        )
        .await;
        assert_eq!(verify.status(), StatusCode::UNAUTHORIZED);
        assert_ne!(verify.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body_json(verify).await["code"], "AUTHENTICATION_FAILED");
    }

    #[tokio::test]
    async fn passkey_registration_with_options_only_verifier_is_failed_to_verify() {
        // Options-only verifier (no attestation finish): registration
        // finish answers Better Auth `FAILED_TO_VERIFY_REGISTRATION`
        // 400, never the old 501.
        let store = AuthStore::new_in_memory()
            .with_secret(Some(TEST_SECRET.to_owned()))
            .with_passkey_service(PasskeyService::with_verifier(std::sync::Arc::new(
                rakazo_auth::HandRolledOptionsVerifier,
            )));
        let router = app(store);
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
        let challenge = body_json(options_resp).await["challenge"]
            .as_str()
            .unwrap()
            .to_owned();
        let both_cookies = format!("{session_cookie}; {challenge_cookie}");
        let verify = post_json_cookie(
            &router,
            "/api/auth/passkey/verify-registration",
            json!({ "response": {
                "id": "cred-1",
                "rawId": "cred-1",
                "type": "public-key",
                "response": {
                    "clientDataJSON": client_data_b64url(&challenge, "webauthn.create"),
                    "attestationObject": b64url_encode(b"attested"),
                    "transports": ["internal"],
                },
            }}),
            &both_cookies,
        )
        .await;
        assert_eq!(verify.status(), StatusCode::BAD_REQUEST);
        assert_ne!(verify.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            body_json(verify).await["code"],
            "FAILED_TO_VERIFY_REGISTRATION"
        );
    }

    fn test_token_key() -> DataKey {
        rakazo_auth::oauth_token_key_from_material(b"test-auth-secret").expect("key derives")
    }

    #[tokio::test]
    async fn oauth_tokens_seal_at_rest_and_open_on_read() {
        let store = AuthStore::new_in_memory().with_oauth_token_key(Some(test_token_key()));
        let (user, _, _) = store
            .sign_up("ada@example.test", "correct horse 1", Some("Ada"), NOW)
            .await
            .unwrap();
        store
            .link_oauth_account(OauthAccountRecord {
                provider_id: "oidc".into(),
                account_id: "acct-1".into(),
                user_id: user.id.clone(),
                access_token: Some("access-plain".into()),
                refresh_token: Some("refresh-plain".into()),
                id_token: Some("id.plain.token".into()),
                scope: Some("openid".into()),
                created_at_unix: NOW,
                updated_at_unix: NOW,
            })
            .await
            .unwrap();
        // Stored form is rkz1 ciphertext in every token column.
        {
            let inner = store.lock();
            let stored = &inner.oauth_accounts[&("oidc".to_string(), "acct-1".to_string())];
            for token in [
                &stored.access_token,
                &stored.refresh_token,
                &stored.id_token,
            ] {
                let token = token.as_deref().expect("token present");
                assert!(token.starts_with("rkz1:oauth-v1:"), "{token}");
                assert!(!token.contains("plain"), "{token}");
            }
        }
        // Read path opens them back (link-social initiation reads here).
        let opened = store
            .oauth_account("oidc", "acct-1")
            .await
            .unwrap()
            .expect("account");
        assert_eq!(opened.access_token.as_deref(), Some("access-plain"));
        assert_eq!(opened.refresh_token.as_deref(), Some("refresh-plain"));
        assert_eq!(opened.id_token.as_deref(), Some("id.plain.token"));
        // Sealed rows need no sweep.
        assert_eq!(
            store.encrypt_stored_oauth_tokens(NOW + 60).await.unwrap(),
            0
        );
        // Tampering one stored value makes only that column unreadable.
        {
            let mut inner = store.lock();
            let stored = inner
                .oauth_accounts
                .get_mut(&("oidc".to_string(), "acct-1".to_string()))
                .expect("account");
            let mut tampered = stored.access_token.clone().unwrap();
            let mid = tampered.len() / 2;
            let replacement = if tampered.as_bytes()[mid] == b'A' {
                "B"
            } else {
                "A"
            };
            tampered.replace_range(mid..mid + 1, replacement);
            stored.access_token = Some(tampered);
        }
        let opened = store
            .oauth_account("oidc", "acct-1")
            .await
            .unwrap()
            .expect("account");
        assert_eq!(
            opened.access_token, None,
            "tampered ciphertext reads as absent"
        );
        assert_eq!(opened.refresh_token.as_deref(), Some("refresh-plain"));
    }

    #[tokio::test]
    async fn oauth_tokens_plaintext_without_key_then_sweep_seals_legacy() {
        let store = AuthStore::new_in_memory();
        store.set_oauth_token_key(None);
        let (user, _, _) = store
            .sign_up("ada@example.test", "correct horse 1", Some("Ada"), NOW)
            .await
            .unwrap();
        store
            .link_oauth_account(OauthAccountRecord {
                provider_id: "google".into(),
                account_id: "sub-1".into(),
                user_id: user.id.clone(),
                access_token: Some("legacy-access".into()),
                refresh_token: None,
                id_token: None,
                scope: None,
                created_at_unix: NOW,
                updated_at_unix: NOW,
            })
            .await
            .unwrap();
        {
            let inner = store.lock();
            let stored = &inner.oauth_accounts[&("google".to_string(), "sub-1".to_string())];
            assert_eq!(stored.access_token.as_deref(), Some("legacy-access"));
        }
        assert_eq!(
            store.encrypt_stored_oauth_tokens(NOW + 60).await.unwrap(),
            0,
            "no key configured: TS key-absent plaintext shape, sweep is a no-op"
        );
        store.set_oauth_token_key(Some(test_token_key()));
        assert_eq!(
            store.encrypt_stored_oauth_tokens(NOW + 120).await.unwrap(),
            1
        );
        let opened = store
            .oauth_account("google", "sub-1")
            .await
            .unwrap()
            .expect("account");
        assert_eq!(opened.access_token.as_deref(), Some("legacy-access"));
        assert_eq!(
            store.encrypt_stored_oauth_tokens(NOW + 180).await.unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn confirm_identity_password_flow_attempt_cap_and_lockout() {
        let store = AuthStore::new_in_memory();
        let router = app(store.clone());
        let sign_up = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;
        let body = body_json(sign_up).await;
        let token = body["token"].as_str().unwrap().to_owned();
        let cookie = format!("better-auth.session_token={token}");
        let (user, session) = store
            .resolve_session_token(&token, now_unix())
            .await
            .unwrap()
            .expect("session");

        // Missing password is refused before any attempt is reserved.
        let missing =
            post_json_cookie(&router, "/api/auth/confirm-identity", json!({}), &cookie).await;
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(missing).await["code"], "INVALID_PASSWORD");

        // Five wrong guesses reserve the five slots (TS PASSWORD_FAILURES).
        for _ in 0..5 {
            let wrong = post_json_cookie(
                &router,
                "/api/auth/confirm-identity",
                json!({ "password": "wrong horse 99" }),
                &cookie,
            )
            .await;
            assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
            let body = body_json(wrong).await;
            assert_eq!(body["code"], "INVALID_PASSWORD");
            assert_eq!(body["message"], "Invalid password");
        }
        assert!(
            !store
                .has_recent_identity_confirmation(&session.id, &user.id, now_ms())
                .await
                .unwrap()
        );
        // Sixth attempt (even the right password) hits the lockout.
        let locked = post_json_cookie(
            &router,
            "/api/auth/confirm-identity",
            json!({ "password": "correct horse 1" }),
            &cookie,
        )
        .await;
        assert_eq!(locked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body_json(locked).await["code"], "TOO_MANY_REQUESTS");

        // Fresh account: one wrong guess, then the right password mints
        // the five-minute proof and clears the attempts.
        let store2 = AuthStore::new_in_memory();
        let router2 = app(store2.clone());
        let sign_up2 = post_json(
            &router2,
            "/api/auth/sign-up/email",
            json!({ "email": "bob@example.test", "password": "correct horse 1", "name": "Bob" }),
        )
        .await;
        let body2 = body_json(sign_up2).await;
        let token2 = body2["token"].as_str().unwrap().to_owned();
        let cookie2 = format!("better-auth.session_token={token2}");
        let (user2, session2) = store2
            .resolve_session_token(&token2, now_unix())
            .await
            .unwrap()
            .expect("session");
        let wrong = post_json_cookie(
            &router2,
            "/api/auth/confirm-identity",
            json!({ "password": "wrong horse 99" }),
            &cookie2,
        )
        .await;
        assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
        let ok = post_json_cookie(
            &router2,
            "/api/auth/confirm-identity",
            json!({ "password": "correct horse 1" }),
            &cookie2,
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(body_json(ok).await, json!({ "success": true }));
        assert!(
            store2
                .has_recent_identity_confirmation(&session2.id, &user2.id, now_ms())
                .await
                .unwrap()
        );
        for slot in 0..IDENTITY_PASSWORD_FAILURES {
            assert!(
                store2
                    .find_verification(&identity_attempt_key(&user2.id, slot))
                    .await
                    .unwrap()
                    .is_none(),
                "attempt slot {slot} cleared on success"
            );
        }
        // Unauthenticated confirmation is refused (sessionMiddleware).
        let anon = post_json(
            &router2,
            "/api/auth/confirm-identity",
            json!({ "password": "correct horse 1" }),
        )
        .await;
        assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn confirm_identity_email_code_single_use_and_attempts() {
        let now = now_unix();
        let store = AuthStore::new_in_memory().with_email_enabled(true);
        let router = app(store.clone());
        let code = store.issue_otp("ada@example.test", now).await.unwrap();
        let (user, raw_token, session) = store
            .verify_otp("ada@example.test", &code, Some("Ada"), now)
            .await
            .unwrap();
        assert!(user.password_hash.is_none());
        let cookie = format!("better-auth.session_token={raw_token}");
        let seed_code = |attempts: usize, _expires_at_ms: i64| {
            identity_code_value(&user.id, &hash_identity_code("424242"), attempts)
        };
        let seed_store = store.clone();
        let seed_session_id = session.id.clone();
        let seed = move |value: String, expires_at_ms: i64| {
            let store = seed_store.clone();
            let session_id = seed_session_id.clone();
            async move {
                store
                    .create_verification(
                        &identity_code_key(&session_id),
                        &value,
                        expires_at_ms,
                        now_ms(),
                    )
                    .await
                    .unwrap();
            }
        };

        // Wrong guesses burn attempts; the third kills the code.
        seed(seed_code(0, 0), now_ms() + 600_000).await;
        for expected_attempts in [1usize, 2] {
            let wrong = post_json_cookie(
                &router,
                "/api/auth/confirm-identity",
                json!({ "code": "000000" }),
                &cookie,
            )
            .await;
            assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
            let body = body_json(wrong).await;
            assert_eq!(body["code"], "INVALID_OTP");
            assert_eq!(body["message"], "Invalid code");
            let stored = store
                .find_verification(&identity_code_key(&session.id))
                .await
                .unwrap()
                .expect("code survives a wrong guess");
            assert_eq!(
                parse_identity_code_value(&stored.value).map(|(_, _, attempts)| attempts),
                Some(expected_attempts)
            );
        }
        let third = post_json_cookie(
            &router,
            "/api/auth/confirm-identity",
            json!({ "code": "000000" }),
            &cookie,
        )
        .await;
        let body = body_json(third).await;
        assert_eq!(body["code"], "TOO_MANY_ATTEMPTS");
        assert_eq!(body["message"], "Request a new code");
        assert!(
            store
                .find_verification(&identity_code_key(&session.id))
                .await
                .unwrap()
                .is_none(),
            "exhausted code is consumed"
        );
        // Even the right code now reads as expired (single-use consume).
        let replay = post_json_cookie(
            &router,
            "/api/auth/confirm-identity",
            json!({ "code": "424242" }),
            &cookie,
        )
        .await;
        let body = body_json(replay).await;
        assert_eq!(body["code"], "OTP_EXPIRED");
        assert_eq!(body["message"], "Request a new code");

        // Reseeded code: correct guess confirms exactly once.
        seed(seed_code(0, 0), now_ms() + 600_000).await;
        let ok = post_json_cookie(
            &router,
            "/api/auth/confirm-identity",
            json!({ "code": "424242" }),
            &cookie,
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(body_json(ok).await, json!({ "success": true }));
        assert!(
            store
                .has_recent_identity_confirmation(&session.id, &user.id, now_ms())
                .await
                .unwrap()
        );
        let replay = post_json_cookie(
            &router,
            "/api/auth/confirm-identity",
            json!({ "code": "424242" }),
            &cookie,
        )
        .await;
        assert_eq!(body_json(replay).await["code"], "OTP_EXPIRED");

        // Expired and foreign-user codes refuse identically.
        seed(seed_code(0, 0), now_ms() - 60_000).await;
        let expired = post_json_cookie(
            &router,
            "/api/auth/confirm-identity",
            json!({ "code": "424242" }),
            &cookie,
        )
        .await;
        assert_eq!(body_json(expired).await["code"], "OTP_EXPIRED");
        seed(
            identity_code_value("user_other", &hash_identity_code("424242"), 0),
            now_ms() + 600_000,
        )
        .await;
        let foreign = post_json_cookie(
            &router,
            "/api/auth/confirm-identity",
            json!({ "code": "424242" }),
            &cookie,
        )
        .await;
        assert_eq!(body_json(foreign).await["code"], "OTP_EXPIRED");
        // Missing code refuses the same way.
        let missing =
            post_json_cookie(&router, "/api/auth/confirm-identity", json!({}), &cookie).await;
        assert_eq!(body_json(missing).await["code"], "OTP_EXPIRED");
    }

    #[tokio::test]
    async fn request_identity_code_guards() {
        let now = now_unix();
        let store = AuthStore::new_in_memory();
        store.set_email_enabled(false);
        let router = app(store.clone());
        // Passwordless user without mail delivery: unavailable.
        let code = store.issue_otp("ada@example.test", now).await.unwrap();
        let (user, raw_token, session) = store
            .verify_otp("ada@example.test", &code, Some("Ada"), now)
            .await
            .unwrap();
        let cookie = format!("better-auth.session_token={raw_token}");
        let refused = post_json_cookie(
            &router,
            "/api/auth/request-identity-code",
            json!({}),
            &cookie,
        )
        .await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        let body = body_json(refused).await;
        assert_eq!(body["code"], "EMAIL_CODE_UNAVAILABLE");
        assert_eq!(body["message"], "Email codes are not available");
        // With mail delivery the code row lands (hash only).
        store.set_email_enabled(true);
        let issued = post_json_cookie(
            &router,
            "/api/auth/request-identity-code",
            json!({}),
            &cookie,
        )
        .await;
        assert_eq!(issued.status(), StatusCode::OK);
        assert_eq!(body_json(issued).await, json!({ "success": true }));
        let stored = store
            .find_verification(&identity_code_key(&session.id))
            .await
            .unwrap()
            .expect("code row");
        let (code_user, code_hash, attempts) =
            parse_identity_code_value(&stored.value).expect("code value parses");
        assert_eq!(code_user, user.id);
        assert_eq!(attempts, 0);
        assert_eq!(code_hash.len(), 64);
        assert!(stored.expires_at_ms > now_ms());

        // Password accounts never take email codes.
        let sign_up = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "bob@example.test", "password": "correct horse 1", "name": "Bob" }),
        )
        .await;
        let token = body_json(sign_up).await["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let pw_cookie = format!("better-auth.session_token={token}");
        let refused = post_json_cookie(
            &router,
            "/api/auth/request-identity-code",
            json!({}),
            &pw_cookie,
        )
        .await;
        assert_eq!(body_json(refused).await["code"], "EMAIL_CODE_UNAVAILABLE");
        // Use a fresh quota to exercise the session check independently.
        let anon = post_json(&app(store), "/api/auth/request-identity-code", json!({})).await;
        assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn account_security_shape_and_fresh_oidc_proof() {
        let issuer = "https://idp.example.test";
        let store = AuthStore::new_in_memory()
            .with_oidc_config(Some(OidcConfig {
                issuer: issuer.into(),
                client_id: "offline-client".into(),
                client_secret: "offline-secret".into(),
                name: "Example SSO".into(),
                scopes: vec!["openid".into()],
                allow_signup_bypass: false,
                email_verified_claim: None,
            }))
            .with_email_enabled(false);
        let router = app(store.clone());
        let sign_up = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;
        let body = body_json(sign_up).await;
        let token = body["token"].as_str().unwrap().to_owned();
        let user_id = body["user"]["id"].as_str().unwrap().to_owned();
        let cookie = format!("better-auth.session_token={token}");
        let (_, session) = store
            .resolve_session_token(&token, now_unix())
            .await
            .unwrap()
            .expect("session");

        let anon = get_cookie(&router, "/api/auth/account-security", None).await;
        assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
        let security = get_cookie(&router, "/api/auth/account-security", Some(&cookie)).await;
        assert_eq!(security.status(), StatusCode::OK);
        assert_eq!(
            body_json(security).await,
            json!({
                "freshOidcAuth": false,
                "ssoLinked": false,
                "linkedProviderIds": [],
                "hasPassword": true,
                "passwordChangeEnabled": true,
                "emailDeletion": false,
                "sso": { "name": "Example SSO" },
            })
        );

        // Fresh OIDC proof flips only freshOidcAuth.
        store
            .record_oidc_proof(&session.id, &user_id, now_ms() + 300_000, now_ms())
            .await
            .unwrap();
        let security = get_cookie(&router, "/api/auth/account-security", Some(&cookie)).await;
        assert_eq!(body_json(security).await["freshOidcAuth"], true);
        assert!(
            store
                .has_recent_identity_confirmation(&session.id, &user_id, now_ms())
                .await
                .unwrap()
        );
        assert!(
            !store
                .has_recent_identity_confirmation(&session.id, &user_id, now_ms() + 300_001)
                .await
                .unwrap(),
            "proof dies with its window (exclusive expiry)"
        );
        // Tampered proof (another user's id) refuses.
        store
            .create_verification(
                &oidc_proof_key(&session.id),
                "user_someone_else",
                now_ms() + 300_000,
                now_ms(),
            )
            .await
            .unwrap();
        let security = get_cookie(&router, "/api/auth/account-security", Some(&cookie)).await;
        assert_eq!(body_json(security).await["freshOidcAuth"], false);
        assert!(
            !store
                .has_recent_identity_confirmation(&session.id, &user_id, now_ms())
                .await
                .unwrap()
        );
        // Expired proof refuses identically.
        store
            .record_oidc_proof(&session.id, &user_id, now_ms() - 60_000, now_ms())
            .await
            .unwrap();
        let security = get_cookie(&router, "/api/auth/account-security", Some(&cookie)).await;
        assert_eq!(body_json(security).await["freshOidcAuth"], false);

        // A currently-bound OIDC link shows in ssoLinked/providers.
        let account_id = oidc_account_subject(issuer, "subject-1");
        let encode = |value: &Value| {
            use base64::Engine;
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(value).unwrap())
        };
        let id_token = format!(
            "{}.{}.sig",
            encode(&json!({ "alg": "RS256" })),
            encode(&json!({ "iss": issuer, "sub": "subject-1" }))
        );
        store
            .link_oauth_account(OauthAccountRecord {
                provider_id: "oidc".into(),
                account_id,
                user_id: user_id.clone(),
                access_token: Some("access-plain".into()),
                refresh_token: None,
                id_token: Some(id_token),
                scope: None,
                created_at_unix: NOW,
                updated_at_unix: NOW,
            })
            .await
            .unwrap();
        let security = get_cookie(&router, "/api/auth/account-security", Some(&cookie)).await;
        let body = body_json(security).await;
        assert_eq!(body["ssoLinked"], true);
        assert_eq!(body["linkedProviderIds"], json!(["oidc"]));
    }

    /// OIDC reauth initiation -> callback driver (the google helper
    /// above is provider-fixed; this one carries `reauthenticate`).
    async fn drive_oidc_reauth<F>(
        router: &Router,
        fake: &FakeProvider,
        cookie: &str,
        claims_for_nonce: F,
    ) -> (Response, url::Url)
    where
        F: Fn(&str) -> Value,
    {
        let initiate = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("https://rakazo.example.test/api/auth/sign-in/social")
                    .header("content-type", "application/json")
                    .header("origin", "https://rakazo.example.test")
                    .header("cookie", cookie)
                    .body(Body::from(
                        json!({
                            "provider": "oidc",
                            "callbackURL": "https://rakazo.example.test/app",
                            "errorCallbackURL": "https://rakazo.example.test/sign-in",
                            "disableRedirect": true,
                            "additionalData": { "reauthenticate": true },
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(initiate.status(), StatusCode::OK, "reauth initiation");
        let state_cookie = initiate
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .to_owned();
        let body = body_json(initiate).await;
        let authorize: url::Url = body["url"].as_str().unwrap().parse().unwrap();
        let state_param = authorize
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let nonce = authorize
            .query_pairs()
            .find(|(k, _)| k == "nonce")
            .unwrap()
            .1
            .into_owned();
        *fake.claims.lock().expect("fake claims") = claims_for_nonce(&nonce);
        let callback = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "https://rakazo.example.test/api/auth/callback/oidc?code=fake-code&state={state_param}"
                    ))
                    .header("cookie", &state_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        (callback, authorize)
    }

    #[tokio::test]
    async fn oidc_reauth_callback_issues_proof_and_rejects_stale_or_foreign() {
        let fake = start_fake_provider().await;
        let issuer = fake.base_url.clone();
        let store = AuthStore::new_in_memory()
            .with_base_url("https://rakazo.example.test")
            .with_oidc_config(Some(OidcConfig {
                issuer: issuer.clone(),
                client_id: "offline-oidc-client".into(),
                client_secret: "offline-secret".into(),
                name: "Example SSO".into(),
                scopes: vec!["openid".into(), "email".into(), "profile".into()],
                allow_signup_bypass: false,
                email_verified_claim: None,
            }))
            .with_oauth_token_key(Some(test_token_key()))
            .with_email_enabled(false);
        let router = app(store.clone());
        let sign_up = post_json(
            &router,
            "/api/auth/sign-up/email",
            json!({ "email": "ada@example.test", "password": "correct horse 1", "name": "Ada" }),
        )
        .await;
        assert_eq!(sign_up.status(), StatusCode::OK);
        let sign_up_body = body_json(sign_up).await;
        let user_id = sign_up_body["user"]["id"].as_str().unwrap().to_owned();
        let cookie = format!(
            "better-auth.session_token={}",
            sign_up_body["token"].as_str().unwrap()
        );
        store
            .update_user_fields(&user_id, None, Some(true), None, None, now_unix())
            .await
            .unwrap();

        // Initiation guard: no current OIDC link yet -> 403 FORBIDDEN.
        let refused = post_json_cookie(
            &router,
            "/api/auth/sign-in/social",
            json!({
                "provider": "oidc",
                "callbackURL": "https://rakazo.example.test/app",
                "additionalData": { "reauthenticate": true },
            }),
            &cookie,
        )
        .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_json(refused).await["code"], "FORBIDDEN");

        // Link the current OIDC account (tokens seal at rest here).
        let account_id = oidc_account_subject(&issuer, "subject-1");
        let stored_id_token = mint_fake_id_token(&json!({
            "iss": issuer, "sub": "subject-1", "aud": "offline-oidc-client",
            "exp": now_unix() + 300,
        }));
        store
            .link_oauth_account(OauthAccountRecord {
                provider_id: "oidc".into(),
                account_id: account_id.clone(),
                user_id: user_id.clone(),
                access_token: Some("link-access".into()),
                refresh_token: Some("link-refresh".into()),
                id_token: Some(stored_id_token),
                scope: Some("openid".into()),
                created_at_unix: now_unix(),
                updated_at_unix: now_unix(),
            })
            .await
            .unwrap();
        {
            let inner = store.lock();
            let stored = &inner.oauth_accounts[&("oidc".to_string(), account_id.clone())];
            assert!(
                stored
                    .access_token
                    .as_deref()
                    .unwrap()
                    .starts_with("rkz1:oauth-v1:"),
                "linked tokens seal at rest behind the initiation guard"
            );
        }

        let claims = |sub: &str, auth_time: i64| {
            let sub = sub.to_string();
            let issuer = issuer.clone();
            move |nonce: &str| {
                json!({
                    "iss": issuer.clone(), "aud": "offline-oidc-client", "sub": sub.clone(),
                    "email": "ada@example.test", "email_verified": true,
                    "name": "Ada", "nonce": nonce,
                    "auth_time": auth_time, "iat": now_unix(), "exp": now_unix() + 300,
                })
            }
        };

        // Fresh auth_time: prompt=login&max_age=0, proof on the new session.
        let (callback, authorize) =
            drive_oidc_reauth(&router, &fake, &cookie, claims("subject-1", now_unix())).await;
        let param = |name: &str| {
            authorize
                .query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        assert_eq!(param("prompt").as_deref(), Some("login"));
        assert_eq!(param("max_age").as_deref(), Some("0"));
        assert_eq!(callback.status(), StatusCode::FOUND);
        assert_eq!(
            callback
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("https://rakazo.example.test/app")
        );
        let new_cookie = callback
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .to_owned();
        let presented = new_cookie
            .split_once('=')
            .map(|(_, v)| v)
            .unwrap_or_default();
        let (proof_user, proof_session) = store
            .resolve_session_token(presented, now_unix())
            .await
            .unwrap()
            .expect("new session");
        assert_eq!(proof_user.id, user_id);
        let proof = store
            .find_verification(&oidc_proof_key(&proof_session.id))
            .await
            .unwrap()
            .expect("oidc proof row");
        assert_eq!(proof.value, user_id);
        assert!(proof.expires_at_ms > now_ms(), "proof live");
        assert!(
            proof.expires_at_ms <= now_ms() + 300_000 + 5_000,
            "proof rides auth_time + 5min: {}",
            proof.expires_at_ms
        );
        assert!(
            store
                .has_recent_identity_confirmation(&proof_session.id, &user_id, now_ms())
                .await
                .unwrap()
        );
        assert!(
            store
                .fresh_oidc_auth(&proof_session.id, &user_id, now_ms())
                .await
                .unwrap()
        );
        // Exchange tokens refreshed the stored account (sealed, openable).
        let refreshed = store
            .oauth_account("oidc", &account_id)
            .await
            .unwrap()
            .expect("account");
        assert_eq!(refreshed.access_token.as_deref(), Some("fake-access"));
        assert_eq!(refreshed.refresh_token.as_deref(), Some("fake-refresh"));
        {
            let inner = store.lock();
            let stored = &inner.oauth_accounts[&("oidc".to_string(), account_id.clone())];
            assert!(
                stored
                    .access_token
                    .as_deref()
                    .unwrap()
                    .starts_with("rkz1:oauth-v1:")
            );
            assert!(
                stored
                    .refresh_token
                    .as_deref()
                    .unwrap()
                    .starts_with("rkz1:oauth-v1:")
            );
        }

        // Stale auth_time (10 min old) is refused before any proof.
        let (stale, _) = drive_oidc_reauth(
            &router,
            &fake,
            &cookie,
            claims("subject-1", now_unix() - 600),
        )
        .await;
        let location = stale
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            location.contains("error=unable_to_get_user_info"),
            "{location}"
        );

        // A different subject (not a bound account) is refused too.
        let (foreign, _) =
            drive_oidc_reauth(&router, &fake, &cookie, claims("subject-2", now_unix())).await;
        let location = foreign
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            location.contains("error=unable_to_get_user_info"),
            "{location}"
        );
        fake.handle.abort();
    }
}
