//! Referrals (BIL-9, F1–F9): invitation codes, the
//! claim, and settling the reward when the invited
//! organization subscribes. TS source:
//! `apps/api/src/billing/referrals.ts`. Storage lives in
//! `rakazo-db`'s billing referrals module.

use std::sync::Arc;

use sqlx::PgPool;

use rakazo_adapters::billing::BillingProvider;
use rakazo_contracts::billing::{ByokTier, byok_tier_terms};
use rakazo_db::billing::{
    FREE_MONTH_DAYS, CreditPurchase, decide_referral_outcome, extend_free_period_reward,
    has_billing_access, insert_referral, mark_referral_rewarded, needs_billing_portal,
    reconcile_credit_purchase, referral_code_for, referral_code_owner, referral_for_settle,
};

use super::ServiceResult;

/// What `status` answers (TS `BillingStatus["referral"]`).
#[derive(Clone, Debug, PartialEq)]
pub struct ReferralStatus {
    pub url: String,
    pub rewards: i64,
}

/// The referral service over one pool and provider.
#[derive(Clone)]
pub struct Referrals {
    pool: PgPool,
    provider: Option<Arc<dyn BillingProvider>>,
    web_origin: String,
}

impl Referrals {
    pub fn new(pool: PgPool, provider: Option<Arc<dyn BillingProvider>>) -> Self {
        Referrals {
            pool,
            provider,
            web_origin: String::new(),
        }
    }

    pub fn with_web_origin(mut self, web_origin: String) -> Self {
        self.web_origin = web_origin;
        self
    }

    /// F1: the reward — the standard tier's monthly
    /// price — when referrals are on: the tier is priced
    /// and the provider can grant account credit.
    pub fn reward_cents(&self) -> Option<i64> {
        self.provider.as_ref()?;
        byok_tier_terms(ByokTier::Standard).monthly_price_cents
    }

    pub fn enabled(&self) -> bool {
        self.reward_cents().is_some()
    }

    /// F1/F3: the referrer's status link for owners;
    /// `None` when off or the caller is not an owner.
    pub async fn status(
        &self,
        organization_id: &str,
        is_owner: bool,
    ) -> ServiceResult<Option<ReferralStatus>> {
        if !self.enabled() || !is_owner {
            return Ok(None);
        }
        let code = referral_code_for(&self.pool, organization_id).await?;
        let rewards: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM referrals
                WHERE "referrerOrganizationId" = $1 AND "rewardedAt" IS NOT NULL"#,
        )
        .bind(organization_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(Some(ReferralStatus {
            url: format!("{}/sign-up?ref={code}", self.web_origin),
            rewards,
        }))
    }

    /// F9: whether the organization was invited and has
    /// not subscribed yet (its trial is longer).
    pub async fn invited(&self, organization_id: &str) -> ServiceResult<bool> {
        if !self.enabled() {
            return Ok(false);
        }
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM referrals
                WHERE "organizationId" = $1 AND outcome IS NULL"#,
        )
        .bind(organization_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(count > 0)
    }

    /// F3: claim a code — only before the organization's
    /// first subscription, never for one's own code, and
    /// never when the caller also belongs to the
    /// referrer organization. The row is written once.
    pub async fn claim(
        &self,
        organization_id: &str,
        code: &str,
        user_id: &str,
    ) -> ServiceResult<()> {
        if !self.enabled() {
            return Ok(());
        }
        let Some(referrer) = referral_code_owner(&self.pool, code).await? else {
            return Ok(());
        };
        if referrer == organization_id {
            return Ok(());
        }
        let subscribed: Option<Option<chrono::NaiveDateTime>> = sqlx::query_scalar(
            r#"SELECT "subscribedAt" FROM billing_accounts WHERE "organizationId" = $1"#,
        )
        .bind(organization_id)
        .fetch_optional(&self.pool)
        .await?;
        if subscribed.flatten().is_some() {
            return Ok(());
        }
        let self_member: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM "member"
                WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&referrer)
        .bind(user_id)
        .fetch_one(&self.pool)
        .await?;
        if self_member > 0 {
            return Ok(());
        }
        insert_referral(&self.pool, organization_id, &referrer).await?;
        Ok(())
    }

    /// F8: settling never fails the sync; the error is
    /// logged and the next sync finishes it.
    pub async fn settle(&self, organization_id: &str, card_fingerprint: Option<&str>) {
        if let Err(error) = self.settle_inner(organization_id, card_fingerprint).await {
            tracing::error!(organization_id, %error, "referral reward failed");
        }
    }

    async fn settle_inner(
        &self,
        organization_id: &str,
        card_fingerprint: Option<&str>,
    ) -> ServiceResult<()> {
        let Some(reward_cents) = self.reward_cents() else {
            return Ok(());
        };
        let Some(fingerprint) = card_fingerprint else {
            return Ok(());
        };
        let Some(referral) = referral_for_settle(&self.pool, organization_id).await? else {
            return Ok(());
        };
        if referral.rewarded_at.is_some() {
            return Ok(());
        }
        let outcome = match &referral.outcome {
            Some(outcome) => outcome.clone(),
            None => {
                // F4: read the referrer's current card
                // and choose by their funding state.
                let referrer_card = match (&referral.referrer_customer_id, &self.provider) {
                    (Some(customer_id), Some(provider)) => provider
                        .get_customer_subscription(customer_id.clone())
                        .await?
                        .and_then(|snapshot| snapshot.card_fingerprint),
                    _ => None,
                };
                let chosen = if referrer_card.as_deref() == Some(fingerprint) {
                    "declined"
                } else if referral.referrer_mode.as_deref() == Some("credits") {
                    // Monthly credit invoices turn what
                    // is paid into credits, so a balance
                    // buys nothing.
                    "credits"
                } else if referral.referrer_customer_id.is_some()
                    && (has_billing_access(referral.referrer_status.as_deref())
                        || needs_billing_portal(referral.referrer_status.as_deref()))
                {
                    // A plan that owes a payment takes it
                    // off a later invoice: free days would
                    // restore access beside the unpaid one.
                    "balance"
                } else {
                    "free_period"
                };
                decide_referral_outcome(
                    &self.pool,
                    organization_id,
                    chosen,
                    fingerprint,
                )
                .await?
            }
        };
        let reference_id = format!("referral_{organization_id}");
        match outcome.as_str() {
            "free_period" => {
                extend_free_period_reward(
                    &self.pool,
                    organization_id,
                    &referral.referrer_organization_id,
                    FREE_MONTH_DAYS,
                )
                .await?;
            }
            "credits" => {
                reconcile_credit_purchase(
                    &self.pool,
                    &referral.referrer_organization_id,
                    CreditPurchase {
                        id: reference_id,
                        amount_cents: reward_cents,
                        disputed_cents: None,
                        expires_at: None,
                    },
                    chrono::Utc::now(),
                    None,
                )
                .await?;
                mark_referral_rewarded(&self.pool, organization_id).await?;
            }
            "balance" => {
                if let (Some(customer_id), Some(provider)) =
                    (&referral.referrer_customer_id, &self.provider)
                {
                    provider
                        .grant_balance_credit(
                            customer_id.clone(),
                            reward_cents,
                            reference_id,
                        )
                        .await?;
                    mark_referral_rewarded(&self.pool, organization_id).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
