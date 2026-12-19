//! Replacing a computer (TOOL-27): `recover`, `reset`
//! and `update` — claim the row, hand back or revoke the
//! screen, save what must be saved, destroy the old
//! machine, settle the row, then start again through
//! TOOL-15. TS: `replaceComputer` in
//! `computer-lifecycle.ts`.

use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use serde_json::json;

use rakazo_adapters::computers::{ComputerRef, SandboxError, SandboxProvider};
use rakazo_db::computer_rows::{self, ComputerRow, PreviousControl, ReplaceClaim};
use rakazo_db::computer_runs::{self, RUN_END_REPLACED};
use rakazo_db::reactions::space_key;

use crate::claims;
use crate::control;
use crate::save::{SaveError, checkpoint_workspace};
use crate::start::{
    ComputerDeps, ControlHolder, ProgressFn, ProgressStage, StartContext, StartError,
    adapter_context, provision,
};
use crate::stop::is_sandbox_gone;

/// What a replacement does to the machine (TS
/// `ComputerReplaceMode`; `update` is driven by TOOL-30).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplaceMode {
    Recover,
    Reset,
    Update { update_id: String },
}

/// Why a replacement failed (TS `ComputerBusyError`,
/// `ComputerSpaceDeletingError`, and what they wrap).
#[derive(Debug, thiserror::Error)]
pub enum ReplaceError {
    #[error("Computer is busy")]
    Busy(&'static str),
    /// The space is being deleted; the API shows busy.
    #[error("Computer is busy")]
    SpaceDeleting,
    #[error(transparent)]
    Start(#[from] StartError),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Storage(#[from] sqlx::Error),
    #[error(transparent)]
    Save(#[from] SaveError),
}

impl From<rakazo_db::error::DbError> for ReplaceError {
    fn from(error: rakazo_db::error::DbError) -> Self {
        match error {
            rakazo_db::error::DbError::Sqlx(inner) => ReplaceError::Storage(inner),
            other => ReplaceError::Sandbox(SandboxError::Other(other.to_string())),
        }
    }
}

async fn end_teaching(deps: &ComputerDeps, lease_id: Option<&str>) -> Result<(), ReplaceError> {
    let Some(lease_id) = lease_id else {
        return Ok(());
    };
    let mut tx = deps.pool.begin().await?;
    rakazo_db::computer_control::draft_recordings_of_lease(&mut tx, lease_id).await?;
    tx.commit().await?;
    Ok(())
}

fn other(message: &str) -> ReplaceError {
    ReplaceError::Sandbox(SandboxError::Other(message.to_owned()))
}

/// Replace a computer's machine and start it again
/// (T27-7 to T27-14). `require_assigned_bot` (TOOL-30's
/// mode switch) additionally fences the claim on the bot
/// the computer serves.
pub async fn replace<'a>(
    deps: &'a ComputerDeps,
    computer_id: &str,
    mode: ReplaceMode,
    cx: &'a StartContext,
    control_holder: ControlHolder,
    progress: Option<ProgressFn<'a>>,
    require_assigned_bot: bool,
) -> Result<ComputerRef, ReplaceError> {
    let mut existing = computer_rows::computer_row(&deps.pool, computer_id)
        .await?
        .ok_or(ReplaceError::Storage(sqlx::Error::RowNotFound))?;
    if let Some(maintenance) = &existing.maintenance_id
        && maintenance != &cx.operation_id
    {
        return Err(ReplaceError::Busy("maintenance"));
    }
    let bot_id = cx
        .bot_id
        .clone()
        .ok_or_else(|| other("computer replacement requires a bot id"))?;
    let now = claims::cut_to_ms(Utc::now());
    let hand_back = cx.hand_back_idle_takeover
        && existing.control_holder == "user"
        && existing.control_bot_id.as_deref() == Some(bot_id.as_str())
        && existing.holds_user_control(&cx.user_id);
    if !hand_back && existing.control_lease_id.is_some() && !existing.has_active_control(now) {
        let lease_id = existing.control_lease_id.clone().expect("checked");
        let _ = control::expire_computer_control(
            &deps.pool,
            &deps.jobs,
            deps.ring.as_ref(),
            &deps.sandbox,
            computer_id,
            &lease_id,
            now,
        )
        .await;
        existing = computer_rows::computer_row(&deps.pool, computer_id)
            .await?
            .ok_or(ReplaceError::Storage(sqlx::Error::RowNotFound))?;
        if existing.control_lease_id.is_some() && !existing.has_active_control(now) {
            return Err(other("computer control revocation is still in progress"));
        }
    }
    if !hand_back
        && existing.control_holder == "user"
        && !existing.has_active_control(now)
        && existing.control_lease_id.is_none()
    {
        rakazo_db::computer_control::clear_inactive_user_control(&deps.pool, computer_id).await?;
        existing = computer_rows::computer_row(&deps.pool, computer_id)
            .await?
            .ok_or(ReplaceError::Storage(sqlx::Error::RowNotFound))?;
        if existing.control_holder == "user" && !existing.has_active_control(now) {
            return Err(other("computer control revocation is still in progress"));
        }
    }
    if existing.has_active_control(now) && !hand_back {
        return Err(ReplaceError::Busy("control_held"));
    }
    if existing.state == "suspending" && mode != ReplaceMode::Reset {
        return Err(ReplaceError::Busy("suspending"));
    }
    if matches!(existing.state.as_str(), "booting" | "suspending") {
        if computer_rows::has_foreign_execution_lease(&deps.pool, computer_id, &bot_id, now).await?
        {
            return Err(ReplaceError::Busy("foreign_lease"));
        }
        if !claims::is_abandoned_claim(Some(existing.updated_at), now) {
            return Err(ReplaceError::Busy("boot_in_progress"));
        }
        if computer_rows::has_live_foreign_run_lease(&deps.pool, &existing, None, now).await? {
            return Err(ReplaceError::Busy("boot_by_live_run"));
        }
    }
    let previous_state = existing.state.clone();
    let previous_control = hand_back.then(|| PreviousControl {
        lease_id: existing.control_lease_id.clone(),
        lease_expires_at: existing.control_lease_expires_at,
        bot_id: existing.control_bot_id.clone(),
        user_id: existing.control_user_id.clone(),
    });
    let stamp = claims::claim_stamp(existing.updated_at, now);
    match computer_rows::claim_replace(
        &deps.pool,
        &existing,
        stamp,
        &bot_id,
        hand_back,
        require_assigned_bot,
        now,
    )
    .await?
    {
        ReplaceClaim::Claimed => {}
        ReplaceClaim::Busy => return Err(ReplaceError::Busy("claim_lost")),
        ReplaceClaim::SpaceDeleting => return Err(ReplaceError::SpaceDeleting),
    }
    let adapter = adapter_context(cx, &existing);
    let in_use = if existing.maintenance_id.as_deref() == Some(cx.operation_id.as_str()) {
        computer_rows::any_live_execution_lease(
            &deps.pool,
            computer_id,
            claims::cut_to_ms(Utc::now()),
        )
        .await?
    } else {
        computer_rows::has_live_foreign_run_lease(
            &deps.pool,
            &existing,
            None,
            claims::cut_to_ms(Utc::now()),
        )
        .await?
    };
    if in_use {
        computer_rows::release_replace_claim(
            &deps.pool,
            computer_id,
            stamp,
            &previous_state,
            previous_control.as_ref(),
        )
        .await?;
        return Err(ReplaceError::Busy("in_use"));
    }
    if let Some(previous) = &previous_control {
        hand_back_takeover(
            deps,
            &existing,
            cx,
            &adapter,
            previous,
            stamp,
            &previous_state,
        )
        .await?;
    }
    replace_claimed(
        deps,
        &existing,
        &mode,
        cx,
        control_holder,
        progress,
        stamp,
        &previous_state,
    )
    .await
}

/// Hand back this person's own idle takeover (T27-10):
/// release the screen at the provider, cancel its expiry
/// job, end its recording, and tell the bot's thread —
/// each best-effort except the release, whose failure
/// gives the claim back.
async fn hand_back_takeover(
    deps: &ComputerDeps,
    existing: &ComputerRow,
    cx: &StartContext,
    adapter: &rakazo_adapters::types::AdapterContext,
    previous: &PreviousControl,
    stamp: chrono::DateTime<Utc>,
    previous_state: &str,
) -> Result<(), ReplaceError> {
    if let Some(lease_id) = &previous.lease_id
        && let Some(provider_ref) = &existing.provider_ref
    {
        let reference = existing.computer_ref();
        let released = deps.sandbox.release_screen(&reference, adapter).await;
        let gone = matches!(&released, Err(error) if is_sandbox_gone(error));
        if released.is_err() && !gone {
            tracing::error!("release own takeover before maintenance");
            computer_rows::release_replace_claim(
                &deps.pool,
                &existing.id,
                stamp,
                previous_state,
                Some(previous),
            )
            .await?;
            return Err(ReplaceError::Busy("takeover_handover"));
        }
        let key = format!("computer.control-expire:{}:{lease_id}", existing.id);
        if let Err(error) = deps.jobs.cancel(&key).await {
            tracing::error!("computer control expiry cancellation: {error}");
        }
        let _ = provider_ref;
    }
    if let Err(error) = end_teaching(deps, previous.lease_id.as_deref()).await {
        tracing::error!("end teaching with maintenance hand back: {error}");
    }
    let bot_id = cx.bot_id.as_deref().unwrap_or_default();
    if let Ok(targets) =
        computer_rows::announce_targets(&deps.pool, &existing.id, &existing.space_id).await
        && let Some((_, thread_id)) = targets.iter().find(|(bot, _)| bot == bot_id)
    {
        let key = space_key(deps.ring.as_ref(), &existing.space_id);
        let appended = async {
            let mut conn = deps.pool.acquire().await?;
            rakazo_db::chat_blocks::append_event_in(
                &mut conn,
                key.as_ref(),
                &existing.space_id,
                thread_id,
                bot_id,
                "computer.takeover.released",
                json!({
                    "holder": "none",
                    "leaseId": previous.lease_id,
                    "reason": "released",
                }),
            )
            .await
            .map_err(|error| match error {
                rakazo_db::error::DbError::Sqlx(inner) => inner,
                other => sqlx::Error::Protocol(other.to_string()),
            })
        }
        .await;
        if let Err(error) = appended {
            tracing::error!("maintenance takeover release event: {error}");
        }
    }
    Ok(())
}

/// The claimed replacement (T27-11 to T27-13): maybe save,
/// destroy, settle, record the run end, teach-end, start.
#[allow(clippy::too_many_arguments)]
async fn replace_claimed<'a>(
    deps: &'a ComputerDeps,
    existing: &ComputerRow,
    mode: &ReplaceMode,
    cx: &'a StartContext,
    control_holder: ControlHolder,
    progress: Option<ProgressFn<'a>>,
    stamp: chrono::DateTime<Utc>,
    previous_state: &str,
) -> Result<ComputerRef, ReplaceError> {
    let adapter = adapter_context(cx, existing);
    let old_ref = existing
        .provider_ref
        .as_ref()
        .map(|_| existing.computer_ref());
    let mut torn_down = false;
    let outcome = replace_teardown(
        deps,
        existing,
        mode,
        cx,
        &adapter,
        old_ref.as_ref(),
        stamp,
        progress,
        &mut torn_down,
    )
    .await;
    match outcome {
        Ok(()) => {
            computer_runs::record_computer_run_end(
                &deps.pool,
                &existing.id,
                existing.running_since,
                RUN_END_REPLACED,
            )
            .await;
            end_teaching(deps, existing.control_lease_id.as_deref()).await?;
            provision(deps, &existing.id, cx, control_holder, progress)
                .await
                .map_err(ReplaceError::Start)
        }
        Err(error) => {
            let failed_state = if previous_state == "quarantined" {
                "quarantined"
            } else if previous_state == "running" && !torn_down {
                "running"
            } else {
                "error"
            };
            if let Err(record_error) = computer_rows::fail_replace_state(
                &deps.pool,
                &existing.id,
                stamp,
                existing.maintenance_id.as_deref(),
                failed_state,
            )
            .await
            {
                tracing::error!("replace failure record: {record_error}");
            }
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn replace_teardown(
    deps: &ComputerDeps,
    existing: &ComputerRow,
    mode: &ReplaceMode,
    cx: &StartContext,
    adapter: &rakazo_adapters::types::AdapterContext,
    old_ref: Option<&ComputerRef>,
    stamp: chrono::DateTime<Utc>,
    progress: Option<ProgressFn<'_>>,
    torn_down: &mut bool,
) -> Result<(), ReplaceError> {
    if let Some(old) = old_ref
        && (matches!(mode, ReplaceMode::Update { .. })
            || (existing.state == "running" && matches!(mode, ReplaceMode::Recover)))
    {
        if let Some(emit) = progress {
            emit(ProgressStage::Saving).await;
        }
        let checkpointed_at = claims::cut_to_ms(Utc::now());
        let exported = AtomicBool::new(false);
        match checkpoint_workspace(deps, existing, old, cx, &exported).await {
            Ok(revision) => {
                if let Some(revision) = revision {
                    let recorded = computer_rows::record_home_revision_claimed(
                        &deps.pool,
                        &existing.id,
                        stamp,
                        &revision,
                        checkpointed_at,
                    )
                    .await?;
                    if !recorded {
                        return Err(ReplaceError::Busy("revision_record_lost"));
                    }
                }
            }
            Err(error) => {
                let gone = matches!(&error, SaveError::Sandbox(inner) if is_sandbox_gone(inner));
                if exported.load(Ordering::SeqCst)
                    || (!gone && !matches!(mode, ReplaceMode::Recover))
                {
                    return Err(ReplaceError::Save(error));
                }
                tracing::warn!(
                    computer_id = %existing.id,
                    action = ?mode,
                    reason = if gone { "sandbox_gone" } else { "checkpoint_failed" },
                    "computer checkpoint skipped"
                );
            }
        }
    }
    if let Some(emit) = progress {
        emit(ProgressStage::Recreating).await;
    }
    *torn_down = true;
    if let Some(old) = old_ref {
        let _ = deps.sandbox.release_screen(old, adapter).await;
        match deps
            .sandbox
            .destroy(old, adapter, matches!(mode, ReplaceMode::Recover))
            .await
        {
            Ok(()) => {}
            Err(error) if is_sandbox_gone(&error) => {}
            Err(error) => return Err(ReplaceError::Sandbox(error)),
        }
    }
    let settled = computer_rows::settle_replace(
        &deps.pool,
        &existing.id,
        stamp,
        existing.maintenance_id.as_deref(),
    )
    .await?;
    if !settled {
        return Err(ReplaceError::Busy("settle_lost"));
    }
    Ok(())
}
