//! Starting a computer (TOOL-15): the one function that
//! brings a stored computer to `running` — who may start
//! it, what happens when two callers try, restoring the
//! saved workspace on a replacement, the single automatic
//! recovery of a damaged one, what is stored when a start
//! fails, and the record of running time. TS:
//! `computer-lifecycle.ts` `provisionComputer`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::PgPool;

use rakazo_adapters::computers::{
    ComputerRef, ComputerSize, ProvisionRequest, SandboxError, SandboxProvider,
};
use rakazo_adapters::types::{AbortSignal, AdapterContext, BoxFuture};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::computer_rows::{self, ComputerRow};
use rakazo_db::computer_runs::{self, RUN_END_GONE, RUN_END_RECONCILED};
use rakazo_db::queue::PgJobQueue;

use crate::claims;
use crate::home::HomeStore;
use crate::layout;
use crate::locale;
use crate::wait;

/// Long-lived dependencies of a computer start.
pub struct ComputerDeps {
    pub pool: PgPool,
    pub sandbox: Arc<crate::router::RoutedProvider>,
    pub home: Arc<dyn HomeStore>,
    pub limits: Arc<dyn StartLimits>,
    pub jobs: Arc<PgJobQueue>,
    pub ring: Option<Arc<ContentKeyRing>>,
}

/// The billing plan for one start (TOOL-15 seam for
/// BIL-14's `planComputerStart`): the size to start at
/// and whether the organization is on a trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartPlan {
    pub size: Option<ComputerSize>,
    pub trial: bool,
}

/// Start limits: what a start may cost. The default
/// allows everything at the standard size until BIL-14.
pub trait StartLimits: Send + Sync {
    fn plan(&self, computer_id: &str) -> BoxFuture<'_, Result<StartPlan, StartError>>;
    fn allowance_used_up<'a>(
        &'a self,
        space_id: &'a str,
        kind: &'a str,
        own_connection: bool,
    ) -> BoxFuture<'a, Result<bool, StartError>>;
}

/// The allowing default (BIL-14 replaces it).
pub struct AllowAllLimits;

impl StartLimits for AllowAllLimits {
    fn plan(&self, _computer_id: &str) -> BoxFuture<'_, Result<StartPlan, StartError>> {
        Box::pin(async {
            Ok(StartPlan {
                size: Some(ComputerSize::Standard),
                trial: false,
            })
        })
    }

    fn allowance_used_up<'a>(
        &'a self,
        _space_id: &'a str,
        _kind: &'a str,
        _own_connection: bool,
    ) -> BoxFuture<'a, Result<bool, StartError>> {
        Box::pin(async { Ok(false) })
    }
}

/// A run's claim on a computer (TOOL-43 fills this).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunLeaseRef {
    pub run_id: String,
    pub fence: i64,
}

/// An execution lease held for this start (TOOL-43).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionLease {
    pub computer_id: String,
    pub bot_id: String,
    pub run_id: String,
    pub fence: i64,
}

/// Who is asking for the start, and under what claim.
#[derive(Clone, Debug)]
pub struct StartContext {
    pub operation_id: String,
    /// The person asking (empty falls back to the computer's
    /// owner in the adapter context).
    pub user_id: String,
    pub run: Option<RunLeaseRef>,
    pub bot_id: Option<String>,
    pub lease: Option<ExecutionLease>,
    /// A reset may hand back this person's own idle takeover
    /// (TOOL-27); starts ignore it.
    pub hand_back_idle_takeover: bool,
    pub signal: AbortSignal,
}

/// How a start hands the screen over (TS `controlHolder`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ControlHolder {
    Bot,
    #[default]
    None,
}

impl ControlHolder {
    pub fn as_str(&self) -> &'static str {
        match self {
            ControlHolder::Bot => "bot",
            ControlHolder::None => "none",
        }
    }
}

