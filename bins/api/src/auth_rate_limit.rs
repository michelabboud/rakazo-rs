//! Auth route and mailbox quotas. PostgreSQL shares the same counters across API instances.

use std::{
    collections::HashMap,
    env::{self, VarError},
    io,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex},
    time::Instant,
};

use axum::{
    extract::{Request, State},
    http::{HeaderValue, Method, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::{
    app::set_database_retry_after,
    auth_guard::AuthGuardError,
    auth_routes::{AuthError, AuthState, AuthStore},
    client_ip::ClientIp,
};

#[path = "auth_rate_limit_pg.rs"]
mod pg;

const KEY_NAMESPACE: &str = "rakazo-rust-auth:v1:";
const KEY_NAMESPACE_END: &str = "rakazo-rust-auth:v2:";
const SWITCH: &str = "AUTH_RATE_LIMIT_ENABLED";
const X_RETRY_AFTER: &str = "x-retry-after";
const MS_PER_SECOND: i64 = 1000;
const SIGN_IN_WINDOW_MS: i64 = 15 * 60 * MS_PER_SECOND;
const IDENTITY_CODE_WINDOW_MS: i64 = 10 * 60 * MS_PER_SECOND;
const CHALLENGE_WINDOW_MS: i64 = 60 * MS_PER_SECOND;
const MAX_MEMORY_KEYS: usize = 65_536;
const MEMORY_SWEEP_MS: i64 = 30 * MS_PER_SECOND;
const IPV6_CLIENT_PREFIX: u32 = 64;
const EMAIL_KEY_BYTES: usize = 32;

const MAIL_LIMIT: Rule = Rule {
    window_ms: SIGN_IN_WINDOW_MS,
    max: 5,
};
const PASSWORD_LIMIT: Rule = Rule {
    window_ms: SIGN_IN_WINDOW_MS,
    max: 20,
};
const CREDENTIAL_LIMIT: Rule = Rule {
    window_ms: SIGN_IN_WINDOW_MS,
    max: 10,
};
const IDENTITY_CODE_LIMIT: Rule = Rule {
    window_ms: IDENTITY_CODE_WINDOW_MS,
    max: 3,
};
const CHALLENGE_LIMIT: Rule = Rule {
    window_ms: CHALLENGE_WINDOW_MS,
    max: 30,
};

#[derive(Clone, Copy)]
struct Rule {
    window_ms: i64,
    max: i32,
}

fn route_rule<'a>(method: &Method, path: &'a str) -> Option<(&'a str, Rule)> {
    let path = path.strip_prefix("/api/auth").unwrap_or(path);
    if path == "/passkey/generate-authenticate-options"
        && matches!(*method, Method::GET | Method::HEAD)
    {
        return Some((path, CHALLENGE_LIMIT));
    }
    if *method != Method::POST {
        return None;
    }
    let rule = match path {
        "/sign-in/email" | "/sign-up/email" | "/request-password-reset"
        | "/email-otp/send-verification-otp" | "/sign-in/email-otp"
        | "/confirm-identity" | "/passkey/verify-authentication"
        | "/passkey/verify-registration" | "/mobile-passkey/exchange" => CREDENTIAL_LIMIT,
        "/sign-in/passkey" => return Some(("/passkey/verify-authentication", CREDENTIAL_LIMIT)),
        "/request-identity-code" => IDENTITY_CODE_LIMIT,
        "/passkey/generate-authenticate-options" | "/mobile-passkey/start" => CHALLENGE_LIMIT,
        _ => return None,
    };
    Some((path, rule))
}

pub(crate) async fn check_auth_request_limit(
    State(state): State<AuthState>,
    request: Request,
    next: Next,
) -> Result<Response, AuthRouteError> {
    if let Some((route, rule)) = route_rule(request.method(), request.uri().path()) {
        state.check_request_origin(request.headers())?;
        let address = request.extensions().get::<ClientIp>().and_then(|ip| ip.0);
        state.limits.check_client(route, rule, address).await?;
    }
    Ok(next.run(request).await)
}

fn parse_enabled(value: Result<String, VarError>) -> io::Result<bool> {
    let value = match value {
        Ok(value) => value,
        Err(VarError::NotPresent) => return Ok(true),
        Err(VarError::NotUnicode(_)) => {
            return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "AUTH_RATE_LIMIT_ENABLED must be UTF-8",
        ));
        }
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "AUTH_RATE_LIMIT_ENABLED must be true or false",
        )),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum MailKind {
    SignInCode,
    PasswordReset,
    Verification,
    IdentityCode,
}

