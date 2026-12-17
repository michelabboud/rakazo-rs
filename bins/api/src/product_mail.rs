//! Product mail entry points (ACC-21): the welcome hook on
//! new sessions (W1-W3), the signed one-click unsubscribe
//! link and page (U1-U2), and the welcome mail's global
//! install. TS sources:
//! `apps/api/src/email/marketing-email.ts` (`sendWelcomeEmail`,
//! `unsubscribeToken`, `unsubscribeUrl`, `validUnsubscribeToken`,
//! `unsubscribePage`) and `apps/api/src/app.ts` (the routes and
//! the `afterSignIn` wiring).

use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use hmac::{Hmac, Mac};
use rakazo_adapters::email::copy::{EmailCopy, deployment_copy};
use rakazo_adapters::email::{EmailCopyId, email_locale, welcome as welcome_template};
use serde::Deserialize;
use sha2::Sha256;
use sqlx::PgPool;

use crate::auth_routes::AuthMailQueue;

type HmacSha256 = Hmac<Sha256>;

/// The unsubscribe path (`UNSUBSCRIBE_PATH`).
pub const UNSUBSCRIBE_PATH: &str = "/api/v1/email/unsubscribe";

/// The signed token for a person (U1): HMAC-SHA256 over
/// `marketing-unsubscribe:{userId}`, base64url without padding.
pub fn unsubscribe_token(secret: &str, user_id: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac accepts any key");
    mac.update(format!("marketing-unsubscribe:{user_id}").as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// The unsubscribe link for a person (U1), with the parameters
/// form-encoded as a URL search string builds them.
pub fn unsubscribe_url(origin: &str, secret: &str, user_id: &str) -> String {
    let token = unsubscribe_token(secret, user_id);
    format!(
        "{}{UNSUBSCRIBE_PATH}?user={}&token={}",
        origin.trim_end_matches('/'),
        form_encode(user_id),
        form_encode(&token)
    )
}

/// `application/x-www-form-urlencoded` encoding (URLSearchParams):
/// alphanumerics and `* - . _` stay, space becomes `+`, the
/// rest percent-encodes per UTF-8 byte.
fn form_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Whether a presented token is this person's (U1): length
/// first, then a constant-time compare.
pub fn valid_unsubscribe_token(secret: &str, user_id: &str, token: &str) -> bool {
    if user_id.is_empty() || token.is_empty() {
        return false;
    }
    let expected = unsubscribe_token(secret, user_id);
    if expected.len() != token.len() {
        return false;
    }
    let mut differing = 0u8;
    for (a, b) in expected.bytes().zip(token.bytes()) {
        differing |= a ^ b;
    }
    differing == 0
}

/// The confirmation page (U2): one heading, nothing else.
pub fn unsubscribe_page(message: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"/><title>Unsubscribe</title></head><body style=\"font-family:Arial, Helvetica, sans-serif;max-width:520px;margin:40px auto;padding:0 20px\"><h1 style=\"font-size:20px\">{message}</h1></body></html>"
    )
}

#[derive(Debug, Default, Deserialize)]
pub struct UnsubscribeQuery {
    pub user: Option<String>,
    pub token: Option<String>,
}

/// The route state: the pool for the opt-out stamp and the
/// signing secret.
#[derive(Clone)]
pub struct ProductMailState {
    pub pool: PgPool,
    pub secret: String,
}

fn verified(state: &ProductMailState, query: &UnsubscribeQuery) -> Option<String> {
    let user = query.user.as_deref().unwrap_or("");
    let token = query.token.as_deref().unwrap_or("");
    if valid_unsubscribe_token(&state.secret, user, token) {
        Some(user.to_string())
    } else {
        None
    }
}

async fn get_unsubscribe(
    State(state): State<Arc<ProductMailState>>,
    Query(query): Query<UnsubscribeQuery>,
) -> Response {
    match verified(&state, &query) {
        Some(_) => (
            StatusCode::OK,
            axum::response::Html(unsubscribe_page("You're unsubscribed.")),
        )
            .into_response(),
        None => (
            StatusCode::BAD_REQUEST,
            axum::response::Html(unsubscribe_page("This link is not valid.")),
        )
            .into_response(),
    }
}

async fn post_unsubscribe(
    State(state): State<Arc<ProductMailState>>,
    Query(query): Query<UnsubscribeQuery>,
) -> Response {
    match verified(&state, &query) {
        Some(user) => {
            // The stamp is idempotent, and confirming for an
            // account that no longer exists still answers 200.
            if let Err(error) = rakazo_db::product_emails::opt_out(&state.pool, &user).await {
                tracing::error!(error = %error, "marketing opt-out stamp failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::response::Html(unsubscribe_page("This link is not valid.")),
                )
                    .into_response();
            }
            (
                StatusCode::OK,
                axum::response::Html(unsubscribe_page("You're unsubscribed.")),
            )
                .into_response()
        }
        None => (
            StatusCode::BAD_REQUEST,
            axum::response::Html(unsubscribe_page("This link is not valid.")),
        )
            .into_response(),
    }
}

/// The unsubscribe routes (mounted outside the session guard;
/// the guard exemption says why).
pub fn routes(state: ProductMailState) -> Router {
    Router::new()
        .route(
            UNSUBSCRIBE_PATH,
            get(get_unsubscribe).post(post_unsubscribe),
        )
        .with_state(Arc::new(state))
}

/// The unsubscribe routes as the app mounts them: only with a
/// database pool and a signing secret; empty otherwise.
pub fn routes_from(pool: Option<PgPool>, secret: Option<String>) -> Router {
    match (pool, secret) {
        (Some(pool), Some(secret)) => routes(ProductMailState { pool, secret }),
        _ => Router::new(),
    }
}

/// The auth origin (`BETTER_AUTH_URL`, TS `env.authUrl`).
pub fn origin_from_env() -> String {
    std::env::var("BETTER_AUTH_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:3100".to_string())
}

/// The welcome mailer (W1-W3): candidate, claim, build, queue.
pub struct WelcomeMail {
    pool: PgPool,
    queue: AuthMailQueue,
    copy: Arc<EmailCopy>,
    origin: String,
    secret: String,
    provider_configured: bool,
}

impl WelcomeMail {
    pub fn new(
        pool: PgPool,
        queue: AuthMailQueue,
        origin: String,
        secret: String,
        provider_configured: bool,
    ) -> Self {
        Self {
            pool,
            queue,
            copy: deployment_copy(),
            origin,
            secret,
            provider_configured,
        }
    }

    /// The process welcome mailer from the environment (the
    /// queue the router build scoped).
    pub fn from_env(pool: PgPool, secret: String) -> Self {
        Self::new(
            pool,
            AuthMailQueue::current(),
            origin_from_env(),
            secret,
            Self::provider_configured(),
        )
    }

    /// Whether a dev mailer would take this mail (W1): a
    /// configured provider or the local emulator is the mail.
    pub fn provider_configured() -> bool {
        let configured = rakazo_adapters::configured_email_provider(
            &rakazo_adapters::EmailProviderConfig::from_process_env(),
        )
        .map(|provider| provider.is_some())
        .unwrap_or(false);
        configured
            || rakazo_adapters::email_emulator_from_env(|key| std::env::var(key).ok())
                .map(|emulator| emulator.is_some())
                .unwrap_or(false)
    }

    /// Send at most one welcome mail to a just-created account
    /// (W1-W3). `accept_language` is the sign-in request's
    /// header when the caller has it (the session-store hook
    /// has none; the saved language still applies).
    pub async fn sent_for(&self, user_id: &str, accept_language: Option<&str>) {
        let run = async {
            if !self.provider_configured || !self.copy.available(EmailCopyId::Welcome) {
                return Ok(());
            }
            let Some(user) = rakazo_db::product_emails::welcome_candidate(&self.pool, user_id)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(());
            };
            if !rakazo_db::product_emails::claim_welcome(&self.pool, user_id)
                .await
                .map_err(|e| e.to_string())?
            {
                return Ok(());
            }
            let locale = email_locale(user.locale.as_deref(), accept_language);
            let message = welcome_template(
                &self.copy,
                &user.name,
                &user.email,
                &unsubscribe_url(&self.origin, &self.secret, user_id),
                &locale,
            )?;
            self.queue.submit_product(message);
            Ok::<(), String>(())
        };
        if let Err(error) = run.await {
            tracing::error!(error = %error, "welcome email delivery failed");
        }
    }
}

