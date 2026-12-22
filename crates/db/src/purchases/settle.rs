//! The poll job and its settle (BIL-17 J): check a
//! pending purchase with the wallet, write the status
//! once under the `updatedAt` fence, release the
//! count, and wake the bot on a change it has not
//! seen. The sweep re-enqueues due polls whose job
//! was lost. TS root: `purchase-poll.ts`.

use chrono::{DateTime, Utc};

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::seal_mirror_prompt;

use crate::billing::spending::release_unpaid_tx;
use crate::onboarding_chat::sealing_key;
use crate::payment_wallets::WalletServiceError;

use super::rows::{defer_poll_row, load_due_purchases, settle_row_tx};
use super::service::enqueue_purchase_poll;
use super::{
    POLL_RETRY_MS, PURCHASE_POLL_DEADLINE_MS, PURCHASE_POLL_MS, PurchaseRow, PurchaseService,
    Result,
};

const WAKE_STATUSES: [&str; 6] = [
    "approved",
    "denied",
    "expired",
    "needs_action",
    "canceled",
    "failed",
];

/// The wake prompt (identity and status only;
/// provider text is untrusted).
pub fn purchase_wake_prompt(purchase_id: &str, status: &str) -> String {
    format!("Purchase {purchase_id} is {status}. Use purchase_status to continue.")
}

struct Committed {
    next_poll_at: Option<DateTime<Utc>>,
    wake_run_id: Option<String>,
}