/// Why a start failed (TS `ComputerBusyError`,
/// `ComputerRecoveryRequiredError`, `SandboxAllowanceUsedError`
/// and the provider errors behind them).
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// Another caller owns the computer right now; the
    /// word is for the log only. People read "Computer is busy".
    #[error("Computer is busy")]
    Busy(&'static str),
    #[error("This computer stopped working. Recover the computer to rebuild it.")]
    RecoveryRequired,
    #[error("No computer hours left.")]
    AllowanceUsed,
    #[error("computer start cancelled")]
    Cancelled,
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Storage(#[from] sqlx::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The start failed and so did recording or rolling
    /// back: both texts together (TS `AggregateError`).
    #[error("{0}")]
    Aggregate(String),
}

impl From<rakazo_db::error::DbError> for StartError {
    fn from(error: rakazo_db::error::DbError) -> Self {
        match error {
            rakazo_db::error::DbError::Sqlx(inner) => StartError::Storage(inner),
            other => StartError::Sandbox(SandboxError::Other(other.to_string())),
        }
    }
}

/// The adapter context of a start or maintenance call
/// (TS `context`): who asks, under what lease.
pub(crate) fn adapter_context(cx: &StartContext, row: &ComputerRow) -> AdapterContext {
    let mut adapter = AdapterContext::new(
        cx.operation_id.clone(),
        row.space_id.clone(),
        if cx.user_id.is_empty() {
            row.user_id.clone()
        } else {
            cx.user_id.clone()
        },
    );
    adapter.bot_id = cx.bot_id.clone();
    adapter.run_id = cx.run.as_ref().map(|run| run.run_id.clone());
    adapter.screen_lease_id = match (&cx.lease, &cx.run) {
        (Some(lease), _) => Some(format!("{}:{}", lease.run_id, lease.fence)),
        (None, Some(run)) => Some(format!("{}:{}", run.run_id, run.fence)),
        (None, None) => None,
    };
    adapter.signal = cx.signal.clone();
    adapter
}

fn throw_if_aborted(signal: &AbortSignal) -> Result<(), StartError> {
    if signal.is_aborted() {
        Err(StartError::Cancelled)
    } else {
        Ok(())
    }
}

/// Start progress stages, as the model is told them (TS
/// `ComputerUpdate` stages recreating/restoring/reconnecting).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressStage {
    Saving,
    Recreating,
    Restoring,
    Reconnecting,
}

/// The progress sink of one start.
pub type ProgressFn<'a> = &'a (dyn Fn(ProgressStage) -> BoxFuture<'a, ()> + Sync);

/// The replacement-machine cleanup job key for a stored
/// machine (TS `machineCleanupJobKey`).
pub fn machine_cleanup_key(kind: &str, provider_ref: &str) -> String {
    format!(
        "computer.machine-cleanup:{}",
        serde_json::to_string(&vec![kind, provider_ref]).expect("json strings")
    )
}

pub(crate) struct Start<'a> {
    pub(crate) deps: &'a ComputerDeps,
    pub(crate) cx: &'a StartContext,
    pub(crate) control_holder: ControlHolder,
    pub(crate) progress: Option<ProgressFn<'a>>,
    pub(crate) adapter: AdapterContext,
    pub(crate) started: Instant,
    pub(crate) provider_ready_ms: i64,
    pub(crate) preparation_ms: i64,
    pub(crate) existing: ComputerRow,
    pub(crate) reclaim_stamp: Option<DateTime<Utc>>,
    pub(crate) suspend_stamp: Option<DateTime<Utc>>,
    pub(crate) claim_stamp: DateTime<Utc>,
    pub(crate) plan: StartPlan,
    pub(crate) reconnecting: bool,
    pub(crate) provisioned: Option<ComputerRef>,
    pub(crate) own_connection_checked: bool,
    pub(crate) recovery_spent: bool,
    pub(crate) incomplete: bool,
}

