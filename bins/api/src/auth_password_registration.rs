use std::{
    sync::{Arc, LazyLock},
    thread::available_parallelism,
    time::Duration,
};

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rakazo_adapters::TransactionalEmail;
use rakazo_auth::{
    derive_key, hash_password, hash_session_token, random_b64url_token, sign_value,
    verify_password, verify_signed_value,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

use crate::auth_rate_limit::{AuthRouteError, MailKind, PasswordOutcome};

use super::registration::SignupPolicy;
use super::{
    AuthError, AuthResult, AuthState, AuthStore, SessionRecord, SignInEmailRequest,
    SignUpEmailRequest, UserRecord, create_session, escape_html, new_id, normalize_email, now_unix,
    presented_token, secure_cookie_suffix, signed_in_response, user_dto, validate_password,
};

const VERIFICATION_EXPIRES_IN_SECONDS: i64 = 60 * 60;
const VERIFICATION_PATH: &str = "/api/auth/verify-email";
const SIGNUP_COOKIE: &str = "rakazo.signup";
const SECURE_SIGNUP_COOKIE: &str = "__Host-rakazo.signup";
const SIGNUP_COOKIE_PURPOSE: &[u8] = b"rakazo:signup-browser-proof:v1";
const SIGNUP_COOKIE_KEY_BYTES: usize = 32;
const PASSWORD_WORK_TIMEOUT: Duration = Duration::from_secs(3);

static PASSWORD_WORKERS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let workers = available_parallelism().map(|parallelism| parallelism.get()).unwrap_or_else(|_| {
        tracing::warn!("available parallelism unknown, using one password worker");
        1
    });
    Arc::new(Semaphore::new(workers))
});

pub(super) struct PasswordWorkPermit(OwnedSemaphorePermit);

pub(crate) struct PasswordRegistration {
    pub(crate) user: UserRecord,
    pub(crate) session: Option<(String, SessionRecord)>,
    pub(crate) created: bool,
}

impl PasswordRegistration {
    pub(crate) fn into_signed_in(self) -> AuthResult<(UserRecord, String, SessionRecord)> {
        let (token, session) = self.session.ok_or_else(registration_requires_email)?;
        Ok((self.user, token, session))
    }
}

pub(crate) enum PasswordSignIn {
    SignedIn(UserRecord, String, SessionRecord),
    VerificationRequired(UserRecord),
}

impl PasswordSignIn {
    pub(crate) fn into_signed_in(self) -> AuthResult<(UserRecord, String, SessionRecord)> {
        match self {
            Self::SignedIn(user, token, session) => Ok((user, token, session)),
            Self::VerificationRequired(_) => Err(email_not_verified()),
        }
    }
}

pub(super) async fn acquire_password_worker() -> AuthResult<PasswordWorkPermit> {
    #[cfg(test)]
    let test_workers = tests::TEST_PASSWORD_WORKERS.try_with(Arc::clone).ok();
    #[cfg(test)]
    let workers = test_workers.unwrap_or_else(|| PASSWORD_WORKERS.clone());
    #[cfg(not(test))]
    let workers = PASSWORD_WORKERS.clone();

    let permit = tokio::time::timeout(PASSWORD_WORK_TIMEOUT, workers.acquire_owned())
        .await
        .map_err(|_| AuthError::unavailable())?
        .map_err(|_| {
            tracing::error!("password worker semaphore closed");
            AuthError::unavailable()
        })?;
    Ok(PasswordWorkPermit(permit))
}

pub(super) async fn password_work<T: Send + 'static>(
    permit: PasswordWorkPermit,
    work: impl FnOnce() -> AuthResult<T> + Send + 'static,
) -> AuthResult<T> {
    tokio::task::spawn_blocking(move || {
        // The worker owns the permit even if its caller is dropped.
        let _permit = permit.0;
        work()
    }).await.map_err(|_| {
        tracing::error!("password worker failed");
        AuthError::internal("Password worker failed")
    })?
}

pub(crate) async fn new_password_hash(password: &str) -> AuthResult<String> {
    let password = password.to_owned();
    let permit = acquire_password_worker().await?;
    password_work(permit, move || {
        hash_password(&password).map_err(|_| AuthError::internal("Could not hash the password"))
    }).await
}

