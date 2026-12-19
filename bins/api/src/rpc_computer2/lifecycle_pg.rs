//! `computer.boot` / `stop` / `reset` over the shared
//! lifecycle library (TOOL-27): access checks and answers
//! stay the API's (T2), the machine work is
//! `rakazo_computers::{start::provision, stop, replace}`.

use std::sync::Arc;

use chrono::Utc;
use serde_json::Value;

use rakazo_adapters::computers::{SandboxError, SandboxProvider};
use rakazo_adapters::types::{AbortSignal, AdapterContext};
use rakazo_computers::home::LocalHomeStore;
use rakazo_computers::replace::{ReplaceError, ReplaceMode, replace};
use rakazo_computers::start::{
    AllowAllLimits, ComputerDeps, ControlHolder, StartContext, StartError, provision,
};
use rakazo_db::computer_rows::{self, ComputerRow};
use rakazo_db::queue::PgJobQueue;

use super::{
    Actor, BotIdInput, PgComputerStore, RepairTargetInput, assert_not_another_persons_control,
    assert_repair_target, conflict, entity_not_found, parse, pg_db_err, unique_pg_id,
};

/// Map a library start failure to the API's answers.
fn map_start_error(error: StartError) -> super::RpcError {
    match error {
        StartError::Busy(_) => conflict("Computer is busy"),
        StartError::RecoveryRequired => {
            conflict("This computer stopped working. Recover the computer to rebuild it.")
        }
        StartError::AllowanceUsed => conflict("No computer hours left."),
        StartError::Cancelled => conflict("Computer is busy"),
        StartError::Sandbox(SandboxError::ComputerNotFound) => super::RpcError {
            code: "NOT_FOUND",
            message: "Computer no longer exists".to_owned(),
            status: 404,
        },
        StartError::Sandbox(SandboxError::ProvisionLimitReached(message)) => super::RpcError {
            code: "TOO_MANY_REQUESTS",
            message,
            status: 429,
        },
        StartError::Sandbox(inner) => super::RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: inner.to_string(),
            status: 500,
        },
        StartError::Storage(inner) => pg_db_err(inner),
        StartError::Io(inner) => super::RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: inner.to_string(),
            status: 500,
        },
        StartError::Aggregate(message) => super::RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message,
            status: 500,
        },
    }
}

/// Map a db-layer failure to the API's answers.
fn db_err(error: rakazo_db::error::DbError) -> super::RpcError {
    match error {
        rakazo_db::error::DbError::Sqlx(inner) => pg_db_err(inner),
        other => super::RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: other.to_string(),
            status: 500,
        },
    }
}

/// Map a replacement failure to the API's answers.
fn map_replace_error(error: ReplaceError) -> super::RpcError {
    match error {
        ReplaceError::Busy(_) | ReplaceError::SpaceDeleting => conflict("Computer is busy"),
        ReplaceError::Start(inner) => map_start_error(inner),
        ReplaceError::Sandbox(SandboxError::ComputerNotFound) => super::RpcError {
            code: "NOT_FOUND",
            message: "Computer no longer exists".to_owned(),
            status: 404,
        },
        ReplaceError::Sandbox(inner) => super::RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: inner.to_string(),
            status: 500,
        },
        ReplaceError::Storage(inner) => pg_db_err(inner),
        ReplaceError::Save(inner) => super::RpcError {
            code: "CONFLICT",
            message: inner.to_string(),
            status: 409,
        },
    }
}

fn start_cx(operation_id: String, actor: &Actor, bot_id: &str) -> StartContext {
    StartContext {
        operation_id,
        user_id: actor.user_id.as_str().to_owned(),
        run: None,
        bot_id: Some(bot_id.to_owned()),
        lease: None,
        hand_back_idle_takeover: false,
        signal: AbortSignal::new(),
    }
}

fn adapter_for(cx: &StartContext, row: &ComputerRow) -> AdapterContext {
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
    adapter.signal = cx.signal.clone();
    adapter
}

