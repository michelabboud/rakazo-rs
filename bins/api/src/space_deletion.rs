//! Delete a space with everything in it (ORG-7): the
//! lease-held attempt — claim, calendar disconnect,
//! per-bot strict teardown, leftover sandboxes, items
//! rehoused, final delete, file cleanup. TS source:
//! `apps/api/src/spaces/space-deletion.ts`
//! (`deleteSpaceWithContent`,
//! `disconnectMeetingCalendarsForDeletion`).
//!
//! One attempt at a time holds the space's lease;
//! renewing it keeps the claim fresh. A worker that
//! dies mid-way leaves the space claimed; once lease
//! and claim lapse, deleting again resumes from what
//! is left. The meeting-calendar disconnect service
//! (MTG-8) has no landed Rust service yet: a space
//! still holding calendar connections fails with the
//! 503 before anything is torn down, and the claim is
//! given back. Stored-file and home removal after the
//! commit log seam lines until the artifact/home
//! stores are wired into this mount.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::PgPool;

use rakazo_db::leases::{HeldLease, LeaseError, with_lease};
use rakazo_db::space_deletion::{
    Claimed, MemberTarget, SpaceDeletionError, bot_exists, claim, claimed_bots,
    claimed_computers, clear_provisioned_computer, dedicated_computer, delete_claimed,
    destroy_bot, rehome_items_leaving, renew, release,
};

use crate::rpc_computer2::{ComputerSupervisor, SupervisorCall, SupervisorError};

/// Bound for one bot or sandbox teardown (TS
/// `SPACE_TEARDOWN_TIMEOUT_MS`): a hung destroy would
/// otherwise keep the lease renewed forever.
const TEARDOWN_TIMEOUT_MS: u64 = 120_000;

fn teardown_timeout() -> Duration {
    match std::env::var("SPACE_TEARDOWN_TIMEOUT_MS") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(ms) if ms > 0 => Duration::from_millis(ms),
            _ => Duration::from_millis(TEARDOWN_TIMEOUT_MS),
        },
        Err(_) => Duration::from_millis(TEARDOWN_TIMEOUT_MS),
    }
}

/// Everything the attempt needs beyond the tables.
pub struct SpaceDeletionDeps<'a> {
    pub pool: &'a PgPool,
    pub supervisor: &'a dyn ComputerSupervisor,
}

