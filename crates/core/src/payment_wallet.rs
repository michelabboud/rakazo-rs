//! The payment wallet provider contract (BIL-16):
//! a wallet a bot may ask to pay with, the sign-in
//! the person finishes with the provider, and the
//! purchases it approves. TS root:
//! `packages/adapter-kit/src/payments.ts`. The
//! contract lives in core because `rakazo-db` and
//! `rakazo-adapters` do not depend on each other;
//! the caller sets the provider time limit (the TS
//! context's abort signal), so no context passes
//! through these methods. Values that hold a secret
//! print without it.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};

/// One provider call, boxed so the trait stays
/// object-safe without an async-trait crate.
pub type WalletFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, WalletError>> + Send + 'a>>;

/// Provider failures. `Disconnected` and `Rejected`
/// carry meaning; every other failure is `Failed`
/// with a kind name only, never a quoted body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalletError {
    /// The wallet connection was revoked or expired.
    Disconnected,
    /// The provider turned the request down; the
    /// message is safe to show.
    Rejected(String),
    /// Any other failure, by kind only.
    Failed(&'static str),
}

impl WalletError {
    /// The `Disconnected` text, word for word.
    pub const DISCONNECTED_TEXT: &str =
        "The wallet connection was revoked or expired. Connect it again in Settings.";
}

impl fmt::Display for WalletError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalletError::Disconnected => f.write_str(WalletError::DISCONNECTED_TEXT),
            WalletError::Rejected(message) => f.write_str(message),
            WalletError::Failed(kind) => write!(f, "payment wallet provider failed: {kind}"),
        }
    }
}

impl std::error::Error for WalletError {}

/// A provider-owned wallet credential. Product code
/// stores `secret` sealed and never reads it; the
/// provider asks for a refresh before `refresh_at`.
#[derive(Clone, PartialEq, Eq)]
pub struct WalletCredential {
    pub secret: String,
    pub refresh_at: Option<DateTime<Utc>>,
}

impl fmt::Debug for WalletCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalletCredential")
            .field("secret", &"<redacted>")
            .field("refresh_at", &self.refresh_at)
            .finish()
    }
}

/// A sign-in the person finishes on the provider's
/// own page or app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectStart {
    /// Opaque, provider-owned; stored sealed for
    /// `poll_connect`.
    pub state: String,
    pub verification_url: String,
    /// The phrase the person checks against the
    /// provider's page.
    pub user_code: String,
    pub expires_at: DateTime<Utc>,
    pub interval_ms: i64,
}

/// The outcome of one sign-in check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectResult {
    /// Still waiting; `slow_down` asks for a longer
    /// polling interval.
    Pending { slow_down: bool },
    Connected { credential: WalletCredential },
    Denied,
    Expired,
}

/// Vendor-neutral purchase status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurchaseStatus {
    PendingApproval,
    NeedsAction,
    Approved,
    Denied,
    Expired,
    Canceled,
    Completed,
    Failed,
}

impl PurchaseStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            PurchaseStatus::PendingApproval => "pending_approval",
            PurchaseStatus::NeedsAction => "needs_action",
            PurchaseStatus::Approved => "approved",
            PurchaseStatus::Denied => "denied",
            PurchaseStatus::Expired => "expired",
            PurchaseStatus::Canceled => "canceled",
            PurchaseStatus::Completed => "completed",
            PurchaseStatus::Failed => "failed",
        }
    }
}

/// How a purchase is paid for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurchaseCredentialKind {
    Card,
    PayToken,
    HttpPayment,
}

impl PurchaseCredentialKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            PurchaseCredentialKind::Card => "card",
            PurchaseCredentialKind::PayToken => "pay_token",
            PurchaseCredentialKind::HttpPayment => "http_payment",
        }
    }
}

/// The payment a 402 response asks for, as the wallet
/// provider reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpPaymentChallenge {
    /// Opaque, provider-owned; pinned at approval and
    /// compared again before paying.
    pub challenge: String,
    /// In the currency's minor unit.
    pub amount: i64,
    /// Lowercase ISO 4217 code.
    pub currency: String,
}

/// How a purchase is paid for, with the merchant side
/// of the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PurchaseCredential {
    Card {
        merchant_name: String,
        merchant_url: String,
    },
    PayToken {
        merchant_account_id: String,
    },
    /// `challenge` from `read_http_payment_challenge`.
    HttpPayment {
        challenge: String,
    },
}

impl PurchaseCredential {
    pub fn kind(&self) -> PurchaseCredentialKind {
        match self {
            PurchaseCredential::Card { .. } => PurchaseCredentialKind::Card,
            PurchaseCredential::PayToken { .. } => PurchaseCredentialKind::PayToken,
            PurchaseCredential::HttpPayment { .. } => PurchaseCredentialKind::HttpPayment,
        }
    }
}

/// One purchase to create and ask the wallet owner
/// to approve. Never pre-approved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurchaseRequest {
    pub credential: PurchaseCredential,
    /// In the currency's minor unit, such as cents
    /// for USD.
    pub amount: i64,
    /// Lowercase ISO 4217 code.
    pub currency: String,
    /// What is being bought and why, shown to the
    /// wallet owner when they approve.
    pub reason: String,
    /// Stable across retries of the same intent.
    pub idempotency_key: String,
}

