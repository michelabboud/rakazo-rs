//! Posting from a run (TOOL-2): the `RunToolContext`
//! methods tools write history through. Each write runs
//! its lease-checked transaction with retry on Postgres
//! serialization/deadlock aborts, then notifies realtime
//! listeners once committed (TS `commitAndNotifyRunMessage`
//! in `run-messages.ts`): concurrent runs in one thread
//! contend for its sequence counters, and Postgres aborts
//! a deadlock victim, which commits nothing.

use std::sync::Arc;
use std::time::Duration;

use rakazo_db::run_history::{
    HistoryError, NewMessage, Role, Written,
};
use serde_json::Value;

use super::context::RunToolContext;
use super::reply::ToolError;

pub(crate) fn history_error(error: HistoryError) -> ToolError {
    match error {
        HistoryError::RunLost | HistoryError::ThreadGone => ToolError::RunLost,
        HistoryError::Storage(error) => {
            tracing::warn!(error = %error, "run history storage failed");
            ToolError::Storage
        }
    }
}

fn is_retryable(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if matches!(db.code().as_deref(), Some("40P01" | "40001")))
}

fn is_retryable_history(error: &HistoryError) -> bool {
    matches!(error, HistoryError::Storage(inner) if is_retryable(inner))
}

fn jitter() -> Duration {
    let mut bytes = [0u8; 2];
    let millis = if getrandom::fill(&mut bytes).is_ok() {
        u16::from_le_bytes(bytes) % 20
    } else {
        0
    };
    Duration::from_millis(5 + millis as u64)
}

