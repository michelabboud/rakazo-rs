//! Building the per-run executor (split from
//! `execute.rs` for the file-size ratchet): the PG
//! executor with the full tool registry, and the
//! plain variant without a wired run computer.

use std::collections::BTreeSet;
use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;

use super::RunToolExecutor;
use crate::run_tools::context::{RunToolContext, RunToolScope, ToolDeps};
use crate::run_tools::occurrence::Occurrences;
use crate::run_tools::registry::{Registry, ToolRegistrar};
use crate::run_tools::register_areas;

/// The executor without a run computer wired (tests
/// and memory paths).
#[allow(clippy::too_many_arguments)]
pub async fn build_pg_executor_plain(
    pool: sqlx::PgPool,
    scope: &RunToolScope,
    ring: Option<Arc<ContentKeyRing>>,
    signal: rakazo_adapters::types::AbortSignal,
    computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
    user_cloud_agents: Option<Arc<dyn rakazo_adapters::cloud_agents::UserCloudAgents>>,
    phone_calls: Option<Arc<rakazo_db::phone_call_service::PhoneCallService>>,
) -> Result<Arc<RunToolExecutor>, String> {
    build_pg_executor(
        pool,
        scope,
        ring,
        signal,
        computers,
        user_cloud_agents,
        phone_calls,
        None,
        None,
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .await
}

/// Build the per-run executor for a canonical Postgres run
/// (TOOL-1 dispatch wiring): registry first, then the
/// context's offered set from it.
#[allow(clippy::too_many_arguments)]
pub async fn build_pg_executor(
    pool: sqlx::PgPool,
    scope: &RunToolScope,
    ring: Option<Arc<ContentKeyRing>>,
    signal: rakazo_adapters::types::AbortSignal,
    computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
    user_cloud_agents: Option<Arc<dyn rakazo_adapters::cloud_agents::UserCloudAgents>>, phone_calls: Option<Arc<rakazo_db::phone_call_service::PhoneCallService>>,
    computer_lifecycle: Option<Arc<rakazo_computers::start::ComputerDeps>>,
    paired_computers: Option<Arc<rakazo_adapters::paired_computer::PairedComputers>>,
    computer_lease_cell: Arc<std::sync::Mutex<Option<rakazo_computers::leases::ExecutionLease>>>,
    computer_lease_paused: Arc<std::sync::atomic::AtomicBool>,
) -> Result<Arc<RunToolExecutor>, String> {
    let deps = ToolDeps::from_pool(pool, ring).with_computers(computers).with_user_cloud_agents(user_cloud_agents).with_phone_calls(phone_calls).with_computer_lifecycle(computer_lifecycle).with_paired_computers(paired_computers);
    let mut registrar = ToolRegistrar::default();
    register_areas(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new_with_computer_cells(deps, scope.clone(), signal, BTreeSet::new(), computer_lease_cell, computer_lease_paused));
    let registry = Registry::build(registrar, Arc::clone(&ctx)).await?;
    ctx.set_offered(registry.offered.clone());
    let approved = rakazo_db::external_effects::approved_for_run(
        &ctx.deps.pool,
        &scope.run.run_id,
    )
    .await
    .map_err(|error| format!("approved effects load failed: {error}"))?;
    ctx.set_approved_replays(crate::run_tools::replay::ApprovedReplays::new(
        approved
            .into_iter()
            .map(|effect| crate::run_tools::replay::ApprovedReplay {
                kind: effect.kind,
                request: effect.request,
                idempotency_key: effect.idempotency_key,
            })
            .collect(),
    ));
    Ok(Arc::new(RunToolExecutor::new(
        ctx,
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        // TOOL-5 step 8: the person gate is installed
        // for canonical PG runs. No reviewer yet
        // (TOOL-7): Judge asks, as in TS without one.
        Arc::new(crate::run_tools::gate::decide::PersonGate::new(None)),
    )))
}
