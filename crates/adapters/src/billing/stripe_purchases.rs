//! Credit purchases and plan payments (BIL-6, C1–C7, L1):
//! re-reading settled Stripe payments so refunds and
//! dispute outcomes reduce what the ledger grants. Split
//! from `stripe_reads.rs` for the file-size ratchet; the
//! inherent impl lives here, the trait dispatch there.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};

use serde::Deserialize;

use super::stripe_client::encode_uri_component;
use super::stripe_reads::{BYOK_PLAN_METADATA, from_seconds, iso_string};
use super::{
    BillingCreditPurchase, BillingError, BillingPlanPayment, credit_amount_cents,
};

// --- Credit purchases (C1–C7) and plan payments (L1). ---

#[derive(Clone, Copy, Default)]
struct NetPayment {
    paid: i64,
    disputed: i64,
}

/// Inquiries (`warning_*`) withdraw no money, and a won
/// dispute returns it.
const OPEN_DISPUTE: [&str; 2] = ["needs_response", "under_review"];
const LOST_DISPUTE: [&str; 1] = ["lost"];

/// `disputedCents` is what open disputes hold back: the
/// grant minus the grant without them (C7).
fn credit_purchase(
    id: String,
    payment: NetPayment,
    grant: &dyn Fn(i64) -> i64,
) -> BillingCreditPurchase {
    let amount_cents = grant(payment.paid);
    let disputed_cents = amount_cents - grant(payment.paid - payment.disputed);
    BillingCreditPurchase {
        id,
        amount_cents,
        disputed_cents: (disputed_cents > 0).then_some(disputed_cents),
        expires_at: None,
    }
}