impl RunToolContext {
    pub(crate) fn run_write(&self) -> rakazo_db::run_history::RunWrite<'_> {
        rakazo_db::run_history::RunWrite {
            run_id: &self.run.run_id,
            space_id: &self.run.space_id,
            thread_id: &self.run.thread_id,
            bot_id: &self.run.bot_id,
            lease: self
                .lease
                .as_ref()
                .map(|lease| (lease.owner.as_str(), lease.fence)),
        }
    }

    fn default_mark_unread(&self) -> bool {
        self.run.trigger != "bot_message"
    }

    async fn notify(&self, written: &Written) {
        if let Some(seq) = written.event_seq {
            rakazo_db::run_history::notify_thread(&self.deps.pool, &self.run.thread_id, seq)
                .await;
        }
    }

    /// Post a bot message to the run's thread. Background
    /// runs (tickets) may only post ask/computer blocks;
    /// when nothing qualifies, nothing is written. Known
    /// secret values are redacted from block texts first.
    /// Returns the message id, or `None` when the background
    /// filter left nothing to post.
    pub async fn post_blocks(&self, blocks: Vec<Value>) -> Result<Option<String>, ToolError> {
        let blocks = if rakazo_core::runs::run_state::is_background_run_trigger(Some(
            &self.run.trigger,
        )) {
            blocks
                .into_iter()
                .filter(|block| {
                    matches!(
                        block.get("kind").and_then(Value::as_str),
                        Some("ask" | "computer")
                    )
                })
                .collect::<Vec<_>>()
        } else {
            blocks
        };
        if blocks.is_empty() {
            return Ok(None);
        }
        let secrets = self.secret_values();
        let blocks = rakazo_db::run_history::blocks::redact_blocks(&blocks, &secrets);
        let message = NewMessage {
            role: Role::Bot,
            blocks,
            tool_history: None,
            mark_unread: Some(self.default_mark_unread()),
            client_nonce: None,
        };
        let mut attempt = 0;
        loop {
            attempt += 1;
            let tx = self.begin_thread_write(&self.run.thread_id).await?;
            let outcome = add_and_commit(tx, self, &message).await;
            match outcome {
                Ok(written) => {
                    self.notify(&written).await;
                    return Ok(written.message_id);
                }
                Err(error) if is_retryable_history(&error) && attempt < 3 => {
                    tokio::time::sleep(jitter()).await;
                }
                Err(error) => return Err(history_error(error)),
            }
        }
    }

    /// Post `block`, replacing the matching block on the
    /// newest bot message this same run already posted.
    /// Returns the message id (`None` when nothing changed).
    pub async fn post_or_replace<F>(
        &self,
        block: Value,
        matches: F,
    ) -> Result<Option<String>, ToolError>
    where
        F: Fn(&Value) -> bool + Send + Sync + 'static,
    {
        if rakazo_core::runs::run_state::is_background_run_trigger(Some(&self.run.trigger)) {
            return Ok(None);
        }
        let secrets = self.secret_values();
        let block = rakazo_db::run_history::blocks::redact_blocks(&[block], &secrets)
            .into_iter()
            .next()
            .unwrap_or(Value::Null);
        let mark_unread = self.default_mark_unread();
        let matches = Arc::new(matches);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut tx = self.begin_thread_write(&self.run.thread_id).await?;
            let write = self.run_write();
            let outcome = async {
                let result = rakazo_db::run_history::add_or_replace_block_in(
                    &mut tx,
                    self.deps.ring.as_ref(),
                    &write,
                    block.clone(),
                    |value| matches(value),
                    Some(mark_unread),
                )
                .await?;
                tx.commit().await.map_err(HistoryError::Storage)?;
                Ok::<Written, HistoryError>(result)
            }
            .await;
            match outcome {
                Ok(written) => {
                    self.notify(&written).await;
                    return Ok(written.message_id);
                }
                Err(error) if is_retryable_history(&error) && attempt < 3 => {
                    tokio::time::sleep(jitter()).await;
                }
                Err(error) => return Err(history_error(error)),
            }
        }
    }

    /// Replace a block on one of this run's bot messages.
    pub async fn replace_block<F>(
        &self,
        message_id: &str,
        edit: F,
    ) -> Result<Option<String>, ToolError>
    where
        F: Fn(&Value) -> Option<Value> + Send + Sync + 'static,
    {
        let edit = Arc::new(edit);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut tx = self.begin_thread_write(&self.run.thread_id).await?;
            let write = self.run_write();
            let outcome = async {
                let result = rakazo_db::run_history::replace_block_in(
                    &mut tx,
                    self.deps.ring.as_ref(),
                    &write,
                    message_id,
                    |value| edit(value),
                )
                .await?;
                tx.commit().await.map_err(HistoryError::Storage)?;
                Ok::<Written, HistoryError>(result)
            }
            .await;
            match outcome {
                Ok(written) => {
                    self.notify(&written).await;
                    return Ok(written.message_id);
                }
                Err(error) if is_retryable_history(&error) && attempt < 3 => {
                    tokio::time::sleep(jitter()).await;
                }
                Err(error) => return Err(history_error(error)),
            }
        }
    }

    /// Append one event to the run's thread under the lease.
    pub async fn append_event(
        &self,
        kind: &str,
        payload: &Value,
    ) -> Result<rakazo_db::run_history::AppendedEvent, ToolError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut tx = self.begin_thread_write(&self.run.thread_id).await?;
            let write = self.run_write();
            let outcome = async {
                let event = rakazo_db::run_history::append_event_in(
                    &mut tx,
                    self.deps.ring.as_ref(),
                    &write,
                    kind,
                    payload,
                )
                .await?;
                tx.commit().await.map_err(HistoryError::Storage)?;
                Ok::<rakazo_db::run_history::AppendedEvent, HistoryError>(event)
            }
            .await;
            match outcome {
                Ok(event) => {
                    rakazo_db::run_history::notify_thread(
                        &self.deps.pool,
                        &self.run.thread_id,
                        event.seq,
                    )
                    .await;
                    return Ok(event);
                }
                Err(error) if is_retryable_history(&error) && attempt < 3 => {
                    tokio::time::sleep(jitter()).await;
                }
                Err(error) => return Err(history_error(error)),
            }
        }
    }
}

async fn add_and_commit(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    ctx: &RunToolContext,
    message: &NewMessage,
) -> Result<Written, HistoryError> {
    let write = ctx.run_write();
    let result = rakazo_db::run_history::add_message_in(
        &mut tx,
        ctx.deps.ring.as_ref(),
        &write,
        message,
    )
    .await?;
    tx.commit().await.map_err(HistoryError::Storage)?;
    Ok(result)
}
