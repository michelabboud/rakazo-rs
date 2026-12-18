//! The billing status (BIL-10, S1–S15):
//! `billing/status`, `billing/refresh`, and the
//! `model_funding_access` read `me`/`bootstrap` use.
//! TS root: `apps/api/src/billing/billing.ts`
//! (`status`, `modelFundingAccess`) and
//! `apps/api/src/routes/account.ts` (`status`,
//! `refresh`).

use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use rakazo_contracts::billing::{
    ByokInterval, ByokTier, INVITED_TRIAL_WEEKS, TRIAL_DAYS, byok_tier_price_cents,
    byok_tier_terms, sandbox_size_hourly_cost_micros,
};
use rakazo_contracts::computers::ComputerSize;
use rakazo_contracts::billing::MEDIA_ALLOWANCE_CENTS;
use rakazo_db::billing::{
    AccountError, BillingAccount, TrialPlan, active_free_tier,
    billing_account_for_organization, byok_free_until as free_until_running, has_billing_access,
    has_model_access, media_balance, monthly_credit_usage, needs_billing_portal,
    organization_for_member, organization_owner_had_trial, seat_count, unexpired_credit_account,
};

use super::computer_usage::{sandbox_allowance, sandbox_displayed_hour_micros, sandbox_hours_left};
use super::terms::{byok_tier_offers, byok_trial_available, subscribed_byok_price};
use super::{BillingPg, ServiceError};

/// S13: the seat-plan price is cached for one hour.
const PRICE_CACHE_TTL: Duration = Duration::from_secs(3600);

fn iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn tier_from_text(text: &str) -> Option<ByokTier> {
    match text {
        "standard" => Some(ByokTier::Standard),
        "pro" => Some(ByokTier::Pro),
        "max" => Some(ByokTier::Max),
        "ultra" => Some(ByokTier::Ultra),
        _ => None,
    }
}

fn tier_text(tier: ByokTier) -> &'static str {
    match tier {
        ByokTier::Standard => "standard",
        ByokTier::Pro => "pro",
        ByokTier::Max => "max",
        ByokTier::Ultra => "ultra",
    }
}

/// Whether the provider runs the owner actions
/// (monthly-credit changes, own-key plan changes,
/// ending a trial): the Stripe and emulator
/// providers implement them; a seat-plan provider
/// does not (S4).
fn owner_actions_supported(service: &BillingPg) -> bool {
    service
        .provider()
        .is_some_and(|provider| matches!(provider.describe().id.as_str(), "stripe" | "billing-emulator"))
}

impl BillingPg {
    /// S1: resolve the actor's organization; no
    /// organization is FORBIDDEN.
    async fn resolve_organization(
        &self,
        actor: &rakazo_contracts::ids::Actor,
    ) -> Result<(String, bool), ServiceError> {
        let found = organization_for_member(
            self.pool(),
            actor.space_id.as_str(),
            actor.user_id.as_str(),
        )
        .await?;
        found.ok_or(AccountError::NotFound.into())
    }

