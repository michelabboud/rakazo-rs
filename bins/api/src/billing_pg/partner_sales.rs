//! Partner sales (BIL-9, P1–P6): report the founding
//! organization's own-key plan payments to the partner
//! program and withdraw those later refunded or lost
//! to a dispute, even once the organization is gone.
//! Reporting a sale is best effort; withdrawing is not
//! (P6 fails the call so the event redelivers). TS
//! source: `apps/api/src/billing/partner-sales.ts`.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

use rakazo_adapters::billing::partner_program::{
    PartnerProgram, PartnerSale, RefundOutcome,
};
use rakazo_adapters::billing::{BillingError, BillingPlanPayment, BillingProvider};
use rakazo_db::billing::{
    OpenSale, claim_sale_report, insert_sale, insert_withdrawn_sales, mark_sale_refunded,
    open_sales, partner_founder, unclaim_sale_report,
};

use super::{ServiceError, ServiceResult};

/// How long after reporting a sale the program may
/// still be creating its earnings.
const EARNINGS_SETTLE_MS: i64 = 86_400_000;

/// The partner-sales reporter over one pool, provider,
/// and optional program.
pub struct PartnerSales {
    pool: PgPool,
    provider: Option<Arc<dyn BillingProvider>>,
    program: Option<Arc<dyn PartnerProgram>>,
}

impl PartnerSales {
    pub fn new(
        pool: PgPool,
        provider: Option<Arc<dyn BillingProvider>>,
        program: Option<Arc<dyn PartnerProgram>>,
    ) -> Self {
        PartnerSales {
            pool,
            provider,
            program,
        }
    }

    /// P1–P6: `organization_id` is `None` when the
    /// customer's organization was deleted.
    pub async fn report(
        &self,
        customer_id: &str,
        organization_id: Option<&str>,
    ) -> ServiceResult<()> {
        let (Some(program), Some(provider)) = (&self.program, &self.provider) else {
            return Ok(());
        };
        let founder = match organization_id {
            Some(org) => partner_founder(&self.pool, org).await?,
            None => None,
        };
        let founder_since: Option<DateTime<Utc>> = match (founder.as_deref(), organization_id) {
            (Some(_), Some(org)) => {
                let row = sqlx::query(
                    r#"SELECT "createdAt" FROM organization WHERE id = $1"#,
                )
                .bind(org)
                .fetch_optional(&self.pool)
                .await?;
                match row {
                    Some(row) => {
                        let created: chrono::NaiveDateTime = row.try_get("createdAt")?;
                        Some(created.and_utc())
                    }
                    None => None,
                }
            }
            _ => None,
        };
        let open = open_sales(&self.pool, customer_id).await?;
        let since = [founder_since]
            .into_iter()
            .flatten()
            .chain(open.iter().map(|sale| sale.invoice_created_at))
            .min();
        let Some(since) = since else {
            return Ok(());
        };
        let payments: Vec<BillingPlanPayment> =
            match provider.list_plan_payments(customer_id.to_owned(), since).await {
                Ok(payments) => payments,
                // A deleted billing customer takes no
                // more payments or refunds (P2); a
                // provider without the capability is
                // likewise done (TS gates on its presence).
                Err(BillingError::CustomerNotFound | BillingError::Unsupported) => {
                    return Ok(())
                }
                Err(error) => return Err(ServiceError::from(error)),
            };
        let open_invoices: HashMap<&str, &OpenSale> = open
            .iter()
            .map(|sale| (sale.invoice_id.as_str(), sale))
            .collect();

        // P4: withdrawals first, each on its own, so no
        // failing report can hold one back.
        let mut failed: Vec<ServiceError> = Vec::new();
        if founder.is_some() {
            // P3: a reversed payment with no sale may be
            // about to be reported by another event;
            // recording it as withdrawn stops that
            // report from sending it.
            let unrecorded: Vec<(String, DateTime<Utc>)> = payments
                .iter()
                .filter(|payment| {
                    payment.reversed && !open_invoices.contains_key(payment.invoice_id.as_str())
                })
                .map(|payment| (payment.invoice_id.clone(), payment.created_at))
                .collect();
            if !unrecorded.is_empty() {
                insert_withdrawn_sales(&self.pool, customer_id, &unrecorded).await?;
            }
        }
        for payment in &payments {
            let Some(sale) = open_invoices.get(payment.invoice_id.as_str()) else {
                continue;
            };
            if !payment.reversed {
                continue;
            }
            match self.withdraw_one(program, payment, sale).await {
                Ok(()) => {}
                Err(error) => failed.push(error),
            }
        }
        // P5: report new sales for a founder's
        // organization, best effort per sale.
        if let Some(founder_user_id) = &founder {
            self.report_sales(customer_id, founder_user_id, program, &payments, &open)
                .await;
        }
        // P6: any withdrawal failure fails the call.
        if failed.is_empty() {
            Ok(())
        } else {
            Err(ServiceError::Message(
                "Partner program withdrawals failed; retry the event".to_owned(),
            ))
        }
    }