impl Start<'_> {
    pub(crate) fn elapsed_ms(&self) -> i64 {
        self.started.elapsed().as_millis() as i64
    }

    /// A refusal reaches the bot only as "Computer is busy",
    /// so the cause is logged here (T15-25).
    pub(crate) fn busy(&self, reason: &'static str) -> StartError {
        tracing::warn!(
            reason = %reason,
            observed_state = %self.existing.state,
            bot_id = %self.cx.bot_id.as_deref().unwrap_or_default(),
            duration_ms = self.elapsed_ms(),
            "computer busy"
        );
        StartError::Busy(reason)
    }

    fn log_provisioned(&self, reference: &ComputerRef, operation: &str) {
        tracing::info!(
            provider = %reference.kind,
            operation = %operation,
            duration_ms = self.elapsed_ms(),
            provider_ready_ms = self.provider_ready_ms,
            preparation_ms = self.preparation_ms,
            "computer provisioned"
        );
    }

    async fn prepare(&mut self, reference: &ComputerRef) -> Result<(), StartError> {
        let start = Instant::now();
        let result = self.deps.sandbox.prepare(reference, &self.adapter).await;
        self.preparation_ms += start.elapsed().as_millis() as i64;
        result.map_err(StartError::Sandbox)
    }

    async fn progress(&self, stage: ProgressStage) {
        if let Some(progress) = self.progress {
            progress(stage).await;
        }
    }

    /// Whether this start replaces the machine (T15-15).
    pub(crate) fn replaces(&self, reference: &ComputerRef) -> bool {
        self.reclaim_stamp.is_some()
            || self.existing.restore_pending
            || reference.fresh == Some(true)
            || self.existing.provider_ref.is_none()
            || self.existing.provider_ref.as_deref() != Some(reference.provider_ref.as_str())
            || self.existing.kind != reference.kind
    }
}

/// Bring a stored computer to `running` (the plan's
/// `provision`): reuse a confirmed machine, else claim
/// the boot and start one. `control_holder` is handed to
/// the screen when a fresh stretch begins and no person's
/// lease still stands.
pub async fn provision<'a>(
    deps: &'a ComputerDeps,
    computer_id: &str,
    cx: &'a StartContext,
    control_holder: ControlHolder,
    progress: Option<ProgressFn<'a>>,
) -> Result<ComputerRef, StartError> {
    let existing = computer_rows::computer_row(&deps.pool, computer_id)
        .await?
        .ok_or(StartError::Storage(sqlx::Error::RowNotFound))?;
    let adapter = adapter_context(cx, &existing);
    let mut state = Start {
        deps,
        cx,
        control_holder,
        progress,
        adapter,
        started: Instant::now(),
        provider_ready_ms: 0,
        preparation_ms: 0,
        existing,
        reclaim_stamp: None,
        suspend_stamp: None,
        claim_stamp: Utc::now(),
        plan: StartPlan {
            size: None,
            trial: false,
        },
        reconnecting: false,
        provisioned: None,
        own_connection_checked: false,
        recovery_spent: false,
        incomplete: false,
    };
    provision_inner(&mut state).await
}

