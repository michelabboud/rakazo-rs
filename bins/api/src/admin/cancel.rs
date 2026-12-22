//! `billing cancel <email> [<organization-id>]
//! [--confirm]` (BIL-20, X1–X4): preview the
//! subscription of one owned organization, or with
//! `--confirm` end its subscriptions and expire its
//! open checkouts immediately. TS source:
//! `apps/api/src/cli/admin/billing-commands.ts`.

use serde_json::json;

use rakazo_adapters::billing::BillingProvider;
use rakazo_db::audit_events::{AuditActor, AuditEvent};
use rakazo_db::billing::owned_billing_accounts;

use crate::billing_pg::BillingPg;

use super::account;
use super::{AdminContext, AdminError, AdminOutcome, AdminResult};

/// The accounts a billing command may act on (the TS
/// `billingAccounts`): provider first, then the
/// single account for the email, then owned
/// organizations, each refusal verbatim.
pub(crate) async fn billing_accounts(
    ctx: &AdminContext,
    conn: &mut sqlx::PgConnection,
    address: &str,
) -> Result<
    (
        std::sync::Arc<dyn BillingProvider>,
        Vec<rakazo_db::billing::BillingAccount>,
        String,
    ),
    AdminError,
> {
    let provider = ctx
        .billing_provider
        .clone()
        .ok_or_else(|| AdminError::Refused("Billing is not configured".to_owned()))?;
    let (user_id, _stored_email) = account::by_email(ctx, conn, address).await?;
    let accounts = owned_billing_accounts(&ctx.pool, &user_id)
        .await
        .map_err(|error| ctx.other(&error))?;
    if accounts.is_empty() {
        return Err(AdminError::Refused(
            "This account owns no billing organizations".to_owned(),
        ));
    }
    Ok((provider, accounts, user_id))
}

pub(crate) fn operator_event(action: &str, organization_id: &str) -> AuditEvent {
    let mut event = AuditEvent::new(action, AuditActor::system(Some("operator")));
    event.organization_id = Some(organization_id.to_owned());
    event
}

/// `billing cancel <email> [<organization-id>] [--confirm]`.
pub async fn run(
    ctx: &AdminContext,
    address: &str,
    organization_id: Option<&str>,
    confirm: bool,
) -> Result<AdminOutcome, AdminError> {
    let mut conn = ctx
        .pool
        .acquire()
        .await
        .map_err(|error| ctx.other(&error))?;
    let (provider, accounts, _user_id) = billing_accounts(ctx, &mut conn, address).await?;
    let account = match organization_id {
        Some(wanted) => accounts
            .iter()
            .find(|account| account.organization_id == wanted),
        None if accounts.len() == 1 => accounts.first(),
        None => None,
    };
    let Some(account) = account else {
        return Err(AdminError::Refused(match organization_id {
            Some(_) => "This account does not own that billing organization".to_owned(),
            None => format!(
                "Choose an organization ID: {}",
                accounts
                    .iter()
                    .map(|account| account.organization_id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }));
    };
    let organization_id = account.organization_id.clone();
    let customer_id = account.customer_id.clone();
    if !confirm {
        let plan = provider
            .get_customer_subscription(customer_id)
            .await
            .map_err(|error| ctx.other(&error))?;
        let status = plan.as_ref().map(|plan| plan.status.as_str());
        return Ok(AdminOutcome {
            result: AdminResult {
                text: format!(
                    "Organization {organization_id}. Subscription status: {}. Add --confirm to end subscriptions and expire open checkouts immediately.",
                    status.unwrap_or("none")
                ),
                json: json!({
                    "organizationId": organization_id,
                    "subscriptionStatus": status,
                    "cancelAtPeriodEnd": plan.is_some_and(|plan| plan.cancel_at_period_end),
                    "confirmed": false,
                }),
            },
            then_error: None,
        });
    }
    rakazo_db::audit_events::record(
        &ctx.pool,
        &operator_event("billing.subscriptions.cancel_requested", &organization_id),
    )
    .await;
    let billing = BillingPg::new(
        ctx.pool.clone(),
        Some(provider),
        ctx.api_url.clone().unwrap_or_default(),
    );
    billing
        .cancel_organization_subscriptions(&organization_id, Some(&customer_id))
        .await
        .map_err(|error| AdminError::Other(ctx.redact(&error.to_string())))?;
    rakazo_db::audit_events::record(
        &ctx.pool,
        &operator_event("billing.subscriptions.canceled", &organization_id),
    )
    .await;
    Ok(AdminOutcome {
        result: AdminResult {
            text: "Subscriptions ended and open checkouts expired.".to_owned(),
            json: json!({ "organizationId": organization_id, "confirmed": true }),
        },
        then_error: None,
    })
}
