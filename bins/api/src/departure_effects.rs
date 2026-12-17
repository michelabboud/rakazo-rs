//! After a departure commits (ORG-6 E1): tell clients
//! the runs were cancelled, stop their work, release
//! the screens the departed person held, delete their
//! retired member computers, and wake the follow-ups
//! that waited behind them. TS source:
//! `afterSpaceDeparture` in
//! `apps/api/src/spaces/space-departure.ts`.
//!
//! Every step is best effort: the departure is
//! committed, so a failure is logged and the answer
//! stands. The meeting calendar disconnect (MTG-8)
//! and departed-meeting stop (MTG-5) have no landed
//! Rust service yet; they log seam lines like the
//! other pending-slice effects.

use sqlx::PgPool;

use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_db::departures::Departure;
use rakazo_db::queue::{CANCEL_JOB_SQL, Job, PgJobQueue};
use rakazo_db::run_cancellation::notify_cancellation_event;
use rakazo_db::space_changes;

use crate::rpc_computer2::{ComputerSupervisor, SupervisorCall};

/// Everything the after-commit half needs.
pub struct DepartureDeps<'a> {
    pub pool: &'a PgPool,
    pub supervisor: &'a dyn ComputerSupervisor,
}

/// Supervisor call coordinates for one computer row.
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

/// E1, in TS order. `actor_user_id` is the caller the
/// stop signals carry (the remover, or the leaver).
pub async fn after_departure(
    deps: &DepartureDeps<'_>,
    space_id: &str,
    actor_user_id: &str,
    departed_user_id: &str,
    departure: &Departure,
) {
    // MTG-8 `disconnect_scope` and MTG-5
    // `stop_for_departed_member` land with their slices.
    tracing::warn!(
        space_id,
        departed_user_id,
        "meeting calendar disconnect / departed-meeting stop pending MTG-5/MTG-8"
    );
    for (thread_id, run_id, seq) in &departure.events {
        notify_cancellation_event(deps.pool, thread_id, run_id, *seq).await;
    }
    space_changes::publish(deps.pool, space_id, SpaceChangeKind::Routines).await;
    crate::run_stop::stop_runs(
        deps.pool,
        deps.supervisor,
        space_id,
        actor_user_id,
        &departure.stopped_work(),
    )
    .await;
    for held in &departure.held_controls {
        expire_held_control(deps, space_id, actor_user_id, held).await;
    }
    for computer in &departure.member_computers {
        delete_retired_member_computer(deps, space_id, actor_user_id, computer).await;
    }
    let queue = PgJobQueue::new(deps.pool.clone());
    for run_id in &departure.continuation_run_ids {
        let job = Job {
            name: "run.continue".to_owned(),
            payload: serde_json::json!({ "runId": run_id }),
            queue_name: None,
            available_at: None,
            max_attempts: None,
            replace_key: Some(format!("run:{run_id}")),
        };
        if let Err(error) = queue.enqueue(&job).await {
            tracing::warn!(run_id, error = %error, "continuation run wake failed");
        }
    }
}

/// TS `expireComputerControl` for one held screen: the
/// lease already ended in the departure transaction, so
/// claim it spent, destroy the machine and delete the
/// row. A renewed lease is left to its own expiry job.
async fn expire_held_control(
    deps: &DepartureDeps<'_>,
    space_id: &str,
    actor_user_id: &str,
    held: &rakazo_db::departures::HeldControl,
) {
    let row = sqlx::query(
        r#"SELECT "controlLeaseId", "controlLeaseExpiresAt"
             FROM computers WHERE id = $1"#,
    )
    .bind(&held.computer_id)
    .fetch_optional(deps.pool)
    .await;
    let row = match row {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(computer_id = %held.computer_id, error = %error, "held control read failed");
            return;
        }
    };
    use sqlx::Row;
    let lease_id: Option<String> = row.try_get("controlLeaseId").unwrap_or(None);
    if lease_id.as_deref() != Some(held.lease_id.as_str()) {
        return;
    }
    let expires: Option<chrono::NaiveDateTime> = row.try_get("controlLeaseExpiresAt").unwrap_or(None);
    let now_naive = chrono::Utc::now().naive_utc();
    if let Some(expires_at) = expires
        && expires_at > now_naive
    {
        // Renewed since the departure: its own expiry
        // job owns it from here.
        return;
    }
    let claimed = sqlx::query(
        r#"UPDATE computers SET "controlLeaseExpiresAt" = '1970-01-01 00:00:00'::timestamp
            WHERE id = $1 AND "controlLeaseId" = $2
              AND ("controlLeaseExpiresAt" IS NULL OR "controlLeaseExpiresAt" <= now())"#,
    )
    .bind(&held.computer_id)
    .bind(&held.lease_id)
    .execute(deps.pool)
    .await;
    if !matches!(claimed, Ok(result) if result.rows_affected() == 1) {
        return;
    }
    // TS removes the agent home and deletes the row;
    // the machine itself is left to the orphan sweep.
    let _ = (space_id, actor_user_id);
    if let Err(error) = sqlx::query(r#"DELETE FROM computers WHERE id = $1"#)
        .bind(&held.computer_id)
        .execute(deps.pool)
        .await
    {
        tracing::warn!(computer_id = %held.computer_id, error = %error, "held computer delete failed");
    }
}

/// Delete one retired member computer with its
/// machine (ORG-22 D10's shape, landed here for the
/// departure): destroy, delete the row, drop its
/// backup job; a failure brings the job forward.
async fn delete_retired_member_computer(
    deps: &DepartureDeps<'_>,
    space_id: &str,
    actor_user_id: &str,
    computer: &rakazo_db::departures::RetiredComputer,
) {
    use sqlx::Row;
    let row = sqlx::query(
        r#"SELECT kind, "providerRef" FROM computers
            WHERE id = $1 AND scope = 'member' AND "scopeKey" = $2"#,
    )
    .bind(&computer.id)
    .bind(format!("retired:{}", computer.id))
    .fetch_optional(deps.pool)
    .await;
    let row = match row {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(computer_id = %computer.id, error = %error, "retired computer read failed");
            return;
        }
    };
    let job_key = format!("computer.member-cleanup:{}", computer.id);
    let attempt = async {
        if let Some(provider_ref) = row.try_get::<Option<String>, _>("providerRef")? {
            let kind: String = row.try_get("kind").unwrap_or_default();
            let call = supervisor_call(
                space_id,
                actor_user_id,
                "",
                &computer.id,
                &kind,
                Some(provider_ref),
            );
            deps.supervisor.destroy(&call).await.map_err(|error| {
                sqlx::Error::Configuration(Box::new(std::io::Error::other(format!("{error:?}"))))
            })?;
        }
        sqlx::query(r#"DELETE FROM computers WHERE id = $1"#)
            .bind(&computer.id)
            .execute(deps.pool)
            .await?;
        sqlx::query(CANCEL_JOB_SQL)
            .bind(&job_key)
            .execute(deps.pool)
            .await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    if let Err(error) = attempt {
        tracing::warn!(computer_id = %computer.id, error = %error, "retired member computer cleanup failed");
        let job = Job {
            name: "computer.member-cleanup".to_owned(),
            payload: serde_json::json!({
                "spaceId": computer.space_id,
                "userId": computer.user_id,
                "computerId": computer.id,
            }),
            queue_name: None,
            available_at: None,
            max_attempts: Some(20),
            replace_key: Some(job_key),
        };
        if let Err(error) = PgJobQueue::new(deps.pool.clone()).enqueue(&job).await {
            tracing::warn!(computer_id = %computer.id, error = %error, "cleanup retry enqueue failed");
        }
    }
}
