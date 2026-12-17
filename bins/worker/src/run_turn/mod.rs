//! Worker wiring for saved turns (TOOL-10 step 5):
//! loads the checkpoint into the runtime request,
//! stashes per-call captures for pause-time saving,
//! claims steering mid-turn, and hands the turn back
//! between steps on worker drain. TS sources:
//! `run-turn.ts` (`handBackBetweenSteps`), `run-context.ts`
//! (`saveTurnCheckpoint`/`persistTurnCheckpoint`), and
//! `run-lifecycle.ts` (`requeueInterruptedRun`).

pub mod pause;
pub mod saved;
pub mod start;
pub mod steering;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rakazo_adapters::agent_runtime::AgentRunRequest;
use rakazo_adapters::types::AbortSignal;
use rakazo_auth::content_rows::ContentKeyRing;
use sqlx::PgPool;

use rakazo_contracts::ids::RunStatus;

use crate::run_store::RunStore;
use crate::run_tools::context::RunToolScope;
use crate::run_tools::execute::RunToolExecutor;
use saved::{Serializer, occurrences_in};

struct CaptureStore {
    by_execution: Mutex<HashMap<String, Serializer>>,
}

/// Per-turn saved-turn wiring held by dispatch.
pub struct TurnWiring {
    pool: Option<PgPool>,
    ring: Option<Arc<ContentKeyRing>>,
    run_id: String,
    space_id: String,
    lease_owner: String,
    lease_fence: i32,
    captures: Arc<CaptureStore>,
    executor: Option<Arc<RunToolExecutor>>,
}

impl TurnWiring {
    /// Wire saved-turn behaviour into the request:
    /// resumed checkpoint + occurrence restore, the
    /// capture stash, the steering claim, and the yield
    /// signal (worker drain). PG canonical runs only for
    /// storage-backed pieces; the yield signal always
    /// wires (`ctx.drain`).
    pub async fn wire(
        request: &mut AgentRunRequest,
        pool: Option<PgPool>,
        ring: Option<Arc<ContentKeyRing>>,
        scope: Option<&RunToolScope>,
        executor: Option<Arc<RunToolExecutor>>,
        drain: AbortSignal,
    ) -> Result<TurnWiring, String> {
        request.yield_signal = Some(drain);
        let captures = Arc::new(CaptureStore {
            by_execution: Mutex::new(HashMap::new()),
        });
        let Some(scope) = scope else {
            return Ok(TurnWiring {
                pool: None,
                ring,
                run_id: request.run_id.clone(),
                space_id: String::new(),
                lease_owner: String::new(),
                lease_fence: 0,
                captures,
                executor,
            });
        };
        let lease = scope.lease.clone();
        let wiring = TurnWiring {
            pool: pool.clone(),
            ring: ring.clone(),
            run_id: request.run_id.clone(),
            space_id: scope.run.space_id.clone(),
            lease_owner: lease
                .as_ref()
                .map(|lease| lease.owner.clone())
                .unwrap_or_default(),
            lease_fence: lease.as_ref().map(|lease| lease.fence).unwrap_or(0),
            captures: Arc::clone(&captures),
            executor: executor.clone(),
        };
        if let Some(pool) = &pool {
            if let Some(blob) = saved::load_saved(
                pool,
                ring.as_ref(),
                &request.run_id,
                &scope.run.space_id,
            )
            .await?
            {
                if let Some(executor) = &executor {
                    let entries = occurrences_in(&blob);
                    if !entries.is_empty() {
                        executor.restore_occurrences(&request.run_id, &entries);
                    }
                }
                request.turn_checkpoint = Some(blob);
            }
            let stash = Arc::clone(&captures);
            request.on_checkpoint = Some(Arc::new(move |serialize, execution_id| {
                let stash = Arc::clone(&stash);
                Box::pin(async move {
                    if let Ok(mut by_execution) = stash.by_execution.lock() {
                        by_execution.insert(execution_id, serialize);
                    }
                })
            }));
        }
        // TOOL-39 step B: seed saved-turn/history taints.
        if let Some(executor) = &executor {
            executor.seed_turn_taint(
                request.turn_checkpoint.is_some(),
                false,
                crate::run_tools::facts::history_replays_outside_content(&request.history),
            );
        }
        // TOOL-5 step 6: without a saved turn the model
        // is told in text which approved requests to
        // call (TS `buildApprovalContinuation`); a
        // restored turn replays the paused call itself.
        if request.turn_checkpoint.is_none()
            && let Some(executor) = &executor
            && let Some(text) = executor.approval_continuation_text()
        {
            request.instructions.push_str("\n\n");
            request.instructions.push_str(&text);
        }
        if let (Some(pool), Some(lease)) = (&pool, &lease) {
            request.claim_steering = Some(steering::claim_callback(
                pool.clone(),
                ring.clone(),
                scope.run.thread_id.clone(),
                scope.run.bot_id.clone(),
                request.run_id.clone(),
                lease.owner.clone(),
                lease.fence,
            ));
        }
        Ok(wiring)
    }