async fn provision_inner(state: &mut Start<'_>) -> Result<ComputerRef, StartError> {
    let deps = state.deps;
    let cx = state.cx;
    // A live suspend settles first; its lease turns the
    // sleep back after its checkpoint (T43-9's concern).
    let now = claims::cut_to_ms(Utc::now());
    if claims::is_live_suspending(&state.existing, now) {
        match wait::wait_for_suspend_to_settle(
            &deps.pool,
            state.existing.updated_at,
            &state.existing.id,
            &cx.signal,
        )
        .await?
        {
            Some(settled) => {
                throw_if_aborted(&cx.signal)?;
                state.existing = settled;
            }
            None => return Err(state.busy("not_ready")),
        }
    }
    if state.existing.state == "quarantined" {
        return Err(StartError::RecoveryRequired);
    }
    if let Some(maintenance) = &state.existing.maintenance_id
        && maintenance != &cx.operation_id
    {
        return Err(state.busy("maintenance"));
    }
    // A control lease that has run out is released first
    // (TOOL-32's expiry); one still standing is an error.
    if state.existing.control_lease_id.is_some() && !state.existing.has_active_control(now) {
        let lease_id = state.existing.control_lease_id.clone().expect("checked");
        crate::control::expire_computer_control(
            &deps.pool,
            &deps.jobs,
            deps.ring.as_ref(),
            &deps.sandbox,
            &state.existing.id,
            &lease_id,
            now,
        )
        .await
        .map_err(control_error)?;
        state.existing = computer_rows::computer_row(&deps.pool, &state.existing.id)
            .await?
            .ok_or(StartError::Storage(sqlx::Error::RowNotFound))?;
        if state.existing.control_lease_id.is_some()
            && !state
                .existing
                .has_active_control(claims::cut_to_ms(Utc::now()))
        {
            return Err(StartError::Sandbox(SandboxError::Other(
                "computer control revocation is still in progress".to_owned(),
            )));
        }
    }
    state.plan = deps.limits.plan(&state.existing.id).await?;

    // Reuse path (T15-5): a provider-confirmed live machine
    // needs setup, not a new claim.
    if let Some(reference) = reuse_reference(state).await? {
        // `prepare` ran inside; damaged falls through to the claim.
        let damaged = match state.prepare(&reference).await {
            Ok(()) => match layout::ensure_workspace_layout(
                &*deps.sandbox,
                &reference,
                &state.existing.scope,
                cx.bot_id.as_deref(),
                &state.adapter,
            )
            .await
            {
                Ok(()) => false,
                Err(SandboxError::Damaged) => true,
                Err(error) => return Err(StartError::Sandbox(error)),
            },
            Err(StartError::Sandbox(SandboxError::Damaged)) => true,
            Err(error) => return Err(error),
        };
        if !damaged {
            state.log_provisioned(&reference, "reuse");
            return Ok(reference);
        }
        throw_if_aborted(&cx.signal)?;
    }

    // Allowance (T15-7), with the kind provision would start.
    let start_kind = match deps
        .sandbox
        .provision_kind(Some(&state.existing.home_key))
        .await
    {
        Some(Ok(kind)) => kind,
        Some(Err(error)) => return Err(StartError::Sandbox(error)),
        None => state.existing.kind.clone(),
    };
    let own_connection = match deps.sandbox.own_connection(&state.existing.home_key).await {
        Some(Ok(value)) => {
            state.own_connection_checked = value;
            value
        }
        Some(Err(error)) => return Err(StartError::Sandbox(error)),
        None => false,
    };
    if deps
        .limits
        .allowance_used_up(&state.existing.space_id, &start_kind, own_connection)
        .await?
    {
        return Err(StartError::AllowanceUsed);
    }

    claim_phase(state).await?;
    run_claimed_start(state).await
}

fn control_error(error: crate::control::ControlError) -> StartError {
    StartError::Sandbox(SandboxError::Other(error.to_string()))
}

/// The reuse reference when the row says running with a
/// provider reference and no pending restore (T15-5):
/// retains the row and records the run start. `None`
/// falls through to a fresh claim.
async fn reuse_reference(state: &mut Start<'_>) -> Result<Option<ComputerRef>, StartError> {
    let deps = state.deps;
    let cx = state.cx;
    let existing = state.existing.clone();
    if existing.state != "running" || existing.provider_ref.is_none() || existing.restore_pending {
        return Ok(None);
    }
    let mut reference = existing.computer_ref();
    reference.start_size = state.plan.size;
    if state.plan.trial {
        reference.trial = Some(true);
    }
    let checking = Instant::now();
    let confirmed = wait::confirmed_running(&*deps.sandbox, &reference, &state.adapter).await?;
    state.provider_ready_ms += checking.elapsed().as_millis() as i64;
    let Some(true) = confirmed else {
        return Ok(None);
    };
    throw_if_aborted(&cx.signal)?;
    let running_since = existing
        .running_since
        .unwrap_or_else(|| claims::cut_to_ms(Utc::now()));
    let retained =
        computer_rows::retain_running(&deps.pool, &existing, running_since, cx.bot_id.as_deref())
            .await?;
    if !retained {
        return Err(state.busy("running_claim_lost"));
    }
    computer_runs::record_computer_run_start(
        &deps.pool,
        &existing.id,
        &existing.space_id,
        &existing.user_id,
        &existing.kind,
        existing.provider_ref.as_deref(),
        existing.own_connection,
        existing.running_size.as_deref(),
        existing.running_size_since,
        running_since,
        RUN_END_RECONCILED,
    )
    .await;
    Ok(Some(reference))
}

