//! Taking and giving back the screen (TOOL-32): TS
//! `apps/api/src/computers/computer-control.ts` (control still
//! owned by a person) and
//! `packages/adapters/src/computers/screens/computer-control.ts`
//! (provider revoke, expiry). SQL lives in
//! `rakazo_db::computer_control`; this module owns the provider
//! calls, the expiry/sleep jobs, and the orchestration the api
//! procedures and the worker sweep share.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sqlx::PgPool;

use rakazo_adapters::computers::{SandboxError, SandboxProvider};
use rakazo_adapters::types::AdapterContext;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::chat_blocks::{append_event_with_run_in, new_id, notify_thread};
use rakazo_db::computer_control::{
    BotComputer, ComputerControlRow, SpentClaim, claim_spent_lease, clear_control_by_lease,
    clear_inactive_user_control, computer_control_row, expired_control_leases, grant_control,
    lookup_bot_computer, mark_computer_gone, record_computer_run_end, release_user_control,
    renew_control,
};
use rakazo_db::error::DbError;
use rakazo_db::queue::{Job, PgJobQueue};
use rakazo_db::reactions::space_key;
use rakazo_db::system_tx::{Isolation, begin};

use crate::router::RoutedProvider;

/// How long a taken screen stays yours without a heartbeat
/// (TS `COMPUTER_CONTROL_LEASE_MS`, 90 s).
pub const CONTROL_LEASE_MS: i64 = 90_000;
const DEFAULT_SANDBOX_IDLE_MS: i64 = 10 * 60 * 1000;
const MIN_SANDBOX_IDLE_MS: i64 = 30_000;

/// Why control could not be taken or ended. The api maps these
/// onto its RPC errors (TS `ORPCError`s of the same kinds).
#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("bot not found")]
    BotNotFound,
    #[error("computer must be running")]
    MustBeRunning,
    #[error("Someone else is using this computer")]
    AnotherPerson,
    #[error("You already control this computer.")]
    AlreadyHeld,
    #[error("Computer is busy")]
    Busy,
    #[error("control expiry scheduling failed: {0}")]
    ScheduleFailed(String),
    #[error("provider screen control failed: {0}")]
    Provider(#[from] SandboxError),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
}

/// A granted lease (TS `takeComputerControl` return).
#[derive(Clone, Debug, PartialEq)]
pub struct ControlGrant {
    pub lease_id: String,
    pub expires_at: DateTime<Utc>,
}

pub fn control_lease_expires_at(now: DateTime<Utc>) -> DateTime<Utc> {
    now + Duration::milliseconds(CONTROL_LEASE_MS)
}

fn context(operation: &str, space_id: &str, user_id: &str, bot_id: Option<&str>) -> AdapterContext {
    let mut context = AdapterContext::new(operation, space_id, user_id);
    context.bot_id = bot_id.map(str::to_owned);
    context
}

fn control_expire_job_key(computer_id: &str, lease_id: &str) -> String {
    format!("computer.control-expire:{computer_id}:{lease_id}")
}

fn computer_sleep_job_key(computer_id: &str) -> String {
    format!("computer.sleep:{computer_id}")
}

/// The idle timeout before a computer sleeps (TS
/// `sandboxIdleMs`): `SANDBOX_IDLE_MS`, floored at 30 s, else
/// the 10-minute default.
/// The routine idle default (TS `DEFAULT_ROUTINE_SANDBOX_IDLE_MS`).
const DEFAULT_ROUTINE_SANDBOX_IDLE_MS: i64 = 60_000;

fn sandbox_idle_ms() -> i64 {
    match std::env::var("SANDBOX_IDLE_MS") {
        Ok(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= MIN_SANDBOX_IDLE_MS => value,
            _ => DEFAULT_SANDBOX_IDLE_MS,
        },
        Err(_) => DEFAULT_SANDBOX_IDLE_MS,
    }
}

/// Reschedule the idle sleep for a computer the person is
/// using (TS `scheduleComputerSleep`); `SANDBOX_IDLE_MS=0`
/// disables it. Failures only warn: the idle sweeper queues a
/// fresh check for every running computer.
pub async fn schedule_computer_sleep(queue: &PgJobQueue, computer_id: &str) {
    schedule_computer_sleep_at(queue, computer_id, None).await;
}