pub(crate) async fn password_user(
    email: String,
    password: &str,
    name: Option<&str>,
    now_unix: i64,
) -> AuthResult<UserRecord> {
    validate_password(password)?;
    let password_hash = new_password_hash(password).await?;
    Ok(UserRecord {
        id: new_id("user"),
        name: name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| email.split('@').next().unwrap_or("User"))
            .to_owned(),
        email,
        password_hash: Some(password_hash),
        email_verified: false,
        image: None,
        labs: Vec::new(),
        deactivated_at_unix: None,
        created_at_unix: now_unix,
        updated_at_unix: now_unix,
    })
}

pub(crate) async fn check_password(user: Option<UserRecord>, password: &str) -> AuthResult<UserRecord> {
    let password = password.to_owned();
    let permit = acquire_password_worker().await?;
    password_work(permit, move || {
        let Some(user) = user.filter(|user| user.password_hash.is_some()) else {
            // Apply the configured hashing work even when no credential row exists.
            hash_password(&password).map_err(|_| AuthError::internal("Could not hash the password"))?;
            return Err(AuthError::invalid_email_or_password());
        };
        let stored = user.password_hash.as_deref().expect("credential row has a password");
        if !verify_password(&password, stored)
            .map_err(|_| AuthError::internal("Could not verify the password"))?
        {
            return Err(AuthError::invalid_email_or_password());
        }
        if user.is_deactivated() {
            return Err(AuthError::account_deactivated());
        }
        Ok(user)
    }).await
}

fn registration_requires_email() -> AuthError {
    AuthError::new("BAD_REQUEST", "Registration requires email delivery", 400)
}

fn email_not_verified() -> AuthError {
    AuthError::new("EMAIL_NOT_VERIFIED", "Email not verified", 403)
}

impl AuthStore {
    /// Create a password account with an immediate session when the policy permits it.
    pub async fn sign_up(
        &self,
        email: &str,
        password: &str,
        name: Option<&str>,
        now_unix: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
        self.register_password(email, password, name, now_unix, None, false)
            .await?
            .into_signed_in()
    }

    async fn register_password(
        &self,
        email: &str,
        password: &str,
        name: Option<&str>,
        now_unix: i64,
        headers: Option<&HeaderMap>,
        email_delivery: bool,
    ) -> AuthResult<PasswordRegistration> {
        self.signup_policy.require_password_auth()?;
        if let Some(pg) = &self.pg {
            return pg
                .register_password(email, password, name, now_unix, headers, email_delivery)
                .await;
        }
        let policy = &self.signup_policy;
        let email = policy
            .admit_password(email, headers, email_delivery)?
            .into_string();
        let user = password_user(email, password, name, now_unix).await?;
        let mut inner = self.lock();
        if inner.users_by_email.contains_key(&user.email) {
            if policy.has_allowlist() {
                return Ok(PasswordRegistration {
                    user,
                    session: None,
                    created: false,
                });
            }
            return Err(AuthError::user_already_exists());
        }
        let session = if policy.has_allowlist() {
            None
        } else {
            let session = create_session(policy, &user, false, now_unix)?;
            inner.insert_session(&session.1);
            Some(session)
        };
        inner.insert_user(&user);
        Ok(PasswordRegistration {
            user,
            session,
            created: true,
        })
    }

    pub async fn sign_in(
        &self,
        email: &str,
        password: &str,
        now_unix: i64,
    ) -> AuthResult<(UserRecord, String, SessionRecord)> {
        self.password_sign_in(email, password, now_unix)
            .await?
            .into_signed_in()
    }

    async fn password_sign_in(
        &self,
        email: &str,
        password: &str,
        now: i64,
    ) -> AuthResult<PasswordSignIn> {
        self.signup_policy.require_password_auth()?;
        SignupPolicy::check_address(email)?;
        if let Some(pg) = &self.pg {
            return pg.password_sign_in(email, password, now).await;
        }
        let email = normalize_email(email)?;
        let existing = self.lock().users_by_email.get(&email).cloned();
        let checked = check_password(existing, password).await?;
        let mut inner = self.lock();
        let user = inner
            .user_by_id(&checked.id)
            .filter(|user| user.email == email && user.password_hash == checked.password_hash)
            .cloned()
            .ok_or_else(AuthError::invalid_email_or_password)?;
        if user.is_deactivated() {
            return Err(AuthError::account_deactivated());
        }
        if self.signup_policy.has_allowlist() && !user.email_verified {
            return Ok(PasswordSignIn::VerificationRequired(user));
        }
        let (token, session) = create_session(&self.signup_policy, &user, false, now)?;
        inner.insert_session(&session);
        Ok(PasswordSignIn::SignedIn(user, token, session))
    }