/// The claim phase (T15-8 to T15-11): remember the stamps
/// first read, wait out another caller's boot when the
/// rules allow, then claim the row under this start's own
/// stamp. A caller that holds the computer's execution
/// lease skips the foreign-run-lease checks and the wait.
async fn claim_phase(state: &mut Start<'_>) -> Result<(), StartError> {
    let deps = state.deps;
    let cx = state.cx;
    let now = claims::cut_to_ms(Utc::now());
    state.reclaim_stamp = (state.existing.state == "booting").then_some(state.existing.updated_at);
    let boot_claim_stale = claims::is_abandoned_claim(state.reclaim_stamp, now);
    let boot_lease = cx.lease.as_ref();
    let uses_team_boot_lease = state.existing.scope == "team" && boot_lease.is_some();
    state.suspend_stamp =
        (state.existing.state == "suspending").then_some(state.existing.updated_at);
    let suspend_claim_stale =
        claims::is_abandoned_claim(state.suspend_stamp, now) && state.suspend_stamp.is_some();

    if state.existing.state == "booting" && state.reclaim_stamp.is_some() && !boot_claim_stale {
        return Err(state.busy("boot_in_progress"));
    }
    if state.existing.state == "booting" && !uses_team_boot_lease && foreign_lease(state).await? {
        return Err(state.busy("boot_by_live_run"));
    }
    if (state.existing.state == "booting" && !uses_team_boot_lease)
        || state.existing.state == "suspending"
    {
        state.existing =
            wait::wait_for_computer_ready(&deps.pool, &state.existing.id, &cx.signal).await?;
    }
    let stale_suspending = state.existing.state == "suspending"
        && suspend_claim_stale
        && (state.existing.scope == "team" || !foreign_lease(state).await?);
    if !stale_suspending
        && !matches!(
            state.existing.state.as_str(),
            "running" | "stopped" | "suspended" | "error" | "booting"
        )
    {
        return Err(state.busy("not_ready"));
    }
    if state.existing.state == "booting" && state.reclaim_stamp.is_none() {
        return Err(state.busy("boot_by_other"));
    }
    if state.reclaim_stamp.is_some() && state.existing.state == "running" {
        return Err(state.busy("started_by_other"));
    }
    if state.existing.state == "booting"
        && state.reclaim_stamp.is_some()
        && !uses_team_boot_lease
        && foreign_lease(state).await?
    {
        return Err(state.busy("reclaim_blocked_by_live_run"));
    }

    state.reconnecting = state.existing.provider_ref.is_some()
        && matches!(state.existing.state.as_str(), "running" | "suspending");
    let observed_stamp = state
        .reclaim_stamp
        .or(state.suspend_stamp)
        .unwrap_or(state.existing.updated_at);
    state.claim_stamp = claims::claim_stamp(observed_stamp, now);
    let (match_stamp, match_previous_ref, guard) =
        if state.existing.state == "booting" || state.existing.state == "suspending" {
            let stamp = if state.existing.state == "booting" {
                state.reclaim_stamp
            } else {
                state.suspend_stamp
            };
            let guard = match boot_lease {
                Some(_) => computer_rows::LeaseGuard::ExceptOwn,
                None => computer_rows::LeaseGuard::NoneLive,
            };
            (stamp, state.existing.state == "suspending", guard)
        } else {
            (None, true, computer_rows::LeaseGuard::Off)
        };
    let excluding = boot_lease.map(|lease| (lease.run_id.as_str(), lease.fence));
    let claimed = computer_rows::claim_booting(
        &deps.pool,
        &state.existing,
        match_stamp,
        match_previous_ref,
        guard,
        excluding,
        state.claim_stamp,
        cx.bot_id.as_deref(),
    )
    .await?;
    if !claimed {
        return Err(state.busy("claim_lost"));
    }
    Ok(())
}

