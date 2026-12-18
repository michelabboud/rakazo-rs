//! Delivery of a finished generation to the chat (PAG-16 J9/J10,
//! PAG-17 Q6/Q7): save the file with its charge and spend in one
//! transaction, then post the message with the job's completion in
//! another. TS root: `mediaDelivery` in `media-video-poll.ts` over
//! `attachWorkspaceFileToThread` (PAG-19) and
//! `persistMessageInTransaction`.
//!
//! The file and the charge commit before the message; a crash
//! between them ends in the saved-artifact path of `generate`
//! (deliver, do not charge again — the charge row is once per
//! source and the spend row once per call id).

use std::sync::Arc;

use async_trait::async_trait;
use rakazo_adapters::media::Output;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads_attachments::is_attachment_image_mime_type;
use rakazo_db::media_jobs::{
    ArtifactRef, MediaJobs, MediaRunRef, OwnKeySpend, checkpoint_attach_in, complete_in,
    record_own_key_spend,
};
use rakazo_db::run_artifacts::{Attached, FileDeps, RunFile, attach_run_file};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

/// Why a settled hook refused its transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookError {
    /// The recipient is gone: undo the post (Q6).
    RecipientGone,
    /// The space paused mid-flight (RKZ01, Q12): undo everything
    /// and wait held.
    Paused,
    Other(String),
}

/// What runs inside the publish transaction after the message, and
/// inside the give-up transaction after the failure (TS
/// `onSettled`): for a poll, the recipient re-check and the
/// follow-up turn.
#[async_trait]
pub trait SettledHook: Send + Sync {
    async fn on_settled(
        &self,
        tx: &mut PgConnection,
        completed: bool,
    ) -> Result<(), HookError>;
}

/// Why delivery failed outside the settled hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliverError {
    Paused,
    Other(String),
}

impl From<HookError> for DeliverError {
    fn from(error: HookError) -> Self {
        match error {
            HookError::Paused => DeliverError::Paused,
            HookError::RecipientGone => {
                DeliverError::Other("media recipient is gone".to_owned())
            }
            HookError::Other(message) => DeliverError::Other(message),
        }
    }
}

/// The hosted charge committed with a stored output (TS
/// `StoredMediaCharge`).
#[derive(Clone, Debug)]
pub struct StoredCharge {
    pub organization_id: String,
    pub kind: &'static str,
    pub micros: i64,
}

/// One attach call's job facts (TS `attach` job parameter).
#[derive(Clone, Debug)]
pub struct AttachJob {
    pub id: String,
    /// The fetched result the job must still carry (`{provider,
    /// jobId?}`), compared as jsonb.
    pub result: Value,
    pub charge: Option<StoredCharge>,
    pub spend: Option<OwnKeySpend>,
}

/// The message block an artifact posts as (TS
/// `messageBlockForArtifact` in core): an image block for images,
/// a file block otherwise.
pub fn message_block_for_artifact(artifact: &ArtifactRef) -> Value {
    if is_attachment_image_mime_type(&artifact.mime_type) {
        json!({
            "kind": "image",
            "artifactId": artifact.id,
            "mimeType": artifact.mime_type,
            "name": artifact.name,
        })
    } else {
        json!({
            "kind": "file",
            "artifactId": artifact.id,
            "mimeType": artifact.mime_type,
            "name": artifact.name,
            "size": artifact.size,
        })
    }
}

/// What one delivery posts: the run it belongs to, the thread's
/// group, and — on the poll path — the settled hook and the
/// after-run message rule.
pub struct Delivery {
    pub jobs: MediaJobs,
    pub files: FileDeps,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub run: MediaRunRef,
    pub group_id: Option<String>,
    pub operation_id: String,
    /// Poll delivery posts after the run ended (allowCancelledRun).
    pub after_run: bool,
    pub provider_id: String,
    pub on_settled: Option<Arc<dyn SettledHook>>,
}