impl MailKind {
    fn scope(self) -> &'static str {
        match self {
            Self::SignInCode => "sign-in-code",
            Self::PasswordReset => "password-reset",
            Self::Verification => "verification",
            Self::IdentityCode => "identity-code",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LimitError {
    RetryAfter(i64),
    Unavailable,
}

impl IntoResponse for LimitError {
    fn into_response(self) -> Response {
        match self {
            Self::RetryAfter(ms) => {
                let seconds = (ms.max(1) - 1) / MS_PER_SECOND + 1;
                let seconds =
                    HeaderValue::try_from(seconds.to_string()).expect("decimal header value");
                let mut response = AuthError::new(
                    "TOO_MANY_REQUESTS",
                    "Too many requests. Please try again later.",
                    429,
                )
                .into_response();
                response.headers_mut().insert(header::RETRY_AFTER, seconds.clone());
                response.headers_mut().insert(X_RETRY_AFTER, seconds);
                response
            }
            Self::Unavailable => {
                let error = AuthGuardError::StorageUnavailable;
                let mut response =
                    AuthError::new(error.code(), error.message(), error.status().as_u16())
                        .into_response();
                set_database_retry_after(response.headers_mut());
                response
            }
        }
    }
}

pub(crate) enum AuthRouteError {
    Auth(AuthError),
    Limit(LimitError),
}

impl From<AuthError> for AuthRouteError {
    fn from(error: AuthError) -> Self {
        Self::Auth(error)
    }
}

impl From<LimitError> for AuthRouteError {
    fn from(error: LimitError) -> Self {
        Self::Limit(error)
    }
}

impl IntoResponse for AuthRouteError {
    fn into_response(self) -> Response {
        match self {
            Self::Auth(error) => error.into_response(),
            Self::Limit(error) => error.into_response(),
        }
    }
}

impl From<sqlx::Error> for LimitError {
    fn from(_: sqlx::Error) -> Self {
        tracing::warn!("authentication rate limit store unavailable");
        Self::Unavailable
    }
}

#[derive(Clone)]
pub(crate) struct AuthRateLimits(Option<Arc<Limits>>);

struct Limits {
    backend: Backend,
    email_key: hmac::Key,
    clock: Clock,
}

enum Backend {
    Memory(Mutex<Memory>),
    Postgres(pg::PgLimits),
}

enum Clock {
    Live(Instant),
    #[cfg(test)]
    Injected(Arc<std::sync::atomic::AtomicI64>),
}

impl Clock {
    fn memory_ms(&self) -> i64 {
        match self {
            Self::Live(start) => i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX),
            #[cfg(test)]
            Self::Injected(now) => now.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    fn database_override(&self) -> Option<i64> {
        match self {
            Self::Live(_) => None,
            #[cfg(test)]
            Self::Injected(_) => Some(self.memory_ms()),
        }
    }
}

pub(crate) struct PasswordAttempt {
    key: String,
    generation: String,
}

#[derive(Clone, Copy)]
pub(crate) enum PasswordOutcome {
    Failure,
    Verified,
    Unchecked,
}

impl AuthRateLimits {
    pub(crate) fn from_process(store: &AuthStore) -> io::Result<Self> {
        let enabled = parse_enabled(env::var(SWITCH))?;
        let pool = store.pg_backend().map(|pg| pg.pool().clone());
        Self::new(enabled, pool, store.secret().as_deref())
    }

    pub(crate) fn new(
        enabled: bool,
        pool: Option<PgPool>,
        secret: Option<&str>,
    ) -> io::Result<Self> {
        if !enabled {
            return Ok(Self(None));
        }
        let ephemeral;
        let secret = match secret.filter(|value| !value.trim().is_empty()) {
            Some(secret) => secret.as_bytes(),
            None if pool.is_some() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "BETTER_AUTH_SECRET is required for shared authentication rate limits",
                ));
            }
            None => {
                let mut bytes = [0; EMAIL_KEY_BYTES];
                getrandom::fill(&mut bytes).map_err(|_| {
                    io::Error::other("could not initialize authentication rate limit key")
                })?;
                ephemeral = bytes;
                &ephemeral
            }
        };
        let backend = match pool {
            Some(pool) => Backend::Postgres(pg::PgLimits::new(pool)),
            None => Backend::Memory(Mutex::new(Memory::new(MAX_MEMORY_KEYS))),
        };
        Ok(Self(Some(Arc::new(Limits {
            backend,
            email_key: hmac::Key::new(hmac::HMAC_SHA256, secret),
            clock: Clock::Live(Instant::now()),
        }))))
    }