/// The idle sleep may land no later than `not_after` (a
/// routine run's earlier sleep, TS `scheduleComputerSleep`'s
/// third argument).
pub async fn schedule_computer_sleep_at(
    queue: &PgJobQueue,
    computer_id: &str,
    not_after: Option<DateTime<Utc>>,
) {
    if computer_id.is_empty() {
        return;
    }
    if std::env::var("SANDBOX_IDLE_MS")
        .map(|raw| raw.trim() == "0")
        .unwrap_or(false)
    {
        return;
    }
    let now = Utc::now();
    let idle_at = now + Duration::milliseconds(sandbox_idle_ms());
    let at = match not_after {
        Some(not_after) if not_after < idle_at => not_after,
        _ => idle_at,
    };
    if let Err(error) = queue
        .enqueue(&Job {
            name: "computer.sleep".to_owned(),
            payload: json!({ "computerId": computer_id }),
            queue_name: None,
            available_at: Some(at),
            max_attempts: None,
            replace_key: Some(computer_sleep_job_key(computer_id)),
        })
        .await
    {
        tracing::warn!(
            computer_id = %computer_id,
            "computer.sleep_schedule_failed: {error}"
        );
    }
}

/// When a routine run's freshly started computer sleeps
/// (TS `routineSleepNotAfter`): the routine idle from the
/// environment, floored at 30 s, capped by the ordinary idle.
pub fn routine_sleep_not_after(now: DateTime<Utc>) -> DateTime<Utc> {
    let routine_ms = match std::env::var("ROUTINE_SANDBOX_IDLE_MS") {
        Ok(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= MIN_SANDBOX_IDLE_MS => value,
            _ => DEFAULT_ROUTINE_SANDBOX_IDLE_MS,
        },
        Err(_) => DEFAULT_ROUTINE_SANDBOX_IDLE_MS,
    };
    let ms = routine_ms.min(sandbox_idle_ms());
    now + Duration::milliseconds(ms)
}

/// Touch a running computer and reschedule its sleep (TS
/// `keepComputerAwake`).
pub async fn keep_computer_awake(pool: &PgPool, queue: &PgJobQueue, computer_id: &str) {
    if let Err(error) = sqlx::query(
        r#"UPDATE computers SET "updatedAt" = now() WHERE id = $1 AND state = 'running'"#,
    )
    .bind(computer_id)
    .execute(pool)
    .await
    {
        tracing::warn!(computer_id = %computer_id, "computer keep-awake failed: {error}");
        return;
    }
    schedule_computer_sleep(queue, computer_id).await;
}

/// Revoke provider screen control for a lease (TS
/// `revokeScreenControl`): a gone sandbox clears the stranded
/// ref (unless `clear_gone_ref` is false) and records the run
/// end; anything else propagates.
async fn revoke_screen_control(
    pool: &PgPool,
    sandbox: &RoutedProvider,
    computer: &ComputerControlRow,
    bot_id: &str,
    context: &AdapterContext,
    lease_id: Option<&str>,
    clear_gone_ref: bool,
) -> Result<(), ControlError> {
    let Some(provider_ref) = &computer.provider_ref else {
        return Ok(());
    };
    let reference = computer.computer_ref(bot_id);
    match sandbox
        .set_screen_control(&reference, false, context, lease_id)
        .await
    {
        Ok(()) => Ok(()),
        Err(SandboxError::ComputerNotFound) => {
            if !clear_gone_ref {
                return Ok(());
            }
            tracing::warn!("computer {} sandbox {} is gone", computer.id, provider_ref);
            if mark_computer_gone(pool, &computer.id, provider_ref, lease_id).await? {
                record_computer_run_end(pool, &computer.id, computer.running_since, "gone").await;
            }
            Ok(())
        }
        Err(error) => Err(ControlError::Provider(error)),
    }
}

