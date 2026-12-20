//! One claimed row's send (TS `sendRow`/`sendToThread` and the
//! invite flow), split out of `messaging_delivery.rs` for the
//! file-size ratchet. The drain loop that races these against the
//! claim deadline and settles them stays in the parent module.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rakazo_db::messaging_outbound::{
    DM_OUTBOUND_CAP, InviteGate, Lane, MessagingOutboundRepository, OutboundRow, lane_space_id,
};

use super::port::{Attachment, ChatSendError, ChatSender, SendRequest};
use super::{MessagingDelivery, provider_of_thread_id};

/// What sending one claimed row came to (TS `SendOutcome`).
#[derive(Debug)]
pub(super) enum RowOutcome {
    Sent {
        handle: String,
        provider: Option<String>,
        transport: Option<String>,
    },
    /// Will never go out and no file was loaded (or the file never
    /// existed): settles failed with no notice.
    Failed,
    /// Not sent and not failed: the conversation waits (sendblue
    /// cap, paused space or paused provider).
    Held,
    Error {
        permanent: bool,
        retry_after_ms: Option<i64>,
        message: String,
        /// Set when a file was loaded before the failure: a final
        /// failure records the Q6 notice naming it.
        attachment_name: Option<String>,
    },
}

fn error_outcome(error: ChatSendError, attachment_name: Option<String>) -> RowOutcome {
    if error.paused {
        return RowOutcome::Held;
    }
    RowOutcome::Error {
        permanent: error.permanent,
        retry_after_ms: error.retry_after_ms,
        message: error.message,
        attachment_name,
    }
}

pub(super) fn transient_error(message: String) -> RowOutcome {
    RowOutcome::Error {
        permanent: false,
        retry_after_ms: None,
        message,
        attachment_name: None,
    }
}

pub(super) fn is_unsolicited_direct_key(key: &str) -> bool {
    key.starts_with("connect:")
        || key.starts_with("command:connected:")
        || key.starts_with("invite:")
}

/// TS `fileArtifactId`: `msg:<message>:file:<artifact>`.
pub(super) fn file_artifact_id(key: &str) -> Option<&str> {
    let parts: Vec<&str> = key.split(':').collect();
    if parts.len() == 4 && parts[0] == "msg" && parts[2] == "file" && !parts[3].is_empty() {
        Some(parts[3])
    } else {
        None
    }
}

/// TS `connectInvitePair`: `connect:<requesterBotId>:<targetBotId>`.
pub(super) fn connect_invite_pair(key: &str) -> Option<(&str, &str)> {
    let parts: Vec<&str> = key.split(':').collect();
    if parts.len() == 3 && parts[0] == "connect" && !parts[1].is_empty() && !parts[2].is_empty() {
        Some((parts[1], parts[2]))
    } else {
        None
    }
}

/// Reads a file row's bytes by storage key (TS
/// `artifacts.get(storageKey, {spaceId, userId})`).
pub trait ArtifactReader: Send + Sync {
    fn read<'a>(
        &'a self,
        space_id: &'a str,
        storage_key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send + 'a>>;
}

/// The local artifact store, unsealing with the space key when the
/// bytes are sealed.
pub struct LocalArtifactReader {
    files: rakazo_db::artifact_files::ArtifactFiles,
    pool: sqlx::PgPool,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
}

impl LocalArtifactReader {
    pub fn new(
        files: rakazo_db::artifact_files::ArtifactFiles,
        pool: sqlx::PgPool,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        Self { files, pool, ring }
    }
}