    async fn check_client(
        &self,
        route: &str,
        rule: Rule,
        address: Option<IpAddr>,
    ) -> Result<(), LimitError> {
        if let Some(limits) = &self.0 {
            let identity = match address {
                Some(IpAddr::V6(ip)) => {
                    let network =
                        u128::from(ip) & (u128::MAX << (Ipv6Addr::BITS - IPV6_CLIENT_PREFIX));
                    Ipv6Addr::from(network).to_string()
                }
                Some(ip) => ip.to_string(),
                None => String::new(),
            };
            let digest = Sha256::digest(identity);
            let key = format!("{KEY_NAMESPACE}client:{route}:{}", URL_SAFE_NO_PAD.encode(digest));
            return limits.check(&key, rule).await;
        }
        Ok(())
    }

    pub(crate) async fn check_mail(&self, kind: MailKind, email: &str) -> Result<(), LimitError> {
        if let Some(limits) = &self.0 {
            // Five sign-in codes with three attempts each allow at most 15 guesses per issuance window.
            return limits
                .check(&limits.email_key(kind.scope(), email), MAIL_LIMIT)
                .await;
        }
        Ok(())
    }

    pub(crate) async fn reserve_password(
        &self,
        email: &str,
    ) -> Result<Option<PasswordAttempt>, LimitError> {
        let Some(limits) = &self.0 else {
            return Ok(None);
        };
        let key = limits.email_key("password", email);
        let generation = match &limits.backend {
            Backend::Memory(memory) => memory
                .lock()
                .map_err(|_| LimitError::Unavailable)?
                .reserve_password(&key, limits.clock.memory_ms())?,
            Backend::Postgres(store) => {
                store.reserve_password(&key, limits.clock.database_override()).await?
            }
        };
        Ok(Some(PasswordAttempt { key, generation }))
    }

    pub(crate) async fn finish_password(
        &self,
        attempt: Option<PasswordAttempt>,
        outcome: PasswordOutcome,
    ) -> Result<(), LimitError> {
        if let (Some(limits), Some(attempt)) = (&self.0, attempt) {
            match &limits.backend {
                Backend::Memory(memory) => memory
                    .lock()
                    .map_err(|_| LimitError::Unavailable)?
                    .finish_password(attempt, outcome),
                Backend::Postgres(store) => store.finish_password(attempt, outcome).await?,
            }
        }
        Ok(())
    }
}

