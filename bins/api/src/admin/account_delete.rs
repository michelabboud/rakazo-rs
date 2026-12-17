//! `account delete` (ACC-25, K1–K5): resolve the
//! account by email, refuse when it solely owns an
//! organization with full members, preview without
//! `--confirm`, and with it delete through the
//! account-deletion service as the operator. TS
//! source: `apps/api/src/cli/admin/account-delete.ts`.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::account_deletion::{
    AccountDeletion, AccountDeletionDeps, BillingCancel,
    DeletedBy, DeleteAccountFailure, LocalFiles, PgBillingCancel, StandingCalendarConnections,
};
use crate::billing_pg::provider::{BillingProviderEnv, select_provider};
use crate::billing_pg::BillingPg;
use crate::rpc_computer2::{
    ComputerSupervisor, HttpComputerSupervisor, PreviewImage, SupervisorCall, SupervisorError,
};

use super::account;
use super::{AdminContext, AdminError, AdminOutcome, AdminResult};

/// The command (K1–K5) over production dependencies.
pub async fn run(
    ctx: &AdminContext,
    email: &str,
    confirm: bool,
) -> Result<AdminOutcome, AdminError> {
    // Resolve and guard first (K1, C4): the preview
    // path needs neither billing nor a supervisor.
    let mut conn = ctx.pool.acquire().await.map_err(|error| ctx.other(&error))?;
    let (user_id, stored_email) = account::by_email(ctx, &mut conn, email).await?;
    rakazo_db::account_deletion::assert_no_owned_organization_with_members(&mut conn, &user_id)
        .await
        .map_err(|error| match error {
            rakazo_db::account_deletion::AccountDeletionError::OwnedOrganizationHasMembers => {
                AdminError::Refused(
                    "Remove the other members of your organization before deleting your account"
                        .to_owned(),
                )
            }
            rakazo_db::account_deletion::AccountDeletionError::Database(inner) => {
                ctx.other(&inner)
            }
            other => AdminError::Other(ctx.redact(&other.to_string())),
        })?;
    if !confirm {
        return Ok(AdminOutcome {
            result: AdminResult {
                text: format!(
                    "Add --confirm to permanently delete the account for {stored_email} ({user_id})."
                ),
                json: serde_json::json!({ "userId": user_id, "deleted": false }),
            },
            then_error: None,
        });
    }
    if std::env::var("WAKEUP_DRIVER").ok().as_deref() == Some("memory") {
        return Err(AdminError::Refused(
            "Account deletion from the CLI requires the database job runner".to_owned(),
        ));
    }

    // Billing is optional until billing records stand
    // in the departing organizations (K2).
    let env = BillingProviderEnv::from_process();
    let provider = match select_provider(&env) {
        Ok(selection) => selection.provider_arc(),
        Err(message) => return Err(AdminError::Other(ctx.redact(&message))),
    };
    let billing_present = provider.is_some();
    let billing_pg = BillingPg::new(
        ctx.pool.clone(),
        provider,
        ctx.inbound_origin.clone().unwrap_or_default(),
    );
    let billing_seam = PgBillingCancel(&billing_pg);
    let billing: Option<&dyn BillingCancel> = billing_present.then_some(&billing_seam);
    if !billing_present {
        let own = rakazo_db::account_deletion::own_organizations(&mut conn, &user_id)
            .await
            .map_err(|error| ctx.other(&error))?;
        let accounts = rakazo_db::billing::owned_billing_accounts(&ctx.pool, &user_id)
            .await
            .map_err(|error| ctx.other(&error))?;
        if accounts
            .iter()
            .any(|account| own.contains(&account.organization_id))
        {
            return Err(AdminError::Refused(
                "Configure billing before deleting an account with billing records".to_owned(),
            ));
        }
    }
    drop(conn);

    let supervisor: Box<dyn ComputerSupervisor> = match HttpComputerSupervisor::from_env() {
        Some(supervisor) => Box::new(supervisor),
        None => Box::new(UnavailableSupervisor),
    };
    let calendars = StandingCalendarConnections {
        pool: ctx.pool.clone(),
    };
    let files = LocalFiles(crate::artifact_storage::LocalArtifactStorage::from_env());
    let data_dir = crate::bot_teardown::data_dir();
    let service = AccountDeletion::new(AccountDeletionDeps {
        pool: &ctx.pool,
        supervisor: &*supervisor,
        data_dir: Some(&data_dir),
        calendars: &calendars,
        billing,
        files: &files,
    });
    run_with(ctx, &service, &user_id).await
}