    async fn verify_mailbox_link(
        &self,
        identifier: &str,
        browser: &VerificationBrowser,
        now: i64,
    ) -> AuthResult<bool> {
        if let Some(pg) = &self.pg {
            return pg.verify_mailbox_link(identifier, browser, now).await;
        }
        let mut inner = self.lock();
        let Some(record) = inner.verifications.get(identifier) else {
            return Ok(false);
        };
        if record.expires_at_ms <= now * 1000 {
            return Ok(false);
        }
        let mut proof = EmailVerification::read(&record.value)?;
        let expires_at_ms = record.expires_at_ms;
        let Some(mut user) = inner
            .user_by_id(&proof.user_id)
            .filter(|user| proof.matches(user))
            .cloned()
        else {
            return Ok(false);
        };
        let owns_session = browser
            .session_token
            .as_deref()
            .and_then(|token| inner.sessions_by_hash.get(&hash_session_token(token)))
            .is_some_and(|session| {
                session.user_id == user.id
                    && session.expires_at_unix > now
                    && self.session_owner_allowed(&inner, &user)
            });
        if !browser.has_signup_proof(&user.id) && !owns_session {
            return Ok(false);
        }
        if !proof.used {
            proof.used = true;
            let value = proof.value()?;
            inner.verifications.insert(
                identifier.to_owned(),
                super::VerificationRecord {
                    value,
                    expires_at_ms,
                },
            );
        }
        if !user.email_verified {
            user.email_verified = true;
            user.updated_at_unix = now;
            inner.insert_user(&user);
        }
        Ok(true)
    }

    fn signup_cookie_key(&self) -> AuthResult<String> {
        if let Some(secret) = self.secret() {
            let derived = derive_key(
                secret.as_bytes(),
                &[],
                SIGNUP_COOKIE_PURPOSE,
                SIGNUP_COOKIE_KEY_BYTES,
            )
            .map_err(|_| AuthError::internal("Could not derive sign-up cookie key"))?;
            return Ok(URL_SAFE_NO_PAD.encode(derived));
        }
        // A server without a configured signing secret can still sign its own cookies.
        let mut key = self
            .signup_cookie_key
            .lock()
            .expect("sign-up cookie key poisoned");
        if let Some(key) = key.as_ref() {
            return Ok(key.clone());
        }
        let generated = random_b64url_token()
            .map_err(|_| AuthError::internal("Could not generate sign-up cookie key"))?;
        *key = Some(generated.clone());
        Ok(generated)
    }

    fn signup_cookie_settings(&self) -> (&'static str, &'static str) {
        let suffix = secure_cookie_suffix(self);
        let name = if suffix.is_empty() {
            SIGNUP_COOKIE
        } else {
            SECURE_SIGNUP_COOKIE
        };
        (name, suffix)
    }

    pub(super) fn signup_cookie(
        &self,
        user_id: &str,
        now: i64,
        owns_account: bool,
    ) -> AuthResult<HeaderValue> {
        let expires = now + VERIFICATION_EXPIRES_IN_SECONDS;
        let key = if owns_account {
            self.signup_cookie_key()?
        } else {
            // Duplicate sign-ups get the same cookie format without granting browser proof.
            random_b64url_token()
                .map_err(|_| AuthError::internal("Could not issue sign-up cookie"))?
        };
        let signed = sign_value(&format!("{user_id}:{expires}"), &key);
        let (name, suffix) = self.signup_cookie_settings();
        HeaderValue::from_str(&format!(
            "{name}={signed}; Path=/; HttpOnly; SameSite=Lax; Max-Age={VERIFICATION_EXPIRES_IN_SECONDS}{suffix}",
        ))
        .map_err(|_| AuthError::internal("Could not issue sign-up cookie"))
    }