/// End one lease: the provider stops taking its input, then the
/// holder row is cleared and its expiry job cancelled (TS
/// `releaseComputerControlLease`). Resolves whether it ended a
/// lease.
#[allow(clippy::too_many_arguments)]
async fn release_lease(
    pool: &PgPool,
    queue: &PgJobQueue,
    ring: Option<&Arc<ContentKeyRing>>,
    sandbox: &RoutedProvider,
    computer: &ComputerControlRow,
    bot_id: Option<&str>,
    lease_id: &str,
    context: &AdapterContext,
    reason: &str,
) -> Result<bool, ControlError> {
    let revoke_bot = bot_id.unwrap_or_default();
    revoke_screen_control(
        pool,
        sandbox,
        computer,
        revoke_bot,
        context,
        Some(lease_id),
        true,
    )
    .await?;
    let notices = release_user_control(
        pool,
        ring,
        &computer.space_id,
        &computer.id,
        bot_id,
        lease_id,
        reason,
    )
    .await?;
    let Some(notices) = notices else {
        return Ok(false);
    };
    for (thread_id, seq) in notices {
        notify_thread(pool, &thread_id, seq).await;
    }
    if let Err(error) = queue
        .cancel(&control_expire_job_key(&computer.id, lease_id))
        .await
    {
        tracing::error!("computer control expiry cancellation: {error}");
    }
    Ok(true)
}

/// Hand back this person's control of the bot's screen (TS
/// `releaseComputerControl`). Resolves true when it ended a
/// lease. `expected_lease` must name the current lease when set.
#[allow(clippy::too_many_arguments)]
pub async fn release_screen_control(
    pool: &PgPool,
    queue: &PgJobQueue,
    ring: Option<&Arc<ContentKeyRing>>,
    sandbox: &RoutedProvider,
    actor_space_id: &str,
    actor_user_id: &str,
    computer: &ComputerControlRow,
    bot_id: &str,
    reason: &str,
    expected_lease_id: Option<&str>,
    operation: &str,
) -> Result<bool, ControlError> {
    let Some(lease_id) = &computer.control_lease_id else {
        return Ok(false);
    };
    if computer.control_holder != "user" || computer.control_bot_id.as_deref() != Some(bot_id) {
        return Ok(false);
    }
    if expected_lease_id.is_some_and(|expected| expected != lease_id) {
        return Ok(false);
    }
    if !computer.holds_user_control(actor_user_id) {
        return Ok(false);
    }
    let _ = actor_space_id;
    let context = context(operation, &computer.space_id, actor_user_id, Some(bot_id));
    let released = release_lease(
        pool,
        queue,
        ring,
        sandbox,
        computer,
        Some(bot_id),
        lease_id,
        &context,
        reason,
    )
    .await?;
    if released {
        schedule_computer_sleep(queue, &computer.id).await;
    }
    Ok(released)
}

