//! Auth route and mailbox quotas. PostgreSQL shares the same counters across API instances.

use std::{
    collections::{HashMap, hash_map},
    env::{self, VarError},
    io,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex},
    time::Instant,
};

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::{
    auth_routes::{AuthError, AuthState, AuthStore},
    client_ip::ClientIp,
};

#[path = "auth_rate_limit_browser.rs"]
mod browser;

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
const MAX_MEMORY_CLIENT_KEYS: usize = 65_536;
const MAX_MEMORY_ADDRESS_KEYS: usize = 65_536;
const MEMORY_SWEEP_MS: i64 = 30 * MS_PER_SECOND;
const IPV6_CLIENT_PREFIX: u32 = 64;
const EMAIL_KEY_BYTES: usize = 32;

const MAIL_LIMIT: Rule = Rule {
    window_ms: SIGN_IN_WINDOW_MS,
    max: 5,
};
const PASSWORD_SCOPE: &str = "password";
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
const REGISTER_LIMIT: Rule = Rule {
    window_ms: 15 * 60 * MS_PER_SECOND,
    max: 15,
};

#[derive(Clone, Copy)]
pub(super) struct Rule {
    window_ms: i64,
    max: i32,
}

pub(super) fn route_rule<'a>(method: &Method, path: &'a str) -> Option<(&'a str, Rule)> {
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
        "/sign-in/email" | "/sign-up/email" | "/request-password-reset" | "/reset-password"
        | "/email-otp/send-verification-otp" | "/sign-in/email-otp"
        | "/confirm-identity" | "/passkey/verify-authentication"
        | "/passkey/verify-registration" | "/mobile-passkey/exchange"
        | "/delete-user" => CREDENTIAL_LIMIT,
        "/sign-in/passkey" => return Some(("/passkey/verify-authentication", CREDENTIAL_LIMIT)),
        "/request-identity-code" | "/request-account-deletion" => IDENTITY_CODE_LIMIT,
        "/passkey/generate-authenticate-options" | "/mobile-passkey/start" => CHALLENGE_LIMIT,
        "/oauth2/register" => REGISTER_LIMIT,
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
                let mut response = rate_limited_error().into_response();
                response.headers_mut().insert(header::RETRY_AFTER, seconds.clone());
                response.headers_mut().insert(X_RETRY_AFTER, seconds);
                response
            }
            Self::Unavailable => AuthError::unavailable().into_response(),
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

impl AuthRouteError {
    pub(crate) fn into_auth_error(self) -> AuthError {
        match self {
            Self::Auth(error) => error,
            Self::Limit(LimitError::Unavailable) => AuthError::unavailable(),
            Self::Limit(LimitError::RetryAfter(_)) => rate_limited_error(),
        }
    }
}