    async fn withdraw_one(
        &self,
        program: &Arc<dyn PartnerProgram>,
        payment: &BillingPlanPayment,
        sale: &OpenSale,
    ) -> ServiceResult<()> {
        let outcome = program.refund_sale(payment.invoice_id.clone()).await?;
        if outcome == RefundOutcome::NotFound {
            // The earnings may still appear, so the sale
            // stays open and every later event looks
            // again; only the first day retries the
            // event itself.
            let anchor = sale.reported_at.unwrap_or(sale.created_at);
            if Utc::now().signed_duration_since(anchor).num_milliseconds() < EARNINGS_SETTLE_MS {
                return Err(ServiceError::Message(format!(
                    "Partner earnings for {} are not created yet",
                    payment.invoice_id
                )));
            }
            tracing::warn!(
                billing_invoice_id = %payment.invoice_id,
                "partner earnings to withdraw not found yet"
            );
            return Ok(());
        }
        if outcome == RefundOutcome::AlreadyPaid {
            tracing::error!(
                billing_invoice_id = %payment.invoice_id,
                "partner commission was paid out before its refund; recover it"
            );
        }
        mark_sale_refunded(&self.pool, &payment.invoice_id).await?;
        Ok(())
    }

    async fn report_sales(
        &self,
        customer_id: &str,
        founder_user_id: &str,
        program: &Arc<dyn PartnerProgram>,
        payments: &[BillingPlanPayment],
        recorded: &[OpenSale],
    ) {
        let recorded: HashMap<&str, &OpenSale> = recorded
            .iter()
            .map(|sale| (sale.invoice_id.as_str(), sale))
            .collect();
        for payment in payments {
            // A withdrawn sale's invoice stays reversed,
            // so it is never reported again.
            if payment.reversed || payment.amount_cents <= 0 {
                continue;
            }
            if recorded
                .get(payment.invoice_id.as_str())
                .is_some_and(|sale| sale.reported_at.is_some())
            {
                continue;
            }
            if let Err(error) = self
                .report_one(
                    customer_id,
                    founder_user_id,
                    program,
                    payment,
                )
                .await
            {
                tracing::warn!(
                    billing_invoice_id = %payment.invoice_id,
                    %error,
                    "partner program sale failed"
                );
            }
        }
    }

    async fn report_one(
        &self,
        customer_id: &str,
        founder_user_id: &str,
        program: &Arc<dyn PartnerProgram>,
        payment: &BillingPlanPayment,
    ) -> ServiceResult<()> {
        insert_sale(
            &self.pool,
            customer_id,
            &payment.invoice_id,
            payment.created_at,
        )
        .await?;
        // Marked sent before sending, and only while
        // not refunded: a refund that comes after then
        // always finds it to withdraw, and one that
        // came first stops the send.
        if !claim_sale_report(&self.pool, &payment.invoice_id).await? {
            return Ok(());
        }
        // The program records each invoice once, so
        // sending it again is harmless.
        let sent = program
            .track_sale(PartnerSale {
                customer_id: founder_user_id.to_owned(),
                invoice_id: payment.invoice_id.clone(),
                amount_cents: payment.amount_cents,
                currency: payment.currency.clone(),
            })
            .await;
        if let Err(error) = sent {
            // Sent again by the next event; a refund
            // meanwhile still finds it open to withdraw.
            unclaim_sale_report(&self.pool, &payment.invoice_id).await?;
            return Err(ServiceError::from(error));
        }
        Ok(())
    }
}
