//! The saved-value fill contract (TOOL-19):
//! a browser step may name a saved login, a
//! one-time code, a saved or purchase card, or a
//! pay token, and the value is resolved here at
//! filling time. The value never enters the
//! arguments, the effect row, an event, the log,
//! or the result (T19-5). ORG-24 implements this
//! for saved logins, their codes, codes the
//! person gave and saved cards; BIL-17 for wallet
//! cards and pay tokens. Until an area registers
//! its resolver, the unavailable texts below
//! answer, word for word as TS.

use std::sync::Arc;

use rakazo_adapters::page_browser::CardField;
use serde_json::Value;

use super::super::context::RunToolContext;
use super::super::reply::ToolError;

/// A reference to a saved value (TOOL-19
/// contract): which kind of value the step
/// names, never the value itself.
#[derive(Clone, Debug, PartialEq)]
pub enum FillReference {
    /// One field of a saved login, by its label.
    Login {
        secret: String,
        field: Option<String>,
    },
    /// The current code of a saved login's
    /// authenticator key.
    LoginCode { secret: String },
    /// The one-time code the person entered for
    /// this run's last code request.
    GivenCode,
    /// One field of a saved card, on the checkout
    /// site the person approved.
    Card {
        card: String,
        field: CardField,
        site: String,
    },
    /// One field of an approved purchase's card.
    PurchaseCard { purchase: String, field: CardField },
    /// An approved purchase's pay token.
    PayToken { purchase: String },
}

/// What the server knows about one fill call,
/// never the model: its place in the batch, the
/// page as last reported, and the approvals the
/// call carries.
pub struct FillCall<'a> {
    pub index: usize,
    pub page_url: Option<&'a str>,
    pub login_approval: Option<&'a Value>,
    pub card_approval: Option<&'a Value>,
    pub purchase_approved: bool,
}

/// A resolved value, ready to type. No `Debug`
/// or serialization: the text reaches only the
/// browser call. `hidden` is false for a visible
/// login field (a username); `sites` lists every
/// site of a login; `merchant_account_id` is a
/// pay token's only.
pub struct Fill {
    pub text: String,
    pub origin: String,
    pub hidden: bool,
    pub sites: Vec<String>,
    pub merchant_account_id: Option<String>,
    pub guard: Option<Box<dyn FillGuard>>,
}

/// Why a fill did not resolve: `Text` is for the
/// model as it is; `Unreadable` is a load failure
/// the model reads as the kind's could-not-load
/// text, without the resolver's own words.
pub enum FillRefusal {
    Text(String),
    Unreadable,
}

/// Resolves saved values for browser fills. A
/// resolver checks the bot's right to the value
/// and the origin; this package never sees who
/// owns it. `resolve` adds every value it hands
/// back to the run's hidden values before
/// returning (J1), so no later text can echo it.
#[async_trait::async_trait]
pub trait FillValues: Send + Sync {
    /// Whether this resolver takes this reference
    /// at all; unclaimed kinds answer unavailable.
    fn claims(&self, reference: &FillReference) -> bool;
    async fn resolve(
        &self,
        cx: &RunToolContext,
        reference: &FillReference,
        call: &FillCall<'_>,
    ) -> Result<Fill, FillRefusal>;
}

/// What a fill owes after the page was asked:
/// `claim` takes a one-time code for this one
/// fill, or says why the bot gets no code;
/// `restore` gives it back when the page clearly
/// refused it; `typed` records a value the page
/// may have typed and logs its own failure.
#[async_trait::async_trait]
pub trait FillGuard: Send + Sync {
    async fn claim(&self) -> Result<Option<String>, ToolError> {
        Ok(None)
    }
    async fn restore(&self) -> Result<(), ToolError> {
        Ok(())
    }
    async fn typed(&self) {}
}

/// The text when no resolver serves this
/// reference (TS `browser-tools.ts`).
fn unavailable_text(reference: &FillReference) -> &'static str {
    match reference {
        FillReference::Login { .. } => "Saved logins are unavailable here.",
        FillReference::Card { .. } | FillReference::PurchaseCard { .. } => {
            "Card fills are unavailable here."
        }
        FillReference::LoginCode { .. } | FillReference::GivenCode => "Codes are unavailable here.",
        FillReference::PayToken { .. } => "Pay tokens are unavailable here.",
    }
}

/// The text when a resolver could not load the
/// value (TS `browser-tools.ts`): the resolver's
/// own words never reach the model or the log.
fn unreadable_text(reference: &FillReference) -> &'static str {
    match reference {
        FillReference::Login { .. } => "This saved login could not be loaded.",
        FillReference::LoginCode { .. } | FillReference::GivenCode => {
            "This code could not be loaded."
        }
        FillReference::Card { .. } | FillReference::PurchaseCard { .. } => {
            "This card could not be loaded."
        }
        FillReference::PayToken { .. } => "This pay token could not be loaded.",
    }
}

/// Resolve one reference through the run's
/// registered resolver, or answer the text the
/// model reads. `Err(text)` is that text, ready
/// for the refused reply.
pub async fn resolve_fill(
    values: Option<&Arc<dyn FillValues>>,
    cx: &RunToolContext,
    reference: &FillReference,
    call: &FillCall<'_>,
) -> Result<Fill, String> {
    let Some(values) = values.filter(|values| values.claims(reference)) else {
        return Err(unavailable_text(reference).to_owned());
    };
    match values.resolve(cx, reference, call).await {
        Ok(fill) => Ok(fill),
        Err(FillRefusal::Text(text)) => Err(text),
        Err(FillRefusal::Unreadable) => Err(unreadable_text(reference).to_owned()),
    }
}