impl PurchaseService {
    /// Check one purchase the wallet owner has not
    /// decided yet, and wake its bot on a change
    /// (J1-J4).
    pub async fn poll_purchase(&self, purchase_id: &str) -> Result<()> {
        let Some(provider) = self.provider.clone() else {
            return Ok(());
        };
        let row = sqlx::query(
            r#"SELECT id, "operationKey", "spaceId", "userId", "botId", "threadId",
                 "threadGeneration", provider, "remoteId", "merchantName", "merchantUrl",
                 amount, currency, status, "approvalUrl", "nextPollAt", "wokenStatus",
                 "credentialType", "merchantAccountId", "paymentChallenge",
                 "requestCiphertext", "cardCiphertext", "tokenCiphertext", "createdAt",
                 "updatedAt"
               FROM purchases WHERE id = $1 AND provider = $2"#,
        )
        .bind(purchase_id)
        .bind(provider.id())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(());
        };
        let row = super::rows::purchase_row_from(row);
        if row.next_poll_at.is_none() {
            return Ok(());
        }
        if !row.is_pending() {
            self.settle(&row, &row.status.clone(), None).await?;
            return Ok(());
        }
        if Utc::now().timestamp_millis() - row.created_at.timestamp_millis()
            >= PURCHASE_POLL_DEADLINE_MS
        {
            self.settle(&row, "expired", None).await?;
            return Ok(());
        }
        let snapshot = self.fetch_purchase(&provider, &row).await;
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(WalletServiceError::Rejected(_)) => {
                // The provider no longer knows this
                // purchase; asking again cannot succeed.
                self.settle(&row, "failed", None).await?;
                return Ok(());
            }
            Err(error) => {
                // A disconnected wallet may be
                // reconnected before the deadline;
                // keep trying until then.
                match &error {
                    WalletServiceError::Disconnected => {
                        tracing::warn!("purchase poll waiting on a wallet connection");
                    }
                    other => {
                        let kind = match other {
                            WalletServiceError::ProviderFailed(kind) => *kind,
                            WalletServiceError::SecretUnavailable => "unavailable",
                            WalletServiceError::Db(_) => "database",
                            WalletServiceError::NoProvider => "none",
                            _ => "provider",
                        };
                        tracing::warn!("purchase poll deferred: {kind}");
                    }
                }
                let next_poll_at =
                    Utc::now() + chrono::Duration::milliseconds(POLL_RETRY_MS);
                if defer_poll_row(&self.pool, &row, next_poll_at).await? {
                    enqueue_purchase_poll(self, &row.id, Some(next_poll_at)).await;
                }
                return Ok(());
            }
        };
        let approval = snapshot
            .approval_url
            .clone()
            .or_else(|| row.approval_url.clone());
        let status = snapshot.status.as_str().to_owned();
        self.settle(&row, &status, Some(approval.as_deref())).await?;
        Ok(())
    }

    /// Settle one poll (J5-J8): lock the chat row
    /// where space, user and generation still match,
    /// write the purchase where `updatedAt` is
    /// unchanged, release the count in the same
    /// transaction, and wake at most once per status.
    pub async fn settle(
        &self,
        row: &PurchaseRow,
        status: &str,
        approval_url: Option<Option<&str>>,
    ) -> Result<()> {
        let key = sealing_key(&self.pool, self.ring.as_deref(), &row.space_id)
            .await
            .map_err(|e| super::PurchaseError::Internal(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        // Same lock order as clearing chat: thread
        // first, then the run it queues.
        let thread_touched = sqlx::query(
            r#"UPDATE threads SET "nextEventSeq" = "nextEventSeq" + 0
               WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3
                 AND "historyCompactionGeneration" = $4"#,
        )
        .bind(&row.thread_id)
        .bind(&row.space_id)
        .bind(&row.user_id)
        .bind(row.thread_generation)
        .execute(&mut *tx)
        .await?;
        let member: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&row.space_id)
        .bind(&row.user_id)
        .fetch_optional(&mut *tx)
        .await?;
        let bot: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM bots WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3 AND "archivedAt" IS NULL"#,
        )
        .bind(&row.bot_id)
        .bind(&row.space_id)
        .bind(&row.user_id)
        .fetch_optional(&mut *tx)
        .await?;
        let attached = thread_touched.rows_affected() > 0 && member.is_some() && bot.is_some();
        let pending = super::PENDING_STATUSES.contains(&status);
        let next_poll_at =
            pending.then(|| Utc::now() + chrono::Duration::milliseconds(PURCHASE_POLL_MS));
        let wake = attached
            && WAKE_STATUSES.contains(&status)
            && row.woken_status.as_deref() != Some(status);
        let updated = settle_row_tx(
            &mut tx,
            row,
            status,
            approval_url,
            next_poll_at,
            wake.then_some(status),
        )
        .await?;
        if !updated {
            tx.rollback().await?;
            return Ok(());
        }
        release_unpaid_tx(&mut tx, &row.operation_key, status).await?;
        let mut committed = Committed {
            next_poll_at,
            wake_run_id: None,
        };
        if wake {
            let client_nonce = format!("purchase-wake:{}:{}", row.id, status);
            let prior: Option<String> = sqlx::query_scalar(
                r#"SELECT id FROM runs WHERE "spaceId" = $1 AND "clientNonce" = $2"#,
            )
            .bind(&row.space_id)
            .bind(&client_nonce)
            .fetch_optional(&mut *tx)
            .await?;
            if prior.is_none() {
                let prompt = purchase_wake_prompt(&row.id, status);
                let task_id = rakazo_auth::generate_session_token()
                    .map_err(|_| super::PurchaseError::SecretUnavailable)?;
                let task_id = format!("task-{task_id}");
                let sealed_prompt = match &key {
                    Some(key) => seal_mirror_prompt(
                        key,
                        &ContentLocation {
                            table: "tasks".to_owned(),
                            column: "prompt".to_owned(),
                            row_id: task_id.clone(),
                            owner: row.thread_id.clone(),
                        },
                        &prompt,
                    ),
                    None => prompt.clone(),
                };
                sqlx::query(
                    r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
                       VALUES ($1, $2, $3, $4, $5, $6, 'queued', now(), now())"#,
                )
                .bind(&task_id)
                .bind(&row.space_id)
                .bind(&row.bot_id)
                .bind(&row.thread_id)
                .bind(&row.user_id)
                .bind(&sealed_prompt)
                .execute(&mut *tx)
                .await?;
                let run_id = rakazo_auth::generate_session_token()
                    .map_err(|_| super::PurchaseError::SecretUnavailable)?;
                let run_id = format!("run-{run_id}");
                sqlx::query(
                    r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
                         status, trigger, "clientNonce", "createdAt", "updatedAt")
                       VALUES ($1, $2, $3, $4, $5, $6, 'queued', 'purchase', $7, now(), now())"#,
                )
                .bind(&run_id)
                .bind(&row.space_id)
                .bind(&row.bot_id)
                .bind(&row.thread_id)
                .bind(&task_id)
                .bind(&row.user_id)
                .bind(&client_nonce)
                .execute(&mut *tx)
                .await?;
                let sealed_mirror = match &key {
                    Some(key) => seal_mirror_prompt(
                        key,
                        &ContentLocation {
                            table: "rakazo_runs".to_owned(),
                            column: "prompt".to_owned(),
                            row_id: run_id.clone(),
                            owner: row.thread_id.clone(),
                        },
                        &prompt,
                    ),
                    None => prompt.clone(),
                };
                sqlx::query(
                    r#"INSERT INTO public.rakazo_runs
                         (run_id, bot_id, thread_id, prompt, model_provider, model_id, status, status_history,
                          task_id, space_id, user_id, created_at, updated_at, trigger)
                       SELECT id, "botId", "threadId", $2, "modelProvider", "modelId", status,
                              jsonb_build_array(status), "taskId", "spaceId", "userId", "createdAt", "updatedAt", trigger
                       FROM runs WHERE id = $1
                       ON CONFLICT (run_id) DO NOTHING"#,
                )
                .bind(&run_id)
                .bind(&sealed_mirror)
                .execute(&mut *tx)
                .await?;
                committed.wake_run_id = Some(run_id);
            }
        }
        tx.commit().await?;
        if let Some(run_id) = &committed.wake_run_id {
            wake_run_enqueue(&self.queue, run_id).await;
        }
        if committed.next_poll_at.is_some() {
            enqueue_purchase_poll(self, &row.id, committed.next_poll_at).await;
        }
        Ok(())
    }

    /// Re-enqueue purchases whose poll is due (J9):
    /// up to 100 of the configured provider,
    /// oldest first, without a due time.
    pub async fn reconcile_due_purchases(&self) -> Result<()> {
        let Some(provider) = &self.provider else {
            return Ok(());
        };
        let due = load_due_purchases(&self.pool, provider.id(), Utc::now(), 100).await?;
        for purchase_id in due {
            enqueue_purchase_poll(self, &purchase_id, None).await;
        }
        Ok(())
    }
}

/// Enqueue `run.continue` for a woken run; a failure
/// only logs (the run stays queued for the sweeps).
pub async fn wake_run_enqueue(queue: &crate::queue::PgJobQueue, run_id: &str) {
    let job = crate::queue::Job {
        name: "run.continue".to_owned(),
        payload: serde_json::json!({ "runId": run_id }),
        queue_name: None,
        available_at: None,
        max_attempts: None,
        replace_key: Some(format!("run:{run_id}")),
    };
    if let Err(error) = queue.enqueue(&job).await {
        tracing::error!("run wake failed: {error}");
    }
}

