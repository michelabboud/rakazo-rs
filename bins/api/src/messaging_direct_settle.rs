//! MSG-11: the settle half of direct intake (TS
//! `messaging/intake/direct-intake.ts` prepare + settle):
//! the webhook entry, the backup job's recording, the
//! sender turn that posts or hands off, and quiet turns.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use chrono::{DateTime, Utc};

use rakazo_adapters::messaging_receive::SinkFailure;

use rakazo_adapters::messaging_twa::MessagingInboundMessage;
use rakazo_contracts::threads::{attachment_block, prompt_text_for_attachments};
use rakazo_core::inbound_files::{
    DIRECT_MESSAGE_SETTLE_BUDGET, FILES_NOT_RECEIVED_BODY, files_not_received_key,
    messaging_message_nonce, settle_due_at_ms, settle_job_key, settle_queue,
};

use rakazo_db::chat_blocks;
use rakazo_db::inbound_routines::DeliverError;
use rakazo_db::messaging_accounts::{linked_chat_thread, load_identity};
use rakazo_db::messaging_groups::{
    GroupTarget, MessagingGroupsRepository, RoutineWakeEvent, WakeFile,
};
use rakazo_db::messaging_outbound::{Lane, NewOutboundRow};
use rakazo_db::messaging_turns::{TurnError, TurnInput, append_turn};
use rakazo_db::queue_order::{
    inbound_arrival_time_ms, lock_queue_in, release_followers_in, seal_settle_text, stopped_since,
};

use crate::messaging_direct::{
    DeliverIds, ExistingOutcome, MessagingDirectState, db_failure, run_answered, sender_name,
};
use crate::messaging_intake::{
    Arrival, MediaSlot, PreparedAction, PreparedSlot, SettleAttachment, SettleJobRec,
    SettlePayload, StoredMedia, best_effort, settle_job, turn_error_text,
};
use crate::messaging_receipts::HandledCheck;