async fn foreign_lease(state: &Start<'_>) -> Result<bool, StartError> {
    let except = state.cx.run.as_ref().map(|run| run.run_id.as_str());
    Ok(computer_rows::has_live_foreign_run_lease(
        &state.deps.pool,
        &state.existing,
        except,
        claims::cut_to_ms(Utc::now()),
    )
    .await?)
}

async fn provision_at(
    state: &Start<'_>,
    home_path: &std::path::Path,
    timezone: Option<String>,
    language: Option<String>,
    size: Option<ComputerSize>,
    use_trial: bool,
) -> Result<ComputerRef, StartError> {
    let existing = &state.existing;
    let saved_at = if existing.home_revision == "empty" {
        None
    } else {
        existing
            .home_revision_at
            .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
    };
    let request = ProvisionRequest {
        bot_id: existing.home_key.clone(),
        home_path: home_path.to_string_lossy().into_owned(),
        provider_ref: existing.provider_ref.clone(),
        provider_kind: Some(existing.kind.clone()),
        saved_at,
        size,
        trial: if use_trial { Some(true) } else { None },
        timezone,
        language,
    };
    state
        .deps
        .sandbox
        .provision(request, &state.adapter)
        .await
        .map_err(StartError::Sandbox)
}

/// Provision, retrying once without size or trial when
/// the provider cannot move the computer to the plan's
/// size (T15-14).
async fn provision_with_retry(
    state: &mut Start<'_>,
    home_path: &std::path::Path,
    timezone: Option<String>,
    language: Option<String>,
) -> Result<ComputerRef, StartError> {
    let start = Instant::now();
    let plan = state.plan;
    let result = match provision_at(
        state,
        home_path,
        timezone.clone(),
        language.clone(),
        plan.size,
        plan.trial,
    )
    .await
    {
        Err(StartError::Sandbox(SandboxError::SizeUnavailable(reason))) => {
            tracing::warn!(
                size = ?plan.size,
                reason = %reason,
                "computer size unavailable, starting at its own size"
            );
            provision_at(state, home_path, timezone, language, None, false).await
        }
        other => other,
    };
    state.provider_ready_ms += start.elapsed().as_millis() as i64;
    result
}

/// Mark a replacement machine's restore as pending at
/// once, before setup (T15-15).
async fn mark_replacement(state: &mut Start<'_>, next: &ComputerRef) -> Result<(), StartError> {
    if state.reclaim_stamp.is_none()
        && next.fresh != Some(true)
        && state.existing.provider_ref.as_deref() == Some(next.provider_ref.as_str())
        && state.existing.kind == next.kind
    {
        return Ok(());
    }
    state.incomplete = true;
    let marked =
        computer_rows::mark_restore_pending(&state.deps.pool, &state.existing, state.claim_stamp)
            .await?;
    if !marked {
        return Err(state.busy("restore_claim_lost"));
    }
    Ok(())
}

/// Take the one automatic recovery a damaged computer
/// gets until a later save (T15-18).
async fn claim_recovery(state: &Start<'_>) -> Result<bool, StartError> {
    let last = state.existing.auto_recovered_at;
    if let Some(last) = last
        && !(state
            .existing
            .home_revision_at
            .is_some_and(|saved| saved > last))
    {
        return Ok(false);
    }
    let claimed = computer_rows::claim_auto_recovery(
        &state.deps.pool,
        &state.existing.id,
        state.claim_stamp,
        last,
        claims::cut_to_ms(Utc::now()),
    )
    .await?;
    Ok(claimed)
}