    fn stamp_occurrences(&self, blob: &str) -> String {
        match &self.executor {
            Some(executor) => saved::inject_occurrences(
                blob,
                &executor.occurrences_snapshot(&self.run_id),
            ),
            None => blob.to_owned(),
        }
    }

    async fn save_blob(&self, blob: &str) -> Result<(), String> {
        let pool = self.pool.as_ref().ok_or("no saved-turn storage")?;
        let blob = self.stamp_occurrences(blob);
        rakazo_db::run_turns::save(
            pool,
            self.ring.as_ref(),
            &self.run_id,
            &self.space_id,
            &self.lease_owner,
            self.lease_fence,
            &blob,
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Persist the capture taken before `execution_id`
    /// (approval/question pause). Errors when no capture
    /// was stashed for the call or the lease was lost.
    pub async fn save_capture(&self, execution_id: &str) -> Result<(), String> {
        let serializer = {
            let mut by_execution = self
                .captures
                .by_execution
                .lock()
                .map_err(|_| "capture lock poisoned".to_owned())?;
            by_execution.remove(execution_id)
        }
        .ok_or_else(|| format!("no turn capture for {execution_id}"))?;
        self.save_blob(&serializer()).await
    }

    /// Drop the saved turn (a pause with no capture: an
    /// earlier pause's turn must not resume this one).
    pub async fn drop_saved(&self) {
        let Some(pool) = &self.pool else { return };
        if let Err(error) = rakazo_db::run_turns::drop_turn(
            pool,
            &self.run_id,
            &self.space_id,
            &self.lease_owner,
            self.lease_fence,
        )
        .await
        {
            tracing::warn!(run_id = %self.run_id, error = %error, "saved turn drop failed");
        }
    }

    /// Save a between-steps hand-back checkpoint.
    /// Returns whether it landed under the lease.
    pub async fn save_yield_checkpoint(&self, checkpoint: &str) -> bool {
        match self.save_blob(checkpoint).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(run_id = %self.run_id, error = %error, "hand-back checkpoint save failed");
                false
            }
        }
    }

    /// Release the canonical run as queued due now and
    /// wake it (TS `requeueInterruptedRun`).
    pub async fn requeue_canonical(&self) -> bool {
        let Some(pool) = &self.pool else { return false };
        let released = sqlx::query(
            r#"UPDATE runs SET status = 'queued', error = NULL,
                 "leaseOwner" = NULL, "leaseExpiresAt" = NULL, "wakeAt" = now()
               WHERE id = $1 AND status = 'running'
                 AND "leaseOwner" = $2 AND "leaseFence" = $3"#,
        )
        .bind(&self.run_id)
        .bind(&self.lease_owner)
        .bind(self.lease_fence)
        .execute(pool)
        .await;
        match released {
            Ok(result) if result.rows_affected() == 1 => {
                rakazo_db::chat_blocks::wake_run(pool, &self.run_id).await;
                true
            }
            Ok(_) => false,
            Err(error) => {
                tracing::warn!(run_id = %self.run_id, error = %error, "hand-back requeue failed");
                false
            }
        }
    }
}

/// Whether a hand-back offer landed or the turn goes on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum YieldDisposition {
    HandedBack,
    Continue,
}

impl TurnWiring {
    /// TS hand-back between steps, consumer side: save
    /// the checkpoint under the lease, queue the mirror
    /// run fenced, then release the canonical run as
    /// queued due now with a wake. Any failure leaves the
    /// turn running here (the loop never retries).
    pub async fn handle_yielded(
        &self,
        store: &RunStore,
        checkpoint: &str,
        fence: i64,
    ) -> YieldDisposition {
        if !self.save_yield_checkpoint(checkpoint).await {
            return YieldDisposition::Continue;
        }
        match store.transition_fenced(&self.run_id, RunStatus::Queued, fence).await {
            Ok(true) => {}
            Ok(false) => return YieldDisposition::Continue,
            Err(error) => {
                tracing::warn!(run_id = %self.run_id, error = %error, "hand-back mirror transition failed");
                return YieldDisposition::Continue;
            }
        }
        if self.requeue_canonical().await {
            YieldDisposition::HandedBack
        } else {
            YieldDisposition::Continue
        }
    }
}