static WELCOME_MAIL: OnceLock<Arc<WelcomeMail>> = OnceLock::new();

/// Install the process welcome mailer (once).
pub fn install(mail: WelcomeMail) {
    let _ = WELCOME_MAIL.set(Arc::new(mail));
}

/// The installed welcome mailer, if the server wired one.
pub fn welcome_mail() -> Option<Arc<WelcomeMail>> {
    WELCOME_MAIL.get().cloned()
}

/// Called after each new session commits (W1): sends at most
/// one welcome mail. Nothing when no mailer is wired (memory
/// mode, tests without a pool).
pub async fn welcome_after_session(user_id: &str) {
    if let Some(mail) = welcome_mail() {
        mail.sent_for(user_id, None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_the_signed_shape() {
        // Plan test 1 reference value, computed independently.
        assert_eq!(
            unsubscribe_token("test-secret", "user-123"),
            "9fnBSeH22lwu2Q0Tmsa631HkCeANdKuchs2AfoDGnlQ"
        );
        assert!(valid_unsubscribe_token(
            "test-secret",
            "user-123",
            "9fnBSeH22lwu2Q0Tmsa631HkCeANdKuchs2AfoDGnlQ"
        ));
        assert!(!valid_unsubscribe_token(
            "test-secret",
            "user-124",
            "9fnBSeH22lwu2Q0Tmsa631HkCeANdKuchs2AfoDGnlQ"
        ));
        assert!(!valid_unsubscribe_token("test-secret", "user-123", "short"));
        assert!(!valid_unsubscribe_token(
            "test-secret",
            "",
            "9fnBSeH22lwu2Q0Tmsa631HkCeANdKuchs2AfoDGnlQ"
        ));
        assert_eq!(
            unsubscribe_url("https://ex.com/", "s3cr3t", "u1"),
            "https://ex.com/api/v1/email/unsubscribe?user=u1&token=gh02tfTxWqgdl4LDj9KnLPyV7SJ2rBtR_HtaxNwAIkU"
        );
        assert_eq!(form_encode("a b/c"), "a+b%2Fc");
    }
}
