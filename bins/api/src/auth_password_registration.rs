use axum::{
    Json,
    extract::{Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use rakazo_adapters::TransactionalEmail;
use rakazo_auth::{hash_password, hash_session_token, random_b64url_token, verify_password};
use serde::Deserialize;
use serde_json::json;
use url::Url;

use super::registration::SignupPolicy;
use super::{
    AuthError, AuthResult, AuthState, AuthStore, SessionRecord, SignInEmailRequest,
    SignUpEmailRequest, UserRecord, create_session, deliver_email, escape_html, new_id,
    normalize_email, now_unix, signed_in_response, user_dto, validate_password,
};

const VERIFICATION_EXPIRES_IN_SECONDS: i64 = 60 * 60;
const VERIFICATION_PATH: &str = "/api/auth/verify-email";
const DEFAULT_WEB_ORIGIN: &str = "http://127.0.0.1:5173";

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

pub(crate) fn password_user(
    email: String,
    password: &str,
    name: Option<&str>,
    now_unix: i64,
) -> AuthResult<UserRecord> {
    validate_password(password)?;
    let password_hash =
        hash_password(password).map_err(|_| AuthError::internal("Could not hash the password"))?;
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
        deactivated_at_unix: None,
        created_at_unix: now_unix,
        updated_at_unix: now_unix,
    })
}

pub(crate) fn check_password(user: Option<UserRecord>, password: &str) -> AuthResult<UserRecord> {
    let user = user.ok_or_else(AuthError::invalid_email_or_password)?;
    let stored = user
        .password_hash
        .as_deref()
        .ok_or_else(AuthError::invalid_email_or_password)?;
    if !verify_password(password, stored)
        .map_err(|_| AuthError::internal("Could not verify the password"))?
    {
        return Err(AuthError::invalid_email_or_password());
    }
    if user.is_deactivated() {
        return Err(AuthError::account_deactivated());
    }
    Ok(user)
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
        if let Some(pg) = &self.pg {
            return pg
                .register_password(email, password, name, now_unix, headers, email_delivery)
                .await;
        }
        let policy = &self.signup_policy;
        let email = policy
            .admit_password(email, headers, email_delivery)?
            .into_string();
        let user = password_user(email, password, name, now_unix)?;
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
            Some(create_session(&mut inner, &user.id, now_unix)?)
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
        SignupPolicy::check_address(email)?;
        if let Some(pg) = &self.pg {
            return pg.password_sign_in(email, password, now).await;
        }
        let email = normalize_email(email)?;
        let existing = self.lock().users_by_email.get(&email).cloned();
        let user = check_password(existing, password)?;
        if self.signup_policy.has_allowlist() && !user.email_verified {
            return Ok(PasswordSignIn::VerificationRequired(user));
        }
        let (token, session) = create_session(&mut self.lock(), &user.id, now)?;
        Ok(PasswordSignIn::SignedIn(user, token, session))
    }

    async fn mark_email_verified(&self, user_id: &str, email: &str, now: i64) -> AuthResult<bool> {
        if let Some(pg) = &self.pg {
            return pg.mark_email_verified(user_id, email, now).await;
        }
        let mut inner = self.lock();
        let Some(user) = inner.users_by_email.get_mut(email) else {
            return Ok(false);
        };
        if user.id != user_id || user.is_deactivated() {
            return Ok(false);
        }
        user.email_verified = true;
        user.updated_at_unix = now;
        Ok(true)
    }
}

pub(super) async fn sign_up(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<SignUpEmailRequest>,
) -> AuthResult<Response> {
    let now = now_unix();
    let delivery = state.store.email_enabled();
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
    if delivery && registration.created {
        send_verification(&state, &registration.user, now).await;
    }
    match registration.session {
        Some((token, _)) => Ok(signed_in_response(&state.store, registration.user, token)),
        None => Ok(
            Json(json!({ "token": null, "user": user_dto(&registration.user) })).into_response(),
        ),
    }
}

pub(super) async fn sign_in(
    State(state): State<AuthState>,
    Json(body): Json<SignInEmailRequest>,
) -> AuthResult<Response> {
    let now = now_unix();
    match state
        .store
        .password_sign_in(&body.email, &body.password, now)
        .await?
    {
        PasswordSignIn::SignedIn(user, token, _) => {
            Ok(signed_in_response(&state.store, user, token))
        }
        PasswordSignIn::VerificationRequired(user) => {
            if state.store.email_enabled() {
                send_verification(&state, &user, now).await;
            }
            Err(email_not_verified())
        }
    }
}

fn sign_in_url() -> AuthResult<Url> {
    let web = match std::env::var("WEB_ORIGIN") {
        Ok(web) if !web.trim().is_empty() => web,
        Ok(_) | Err(std::env::VarError::NotPresent) => DEFAULT_WEB_ORIGIN.to_owned(),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(AuthError::internal("Invalid web origin"));
        }
    };
    Url::parse(web.trim())
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
        .and_then(|url| url.join("/sign-in").ok())
        .ok_or_else(|| AuthError::internal("Invalid web origin"))
}

fn verification_identifier(token: &str) -> String {
    format!("email-verification-{}", hash_session_token(token))
}

async fn verification_link(store: &AuthStore, user: &UserRecord, now: i64) -> AuthResult<Url> {
    let mut link = Url::parse(&store.base_url())
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
        .ok_or_else(|| AuthError::internal("Invalid authentication base URL"))?;
    let path = format!("{}{VERIFICATION_PATH}", link.path().trim_end_matches('/'));
    link.set_path(&path);
    link.set_query(None);
    link.set_fragment(None);
    let callback = sign_in_url()?;
    let token = random_b64url_token()
        .map_err(|_| AuthError::internal("Could not issue email verification"))?;
    let value = json!([user.id, user.email]).to_string();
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

async fn send_verification(state: &AuthState, user: &UserRecord, now: i64) {
    let link = match verification_link(&state.store, user, now).await {
        Ok(link) => link,
        Err(_) => {
            tracing::error!("could not issue email verification");
            return;
        }
    };
    let mut message = TransactionalEmail::new(
        &user.email,
        "Verify your Rakazo email",
        format!(
            "Verify your Rakazo email:\n\n{link}\n\nThen return to Rakazo to sign in. This link expires in one hour."
        ),
    );
    message.html = Some(format!(
        "<p><a href=\"{}\">Verify email</a></p><p>Then return to Rakazo to sign in. This link expires in one hour.</p>",
        escape_html(link.as_str()),
    ));
    deliver_email(&state.mailer, message).await;
}

#[derive(Deserialize)]
pub(super) struct VerifyEmailQuery {
    token: String,
}

pub(super) async fn verify_email(
    State(state): State<AuthState>,
    Query(query): Query<VerifyEmailQuery>,
) -> AuthResult<Response> {
    let now = now_unix();
    let callback = sign_in_url()?;
    let key = verification_identifier(&query.token);
    let proof = state
        .store
        .find_verification(&key)
        .await?
        .filter(|proof| proof.expires_at_ms > now * 1000)
        .ok_or_else(AuthError::invalid_token)?;
    let (id, email): (String, String) = serde_json::from_str(&proof.value)
        .map_err(|_| AuthError::internal("Invalid email verification record"))?;
    if !state.store.mark_email_verified(&id, &email, now).await? {
        return Err(AuthError::invalid_token());
    }
    state.store.delete_verification(&key).await?;
    let mut response = super::redirect_response(callback.as_str());
    response.headers_mut().insert(
        axum::http::header::REFERRER_POLICY,
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    Ok(response)
}
