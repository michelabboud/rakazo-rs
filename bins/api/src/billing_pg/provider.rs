//! Provider selection at startup (BIL-9, U1–U4): Stripe
//! when configured, else the emulator locally, else
//! billing off — plus the deployment-settings upsert.
//! TS sources: `stripe-billing.ts`
//! (`stripeBillingConfigFromEnv`), `apps/api/src/app.ts`
//! (emulator guard + upsert), `apps/api/src/env.ts`.

use std::sync::Arc;

use sqlx::PgPool;

use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::billing::partner_program::DubPartnerProgram;
use rakazo_adapters::billing::{BillingProvider, StripeBillingConfig, StripeBillingProvider};

use super::BillingPg;

/// The billing-relevant environment, read once at
/// startup (`BillingProviderEnv::from_process`) or
/// handed in by tests.
#[derive(Clone, Debug, Default)]
pub struct BillingProviderEnv {
    pub stripe_secret_key: Option<String>,
    pub stripe_webhook_secret: Option<String>,
    pub stripe_price_id: Option<String>,
    pub dub_api_key: Option<String>,
    /// `BILLING_EMULATOR=true` outside production
    /// (env.ts folds the NODE_ENV check in).
    pub billing_emulator: bool,
    pub api_host: String,
}

impl BillingProviderEnv {
    pub fn from_process() -> Self {
        let trimmed = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        BillingProviderEnv {
            stripe_secret_key: trimmed("STRIPE_SECRET_KEY"),
            stripe_webhook_secret: trimmed("STRIPE_WEBHOOK_SECRET"),
            stripe_price_id: trimmed("STRIPE_PRICE_ID"),
            dub_api_key: trimmed("DUB_API_KEY"),
            billing_emulator: std::env::var("BILLING_EMULATOR").as_deref() == Ok("true")
                && std::env::var("NODE_ENV").as_deref() != Ok("production"),
            api_host: std::env::var("API_HOST").unwrap_or_else(|_| "127.0.0.1".to_owned()),
        }
    }
}

/// Which provider billing runs (U1/U2/U3).
#[derive(Debug)]
pub enum ProviderSelection {
    Stripe(StripeBillingConfig),
    Emulator,
    Off,
}

