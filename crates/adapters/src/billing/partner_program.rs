//! The partner (affiliate) program (BIL-9, P7): sale
//! tracking and commission withdrawal against Dub,
//! mirroring TS
//! `packages/adapters/src/providers/partner-program/dub/dub-partner-program.ts`.
//! Tests use a recording stand-in behind the same trait.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::Deserialize;

use super::stripe_client::encode_uri_component;

/// Dub's API root.
const API: &str = "https://api.dub.co";
/// Short, as billing webhooks wait on these calls.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Commission states that never pay out, so there is
/// nothing left to withdraw.
const SETTLED_WITHOUT_PAYOUT: [&str; 4] = ["refunded", "canceled", "duplicate", "fraud"];

/// What a sale report carries (TS `trackSale` input).
#[derive(Clone, Debug, PartialEq)]
pub struct PartnerSale {
    /// The program-side customer: the founding user.
    pub customer_id: String,
    pub invoice_id: String,
    pub amount_cents: i64,
    pub currency: String,
}

/// How a withdrawal attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefundOutcome {
    Withdrawn,
    AlreadyPaid,
    NotFound,
}

#[derive(Debug, thiserror::Error)]
pub enum PartnerProgramError {
    #[error("Partner program request {method} {path} failed: {status}")]
    Http { method: String, path: String, status: u16 },
    #[error("Partner program request failed")]
    Transport(#[from] reqwest::Error),
    #[error("Partner program response is invalid")]
    InvalidResponse,
}

pub type PartnerResult<T> = Result<T, PartnerProgramError>;
pub type PartnerFuture<'a, T> =
    Pin<Box<dyn Future<Output = PartnerResult<T>> + Send + 'a>>;

/// The affiliate program every billing package reports
/// to (TS `PartnerProgram`, sale half; signup tracking
/// belongs to the account area).
pub trait PartnerProgram: Send + Sync {
    fn track_sale<'a>(&'a self, sale: PartnerSale) -> PartnerFuture<'a, ()>;
    fn refund_sale<'a>(&'a self, invoice_id: String) -> PartnerFuture<'a, RefundOutcome>;
}

/// The Dub program, enabled by `DUB_API_KEY`.
pub struct DubPartnerProgram {
    api_key: String,
    client: reqwest::Client,
}

impl DubPartnerProgram {
    pub fn new(api_key: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .build()
            .unwrap_or_default();
        DubPartnerProgram { api_key, client }
    }

    /// The key from the environment, trimmed; `None`
    /// when unset or blank (P1).
    pub fn from_env() -> Option<Self> {
        let key = std::env::var("DUB_API_KEY").ok()?;
        let key = key.trim().to_owned();
        (!key.is_empty()).then(|| DubPartnerProgram::new(key))
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> PartnerResult<Option<serde_json::Value>> {
        let mut builder = self
            .client
            .request(method.clone(), format!("{API}{path}"))
            .bearer_auth(&self.api_key);
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let response = builder.send().await?;
        let status = response.status();
        if !status.is_success() {
            return Err(PartnerProgramError::Http {
                method: method.as_str().to_owned(),
                path: path.to_owned(),
                status: status.as_u16(),
            });
        }
        // Writes need only the status; some succeed with
        // an empty body.
        let text = response.text().await.unwrap_or_default();
        if text.trim().is_empty() {
            return Ok(None);
        }
        serde_json::from_str(&text).map(Some).map_err(|_| PartnerProgramError::InvalidResponse)
    }
}

#[derive(Deserialize)]
struct CommissionWire {
    id: String,
    status: String,
}

impl PartnerProgram for DubPartnerProgram {
    fn track_sale<'a>(&'a self, sale: PartnerSale) -> PartnerFuture<'a, ()> {
        Box::pin(async move {
            self.request(
                reqwest::Method::POST,
                "/track/sale",
                Some(&serde_json::json!({
                    "customerExternalId": sale.customer_id,
                    "amount": sale.amount_cents,
                    "currency": sale.currency,
                    "eventName": "Invoice paid",
                    "paymentProcessor": "stripe",
                    "invoiceId": sale.invoice_id,
                })),
            )
            .await?;
            Ok(())
        })
    }

    fn refund_sale<'a>(&'a self, invoice_id: String) -> PartnerFuture<'a, RefundOutcome> {
        Box::pin(async move {
            let path = format!("/commissions?invoiceId={}", encode_uri_component(&invoice_id));
            let body = self.request(reqwest::Method::GET, &path, None).await?;
            let commissions: Vec<CommissionWire> = body
                .map(serde_json::from_value)
                .transpose()
                .map_err(|_| PartnerProgramError::InvalidResponse)?
                .unwrap_or_default();
            if commissions.is_empty() {
                return Ok(RefundOutcome::NotFound);
            }
            let mut paid_out = false;
            for commission in &commissions {
                if SETTLED_WITHOUT_PAYOUT.contains(&commission.status.as_str()) {
                    continue;
                }
                if commission.status == "paid" {
                    paid_out = true;
                    continue;
                }
                let path = format!(
                    "/commissions/{}",
                    encode_uri_component(&commission.id)
                );
                self.request(
                    reqwest::Method::PATCH,
                    &path,
                    Some(&serde_json::json!({ "status": "refunded" })),
                )
                .await?;
            }
            Ok(if paid_out {
                RefundOutcome::AlreadyPaid
            } else {
                RefundOutcome::Withdrawn
            })
        })
    }
}
