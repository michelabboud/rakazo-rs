//! Refunding one paid invoice at Stripe (BIL-20,
//! R1–R8): preview or send a refund on the charge
//! behind a customer's paid invoice, with this
//! operator's refunds marked so a repeat never
//! mistakes someone else's refund for its own. TS
//! source:
//! `packages/adapters/src/providers/billing/stripe/stripe-invoice-refund.ts`.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;

use super::stripe_client::HttpMethod;
use super::stripe_reads::StripeBillingProvider;
use super::{BillingError, BillingInvoiceRefund, BillingRefundState};

/// Marks the refunds this sends, so a repeat never
/// mistakes someone else's refund for its own.
const REFUND_MARK: &str = "rakazo_operator_refund";

#[derive(Deserialize)]
struct InvoiceWire {
    id: String,
    number: Option<String>,
    customer: String,
    currency: String,
    amount_paid: i64,
    created: i64,
}

#[derive(Deserialize)]
struct PaymentWire {
    invoice: String,
    currency: String,
    amount_paid: Option<i64>,
    payment: PaymentRefWire,
}

#[derive(Deserialize)]
struct PaymentRefWire {
    payment_intent: Option<String>,
}

#[derive(Deserialize)]
struct ChargeWire {
    id: String,
    customer: String,
    amount: i64,
    amount_refunded: i64,
    currency: String,
    paid: bool,
    captured: bool,
    disputed: bool,
    payment_method_details: Option<MethodDetailsWire>,
}

