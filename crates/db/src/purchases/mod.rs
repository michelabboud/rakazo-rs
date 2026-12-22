//! A bot asks to buy something (BIL-17): the request
//! counted against the spending limit, the wallet
//! asked, the row, the poll job and the wake, and the
//! single-use card and token fills held sealed for
//! later runs' redactions. TS roots:
//! `packages/adapters/src/payments/
//! purchase-service.ts` and `purchase-poll.ts`.

pub mod fill;
pub mod paid_request;
pub mod redactions;
pub mod rows;
pub mod service;
pub mod settle;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::payment_wallet::{CardSummary, PurchaseCredentialKind, WalletProvider};

use crate::queue::PgJobQueue;
use crate::secrets::SecretStore;

/// Statuses still waiting on the wallet owner.
pub const PENDING_STATUSES: [&str; 2] = ["pending_approval", "needs_action"];
/// How often a pending purchase is polled.
pub const PURCHASE_POLL_MS: i64 = 5_000;
/// Requests stop being asked after this long.
pub const PURCHASE_POLL_DEADLINE_MS: i64 = 35 * 60_000;
/// Retry delay after a failed poll check.
pub const POLL_RETRY_MS: i64 = 30_000;
/// Bound on asking the wallet to create a purchase.
pub const CREATE_TIMEOUT_MS: u64 = 150_000;
/// Bound on reading a purchase back.
pub const FETCH_TIMEOUT_MS: u64 = 30_000;

/// No wallet is configured (B3).
pub const NOT_CONFIGURED: &str = "No wallet is available.";
/// The wallet is not connected (providerError).
pub const DISCONNECTED_TEXT: &str =
    "The user's wallet is not connected. Ask them to connect it in Settings, then try again.";
/// Not approved yet (F1).
pub const NOT_APPROVED: &str = "The purchase is not approved. Check purchase_status.";

/// Who runs a purchase tool: the chat's space, user
/// and bot, plus the thread.
#[derive(Clone, Debug)]
pub struct PurchaseRun {
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub thread_id: String,
}

