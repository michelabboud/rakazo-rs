//! `billing refund <email> [<invoice>] [--full]
//! [--confirm]` (BIL-20, R1–R8, N1–N7): preview or
//! send the refund of one paid invoice, keeping the
//! share that paid for credits already used unless
//! `--full`, under the checkout lease, with audit
//! events. TS source:
//! `apps/api/src/cli/admin/billing-commands.ts`
//! (`refundBilling`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Map, Value, json};

use rakazo_adapters::billing::{BillingError, BillingInvoiceRefund, BillingRefundState};
use rakazo_db::audit_events::AuditTarget;
use rakazo_db::billing::invoice_credits::{InvoiceCredits, invoice_credits, refund_plan};
use rakazo_db::billing::owned_billing_accounts;

use crate::billing_pg::BillingPg;

use super::cancel::{billing_accounts, operator_event};
use super::caps::usd_cents;
use super::{AdminContext, AdminError, AdminOutcome, AdminResult};

impl From<rakazo_db::billing::AccountError> for AdminError {
    fn from(error: rakazo_db::billing::AccountError) -> Self {
        AdminError::Other(error.to_string())
    }
}

const SUPPORT_REFUSAL: &str = "The billing provider does not support invoice refunds";

fn provider_error(ctx: &AdminContext, error: BillingError) -> AdminError {
    match error {
        BillingError::Unsupported => AdminError::Refused(SUPPORT_REFUSAL.to_owned()),
        other => AdminError::Other(ctx.redact(&other.to_string())),
    }
}

fn state_name(state: BillingRefundState) -> &'static str {
    match state {
        BillingRefundState::Refundable => "refundable",
        BillingRefundState::Pending => "pending",
        BillingRefundState::Succeeded => "succeeded",
    }
}

fn money(minor: i64, currency: &str) -> String {
    if currency == "usd" {
        usd_cents(minor)
    } else {
        format!("{minor} minor units of {}", currency.to_uppercase())
    }
}

/// TS `usd(micros)`: rounded to cents, sign before `$`.
fn usd_micros(micros: i64) -> String {
    let cents = (micros.unsigned_abs() + 5_000) / 10_000;
    let sign = if micros < 0 { "-" } else { "" };
    format!("${sign}{}.{:02}", cents / 100, cents % 100)
}

fn dollars(micros: i64) -> Value {
    json!(micros as f64 / 1_000_000.0)
}

fn credit_lines(credits: &InvoiceCredits) -> Vec<String> {
    let mut lines = vec![format!(
        "Credits: {} from this invoice, {} of them used, balance {}.",
        usd_micros(credits.from_invoice_micros),
        usd_micros(credits.used_micros),
        usd_micros(credits.balance_micros)
    )];
    if !credits.by_model.is_empty() {
        lines.push("Spent since it was paid:".to_owned());
        for (model, micros) in &credits.by_model {
            lines.push(format!("  {model} {}", usd_micros(*micros)));
        }
    }
    lines
}

#[derive(Clone)]
struct Planned {
    credits: Option<InvoiceCredits>,
    plan: Option<rakazo_db::billing::invoice_credits::RefundPlan>,
}

async fn plan_refund(
    ctx: &AdminContext,
    organization_id: &str,
    refund: &BillingInvoiceRefund,
    full: bool,
) -> Result<Planned, AdminError> {
    let credits = invoice_credits(
        &ctx.pool,
        organization_id,
        &refund.credit_purchase_id,
        &refund.created_at,
    )
    .await
    .map_err(AdminError::from)?;
    let plan = match refund_plan(credits.as_ref(), refund.amount_minor, full) {
        Ok(plan) => Some(plan),
        Err(message) => return Err(AdminError::Refused(message)),
    };
    Ok(Planned { credits, plan })
}

