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
    Ok(true)
}
