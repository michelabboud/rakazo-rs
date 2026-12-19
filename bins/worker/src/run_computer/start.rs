//! Starting the run's computer (TOOL-43): lease,
//! provision, disk record, sleep, browser routing and
//! recent files, in that order (T43-9). TS:
//! `prepareRunComputer`'s lazy start in
//! `run-assembly-capabilities.ts`, `recordComputerDisk`
//! in `computer-disk.ts`, and `runBrowserRouting` in
//! `run-browser-routing.ts`.

use std::sync::Arc;

use chrono::Utc;
use rakazo_adapters::computers::{
    CommandRequest, ComputerRef, ProcessEvent, SandboxError, SandboxProvider,
};
use rakazo_computers::leases::{RunLeaseInput, wait_for_run_lease};
use rakazo_computers::start::{
    ComputerDeps, ControlHolder, RunLeaseRef, StartContext, StartError, provision,
};
use rakazo_db::computer_rows::ComputerRow;
use rakazo_db::error::DbError;
use sqlx::PgPool;

use super::{Inner, ReadyComputer, StartFailure, WorkspaceScope, files};

/// The computer a run works on (TS `runComputerTarget`):
/// its bot's, or in a member's private chat with a
/// private bot, that member's own.
#[derive(Clone, Debug)]
pub struct ComputerTarget {
    pub computer_id: String,
    pub scope: String,
}

/// Resolve the run's computer target, or `None` when the
/// bot has none here (a private bot outside a member
/// chat, or a member whose computer was never made).
pub(crate) async fn resolve_target(inner: &Inner) -> Result<Option<ComputerTarget>, DbError> {
    let pool = &inner.deps().pool;
    let bot: Option<(Option<String>, String, Option<String>)> = sqlx::query_as(
        r#"SELECT b."computerId", b."conversationMode", c.scope
           FROM bots b LEFT JOIN computers c ON c.id = b."computerId"
           WHERE b.id = $1"#,
    )
    .bind(&inner.spec.bot_id)
    .fetch_optional(pool)
    .await?;
    let Some((computer_id, mode, scope)) = bot else {
        return Err(DbError::Sqlx(sqlx::Error::RowNotFound));
    };
    if mode != "private" {
        return Ok(match (computer_id, scope) {
            (Some(id), Some(scope)) => Some(ComputerTarget {
                computer_id: id,
                scope,
            }),
            _ => None,
        });
    }
    let Some(member) = private_member(pool, inner).await? else {
        return Ok(None);
    };
    let key = format!("member:{}:{member}", inner.spec.bot_id);
    let row: Option<(String, String)> =
        sqlx::query_as(r#"SELECT id, scope FROM computers WHERE "scopeKey" = $1"#)
            .bind(&key)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(computer_id, scope)| ComputerTarget { computer_id, scope }))
}