    /// S1/S15: an owner's pending grants are applied
    /// (verified mail only); an error is only logged.
    async fn apply_grants_best_effort(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        organization_id: &str,
        is_owner: bool,
    ) {
        if !is_owner {
            return;
        }
        match self.verified_email(actor.user_id.as_str()).await {
            Ok(Some(email)) => {
                if let Err(error) =
                    rakazo_db::billing::apply_access_grants(self.pool(), organization_id, &email)
                        .await
                {
                    tracing::error!(%error, "access grant failed");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::error!(%error, "access grant failed"),
        }
    }

    async fn verified_email(&self, user_id: &str) -> Result<Option<String>, ServiceError> {
        let row = sqlx::query(
            r#"SELECT email, "emailVerified" FROM "user" WHERE id = $1"#,
        )
        .bind(user_id)
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let verified: Option<bool> = row.try_get("emailVerified")?;
        if verified != Some(true) {
            return Ok(None);
        }
        let email: String = row.try_get("email")?;
        Ok(Some(email.to_lowercase()))
    }

    /// S15: the lightweight funding read.
    pub async fn model_funding_access(
        &self,
        actor: &rakazo_contracts::ids::Actor,
    ) -> Result<Value, ServiceError> {
        if !self.model_credits() {
            return Ok(json!({
                "creditsAvailable": false,
                "creditPurchasesEnabled": false,
            }));
        }
        let (organization_id, is_owner) = self.resolve_organization(actor).await?;
        self.apply_grants_best_effort(actor, &organization_id, is_owner)
            .await;
        let credits = unexpired_credit_account(self.pool(), &organization_id, Utc::now()).await?;
        // TS: funding is "credits" unless own-key mode;
        // available is that funding, or any balance.
        let credits_available = credits.balance_micros > 0
            || credits.mode.as_deref() == Some("credits");
        Ok(json!({
            "creditsAvailable": credits_available,
            "creditPurchasesEnabled": self.managed_models_available(),
        }))
    }

    /// S13: the seat-plan price, cached one hour; an
    /// error reads as `null` (logged).
    async fn seat_price(&self) -> Value {
        if let Some((value, at)) = self
            .seat_price_cache()
            .lock()
            .expect("seat price cache")
            .clone()
            && at.elapsed() < PRICE_CACHE_TTL
        {
            return value;
        }
        let Some(provider) = self.provider() else {
            return Value::Null;
        };
        match provider.get_price().await {
            Ok(price) => {
                let value = json!({
                    "amount": price.amount,
                    "currency": price.currency,
                    "interval": match price.interval {
                        rakazo_adapters::billing::BillingInterval::Day => "day",
                        rakazo_adapters::billing::BillingInterval::Week => "week",
                        rakazo_adapters::billing::BillingInterval::Month => "month",
                        rakazo_adapters::billing::BillingInterval::Year => "year",
                    },
                    "intervalCount": price.interval_count,
                });
                *self.seat_price_cache().lock().expect("seat price cache") =
                    Some((value.clone(), Instant::now()));
                value
            }
            Err(error) => {
                tracing::error!(%error, "billing price lookup failed");
                Value::Null
            }
        }
    }

    /// S8: trial length — invited organizations get
    /// the longer trial (F9).
    pub(crate) async fn trial_days(&self, organization_id: &str) -> Result<i64, ServiceError> {
        if self.referrals().invited(organization_id).await? {
            Ok(INVITED_TRIAL_WEEKS * 7)
        } else {
            Ok(TRIAL_DAYS)
        }
    }

    /// The status value (S2–S13) once the organization
    /// is resolved and any referral code claimed.
    pub async fn status_value(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        organization_id: &str,
        is_owner: bool,
    ) -> Result<Value, ServiceError> {
        self.apply_grants_best_effort(actor, organization_id, is_owner)
            .await;
        let account = billing_account_for_organization(self.pool(), organization_id).await?;
        if self.model_credits() {
            return self.status_model_credits(organization_id, is_owner, account).await;
        }
        self.status_seat_plan(organization_id, is_owner, account).await
    }

    async fn status_seat_plan(
        &self,
        organization_id: &str,
        is_owner: bool,
        account: Option<BillingAccount>,
    ) -> Result<Value, ServiceError> {
        let status = account.as_ref().and_then(|row| row.status.as_deref());
        let days = self.trial_days(organization_id).await?;
        let had_trial = organization_owner_had_trial(
            self.pool(),
            organization_id,
            TrialPlan::Managed,
        )
        .await?;
        let price = self.seat_price().await;
        let seats = match account.as_ref().and_then(|row| row.seats) {
            Some(seats) => i64::from(seats),
            None => seat_count(self.pool(), organization_id).await?,
        };
        let mut out = json!({
            "access": has_billing_access(status),
            "canManage": is_owner,
            "trialAvailable": account.as_ref().is_none_or(|row| row.subscribed_at.is_none()) && !had_trial,
            "trialDays": days,
            "state": status.unwrap_or("none"),
            "price": price,
            "seats": seats,
            "trialEndsAt": account.as_ref().and_then(|row| row.trial_ends_at).map(iso),
            "currentPeriodEndsAt": account.as_ref().and_then(|row| row.current_period_ends_at).map(iso),
            "cancelAtPeriodEnd": account.as_ref().is_some_and(|row| row.cancel_at_period_end),
            "hasCustomer": account.is_some(),
        });
        if is_owner && owner_actions_supported(self) {
            out["canEndTrial"] = json!(true);
        }
        Ok(out)
    }

    async fn status_model_credits(
        &self,
        organization_id: &str,
        is_owner: bool,
        account: Option<BillingAccount>,
    ) -> Result<Value, ServiceError> {
        let now = Utc::now();
        let credits = unexpired_credit_account(self.pool(), organization_id, now).await?;
        let subscription_status = account.as_ref().and_then(|row| row.status.as_deref());
        let free_tiers: Vec<(ByokTier, DateTime<Utc>)> = credits
            .free_byok_tiers
            .iter()
            .filter_map(|held| tier_from_text(&held.tier).map(|tier| (tier, held.expires_at)))
            .collect();
        let free = active_free_tier(
            credits.mode.as_deref(),
            &free_tiers,
            subscription_status,
            now,
        );
        let free_access_until = free_until_running(credits.byok_free_until, now);
        let standard_monthly = byok_tier_terms(ByokTier::Standard).monthly_price_cents;
        let free_until = if credits.mode.as_deref() == Some("byok")
            && standard_monthly.is_some()
            && !has_billing_access(subscription_status)
            && !needs_billing_portal(subscription_status)
        {
            free_access_until
        } else {
            None
        };
        let access = has_model_access(
            credits.mode.as_deref(),
            credits.balance_micros,
            credits.byok_free_until,
            subscription_status,
            now,
        );
        let free_period_ended = !access
            && account.as_ref().is_none_or(|row| row.subscribed_at.is_none())
            && credits.byok_free_until.is_some()
            && free_access_until.is_none();
        let subscribed = subscribed_byok_price(account.as_ref());
        let tier = free
            .map(|(held, _)| held)
            .or_else(|| subscribed.as_ref().map(|price| price.tier))
            .unwrap_or(ByokTier::Standard);
        let sandbox = self.sandbox();
        let sized = sandbox.is_some_and(|provider| {
            rakazo_adapters::computer_providers::descriptor(provider.kind())
                .is_some_and(|definition| definition.capabilities.sized_usage == Some(true))
        });
        let hour_micros = sandbox.map(|provider| sandbox_displayed_hour_micros(provider.as_ref()));
        let offers = byok_tier_offers(sized, hour_micros);
        let allowance = match sandbox {
            Some(provider) => {
                sandbox_allowance(self.pool(), provider.as_ref(), organization_id, now).await?
            }
            None => None,
        };
        let media_left = match self.media() {
            Some(media)
                if (media.images && media.image_micros > 0 && media.image_micros <= MEDIA_ALLOWANCE_CENTS * 10_000)
                    || (media.video && media.video_micros > 0 && media.video_micros <= MEDIA_ALLOWANCE_CENTS * 10_000) =>
            {
                media_balance(self.pool(), organization_id, now, None).await?
            }
            _ => None,
        };
        let days = self.trial_days(organization_id).await?;
        let had_trial =
            organization_owner_had_trial(self.pool(), organization_id, TrialPlan::Byok).await?;
        let usage = monthly_credit_usage(self.pool(), organization_id, now).await?;
        let credit_amount = account.as_ref().and_then(|row| row.credit_amount_cents);
        let funding: Option<&str> = if credits.mode.as_deref() == Some("byok") {
            Some("byok")
        } else if credits.balance_micros > 0 || credits.mode.as_deref() == Some("credits") {
            Some("credits")
        } else {
            None
        };
        let byok_price_cents = match standard_monthly {
            None => Value::Null,
            Some(standard) => {
                let cents = if let Some((held, _)) = free {
                    byok_tier_price_cents(held, ByokInterval::Month)
                } else {
                    Some(subscribed.as_ref().map(|price| price.cents).unwrap_or(standard))
                };
                match cents {
                    Some(cents) => json!(cents),
                    None => Value::Null,
                }
            }
        };
        let mut out = json!({
            "access": access,
            "funding": funding,
            "balanceUsd": credits.balance_micros as f64 / 1_000_000.0,
            "monthlyAmountCents": credit_amount,
            "creditPurchasesEnabled": self.managed_models_available(),
            "byokPriceCents": byok_price_cents,
            "byokInterval": if free.is_some() {
                "month"
            } else {
                match subscribed.as_ref().map(|price| price.interval) {
                    Some(ByokInterval::Year) => "year",
                    _ => "month",
                }
            },
            "byokAnnualPriceCents": byok_tier_price_cents(tier, ByokInterval::Year),
            "byokTier": tier_text(tier),
            "byokFreeUntil": free_until.map(iso),
            "canManage": is_owner,
            "trialAvailable": standard_monthly.is_some()
                && byok_trial_available(
                    account.as_ref().and_then(|row| row.subscribed_at),
                    credits.byok_free_until,
                    had_trial,
                ),
            "trialDays": days,
            "state": subscription_status.unwrap_or("none"),
            "price": credit_amount.filter(|cents| *cents != 0).map(|cents| json!({
                "amount": cents,
                "currency": "usd",
                "interval": "month",
                "intervalCount": 1,
            })),
            "seats": 1,
            "trialEndsAt": account.as_ref().and_then(|row| row.trial_ends_at).map(iso),
            "currentPeriodEndsAt": account.as_ref().and_then(|row| row.current_period_ends_at).map(iso),
            "cancelAtPeriodEnd": account.as_ref().is_some_and(|row| row.cancel_at_period_end),
            "hasCustomer": account.is_some(),
            "computerHoursResetAt": allowance.as_ref().and_then(|plan| plan.resets_at).map(iso),
            "referral": self.referrals().status(organization_id, is_owner).await?
                .map(|referral| json!({ "url": referral.url, "rewards": referral.rewards })),
        });
        if free_period_ended {
            out["freePeriodEnded"] = json!(true);
        }
        if credits.mode.as_deref() == Some("credits")
            && credit_amount.is_some_and(|cents| cents != 0)
            && has_billing_access(subscription_status)
            && let Some(usage) = usage
        {
            out["planUsage"] = json!({
                "usedPercent": usage.used_percent,
                "resetsAt": iso(usage.resets_at),
                "extraUsd": usage.extra_micros as f64 / 1_000_000.0,
            });
        }
        if is_owner && owner_actions_supported(self) {
            out["canChangeMonthlyCredits"] = json!(true);
            out["canChangeByokPlan"] = json!(true);
            out["canRenewByokTrial"] = json!(true);
            out["canEndTrial"] = json!(true);
        }
        if !offers.is_empty() {
            out["byokTiers"] = Value::Array(offers);
        }
        out["computerHoursLeft"] = match &allowance {
            Some(plan) => {
                let shown_hour = if sized {
                    sandbox_size_hourly_cost_micros(ComputerSize::Standard)
                } else {
                    hour_micros.unwrap_or(rakazo_contracts::billing::SANDBOX_HOURLY_COST_MICROS)
                };
                json!(sandbox_hours_left(plan.limit_micros, plan.used_micros, shown_hour))
            }
            None => Value::Null,
        };
        if sized {
            out["standardComputerHours"] = json!(true);
        }
        if let Some(media) = media_left.filter(|balance| balance.limit_micros != 0) {
            out["media"] = json!({
                "leftCents": ((media.limit_micros - media.used_micros) / 10_000).max(0),
                "limitCents": media.limit_micros / 10_000,
            });
        }
        Ok(out)
    }
}

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};

use rakazo_contracts::ids::Actor;

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

/// The guarded status router (S1/S14).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/billing/status", post(status_h))
        .route("/rpc/billing/refresh", post(refresh_h))
        .with_state(state)
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: "INTERNAL",
        message: error.to_string(),
        status: 500,
    }
}

