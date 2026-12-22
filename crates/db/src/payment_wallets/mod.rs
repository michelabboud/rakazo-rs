//! The stored payment wallet (BIL-16): one row per
//! person holding either a pending sign-in's sealed
//! state or the sealed credential, advanced by the
//! provider contract in `rakazo-core`. TS roots:
//! `packages/adapters/src/payments/
//! payment-wallets.ts` (service) and the route's
//! security event in `apps/api`. Sealed values use
//! the TypeScript record id (`payment-wallet:<user>`)
//! so both programs open the same rows.

pub mod refresh;
pub mod rows;
pub mod service;

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use sqlx::PgPool;

use rakazo_contracts::billing::PaymentWalletStatus;
use rakazo_contracts::ids::IsoDate;
use rakazo_core::payment_wallet::{WalletError, WalletProvider};

use crate::secrets::{Cleanup, CleanupKind, PutOptions, SecretError, SecretStore};

/// Refresh a little before the provider asks, to
/// cover clock skew and request time.
pub const REFRESH_SKEW_MS: i64 = 60_000;
/// Poll interval when a stored sign-in carries none.
pub const DEFAULT_POLL_INTERVAL_MS: i64 = 5_000;
/// Bound on one provider call outside refresh.
pub const PROVIDER_TIMEOUT_MS: u64 = 30_000;
/// A sign-in check holds its claim past the provider
/// timeout, so checks never overlap.
pub const POLL_CLAIM_MS: i64 = 35_000;
/// Each `slow_down` adds five seconds (RFC 8628).
pub const SLOW_DOWN_STEP_MS: i64 = 5_000;
/// Bound on the provider refresh call made while
/// holding the wallet lock.
pub const REFRESH_REQUEST_TIMEOUT_MS: u64 = 15_000;
/// How long a refresh may wait for the wallet lock.
pub const REFRESH_LOCK_WAIT_MS: u64 = 10_000;

/// The secret-store record id for a person's wallet
/// material, as TypeScript spells it.
pub fn payment_wallet_record_id(user_id: &str) -> String {
    format!("payment-wallet:{user_id}")
}

/// Who acts on a wallet: the person, and their
/// current space (the security event's space).
#[derive(Clone, Debug)]
pub struct WalletActor {
    pub user_id: String,
    pub space_id: String,
}

/// Service failures. `SecretUnavailable` is never
/// "unreadable": the row stays (W16).
#[derive(Debug)]
pub enum WalletServiceError {
    Db(sqlx::Error),
    SecretUnavailable,
    NoProvider,
    Rejected(String),
    Disconnected,
    ProviderFailed(&'static str),
}

impl From<crate::error::DbError> for WalletServiceError {
    fn from(error: crate::error::DbError) -> Self {
        match error {
            crate::error::DbError::Sqlx(inner) => WalletServiceError::Db(inner),
            other => WalletServiceError::Db(sqlx::Error::Configuration(
                other.to_string().into(),
            )),
        }
    }
}

impl From<sqlx::Error> for WalletServiceError {
    fn from(error: sqlx::Error) -> Self {
        WalletServiceError::Db(error)
    }
}

impl From<WalletError> for WalletServiceError {
    fn from(error: WalletError) -> Self {
        match error {
            WalletError::Disconnected => WalletServiceError::Disconnected,
            WalletError::Rejected(message) => WalletServiceError::Rejected(message),
            WalletError::Failed(kind) => WalletServiceError::ProviderFailed(kind),
        }
    }
}

impl std::fmt::Display for WalletServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletServiceError::Db(error) => write!(f, "payment wallet database error: {error}"),
            WalletServiceError::SecretUnavailable => {
                f.write_str("payment wallet secret store unavailable")
            }
            WalletServiceError::NoProvider => f.write_str("no payment wallet is configured"),
            WalletServiceError::Rejected(message) => f.write_str(message),
            WalletServiceError::Disconnected => f.write_str(WalletError::DISCONNECTED_TEXT),
            WalletServiceError::ProviderFailed(kind) => {
                write!(f, "payment wallet provider failed: {kind}")
            }
        }
    }
}

impl std::error::Error for WalletServiceError {}

pub type Result<T> = std::result::Result<T, WalletServiceError>;

/// The wallet service over one provider (or none).
pub struct PaymentWalletService {
    pub pool: PgPool,
    pub secrets: Arc<SecretStore>,
    pub provider: Option<Arc<dyn WalletProvider>>,
}

impl PaymentWalletService {
    pub fn new(
        pool: PgPool,
        secrets: Arc<SecretStore>,
        provider: Option<Arc<dyn WalletProvider>>,
    ) -> Self {
        Self {
            pool,
            secrets,
            provider,
        }
    }
}

/// What the secret store holds for a wallet row: a
/// pending sign-in or the credential.
#[derive(Clone, Debug, PartialEq)]
pub enum WalletMaterial {
    State { state: String, interval_ms: i64 },
    Secret { secret: String },
}

/// Seal material for storage; returns the reference
/// to keep on the row.
pub(crate) async fn store_material(
    service: &PaymentWalletService,
    user_id: &str,
    material: &WalletMaterial,
) -> Result<String> {
    let text = match material {
        WalletMaterial::State { state, interval_ms } => {
            serde_json::json!({ "state": state, "intervalMs": interval_ms }).to_string()
        }
        WalletMaterial::Secret { secret } => {
            serde_json::json!({ "secret": secret }).to_string()
        }
    };
    let stored = service
        .secrets
        .put(
            &service.pool,
            &text,
            PutOptions {
                record_id: Some(payment_wallet_record_id(user_id)),
                ephemeral: false,
            },
        )
        .await
        .map_err(|_| WalletServiceError::SecretUnavailable)?;
    Ok(stored.reference)
}