async fn private_member(pool: &PgPool, inner: &Inner) -> Result<Option<String>, DbError> {
    let thread: Option<(Option<String>, Option<String>)> =
        sqlx::query_as(r#"SELECT "memberUserId", "helperBotId" FROM threads WHERE id = $1"#)
            .bind(&inner.spec.thread_id)
            .fetch_optional(pool)
            .await?;
    let Some((member, helper)) = thread else {
        return Ok(None);
    };
    if let Some(member) = member {
        return Ok(Some(member));
    }
    if helper.is_none() {
        return Ok(None);
    }
    let Some(source) = inner.spec.source_message_id.as_deref() else {
        return Ok(None);
    };
    let member: Option<Option<String>> = sqlx::query_scalar(
        r#"SELECT t."memberUserId" FROM messages m
           JOIN threads t ON t.id = m."threadId" WHERE m.id = $1"#,
    )
    .bind(source)
    .fetch_optional(pool)
    .await?;
    Ok(member.flatten())
}

fn failure(message: impl Into<String>) -> Arc<StartFailure> {
    Arc::new(StartFailure(message.into()))
}

/// What a run says when its computer failed (TS
/// `computerRunError`): the recovery and damaged texts
/// stand, the known provider texts pass through, and
/// everything else reads as a start failure.
fn map_start_error(error: &StartError) -> String {
    match error {
        StartError::RecoveryRequired => {
            rakazo_contracts::runs::COMPUTER_RECOVERY_REQUIRED_ERROR.to_owned()
        }
        StartError::AllowanceUsed => error.to_string(),
        StartError::Sandbox(SandboxError::Damaged) => {
            rakazo_contracts::runs::COMPUTER_DAMAGED_ERROR.to_owned()
        }
        StartError::Aggregate(text) => {
            if text.contains(rakazo_contracts::runs::COMPUTER_RECOVERY_REQUIRED_ERROR) {
                rakazo_contracts::runs::COMPUTER_RECOVERY_REQUIRED_ERROR.to_owned()
            } else if text.contains(rakazo_contracts::runs::COMPUTER_DAMAGED_ERROR) {
                rakazo_contracts::runs::COMPUTER_DAMAGED_ERROR.to_owned()
            } else {
                text.clone()
            }
        }
        other => {
            let text = other.to_string();
            let known = [
                rakazo_contracts::runs::COMPUTER_RATE_LIMIT_ERROR,
                rakazo_contracts::runs::COMPUTER_PROVIDER_UNAVAILABLE_ERROR,
                rakazo_contracts::runs::COMPUTER_UNRESPONSIVE_ERROR,
                rakazo_contracts::runs::COMPUTER_START_FAILED_ERROR,
            ];
            if known.contains(&text.as_str()) {
                text
            } else {
                rakazo_contracts::runs::COMPUTER_START_FAILED_ERROR.to_owned()
            }
        }
    }
}

pub(crate) fn start_context(
    inner: &Inner,
    lease: &Option<rakazo_computers::leases::ExecutionLease>,
) -> StartContext {
    StartContext {
        operation_id: format!("{}:computer", inner.spec.run_id),
        user_id: inner.spec.user_id.clone(),
        run: Some(RunLeaseRef {
            run_id: inner.spec.run_id.clone(),
            fence: i64::from(inner.spec.fence),
        }),
        bot_id: Some(inner.spec.bot_id.clone()),
        lease: lease.clone(),
        hand_back_idle_takeover: false,
        signal: inner.spec.signal.clone(),
    }
}

/// The lazy start (T43-9): lease, provision with the
/// bot holding the screen, disk record in the
/// background, the sleep plan, browser routing, then
/// the recent files.
pub(crate) async fn start_inner(inner: &Arc<Inner>) -> Result<ReadyComputer, Arc<StartFailure>> {
    let deps = inner.deps();
    let target = resolve_target(inner)
        .await
        .map_err(|_| failure(rakazo_contracts::runs::COMPUTER_START_FAILED_ERROR))?;
    let Some(target) = target else {
        return Err(failure("Bot has no computer"));
    };
    let input = RunLeaseInput {
        computer_id: &target.computer_id,
        bot_id: &inner.spec.bot_id,
        run_id: &inner.spec.run_id,
        owned: rakazo_db::computer_leases::OwnedRun {
            worker_id: &inner.spec.worker_id,
            fence: inner.spec.fence,
        },
    };
    let lease = wait_for_run_lease(&deps.pool, &input, &inner.spec.signal)
        .await
        .map_err(|error| match error {
            rakazo_computers::leases::WaitError::Changed => failure(error.to_string()),
            rakazo_computers::leases::WaitError::Cancelled => {
                failure(rakazo_contracts::runs::COMPUTER_START_FAILED_ERROR)
            }
            rakazo_computers::leases::WaitError::Storage(_) => {
                failure(rakazo_contracts::runs::COMPUTER_START_FAILED_ERROR)
            }
        })?;
    *inner.spec.lease_cell.lock().expect("lease cell") = Some(lease.clone());
    let cx = start_context(inner, &Some(lease.clone()));
    let reference = provision(&deps, &target.computer_id, &cx, ControlHolder::Bot, None)
        .await
        .map_err(|error| failure(map_start_error(&error)))?;
    let row = rakazo_db::computer_rows::computer_row(&deps.pool, &target.computer_id)
        .await
        .ok()
        .flatten()
        .ok_or_else(|| failure(rakazo_contracts::runs::COMPUTER_START_FAILED_ERROR))?;
    record_disk(deps.clone(), &row, &reference, &cx);
    let routine_fresh = inner.spec.trigger == "routine" && reference.fresh == Some(true);
    if routine_fresh {
        rakazo_computers::control::schedule_computer_sleep_at(
            &deps.jobs,
            &target.computer_id,
            Some(rakazo_computers::control::routine_sleep_not_after(
                rakazo_computers::claims::cut_to_ms(Utc::now()),
            )),
        )
        .await;
    } else {
        rakazo_computers::control::schedule_computer_sleep(&deps.jobs, &target.computer_id).await;
    }
    browser_route(inner, &deps, &row, &reference, &cx).await?;
    let scope = WorkspaceScope::parse(&row.scope).unwrap_or(WorkspaceScope::Dedicated);
    let ready = ReadyComputer {
        reference: reference.clone(),
        row: row.clone(),
        scope,
        lease: Some(lease),
    };
    // Every start copies the recent files again; they
    // need no checkpoint, and failures log and skip.
    files::materialize_recent(&inner.spec, &deps, &ready, &inner.spec.recent_blocks).await;
    Ok(ready)
}

/// Measure the disk in the background and store it while
/// the same machine still runs (TS `recordComputerDisk`).
fn record_disk(
    deps: Arc<ComputerDeps>,
    row: &ComputerRow,
    reference: &ComputerRef,
    cx: &StartContext,
) {
    let adapter = rakazo_computers::start::adapter_context(cx, row);
    let computer_id = row.id.clone();
    let provider_ref = reference.provider_ref.clone();
    let reference = reference.clone();
    tokio::spawn(async move {
        let Some((used, free)) = measure_disk(&deps, &reference, &adapter).await else {
            return;
        };
        let total = used + free;
        let percent = if total > 0 {
            Some((used * 100 + total - 1) / total)
        } else {
            None
        };
        let result = if percent.is_some_and(|percent| percent < 90) {
            sqlx::query(
                r#"UPDATE computers
                   SET "diskUsedBytes" = $1, "diskFreeBytes" = $2, "diskDismissedPercent" = NULL
                   WHERE id = $3 AND state = 'running' AND "providerRef" = $4"#,
            )
            .bind(used)
            .bind(free)
            .bind(&computer_id)
            .bind(&provider_ref)
            .execute(&deps.pool)
            .await
        } else {
            sqlx::query(
                r#"UPDATE computers
                   SET "diskUsedBytes" = $1, "diskFreeBytes" = $2
                   WHERE id = $3 AND state = 'running' AND "providerRef" = $4"#,
            )
            .bind(used)
            .bind(free)
            .bind(&computer_id)
            .bind(&provider_ref)
            .execute(&deps.pool)
            .await
        };
        if let Err(error) = result {
            tracing::warn!(reason = %error, "computer.disk_record_failed");
        }
    });
}

async fn measure_disk(
    deps: &ComputerDeps,
    reference: &ComputerRef,
    adapter: &rakazo_adapters::types::AdapterContext,
) -> Option<(i64, i64)> {
    let capabilities =
        rakazo_adapters::computer_providers::sandbox_kind_capabilities(&reference.kind);
    if capabilities.native_shell || capabilities.unavailable.is_some() {
        return None;
    }
    let request = CommandRequest {
        argv: vec!["df".to_owned(), "-Pk".to_owned(), ".".to_owned()],
        cwd: Some(".".to_owned()),
        timeout_ms: Some(5_000),
        ..Default::default()
    };
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        deps.sandbox.execute(reference, request, adapter),
    )
    .await
    .ok()?
    .ok()?;
    let mut stdout = String::new();
    let mut exit: Option<i32> = None;
    for event in &events {
        match event {
            ProcessEvent::Stdout { data } => stdout.push_str(data),
            ProcessEvent::Exit { code } => exit = Some(*code),
            ProcessEvent::Stderr { .. } => {}
        }
    }
    (exit == Some(0)).then(|| parse_df(&stdout)).flatten()
}

