use axum::{
    Json,
    extract::{Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use rakazo_adapters::TransactionalEmail;
use rakazo_auth::{hash_password, hash_session_token, random_b64url_token, verify_password};
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

use super::registration::SignupPolicy;
use super::{
    AuthError, AuthResult, AuthState, AuthStore, SessionRecord, SignInEmailRequest,
    SignUpEmailRequest, UserRecord, create_session, escape_html, new_id, normalize_email, now_unix,
    signed_in_response, user_dto, validate_password,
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
    let Some((user, stored)) = user
        .as_ref()
        .and_then(|user| user.password_hash.as_deref().map(|hash| (user, hash)))
    else {
        // Apply the configured hashing work even when no credential row exists.
        hash_password(password).map_err(|_| AuthError::internal("Could not hash the password"))?;
        return Err(AuthError::invalid_email_or_password());
    };
    if !verify_password(password, stored)
        .map_err(|_| AuthError::internal("Could not verify the password"))?
    {
        return Err(AuthError::invalid_email_or_password());
    }
    if user.is_deactivated() {
        return Err(AuthError::account_deactivated());
    }
    Ok(user.clone())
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
        let checked = check_password(existing, password)?;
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

    async fn verify_mailbox_link(&self, identifier: &str, now: i64) -> AuthResult<()> {
        if let Some(pg) = &self.pg {
            return pg.verify_mailbox_link(identifier, now).await;
        }
        let mut inner = self.lock();
        let record = inner
            .verifications
            .get(identifier)
            .ok_or_else(AuthError::invalid_token)?;
        if record.expires_at_ms <= now * 1000 {
            inner.verifications.remove(identifier);
            return Err(AuthError::invalid_token());
        }
        let mut proof = EmailVerification::read(&record.value)?;
        let expires_at_ms = record.expires_at_ms;
        let mut user = inner
            .user_by_id(&proof.user_id)
            .filter(|user| proof.matches(user))
            .cloned()
            .ok_or_else(AuthError::invalid_token)?;
        let used_value = if !proof.used {
            proof.used = true;
            Some(proof.value()?)
        } else {
            None
        };
        if !user.email_verified {
            self.revoke_unproven_credentials(&mut inner, &mut user, now);
            user.email_verified = true;
            inner.insert_user(&user);
        }
        if let Some(value) = used_value {
            inner.verifications.insert(
                identifier.to_owned(),
                super::VerificationRecord {
                    value,
                    expires_at_ms,
                },
            );
        }
        Ok(())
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
) -> AuthResult<Response> {
    let now = now_unix();
    let delivery = state.store.email_enabled();
    let mail = if delivery {
        // Both new and existing addresses reserve space before touching the store.
        state
            .store
            .signup_policy
            .admit_password(&body.email, Some(&headers), true)?;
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
    if let Some(mail) = mail {
        let message = if registration.created {
            Some(verification_email(&state.store, &registration.user, now).await?)
        } else {
            None
        };
        mail.submit(message);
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
                let mail = state.mail.reserve()?;
                mail.submit(Some(verification_email(&state.store, &user, now).await?));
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
    store: &AuthStore,
    user: &UserRecord,
    now: i64,
) -> AuthResult<TransactionalEmail> {
    let link = verification_link(store, user, now).await?;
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
    Ok(message)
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
    state.store.verify_mailbox_link(&key, now).await?;
    let mut response = super::redirect_response(callback.as_str());
    response.headers_mut().insert(
        axum::http::header::REFERRER_POLICY,
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    Ok(response)
}