/// The delete itself (K3–K5) over injected
/// dependencies: the requested event first, then the
/// service as the operator.
pub async fn run_with(
    ctx: &AdminContext,
    service: &AccountDeletion<'_>,
    user_id: &str,
) -> Result<AdminOutcome, AdminError> {
    let mut metadata = serde_json::Map::new();
    metadata.insert(
        "by".to_owned(),
        serde_json::Value::String("operator".to_owned()),
    );
    let caller = rakazo_db::security_events::Caller::default();
    let event = rakazo_db::security_events::SecurityEvent::new(
        "auth.account.delete_requested",
        &caller,
        &metadata,
    )
    .with_user_space(Some(user_id), None);
    rakazo_db::security_events::record(&ctx.pool, &event).await;
    service
        .delete(user_id, DeletedBy::Operator)
        .await
        .map_err(|error| match error {
            DeleteAccountFailure::InProgress => AdminError::Refused(
                "Space deletion is already in progress".to_owned(),
            ),
            DeleteAccountFailure::OwnedOrganizationHasMembers => AdminError::Refused(
                "Remove the other members of your organization before deleting your account"
                    .to_owned(),
            ),
            other => AdminError::Other(ctx.redact(&other.to_string())),
        })?;
    Ok(AdminOutcome {
        result: AdminResult {
            text: "Account deleted.".to_owned(),
            json: serde_json::json!({ "userId": user_id, "deleted": true }),
        },
        then_error: None,
    })
}

/// No sandbox provider is configured: every machine
/// call refuses until the deployment selects one.
struct UnavailableSupervisor;

fn unavailable<T>() -> Result<T, SupervisorError> {
    Err(SupervisorError::Unavailable(
        "no sandbox provider configured".to_owned(),
    ))
}

#[async_trait::async_trait]
impl ComputerSupervisor for UnavailableSupervisor {
    async fn boot(&self, _call: &SupervisorCall) -> Result<Option<String>, SupervisorError> {
        unavailable()
    }
    async fn stop(&self, _call: &SupervisorCall) -> Result<(), SupervisorError> {
        unavailable()
    }
    async fn connect_screen(
        &self,
        _call: &SupervisorCall,
        _interactive: bool,
    ) -> Result<crate::rpc_computer2::ScreenSession, SupervisorError> {
        unavailable()
    }
    async fn connect_terminal(
        &self,
        _call: &SupervisorCall,
    ) -> Result<Option<String>, SupervisorError> {
        unavailable()
    }
    async fn observe(
        &self,
        _call: &SupervisorCall,
    ) -> Result<Option<PreviewImage>, SupervisorError> {
        unavailable()
    }
    async fn apply_input(
        &self,
        _call: &SupervisorCall,
        _mapped: &Value,
    ) -> Result<(), SupervisorError> {
        unavailable()
    }
    async fn cancel_run_work(
        &self,
        _call: &SupervisorCall,
        _computer_id: &str,
        _run_id: &str,
    ) -> Result<(), SupervisorError> {
        unavailable()
    }
    async fn release_screen(
        &self,
        _call: &SupervisorCall,
        _cancel: bool,
    ) -> Result<(), SupervisorError> {
        unavailable()
    }
    async fn verify_provider(
        &self,
        _provider: &str,
        _values: &BTreeMap<String, String>,
    ) -> Result<(), SupervisorError> {
        unavailable()
    }
    fn sign_in_url(&self, _provider: &str, _user_id: &str) -> Result<String, SupervisorError> {
        unavailable()
    }
    fn exchange_sign_in(
        &self,
        _provider: &str,
        _code: &str,
    ) -> Result<(), SupervisorError> {
        unavailable()
    }
    async fn destroy(&self, _call: &SupervisorCall) -> Result<(), SupervisorError> {
        unavailable()
    }
}