impl super::StripeBillingProvider {
    /// Re-read settled payments and refund state; webhook
    /// payloads never grant money directly.
    pub(super) async fn list_credit_purchases(
        &self,
        customer_id: String,
    ) -> Result<Vec<BillingCreditPurchase>, BillingError> {
        let customer = encode_uri_component(&customer_id);
        let charges_path = format!("/v1/charges?customer={customer}");
        let sessions_path =
            format!("/v1/checkout/sessions?customer={customer}&status=complete");
        let invoices_path = format!("/v1/invoices?customer={customer}&status=paid");
        let charges_f = self.list_pages::<ChargeWire>(&charges_path);
        let sessions_f = self.list_pages::<SessionWire>(&sessions_path);
        let invoices_f = self.list_pages::<CreditInvoiceWire>(&invoices_path);
        let (charges, sessions, invoices) =
            tokio::try_join!(charges_f, sessions_f, invoices_f)?;

        let settled: Vec<&ChargeWire> = charges
            .iter()
            .filter(|charge| {
                charge
                    .payment_intent
                    .as_deref()
                    .is_some_and(|intent| !intent.is_empty())
                    && charge.currency == "usd"
                    && charge.paid
                    && charge.captured
            })
            .collect();
        // `disputed` stays set after a dispute is won, so
        // each dispute's own status decides. One at a time,
        // so an account with many disputes cannot burst the
        // rate limit (C2).
        let mut disputes: HashMap<&str, Vec<DisputeWire>> = HashMap::new();
        for charge in settled.iter().filter(|charge| charge.disputed) {
            let path = format!(
                "/v1/disputes?charge={}",
                encode_uri_component(&charge.id)
            );
            disputes.insert(charge.id.as_str(), self.list_pages(&path).await?);
        }
        let mut net_paid: HashMap<String, NetPayment> = HashMap::new();
        for charge in &settled {
            let dispute_sum = |statuses: &[&str]| -> i64 {
                disputes
                    .get(charge.id.as_str())
                    .map(|rows| {
                        rows.iter()
                            .filter(|dispute| statuses.contains(&dispute.status.as_str()))
                            .fold(0i64, |total, dispute| {
                                total.saturating_add(dispute.amount)
                            })
                    })
                    .unwrap_or(0)
            };
            let paid = (charge
                .amount
                .saturating_sub(charge.amount_refunded)
                .saturating_sub(dispute_sum(&LOST_DISPUTE)))
            .max(0);
            let intent = charge.payment_intent.clone().unwrap_or_default();
            let entry = net_paid.entry(intent).or_default();
            entry.paid = entry.paid.saturating_add(paid);
            entry.disputed = entry
                .disputed
                .saturating_add(paid.min(dispute_sum(&OPEN_DISPUTE)));
        }

        let mut purchases: Vec<BillingCreditPurchase> = Vec::new();
        for session in &sessions {
            let Some(amount) = credit_amount_cents(
                session
                    .metadata
                    .get("rakazo_credit_cents")
                    .map(String::as_str),
            ) else {
                continue;
            };
            if session.mode != "payment"
                || session.payment_status != "paid"
                || session.currency.as_deref() != Some("usd")
                || session.amount_total != Some(amount)
                || session
                    .payment_intent
                    .as_deref()
                    .is_none_or(|intent| intent.is_empty())
            {
                continue;
            }
            let intent = session.payment_intent.clone().unwrap_or_default();
            let payment = net_paid.get(&intent).copied().unwrap_or_default();
            purchases.push(credit_purchase(session.id.clone(), payment, &|paid| {
                amount.min(paid)
            }));
        }

        for invoice in &invoices {
            let subscription_details = invoice
                .parent
                .as_ref()
                .and_then(|parent| parent.subscription_details.as_ref());
            let Some(amount) = credit_amount_cents(
                subscription_details
                    .and_then(|details| details.metadata.as_ref())
                    .and_then(|metadata| metadata.get("rakazo_credit_cents"))
                    .map(String::as_str),
            ) else {
                continue;
            };
            let _ = amount;
            if invoice.currency != "usd"
                || !matches!(
                    invoice.billing_reason.as_deref(),
                    Some("subscription_create" | "subscription_cycle" | "subscription_update")
                )
                || invoice.amount_paid <= 0
            {
                continue;
            }
            let payments_path = format!(
                "/v1/invoice_payments?invoice={}&status=paid",
                encode_uri_component(&invoice.id)
            );
            let payments_fut = self.list_pages::<InvoicePaymentWire>(&payments_path);
            let lines_path = format!(
                "/v1/invoices/{}/lines",
                encode_uri_component(&invoice.id)
            );
            let lines_fut: std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<Vec<CreditLineWire>, BillingError>> + Send + '_>,
            > = match &invoice.lines {
                Some(lines) if lines.has_more != Some(true) => {
                    Box::pin(std::future::ready(Ok(lines.data.clone())))
                }
                _ => Box::pin(self.list_pages::<CreditLineWire>(&lines_path)),
            };
            let (payments, lines) = tokio::try_join!(payments_fut, lines_fut)?;
            let paid = payments.iter().fold(NetPayment::default(), |sum, payment| {
                let net = payment
                    .payment
                    .payment_intent
                    .as_deref()
                    .and_then(|intent| net_paid.get(intent))
                    .copied()
                    .unwrap_or_default();
                NetPayment {
                    paid: sum.paid.saturating_add(net.paid),
                    disputed: sum.disputed.saturating_add(net.disputed),
                }
            });
            let subscription_id = subscription_details
                .and_then(|details| details.subscription.as_deref())
                .unwrap_or("");
            let periods: Vec<&CreditLineWire> = lines
                .iter()
                .filter(|line| {
                    line.parent
                        .as_ref()
                        .is_some_and(|parent| {
                            parent.kind == "subscription_item_details"
                                && !subscription_id.is_empty()
                                && parent
                                    .subscription_item_details
                                    .as_ref()
                                    .is_some_and(|details| {
                                        details.subscription == subscription_id
                                    })
                        })
                })
                .collect();
            if periods.is_empty() {
                return Err(BillingError::Message(
                    "Monthly credit invoice has no service period".to_owned(),
                ));
            }
            let expires_at = periods
                .iter()
                .map(|line| line.period.end)
                .max()
                .map(|end| iso_string(end.saturating_mul(1000)));
            // Credits cover the subscription lines, excluding
            // tax and other items. Refunds and disputes
            // reduce that paid portion proportionally because
            // charges do not identify a line (C5, C6).
            let credit_value = periods.iter().fold(0i64, |sum, line| {
                let discounts = line
                    .discount_amounts
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .fold(0i64, |total, discount| total.saturating_add(discount.amount));
                sum.saturating_add(line.amount.saturating_sub(discounts))
            });
            let credit_value = credit_value.max(0);
            let paid_total = invoice.amount_paid;
            let grant = move |net: i64| -> i64 {
                let numerator =
                    i128::from(credit_value.min(paid_total)) * i128::from(net.min(paid_total));
                (numerator / i128::from(paid_total)) as i64
            };
            let mut purchase = credit_purchase(invoice.id.clone(), paid, &grant);
            purchase.expires_at = expires_at;
            purchases.push(purchase);
        }
        Ok(purchases)
    }