/// How a deletion attempt can fail (the handler maps
/// each to its TS answer).
#[derive(Debug, thiserror::Error)]
pub enum DeleteSpaceFailure {
    #[error(transparent)]
    Space(#[from] SpaceDeletionError),
    /// D7: a calendar connection is still there.
    #[error("Disconnect meeting calendars before deleting.")]
    Calendar,
    /// A teardown step failed or ran over its bound.
    #[error("{0}")]
    Teardown(String),
}

impl From<sqlx::Error> for DeleteSpaceFailure {
    fn from(error: sqlx::Error) -> Self {
        Self::Space(SpaceDeletionError::Database(error))
    }
}

impl From<LeaseError> for DeleteSpaceFailure {
    fn from(error: LeaseError) -> Self {
        match error {
            LeaseError::Database(inner) => Self::Space(SpaceDeletionError::Database(inner)),
            LeaseError::Held(_) | LeaseError::Lost(_) => {
                Self::Space(SpaceDeletionError::InProgress)
            }
        }
    }
}


fn supervisor_message(error: &SupervisorError) -> String {
    match error {
        SupervisorError::Busy(message)
        | SupervisorError::Gone(message)
        | SupervisorError::NotFound(message)
        | SupervisorError::Unavailable(message)
        | SupervisorError::ProvisionLimit(message) => message.clone(),
    }
}

fn supervisor_call(
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    computer_id: &str,
    kind: &str,
    provider_ref: Option<String>,
) -> SupervisorCall {
    SupervisorCall {
        bot_id: bot_id.to_owned(),
        computer_id: computer_id.to_owned(),
        space_id: space_id.to_owned(),
        user_id: user_id.to_owned(),
        kind: kind.to_owned(),
        provider_ref,
        home_path: None,
        control_token: None,
        screen_lease_id: None,
    }
}

/// The attempt's abort state: the lease lost, or a
/// teardown ran over its bound (TS `timedOut.signal`).
fn aborted_failure(
    lease: &HeldLease,
    timed_out: &AtomicBool,
) -> Option<DeleteSpaceFailure> {
    if timed_out.load(Ordering::SeqCst) {
        return Some(DeleteSpaceFailure::Teardown(
            "Space teardown timed out".to_owned(),
        ));
    }
    if lease.lost() {
        return Some(DeleteSpaceFailure::from(LeaseError::Lost(
            lease.key.clone(),
        )));
    }
    None
}

/// TS `lease.signal.throwIfAborted()` at a step boundary:
/// a fresh claim nothing was torn down under goes back
/// first (D5).
async fn check_aborted(
    pool: &PgPool,
    lease: &HeldLease,
    timed_out: &AtomicBool,
    releasable: &AtomicBool,
    claimed: &Claimed<'_>,
) -> Result<(), DeleteSpaceFailure> {
    let Some(failure) = aborted_failure(lease, timed_out) else {
        return Ok(());
    };
    if releasable.load(Ordering::SeqCst)
        && let Err(error) = release(pool, claimed).await
    {
        tracing::error!(%error, "space deletion claim release failed");
    }
    Err(failure)
}

/// One timed teardown (D6): from the first one the
/// claim is never given back, and over the bound the
/// attempt ends without renewing the lease.
async fn timed_teardown<Fut, T>(
    lease: &HeldLease,
    timed_out: &AtomicBool,
    releasable: &AtomicBool,
    claimed: &Claimed<'_>,
    pool: &PgPool,
    fut: Fut,
    timeout_message: &'static str,
) -> Result<T, DeleteSpaceFailure>
where
    Fut: std::future::Future<Output = Result<T, DeleteSpaceFailure>>,
{
    check_aborted(pool, lease, timed_out, releasable, claimed).await?;
    releasable.store(false, Ordering::SeqCst);
    match tokio::time::timeout(teardown_timeout(), fut).await {
        Ok(result) => {
            check_aborted(pool, lease, timed_out, releasable, claimed).await?;
            result
        }
        Err(_) => {
            timed_out.store(true, Ordering::SeqCst);
            Err(DeleteSpaceFailure::Teardown(timeout_message.to_owned()))
        }
    }
}

/// D7: no calendar disconnect service is wired yet
/// (MTG-8), so a connection still standing for the
/// space is the 503 TS raises after its disconnect.
async fn require_calendars_disconnected(
    pool: &PgPool,
    space_id: &str,
) -> Result<(), DeleteSpaceFailure> {
    let remaining: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM meeting_calendar_connections
                          WHERE "spaceId" = $1)"#,
    )
    .bind(space_id)
    .fetch_one(pool)
    .await?;
    if remaining {
        tracing::warn!(
            space_id,
            "meeting calendar disconnect seam: connection rows remain"
        );
        return Err(DeleteSpaceFailure::Calendar);
    }
    Ok(())
}