impl Limits {
    fn email_key(&self, scope: &str, email: &str) -> String {
        let mut mac = hmac::Context::with_key(&self.email_key);
        mac.update(KEY_NAMESPACE.as_bytes());
        mac.update(scope.as_bytes());
        mac.update(b"\0");
        mac.update(email.as_bytes());
        format!(
            "{KEY_NAMESPACE}email:{scope}:{}",
            URL_SAFE_NO_PAD.encode(mac.sign().as_ref()),
        )
    }

    async fn check(&self, key: &str, rule: Rule) -> Result<(), LimitError> {
        match &self.backend {
            Backend::Memory(memory) => memory
                .lock()
                .map_err(|_| LimitError::Unavailable)?
                .check(key, rule, self.clock.memory_ms()),
            Backend::Postgres(store) => {
                store.check(key, rule, self.clock.database_override()).await
            }
        }
    }
}

fn random_id() -> Result<String, LimitError> {
    rakazo_auth::generate_session_token().map_err(|_| {
        tracing::error!("could not allocate authentication rate limit identifier");
        LimitError::Unavailable
    })
}

fn expired(last_ms: i64, rule: Rule, now: i64) -> bool {
    now.saturating_sub(last_ms) >= rule.window_ms
}

fn retry(last_ms: i64, rule: Rule, now: i64) -> LimitError {
    LimitError::RetryAfter(last_ms.saturating_add(rule.window_ms).saturating_sub(now))
}

struct Entry {
    last_ms: i64,
    rule: Rule,
    count: i32,
    pending: i32,
    generation: String,
}

struct Memory {
    entries: HashMap<String, Entry>,
    capacity: usize,
    sweep_at: i64,
}

impl Memory {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            capacity,
            sweep_at: 0,
        }
    }

    fn entry(&mut self, key: &str, rule: Rule, now: i64) -> Result<&mut Entry, LimitError> {
        if now >= self.sweep_at {
            self.entries.retain(|_, row| !expired(row.last_ms, row.rule, now));
            self.sweep_at = now.saturating_add(MEMORY_SWEEP_MS);
        }
        if self.entries.len() >= self.capacity && !self.entries.contains_key(key) {
            // Active counters retain their quota until expiry even at capacity.
            return Err(LimitError::Unavailable);
        }
        let row = self.entries.entry(key.to_owned()).or_insert_with(|| Entry {
            last_ms: now,
            rule,
            count: 0,
            pending: 0,
            generation: String::new(),
        });
        if expired(row.last_ms, rule, now) {
            row.count = 0;
            row.pending = 0;
            row.generation.clear();
        }
        Ok(row)
    }

    fn check(&mut self, key: &str, rule: Rule, now: i64) -> Result<(), LimitError> {
        let row = self.entry(key, rule, now)?;
        if row.count >= rule.max {
            return Err(retry(row.last_ms, rule, now));
        }
        row.count += 1;
        row.last_ms = row.last_ms.max(now);
        Ok(())
    }

    fn reserve_password(&mut self, key: &str, now: i64) -> Result<String, LimitError> {
        let row = self.entry(key, PASSWORD_LIMIT, now)?;
        if row.count + row.pending >= PASSWORD_LIMIT.max {
            return Err(retry(row.last_ms, PASSWORD_LIMIT, now));
        }
        if row.generation.is_empty() {
            row.generation = random_id()?;
        }
        row.pending += 1;
        row.last_ms = row.last_ms.max(now);
        Ok(row.generation.clone())
    }

    fn finish_password(&mut self, attempt: PasswordAttempt, outcome: PasswordOutcome) {
        let Some(row) = self.entries.get_mut(&attempt.key) else {
            return;
        };
        if row.generation != attempt.generation {
            return;
        }
        row.pending -= 1;
        match outcome {
            PasswordOutcome::Failure => row.count += 1,
            PasswordOutcome::Verified => row.count = 0,
            PasswordOutcome::Unchecked => {}
        }
        if row.pending == 0 && row.count == 0 {
            self.entries.remove(&attempt.key);
        }
    }
}

#[cfg(test)]
#[path = "auth_rate_limit_tests.rs"]
mod tests;