/// A pool on the store's own connection options whose
/// connections carry the system row-security context at
/// session level, so the shared lifecycle library's
/// pool-direct writes hold under the runtime login (the
/// per-operation form is `system_tx::begin`).
async fn system_pool(base: &sqlx::PgPool) -> Result<sqlx::PgPool, sqlx::Error> {
    use sqlx::ConnectOptions as _;
    let options = (*base.connect_options()).clone();
    let url = options.to_url_lossy();
    let key = rakazo_db::row_security::rls_bypass_key(Some(url.as_str()));
    let context = rakazo_db::row_security::DbContext::system("computer lifecycle");
    let settings = rakazo_db::row_security::settings_for(Some(&context), &key);
    let [space_id, user_id, bypass, bypass_key] = settings.params();
    let (space_id, user_id, bypass, bypass_key) = (
        space_id.to_owned(),
        user_id.to_owned(),
        bypass.to_owned(),
        bypass_key.to_owned(),
    );
    sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _meta| {
            let space_id = space_id.clone();
            let user_id = user_id.clone();
            let bypass = bypass.clone();
            let bypass_key = bypass_key.clone();
            Box::pin(async move {
                sqlx::query(
                    "SELECT set_config('app.space_id', $1, false), \
                     set_config('app.user_id', $2, false), \
                     set_config('app.rls_bypass', $3, false), \
                     set_config('app.rls_bypass_key', $4, false), \
                     set_config('app.vault_access_version', '1', false)",
                )
                .bind(space_id)
                .bind(user_id)
                .bind(bypass)
                .bind(bypass_key)
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
}

impl PgComputerStore {
    /// The shared lifecycle dependencies, built once
    /// (mirrors the screen procedures' sandbox).
    pub(super) async fn lifecycle(&self) -> Result<Arc<ComputerDeps>, super::RpcError> {
        self.lifecycle_cell
            .get_or_init(|| async {
                let env_map: std::collections::HashMap<String, String> = std::env::vars().collect();
                let sandbox_env = rakazo_computers::SandboxEnv::new(
                    rakazo_adapters::sandbox::provider_env::resolve_sandbox_provider(&env_map),
                    rakazo_adapters::sandbox::provider_env::sandbox_provider_options_from_env(
                        &env_map,
                    )
                    .map_err(|error| error.to_string())?,
                );
                let secrets = rakazo_db::secrets::SecretStore::from_process_env()
                    .ok()
                    .map(Arc::new);
                let system_pool = system_pool(&self.pool)
                    .await
                    .map_err(|error| error.to_string())?;
                let sandbox = rakazo_computers::create_run_sandbox(
                    Some(system_pool.clone()),
                    secrets,
                    &sandbox_env,
                )
                .await
                .map_err(|error| error.to_string())?;
                let data_dir = std::env::var("DATA_DIR")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| "./data".to_string());
                Ok(Arc::new(ComputerDeps {
                    pool: system_pool.clone(),
                    sandbox: Arc::new(sandbox),
                    home: Arc::new(LocalHomeStore::new(data_dir.into())),
                    limits: Arc::new(AllowAllLimits),
                    jobs: Arc::new(PgJobQueue::new(system_pool)),
                    ring: rakazo_auth::content_rows::ContentKeyRing::from_process_env()
                        .map(Arc::new),
                }))
            })
            .await
            .clone()
            .map_err(|message| super::RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message,
                status: 500,
            })
    }

    async fn reload_status(&self, actor: &Actor, bot_id: &str) -> Result<Value, super::RpcError> {
        let mut tx = self.begin_system("read a bot computer status").await?;
        let loaded = self.load_record(&mut tx, actor, bot_id, false).await?;
        tx.rollback().await.ok();
        let (_, snapshot) =
            loaded.ok_or_else(|| entity_not_found("computer.status", "bot", bot_id))?;
        Ok(self.status_value(&snapshot, actor.user_id.as_str()))
    }

    async fn bot_row(
        &self,
        actor: &Actor,
        bot_id: &str,
        procedure: &'static str,
    ) -> Result<(ComputerRow, super::ComputerRecord), super::RpcError> {
        let mut tx = self.begin_system("resolve a bot computer").await?;
        let loaded = self.load_record(&mut tx, actor, bot_id, false).await?;
        let (row_id, snapshot) =
            loaded.ok_or_else(|| entity_not_found(procedure, "bot", bot_id))?;
        let row = computer_rows::computer_row_in(&mut tx, &row_id)
            .await
            .map_err(db_err)?
            .ok_or_else(|| entity_not_found(procedure, "bot", bot_id))?;
        tx.rollback().await.ok();
        Ok((row, snapshot))
    }

    /// `computer.boot` on the shared lifecycle (T27-15):
    /// a confirmed-running machine only gets its layout
    /// and sleep schedule; anything else provisions.
    pub(super) async fn pg_boot_lifecycle(
        &self,
        actor: &Actor,
        input: &Value,
    ) -> Result<Value, super::RpcError> {
        let parsed: BotIdInput = parse(input, "computer.boot")?;
        let viewer = actor.user_id.as_str();
        // Existence and space resolve inside a system
        // transaction (the runtime login sees no rows
        // pool-direct); fixture bots keep delegating.
        let (bot_exists, bot_space) = {
            let mut read_tx = self.begin_system("resolve a bot computer space").await?;
            let bot_exists: Option<String> =
                sqlx::query_scalar(r#"SELECT "id" FROM "bots" WHERE "id" = $1"#)
                    .bind(parsed.bot_id.as_str())
                    .fetch_optional(&mut *read_tx)
                    .await
                    .map_err(pg_db_err)?;
            let bot_space = match &bot_exists {
                Some(_) => {
                    self.bot_space(
                        &mut read_tx,
                        parsed.bot_id.as_str(),
                        actor.space_id.as_str(),
                    )
                    .await?
                }
                None => String::new(),
            };
            read_tx.rollback().await.ok();
            (bot_exists, bot_space)
        };
        if bot_exists.is_none() {
            return self
                .inner
                .dispatch_as("computer", "boot", input, viewer)
                .await;
        }
        self.ensure_record(actor, parsed.bot_id.as_str(), &bot_space)
            .await?;
        let (row, _) = self
            .bot_row(actor, parsed.bot_id.as_str(), "computer.boot")
            .await?;
        let deps = self.lifecycle().await?;
        let cx = start_cx(unique_pg_id("boot"), actor, parsed.bot_id.as_str());
        if row.state == "running" && row.provider_ref.is_some() {
            let reference = row.computer_ref();
            let adapter = adapter_for(&cx, &row);
            match rakazo_computers::layout::ensure_workspace_layout(
                &*deps.sandbox,
                &reference,
                &row.scope,
                Some(parsed.bot_id.as_str()),
                &adapter,
            )
            .await
            {
                Ok(()) => {
                    rakazo_computers::control::schedule_computer_sleep(&deps.jobs, &row.id).await;
                    return self.reload_status(actor, parsed.bot_id.as_str()).await;
                }
                Err(error) if rakazo_computers::stop::is_sandbox_gone(&error) => {
                    // The sandbox is gone: clear the reference
                    // so provision restores the saved home.
                    let _ = sqlx::query(
                        r#"UPDATE computers SET "providerRef" = NULL, state = 'stopped'
                           WHERE id = $1 AND state = 'running'
                             AND "providerRef" IS NOT DISTINCT FROM $2"#,
                    )
                    .bind(&row.id)
                    .bind(row.provider_ref.as_deref())
                    .execute(&deps.pool)
                    .await;
                }
                Err(error) => return Err(map_start_error(StartError::Sandbox(error))),
            }
        }
        provision(&deps, &row.id, &cx, ControlHolder::None, None)
            .await
            .map_err(map_start_error)?;
        rakazo_computers::control::schedule_computer_sleep(&deps.jobs, &row.id).await;
        rakazo_db::space_changes::publish(
            &self.pool,
            actor.space_id.as_str(),
            rakazo_contracts::spaces::SpaceChangeKind::ComputerUpdates,
        )
        .await;
        self.reload_status(actor, parsed.bot_id.as_str()).await
    }

    /// `computer.reset` on the shared lifecycle (T27-15):
    /// the hand-back replace with the assigned-bot fence
    /// when an expected computer id was sent.
    pub(super) async fn pg_reset(
        &self,
        actor: &Actor,
        input: &Value,
    ) -> Result<Value, super::RpcError> {
        let parsed: RepairTargetInput = parse(input, "computer.reset")?;
        let (row, snapshot) = self
            .bot_row(actor, parsed.bot_id.as_str(), "computer.reset")
            .await?;
        assert_repair_target(&snapshot, parsed.expected_computer_id.as_ref())?;
        assert_not_another_persons_control(&snapshot, actor.user_id.as_str())?;
        let deps = self.lifecycle().await?;
        let mut cx = start_cx(unique_pg_id("reset"), actor, parsed.bot_id.as_str());
        cx.hand_back_idle_takeover = true;
        replace(
            &deps,
            &row.id,
            ReplaceMode::Reset,
            &cx,
            ControlHolder::None,
            None,
            parsed.expected_computer_id.is_some(),
        )
        .await
        .map_err(map_replace_error)?;
        rakazo_computers::control::schedule_computer_sleep(&deps.jobs, &row.id).await;
        self.reload_status(actor, parsed.bot_id.as_str()).await
    }

    /// `computer.stop` on the shared lifecycle (T27-6):
    /// claim, foreign-run check, lease expiry, save+stop
    /// through the library, settle, run end, teaching end.
    pub(super) async fn pg_stop_lifecycle(
        &self,
        actor: &Actor,
        input: &Value,
    ) -> Result<Value, super::RpcError> {
        let parsed: BotIdInput = parse(input, "computer.stop")?;
        let (row, snapshot) = self
            .bot_row(actor, parsed.bot_id.as_str(), "computer.stop")
            .await?;
        assert_not_another_persons_control(&snapshot, actor.user_id.as_str())?;
        let deps = self.lifecycle().await?;
        let cx = start_cx(unique_pg_id("stop"), actor, parsed.bot_id.as_str());
        let adapter = adapter_for(&cx, &row);
        if row.state == "quarantined" {
            if row.provider_ref.is_some() {
                let reference = row.computer_ref();
                deps.sandbox
                    .stop(&reference, &adapter, false)
                    .await
                    .map_err(|error| map_start_error(StartError::Sandbox(error)))?;
            }
            return self.reload_status(actor, parsed.bot_id.as_str()).await;
        }
        let now = rakazo_computers::claims::cut_to_ms(Utc::now());
        let stamp = rakazo_computers::claims::claim_stamp(row.updated_at, now);
        let claimed = computer_rows::claim_suspending_stop(
            &deps.pool,
            &row,
            stamp,
            parsed.bot_id.as_str(),
            now,
        )
        .await
        .map_err(db_err)?;
        if !claimed {
            return Err(conflict("Computer is busy"));
        }
        // Another bot's run using this computer refuses the
        // stop (TS `computerUsingRuns`); the claim reverts.
        let other_run: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (
                 SELECT 1 FROM "runs" r
                 JOIN "bots" b ON b."id" = r."botId" AND b."computerId" = $1
                 JOIN "threads" t ON t."id" = r."threadId" AND t."memberUserId" IS NULL
                 WHERE r."botId" <> $2
                   AND r.status IN ('queued', 'leased', 'running', 'waiting_input', 'waiting_takeover')
                   AND (r.trigger <> 'helper'
                        OR (r."computerUseStartedAt" IS NOT NULL AND r."leaseExpiresAt" > now()))
               )"#,
        )
        .bind(&row.id)
        .bind(parsed.bot_id.as_str())
        .fetch_one(&deps.pool)
        .await
        .map_err(pg_db_err)?;
        if other_run {
            computer_rows::revert_suspending(&deps.pool, &row.id, stamp, &row.state)
                .await
                .map_err(db_err)?;
            return Err(conflict("Other Team bots are still using this computer"));
        }
        computer_rows::expire_execution_leases(&deps.pool, &row.id, parsed.bot_id.as_str())
            .await
            .map_err(db_err)?;
        let control_lease_id = row.control_lease_id.clone();
        let outcome = stop_claimed(&deps, &row, &cx, &adapter).await;
        match outcome {
            Ok(end_reason) => {
                let settled = computer_rows::settle_stop(
                    &deps.pool,
                    &row.id,
                    stamp,
                    row.provider_ref.as_deref(),
                    &row.kind,
                )
                .await
                .map_err(db_err)?;
                if !settled {
                    return self.reload_status(actor, parsed.bot_id.as_str()).await;
                }
                rakazo_db::computer_runs::record_computer_run_end(
                    &deps.pool,
                    &row.id,
                    row.running_since,
                    end_reason,
                )
                .await;
                if let Some(lease_id) = &control_lease_id {
                    let mut tx = deps.pool.begin().await.map_err(pg_db_err)?;
                    let drafted =
                        rakazo_db::computer_control::draft_recordings_of_lease(&mut tx, lease_id)
                            .await;
                    match drafted {
                        Ok(_) => {
                            tx.commit().await.map_err(pg_db_err)?;
                        }
                        Err(error) => {
                            tx.rollback().await.ok();
                            return Err(map_start_error(StartError::from(error)));
                        }
                    }
                }
            }
            Err(failure) => {
                // A failed save, or a stop the provider put
                // off, leaves the computer up: hand it back
                // to idle sleep instead of hiding it as error.
                let still_up = failure.still_up;
                let target = if still_up {
                    row.state.as_str()
                } else {
                    "error"
                };
                let _ = computer_rows::revert_suspending(&self.pool, &row.id, stamp, target).await;
                if still_up {
                    rakazo_computers::control::schedule_computer_sleep(&deps.jobs, &row.id).await;
                }
                return Err(failure.error);
            }
        }
        if let Some(lease_id) = &control_lease_id {
            let key = format!("computer.control-expire:{}:{lease_id}", row.id);
            let _ = deps.jobs.cancel(&key).await;
        }
        self.reload_status(actor, parsed.bot_id.as_str()).await
    }
}

struct StopFailure {
    still_up: bool,
    error: super::RpcError,
}

/// The claimed stop's machine work (T27-6): stopped or
/// suspended machines stop directly (already saved); a
/// running one saves first. A gone sandbox settles as
/// `gone`; a save failure before any stop leaves the
/// computer up.
async fn stop_claimed(
    deps: &ComputerDeps,
    row: &ComputerRow,
    cx: &StartContext,
    adapter: &AdapterContext,
) -> Result<&'static str, StopFailure> {
    use rakazo_computers::save::SaveError;
    use rakazo_computers::stop::{StopError, checkpoint_and_stop, is_sandbox_gone};
    if row.provider_ref.is_none() {
        return Ok("stopped");
    }
    let reference = row.computer_ref();
    let stopped_already = matches!(row.state.as_str(), "stopped" | "suspended");
    let result = if stopped_already {
        deps.sandbox
            .stop(&reference, adapter, false)
            .await
            .map_err(StopError::Sandbox)
    } else {
        checkpoint_and_stop(deps, row, &reference, cx).await
    };
    match result {
        Ok(()) => Ok("stopped"),
        Err(StopError::Sandbox(error)) if is_sandbox_gone(&error) => Ok("gone"),
        Err(StopError::Save(SaveError::Sandbox(error))) if is_sandbox_gone(&error) => Ok("gone"),
        Err(StopError::Save(SaveError::Sandbox(error))) => Err(StopFailure {
            // The save failed before any stop was attempted.
            still_up: true,
            error: map_start_error(StartError::Sandbox(error)),
        }),
        Err(StopError::Save(SaveError::FailedDisk)) => Err(StopFailure {
            still_up: true,
            error: super::RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "The computer's files could not be saved".to_owned(),
                status: 500,
            },
        }),
        Err(StopError::Save(SaveError::TooLargeBytes)) => Err(StopFailure {
            still_up: true,
            error: super::RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "The computer's files are too large to save".to_owned(),
                status: 500,
            },
        }),
        Err(StopError::Save(SaveError::TooLargeFiles)) => Err(StopFailure {
            still_up: true,
            error: super::RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "The computer has too many files to save".to_owned(),
                status: 500,
            },
        }),
        Err(StopError::Save(SaveError::Storage(inner))) => Err(StopFailure {
            still_up: true,
            error: map_start_error(StartError::from(inner)),
        }),
        Err(StopError::Save(SaveError::Io(inner))) => Err(StopFailure {
            still_up: true,
            error: super::RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: inner.to_string(),
                status: 500,
            },
        }),
        Err(StopError::Sandbox(error)) => Err(StopFailure {
            still_up: matches!(error, SandboxError::UnsafeStop(_)),
            error: map_start_error(StartError::Sandbox(error)),
        }),
    }
}