/// Delete a space with everything in it. Answers the
/// space the caller lands in afterwards (D10).
pub async fn delete_space(
    deps: &SpaceDeletionDeps<'_>,
    user_id: &str,
    current_space_id: &str,
    space_id: &str,
) -> Result<String, DeleteSpaceFailure> {
    let pool = deps.pool;
    let supervisor = deps.supervisor;
    let target = MemberTarget {
        user_id,
        current_space_id,
        space_id,
    };
    // D2: a caller who may not delete it takes no lease
    // on it, and never learns whether one is held.
    {
        let mut conn = pool.acquire().await?;
        rakazo_db::space_deletion::assert_deletable(&mut conn, &target).await?;
    }

    let claim_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let lease_slot: Arc<Mutex<Option<HeldLease>>> = Arc::new(Mutex::new(None));
    let releasable = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));

    let renew_pool = pool.clone();
    let renew_claim = Arc::clone(&claim_slot);
    let (renew_user, renew_current, renew_space) = (
        user_id.to_owned(),
        current_space_id.to_owned(),
        space_id.to_owned(),
    );
    let on_renew = move || {
        let pool = renew_pool.clone();
        let slot = Arc::clone(&renew_claim);
        let (user_id, current_space_id, space_id) = (
            renew_user.clone(),
            renew_current.clone(),
            renew_space.clone(),
        );
        async move {
            let claim_id = {
                let guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.clone()
            };
            let Some(claim_id) = claim_id else {
                return Ok(true);
            };
            let claimed = Claimed {
                user_id: &user_id,
                current_space_id: &current_space_id,
                space_id: &space_id,
                claim_id: &claim_id,
            };
            match renew(&pool, &claimed).await {
                Ok(true) => Ok(true),
                Ok(false) => {
                    // Gone means this attempt deleted it;
                    // only its file cleanup remains.
                    let count: i64 =
                        sqlx::query_scalar(r#"SELECT count(*) FROM spaces WHERE id = $1"#)
                            .bind(&space_id)
                            .fetch_one(&pool)
                            .await?;
                    Ok(count == 0)
                }
                Err(SpaceDeletionError::Database(inner)) => Err(inner),
                Err(_) => Ok(false),
            }
        }
    };

    let work_claim_slot = Arc::clone(&claim_slot);
    let work_lease_slot = Arc::clone(&lease_slot);
    let work_releasable = Arc::clone(&releasable);
    let work_timed_out = Arc::clone(&timed_out);
    let (work_user, work_current, work_space) = (
        user_id.to_owned(),
        current_space_id.to_owned(),
        space_id.to_owned(),
    );
    let result = with_lease(
        pool,
        &format!("space-deletion:{space_id}"),
        rakazo_db::space_deletion::CLAIM_TIMEOUT,
        on_renew,
        move |lease: HeldLease| {
            let claim_slot = Arc::clone(&work_claim_slot);
            let lease_slot = Arc::clone(&work_lease_slot);
            let releasable = Arc::clone(&work_releasable);
            let timed_out = Arc::clone(&work_timed_out);
            let (user_id, current_space_id, space_id) =
                (work_user.clone(), work_current.clone(), work_space.clone());
            async move {
                {
                    let mut guard =
                        lease_slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    *guard = Some(lease.clone());
                }
                let target = MemberTarget {
                    user_id: &user_id,
                    current_space_id: &current_space_id,
                    space_id: &space_id,
                };
                let claimed_space = space_id.clone();
                let claim = claim(pool, &target).await?;
                let claimed = Claimed {
                    user_id: &user_id,
                    current_space_id: &current_space_id,
                    space_id: &space_id,
                    claim_id: &claim.id,
                };
                {
                    let mut guard =
                        claim_slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    *guard = Some(claim.id.clone());
                }
                releasable.store(!claim.recovered, Ordering::SeqCst);
                check_aborted(pool, &lease, &timed_out, &releasable, &claimed).await?;

                require_calendars_disconnected(pool, &space_id).await?;
                check_aborted(pool, &lease, &timed_out, &releasable, &claimed).await?;

                for bot in claimed_bots(pool, &claimed).await? {
                    let destroy = async {
                        if let Some(dedicated) = dedicated_computer(pool, &bot.id).await?
                            && let Some(provider_ref) = &dedicated.provider_ref
                        {
                            let call = supervisor_call(
                                &space_id,
                                &user_id,
                                &bot.id,
                                &dedicated.id,
                                &dedicated.kind,
                                Some(provider_ref.clone()),
                            );
                            supervisor
                                .destroy(&call)
                                .await
                                .map_err(|error| {
                                    DeleteSpaceFailure::Teardown(supervisor_message(&error))
                                })?;
                        }
                        Ok::<_, DeleteSpaceFailure>(destroy_bot(pool, &bot, &user_id, true).await?)
                    };
                    match timed_teardown(
                        &lease,
                        &timed_out,
                        &releasable,
                        &claimed,
                        pool,
                        destroy,
                        "Space bot teardown timed out",
                    )
                    .await
                    {
                        Ok(destroyed) => {
                            crate::run_stop::stop_runs(
                                pool,
                                supervisor,
                                &space_id,
                                &user_id,
                                &destroyed.stopped,
                            )
                            .await;
                            for memory in &destroyed.memories {
                                tracing::warn!(
                                    thread_id = %memory.thread_id,
                                    generation = memory.generation,
                                    "space deletion memory purge seam (MEM-8)"
                                );
                            }
                            for key in &destroyed.artifact_keys {
                                tracing::warn!(
                                    storage_key = %key,
                                    "space deletion file cleanup seam"
                                );
                            }
                            for secret in &destroyed.page_share_secrets {
                                tracing::warn!(
                                    secret_id = %secret.id,
                                    "page share secret forget seam (vault store pending)"
                                );
                            }
                        }
                        Err(error) => {
                            // A takeover worker may have
                            // finished this bot first.
                            if aborted_failure(&lease, &timed_out).is_some() {
                                return Err(error);
                            }
                            if !bot_exists(pool, &bot.id).await? {
                                continue;
                            }
                            return Err(error);
                        }
                    }
                }
                check_aborted(pool, &lease, &timed_out, &releasable, &claimed).await?;

                for computer in claimed_computers(pool, &claimed).await? {
                    let call = supervisor_call(
                        &space_id,
                        &user_id,
                        "",
                        &computer.id,
                        &computer.kind,
                        Some(computer.provider_ref.clone()),
                    );
                    let destroy = async {
                        supervisor
                            .destroy(&call)
                            .await
                            .map_err(|error| {
                                DeleteSpaceFailure::Teardown(supervisor_message(&error))
                            })
                    };
                    timed_teardown(
                        &lease,
                        &timed_out,
                        &releasable,
                        &claimed,
                        pool,
                        destroy,
                        "Space sandbox teardown timed out",
                    )
                    .await?;
                    clear_provisioned_computer(pool, &lease, &claimed, &computer).await?;
                }
                check_aborted(pool, &lease, &timed_out, &releasable, &claimed).await?;

                rehome_items_leaving(pool, &claimed_space).await?;
                let deleted = delete_claimed(pool, &claimed, &lease).await?;
                // D11: cleaned up here, still under the
                // lease; the stores are not wired into
                // this mount yet, so each removal logs
                // its seam line.
                for key in &deleted.files.artifact_keys {
                    tracing::warn!(storage_key = %key, "space file cleanup seam");
                }
                for home_key in &deleted.files.home_keys {
                    tracing::warn!(home_key = %home_key, "space home removal seam");
                }
                for secret in &deleted.files.page_share_secrets {
                    tracing::warn!(
                        secret_id = %secret.id,
                        "page share secret forget seam (vault store pending)"
                    );
                }
                Ok(deleted
                    .active_space_id
                    .unwrap_or_else(|| current_space_id.clone()))
            }
        },
    )
    .await;

    match result {
        Ok(active) => Ok(active),
        Err(error) => {
            // D5: work cut off by a timeout or a lost
            // lease may still be running, so its claim
            // is left to lapse. Otherwise a fresh claim
            // nothing was torn down under goes back.
            let has_claim = claim_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some();
            let lease_lost = lease_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .map(|lease| lease.lost())
                .unwrap_or(false);
            if has_claim
                && releasable.load(Ordering::SeqCst)
                && !lease_lost
                && !timed_out.load(Ordering::SeqCst)
            {
                let claim_id = claim_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    .unwrap_or_default();
                let claimed = Claimed {
                    user_id,
                    current_space_id,
                    space_id,
                    claim_id: &claim_id,
                };
                if let Err(release_error) = release(pool, &claimed).await {
                    tracing::error!(%release_error, "space deletion claim release failed");
                }
            }
            Err(error)
        }
    }
}