/// Platform bot tokens for file downloads, by provider
/// and Slack installation when the event carries one.
impl MessagingDirectState {
    /// Answers a direct message's webhook once the
    /// message is safe; its files start downloading
    /// then, and it reaches the bot in its sender's
    /// order (TS `handleDirectEvent`, F3/F4). `Ok` drops
    /// and answered webhooks alike; failures answer 500
    /// so the platform redelivers whole.
    pub async fn handle_direct(
        self: &Arc<Self>,
        event: &MessagingInboundMessage,
    ) -> Result<(), SinkFailure> {
        let sender = serde_json::to_string(&[&event.provider, &event.from]).unwrap_or_default();
        let behind = self.intake.senders.busy(&sender).await;
        // Nothing of theirs is pending here; the job
        // queue is asked about its own once they are known.
        if !behind {
            self.intake.handed_off.lock().await.remove(&sender);
        }
        let arrival = self.intake.register_arrival(&sender).await;
        let slot = PreparedSlot::new();

        let state = Arc::clone(self);
        let prepare_event = event.clone();
        let prepare_arrival = Arc::clone(&arrival);
        let prepare_slot = Arc::clone(&slot);
        tokio::spawn(async move {
            let outcome = state
                .prepare(&prepare_event, behind, &prepare_arrival)
                .await;
            prepare_arrival.end_record_turn();
            prepare_slot.set(outcome);
        });

        let state = Arc::clone(self);
        let turn_arrival = Arc::clone(&arrival);
        let turn_slot = Arc::clone(&slot);
        let turn_sender = sender.clone();
        tokio::spawn(async move {
            let outcome = state
                .intake
                .senders
                .run(&turn_sender, async {
                    match turn_slot.wait().await {
                        Ok(Some(action)) => state.run_settle(action, &turn_arrival).await,
                        Ok(None) => Ok(()),
                        // A failed preparation is the webhook's
                        // failure; the turn itself only cleans up.
                        Err(_) => Ok(()),
                    }
                })
                .await;
            state.intake.pending_done(&turn_arrival).await;
            turn_arrival.finish_turn(outcome).await;
        });

        let prepared = slot.wait().await?;
        if prepared.as_ref().is_some_and(PreparedAction::inline) {
            arrival.wait_turn_done().await;
            if let Some(Err(error)) = arrival.turn_outcome().await {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Everything a direct message needs before its
    /// webhook is answered (TS `prepareDirectEvent`):
    /// the identity, owner commands and link codes, and
    /// for a message that settles later, its backup job.
    /// Returns None when nothing is left to deliver.
    async fn prepare(
        self: &Arc<Self>,
        event: &MessagingInboundMessage,
        behind: bool,
        arrival: &Arc<Arrival>,
    ) -> Result<Option<PreparedAction>, SinkFailure> {
        let attachments = &event.attachments;
        let text = [
            event.content.as_str(),
            event.media_url.as_deref().unwrap_or_default(),
        ]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n");

        let existing = load_identity(&self.pool, &event.provider, &event.from)
            .await
            .map_err(db_failure)?;
        // D1: another space's installation, a deactivated
        // person, or a paused space: drop with success.
        if let Some(identity) = &existing {
            if let Some(installation_space_id) = &event.installation_space_id
                && &identity.space_id != installation_space_id
            {
                return Ok(None);
            }
            if self
                .outbound
                .account_deactivated(&identity.user_id)
                .await
                .map_err(db_failure)?
            {
                return Ok(None);
            }
            if self
                .outbound
                .space_paused(&identity.space_id)
                .await
                .map_err(db_failure)?
            {
                return Ok(None);
            }
        }
        let now = Utc::now();
        let observed_at = event
            .sent_at_secs
            .map(|sent| DateTime::from_timestamp(sent, 0).unwrap_or(now))
            .map(|sent| sent.min(now))
            .unwrap_or(now);
        let display_name = sender_name(event);
        let had_existing = existing.is_some();
        let ids = match &existing {
            Some(identity) => {
                match self
                    .existing_sender(
                        event,
                        identity,
                        &text,
                        observed_at,
                        display_name.as_deref(),
                        arrival,
                    )
                    .await?
                {
                    ExistingOutcome::Done => return Ok(None),
                    ExistingOutcome::Deliver(ids) => ids,
                }
            }
            None => {
                if self
                    .try_redeem(event, observed_at, display_name.as_deref())
                    .await?
                {
                    return Ok(None);
                }
                if !self.open_signup || event.installation_space_id.is_some() || text.is_empty() {
                    return Ok(None);
                }
                self.provision(event, observed_at, display_name.as_deref())
                    .await?
            }
        };

        let deadline = arrival.wall_arrived + DIRECT_MESSAGE_SETTLE_BUDGET;
        // Earlier messages of theirs may still be with
        // their backup jobs: this one follows them there
        // rather than overtaking them (F5).
        let own_job = if had_existing && !behind {
            let identity_id = ids
                .identity_id
                .clone()
                .ok_or_else(|| SinkFailure("messaging identity vanished during intake".into()))?;
            self.follow_queued_jobs(&arrival.sender, &identity_id, event)
                .await?
        } else {
            false
        };
        if attachments.is_empty()
            && !behind
            && self.intake.handed_off_get(&arrival.sender).await.is_none()
        {
            return Ok(Some(PreparedAction::Inline {
                event: event.clone(),
                ids,
                own_job,
            }));
        }
        // Its backup job cannot download files, so while
        // this process stops, a file message fails its
        // webhook and the provider delivers it again.
        if self.intake.is_closing() && !attachments.is_empty() {
            return Err(SinkFailure(
                "messaging inbound refused a file message while shutting down".into(),
            ));
        }
        let message = serde_json::to_string(&[&event.provider, &event.handle]).unwrap_or_default();
        // The provider delivered it again while its files
        // are still downloading here.
        if self.intake.settling_contains(&message).await {
            return Ok(None);
        }
        self.intake.settling_insert(message.clone(), arrival).await;
        match self.record_and_start(event, &ids, arrival, &deadline).await {
            Ok(action) => Ok(action),
            Err(error) => {
                self.intake.settling_remove(&message).await;
                Err(error)
            }
        }
    }

    /// Records the backup settle job in its record turn,
    /// then starts the downloads (TS `prepareDirectEvent`
    /// tail): the job keeps what the person wrote, sealed,
    /// and never the media link that rides along.
    async fn record_and_start(
        self: &Arc<Self>,
        event: &MessagingInboundMessage,
        ids: &DeliverIds,
        arrival: &Arc<Arrival>,
        deadline: &Instant,
    ) -> Result<Option<PreparedAction>, SinkFailure> {
        let identity_id = match &ids.identity_id {
            Some(identity_id) => identity_id.clone(),
            None => load_identity(&self.pool, &event.provider, &event.from)
                .await
                .map_err(db_failure)?
                .map(|identity| identity.id)
                .ok_or_else(|| SinkFailure("messaging identity vanished".into()))?,
        };
        // After the jobs of the sender's earlier messages
        // here; its arrival time is taken then too, so it
        // falls after a stop sent before it.
        arrival.wait_record_turn().await;
        let received_at = inbound_arrival_time_ms(&self.pool)
            .await
            .map_err(db_failure)?;
        arrival.set_received_at(received_at);
        let sealed = seal_settle_text(
            self.ring.as_ref(),
            &ids.space_id,
            &event.provider,
            &event.handle,
            &identity_id,
            &event.content,
        )
        .map_err(db_failure)?;
        let payload = SettlePayload {
            provider: event.provider.clone(),
            handle: event.handle.clone(),
            identity_id: identity_id.clone(),
            space_id: ids.space_id.clone(),
            bot_id: ids.bot_id.clone(),
            received_at,
            text: sealed,
            attachments: event
                .attachments
                .iter()
                .take(rakazo_core::inbound_files::SETTLE_MAX_ATTACHMENTS)
                .map(|attachment| SettleAttachment {
                    name: attachment.name.clone(),
                    mime_type: attachment.mime_type.clone(),
                    // Only a whole number at least 0 rides
                    // along (TS `Number.isSafeInteger`).
                    size: attachment
                        .size
                        .filter(|size| *size >= 0 && *size <= 9_007_199_254_740_991),
                })
                .collect(),
            follower: None,
        };
        let due_ms = settle_due_at_ms(received_at);
        let job = settle_job(&payload, due_ms);
        let mut tx = self.pool.begin().await.map_err(db_failure)?;
        let recorded = rakazo_db::PgJobQueue::enqueue_in(&mut tx, &job).await;
        arrival.end_record_turn();
        recorded.map_err(db_failure)?;
        tx.commit().await.map_err(db_failure)?;
        *arrival.job.lock().await = Some(SettleJobRec { payload, due_ms });
        if self.intake.is_closing() {
            let message =
                serde_json::to_string(&[&event.provider, &event.handle]).unwrap_or_default();
            self.intake.settling_remove(&message).await;
            match self.intake.handing_off.lock().await.clone() {
                Some(shutdown) => self.due_by_shutdown(&shutdown, arrival).await,
                None => self.hand_off_to_job(arrival).await,
            }
            return Ok(None);
        }
        // The files download from now on, whatever is
        // ahead of the message in its sender's queue;
        // only handing the message to the bot waits.
        let slot = MediaSlot::new();
        arrival.set_media(Arc::clone(&slot)).await;
        let state = Arc::clone(self);
        let media_event = event.clone();
        let media_ids = ids.clone();
        let media_deadline = *deadline;
        tokio::spawn(async move {
            let outcome = state
                .store_media(&media_event, &media_ids, media_deadline)
                .await
                .map_err(|error| error.to_string());
            slot.set(outcome);
        });
        Ok(Some(PreparedAction::Deferred {
            event: event.clone(),
            ids: ids.clone(),
        }))
    }

    /// Settles one prepared message in its sender's turn.
    async fn run_settle(
        self: &Arc<Self>,
        action: PreparedAction,
        arrival: &Arc<Arrival>,
    ) -> Result<(), SinkFailure> {
        match action {
            PreparedAction::Inline {
                event,
                ids,
                own_job,
            } => {
                match self
                    .deliver_message(&event, &ids, &StoredMedia::default(), false)
                    .await?
                {
                    DeliverOutcome::Delivered(_) => {}
                    DeliverOutcome::SpaceDeleting => return Ok(()),
                }
                // A redelivery of a message that once went
                // to its backup job: that job has nothing
                // left to do, and must not hold the sender's
                // next messages back.
                if own_job && let Some(identity_id) = &ids.identity_id {
                    best_effort(
                        "end a redelivered inbound message's own backup job",
                        self.end_own_job(identity_id, &event).await,
                    );
                }
                Ok(())
            }
            PreparedAction::Deferred { event, ids } => {
                self.settle_direct_message(&event, &ids, arrival).await;
                Ok(())
            }
        }
    }

    /// Settles a message whose webhook was answered, in
    /// its sender's turn (TS `settleDirectMessage`, F10):
    /// once its files are in, the bot's turn, and one
    /// notice to the sender when files did not arrive,
    /// which commits with the end of its backup job.
    /// Never fails outward: a failure hands the message,
    /// and the sender's messages queued behind it, to
    /// their backup jobs at once.
    async fn settle_direct_message(
        self: &Arc<Self>,
        event: &MessagingInboundMessage,
        ids: &DeliverIds,
        arrival: &Arc<Arrival>,
    ) {
        let message = serde_json::to_string(&[&event.provider, &event.handle]).unwrap_or_default();
        let outcome = self.settle_here(event, ids, arrival).await;
        match outcome {
            Ok(SettleHereOutcome::Settled | SettleHereOutcome::HandedOff) => {}
            Err(SettleHereError::SpaceDeleting) => {
                self.hand_off_to_job(arrival).await;
            }
            Err(SettleHereError::Failed(error)) => {
                tracing::error!(%error, "messaging inbound settle failed; its backup job takes over");
                self.hand_off_to_job(arrival).await;
            }
        }
        self.intake.settling_remove(&message).await;
    }

    async fn settle_here(
        self: &Arc<Self>,
        event: &MessagingInboundMessage,
        ids: &DeliverIds,
        arrival: &Arc<Arrival>,
    ) -> Result<SettleHereOutcome, SettleHereError> {
        let media = match arrival.media_slot().await {
            Some(slot) => slot
                .wait()
                .await
                .map_err(|error| SettleHereError::Failed(SinkFailure(error)))?,
            None => Arc::new(StoredMedia::default()),
        };
        // A shutdown hands the message to its backup job.
        if self.intake.is_closing() {
            return Ok(SettleHereOutcome::HandedOff);
        }
        // The sender's earlier messages are with their
        // backup jobs: this one follows them there instead
        // of settling here (TS: handedOff at settle time).
        if self.intake.handed_off_get(&arrival.sender).await.is_some() {
            if self.intake.is_closing() {
                return Ok(SettleHereOutcome::HandedOff);
            }
            self.hand_off_to_job(arrival).await;
            return Ok(SettleHereOutcome::HandedOff);
        }
        let quiet = match arrival.job.lock().await.clone() {
            Some(rec) => stopped_since(
                &self.pool,
                &rec.payload.identity_id,
                rec.payload.received_at,
            )
            .await
            .map_err(|error| SettleHereError::Failed(db_failure(error)))?,
            None => false,
        };
        if self.intake.is_closing() {
            return Ok(SettleHereOutcome::HandedOff);
        }
        // From here the message is this path's: a shutdown
        // must not also make its job due.
        arrival.delivering.store(true, Ordering::SeqCst);
        let unavailable = match self.deliver_message(event, ids, &media, quiet).await {
            Ok(DeliverOutcome::Delivered(lines)) => lines,
            Ok(DeliverOutcome::SpaceDeleting) => return Err(SettleHereError::SpaceDeleting),
            Err(error) => return Err(SettleHereError::Failed(error)),
        };
        // In one transaction under the queue's order lock:
        // the F9 reply, the job's end, the followers' release.
        let lane = self
            .finish_settle_job(arrival, &unavailable)
            .await
            .map_err(SettleHereError::Failed)?;
        // The notice is recorded with its own backup, so a
        // failed send here is retried there.
        if let Some(created_ids) = lane {
            self.send_rows(&created_ids).await;
        }
        Ok(SettleHereOutcome::Settled)
    }

    /// The settle-here transaction (F10): under the
    /// queue's order lock, the files-not-received reply,
    /// the job's deletion and the followers' release.
    /// Returns the reply row's send-job ids to enqueue.
    async fn finish_settle_job(
        &self,
        arrival: &Arc<Arrival>,
        unavailable: &[String],
    ) -> Result<Option<Vec<String>>, SinkFailure> {
        let _writes = arrival.writes.lock().await;
        let Some(rec) = arrival.job.lock().await.clone() else {
            return Ok(None);
        };
        let queue = settle_queue(&rec.payload.identity_id);
        let key = settle_job_key(&rec.payload.provider, &rec.payload.handle);
        let mut tx = self.pool.begin().await.map_err(db_failure)?;
        lock_queue_in(&mut tx, &queue).await.map_err(db_failure)?;
        let mut created = Vec::new();
        if !unavailable.is_empty() {
            created = self
                .outbound
                .record_in(
                    &mut tx,
                    &Lane::Dm(rec.payload.identity_id.clone()),
                    &[NewOutboundRow {
                        id: chat_blocks::new_id("outbound"),
                        idempotency_key: files_not_received_key(
                            &rec.payload.provider,
                            &rec.payload.handle,
                        ),
                        kind: "dm".to_owned(),
                        identity_id: Some(rec.payload.identity_id.clone()),
                        thread_id: None,
                        body: FILES_NOT_RECEIVED_BODY.to_owned(),
                        source_message_id: None,
                    }],
                    false,
                )
                .await
                .map_err(db_failure)?;
        }
        rakazo_db::PgJobQueue::cancel_in(&mut tx, &key)
            .await
            .map_err(db_failure)?;
        release_followers_in(&mut tx, &queue, Some(&key))
            .await
            .map_err(db_failure)?;
        tx.commit().await.map_err(db_failure)?;
        *arrival.job.lock().await = None;
        Ok(Some(created))
    }

    /// Hands the message, with its stored files, to the
    /// bot (TS `deliverDirectMessage`): text plus one
    /// line per missing file, artifact blocks, the
    /// attachment prompt, trigger `messaging`, the
    /// linked-chat claim inside the transaction. A quiet
    /// message only joins the chat. Returns the lines of
    /// the files that did not arrive.
    async fn deliver_message(
        &self,
        event: &MessagingInboundMessage,
        ids: &DeliverIds,
        stored: &StoredMedia,
        quiet: bool,
    ) -> Result<DeliverOutcome, SinkFailure> {
        // W10: message routines own the delivery when one
        // starts, before the ordinary turn — unless the
        // owner's STOP already quieted this message. A lost
        // claim counts as started, as in TS.
        if !quiet {
            let groups = match &self.ring {
                Some(ring) => {
                    MessagingGroupsRepository::with_keyring(self.pool.clone(), ring.clone())
                }
                None => MessagingGroupsRepository::new(self.pool.clone()),
            };
            let target = GroupTarget {
                space_id: ids.space_id.clone(),
                user_id: ids.user_id.clone(),
                bot_id: ids.bot_id.clone(),
                thread_id: ids.thread_id.clone(),
            };
            let transcripts: Vec<(&str, &str)> = stored
                .refs
                .iter()
                .filter_map(|reference| {
                    reference
                        .transcript
                        .as_deref()
                        .map(|transcript| (reference.name.as_str(), transcript))
                })
                .collect();
            let files: Vec<WakeFile<'_>> = stored
                .refs
                .iter()
                .map(|reference| WakeFile {
                    name: &reference.name,
                    mime_type: &reference.mime_type,
                    size: Some(reference.size),
                })
                .collect();
            let wake = RoutineWakeEvent {
                provider: &event.provider,
                handle: &event.handle,
                from: &event.from,
                from_label: event.from_label.as_deref(),
                channel_name: None,
                content: &event.content,
                media_url: event.media_url.as_deref(),
                is_direct: true,
                transcripts,
                files,
                unavailable: stored.unavailable.clone(),
            };
            let attachment_blocks: Vec<serde_json::Value> = stored
                .refs
                .iter()
                .map(|reference| {
                    serde_json::to_value(attachment_block(reference)).unwrap_or_default()
                })
                .collect();
            match groups
                .wake_direct_routines(&target, &wake, attachment_blocks)
                .await
            {
                Ok(true) => return Ok(DeliverOutcome::Delivered(stored.unavailable.clone())),
                Ok(false) => {}
                Err(DeliverError::ChatMoved) => {
                    return Ok(DeliverOutcome::Delivered(stored.unavailable.clone()));
                }
                Err(DeliverError::SpaceDeleting) => {
                    return Ok(DeliverOutcome::SpaceDeleting);
                }
                Err(DeliverError::ClaimLost) => {
                    return Ok(DeliverOutcome::Delivered(stored.unavailable.clone()));
                }
                Err(DeliverError::Db(error)) => return Err(db_failure(error)),
            }
        }
        let text = [
            event.content.as_str(),
            event.media_url.as_deref().unwrap_or_default(),
        ]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
        let body = std::iter::once(text)
            .chain(stored.unavailable.iter().cloned())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let mut blocks: Vec<serde_json::Value> = Vec::new();
        if !body.is_empty() {
            blocks.push(serde_json::json!({ "kind": "text", "text": body }));
        }
        for reference in &stored.refs {
            blocks.push(serde_json::to_value(attachment_block(reference)).unwrap_or_default());
        }
        let prompt = prompt_text_for_attachments(Some(&body), &stored.refs);
        let nonce = messaging_message_nonce(&event.provider, &event.handle);
        let thread_used = self
            .append_turn_for(
                ids,
                serde_json::Value::Array(blocks.clone()),
                &prompt,
                &nonce,
                quiet,
                &ids.thread_id,
            )
            .await;
        let turn = match thread_used {
            Ok(turn) => turn,
            Err(DeliverTurn::SpaceDeleting) => {
                return Ok(DeliverOutcome::SpaceDeleting);
            }
            Err(DeliverTurn::ChatMoved) => {
                // Recheck once: if the bot switched chats
                // after prepare resolved the thread, never
                // write into the stale chat. Files stored
                // for the old chat make this path unsafe.
                if !stored.refs.is_empty() {
                    return Err(SinkFailure("owner chat moved".into()));
                }
                let moved =
                    linked_chat_thread(&self.pool, &ids.space_id, &ids.user_id, &ids.bot_id)
                        .await
                        .map_err(db_failure)?;
                let Some(moved_id) = moved.filter(|moved| *moved != ids.thread_id) else {
                    return Err(SinkFailure("owner chat moved".into()));
                };
                match self
                    .append_turn_for(
                        ids,
                        serde_json::Value::Array(blocks),
                        &prompt,
                        &nonce,
                        quiet,
                        &moved_id,
                    )
                    .await
                {
                    Ok(turn) => turn,
                    Err(DeliverTurn::SpaceDeleting) => {
                        return Ok(DeliverOutcome::SpaceDeleting);
                    }
                    Err(DeliverTurn::ChatMoved) => {
                        return Err(SinkFailure("owner chat moved".into()));
                    }
                    Err(DeliverTurn::Failed(error)) => return Err(error),
                }
            }
            Err(DeliverTurn::Failed(error)) => return Err(error),
        };
        if let Some(seq) = turn.event_seq {
            chat_blocks::notify_thread(&self.pool, &turn.thread_id, seq).await;
        }
        if let Some(run_id) = &turn.run_id {
            chat_blocks::wake_run(&self.pool, run_id).await;
            let pool = self.pool.clone();
            let run_id = run_id.clone();
            self.receipts.acknowledge(
                &event.thread_id,
                &event.handle,
                Arc::new(
                    move || -> rakazo_adapters::object_storage::BoxFuture<'static, bool> {
                        let pool = pool.clone();
                        let run_id = run_id.clone();
                        Box::pin(async move { run_answered(&pool, &run_id).await })
                    },
                ) as HandledCheck,
            );
        }
        if turn.created_run {
            rakazo_db::space_changes::publish(
                &self.pool,
                &ids.space_id,
                rakazo_contracts::spaces::SpaceChangeKind::Runs,
            )
            .await;
        }
        Ok(DeliverOutcome::Delivered(stored.unavailable.clone()))
    }

    async fn append_turn_for(
        &self,
        ids: &DeliverIds,
        blocks: serde_json::Value,
        prompt: &str,
        nonce: &str,
        quiet: bool,
        thread_id: &str,
    ) -> Result<DeliveredTurn, DeliverTurn> {
        let turn = append_turn(
            &self.pool,
            self.ring.as_ref(),
            TurnInput {
                space_id: &ids.space_id,
                thread_id,
                bot_id: &ids.bot_id,
                user_id: &ids.user_id,
                blocks,
                prompt,
                trigger: "messaging",
                client_nonce: Some(nonce),
                create_run: !quiet,
                allow_parallel_run: false,
                link_message_to_run: false,
                model_pin: None,
                from_group: false,
                channel_id: None,
                linked_chat_claim: true,
                cross_space_sender_bot_id: None,
                team_chat_claim: None,
            },
        )
        .await;
        match turn {
            Ok(turn) => Ok(DeliveredTurn {
                run_id: turn.run_id,
                created_run: turn.created_run,
                event_seq: turn.event_seq,
                thread_id: thread_id.to_owned(),
            }),
            Err(TurnError::SpaceDeleting) => Err(DeliverTurn::SpaceDeleting),
            Err(TurnError::ChatMoved) => Err(DeliverTurn::ChatMoved),
            Err(error) => Err(DeliverTurn::Failed(SinkFailure(turn_error_text(error)))),
        }
    }
}

enum SettleHereError {
    SpaceDeleting,
    Failed(SinkFailure),
}

enum SettleHereOutcome {
    Settled,
    HandedOff,
}

enum DeliverOutcome {
    Delivered(Vec<String>),
    SpaceDeleting,
}

enum DeliverTurn {
    SpaceDeleting,
    ChatMoved,
    Failed(SinkFailure),
}

struct DeliveredTurn {
    run_id: Option<String>,
    created_run: bool,
    event_seq: Option<i32>,
    thread_id: String,
}