    pub(super) async fn list_plan_payments(
        &self,
        customer_id: String,
        since: DateTime<Utc>,
    ) -> Result<Vec<BillingPlanPayment>, BillingError> {
        let customer = encode_uri_component(&customer_id);
        let created = since.timestamp();
        let invoices_path = format!(
            "/v1/invoices?customer={customer}&status=paid&created[gte]={created}"
        );
        let charges_path =
            format!("/v1/charges?customer={customer}&created[gte]={created}");
        let invoices_f = self.list_pages::<PlanInvoiceWire>(&invoices_path);
        let charges_f = self.list_pages::<PlanChargeWire>(&charges_path);
        let (invoices, charges) = tokio::try_join!(invoices_f, charges_f)?;

        // A dispute counts once lost: one the business wins
        // keeps the payment, and the program cannot take
        // back a withdrawal (L1).
        let mut lost_intents: HashSet<String> = HashSet::new();
        let mut seen_intents: HashSet<String> = HashSet::new();
        for charge in charges.iter().filter(|charge| charge.disputed) {
            let Some(intent) = charge
                .payment_intent
                .as_deref()
                .filter(|intent| !intent.is_empty())
            else {
                continue;
            };
            if !seen_intents.insert(intent.to_owned()) {
                continue;
            }
            let path = format!(
                "/v1/disputes?payment_intent={}",
                encode_uri_component(intent)
            );
            let disputes: Vec<PlanDisputeWire> = self.list_pages(&path).await?;
            if disputes.iter().any(|dispute| dispute.status == "lost") {
                lost_intents.insert(intent.to_owned());
            }
        }
        let reversed_intents: HashSet<String> = charges
            .iter()
            .filter(|charge| {
                charge
                    .payment_intent
                    .as_deref()
                    .is_some_and(|intent| !intent.is_empty())
                    && (charge.refunded
                        || charge
                            .payment_intent
                            .as_deref()
                            .is_some_and(|intent| lost_intents.contains(intent)))
            })
            .filter_map(|charge| charge.payment_intent.clone())
            .collect();

        let mut payments: Vec<BillingPlanPayment> = Vec::new();
        for invoice in &invoices {
            let byok = invoice
                .parent
                .as_ref()
                .and_then(|parent| parent.subscription_details.as_ref())
                .and_then(|details| details.metadata.as_ref())
                .and_then(|metadata| metadata.get(BYOK_PLAN_METADATA))
                .is_some_and(|value| value == "byok");
            if invoice.amount_paid <= 0 || !byok {
                continue;
            }
            let tax = invoice
                .total_taxes
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .fold(0i64, |sum, tax| sum.saturating_add(tax.amount));
            let intents: Vec<InvoicePaymentWire> = if reversed_intents.is_empty() {
                Vec::new()
            } else {
                let path = format!(
                    "/v1/invoice_payments?invoice={}&status=paid",
                    encode_uri_component(&invoice.id)
                );
                self.list_pages(&path).await?
            };
            let reversed = !intents.is_empty()
                && intents.iter().all(|paid| {
                    paid.payment
                        .payment_intent
                        .as_deref()
                        .is_some_and(|intent| reversed_intents.contains(intent))
                });
            payments.push(BillingPlanPayment {
                invoice_id: invoice.id.clone(),
                amount_cents: (invoice.amount_paid - tax).max(0),
                currency: invoice.currency.clone(),
                created_at: from_seconds(Some(invoice.created))
                    .ok_or_else(BillingError::invalid_response)?,
                reversed,
            });
        }
        Ok(payments)
    }
}