fn rate_limited_error() -> AuthError {
    AuthError::new("TOO_MANY_REQUESTS", "Too many requests. Please try again later.", 429)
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

#[derive(Clone, Default)]
pub(crate) struct AuthRateLimits(Option<Arc<Limits>>);

struct Limits {
    backend: Backend,
    email_key: hmac::Key,
    browser: browser::BrowserKey,
    clock: Clock,
}

enum Backend {
    Memory {
        clients: Mutex<Memory>,
        addresses: Mutex<Memory>,
    },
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
    limits: Arc<Limits>,
    reservation: Option<Reservation>,
}

struct Reservation {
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
        Self::new_configured(
            enabled,
            pool,
            store.secret().as_deref(),
            !crate::auth_routes::secure_cookie_suffix(store).is_empty(),
        )
    }

    #[cfg(test)]
    pub(crate) fn new(
        enabled: bool,
        pool: Option<PgPool>,
        secret: Option<&str>,
    ) -> io::Result<Self> {
        Self::new_configured(enabled, pool, secret, false)
    }

    fn new_configured(
        enabled: bool,
        pool: Option<PgPool>,
        secret: Option<&str>,
        secure_cookie: bool,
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
            None => Backend::Memory {
                clients: Mutex::new(Memory::new(MAX_MEMORY_CLIENT_KEYS)),
                addresses: Mutex::new(Memory::new(MAX_MEMORY_ADDRESS_KEYS)),
            },
        };
        Ok(Self(Some(Arc::new(Limits {
            backend,
            email_key: hmac::Key::new(hmac::HMAC_SHA256, secret),
            browser: browser::BrowserKey::new(secret, secure_cookie)?,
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
            return limits.check(&key, rule, true).await;
        }
        Ok(())
    }

    pub(crate) async fn check_mail(
        &self,
        kind: MailKind,
        email: &str,
        headers: &HeaderMap,
    ) -> Result<(), LimitError> {
        if let Some(limits) = &self.0 {
            let key = limits.browser_counter_key(kind.scope(), email, headers);
            return limits.check(&key, MAIL_LIMIT, false).await;
        }
        Ok(())
    }

    pub(crate) async fn reserve_password(
        &self,
        email: &str,
        headers: &HeaderMap,
    ) -> Result<Option<PasswordAttempt>, LimitError> {
        let Some(limits) = &self.0 else {
            return Ok(None);
        };
        let key = limits.browser_counter_key(PASSWORD_SCOPE, email, headers);
        let limits = limits.clone();
        let attempt = match &limits.backend {
            Backend::Memory { addresses, .. } => {
                let generation = addresses
                    .lock()
                    .map_err(|_| LimitError::Unavailable)?
                    .reserve_password(&key, limits.clock.memory_ms(), random_id)?;
                PasswordAttempt::new(limits, key, generation)
            }
            Backend::Postgres(_) => {
                // A committed reservation must have an owner even if the caller stops waiting.
                wait_for_counter(tokio::spawn(async move {
                    let Backend::Postgres(store) = &limits.backend else { unreachable!() };
                    let generation = store.reserve_password(&key, limits.clock.database_override()).await?;
                    Ok(PasswordAttempt::new(limits, key, generation))
                })).await?
            }
        };
        Ok(Some(attempt))
    }

    pub(crate) async fn finish_password(
        &self,
        attempt: Option<PasswordAttempt>,
        outcome: PasswordOutcome,
    ) -> Result<(), LimitError> {
        if let Some(mut attempt) = attempt {
            let reservation = attempt.reservation.take().expect("a live password reservation");
            match &attempt.limits.backend {
                Backend::Memory { addresses, .. } => addresses
                    .lock()
                    .map_err(|_| LimitError::Unavailable)?
                    .finish_password(reservation, outcome),
                Backend::Postgres(_) => {
                    wait_for_counter(attempt.settle_in_postgres(reservation, outcome)).await?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn clear_memory_password(&self, email: &str) -> Result<(), LimitError> {
        if let Some(limits) = &self.0
            && let Backend::Memory { addresses, .. } = &limits.backend
        {
            addresses.lock().map_err(|_| LimitError::Unavailable)?
                .entries.remove(&limits.anonymous_password_key(email));
        }
        Ok(())
    }

    pub(crate) async fn clear_postgres_password(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        email: &str,
    ) -> Result<(), LimitError> {
        if let Some(limits) = &self.0
            && matches!(limits.backend, Backend::Postgres(_))
        {
            pg::clear_password(tx, &limits.anonymous_password_key(email)).await?;
        }
        Ok(())
    }

    pub(crate) fn forget_password_refusal(&self, email: &str) {
        if let Some(limits) = &self.0
            && let Backend::Postgres(store) = &limits.backend
        {
            store.forget_refusal(&limits.anonymous_password_key(email));
        }
    }
}

impl PasswordAttempt {
    fn new(limits: Arc<Limits>, key: String, generation: String) -> Self {
        Self { limits, reservation: Some(Reservation { key, generation }) }
    }

    fn settle_in_postgres(
        &self,
        reservation: Reservation,
        outcome: PasswordOutcome,
    ) -> tokio::task::JoinHandle<Result<(), LimitError>> {
        let limits = self.limits.clone();
        tokio::spawn(async move {
            let Backend::Postgres(store) = &limits.backend else { unreachable!() };
            store.finish_password(reservation, outcome).await
        })
    }
}

impl Drop for PasswordAttempt {
    fn drop(&mut self) {
        let Some(reservation) = self.reservation.take() else { return };
        // A dropped request receives no password verdict. Return its pending slot.
        match &self.limits.backend {
            Backend::Memory { addresses, .. } => match addresses.lock() {
                Ok(mut memory) => memory.finish_password(reservation, PasswordOutcome::Unchecked),
                Err(_) => tracing::warn!("could not release a password reservation"),
            },
            Backend::Postgres(_) => {
                if tokio::runtime::Handle::try_current().is_ok() {
                    self.settle_in_postgres(reservation, PasswordOutcome::Unchecked);
                } else {
                    tracing::warn!("could not release a password reservation during shutdown");
                }
            }
        }
    }
}

async fn wait_for_counter<T>(
    task: tokio::task::JoinHandle<Result<T, LimitError>>,
) -> Result<T, LimitError> {
    task.await.map_err(|_| {
        tracing::warn!("authentication rate limit task failed");
        LimitError::Unavailable
    })?
}

impl Limits {
    fn address_digest(&self, scope: &str, email: &str) -> String {
        let mut mac = hmac::Context::with_key(&self.email_key);
        mac.update(KEY_NAMESPACE.as_bytes());
        mac.update(scope.as_bytes());
        mac.update(b"\0");
        mac.update(email.as_bytes());
        URL_SAFE_NO_PAD.encode(mac.sign().as_ref())
    }

    fn email_key(&self, scope: &str, email: &str) -> String {
        format!("{KEY_NAMESPACE}email:{scope}:{}", self.address_digest(scope, email))
    }

    fn anonymous_password_key(&self, email: &str) -> String {
        self.email_key(PASSWORD_SCOPE, &email.trim().to_lowercase())
    }

    fn browser_counter_key(&self, scope: &str, email: &str, headers: &HeaderMap) -> String {
        let mut key = self.email_key(scope, email);
        let digest = self.address_digest(browser::ADDRESS_SCOPE, email);
        if let Some(slot) = self.browser.slot(headers, &digest, crate::auth_routes::now_unix()) {
            key.push(':');
            key.push_str(&slot.to_string());
        }
        key
    }

    async fn check(&self, key: &str, rule: Rule, client: bool) -> Result<(), LimitError> {
        match &self.backend {
            Backend::Memory { clients, addresses } => {
                let memory = if client { clients } else { addresses };
                memory.lock().map_err(|_| LimitError::Unavailable)?
                    .check(key, rule, self.clock.memory_ms())
            }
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
        || last_ms.saturating_sub(now) > rule.window_ms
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

    fn entry(
        &mut self,
        key: &str,
        rule: Rule,
        now: i64,
        generate: impl FnOnce() -> Result<String, LimitError>,
    ) -> Result<&mut Entry, LimitError> {
        if now >= self.sweep_at || self.sweep_at.saturating_sub(now) > MEMORY_SWEEP_MS {
            self.entries.retain(|_, row| !expired(row.last_ms, row.rule, now));
            self.sweep_at = now.saturating_add(MEMORY_SWEEP_MS);
        }
        if self.entries.len() >= self.capacity && !self.entries.contains_key(key) {
            // Active counters retain their quota until expiry even at capacity.
            return Err(LimitError::Unavailable);
        }
        let entry = match self.entries.entry(key.to_owned()) {
            hash_map::Entry::Occupied(row) if !expired(row.get().last_ms, rule, now) => {
                return Ok(row.into_mut());
            }
            entry => entry,
        };
        Ok(entry.insert_entry(Entry {
            last_ms: now,
            rule,
            count: 0,
            pending: 0,
            generation: generate()?,
        }).into_mut())
    }

    fn check(&mut self, key: &str, rule: Rule, now: i64) -> Result<(), LimitError> {
        let row = self.entry(key, rule, now, || Ok(String::new()))?;
        if row.count >= rule.max {
            return Err(retry(row.last_ms, rule, now));
        }
        row.count += 1;
        row.last_ms = row.last_ms.max(now);
        Ok(())
    }

    fn reserve_password(
        &mut self,
        key: &str,
        now: i64,
        generate: impl FnOnce() -> Result<String, LimitError>,
    ) -> Result<String, LimitError> {
        let row = self.entry(key, PASSWORD_LIMIT, now, generate)?;
        if row.count + row.pending >= PASSWORD_LIMIT.max {
            return Err(retry(row.last_ms, PASSWORD_LIMIT, now));
        }
        row.pending += 1;
        row.last_ms = row.last_ms.max(now);
        Ok(row.generation.clone())
    }

    fn finish_password(&mut self, attempt: Reservation, outcome: PasswordOutcome) {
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