/// Ends a lease its page stopped renewing; a renewed one is
/// checked again when it would lapse (TS `expireComputerControl`).
pub async fn expire_computer_control(
    pool: &PgPool,
    queue: &PgJobQueue,
    ring: Option<&Arc<ContentKeyRing>>,
    sandbox: &RoutedProvider,
    computer_id: &str,
    lease_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, ControlError> {
    let Some(computer) = computer_control_row(pool, computer_id).await? else {
        return Ok(false);
    };
    if computer.control_lease_id.as_deref() != Some(lease_id) {
        return Ok(false);
    }
    if let Some(expires) = computer.control_lease_expires_at
        && expires > now
    {
        schedule_control_expiry(queue, computer_id, lease_id, expires).await?;
        return Ok(false);
    }
    match claim_spent_lease(pool, computer_id, lease_id, now).await? {
        SpentClaim::Spent => {
            let context = context(
                "computer.control-expire",
                &computer.space_id,
                &computer.user_id,
                computer.control_bot_id.as_deref(),
            );
            let bot_id = computer.control_bot_id.clone();
            release_lease(
                pool,
                queue,
                ring,
                sandbox,
                &computer,
                bot_id.as_deref(),
                lease_id,
                &context,
                "expired",
            )
            .await
        }
        SpentClaim::Renewed(expires) => {
            schedule_control_expiry(queue, computer_id, lease_id, expires).await?;
            Ok(false)
        }
        SpentClaim::Gone => Ok(false),
    }
}

async fn schedule_control_expiry(
    queue: &PgJobQueue,
    computer_id: &str,
    lease_id: &str,
    expires_at: DateTime<Utc>,
) -> Result<(), ControlError> {
    queue
        .enqueue(&Job {
            name: "computer.control-expire".to_owned(),
            payload: json!({ "computerId": computer_id, "leaseId": lease_id }),
            queue_name: None,
            available_at: Some(expires_at),
            max_attempts: None,
            replace_key: Some(control_expire_job_key(computer_id, lease_id)),
        })
        .await
        .map_err(|error| ControlError::ScheduleFailed(error.to_string()))
}

/// End every lapsed lease (the worker sweep): each goes through
/// the same claim + provider revoke as a per-lease expiry.
/// Resolves how many leases ended.
pub async fn expire_stale_control_leases(
    pool: &PgPool,
    queue: &PgJobQueue,
    ring: Option<&Arc<ContentKeyRing>>,
    sandbox: &RoutedProvider,
    now: DateTime<Utc>,
) -> Result<usize, ControlError> {
    let mut ended = 0;
    for lease in expired_control_leases(pool, now).await? {
        if expire_computer_control(
            pool,
            queue,
            ring,
            sandbox,
            &lease.computer_id,
            &lease.lease_id,
            now,
        )
        .await?
        {
            ended += 1;
        }
    }
    Ok(ended)
}

/// Whether this lease was still live to keep (TS
/// `renewComputerControl`).
pub async fn renew_screen_control(
    pool: &PgPool,
    computer_id: &str,
    lease_id: &str,
    expires_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool, ControlError> {
    Ok(renew_control(pool, computer_id, lease_id, expires_at, now).await?)
}

/// End a lapsed lease found on a row a procedure just read
/// (TS `expireStaleComputerControl`). Resolves whether anything
/// was ended or cleared; expiry failures warn, as in TS.
pub async fn expire_stale_for_computer(
    pool: &PgPool,
    queue: &PgJobQueue,
    ring: Option<&Arc<ContentKeyRing>>,
    sandbox: &RoutedProvider,
    computer: Option<&ComputerControlRow>,
) -> Result<bool, ControlError> {
    let Some(computer) = computer else {
        return Ok(false);
    };
    let now = Utc::now();
    if computer.has_active_control(now) {
        return Ok(false);
    }
    // Holder "none" with a surviving lease id is a revoke that
    // failed mid-expiry; retry it so the row does not sit busy.
    if computer.control_holder != "user" {
        if let Some(lease_id) = &computer.control_lease_id {
            expire_stale_lease(pool, queue, ring, sandbox, &computer.id, lease_id).await;
            return Ok(true);
        }
        return Ok(false);
    }
    match &computer.control_lease_id {
        Some(lease_id) => {
            expire_stale_lease(pool, queue, ring, sandbox, &computer.id, lease_id).await;
            Ok(true)
        }
        None => Ok(clear_inactive_user_control(pool, &computer.id).await?),
    }
}

async fn expire_stale_lease(
    pool: &PgPool,
    queue: &PgJobQueue,
    ring: Option<&Arc<ContentKeyRing>>,
    sandbox: &RoutedProvider,
    computer_id: &str,
    lease_id: &str,
) {
    if let Err(error) = expire_computer_control(
        pool,
        queue,
        ring,
        sandbox,
        computer_id,
        lease_id,
        Utc::now(),
    )
    .await
    {
        tracing::warn!(
            computer_id = %computer_id,
            lease_id = %lease_id,
            "stale computer control expiry failed: {error}"
        );
    }
}

fn must_be_running(bot: &BotComputer) -> Result<&ComputerControlRow, ControlError> {
    match &bot.computer {
        Some(computer) if computer.provider_ref.is_some() && computer.state == "running" => {
            Ok(computer)
        }
        _ => Err(ControlError::MustBeRunning),
    }
}

/// Renew a lease this person already holds, when it is still
/// live to keep (TS `renewHeldControl`).
async fn renew_held(
    pool: &PgPool,
    computer: &ComputerControlRow,
) -> Result<Option<ControlGrant>, ControlError> {
    let Some(lease_id) = &computer.control_lease_id else {
        return Ok(None);
    };
    let expires_at = control_lease_expires_at(Utc::now());
    if !renew_control(pool, &computer.id, lease_id, expires_at, Utc::now()).await? {
        return Ok(None);
    }
    Ok(Some(ControlGrant {
        lease_id: lease_id.clone(),
        expires_at,
    }))
}

/// Give this person control of the bot's screen (TS
/// `takeComputerControl`): one holder per computer, and a lease
/// their page's heartbeat renews.
#[allow(clippy::too_many_arguments)]
pub async fn take_screen_control(
    pool: &PgPool,
    queue: &PgJobQueue,
    ring: Option<&Arc<ContentKeyRing>>,
    sandbox: &RoutedProvider,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    existing_lease: Option<&str>,
) -> Result<ControlGrant, ControlError> {
    let assert_can_take = |computer: &ComputerControlRow| -> Result<(), ControlError> {
        if existing_lease == Some("reject")
            && computer.has_active_control(Utc::now())
            && computer.holds_user_control(user_id)
        {
            return Err(ControlError::AlreadyHeld);
        }
        Ok(())
    };
    let bot = lookup_bot_computer(pool, space_id, user_id, bot_id)
        .await?
        .ok_or(ControlError::BotNotFound)?;
    let computer = must_be_running(&bot)?;
    if computer.another_person_holds(user_id, Utc::now()) {
        return Err(ControlError::AnotherPerson);
    }
    assert_can_take(computer)?;
    if existing_lease.is_none() && computer.holds_computer_control(bot_id, user_id, Utc::now()) {
        if let Some(grant) = renew_held(pool, computer).await? {
            return Ok(grant);
        }
        // The lease lapsed or was handed back meanwhile: take
        // control afresh.
        let bot = lookup_bot_computer(pool, space_id, user_id, bot_id)
            .await?
            .ok_or(ControlError::BotNotFound)?;
        must_be_running(&bot)?;
    }
    // This person's previous screen ends first when moving to
    // another window or another bot.
    let bot = lookup_bot_computer(pool, space_id, user_id, bot_id)
        .await?
        .ok_or(ControlError::BotNotFound)?;
    let computer = must_be_running(&bot)?.clone();
    if computer.has_active_control(Utc::now())
        && let Some(previous_bot) = &computer.control_bot_id
    {
        let _ = release_screen_control(
            pool,
            queue,
            ring,
            sandbox,
            space_id,
            user_id,
            &computer,
            previous_bot,
            "released",
            None,
            "screen.release",
        )
        .await?;
    } else if let Some(lease_id) = &computer.control_lease_id {
        expire_computer_control(
            pool,
            queue,
            ring,
            sandbox,
            &computer.id,
            lease_id,
            Utc::now(),
        )
        .await?;
    }
    let bot = lookup_bot_computer(pool, space_id, user_id, bot_id)
        .await?
        .ok_or(ControlError::BotNotFound)?;
    let computer = must_be_running(&bot)?;
    let computer_id = computer.id.clone();
    let lease_id = new_id("lease");
    let expires_at = control_lease_expires_at(Utc::now());
    // Granted at once: a bot action already running may finish,
    // but every action after this is refused.
    if !grant_control(pool, &computer_id, bot_id, user_id, &lease_id, expires_at).await? {
        let current = computer_control_row(pool, &computer_id)
            .await?
            .ok_or(ControlError::Busy)?;
        assert_can_take(&current)?;
        if existing_lease.is_none()
            && current.holds_computer_control(bot_id, user_id, Utc::now())
            && let Some(grant) = renew_held(pool, &current).await?
        {
            return Ok(grant);
        }
        if current.another_person_holds(user_id, Utc::now()) {
            return Err(ControlError::AnotherPerson);
        }
        return Err(ControlError::Busy);
    }
    if let Err(error) = schedule_control_expiry(queue, &computer_id, &lease_id, expires_at).await {
        clear_control_by_lease(pool, &computer_id, &lease_id).await?;
        return Err(error);
    }
    if let Some(thread_id) = &bot.thread_id {
        let key = space_key(ring, space_id);
        let mut tx = begin(pool, "announce computer takeover", Isolation::ReadCommitted).await?;
        let seq = append_event_with_run_in(
            &mut tx,
            key.as_ref(),
            space_id,
            thread_id,
            bot_id,
            None,
            "computer.takeover.granted",
            json!({ "leaseId": lease_id }),
        )
        .await?;
        tx.commit().await?;
        notify_thread(pool, thread_id, seq).await;
    }
    schedule_computer_sleep(queue, &computer_id).await;
    Ok(ControlGrant {
        lease_id,
        expires_at,
    })
}