/// `billing refund <email> [<invoice>] [--full] [--confirm]`.
pub async fn run(
    ctx: &AdminContext,
    address: &str,
    invoice: Option<&str>,
    full: bool,
    confirm: bool,
) -> Result<AdminOutcome, AdminError> {
    let mut conn = ctx
        .pool
        .acquire()
        .await
        .map_err(|error| ctx.other(&error))?;
    let (provider, accounts, user_id) = billing_accounts(ctx, &mut conn, address).await?;

    let mut matches: Vec<(rakazo_db::billing::BillingAccount, BillingInvoiceRefund)> = Vec::new();
    for account in &accounts {
        match provider
            .refund_invoice(
                account.customer_id.clone(),
                invoice.map(str::to_owned),
                false,
                None,
            )
            .await
        {
            Ok(Some(refund)) => matches.push((account.clone(), refund)),
            Ok(None) => {}
            Err(error) => return Err(provider_error(ctx, error)),
        }
    }
    if invoice.is_none() && matches.len() > 1 {
        return Err(AdminError::Refused(format!(
            "Choose an invoice: {}",
            matches
                .iter()
                .map(|(_, refund)| refund
                    .invoice_number
                    .clone()
                    .unwrap_or_else(|| refund.invoice_id.clone()))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let Some((account, found)) = matches.into_iter().next() else {
        return Err(AdminError::Refused(
            if invoice.is_some() {
                "No single paid invoice matches that number or id for this account"
            } else {
                "This account has no paid invoices"
            }
            .to_owned(),
        ));
    };
    let organization_id = account.organization_id.clone();
    let customer_id = account.customer_id.clone();
    let mut refund = found;
    let refundable = refund.state == BillingRefundState::Refundable;
    let mut planned: Option<Planned> = if refundable {
        Some(plan_refund(ctx, &organization_id, &refund, full).await?)
    } else {
        None
    };

    if confirm {
        let attempted = Arc::new(AtomicBool::new(false));
        let invoice_ref = invoice.map(str::to_owned);
        let work_pool = ctx.pool.clone();
        let work_provider = Arc::clone(&provider);
        let work_user = user_id.clone();
        let work_org = organization_id.clone();
        let work_customer = customer_id.clone();
        let work_attempted = Arc::clone(&attempted);
        let work_refund = refund.clone();
        let planned_shared = Arc::new(std::sync::Mutex::new(planned.clone()));
        let planned_for_work = Arc::clone(&planned_shared);
        let result = rakazo_db::billing::checkout_lease::with_checkout_lease(
            &ctx.pool,
            &organization_id,
            Default::default(),
            move |_under| {
                let pool = work_pool.clone();
                let provider = Arc::clone(&work_provider);
                let user_id = work_user.clone();
                let organization_id = work_org.clone();
                let customer_id = work_customer.clone();
                let attempted = Arc::clone(&work_attempted);
                let invoice_ref = invoice_ref.clone();
                let source_refund = work_refund.clone();
                let planned_shared = Arc::clone(&planned_for_work);
                async move {
                    let owned = owned_billing_accounts(&pool, &user_id).await?;
                    if !owned.iter().any(|item| {
                        item.organization_id == organization_id && item.customer_id == customer_id
                    }) {
                        return Err(AdminError::Refused(
                            "The billing account changed. Preview the refund again.".to_owned(),
                        ));
                    }
                    // Read again under the lease, so credits
                    // used since the preview are kept too. A
                    // refund the preview already found is
                    // reported as it is, never planned again.
                    if source_refund.state == BillingRefundState::Refundable {
                        let credits = invoice_credits(
                            &pool,
                            &organization_id,
                            &source_refund.credit_purchase_id,
                            &source_refund.created_at,
                        )
                        .await?;
                        let plan = refund_plan(credits.as_ref(), source_refund.amount_minor, full)
                            .map_err(AdminError::Refused)?;
                        *planned_shared.lock().expect("planned lock") = Some(Planned {
                            credits,
                            plan: Some(plan),
                        });
                    }
                    let planned_now = planned_shared.lock().expect("planned lock").clone();
                    let mut requested =
                        operator_event("billing.invoice.refund_requested", &organization_id);
                    requested.target = Some(
                        AuditTarget::new("invoice")
                            .with_id(Some(source_refund.invoice_id.as_str())),
                    );
                    if let Some(plan) = planned_now.as_ref().and_then(|p| p.plan) {
                        requested.metadata = Map::from_iter([
                            ("refundMinor".to_owned(), json!(plan.refund_minor)),
                            ("keptMinor".to_owned(), json!(plan.kept_minor)),
                        ]);
                    }
                    rakazo_db::audit_events::record(&pool, &requested).await;
                    attempted.store(true, Ordering::SeqCst);
                    // With --full, an earlier partial refund is a conflict, not the refund asked for.
                    let amount = planned_now
                        .as_ref()
                        .and_then(|p| p.plan)
                        .map(|plan| plan.refund_minor)
                        .or_else(|| full.then_some(source_refund.amount_minor));
                    let result = provider
                        .refund_invoice(customer_id, invoice_ref, true, amount)
                        .await
                        .map_err(|error| match error {
                            BillingError::Unsupported => {
                                AdminError::Refused(SUPPORT_REFUSAL.to_owned())
                            }
                            other => AdminError::Other(other.to_string()),
                        })?;
                    let Some(result) = result else {
                        return Err(AdminError::Refused(
                            "The refund could not be confirmed. Preview the refund again."
                                .to_owned(),
                        ));
                    };
                    if result.state == BillingRefundState::Refundable {
                        return Err(AdminError::Refused(
                            "The refund could not be confirmed. Preview the refund again."
                                .to_owned(),
                        ));
                    }
                    let mut done =
                        operator_event("billing.invoice.refund_result", &organization_id);
                    done.target =
                        Some(AuditTarget::new("invoice").with_id(Some(result.invoice_id.as_str())));
                    done.metadata = Map::from_iter([
                        (
                            "refundId".to_owned(),
                            result.refund_id.clone().map_or(Value::Null, |id| json!(id)),
                        ),
                        ("status".to_owned(), json!(state_name(result.state))),
                        (
                            "amountMinor".to_owned(),
                            result.refunded_minor.map_or(Value::Null, |v| json!(v)),
                        ),
                        ("currency".to_owned(), json!(result.currency)),
                    ]);
                    rakazo_db::audit_events::record(&pool, &done).await;
                    Ok(result)
                }
            },
            |_discarded| async move { Ok::<(), AdminError>(()) },
        )
        .await;
        // An error after sending the request may still
        // leave a refund at the provider.
        if attempted.load(Ordering::SeqCst) {
            let billing = BillingPg::new(
                ctx.pool.clone(),
                Some(Arc::clone(&provider)),
                ctx.api_url.clone().unwrap_or_default(),
            );
            if let Err(error) = billing.sync(&customer_id).await {
                tracing::warn!(error = %error, "sync operator invoice refund failed");
            }
            if let Err(error) = billing.report_partner_sales(&customer_id).await {
                tracing::warn!(error = %error, "sync refunded partner sale failed");
            }
        }
        refund = result?;
        planned = planned_shared.lock().expect("planned lock").clone();
    }

    let after: Option<InvoiceCredits> = if refund.state == BillingRefundState::Refundable {
        planned.as_ref().and_then(|p| p.credits.clone())
    } else {
        match invoice_credits(
            &ctx.pool,
            &organization_id,
            &refund.credit_purchase_id,
            &refund.created_at,
        )
        .await
        {
            Ok(credits) => credits,
            Err(error) => {
                tracing::warn!(error = %error, "read refund credit summary failed");
                None
            }
        }
    };
    // TS bestEffort: a failed read is `undefined`, no
    // subscription at all is `null` (renews stays false).
    let renews: Option<bool> =
        match provider.get_customer_subscription(customer_id.clone()).await {
            Ok(plan) => Some(
                plan.is_some_and(|plan| {
                    plan.status != rakazo_adapters::billing::BillingSubscriptionStatus::Canceled
                        && !plan.cancel_at_period_end
                }),
            ),
            Err(error) => {
                tracing::warn!(error = %error, "read refund subscription failed");
                None
            }
        };
    let reference = refund
        .invoice_number
        .clone()
        .unwrap_or_else(|| refund.invoice_id.clone());
    let mut lines = vec![format!(
        "Invoice {reference} ({}) for organization {organization_id}, {}, dated {}.",
        refund.invoice_id,
        money(refund.amount_minor, &refund.currency),
        refund.created_at.chars().take(10).collect::<String>()
    )];
    if refund.state == BillingRefundState::Refundable
        && let Some(credits) = &after
    {
        lines.extend(credit_lines(credits));
    }
    let plan_numbers = planned.as_ref().and_then(|p| p.plan);
    if refund.state == BillingRefundState::Refundable
        && let Some(plan) = plan_numbers
    {
        if plan.kept_minor > 0 {
            lines.push(format!(
                "Refund {} and keep {} for the credits used.",
                money(plan.refund_minor, &refund.currency),
                money(plan.kept_minor, &refund.currency)
            ));
        } else {
            lines.push(format!(
                "Refund the full {}.",
                money(plan.refund_minor, &refund.currency)
            ));
        }
        if let Some(balance_after) = plan.balance_after {
            lines.push(format!(
                "The balance after the refund is {}.",
                usd_micros(balance_after)
            ));
        }
        lines.push(format!(
            "Add {}{}--confirm to refund it{}.",
            if invoice.is_some() {
                String::new()
            } else {
                format!("{reference} ")
            },
            if full { "--full " } else { "" },
            if plan.kept_minor > 0 {
                ", or --full to refund the whole charge"
            } else {
                ""
            }
        ));
    } else {
        lines.push(format!(
            "Refund of {} {}.",
            money(
                refund.refunded_minor.unwrap_or(refund.amount_minor),
                &refund.currency
            ),
            state_name(refund.state)
        ));
        if let Some(credits) = &after {
            lines.push(format!("Balance {}.", usd_micros(credits.balance_micros)));
        }
    }
    if renews == Some(true) {
        lines.push("The subscription still renews. Stop it with billing cancel.".to_owned());
    }
    if renews.is_none() {
        lines.push("Could not read the subscription. Check whether it still renews.".to_owned());
    }

    let mut json = json!({
        "organizationId": organization_id,
        "invoiceId": refund.invoice_id,
        "invoiceNumber": refund.invoice_number,
        "createdAt": refund.created_at,
        "creditPurchaseId": refund.credit_purchase_id,
        "amountMinor": refund.amount_minor,
        "currency": refund.currency,
        "state": state_name(refund.state),
        "refundId": refund.refund_id,
        "refundedMinor": refund.refunded_minor,
        "credits": after.as_ref().map(|credits| json!({
            "fromInvoice": dollars(credits.from_invoice_micros),
            "used": dollars(credits.used_micros),
            "balance": dollars(credits.balance_micros),
            "byModel": credits.by_model.iter().map(|(model, micros)| json!({ "model": model, "usd": dollars(*micros) })).collect::<Vec<_>>(),
        })),
        "subscriptionRenews": renews,
    });
    if let Some(plan) = plan_numbers {
        if let Some(balance_after) = plan.balance_after {
            json["balanceAfterRefund"] = dollars(balance_after);
        }
        json["refundMinor"] = json!(plan.refund_minor);
        json["keptMinor"] = json!(plan.kept_minor);
    }
    Ok(AdminOutcome {
        result: AdminResult {
            text: lines.join("\n"),
            json,
        },
        then_error: None,
    })
}