/// Setup after the provider returned a machine (T15-16):
/// prepare, restore when this start replaces the machine,
/// then the folder layout. Answers whether it restored.
async fn set_up(
    state: &mut Start<'_>,
    current: &ComputerRef,
    hydrated: bool,
) -> Result<bool, StartError> {
    state.prepare(current).await?;
    let caps = rakazo_adapters::computer_providers::sandbox_kind_capabilities(&current.kind);
    if !hydrated
        && !state.deps.home.is_local()
        && caps.server_home_mount == rakazo_adapters::computer_providers::ServerHomeMount::Always
    {
        return Err(StartError::Sandbox(SandboxError::Other(
            "Computer host changed while it was starting".to_owned(),
        )));
    }
    let restores = state.replaces(current);
    if restores {
        state.progress(ProgressStage::Restoring).await;
        layout::restore_workspace(
            &*state.deps.home,
            &*state.deps.sandbox,
            &state.existing.home_key,
            current,
            &state.adapter,
        )
        .await
        .map_err(StartError::Sandbox)?;
    }
    state.progress(ProgressStage::Reconnecting).await;
    layout::ensure_workspace_layout(
        &*state.deps.sandbox,
        current,
        &state.existing.scope,
        state.cx.bot_id.as_deref(),
        &state.adapter,
    )
    .await
    .map_err(StartError::Sandbox)?;
    Ok(restores)
}

/// The claimed boot (T15-12 to T15-20): hydrate, provision,
/// set up (with the one automatic recovery), activate,
/// announce, and record the running time.
async fn run_claimed_start(state: &mut Start<'_>) -> Result<ComputerRef, StartError> {
    match claimed_start(state).await {
        Ok(reference) => Ok(reference),
        Err(primary) => Err(crate::fail::failure_path(state, primary).await),
    }
}