#[derive(Deserialize)]
struct MethodDetailsWire {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct IntentWire {
    latest_charge: Option<ChargeWire>,
}

#[derive(Deserialize)]
struct SessionWire {
    id: String,
    mode: String,
}

#[derive(Deserialize)]
struct RefundWire {
    id: String,
    amount: i64,
    status: Option<String>,
    metadata: Option<std::collections::BTreeMap<String, String>>,
}

fn conflict(message: &str) -> BillingError {
    BillingError::Message(message.to_owned())
}

fn refund_status(refund: &RefundWire) -> Result<(BillingRefundState, String, i64), BillingError> {
    let state = match refund.status.as_deref() {
        Some("succeeded") => BillingRefundState::Succeeded,
        Some("pending") => BillingRefundState::Pending,
        _ => return Err(conflict("The refund needs review in billing")),
    };
    Ok((state, refund.id.clone(), refund.amount))
}

/// Refund one paid invoice for a customer (TS
/// `stripeInvoiceRefund`): preview when `confirm`
/// is false, else send the refund. `None` is only
/// "no such paid invoice"; every mismatch refuses
/// with the operator's text.
pub async fn refund_invoice(
    provider: &StripeBillingProvider,
    customer_id: String,
    reference: Option<String>,
    confirm: bool,
    amount_minor: Option<i64>,
) -> Result<Option<BillingInvoiceRefund>, BillingError> {
    let customer_id = customer_id.as_str();
    let reference = reference.as_deref();
    let invoices: Vec<InvoiceWire> = provider
        .list_pages(&format!("/v1/invoices?customer={customer_id}&status=paid"))
        .await?;
    let mut matches: Vec<&InvoiceWire> = match reference {
        Some(wanted) => invoices
            .iter()
            .filter(|invoice| invoice.number.as_deref() == Some(wanted) || invoice.id == wanted)
            .collect(),
        None => {
            let mut paid: Vec<&InvoiceWire> = invoices
                .iter()
                .filter(|invoice| invoice.amount_paid > 0)
                .collect();
            paid.sort_by_key(|invoice| std::cmp::Reverse(invoice.created));
            paid.truncate(1);
            paid
        }
    };
    if matches.is_empty() {
        return Ok(None);
    }
    if matches.len() != 1 {
        return Err(conflict(
            "The invoice does not identify a single billing payment",
        ));
    }
    let invoice = matches.pop().expect("one match");
    if invoice.customer != customer_id {
        return Err(conflict(
            "The invoice does not identify a single billing payment",
        ));
    }
    if invoice.amount_paid < 0 {
        return Err(BillingError::invalid_response());
    }

    let payments: Vec<PaymentWire> = provider
        .list_pages(&format!(
            "/v1/invoice_payments?invoice={}&status=paid",
            invoice.id
        ))
        .await?;
    let payment_ok = payments.len() == 1 && {
        let payment = &payments[0];
        payment.payment.payment_intent.is_some()
            && payment.invoice == invoice.id
            && payment.currency == invoice.currency
            && payment.amount_paid == Some(invoice.amount_paid)
            && invoice.amount_paid > 0
    };
    if !payment_ok {
        return Err(conflict(
            "The invoice must have one payment for its full amount",
        ));
    }
    let payment_intent = payments[0]
        .payment
        .payment_intent
        .as_deref()
        .expect("checked above");

    let intent_value = provider
        .client
        .request(
            HttpMethod::Get,
            &format!("/v1/payment_intents/{payment_intent}?expand%5B%5D=latest_charge"),
            None,
            None,
        )
        .await?;
    let intent: IntentWire =
        serde_json::from_value(intent_value).map_err(|_| BillingError::invalid_response())?;
    let charge = intent.latest_charge.filter(|charge| {
        charge.paid
            && charge.captured
            && !charge.disputed
            && charge.customer == customer_id
            && charge.amount == invoice.amount_paid
            && charge.currency == invoice.currency
            && charge
                .payment_method_details
                .as_ref()
                .is_some_and(|details| details.kind == "card")
    });
    let Some(charge) = charge else {
        return Err(conflict(
            "The invoice must match a settled, undisputed card charge",
        ));
    };

    // One-time credits are bought through a checkout
    // session, which their purchase is listed under.
    // Only the preview's credit summary needs it, so
    // a confirmation never waits on it.
    let credit_purchase_id = if confirm {
        invoice.id.clone()
    } else {
        let sessions: Vec<SessionWire> = provider
            .list_pages(&format!(
                "/v1/checkout/sessions?payment_intent={payment_intent}"
            ))
            .await?;
        match sessions.first() {
            Some(session) if session.mode == "payment" => session.id.clone(),
            _ => invoice.id.clone(),
        }
    };
    let created_at = DateTime::<Utc>::from_timestamp(invoice.created, 0)
        .map(|instant| instant.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .ok_or_else(BillingError::invalid_response)?;
    let result = BillingInvoiceRefund {
        invoice_id: invoice.id.clone(),
        invoice_number: invoice.number.clone(),
        created_at,
        credit_purchase_id,
        amount_minor: invoice.amount_paid,
        currency: invoice.currency.clone(),
        state: BillingRefundState::Refundable,
        refund_id: None,
        refunded_minor: None,
    };

    if charge.amount_refunded > 0 {
        let refunds: Vec<RefundWire> = provider
            .list_pages(&format!("/v1/refunds?charge={}", charge.id))
            .await?;
        let live: Vec<&RefundWire> = refunds
            .iter()
            .filter(|refund| matches!(refund.status.as_deref(), Some("pending" | "succeeded")))
            .collect();
        // Only one marked refund covering everything
        // refunded is this command's, maybe from a
        // lost response; a repeat asking for a
        // different amount must not pass as that one.
        let existing = live.first();
        let own = existing.is_some_and(|refund| {
            live.len() == 1
                && (refund
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get(REFUND_MARK))
                    == Some(&"1".to_owned())
                    || refund.amount == charge.amount)
                && refund.amount == charge.amount_refunded
                && amount_minor.is_none_or(|asked| asked == refund.amount)
        });
        return match (own, existing) {
            (true, Some(refund)) => {
                let (state, refund_id, refunded_minor) = refund_status(refund)?;
                Ok(Some(BillingInvoiceRefund {
                    state,
                    refund_id: Some(refund_id),
                    refunded_minor: Some(refunded_minor),
                    ..result
                }))
            }
            _ => Err(conflict(
                "This charge has a previous refund. Review it in billing.",
            )),
        };
    }

    let amount = amount_minor.unwrap_or(charge.amount);
    if amount <= 0 || amount > charge.amount {
        return Err(conflict(
            "The refund must be more than zero and at most the charge",
        ));
    }
    if !confirm {
        return Ok(Some(result));
    }
    // The transport reuses a key for retries within
    // this request. A later confirmation checks
    // refund state again and uses a fresh key, so it
    // can recover from a cached provider error.
    let refund_value = provider
        .client
        .request(
            HttpMethod::Post,
            "/v1/refunds",
            Some(&json!({
                "charge": charge.id,
                "amount": amount,
                "reason": "requested_by_customer",
                "metadata": { REFUND_MARK: "1" },
            })),
            None,
        )
        .await?;
    let refund: RefundWire =
        serde_json::from_value(refund_value).map_err(|_| BillingError::invalid_response())?;
    if refund.amount != amount {
        return Err(conflict("The refund amount needs review in billing"));
    }
    let (state, refund_id, refunded_minor) = refund_status(&refund)?;
    Ok(Some(BillingInvoiceRefund {
        state,
        refund_id: Some(refund_id),
        refunded_minor: Some(refunded_minor),
        ..result
    }))
}