/// Service failures. Model-visible refusals are
/// answers ([`PurchaseAnswer::ErrorText`]), not
/// errors; this is only for failures the tool call
/// itself reports.
#[derive(Debug)]
pub enum PurchaseError {
    Db(sqlx::Error),
    SecretUnavailable,
    ProviderFailed(&'static str),
    /// A replayed operation key landed in another
    /// scope (TS throws "Purchase operation scope
    /// changed").
    Internal(String),
}

impl From<sqlx::Error> for PurchaseError {
    fn from(error: sqlx::Error) -> Self {
        PurchaseError::Db(error)
    }
}

impl From<crate::error::DbError> for PurchaseError {
    fn from(error: crate::error::DbError) -> Self {
        match error {
            crate::error::DbError::Sqlx(inner) => PurchaseError::Db(inner),
            other => PurchaseError::Db(sqlx::Error::Configuration(other.to_string().into())),
        }
    }
}

impl std::fmt::Display for PurchaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PurchaseError::Db(error) => write!(f, "purchase database error: {error}"),
            PurchaseError::SecretUnavailable => f.write_str("purchase secret store unavailable"),
            PurchaseError::ProviderFailed(kind) => {
                write!(f, "payment wallet provider failed: {kind}")
            }
            PurchaseError::Internal(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PurchaseError {}

pub type Result<T> = std::result::Result<T, PurchaseError>;

/// A tool answer: the purchase view, or the error
/// text the model reads.
#[derive(Clone, Debug, PartialEq)]
pub enum PurchaseAnswer {
    View(Value),
    ErrorText(String),
}

impl PurchaseAnswer {
    pub fn into_value(self) -> Value {
        match self {
            PurchaseAnswer::View(value) => value,
            PurchaseAnswer::ErrorText(text) => json!({ "error": text }),
        }
    }
}

/// One `purchases` row.
#[derive(Clone, Debug, PartialEq)]
pub struct PurchaseRow {
    pub id: String,
    pub operation_key: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub thread_generation: i32,
    pub provider: String,
    pub remote_id: String,
    pub merchant_name: String,
    pub merchant_url: String,
    pub amount: i64,
    pub currency: String,
    pub status: String,
    pub approval_url: Option<String>,
    pub next_poll_at: Option<DateTime<Utc>>,
    pub woken_status: Option<String>,
    pub credential_type: String,
    pub merchant_account_id: Option<String>,
    pub payment_challenge: Option<String>,
    pub request_ciphertext: Option<String>,
    pub card_ciphertext: Option<String>,
    pub token_ciphertext: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl PurchaseRow {
    pub fn credential_kind(&self) -> PurchaseCredentialKind {
        match self.credential_type.as_str() {
            "pay_token" => PurchaseCredentialKind::PayToken,
            "http_payment" => PurchaseCredentialKind::HttpPayment,
            _ => PurchaseCredentialKind::Card,
        }
    }

    pub fn is_pending(&self) -> bool {
        PENDING_STATUSES.contains(&self.status.as_str())
    }
}

/// The purchase service: pool, secret store, wallet
/// provider, job queue, and the content ring for
/// sealing wake prompts.
pub struct PurchaseService {
    pub pool: PgPool,
    pub secrets: Arc<SecretStore>,
    pub provider: Option<Arc<dyn WalletProvider>>,
    pub queue: Arc<PgJobQueue>,
    pub ring: Option<Arc<ContentKeyRing>>,
}

impl PurchaseService {
    pub fn new(
        pool: PgPool,
        secrets: Arc<SecretStore>,
        provider: Option<Arc<dyn WalletProvider>>,
        queue: Arc<PgJobQueue>,
        ring: Option<Arc<ContentKeyRing>>,
    ) -> Self {
        Self {
            pool,
            secrets,
            provider,
            queue,
            ring,
        }
    }
}

fn next_text(row: &PurchaseRow, card: Option<&CardSummary>) -> String {
    match row.status.as_str() {
        "pending_approval" => {
            "Tell the user to approve it in their wallet, then end your turn. \
             You are woken when they decide."
                .to_owned()
        }
        "needs_action" => {
            "The user must finish a step in their wallet at approvalUrl. \
             You are woken when it changes."
                .to_owned()
        }
        "denied" => "The user declined. Do not retry unless they ask.".to_owned(),
        "expired" => "The approval request expired. Ask the user before requesting again.".to_owned(),
        "canceled" => "The purchase was canceled.".to_owned(),
        "failed" => "The purchase failed.".to_owned(),
        "completed" => "The purchase is complete.".to_owned(),
        "approved" => {
            if row.credential_kind() == PurchaseCredentialKind::Card && card.is_none() {
                "Call purchase_status for the card details.".to_owned()
            } else {
                match row.credential_kind() {
                    PurchaseCredentialKind::Card => {
                        "Type the card on merchantUrl with browser_act fill_card for each \
                         card field the checkout shows (number, expiry, cvc, postal_code), \
                         passing this purchase id. Type the cardholder name and address yourself."
                            .to_owned()
                    }
                    PurchaseCredentialKind::PayToken => {
                        "On merchantUrl, use browser_act fill_pay_token with this purchase id, \
                         then submit the checkout."
                            .to_owned()
                    }
                    PurchaseCredentialKind::HttpPayment => {
                        "Call paid_request with this purchase id to send the request with \
                         the payment."
                            .to_owned()
                    }
                }
            }
        }
        _ => String::new(),
    }
}

/// The tool answer for a purchase (V1): never the
/// card number or security code. `approvalUrl` only
/// while pending; `card` only when approved and
/// known.
pub fn purchase_view(row: &PurchaseRow, card: Option<&CardSummary>) -> Value {
    let mut view = json!({
        "id": row.id,
        "status": row.status,
        "merchantName": row.merchant_name,
        "merchantUrl": row.merchant_url,
        "amount": row.amount,
        "currency": row.currency,
    });
    if row.is_pending()
        && let Some(url) = &row.approval_url
    {
        view["approvalUrl"] = json!(url);
    }
    if row.status == "approved"
        && let Some(card) = card
    {
            let mut card_json = json!({
                "brand": card.brand,
                "last4": card.last4,
                "expMonth": card.exp_month,
                "expYear": card.exp_year,
            });
            if let Some(address) = &card.billing_address {
                card_json["billingAddress"] = json!({
                    "name": address.name,
                    "line1": address.line1,
                    "line2": address.line2,
                    "city": address.city,
                    "state": address.state,
                    "postalCode": address.postal_code,
                    "country": address.country,
                });
            }
            view["card"] = card_json;
    }
    view["next"] = json!(next_text(row, card));
    view
}