/// A billing address. Mirrors the TS interface's
/// optional fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BillingAddress {
    pub name: String,
    pub line1: String,
    pub line2: Option<String>,
    pub city: Option<String>,
    pub state: Option<String>,
    pub postal_code: Option<String>,
    pub country: String,
}

/// Card details that are safe to show the bot. The
/// number and security code are not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardSummary {
    pub brand: String,
    pub last4: String,
    pub exp_month: i64,
    pub exp_year: i64,
    pub billing_address: Option<BillingAddress>,
}

/// A purchase as the provider reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurchaseSnapshot {
    pub id: String,
    pub status: PurchaseStatus,
    /// Where the wallet owner approves or resolves
    /// the purchase.
    pub approval_url: Option<String>,
    pub card: Option<CardSummary>,
}

/// Single-use card secrets. Only the page fill path
/// may hold them.
#[derive(Clone, PartialEq, Eq)]
pub struct CardSecret {
    pub number: String,
    pub cvc: Option<String>,
}

impl fmt::Debug for CardSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CardSecret")
            .field("number", &"<redacted>")
            .field("cvc", &self.cvc.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The headers and secrets a paid HTTP request
/// carries after approval.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpPaymentAuthorization {
    pub headers: Vec<(String, String)>,
    pub secrets: Vec<String>,
}

impl fmt::Debug for HttpPaymentAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("HttpPaymentAuthorization")
            .field("headers", &header_names)
            .field("secrets", &"<redacted>")
            .finish()
    }
}

/// A wallet an agent spends from, where the wallet
/// owner approves every purchase on the provider's
/// side. Object-safe; the caller bounds each call.
pub trait WalletProvider: Send + Sync {
    /// The provider's stable id, as stored on wallet
    /// rows (`emulator`, `link`).
    fn id(&self) -> &str;
    /// Product name shown on the connect button.
    fn display_name(&self) -> &str;
    /// Runs without the network; only the emulator.
    fn offline(&self) -> bool {
        false
    }
    /// Which purchase credentials this wallet offers.
    fn credentials(&self) -> &[PurchaseCredentialKind];

    fn begin_connect<'a>(
        &'a self,
        client_name: &'a str,
    ) -> WalletFuture<'a, ConnectStart>;
    fn poll_connect<'a>(&'a self, state: &'a str) -> WalletFuture<'a, ConnectResult>;
    fn refresh<'a>(
        &'a self,
        credential: &'a WalletCredential,
    ) -> WalletFuture<'a, WalletCredential>;
    /// Revoke the credential with the provider.
    fn disconnect<'a>(&'a self, credential: &'a WalletCredential) -> WalletFuture<'a, ()>;
    /// Create a purchase and ask the wallet owner to
    /// approve it. Never pre-approved.
    fn create_purchase<'a>(
        &'a self,
        credential: &'a WalletCredential,
        request: &'a PurchaseRequest,
    ) -> WalletFuture<'a, PurchaseSnapshot>;
    fn get_purchase<'a>(
        &'a self,
        credential: &'a WalletCredential,
        id: &'a str,
    ) -> WalletFuture<'a, PurchaseSnapshot>;
    /// Fails unless the purchase is approved.
    fn reveal_card<'a>(
        &'a self,
        credential: &'a WalletCredential,
        id: &'a str,
    ) -> WalletFuture<'a, CardSecret>;
    /// Fails unless the purchase is an approved pay
    /// token purchase.
    fn reveal_pay_token<'a>(
        &'a self,
        credential: &'a WalletCredential,
        id: &'a str,
    ) -> WalletFuture<'a, String>;
    /// The payment a 402 response's
    /// `WWW-Authenticate` asks for, or `None` when
    /// this wallet cannot make it.
    fn read_http_payment_challenge<'a>(
        &'a self,
        www_authenticate: &'a str,
    ) -> WalletFuture<'a, Option<HttpPaymentChallenge>>;
    /// Pay the challenge a retried request was
    /// answered with. Fails unless the purchase is
    /// approved and that challenge asks for the same
    /// payment as the approved one.
    fn authorize_http_payment<'a>(
        &'a self,
        credential: &'a WalletCredential,
        id: &'a str,
        approved: &'a str,
        www_authenticate: &'a str,
    ) -> WalletFuture<'a, HttpPaymentAuthorization>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_stay_out_of_debug() {
        let credential = WalletCredential {
            secret: "tok-live-123".to_owned(),
            refresh_at: None,
        };
        let shown = format!("{credential:?}");
        assert!(!shown.contains("tok-live-123"), "{shown}");

        let card = CardSecret {
            number: "4242424242424242".to_owned(),
            cvc: Some("999".to_owned()),
        };
        let shown = format!("{card:?}");
        assert!(!shown.contains("4242"), "{shown}");
        assert!(!shown.contains("999"), "{shown}");

        let auth = HttpPaymentAuthorization {
            headers: vec![("authorization".to_owned(), "Bearer spt_x".to_owned())],
            secrets: vec!["spt_x".to_owned()],
        };
        let shown = format!("{auth:?}");
        assert!(!shown.contains("spt_x"), "{shown}");
    }

    #[test]
    fn disconnected_text_matches_ts() {
        assert_eq!(
            WalletError::Disconnected.to_string(),
            "The wallet connection was revoked or expired. Connect it again in Settings."
        );
    }
}
