//! Pause a running run onto its answer card (TOOL-11,
//! TS `pauseForAnswer`): save the turn capture, redact
//! the question/detail/action labels, pause fenced in
//! one transaction, then notify the thread and wake a
//! pending steering continuation. Narration publishing,
//! helper settling, computer flush, secrets-expiry
//! scheduling, the first-bot import action, and the
//! `notifyRun` push notice have no Rust port yet and
//! are omitted here.

use std::sync::Arc;

use serde_json::json;
use sqlx::PgPool;

use rakazo_adapters::agent_runtime::ScriptedAskAction;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::run_input::{PauseInput, RunInputError, RunLeaseRef, pause_run_in};

use super::TurnWiring;
use crate::run_tools::context::RunToolScope;

const MAX_DETAIL_LEN: usize = 4000;

/// Inputs for [`pause_for_answer`].
pub struct PauseForAnswer<'a> {
    pub pool: &'a PgPool,
    pub ring: Option<&'a Arc<ContentKeyRing>>,
    pub wiring: &'a TurnWiring,
    pub scope: &'a RunToolScope,
    pub secrets: &'a [String],
    pub execution_id: Option<&'a str>,
    pub text: &'a str,
    pub detail: Option<&'a str>,
    pub actions: Option<&'a [ScriptedAskAction]>,
}

/// Dispatch Ask handling: canonical PG runs pause
/// onto a real card; other stores keep the mirror-only
/// fenced transition to `waiting_input`.
#[allow(clippy::too_many_arguments)]
pub async fn handle_dispatch_ask(
    executor: Option<&crate::run_tools::execute::RunToolExecutor>,
    scope: Option<&RunToolScope>,
    ring: Option<&Arc<ContentKeyRing>>,
    wiring: &TurnWiring,
    store: &crate::run_store::RunStore,
    run_id: &str,
    fence: i64,
    execution_id: Option<&str>,
    text: &str,
    detail: Option<&str>,
    actions: Option<&[ScriptedAskAction]>,
) -> Result<bool, String> {
    let pool = match store {
        crate::run_store::RunStore::Pg(pg_store) => Some(pg_store.pool()),
        crate::run_store::RunStore::Memory(_) => None,
    };
    if let (Some(executor), Some(scope), Some(pool)) = (executor, scope, pool) {
        let secrets = executor.secret_values();
        return pause_for_answer(PauseForAnswer {
            pool,
            ring,
            wiring,
            scope,
            secrets: &secrets,
            execution_id,
            text,
            detail,
            actions,
        })
        .await;
    }
    store
        .transition_fenced(
            run_id,
            rakazo_contracts::ids::RunStatus::WaitingInput,
            fence,
        )
        .await
        .map_err(|error| error.to_string())
}

/// Fence bookkeeping after a dispatch Ask pause.
pub fn apply_pause_outcome(
    paused: Result<bool, String>,
    fence: &mut i64,
    fence_shared: &std::sync::atomic::AtomicI64,
    lease_lost: &std::sync::atomic::AtomicBool,
    run_id: &str,
) {
    use std::sync::atomic::Ordering;
    match paused {
        Ok(true) => {
            *fence += 1;
            fence_shared.store(*fence, Ordering::SeqCst);
        }
        Ok(false) => lease_lost.store(true, Ordering::SeqCst),
        Err(error) => {
            tracing::warn!(%run_id, error = %error, "ask pause failed");
            lease_lost.store(true, Ordering::SeqCst);
        }
    }
}

/// Inputs for [`pause_for_approval`].
pub struct PauseForApproval<'a> {
    pub pool: &'a PgPool,
    pub ring: Option<&'a Arc<ContentKeyRing>>,
    pub scope: &'a RunToolScope,
    pub secrets: &'a [String],
    pub pending: crate::run_tools::gate::decide::CardPending,
    pub allow_outgoing_draft: bool,
}