/// `df -Pk` prints a header and one line whose fields at
/// -4 and -3 are used and free KiB (TS `parseDf`).
fn parse_df(output: &str) -> Option<(i64, i64)> {
    let last = output.trim().lines().last()?.trim();
    let fields: Vec<&str> = last.split_whitespace().collect();
    if fields.len() < 6 {
        return None;
    }
    let used: i64 = fields[fields.len() - 4].parse().ok()?;
    let free: i64 = fields[fields.len() - 3].parse().ok()?;
    Some((used * 1024, free * 1024))
}

const BROWSER_EGRESS_RUN_TRIGGERS: &[&str] = &["user", "routine", "follow_up"];
const BROWSER_EGRESS_UNAVAILABLE: &str = "The bot's computer could not set up browser routing. Try again or select Use cloud only in Browser routing.";
const BROWSER_EGRESS_UNAVAILABLE_PLAIN: &str = "The paired computer is unavailable for this run's browser route. Reconnect it or select Use cloud only in Browser routing.";

async fn mark_route(
    pool: &PgPool,
    inner: &Inner,
    route: &str,
    device: Option<&str>,
) -> Result<bool, DbError> {
    let done = sqlx::query(
        r#"UPDATE runs
           SET "browserEgressRoute" = $1, "browserEgressDeviceId" = $2
           WHERE id = $3 AND status = 'running'
             AND "leaseOwner" = $4 AND "leaseFence" = $5"#,
    )
    .bind(route)
    .bind(device)
    .bind(&inner.spec.run_id)
    .bind(&inner.spec.worker_id)
    .bind(inner.spec.fence)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

async fn read_approval(
    pool: &PgPool,
    inner: &Inner,
) -> Option<rakazo_contracts::computers::BrowserEgressApproval> {
    let stored: Option<serde_json::Value> = sqlx::query_scalar(
        r#"SELECT "browserEgress" FROM bots
           WHERE id = $1 AND "userId" = $2 AND "archivedAt" IS NULL"#,
    )
    .bind(&inner.spec.bot_id)
    .bind(&inner.spec.bot_owner_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    stored.and_then(|value| rakazo_contracts::browser_egress::approval_of(&value))
}

/// Browser routing through the person's own computer
/// (T43-14): plan the route at the start, then install
/// it on the sandbox or record the cloud fallback. The
/// check carries a two-second budget; its failure warns
/// once and the run goes on. Only a stop of the run
/// passes through.
async fn browser_route(
    inner: &Arc<Inner>,
    deps: &Arc<ComputerDeps>,
    row: &ComputerRow,
    reference: &ComputerRef,
    cx: &StartContext,
) -> Result<(), Arc<StartFailure>> {
    let Some(config) = inner.spec.browser_egress.as_ref() else {
        return Ok(());
    };
    let setting = read_approval(&deps.pool, inner).await;
    let stored_route: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        r#"SELECT "browserEgressRoute", "browserEgressDeviceId" FROM runs WHERE id = $1"#,
    )
    .bind(&inner.spec.run_id)
    .fetch_optional(&deps.pool)
    .await
    .ok()
    .flatten();
    let (route_now, route_device) = stored_route.unwrap_or_default();
    let used_desktop = route_now.as_deref() == Some("desktop");
    let used_default = matches!(route_now.as_deref(), Some("default" | "cloud"));
    let interrupted = route_now.as_deref() == Some("installing");
    let eligible = inner.spec.user_id == inner.spec.bot_owner_id
        && !inner
            .non_owner_chat
            .load(std::sync::atomic::Ordering::SeqCst)
        && row.scope == "dedicated"
        && BROWSER_EGRESS_RUN_TRIGGERS.contains(&inner.spec.trigger.as_str());
    let requested = setting.is_some()
        && eligible
        && !used_default
        && (!used_desktop
            || setting
                .as_ref()
                .is_some_and(|s| Some(s.settings.device_id.as_str()) == route_device.as_deref()));
    if !requested && !used_desktop && !interrupted {
        if eligible && !used_default {
            if inner.spec.signal.is_aborted() {
                return Err(failure(rakazo_contracts::runs::COMPUTER_START_FAILED_ERROR));
            }
            let _ = mark_route(&deps.pool, inner, "default", None).await;
        }
        return Ok(());
    }
    let issue = |setting: &rakazo_contracts::computers::BrowserEgressApproval| {
        let run = rakazo_db::browser_egress::RouteRun {
            id: inner.spec.run_id.clone(),
            bot_id: inner.spec.bot_id.clone(),
            user_id: inner.spec.user_id.clone(),
            space_id: inner.spec.space_id.clone(),
            fence: i64::from(inner.spec.fence),
            follow_up: inner.spec.trigger == "follow_up",
        };
        let pool = deps.pool.clone();
        let gateway = Arc::clone(&config.gateway);
        let origin = config.web_origin.clone();
        let secret = config.forward_secret.clone();
        async move {
            let _ = setting;
            rakazo_db::browser_egress::route_for_run(&pool, &gateway, &origin, &secret, &run).await
        }
    };
    let mut route = match &setting {
        Some(setting) if requested => {
            match tokio::time::timeout(std::time::Duration::from_secs(2), issue(setting)).await {
                Ok(route) => route,
                Err(_) => {
                    tracing::warn!("browser_routing.preflight_failed");
                    None
                }
            }
        }
        _ => None,
    };
    let mut current = if route.is_some() || used_desktop {
        read_approval(&deps.pool, inner).await
    } else {
        None
    };
    if let Some(approval) = &current
        && !rakazo_db::browser_egress::paired_computer_exists(
            &deps.pool,
            approval.settings.device_id.as_str(),
            &inner.spec.user_id,
        )
        .await
        .unwrap_or(false)
    {
        current = None;
    }
    let mut selected = setting.clone();
    if used_desktop
        && requested
        && let Some(current_approval) = &current
        && current_approval.settings.device_id.as_str() == route_device.as_deref().unwrap_or("")
        && setting
            .as_ref()
            .is_some_and(|s| s.revision != current_approval.revision)
    {
        selected = current.clone();
        route =
            match tokio::time::timeout(std::time::Duration::from_secs(2), issue(current_approval))
                .await
            {
                Ok(route) => route,
                Err(_) => {
                    tracing::warn!("browser_routing.preflight_failed");
                    None
                }
            };
    }
    let approved = route.is_some()
        && selected.is_some()
        && current.as_ref().is_some_and(|current| {
            let selected = selected.as_ref().expect("selected");
            rakazo_contracts::browser_egress::approval_covers_hosts(
                current,
                selected.settings.device_id.as_str(),
                &selected.revision,
                &route.as_ref().expect("route").hosts,
            )
        });
    let mut active = false;
    if approved && let Some(configure) = deps.sandbox.configure_browser_egress() {
        let issued = route.clone().expect("approved route");
        let route = rakazo_adapters::computers::BrowserEgressRoute {
            relay: issued.relay.clone(),
            ticket: issued.ticket.clone(),
            hosts: issued.hosts.clone(),
        };
        if !used_desktop
            && !interrupted
            && !mark_route(&deps.pool, inner, "installing", None)
                .await
                .unwrap_or(false)
        {
            return Err(failure("Run lost its lease before browser route setup."));
        }
        let mut adapter = rakazo_computers::start::adapter_context(cx, row);
        active = configure(reference.clone(), route, adapter.clone()).await;
        if !active {
            adapter.browser_egress_active = true;
            let mut cleanup = adapter.clone();
            cleanup.signal = rakazo_adapters::types::AbortSignal::new();
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                deps.sandbox.release_screen(reference, &cleanup),
            )
            .await;
        }
    }
    if eligible
        && used_desktop
        && current
            .as_ref()
            .is_some_and(|c| Some(c.settings.device_id.as_str()) == route_device.as_deref())
        && !approved
    {
        return Err(failure(BROWSER_EGRESS_UNAVAILABLE_PLAIN));
    }
    if active && let Some(current) = &current {
        let saved = record_desktop_route(deps, inner, current).await;
        if saved {
            rakazo_db::space_changes::publish(
                &deps.pool,
                &inner.spec.space_id,
                rakazo_contracts::spaces::SpaceChangeKind::Runs,
            )
            .await;
            return Ok(());
        }
    }
    if used_desktop || interrupted || active {
        let mut adapter = rakazo_computers::start::adapter_context(cx, row);
        adapter.keep_screen_warm = true;
        adapter.browser_egress_active = true;
        deps.sandbox.release_screen(reference, &adapter).await.ok();
    }
    if mark_route(&deps.pool, inner, "cloud", None)
        .await
        .unwrap_or(false)
    {
        rakazo_db::space_changes::publish(
            &deps.pool,
            &inner.spec.space_id,
            rakazo_contracts::spaces::SpaceChangeKind::Runs,
        )
        .await;
    }
    Ok(())
}

