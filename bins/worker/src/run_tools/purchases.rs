//! The purchase tools (BIL-17 B2): `request_purchase`
//! (an effect; the wallet owner approves in the
//! wallet, so no approval card) and `purchase_status`
//! (read-only). Both are offered only when the run's
//! user has a connected wallet of the configured
//! provider. The input schemas stay permissive here
//! so the service's own validation (B1) produces the
//! model-visible error texts; the executor's schema
//! gate would otherwise answer first with its own
//! wording. Card numbers and tokens never appear in
//! a result: the view carries only the safe summary.

use std::sync::{Arc, OnceLock};

use serde_json::json;
use sqlx::PgConnection;

use rakazo_core::payment_wallet::WalletProvider;
use rakazo_db::purchases::{PurchaseRun, PurchaseService};
use rakazo_db::secrets::SecretStore;

use super::context::RunToolContext;
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{ToolCall, ToolError, ToolReply};

const REQUEST_DESCRIPTION: &str = "Buy something with the user's wallet. The user approves every purchase in their wallet app; you are woken when they decide. The card or pay token can only be used on merchantUrl.";
const STATUS_DESCRIPTION: &str =
    "Get a purchase's status, and once approved the card details to type with browser_act fill_card.";

static PROVIDER: OnceLock<Option<Arc<dyn WalletProvider>>> = OnceLock::new();
static SECRETS: OnceLock<Arc<SecretStore>> = OnceLock::new();

pub(crate) fn provider() -> Option<Arc<dyn WalletProvider>> {
    PROVIDER
        .get_or_init(rakazo_adapters::payment_wallet::provider_from_env)
        .clone()
}

pub(crate) fn secrets() -> Arc<SecretStore> {
    SECRETS
        .get_or_init(|| {
            Arc::new(
                SecretStore::from_process_env()
                    .unwrap_or_else(|_| SecretStore::with_key(String::new())),
            )
        })
        .clone()
}

/// The purchase service for one tool call.
pub fn service_for(ctx: &RunToolContext) -> PurchaseService {
    PurchaseService::new(
        ctx.deps.pool.clone(),
        secrets(),
        provider(),
        ctx.deps.queue.clone(),
        ctx.deps.ring.clone(),
    )
}

/// The B2 offer fact: the run's user has a connected
/// wallet of the configured provider.
pub async fn offer_connected(conn: &mut PgConnection, user_id: &str) -> Result<bool, sqlx::Error> {
    let Some(provider) = rakazo_adapters::payment_wallet::provider_from_env() else {
        return Ok(false);
    };
    let connected: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT 1 FROM payment_wallets
                         WHERE "userId" = $1 AND provider = $2 AND status = 'connected')"#,
    )
    .bind(user_id)
    .bind(provider.id())
    .fetch_one(&mut *conn)
    .await?;
    Ok(connected)
}

fn run_of(ctx: &RunToolContext) -> PurchaseRun {
    PurchaseRun {
        space_id: ctx.run.space_id.clone(),
        user_id: ctx.run.user_id.clone(),
        bot_id: ctx.run.bot_id.clone(),
        thread_id: ctx.run.thread_id.clone(),
    }
}

fn tool_error(error: rakazo_db::purchases::PurchaseError) -> ToolError {
    use rakazo_db::purchases::PurchaseError;
    match error {
        PurchaseError::Db(_) => ToolError::Storage,
        PurchaseError::SecretUnavailable => ToolError::Storage,
        PurchaseError::ProviderFailed(kind) => ToolError::Failed(kind.to_owned()),
        PurchaseError::Internal(message) => ToolError::Failed(message),
    }
}

async fn request_handler(
    ctx: std::sync::Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    let service = service_for(&ctx);
    let answer = service
        .request_purchase(&run_of(&ctx), &call.effect_key, &call.args)
        .await
        .map_err(tool_error)?;
    Ok(ToolReply::new(answer.into_value()))
}

async fn status_handler(
    ctx: std::sync::Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    let service = service_for(&ctx);
    let answer = service
        .purchase_status(&run_of(&ctx), &call.args)
        .await
        .map_err(tool_error)?;
    Ok(ToolReply::new(answer.into_value()))
}

fn offer(ctx: &RunToolContext) -> Offer {
    if ctx.payment_wallet_connected {
        Offer::Offered
    } else {
        Offer::Hidden
    }
}

/// Register both purchase tools.
pub fn register(registrar: &mut ToolRegistrar, _deps: &super::context::ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "request_purchase",
            REQUEST_DESCRIPTION,
            Arc::new(|ctx, call| Box::pin(request_handler(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "merchantName": {},
                "merchantUrl": { "description": "HTTPS checkout page." },
                "merchantAccountId": {
                    "description": "When the page snapshot says the checkout accepts a pay token."
                },
                "amount": {
                    "description": "Total in the currency's minor unit, such as cents."
                },
                "currency": {
                    "description": "Three-letter code, such as usd."
                },
                "reason": {
                    "description": "What is being bought and why, at least 100 characters. The user sees this when approving."
                }
            },
            "required": ["merchantName", "merchantUrl", "amount", "currency", "reason"],
        });
        spec.offer = Arc::new(offer);
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::read_only(
            "purchase_status",
            STATUS_DESCRIPTION,
            Arc::new(|ctx, call| Box::pin(status_handler(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "id": { "description": "Purchase id." }
            },
            "required": ["id"],
        });
        spec.offer = Arc::new(offer);
        spec
    });
}