fn forbidden() -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: "Forbidden".to_owned(),
        status: 403,
    }
}

fn billing_disabled() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Billing is not enabled".to_owned(),
        status: 404,
    }
}

fn respond(result: Result<Value, RpcError>) -> Response {
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (
                status,
                Json(json!({ "code": err.code, "message": err.message, "status": err.status })),
            )
                .into_response()
        }
    }
}

/// S1: the actor's organization or FORBIDDEN.
async fn resolve(
    state: &BillingPg,
    actor: &Actor,
) -> Result<(String, bool), RpcError> {
    let found = organization_for_member(
        state.pool(),
        actor.space_id.as_str(),
        actor.user_id.as_str(),
    )
    .await
    .map_err(|error| internal(ServiceError::from(error)))?;
    found.ok_or_else(forbidden)
}

#[derive(Deserialize, Default)]
struct StatusInput {
    #[serde(rename = "referralCode", default)]
    referral_code: Option<String>,
}

async fn status_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            if !state.enabled() {
                return Err(billing_disabled());
            }
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed: StatusInput = serde_json::from_value(input).map_err(|_| {
                bad_request(
                    "billing.status input is invalid: referralCode must be 1 to 64 characters",
                )
            })?;
            if let Some(code) = &parsed.referral_code
                && (code.is_empty() || code.chars().count() > 64)
            {
                return Err(bad_request(
                    "billing.status input is invalid: referralCode must be 1 to 64 characters",
                ));
            }
            let (organization_id, is_owner) = resolve(&state, &actor).await?;
            // S1: a code is claimed first; an error there
            // fails the call.
            if let Some(code) = &parsed.referral_code
                && is_owner
            {
                state
                    .referrals()
                    .claim(&organization_id, code, actor.user_id.as_str())
                    .await
                    .map_err(internal)?;
            }
            state
                .status_value(&actor, &organization_id, is_owner)
                .await
                .map_err(internal)
        }
        .await,
    )
}

/// S14: sync, then the status.
async fn refresh_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            if !state.enabled() {
                return Err(billing_disabled());
            }
            let actor = require_actor(&actor)?;
            let (organization_id, is_owner) = resolve(&state, &actor).await?;
            state
                .sync_for_actor(&actor)
                .await
                .map_err(internal)?;
            state
                .status_value(&actor, &organization_id, is_owner)
                .await
                .map_err(internal)
        }
        .await,
    )
}