impl ArtifactReader for LocalArtifactReader {
    fn read<'a>(
        &'a self,
        space_id: &'a str,
        storage_key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send + 'a>> {
        Box::pin(async move {
            self.files
                .read_bytes(&self.pool, self.ring.as_deref(), space_id, storage_key)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Never fails the send: the message is already out, so a lost
/// count must not resend it (TS `countOutbound`, Q14).
async fn count_outbound(repo: &MessagingOutboundRepository, row_id: &str, identity_id: &str) {
    if repo.count_outbound(identity_id).await.is_err() {
        tracing::warn!(outbound_id = %row_id, class = "database", "messaging outbound counter error");
    }
}

/// Sends one claimed DM row (TS `sendRow` dm arm, Q2-Q8/Q10/Q14).
async fn deliver_dm(
    repo: &MessagingOutboundRepository,
    sender: &dyn ChatSender,
    artifacts: &dyn ArtifactReader,
    row: &OutboundRow,
) -> RowOutcome {
    let Some(identity_id) = row.identity_id.clone() else {
        return RowOutcome::Failed;
    };
    let identity = match repo.load_identity(&identity_id).await {
        Ok(Some(identity)) => identity,
        Ok(None) => return RowOutcome::Failed,
        Err(_) => return transient_error("messaging identity load failed".to_owned()),
    };
    match repo.account_deactivated(&identity.user_id).await {
        Ok(true) => return RowOutcome::Failed,
        Ok(false) => {}
        Err(_) => return transient_error("account deactivation check failed".to_owned()),
    }
    match repo.space_paused(&identity.space_id).await {
        Ok(true) => return RowOutcome::Held,
        Ok(false) => {}
        Err(_) => return transient_error("space pause check failed".to_owned()),
    }
    // Reply-only platforms keep unsolicited notices in Rakazo (Q2).
    let caps = sender.capabilities(&identity.provider);
    if caps.reply_only && is_unsolicited_direct_key(&row.idempotency_key) {
        return RowOutcome::Failed;
    }
    // Customer-service window at send time, checked again per attempt.
    if let Some(window_ms) = caps.window_ms {
        match identity.last_inbound_at {
            Some(last) if Utc::now() - last < chrono::Duration::milliseconds(window_ms as i64) => {}
            _ => return RowOutcome::Failed,
        }
    }
    if !sender
        .can_send_direct(
            &identity.provider,
            &identity.address,
            identity.last_inbound_at,
        )
        .await
    {
        return RowOutcome::Failed;
    }
    // Sendblue's consecutive-outbound vendor cap (Q3).
    if identity.provider == "sendblue" && identity.outbound_since_inbound >= DM_OUTBOUND_CAP {
        return RowOutcome::Held;
    }
    // Q4: learn and cache the conversation id.
    let thread_id = match identity.dm_thread_id.clone() {
        Some(thread_id) => thread_id,
        None => match sender
            .open_direct_thread(&identity.provider, &identity.address)
            .await
        {
            Ok(thread_id) => {
                if let Err(e) = repo.set_dm_thread_id(&identity.id, &thread_id).await {
                    if rakazo_db::messaging_outbound::database_unavailable(&e) {
                        return transient_error("messaging thread store failed".to_owned());
                    }
                    return transient_error("messaging thread store failed".to_owned());
                }
                thread_id
            }
            Err(e) => return error_outcome(e, None),
        },
    };
    // Q7/Q8: connection invites go out under the connection lock.
    if let Some(pair) = connect_invite_pair(&row.idempotency_key) {
        let outcome = send_connect_invite(
            repo,
            sender,
            row,
            &thread_id,
            &identity.provider,
            &identity.address,
            pair,
        )
        .await;
        if matches!(outcome, RowOutcome::Sent { .. }) {
            count_outbound(repo, &row.id, &identity.id).await;
        }
        return outcome;
    }
    // Q5: a reply's file row sends the artifact it names.
    let mut attachment: Option<Attachment> = None;
    let mut attachment_name: Option<String> = None;
    if let Some(artifact_id) = file_artifact_id(&row.idempotency_key) {
        let artifact = match repo.load_artifact(artifact_id, &identity.space_id).await {
            Ok(Some(artifact)) => artifact,
            Ok(None) => return RowOutcome::Failed,
            Err(_) => return transient_error("messaging artifact load failed".to_owned()),
        };
        attachment_name = Some(artifact.name.clone());
        let data = match artifacts
            .read(&identity.space_id, &artifact.storage_key)
            .await
        {
            Ok(data) => data,
            Err(_) => {
                return RowOutcome::Error {
                    permanent: false,
                    retry_after_ms: None,
                    message: "messaging artifact read failed".to_owned(),
                    attachment_name,
                };
            }
        };
        attachment = Some(Attachment {
            name: artifact.name,
            mime_type: artifact.mime_type,
            data,
        });
    }
    let request = SendRequest {
        provider: identity.provider.clone(),
        thread_id,
        address: Some(identity.address.clone()),
        body: row.body.clone(),
        idempotency_key: Some(row.idempotency_key.clone()),
        attachment,
    };
    match sender.send(request).await {
        Ok(sent) => {
            count_outbound(repo, &row.id, &identity.id).await;
            RowOutcome::Sent {
                handle: sent.handle,
                provider: Some(identity.provider.clone()),
                transport: sent.transport,
            }
        }
        Err(e) => error_outcome(e, attachment_name),
    }
}

/// Delivers a connect invite while holding the connection row lock
/// (Q7/Q8). At most once: any error once the provider call started
/// settles the row failed; a database failure before the call
/// leaves the row to its backup job; a paused provider holds it.
#[allow(clippy::too_many_arguments)]
async fn send_connect_invite(
    repo: &MessagingOutboundRepository,
    sender: &dyn ChatSender,
    row: &OutboundRow,
    thread_id: &str,
    provider: &str,
    address: &str,
    pair: (&str, &str),
) -> RowOutcome {
    let whole = async {
        let mut tx = match repo.pool().begin().await {
            Ok(tx) => tx,
            Err(e) => {
                return if rakazo_db::messaging_outbound::database_unavailable(&e) {
                    transient_error("messaging invite transaction failed".to_owned())
                } else {
                    RowOutcome::Failed
                };
            }
        };
        let gate = match repo
            .connect_invite_gate(&mut tx, &row.id, pair.0, pair.1)
            .await
        {
            Ok(gate) => gate,
            Err(e) => {
                let _ = tx.rollback().await;
                return if rakazo_db::messaging_outbound::database_unavailable(&e) {
                    transient_error("messaging invite gate failed".to_owned())
                } else {
                    RowOutcome::Failed
                };
            }
        };
        if gate == InviteGate::Refuse {
            let _ = tx.rollback().await;
            return RowOutcome::Failed;
        }
        // The provider call has started: from here an error never
        // retries the invite.
        let request = SendRequest {
            provider: provider.to_owned(),
            thread_id: thread_id.to_owned(),
            address: Some(address.to_owned()),
            body: row.body.clone(),
            idempotency_key: None,
            attachment: None,
        };
        match sender.send(request).await {
            Ok(sent) => {
                if let Err(e) = tx.commit().await {
                    tracing::warn!(outbound_id = %row.id, error = %e, "messaging invite commit failed");
                }
                RowOutcome::Sent {
                    handle: sent.handle,
                    provider: Some(provider.to_owned()),
                    transport: sent.transport,
                }
            }
            Err(e) => {
                let _ = tx.rollback().await;
                if e.paused {
                    RowOutcome::Held
                } else {
                    RowOutcome::Failed
                }
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(20), whole).await {
        Ok(outcome) => outcome,
        // The 20 s transaction bound: the call was attempted, so
        // the invite settles failed and is never tried again.
        Err(_) => RowOutcome::Failed,
    }
}

/// Group posts, the group intro, and team-chat replies go straight
/// to their provider thread (TS `sendToThread`).
async fn deliver_thread(
    repo: &MessagingOutboundRepository,
    sender: &dyn ChatSender,
    row: &OutboundRow,
) -> RowOutcome {
    let Some(thread_id) = row.thread_id.clone() else {
        return RowOutcome::Failed;
    };
    if (row.kind == "group" || row.kind == "intro")
        && let Some(source_id) = &row.source_message_id
    {
        match repo.source_thread_user(source_id).await {
            Ok(Some(user_id)) => match repo.account_deactivated(&user_id).await {
                Ok(true) => return RowOutcome::Failed,
                Ok(false) => {}
                Err(_) => return transient_error("account deactivation check failed".to_owned()),
            },
            Ok(None) => {}
            Err(_) => return transient_error("messaging source load failed".to_owned()),
        }
    }
    match lane_space_id(repo.pool(), &Lane::Thread(thread_id.clone())).await {
        Ok(Some(space_id)) => match repo.space_paused(&space_id).await {
            Ok(true) => return RowOutcome::Held,
            Ok(false) => {}
            Err(_) => return transient_error("space pause check failed".to_owned()),
        },
        Ok(None) => {}
        Err(_) => return transient_error("space pause check failed".to_owned()),
    }
    let provider = provider_of_thread_id(&thread_id).to_owned();
    let request = SendRequest {
        provider: provider.clone(),
        thread_id,
        address: None,
        body: row.body.clone(),
        idempotency_key: Some(row.idempotency_key.clone()),
        attachment: None,
    };
    match sender.send(request).await {
        Ok(sent) => RowOutcome::Sent {
            handle: sent.handle,
            provider: if provider.is_empty() {
                None
            } else {
                Some(provider)
            },
            transport: sent.transport,
        },
        Err(e) => error_outcome(e, None),
    }
}

/// Sends one claimed row (TS `sendRow`'s work).
pub(super) async fn deliver_row(
    repo: &MessagingOutboundRepository,
    sender: &dyn ChatSender,
    artifacts: &dyn ArtifactReader,
    row: &OutboundRow,
) -> RowOutcome {
    if row.kind != "dm" {
        return deliver_thread(repo, sender, row).await;
    }
    deliver_dm(repo, sender, artifacts, row).await
}

/// A send that outlived its deadline and then went out: record
/// it against its own claim, and carry the lane on (Q12).
#[allow(clippy::too_many_arguments)]
pub(super) fn settle_late(
    repo: MessagingOutboundRepository,
    sender: Arc<dyn ChatSender>,
    artifacts: Arc<dyn ArtifactReader>,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    row: OutboundRow,
    claimed_at: DateTime<Utc>,
    outcome: RowOutcome,
    lane: Lane,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(settle_late_inner(
        repo, sender, artifacts, ring, row, claimed_at, outcome, lane,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn settle_late_inner(
    repo: MessagingOutboundRepository,
    sender: Arc<dyn ChatSender>,
    artifacts: Arc<dyn ArtifactReader>,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    row: OutboundRow,
    claimed_at: DateTime<Utc>,
    outcome: RowOutcome,
    lane: Lane,
) {
    let RowOutcome::Sent {
        handle,
        provider,
        transport,
    } = outcome
    else {
        return;
    };
    let delivery = MessagingDelivery::with_sender(repo, sender, artifacts, ring);
    let settled = delivery
        .settle_with_retry(&row, claimed_at, || {
            delivery.repo.finish_sent(
                &row,
                claimed_at,
                provider.as_deref(),
                &handle,
                transport.as_deref(),
            )
        })
        .await;
    match settled {
        Ok(true) => {
            if !delivery.lane_paused(&lane).await.unwrap_or(false) {
                let _ = delivery.drain_lane(&lane, None).await;
            }
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(outbound_id = %row.id, error = %error, "messaging late send bookkeeping error");
        }
    }
}