#[derive(Deserialize)]
struct ChargeWire {
    id: String,
    payment_intent: Option<String>,
    currency: String,
    paid: bool,
    captured: bool,
    disputed: bool,
    amount: i64,
    amount_refunded: i64,
}

#[derive(Deserialize)]
struct SessionWire {
    id: String,
    mode: String,
    payment_status: String,
    currency: Option<String>,
    amount_total: Option<i64>,
    payment_intent: Option<String>,
    metadata: HashMap<String, String>,
}

#[derive(Deserialize)]
struct DisputeWire {
    amount: i64,
    status: String,
}

#[derive(Deserialize)]
struct CreditInvoiceWire {
    id: String,
    currency: String,
    amount_paid: i64,
    billing_reason: Option<String>,
    #[serde(default)]
    lines: Option<InvoiceLinesWire>,
    #[serde(default)]
    parent: Option<InvoiceParentWire>,
}

#[derive(Clone, Deserialize)]
struct InvoiceLinesWire {
    data: Vec<CreditLineWire>,
    #[serde(default)]
    has_more: Option<bool>,
}

#[derive(Clone, Deserialize)]
struct CreditLineWire {
    amount: i64,
    #[serde(default)]
    discount_amounts: Option<Vec<DiscountWire>>,
    period: PeriodWire,
    #[serde(default)]
    parent: Option<LineParentWire>,
}

#[derive(Clone, Deserialize)]
struct DiscountWire {
    amount: i64,
}

#[derive(Clone, Deserialize)]
struct PeriodWire {
    end: i64,
}

#[derive(Clone, Deserialize)]
struct LineParentWire {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    subscription_item_details: Option<SubItemDetailsWire>,
}

#[derive(Clone, Deserialize)]
struct SubItemDetailsWire {
    subscription: String,
}

#[derive(Deserialize)]
struct InvoiceParentWire {
    #[serde(default)]
    subscription_details: Option<SubDetailsWire>,
}

#[derive(Deserialize)]
struct SubDetailsWire {
    #[serde(default)]
    metadata: Option<HashMap<String, String>>,
    #[serde(default)]
    subscription: Option<String>,
}

#[derive(Deserialize)]
struct InvoicePaymentWire {
    payment: PaymentRefWire,
}

#[derive(Deserialize)]
struct PaymentRefWire {
    #[serde(default)]
    payment_intent: Option<String>,
}

#[derive(Deserialize)]
struct PlanInvoiceWire {
    id: String,
    currency: String,
    amount_paid: i64,
    created: i64,
    #[serde(default)]
    total_taxes: Option<Vec<TaxWire>>,
    #[serde(default)]
    parent: Option<PlanParentWire>,
}

#[derive(Deserialize)]
struct TaxWire {
    amount: i64,
}

#[derive(Deserialize)]
struct PlanParentWire {
    #[serde(default)]
    subscription_details: Option<PlanSubDetailsWire>,
}

#[derive(Deserialize)]
struct PlanSubDetailsWire {
    #[serde(default)]
    metadata: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
struct PlanChargeWire {
    payment_intent: Option<String>,
    disputed: bool,
    refunded: bool,
}

#[derive(Deserialize)]
struct PlanDisputeWire {
    status: String,
}