async fn record_desktop_route(
    deps: &Arc<ComputerDeps>,
    inner: &Inner,
    current: &rakazo_contracts::computers::BrowserEgressApproval,
) -> bool {
    let mut tx = match deps.pool.begin().await {
        Ok(tx) => tx,
        Err(_) => return false,
    };
    let paired: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM user_devices
           WHERE id = $1 AND "userId" = $2 AND kind = $3 AND "revokedAt" IS NULL
           FOR SHARE"#,
    )
    .bind(current.settings.device_id.as_str())
    .bind(&inner.spec.user_id)
    .bind(rakazo_contracts::devices::PAIRED_DEVICE_KIND_COMPUTER)
    .fetch_optional(&mut *tx)
    .await
    .unwrap_or(None);
    if paired.is_none() {
        tx.rollback().await.ok();
        return false;
    }
    let done = sqlx::query(
        r#"UPDATE runs r
           SET "browserEgressRoute" = 'desktop', "browserEgressDeviceId" = $1
           WHERE r.id = $2 AND r.status = 'running'
             AND r."leaseOwner" = $3 AND r."leaseFence" = $4
             AND EXISTS (
               SELECT 1 FROM bots b
               WHERE b.id = r."botId" AND b."userId" = $5 AND b."archivedAt" IS NULL
                 AND b."browserEgress"->>'revision' = $6)"#,
    )
    .bind(current.settings.device_id.as_str())
    .bind(&inner.spec.run_id)
    .bind(&inner.spec.worker_id)
    .bind(inner.spec.fence)
    .bind(&inner.spec.user_id)
    .bind(&current.revision)
    .execute(&mut *tx)
    .await;
    match done {
        Ok(done) if done.rows_affected() == 1 => {
            tx.commit().await.ok();
            true
        }
        _ => {
            tx.rollback().await.ok();
            false
        }
    }
}
