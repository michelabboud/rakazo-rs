//! Subscription sync (BIL-9, S1–S10): pull purchases
//! and the provider snapshot into the stored account,
//! settle referrals, flip funding modes, end own-key
//! plans beside monthly credits, and reconcile seats.
//! TS source: `apps/api/src/billing/billing.ts`
//! (`pull`, `sync`, `reconcileSeats`) with the reporting
//! halves behind the `BillingEvents` hook (S8).

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

use rakazo_adapters::billing::stripe_reads::map_stripe_subscription_status;
use rakazo_adapters::billing::{
    BillingProvider, BillingSubscriptionSnapshot, BillingSubscriptionStatus,
};
use std::sync::Arc;

use rakazo_contracts::billing::{
    BillingCancellationReason, ByokInterval, ByokTier, byok_tier_terms,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::billing::{
    AccountError, CreditPurchase, begin_snapshot, needs_billing_portal,
    organization_for_member, organization_owner_id, seat_count, sync_credit_purchases,
    write_snapshot,
};

use super::events::{
    CancellationFeedbackEvent, CreditsConnectedEvent, PlanChangedEvent, PlanStartedEvent,
    PlanTerms, TrialOutcome,
};
use super::partner_sales::PartnerSales;
use super::{BillingPg, ServiceError, ServiceResult};

/// The stored account fields `pull` reasons over.
#[derive(Clone, Debug)]
struct PreviousAccount {
    organization_id: String,
    customer_id: String,
    subscription_id: Option<String>,
    status: Option<String>,
    seats: Option<i32>,
    credit_amount_cents: Option<i32>,
    byok_price_cents: Option<i32>,
    trial_ends_at: Option<DateTime<Utc>>,
    paid_at: Option<DateTime<Utc>>,
    cancellation_reason: Option<String>,
    cancellation_comment: Option<String>,
}

fn optional_utc(
    row: &sqlx::postgres::PgRow,
    column: &str,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let value: Option<chrono::NaiveDateTime> = row.try_get(column)?;
    Ok(value.map(|value| value.and_utc()))
}

fn previous_from_row(row: &sqlx::postgres::PgRow) -> Result<PreviousAccount, sqlx::Error> {
    Ok(PreviousAccount {
        organization_id: row.try_get("organizationId")?,
        customer_id: row.try_get("customerId")?,
        subscription_id: row.try_get("subscriptionId")?,
        status: row.try_get("status")?,
        seats: row.try_get("seats")?,
        credit_amount_cents: row.try_get("creditAmountCents")?,
        byok_price_cents: row.try_get("byokPriceCents")?,
        trial_ends_at: optional_utc(row, "trialEndsAt")?,
        paid_at: optional_utc(row, "paidAt")?,
        cancellation_reason: row.try_get("cancellationReason")?,
        cancellation_comment: row.try_get("cancellationComment")?,
    })
}

const PREVIOUS_COLUMNS: &str = r#""organizationId", "customerId", "subscriptionId",
    status, seats, "creditAmountCents", "byokPriceCents", "trialEndsAt",
    "paidAt", "cancellationReason", "cancellationComment""#;

async fn previous_by_customer(
    pool: &PgPool,
    customer_id: &str,
) -> ServiceResult<Option<PreviousAccount>> {
    let sql = format!(
        "SELECT {PREVIOUS_COLUMNS} FROM billing_accounts WHERE \"customerId\" = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(customer_id)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(previous_from_row).transpose().map_err(ServiceError::from)
}

async fn previous_by_organization(
    pool: &PgPool,
    organization_id: &str,
) -> ServiceResult<Option<PreviousAccount>> {
    let sql = format!(
        "SELECT {PREVIOUS_COLUMNS} FROM billing_accounts WHERE \"organizationId\" = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(organization_id)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(previous_from_row).transpose().map_err(ServiceError::from)
}

/// S4: whether this sync records a subscription
/// starting (TS `subscriptionStarted`).
fn subscription_started(
    previous: &PreviousAccount,
    live: &BillingSubscriptionSnapshot,
) -> bool {
    live.status.grants_access()
        && (live.subscription_id != previous.subscription_id.clone().unwrap_or_default()
            || previous.status.as_deref() == Some("incomplete"))
}

/// The trial outcome this sync reports (TS
/// `trialOutcome`).
fn trial_outcome(
    previous: &PreviousAccount,
    live: &BillingSubscriptionSnapshot,
) -> Option<TrialOutcome> {
    let unpaid_trial = previous.trial_ends_at.is_some() && previous.paid_at.is_none();
    if unpaid_trial && needs_billing_portal(previous.status.as_deref()) {
        return live.paid_at.map(|_| TrialOutcome::Recovered);
    }
    let was_trialing = previous.status.as_deref() == Some("trialing")
        || (unpaid_trial && previous.status.as_deref() == Some("active"));
    if !was_trialing {
        return None;
    }
    if live.paid_at.is_some() {
        return Some(TrialOutcome::Paid);
    }
    if matches!(live.status, BillingSubscriptionStatus::Trialing | BillingSubscriptionStatus::Active) {
        return None;
    }
    if needs_billing_portal(Some(live.status.as_str()))
        || live.status == BillingSubscriptionStatus::Incomplete
    {
        Some(TrialOutcome::PaymentFailed)
    } else {
        Some(TrialOutcome::Cancelled)
    }
}

/// What the live plan bills, as reporting names it (TS
/// `planTerms`).
fn plan_terms(live: &BillingSubscriptionSnapshot) -> Option<PlanTerms> {
    if live.credit_amount_cents.is_some_and(|cents| cents != 0) {
        return Some(PlanTerms {
            credits: true,
            tier: None,
            interval: ByokInterval::Month,
            amount_cents: live.credit_amount_cents.unwrap_or_default(),
        });
    }
    if live.byok_plan == Some(true)
        && live.byok_price_cents.is_some_and(|cents| cents != 0)
    {
        return Some(PlanTerms {
            credits: false,
            tier: Some(live.byok_tier.unwrap_or(ByokTier::Standard)),
            interval: live.byok_interval.unwrap_or(ByokInterval::Month),
            amount_cents: live.byok_price_cents.unwrap_or_default(),
        });
    }
    None
}

fn reason_text(reason: BillingCancellationReason) -> &'static str {
    match reason {
        BillingCancellationReason::TooExpensive => "too_expensive",
        BillingCancellationReason::MissingFeatures => "missing_features",
        BillingCancellationReason::SwitchedService => "switched_service",
        BillingCancellationReason::Unused => "unused",
        BillingCancellationReason::CustomerService => "customer_service",
        BillingCancellationReason::TooComplex => "too_complex",
        BillingCancellationReason::LowQuality => "low_quality",
        BillingCancellationReason::Other => "other",
    }
}

impl BillingPg {
    fn require_provider(&self) -> ServiceResult<&Arc<dyn BillingProvider>> {
        self.provider().ok_or_else(|| {
            ServiceError::Account(AccountError::Message(
                "Billing is not enabled".to_owned(),
            ))
        })
    }

    /// S10 (events): pull, then reconcile seats; both
    /// errors returned so the delivery retries.
    pub async fn sync(&self, customer_id: &str) -> ServiceResult<()> {
        self.pull(customer_id).await?;
        self.reconcile_seats_by_customer(customer_id).await
    }

    /// S3–S7: purchases, snapshot, events, referral
    /// settle, funding flips.
    pub async fn pull(&self, customer_id: &str) -> ServiceResult<()> {
        let provider = self.require_provider()?;
        // S1/S2: purchases first, only with model
        // credits and a stored account.
        if self.model_credits()
            && let Some(previous) = previous_by_customer(self.pool(), customer_id).await?
        {
                let purchases = provider
                    .list_credit_purchases(customer_id.to_owned())
                    .await?;
                let purchases: Vec<CreditPurchase> = purchases
                    .into_iter()
                    .map(|purchase| CreditPurchase {
                        id: purchase.id,
                        amount_cents: purchase.amount_cents,
                        disputed_cents: purchase.disputed_cents,
                        expires_at: purchase.expires_at.map(Some),
                    })
                    .collect();
                let added = sync_credit_purchases(
                    self.pool(),
                    &previous.organization_id,
                    purchases,
                )
                .await?;
                let funded = r#""balanceMicros" > 0"#;
                let first = sqlx::query(sqlx::AssertSqlSafe(format!(
                    r#"UPDATE model_credit_accounts
                          SET mode = 'credits', "pendingCreditCheckout" = false,
                              "updatedAt" = clock_timestamp()
                        WHERE "organizationId" = $1 AND {funded} AND mode IS NULL"#
                )))
                .bind(&previous.organization_id)
                .execute(self.pool())
                .await?;
                if added {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        r#"UPDATE model_credit_accounts
                              SET mode = 'credits', "pendingCreditCheckout" = false,
                                  "updatedAt" = clock_timestamp()
                            WHERE "organizationId" = $1 AND {funded}
                              AND "pendingCreditCheckout""#
                    )))
                    .bind(&previous.organization_id)
                    .execute(self.pool())
                    .await?;
                }
                if first.rows_affected() > 0 {
                    self.report_credits_connected(&previous.organization_id).await;
                }
        }

        let previous = previous_by_customer(self.pool(), customer_id).await?;
        let started_at = begin_snapshot(self.pool()).await?;
        let snapshot = provider
            .get_customer_subscription(customer_id.to_owned())
            .await?;
        let written =
            write_snapshot(self.pool(), customer_id, started_at, snapshot.as_ref()).await?;
        let Some(previous) = previous else {
            tracing::warn!(billing_customer_id = customer_id, "billing sync for unknown customer");
            return Ok(());
        };
        if !written {
            tracing::warn!(billing_customer_id = customer_id, "billing sync for unknown customer");
            return Ok(());
        }
        if let Some(live) = &snapshot {
            self.report_cancellation(&previous, live).await;
            self.report_plan_change(&previous, live).await;
            if subscription_started(&previous, live) {
                let event = PlanStartedEvent {
                    organization_id: previous.organization_id.clone(),
                    customer_id: customer_id.to_owned(),
                    live: live.clone(),
                };
                self.events.plan_started(event).await;
            }
            if live.status.grants_access() {
                self.referrals()
                    .settle(&previous.organization_id, live.card_fingerprint.as_deref())
                    .await;
            }
        }
        if !self.model_credits() {
            return Ok(());
        }
        let Some(live) = &snapshot else {
            return Ok(());
        };
        // S6: a newly paid own-key plan becomes the
        // funding, only while this snapshot is stored.
        if live.byok_plan == Some(true)
            && live.status.grants_access()
            && live.subscription_id
                != previous.subscription_id.clone().unwrap_or_default()
        {
            sqlx::query(
                r#"UPDATE model_credit_accounts
                      SET mode = 'byok', "pendingCreditCheckout" = false,
                          "updatedAt" = clock_timestamp()
                    WHERE "organizationId" = $1
                      AND EXISTS (SELECT 1 FROM billing_accounts b
                                   WHERE b."organizationId" = $1
                                     AND b."subscriptionId" = $2)"#,
            )
            .bind(&previous.organization_id)
            .bind(&live.subscription_id)
            .execute(self.pool())
            .await?;
        }
        // S7: monthly credits (or a priceless own-key
        // tier) end own-key plans.
        let standard_priceless = byok_tier_terms(ByokTier::Standard)
            .monthly_price_cents
            .is_none();
        if live.status.grants_access()
            && (live.credit_amount_cents.is_some_and(|cents| cents != 0)
                || (standard_priceless
                    && live.byok_plan == Some(true)
                    && !live.cancel_at_period_end))
        {
            provider.end_byok_plans(customer_id.to_owned()).await?;
        }
        Ok(())
    }

    /// S8: cancellation feedback the provider newly
    /// reports. Errors (including the owner lookup) are
    /// logged, never raised.
    async fn report_cancellation(
        &self,
        previous: &PreviousAccount,
        live: &BillingSubscriptionSnapshot,
    ) {
        let reason = live.cancellation_reason;
        let comment = live.cancellation_comment.as_deref();
        if reason.is_none() && comment.is_none() {
            return;
        }
        if reason.map(reason_text) == previous.cancellation_reason.as_deref()
            && comment == previous.cancellation_comment.as_deref()
        {
            return;
        }
        let owner = match organization_owner_id(self.pool(), &previous.organization_id).await {
            Ok(owner) => owner,
            Err(error) => {
                tracing::warn!(%error, "billing analytics failed");
                return;
            }
        };
        let Some(_owner) = owner else {
            return;
        };
        self.events
            .cancellation_feedback(CancellationFeedbackEvent {
                organization_id: previous.organization_id.clone(),
                customer_id: previous.customer_id.clone(),
                reason,
                commented: comment.is_some(),
            })
            .await;
    }

    /// S8: a start, a trial outcome, or a first payment
    /// landing. Errors are logged, never raised.
    async fn report_plan_change(
        &self,
        previous: &PreviousAccount,
        live: &BillingSubscriptionSnapshot,
    ) {
        let same = live.subscription_id
            == previous.subscription_id.clone().unwrap_or_default();
        let started = subscription_started(previous, live);
        let outcome = if same {
            trial_outcome(previous, live)
        } else {
            None
        };
        let first_paid_at = if previous.paid_at.is_none() {
            live.paid_at
        } else {
            None
        };
        let Some(terms) = plan_terms(live) else {
            return;
        };
        if !started && outcome.is_none() && first_paid_at.is_none() {
            return;
        }
        let owner = match organization_owner_id(self.pool(), &previous.organization_id).await {
            Ok(owner) => owner,
            Err(error) => {
                tracing::warn!(%error, "billing analytics failed");
                return;
            }
        };
        let Some(owner) = owner else {
            return;
        };
        let first_payment_at = if first_paid_at.is_some() {
            match self.require_provider() {
                Ok(provider) => provider
                    .first_payment_at(live.subscription_id.clone())
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "first subscription payment date failed");
                        None
                    }),
                Err(_) => None,
            }
        } else {
            None
        };
        self.events
            .plan_changed(PlanChangedEvent {
                organization_id: previous.organization_id.clone(),
                customer_id: previous.customer_id.clone(),
                owner_user_id: owner,
                terms,
                live: live.clone(),
                started,
                outcome,
                first_paid_at,
                first_payment_at,
            })
            .await;
    }

    /// S2/S8: the model's connected outcome — the owner
    /// whose latest try was choosing credits with none
    /// on the account, taken once.
    async fn report_credits_connected(&self, organization_id: &str) {
        let waiting = sqlx::query(
            r#"SELECT id, "pendingCreditsConnect"
                 FROM "user"
                WHERE "pendingCreditsConnect" IS NOT NULL
                  AND id IN (SELECT "userId" FROM "member"
                              WHERE "organizationId" = $1 AND role LIKE '%owner%')
                ORDER BY "createdAt" ASC, id ASC
                LIMIT 1"#,
        )
        .bind(organization_id)
        .fetch_optional(self.pool())
        .await;
        let waiting = match waiting {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "credits connect analytics failed");
                return;
            }
        };
        let (user_id, attempt): (String, Option<String>) =
            match (waiting.try_get("id"), waiting.try_get("pendingCreditsConnect")) {
                (Ok(user_id), Ok(attempt)) => (user_id, attempt),
                _ => return,
            };
        let Some(attempt) = attempt else {
            return;
        };
        let taken = sqlx::query(
            r#"UPDATE "user"
                  SET "pendingCreditsConnect" = NULL, "updatedAt" = clock_timestamp()
                WHERE id = $1 AND "pendingCreditsConnect" = $2"#,
        )
        .bind(&user_id)
        .bind(&attempt)
        .execute(self.pool())
        .await;
        if matches!(taken, Ok(ref updated) if updated.rows_affected() == 1) {
            self.events
                .credits_connected(CreditsConnectedEvent {
                    organization_id: organization_id.to_owned(),
                    user_id,
                    attempt,
                })
                .await;
        }
    }

    /// S9/S10: bill the member count to a seat plan that
    /// stores another (holding subscriptions without a
    /// credit amount or own-key price only), then pull
    /// again so the stored snapshot follows.
    pub async fn sync_seats(&self, organization_id: &str) -> ServiceResult<()> {
        let Some(account) = previous_by_organization(self.pool(), organization_id).await? else {
            return Ok(());
        };
        self.reconcile_seats_account(&account).await
    }

    async fn reconcile_seats_by_customer(&self, customer_id: &str) -> ServiceResult<()> {
        let Some(account) = previous_by_customer(self.pool(), customer_id).await? else {
            return Ok(());
        };
        self.reconcile_seats_account(&account).await
    }

    async fn reconcile_seats_account(&self, account: &PreviousAccount) -> ServiceResult<()> {
        let Some(status) = account.status.as_deref() else {
            return Ok(());
        };
        if !map_stripe_subscription_status(status).holds() {
            return Ok(());
        }
        if account.credit_amount_cents.is_some_and(|cents| cents != 0)
            || account.byok_price_cents.is_some_and(|cents| cents != 0)
        {
            return Ok(());
        }
        let seats = seat_count(self.pool(), &account.organization_id).await?;
        if account.seats == i32::try_from(seats).ok() {
            return Ok(());
        }
        let provider = self.require_provider()?;
        provider
            .update_seats(account.customer_id.clone(), seats)
            .await?;
        self.pull(&account.customer_id).await
    }

    /// S10: sync the actor's organization (W5's return
    /// page). No account stored: nothing happens.
    pub async fn sync_for_actor(&self, actor: &Actor) -> ServiceResult<()> {
        let (organization_id, _is_owner) = organization_for_member(
            self.pool(),
            actor.space_id.as_str(),
            actor.user_id.as_str(),
        )
        .await?
        .ok_or(AccountError::NotFound)?;
        let customer_id: Option<String> = sqlx::query_scalar(
            r#"SELECT "customerId" FROM billing_accounts WHERE "organizationId" = $1"#,
        )
        .bind(&organization_id)
        .fetch_optional(self.pool())
        .await?;
        if let Some(customer_id) = customer_id {
            self.sync(&customer_id).await?;
        }
        Ok(())
    }

    /// P1–P7 entry (W4): reconcile partner sales for
    /// the customer.
    pub async fn report_partner_sales(&self, customer_id: &str) -> ServiceResult<()> {
        let organization_id: Option<String> = sqlx::query_scalar(
            r#"SELECT "organizationId" FROM billing_accounts WHERE "customerId" = $1"#,
        )
        .bind(customer_id)
        .fetch_optional(self.pool())
        .await?;
        let sales = PartnerSales::new(self.pool().clone(), self.provider.clone(), self.partner.clone());
        sales.report(customer_id, organization_id.as_deref()).await
    }
}