/// Open a row's material. `None` when unreadable; a
/// store outage still errors (W16).
pub(crate) async fn read_material(
    service: &PaymentWalletService,
    user_id: &str,
    ciphertext: &str,
) -> Result<Option<WalletMaterial>> {
    let text = match service
        .secrets
        .load(ciphertext, &payment_wallet_record_id(user_id))
        .await
    {
        Ok(text) => text,
        Err(SecretError::Unavailable) => return Err(WalletServiceError::SecretUnavailable),
        Err(_) => return Ok(None),
    };
    let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
        return Ok(None);
    };
    let Some(record) = value.as_object() else {
        return Ok(None);
    };
    if let Some(secret) = record.get("secret").and_then(Value::as_str) {
        return Ok(Some(WalletMaterial::Secret {
            secret: secret.to_owned(),
        }));
    }
    if let Some(state) = record.get("state").and_then(Value::as_str) {
        let interval_ms = record
            .get("intervalMs")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_POLL_INTERVAL_MS);
        return Ok(Some(WalletMaterial::State {
            state: state.to_owned(),
            interval_ms,
        }));
    }
    Ok(None)
}

pub(crate) fn wallet_cleanup(user_id: &str, reference: &str) -> Cleanup {
    Cleanup {
        kind: CleanupKind::PaymentWallet,
        record_id: payment_wallet_record_id(user_id),
        reference: reference.to_owned(),
    }
}

/// The pair-form advisory lock for one person's
/// wallet changes: `hashtext('payment-wallet')` and
/// `hashtext(userId)`, the keys TypeScript takes.
pub(crate) async fn lock_wallet(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('payment-wallet'), hashtext($1))")
        .bind(user_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Log a provider failure by kind only: provider
/// errors may quote tokens or response bodies.
pub(crate) fn warn_kind(message: &str, error: &WalletError) {
    let kind = match error {
        WalletError::Disconnected => "PaymentWalletDisconnected",
        WalletError::Rejected(_) => "PaymentWalletRequestRejected",
        WalletError::Failed(kind) => kind,
    };
    tracing::warn!("{message}: {kind}");
}

fn iso(at: DateTime<Utc>) -> IsoDate {
    IsoDate::new(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|_| IsoDate::new("1970-01-01T00:00:00.000Z").unwrap())
}

/// The answer for a row as stored (W5).
pub(crate) fn status_of(row: Option<&rows::WalletRow>) -> PaymentWalletStatus {
    let Some(row) = row else {
        return PaymentWalletStatus::Disconnected;
    };
    if row.status == "connected"
        && let Some(connected_at) = row.connected_at
    {
        return PaymentWalletStatus::Connected {
            connected_at: iso(connected_at),
        };
    }
    if row.status == "connecting"
        && let (Some(url), Some(expires_at)) = (&row.verification_url, row.expires_at)
    {
        return PaymentWalletStatus::Connecting {
            verification_url: url.clone(),
            user_code: row.user_code.clone().unwrap_or_default(),
            expires_at: iso(expires_at),
        };
    }
    PaymentWalletStatus::Disconnected
}

/// The W2 address rule: HTTPS, at most 2,048
/// characters after trimming, without a user name or
/// password.
pub fn valid_verification_url(text: &str) -> bool {
    let url = text.trim();
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() || url.len() > 2048 || url.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    !authority.contains('@')
}

/// Run one provider call under the caller's time
/// limit; an elapsed call is a kind-only failure.
pub(crate) async fn with_provider_timeout<T>(
    future: Pin<Box<dyn std::future::Future<Output = std::result::Result<T, WalletError>> + Send + '_>>,
    timeout_ms: u64,
) -> std::result::Result<T, WalletError> {
    match tokio::time::timeout(Duration::from_millis(timeout_ms), future).await {
        Ok(result) => result,
        Err(_) => Err(WalletError::Failed("timeout")),
    }
}

/// Build the `credential.created` event a finished
/// sign-in records (the route's `onConnected` in TS).
pub(crate) fn connected_event_for<'a>(
    actor: &'a WalletActor,
    caller: &'a crate::security_events::Caller,
    metadata: &'a Map<String, Value>,
) -> crate::security_events::SecurityEvent<'a> {
    crate::security_events::SecurityEvent::new("credential.created", caller, metadata)
        .with_user_space(Some(&actor.user_id), Some(&actor.space_id))
}

/// The metadata for [`connected_event_for`].
pub(crate) fn connected_metadata() -> Map<String, Value> {
    let mut metadata = Map::new();
    metadata.insert(
        "procedure".to_owned(),
        Value::String("paymentWallet.status".to_owned()),
    );
    metadata.insert(
        "kind".to_owned(),
        Value::String("payment_wallet".to_owned()),
    );
    metadata
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_url_rule() {
        assert!(valid_verification_url("https://wallet.example/connect/1"));
        assert!(!valid_verification_url("http://wallet.example/connect/1"));
        assert!(!valid_verification_url("https://user@wallet.example/connect/1"));
        assert!(!valid_verification_url("https://user:pass@wallet.example/"));
        assert!(valid_verification_url("  https://wallet.example/a@b  "));
        assert!(!valid_verification_url("https://wallet.example/a b"));
        assert!(!valid_verification_url(&format!("https://{}", "a".repeat(2048))));
    }

    #[test]
    fn record_id_matches_ts() {
        assert_eq!(
            payment_wallet_record_id("user-1"),
            "payment-wallet:user-1"
        );
    }
}