async fn claimed_start(state: &mut Start<'_>) -> Result<ComputerRef, StartError> {
    let deps = state.deps;
    let cx = state.cx;
    // Hydrate the server's cached copy first, only for a
    // kind that mounts the server's home (T15-12).
    let kind_for_caps = match deps
        .sandbox
        .provision_kind(Some(&state.existing.home_key))
        .await
    {
        Some(Ok(kind)) => kind,
        Some(Err(error)) => return Err(StartError::Sandbox(error)),
        None => deps.sandbox.describe().id.clone(),
    };
    let hydrated = !deps.home.is_local()
        && rakazo_adapters::computer_providers::sandbox_kind_capabilities(&kind_for_caps)
            .server_home_mount
            == rakazo_adapters::computer_providers::ServerHomeMount::Always;
    if hydrated {
        let keep_live = state.reconnecting
            && rakazo_adapters::computer_providers::sandbox_kind_capabilities(&state.existing.kind)
                .server_home_mount
                == rakazo_adapters::computer_providers::ServerHomeMount::Always;
        deps.home
            .hydrate(&state.existing.home_key, keep_live)
            .await
            .map_err(|error| StartError::Sandbox(SandboxError::Other(error.to_string())))?;
    }
    let home_path: PathBuf = deps
        .home
        .path_for(&state.existing.home_key)
        .map_err(|error| StartError::Sandbox(SandboxError::Other(error.to_string())))?;
    tokio::fs::create_dir_all(&home_path).await?;
    state.progress(ProgressStage::Recreating).await;
    let (timezone, language) = locale::owner_locale(&deps.pool, &state.existing.user_id).await;
    let mut reference =
        provision_with_retry(state, &home_path, timezone.clone(), language.clone()).await?;
    state.provisioned = Some(reference.clone());
    throw_if_aborted(&cx.signal)?;
    // The account may have disconnected since the allowance check.
    if state.own_connection_checked
        && reference.own_connection != Some(true)
        && deps
            .limits
            .allowance_used_up(&state.existing.space_id, &reference.kind, false)
            .await?
    {
        return Err(StartError::AllowanceUsed);
    }
    mark_replacement(state, &reference).await?;
    let replacement = match set_up(state, &reference, hydrated).await {
        Ok(restores) => restores,
        Err(error) if crate::fail::is_damaged(&error) => {
            if !claim_recovery(state).await? {
                state.recovery_spent = true;
                return Err(error);
            }
            tracing::warn!(
                provider = %reference.kind,
                step = "stop",
                error = %error,
                "computer auto recovery"
            );
            let recovered = async {
                if reference.fresh == Some(true) {
                    deps.sandbox
                        .destroy(&reference, &state.adapter, true)
                        .await
                        .map_err(StartError::Sandbox)?;
                } else {
                    deps.sandbox
                        .stop(&reference, &state.adapter, true)
                        .await
                        .map_err(StartError::Sandbox)?;
                }
                let next =
                    provision_with_retry(state, &home_path, timezone.clone(), language.clone())
                        .await?;
                state.provisioned = Some(next.clone());
                mark_replacement(state, &next).await?;
                set_up(state, &next, hydrated).await
            }
            .await;
            match recovered {
                Ok(restores) => {
                    // The recovered machine is the one to activate.
                    reference = state.provisioned.clone().expect("just provisioned");
                    tracing::warn!(
                        provider = %reference.kind,
                        step = "recovered",
                        operation = if reference.fresh == Some(true) { "replaced" } else { "resumed" },
                        "computer auto recovery"
                    );
                    restores
                }
                Err(failure) => {
                    state.recovery_spent = crate::fail::is_damaged(&failure);
                    return Err(failure);
                }
            }
        }
        Err(error) => return Err(error),
    };
    // Deleted bots' folders go before the first save (T15-20).
    let started_computer = !state.reconnecting || replacement || reference.started == Some(true);
    if state.existing.scope == "team" && started_computer {
        layout::remove_deleted_bot_workspaces(
            &deps.pool,
            &*deps.sandbox,
            &reference,
            &state.existing.space_id,
            &state.adapter,
        )
        .await;
    }
    let now = claims::cut_to_ms(Utc::now());
    let active_control = state.existing.has_active_control(now);
    let continued = state.existing.state == "running"
        && state.existing.running_since.is_some()
        && reference.started != Some(true)
        && !replacement;
    let running_since = if continued {
        state.existing.running_since.expect("continued has one")
    } else {
        now
    };
    let usage_size = reference.size.or_else(|| {
        let caps = rakazo_adapters::computer_providers::sandbox_kind_capabilities(&reference.kind);
        (caps.sized_usage == Some(true)).then_some(ComputerSize::Standard)
    });
    let sizing = if !continued { usage_size } else { None };
    let write_control = if !state.reconnecting {
        Some((
            if active_control {
                "user"
            } else {
                state.control_holder.as_str()
            },
            !active_control,
        ))
    } else {
        None
    };
    let activated = computer_rows::activate(
        &deps.pool,
        &state.existing,
        state.claim_stamp,
        cx.bot_id.as_deref(),
        &reference.provider_ref,
        &reference.kind,
        reference.own_connection == Some(true),
        running_since,
        sizing.map(|size| size.as_str()),
        sizing.map(|_| running_since),
        write_control,
        &machine_cleanup_key(&reference.kind, &reference.provider_ref),
    )
    .await?;
    if !activated {
        return Err(state.busy("activation_lost"));
    }
    if cx.run.is_some() && started_computer {
        state.announce_running().await;
    }
    if !state.reconnecting && !active_control {
        state.end_teaching().await;
    }
    let (record_size, record_since) = if sizing.is_some() {
        (sizing.map(|size| size.as_str()), Some(running_since))
    } else {
        (
            state.existing.running_size.as_deref(),
            state.existing.running_size_since,
        )
    };
    computer_runs::record_computer_run_start(
        &deps.pool,
        &state.existing.id,
        &state.existing.space_id,
        &state.existing.user_id,
        &reference.kind,
        Some(&reference.provider_ref),
        reference.own_connection == Some(true),
        record_size,
        record_since,
        running_since,
        if state.existing.state == "running" {
            RUN_END_GONE
        } else {
            RUN_END_RECONCILED
        },
    )
    .await;
    let operation = if replacement {
        "create"
    } else if reference.started == Some(true) {
        "resume"
    } else {
        "reuse"
    };
    state.log_provisioned(&reference, operation);
    reference.start_size = state.plan.size;
    if state.plan.trial {
        reference.trial = Some(true);
    }
    Ok(reference)
}