fn trimmed(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// U1/U2: Stripe when any of its settings is present
/// (key and webhook secret then required, price
/// optional); else the emulator when asked, loopback
/// only; else off.
pub fn select_provider(env: &BillingProviderEnv) -> Result<ProviderSelection, String> {
    let secret = trimmed(&env.stripe_secret_key);
    let webhook = trimmed(&env.stripe_webhook_secret);
    let price = trimmed(&env.stripe_price_id);
    if secret.is_some() || webhook.is_some() || price.is_some() {
        let mut missing: Vec<&str> = Vec::new();
        if secret.is_none() {
            missing.push("STRIPE_SECRET_KEY");
        }
        if webhook.is_none() {
            missing.push("STRIPE_WEBHOOK_SECRET");
        }
        if !missing.is_empty() {
            return Err(format!(
                "Stripe billing is partially configured; set {}",
                missing.join(", ")
            ));
        }
        return Ok(ProviderSelection::Stripe(StripeBillingConfig {
            secret_key: secret.expect("checked above"),
            webhook_secret: webhook.expect("checked above"),
            price_id: price,
            api_base: None,
            transport: None,
            sleep: None,
            now: None,
        }));
    }
    if env.billing_emulator {
        if !is_localhost_or_loopback_ip(&env.api_host) {
            return Err("BILLING_EMULATOR requires API_HOST to be a loopback host".to_owned());
        }
        return Ok(ProviderSelection::Emulator);
    }
    Ok(ProviderSelection::Off)
}

impl ProviderSelection {
    /// The provider instance for this selection (U3:
    /// `None` when off).
    pub fn provider_arc(self) -> Option<Arc<dyn BillingProvider>> {
        match self {
            ProviderSelection::Stripe(config) => {
                Some(Arc::new(StripeBillingProvider::new(config)))
            }
            ProviderSelection::Emulator => Some(Arc::new(BillingEmulator::new(
                BillingEmulatorOptions {
                    model_credits: true,
                    ..BillingEmulatorOptions::default()
                },
            ))),
            ProviderSelection::Off => None,
        }
    }
}

/// U4 + construction: build the service for `env` and
/// upsert `deployment_settings` with the provider's
/// model-credit capability (false when off). The
/// partner program joins when `DUB_API_KEY` is set.
pub async fn build_billing_pg(
    pool: PgPool,
    env: &BillingProviderEnv,
    web_origin: String,
) -> Result<BillingPg, String> {
    let provider = select_provider(env)?.provider_arc();
    let mut service = BillingPg::new(pool.clone(), provider, web_origin);
    if let Some(key) = trimmed(&env.dub_api_key) {
        service = service.with_partner_program(Arc::new(DubPartnerProgram::new(key)));
    }
    rakazo_db::billing::upsert_deployment_settings(&pool, service.model_credits())
        .await
        .map_err(|error| error.to_string())?;
    Ok(service)
}

/// The synchronous startup build `app.rs` uses: select
/// from the process environment (a partial Stripe
/// configuration or a non-loopback emulator host stops
/// the start, U1/U2), install the partner program when
/// `DUB_API_KEY` is set, and upsert the deployment
/// settings (U4) when a runtime is present.
pub fn build_from_process(
    pool: PgPool,
    web_origin: String,
    resolver: Option<crate::auth_guard::ActorResolver>,
) -> BillingPg {
    let env = BillingProviderEnv::from_process();
    let selection =
        select_provider(&env).unwrap_or_else(|message| panic!("{message}"));
    let mut service = BillingPg::new(pool.clone(), selection.provider_arc(), web_origin);
    if let Some(resolver) = resolver {
        service = service.with_actor_resolver(resolver);
    }
    service = service.with_admin_emails(crate::rpc_bots2::pg_admin_emails());
    let codes_spec = std::env::var("CREDIT_CODES").unwrap_or_default();
    let codes = super::credit_codes::parse_credit_codes(&codes_spec)
        .unwrap_or_else(|message| panic!("{message}"));
    service = service.with_credit_codes(codes);
    // BIL-5: the deployment key plan limits opens
    // sign-ins with; without it every sign-in reads as
    // unreadable and is left out (L3).
    if let Ok(secret_key) = std::env::var("BETTER_AUTH_SECRET")
        && !secret_key.trim().is_empty()
    {
        service = service.with_secret_key(secret_key);
    }
    // BIL-10: the deployment's sandbox provider prices
    // computer hours; an unportable or unconfigured
    // kind leaves the allowance unpriced (no sandbox).
    if let Some(kind) = std::env::var("SANDBOX_PROVIDER")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        && let Ok(provider) =
            rakazo_adapters::computer_providers::create(&kind, &Default::default())
    {
        service = service.with_sandbox(Arc::new(
            super::computer_usage::CreatedSandboxPricing(provider),
        ));
    }
    if let Some(key) = trimmed(&env.dub_api_key) {
        service = service.with_partner_program(Arc::new(DubPartnerProgram::new(key)));
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let upsert_pool = pool.clone();
        let enabled = service.model_credits();
        handle.spawn(async move {
            if let Err(error) =
                rakazo_db::billing::upsert_deployment_settings(&upsert_pool, enabled).await
            {
                tracing::error!(%error, "deployment settings upsert failed");
            }
        });
    }
    service
}

/// `build_billing_pg` over the process environment.
pub async fn build_billing_pg_from_process(
    pool: PgPool,
    web_origin: String,
) -> Result<BillingPg, String> {
    build_billing_pg(pool, &BillingProviderEnv::from_process(), web_origin).await
}

/// `localhost`, 127.0.0.0/8, or `::1` (contracts
/// `isLocalhostOrLoopbackIp`; the rule is copied from
/// `rakazo-adapters`' mailer, as the plan directs).
pub fn is_localhost_or_loopback_ip(hostname: &str) -> bool {
    let host = hostname.trim().to_lowercase();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host);
    if host == "localhost" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return ip.octets()[0] == 127;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        return ip.is_loopback();
    }
    false
}