    fn signup_user_id(&self, headers: &HeaderMap, now: i64) -> AuthResult<Option<String>> {
        let (expected_name, _) = self.signup_cookie_settings();
        let cookie = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|part| part.trim().split_once('='))
            .find_map(|(name, value)| (name == expected_name).then_some(value));
        let Some(cookie) = cookie else {
            return Ok(None);
        };
        Ok(verify_signed_value(cookie, &self.signup_cookie_key()?).and_then(|claim| {
            let (id, expiry) = claim.split_once(':')?;
            (expiry.parse::<i64>().ok()? > now).then(|| id.to_owned())
        }))
    }
}

pub(crate) struct VerificationBrowser {
    signup_user_id: Option<String>,
    pub(crate) session_token: Option<String>,
}

impl VerificationBrowser {
    fn from_headers(store: &AuthStore, headers: &HeaderMap, now: i64) -> AuthResult<Self> {
        Ok(Self {
            signup_user_id: store.signup_user_id(headers, now)?,
            session_token: presented_token(headers, store),
        })
    }

    pub(crate) fn has_signup_proof(&self, user_id: &str) -> bool {
        self.signup_user_id.as_deref() == Some(user_id)
    }

    fn has_credentials(&self) -> bool {
        self.signup_user_id.is_some() || self.session_token.is_some()
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct EmailVerification {
    pub(crate) user_id: String,
    email: String,
    pub(crate) used: bool,
}

impl EmailVerification {
    pub(crate) fn read(value: &str) -> AuthResult<Self> {
        if value.starts_with('[') {
            let (user_id, email) = serde_json::from_str(value)
                .map_err(|_| AuthError::internal("Invalid email verification record"))?;
            Ok(Self {
                user_id,
                email,
                used: false,
            })
        } else {
            serde_json::from_str(value)
                .map_err(|_| AuthError::internal("Invalid email verification record"))
        }
    }

    pub(crate) fn value(&self) -> AuthResult<String> {
        serde_json::to_string(self)
            .map_err(|_| AuthError::internal("Could not write email verification record"))
    }

    pub(crate) fn matches(&self, user: &UserRecord) -> bool {
        self.email == user.email
            && !user.is_deactivated()
            && (!self.used || user.email_verified)
            && !rakazo_auth::is_messaging_email(&user.email)
    }
}

pub(super) async fn sign_up(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<SignUpEmailRequest>,
) -> Result<Response, AuthRouteError> {
    let now = now_unix();
    let delivery = state.store.email_enabled();
    let mail = if delivery {
        // Both new and existing addresses reserve space before touching the store.
        let email = state
            .store
            .signup_policy
            .admit_password(&body.email, Some(&headers), true)?
            .into_string();
        state.limits.check_mail(MailKind::Verification, &email, &headers).await?;
        Some(state.mail.reserve()?)
    } else {
        None
    };
    let registration = state
        .store
        .register_password(
            &body.email,
            &body.password,
            body.name.as_deref(),
            now,
            Some(&headers),
            delivery,
        )
        .await?;
    let store = &state.store;
    let mut browser_user_id = None;
    if !registration.created
        && let Some(id) = store.signup_user_id(&headers, now)?
        && store
            .get_user_by_id(&id)
            .await
            .map_err(|_| AuthError::internal("Could not check the sign-up cookie"))?
            .is_some_and(|user| user.email == registration.user.email)
    {
        browser_user_id = Some(id);
    }
    let cookie = store.signup_cookie(
        browser_user_id.as_deref().unwrap_or(&registration.user.id),
        now,
        registration.created || browser_user_id.is_some(),
    )?;
    if let Some(mail) = mail {
        let message = if registration.created {
            Some(verification_email(&state, &registration.user, now).await?)
        } else {
            None
        };
        mail.submit(message);
    }
    let mut response = match registration.session {
        Some((token, _)) => signed_in_response(&state.store, &registration.user, token),
        None => {
            Json(json!({ "token": null, "user": user_dto(&registration.user) })).into_response()
        }
    };
    response.headers_mut().append(header::SET_COOKIE, cookie);
    Ok(response)
}

pub(super) async fn sign_in(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<SignInEmailRequest>,
) -> Result<Response, AuthRouteError> {
    SignupPolicy::check_address(&body.email)?;
    let email = normalize_email(&body.email)?;
    let attempt = state.limits.reserve_password(&email, &headers).await?;
    let now = now_unix();
    let sign_in = state
        .store
        .password_sign_in(&email, &body.password, now)
        .await;
    let outcome = match &sign_in {
        Ok(_) => PasswordOutcome::Verified,
        Err(error) if error.code == AuthError::INVALID_CREDENTIALS_CODE => {
            PasswordOutcome::Failure
        }
        Err(error) if error.code == AuthError::ACCOUNT_DEACTIVATED_CODE => {
            PasswordOutcome::Verified
        }
        Err(_) => PasswordOutcome::Unchecked,
    };
    if let Err(error) = state.limits.finish_password(attempt, outcome).await {
        if let Ok(PasswordSignIn::SignedIn(_, token, _)) = &sign_in
            && state.store.sign_out(token).await.is_err()
        {
            tracing::warn!("could not revoke an undelivered authentication session");
        }
        return Err(error.into());
    }
    match sign_in? {
        PasswordSignIn::SignedIn(user, token, _) => {
            let response = signed_in_response(&state.store, &user, token);
            Ok(state.limits.with_browser_cookie(response, &state.store, &user, &headers, now_unix()))
        }
        PasswordSignIn::VerificationRequired(user) => {
            let cookie = state.store.signup_cookie(&user.id, now, true)?;
            if state.store.email_enabled() {
                state.limits.check_mail(MailKind::Verification, &email, &headers).await?;
                let mail = state.mail.reserve()?;
                mail.submit(Some(verification_email(&state, &user, now).await?));
            }
            let mut response = email_not_verified().into_response();
            response.headers_mut().append(header::SET_COOKIE, cookie);
            Ok(response)
        }
    }
}

fn verification_identifier(token: &str) -> String {
    format!("email-verification-{}", hash_session_token(token))
}

async fn verification_link(state: &AuthState, user: &UserRecord, now: i64) -> AuthResult<Url> {
    let store = &state.store;
    let mut link = super::redirects::absolute_url(&store.base_url())
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
        .ok_or_else(|| AuthError::internal("Invalid authentication base URL"))?;
    let path = format!("{}{VERIFICATION_PATH}", link.path().trim_end_matches('/'));
    link.set_path(&path);
    link.set_query(None);
    link.set_fragment(None);
    let callback = state.redirects()?.web_url("/sign-in")?;
    let token = random_b64url_token()
        .map_err(|_| AuthError::internal("Could not issue email verification"))?;
    let value = EmailVerification {
        user_id: user.id.clone(),
        email: user.email.clone(),
        used: false,
    }
    .value()?;
    store
        .create_verification(
            &verification_identifier(&token),
            &value,
            (now + VERIFICATION_EXPIRES_IN_SECONDS) * 1000,
            now * 1000,
        )
        .await?;
    link.query_pairs_mut()
        .append_pair("token", &token)
        .append_pair("callbackURL", callback.as_str());
    Ok(link)
}

async fn verification_email(
    state: &AuthState,
    user: &UserRecord,
    now: i64,
) -> AuthResult<TransactionalEmail> {
    let link = verification_link(state, user, now).await?;
    let instructions = "Open this link in the browser where you signed up or signed in with your password. If you use a different browser, sign in with an emailed code instead. This link expires in one hour.";
    let mut message = TransactionalEmail::new(
        &user.email,
        "Verify your Rakazo email",
        format!("Verify your Rakazo email:\n\n{link}\n\n{instructions}"),
    );
    message.html = Some(format!(
        "<p><a href=\"{}\">Verify email</a></p><p>{instructions}</p>",
        escape_html(link.as_str()),
    ));
    Ok(message)
}

#[derive(Deserialize)]
pub(super) struct VerifyEmailQuery {
    token: Option<String>,
}

pub(super) async fn verify_email(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Query(query): Query<VerifyEmailQuery>,
) -> AuthResult<Response> {
    let now = now_unix();
    let mut callback = state.redirects()?.web_url("/sign-in")?;
    let browser = VerificationBrowser::from_headers(&state.store, &headers, now)?;
    let verified = match query.token.filter(|token| !token.is_empty()) {
        Some(token) if browser.has_credentials() => {
            let key = verification_identifier(&token);
            state.store.verify_mailbox_link(&key, &browser, now).await?
        }
        _ => false,
    };
    if !verified {
        callback
            .query_pairs_mut()
            .append_pair("error", "EMAIL_VERIFICATION_REQUIRED")
            .append_pair("verification", "email-code");
    }
    let mut response = super::redirect_response(callback.as_str());
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

#[cfg(test)]
#[path = "auth_password_registration_tests.rs"]
mod tests;