impl Delivery {
    /// Save the output file and, in the same transaction,
    /// checkpoint the job, charge the organization, and record
    /// own-key spend (J9).
    pub async fn attach(
        &self,
        output: &Output,
        file_name: &str,
        job: &AttachJob,
    ) -> Result<Attached, DeliverError> {
        let run = self.run.clone();
        let job_id = job.id.clone();
        let expected_result = job.result.clone();
        let charge = job.charge.clone();
        let spend = job.spend.clone();
        let attached = attach_run_file(
            &self.files,
            RunFile {
                space_id: &run.space_id,
                user_id: &run.user_id,
                bot_id: &run.bot_id,
                group_id: self.group_id.as_deref(),
                run_id: &run.id,
                path: file_name,
                name: None,
                description: None,
                bytes: &output.bytes,
            },
            |tx, artifact| {
                let run = run.clone();
                let job_id = job_id.clone();
                let expected_result = expected_result.clone();
                let charge = charge.clone();
                let spend = spend.clone();
                let artifact_id = artifact.id.clone();
                Box::pin(async move {
                    let mut checkpointed_result = expected_result
                        .as_object()
                        .cloned()
                        .unwrap_or_default();
                    checkpointed_result
                        .insert("artifactId".to_owned(), json!(artifact_id));
                    let new_result = Value::Object(checkpointed_result);
                    let checkpointed = checkpoint_attach_in(
                        tx,
                        &job_id,
                        &expected_result,
                        &new_result,
                    )
                    .await
                    .map_err(|error| {
                        rakazo_db::run_artifacts::AttachError::Message(error.to_string())
                    })?;
                    if !checkpointed {
                        return Err(rakazo_db::run_artifacts::AttachError::Message(
                            "Media attachment was already checkpointed".to_owned(),
                        ));
                    }
                    if let Some(charge) = &charge {
                        rakazo_db::billing::charge_media(
                            tx,
                            &charge.organization_id,
                            &format!("media:{job_id}"),
                            charge.kind,
                            charge.micros,
                        )
                        .await
                        .map_err(|error| {
                            rakazo_db::run_artifacts::AttachError::Message(error.to_string())
                        })?;
                    }
                    if let Some(spend) = &spend {
                        record_own_key_spend(tx, &run, &job_id, spend).await.map_err(|error| {
                            rakazo_db::run_artifacts::AttachError::Message(error.to_string())
                        })?;
                    }
                    Ok(())
                })
            },
        )
        .await
        .map_err(|error| match error {
            rakazo_db::run_artifacts::AttachError::Db(db) => {
                let _ = db;
                DeliverError::Other("media attachment failed".to_owned())
            }
            other => DeliverError::Other(other.to_string()),
        })?;
        Ok(attached)
    }

    /// Post the finished generation once, with the job's
    /// completion (J10): the claim, the message and the settled
    /// hook commit together, so a restarted poll cannot post
    /// twice and a job closed meanwhile is never posted. The
    /// thread is notified after commit.
    pub async fn publish(
        &self,
        pool: &PgPool,
        block: &Value,
        job_id: &str,
        artifact_id: &str,
    ) -> Result<(), DeliverError> {
        let mut tx = pool
            .begin()
            .await
            .map_err(|error| DeliverError::Other(error.to_string()))?;
        let claimed = complete_in(&mut tx, job_id, &self.provider_id, artifact_id)
            .await
            .map_err(|error| DeliverError::Other(error.to_string()))?;
        if !claimed {
            tx.rollback()
                .await
                .map_err(|error| DeliverError::Other(error.to_string()))?;
            return Ok(());
        }
        let write = rakazo_db::run_history::RunWrite {
            run_id: &self.run.id,
            space_id: &self.run.space_id,
            thread_id: &self.run.thread_id,
            bot_id: &self.run.bot_id,
            lease: None,
        };
        let message = rakazo_db::run_history::NewMessage {
            role: rakazo_db::run_history::Role::Bot,
            blocks: vec![block.clone()],
            tool_history: None,
            mark_unread: None,
            client_nonce: None,
        };
        let written = if self.after_run {
            rakazo_db::run_history::add_message_after_run_in(&mut tx, self.ring.as_ref(), &write, &message).await
        } else {
            rakazo_db::run_history::add_message_in(&mut tx, self.ring.as_ref(), &write, &message).await
        }
        .map_err(|error| DeliverError::Other(error.to_string()))?;
        if let Some(hook) = &self.on_settled {
            hook.on_settled(&mut tx, true).await.map_err(|error| {
                // Roll back below via drop; the error rides out.
                DeliverError::from(error)
            })?;
        }
        tx.commit()
            .await
            .map_err(|error| DeliverError::Other(error.to_string()))?;
        rakazo_db::run_history::notify_thread(
            pool,
            &self.run.thread_id,
            written.event_seq.unwrap_or(0),
        )
        .await;
        Ok(())
    }
}