/// TS `showApprovalCard`'s pause (TOOL-5 T5-19/T5-20):
/// post the approval card fenced in one transaction,
/// scheduling the unattended expiry inside it. The
/// caller saves the turn capture first. `Ok(false)`
/// means the lease was lost (renew failed); the turn
/// exits silently with no card.
pub async fn pause_for_approval(input: PauseForApproval<'_>) -> Result<bool, String> {
    let run = &input.scope.run;
    let lease = input
        .scope
        .lease
        .as_ref()
        .ok_or_else(|| "approval pause without a run lease".to_owned())?;
    let block = crate::run_tools::gate::card::build_approval_block(
        &crate::run_tools::gate::card::CardBuild {
            pending: &input.pending,
            secrets: input.secrets,
            bot_id: &run.bot_id,
            allow_outgoing_draft: input.allow_outgoing_draft,
        },
    );
    let effect_id = input.pending.row_id.clone();
    let run_id = run.run_id.clone();
    let trigger = run.trigger.clone();
    let expire_ms = rakazo_core::approvals::unattended_approval_expire_after_ms_from_env();
    let extra = expiry_extra(effect_id, run_id, expire_ms);
    let extra_ref = rakazo_core::approvals::approval_card_expires(&trigger)
        .then_some(&extra as rakazo_db::run_input::PauseExtra<'_>);
    let mut tx = input
        .pool
        .begin()
        .await
        .map_err(|error| format!("approval pause transaction: {error}"))?;
    let paused = match pause_run_in(
        &mut tx,
        input.ring,
        PauseInput {
            space_id: &run.space_id,
            thread_id: &run.thread_id,
            bot_id: &run.bot_id,
            run_id: &run.run_id,
            attempt_id: run.attempt_id.as_deref(),
            lease: RunLeaseRef {
                owner: &lease.owner,
                fence: lease.fence,
            },
            blocks: vec![block],
            offered_actions: None,
            request_thread_id: None,
        },
        extra_ref,
    )
    .await
    {
        Ok(paused) => paused,
        Err(RunInputError::RunLost) => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    tx.commit()
        .await
        .map_err(|error| format!("approval pause commit: {error}"))?;
    rakazo_db::chat_blocks::notify_thread(
        input.pool,
        &paused.notify.thread_id,
        paused.notify.seq,
    )
    .await;
    if let Some(continuation) = &paused.continuation_run_id {
        rakazo_db::chat_blocks::wake_run(input.pool, continuation).await;
    }
    // TOOL-22: a delegated run paused for approval tells
    // the asking bot it is waiting (one notice per pause).
    report_wait_notice(
        input.pool,
        input.ring,
        input.scope,
        lease,
        &format!("approve {}", input.pending.name),
    )
    .await;
    Ok(true)
}

/// The expiry enqueue committed with an approval pause
/// (T5-20): `approval.expire` at the unattended window.
fn expiry_extra(
    effect_id: String,
    run_id: String,
    expire_ms: i64,
) -> impl Fn(&mut sqlx::PgConnection) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), RunInputError>> + Send + '_>,
> + Send
+ Sync {
    move |tx: &mut sqlx::PgConnection| {
        let effect_id = effect_id.clone();
        let run_id = run_id.clone();
        Box::pin(async move {
            let at = chrono::Utc::now() + chrono::Duration::milliseconds(expire_ms);
            sqlx::query(rakazo_db::queue::ENQUEUE_JOB_SQL)
                .bind("approval.expire")
                .bind(serde_json::json!({"runId": run_id, "effectId": effect_id}))
                .bind(None::<String>)
                .bind(Some(at))
                .bind(None::<i32>)
                .bind(Some(format!("approval.expire:{effect_id}")))
                .execute(&mut *tx)
                .await?;
            Ok(())
        })
    }
}

/// Dispatch ApprovalPause handling (TOOL-5): the
/// gate's pending card pauses for real on canonical
/// PG runs; the caller keeps the small-JSON fallback.
pub async fn handle_dispatch_approval(
    executor: Option<&crate::run_tools::execute::RunToolExecutor>,
    scope: &RunToolScope,
    ring: Option<&Arc<ContentKeyRing>>,
    pending: crate::run_tools::gate::decide::CardPending,
) -> Result<bool, String> {
    let Some(executor) = executor else {
        return Err("approval pause without an executor".to_owned());
    };
    let secrets = executor.secret_values();
    let allow_draft = matches!(
        scope.source,
        crate::run_tools::context::RunSource::OwnerStarted
            | crate::run_tools::context::RunSource::PrivateChat
            | crate::run_tools::context::RunSource::Group
    ) && scope.run.trigger != "messaging"
        && scope.run.group_id.is_none();
    // The pool is the executor context's pool (the
    // dispatch store's PG variant supplies the same).
    pause_for_approval(PauseForApproval {
        pool: executor_pool(executor),
        ring,
        scope,
        secrets: &secrets,
        pending,
        allow_outgoing_draft: allow_draft,
    })
    .await
}

/// The executor context's pool (dispatch and executor
/// are built from the same store pool).
fn executor_pool(executor: &crate::run_tools::execute::RunToolExecutor) -> &PgPool {
    executor.pool()
}

/// The pre-TOOL-5 fallback pause: fenced
/// `waiting_input` with the small approval JSON naming
/// the pending call (memory mode, non-gate pauses).
pub async fn small_json_approval_pause(
    store: &crate::run_store::RunStore,
    run_id: &str,
    fence: i64,
    execution_id: &str,
    tool: &str,
    args: &serde_json::Value,
    effect_key: &str,
) -> Result<bool, String> {
    let checkpoint = serde_json::json!({
        "approvalPause": {
            "executionId": execution_id,
            "tool": tool,
            "args": args,
            "effectKey": effect_key,
        },
    });
    store
        .pause_for_approval_fenced(run_id, fence, checkpoint)
        .await
        .map_err(|error| error.to_string())
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let capped: String = text.chars().take(max - 1).collect();
    format!("{capped}…")
}

/// Pause the run for an answer. `Ok(true)` paused,
/// `Ok(false)` the lease was already lost (nothing
/// written), `Err` a storage failure.
pub async fn pause_for_answer(input: PauseForAnswer<'_>) -> Result<bool, String> {
    if let Some(execution_id) = input.execution_id
        && let Err(error) = input.wiring.save_capture(execution_id).await
    {
        tracing::warn!(error = %error, "turn checkpoint not saved for ask pause");
        input.wiring.drop_saved().await;
    }
    let run = &input.scope.run;
    let lease = input
        .scope
        .lease
        .as_ref()
        .ok_or_else(|| "ask pause without a run lease".to_owned())?;
    let safe_text = rakazo_core::secret_values::redact_secrets(input.text, input.secrets);
    let safe_detail = input.detail.map(|detail| {
        truncate(
            &rakazo_core::secret_values::redact_secrets(detail, input.secrets),
            MAX_DETAIL_LEN,
        )
    });
    let safe_actions: Option<Vec<(String, String)>> = input.actions.map(|actions| {
        actions
            .iter()
            .map(|action| {
                (
                    action.id.clone(),
                    rakazo_core::secret_values::redact_secrets(&action.label, input.secrets),
                )
            })
            .collect()
    });
    let wait_ask = safe_text.clone();
    let mut block = json!({
        "kind": "ask",
        "text": safe_text,
        "status": "pending",
    });
    if let Some(detail) = &safe_detail {
        block["detail"] = json!(detail);
        block["detailFormat"] = json!("text");
    }
    if let Some(actions) = &safe_actions {
        block["actions"] = json!(actions
            .iter()
            .map(|(id, label)| json!({"id": id, "label": label}))
            .collect::<Vec<_>>());
    }
    let offered_actions = input.actions.map(|actions| {
        actions
            .iter()
            .map(|action| (action.id.clone(), action.label.clone()))
            .collect::<Vec<(String, String)>>()
    });
    let mut tx = input
        .pool
        .begin()
        .await
        .map_err(|error| format!("pause transaction: {error}"))?;
    let paused = match pause_run_in(
        &mut tx,
        input.ring,
        PauseInput {
            space_id: &run.space_id,
            thread_id: &run.thread_id,
            bot_id: &run.bot_id,
            run_id: &run.run_id,
            attempt_id: run.attempt_id.as_deref(),
            lease: RunLeaseRef {
                owner: &lease.owner,
                fence: lease.fence,
            },
            blocks: vec![block],
            offered_actions,
            request_thread_id: None,
        },
        None,
    )
    .await
    {
        Ok(paused) => paused,
        Err(RunInputError::RunLost) => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    tx.commit()
        .await
        .map_err(|error| format!("pause commit: {error}"))?;
    rakazo_db::chat_blocks::notify_thread(
        input.pool,
        &paused.notify.thread_id,
        paused.notify.seq,
    )
    .await;
    if let Some(continuation) = &paused.continuation_run_id {
        rakazo_db::chat_blocks::wake_run(input.pool, continuation).await;
    }
    // TOOL-22: a delegated run paused for the user tells
    // the asking bot what it is waiting on.
    report_wait_notice(input.pool, input.ring, input.scope, lease, &wait_ask).await;
    Ok(true)
}

/// TOOL-22 wait notice: one status per pause attempt,
/// keyed by the attempt row (the same pause never repeats).
async fn report_wait_notice(
    pool: &sqlx::PgPool,
    ring: Option<&std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    scope: &RunToolScope,
    lease: &crate::run_tools::context::RunLease,
    ask: &str,
) {
    let run = &scope.run;
    if run.trigger != "bot_message" {
        return;
    }
    let wait_id = match &run.attempt_id {
        Some(attempt_id) => attempt_id.clone(),
        None => match rakazo_db::bot_outcomes::attempt_id_for(pool, &run.run_id, lease.fence).await {
            Ok(Some(attempt_id)) => attempt_id,
            _ => run.run_id.clone(),
        },
    };
    let reference = rakazo_db::bot_messages::BotRunRef {
        id: run.run_id.clone(),
        space_id: run.space_id.clone(),
        thread_id: run.thread_id.clone(),
        bot_id: run.bot_id.clone(),
        user_id: run.user_id.clone(),
        source_message_id: run.source_message_id.clone(),
    };
    let sender = rakazo_db::bot_messages::BotSender {
        id: run.bot_id.clone(),
        name: run.bot_name.clone(),
    };
    let lease_ref = (lease.owner.as_str(), lease.fence);
    if let Err(error) = crate::bot_outcomes::report_bot_message_wait(
        pool,
        ring,
        &reference,
        &sender,
        &run.trigger,
        ask,
        &wait_id,
        Some(lease_ref),
    )
    .await
    {
        tracing::warn!(run_id = %run.run_id, error = %error, "bot wait notice failed");
    }
}
