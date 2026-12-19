//! MSG-10: a direct message from a linked or unknown
//! sender until a run is waiting (TS `direct-intake.ts`
//! prepare + deliver, D1-D13): identity gates, the inbound
//! touch, owner commands, link codes, open-signup
//! provisioning, then one turn through
//! `messaging_turns::append_turn` with the typed file
//! lines of D13 (downloads and sender ordering are
//! MSG-11). Routines a chat message starts are MSG-12's
//! fan-out; the direct path here starts the ordinary turn.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::PgPool;

use rakazo_adapters::messaging_receive::SinkFailure;
use rakazo_adapters::messaging_twa::MessagingInboundMessage;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::Actor;
use rakazo_core::bot_messages::sanitize_messaging_label;
use rakazo_core::messaging_commands::{MessagingCommand, parse_messaging_command};
use rakazo_db::chat_blocks;
use rakazo_db::messaging_accounts::{
    MessagingIdentity, RedeemOutcome, RedeemRequest, advance_last_inbound_at, linked_chat_thread,
    load_identity, normalize_link_code, record_inbound_touch, redeem_link_code,
};
use rakazo_db::messaging_commands::MessagingCommandsRepository;
use rakazo_db::messaging_outbound::MessagingOutboundRepository;
use rakazo_db::messaging_turns::{TurnError, TurnInput, append_turn};
use rakazo_db::space_changes;

use crate::messaging_receipts::{HandledCheck, MessagingReceipts};
use crate::rpc_computer2::ComputerSupervisor;
use crate::run_stop::{StopDeps, finish_stop};
use crate::store::BotNameSource;
use crate::store_pg::PgStore;

/// The auto-created bot's instructions on first contact
/// (TS `DEFAULT_MESSAGING_BOT_INSTRUCTIONS`).
const DEFAULT_BOT_INSTRUCTIONS: &str = "You are the owner's personal agent. The owner reaches you over chat; keep replies concise and conversational. Your first reply doubles as onboarding: briefly introduce yourself and what you can help with.";

/// The direct sink's state (TS `MessagingInboundDeps` narrowed).
pub struct MessagingDirectState {
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
    outbound: MessagingOutboundRepository,
    commands: MessagingCommandsRepository,
    receipts: Arc<MessagingReceipts>,
    store: PgStore,
    supervisor: Option<Arc<dyn ComputerSupervisor>>,
    open_signup: bool,
}

impl MessagingDirectState {
    pub fn new(
        pool: PgPool,
        ring: Option<Arc<ContentKeyRing>>,
        receipts: Arc<MessagingReceipts>,
        supervisor: Option<Arc<dyn ComputerSupervisor>>,
        open_signup: bool,
    ) -> Self {
        Self {
            outbound: MessagingOutboundRepository::new(pool.clone()),
            commands: MessagingCommandsRepository::new(pool.clone()),
            store: PgStore::new(pool.clone()),
            pool,
            ring,
            receipts,
            supervisor,
            open_signup,
        }
    }

    /// Handle one direct message (D1-D13). `Ok` drops and
    /// deliveries alike answer the platform 200; failures
    /// answer 500 so it redelivers whole (D11).
    pub async fn handle_direct(&self, event: &MessagingInboundMessage) -> Result<(), SinkFailure> {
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
                return Ok(());
            }
            if self
                .outbound
                .account_deactivated(&identity.user_id)
                .await
                .map_err(db_failure)?
            {
                return Ok(());
            }
            if self
                .outbound
                .space_paused(&identity.space_id)
                .await
                .map_err(db_failure)?
            {
                return Ok(());
            }
        }
        // D2: the message's own time, at most now.
        let now = Utc::now();
        let observed_at = event
            .sent_at_secs
            .map(|sent| DateTime::from_timestamp(sent, 0).unwrap_or(now))
            .map(|sent| sent.min(now))
            .unwrap_or(now);
        let display_name = sender_name(event);
        let ids = match &existing {
            Some(identity) => {
                match self
                    .existing_sender(event, identity, &text, observed_at, display_name.as_deref())
                    .await?
                {
                    ExistingOutcome::Done => return Ok(()),
                    ExistingOutcome::Deliver(ids) => ids,
                }
            }
            None => {
                // D8: a link code, else open signup with text.
                if self
                    .try_redeem(event, observed_at, display_name.as_deref())
                    .await?
                {
                    return Ok(());
                }
                if !self.open_signup || event.installation_space_id.is_some() || text.is_empty() {
                    return Ok(());
                }
                self.provision(event, observed_at, display_name.as_deref())
                    .await?
            }
        };
        self.deliver(event, &text, ids).await
    }

    /// The linked-sender half of intake (D3-D7): the touch,
    /// commands, a re-pasted code, or the deliverable ids.
    async fn existing_sender(
        &self,
        event: &MessagingInboundMessage,
        identity: &MessagingIdentity,
        text: &str,
        observed_at: DateTime<Utc>,
        display_name: Option<&str>,
    ) -> Result<ExistingOutcome, SinkFailure> {
        let command = parse_messaging_command(&event.content);
        // D3: read what YES/NO answers before the held
        // replies go out; a redelivery of the releasing
        // reply already answered nothing.
        let prompt = if matches!(
            command,
            Some(MessagingCommand::Approve | MessagingCommand::Decline)
        ) && identity.cap_release_handle.as_deref() != Some(event.handle.as_str())
        {
            self.commands
                .latest_prompt(&identity.id)
                .await
                .map_err(db_failure)?
        } else {
            None
        };
        // D4/D5: the touch, then the held replies if released.
        let touch = record_inbound_touch(
            &self.pool,
            identity,
            observed_at,
            &event.thread_id,
            display_name,
            &event.handle,
        )
        .await
        .map_err(db_failure)?;
        if touch.releases_held {
            self.send_identity(&identity.id).await;
        }
        // D6: nothing to deliver.
        if text.is_empty() && event.attachments.is_empty() {
            return Ok(ExistingOutcome::Done);
        }
        // D7: STOP, then YES/NO/LEAVE, then a code.
        if command == Some(MessagingCommand::Stop) {
            if event.attachments.is_empty() && event.media_url.is_none() {
                let thread_id = self.require_thread(identity).await?;
                if let Some((stop, receipt_id)) = self
                    .commands
                    .stop_owner_work(identity, &thread_id, &event.handle)
                    .await
                    .map_err(db_failure)?
                {
                    self.send_rows(&[receipt_id]).await;
                    if !stop.work.run_ids.is_empty()
                        && let Some(supervisor) = &self.supervisor
                    {
                        let deps = StopDeps {
                            pool: &self.pool,
                            supervisor: supervisor.as_ref(),
                            helper: None,
                        };
                        finish_stop(
                            &deps,
                            &identity.space_id,
                            &identity.user_id,
                            &thread_id,
                            stop,
                        )
                        .await;
                    }
                }
                return Ok(ExistingOutcome::Done);
            }
        } else if let Some(command) = command
            && command != MessagingCommand::Stop
        {
            let outcome = self
                .commands
                .apply_command(identity, command, prompt.as_ref(), Utc::now())
                .await
                .map_err(db_failure)?;
            if outcome.handled {
                self.send_rows(&outcome.outbound_ids).await;
                return Ok(ExistingOutcome::Done);
            }
        }
        if self.try_redeem(event, observed_at, display_name).await? {
            return Ok(ExistingOutcome::Done);
        }
        let thread_id = self.require_thread(identity).await?;
        Ok(ExistingOutcome::Deliver(DeliverIds {
            user_id: identity.user_id.clone(),
            space_id: identity.space_id.clone(),
            bot_id: identity.bot_id.clone(),
            thread_id,
        }))
    }

    async fn require_thread(&self, identity: &MessagingIdentity) -> Result<String, SinkFailure> {
        linked_chat_thread(
            &self.pool,
            &identity.space_id,
            &identity.user_id,
            &identity.bot_id,
        )
        .await
        .map_err(db_failure)?
        .ok_or_else(|| SinkFailure(format!("messaging identity {} has no thread", identity.id)))
    }

    /// Link-code redemption (C3): a redeemed or refused
    /// real code ends the intake; anything else falls through.
    async fn try_redeem(
        &self,
        event: &MessagingInboundMessage,
        observed_at: DateTime<Utc>,
        display_name: Option<&str>,
    ) -> Result<bool, SinkFailure> {
        let Some(code) = normalize_link_code(&event.content) else {
            return Ok(false);
        };
        let outcome = redeem_link_code(
            &self.pool,
            RedeemRequest {
                code: &code,
                provider: &event.provider,
                address: &event.from,
                display_name,
                dm_thread_id: Some(&event.thread_id),
                inbound_at: observed_at,
                space_id: event.installation_space_id.as_deref(),
                installation_id: event.installation_id.as_deref(),
            },
        )
        .await
        .map_err(db_failure)?;
        match outcome {
            RedeemOutcome::Linked(linked) => {
                self.send_identity(&linked.identity_id).await;
                space_changes::publish(
                    &self.pool,
                    &space_changes::preferences_scope(&linked.user_id),
                    rakazo_contracts::spaces::SpaceChangeKind::Preferences,
                )
                .await;
                Ok(true)
            }
            RedeemOutcome::Refused => Ok(true),
            RedeemOutcome::NotACode => Ok(false),
        }
    }

    /// The ordinary turn (D9/D10/D12/D13): text plus one
    /// unavailable line per file, trigger `messaging`, the
    /// linked-chat claim inside the transaction, and the
    /// receipt schedule after a run exists.
    async fn deliver(
        &self,
        event: &MessagingInboundMessage,
        text: &str,
        ids: DeliverIds,
    ) -> Result<(), SinkFailure> {
        let mut lines: Vec<String> = Vec::new();
        if !text.is_empty() {
            lines.push(text.to_owned());
        }
        for attachment in &event.attachments {
            lines.push(format!(
                "[file: {} (unavailable: not received)]",
                sanitize_messaging_label(&attachment.name)
            ));
        }
        let body = lines.join("\n");
        let blocks = if body.is_empty() {
            json!([])
        } else {
            json!([{"kind": "text", "text": body}])
        };
        let nonce = format!("messaging:{}:{}", event.provider, event.handle);
        let retry_blocks = blocks.clone();
        let turn = append_turn(
            &self.pool,
            self.ring.as_ref(),
            TurnInput {
                space_id: &ids.space_id,
                thread_id: &ids.thread_id,
                bot_id: &ids.bot_id,
                user_id: &ids.user_id,
                blocks,
                prompt: &body,
                trigger: "messaging",
                client_nonce: Some(&nonce),
                create_run: true,
                allow_parallel_run: false,
                link_message_to_run: false,
                model_pin: None,
                from_group: false,
                channel_id: None,
                linked_chat_claim: true,
            },
        )
        .await;
        let turn = match turn {
            Ok(turn) => turn,
            Err(TurnError::SpaceDeleting) => return Ok(()),
            Err(TurnError::ChatMoved) => {
                // D10: look up once more, once.
                let moved =
                    linked_chat_thread(&self.pool, &ids.space_id, &ids.user_id, &ids.bot_id)
                        .await
                        .map_err(db_failure)?;
                let Some(moved_thread_id) = moved.filter(|moved| *moved != ids.thread_id) else {
                    return Err(SinkFailure("owner chat moved".into()));
                };
                append_turn(
                    &self.pool,
                    self.ring.as_ref(),
                    TurnInput {
                        space_id: &ids.space_id,
                        thread_id: &moved_thread_id,
                        bot_id: &ids.bot_id,
                        user_id: &ids.user_id,
                        blocks: retry_blocks,
                        prompt: &body,
                        trigger: "messaging",
                        client_nonce: Some(&nonce),
                        create_run: true,
                        allow_parallel_run: false,
                        link_message_to_run: false,
                        model_pin: None,
                        from_group: false,
                        channel_id: None,
                        linked_chat_claim: true,
                    },
                )
                .await
                .map_err(turn_failure)?
            }
            Err(error) => return Err(turn_failure(error)),
        };
        if let Some(seq) = turn.event_seq {
            chat_blocks::notify_thread(&self.pool, &ids.thread_id, seq).await;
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
            space_changes::publish(
                &self.pool,
                &ids.space_id,
                rakazo_contracts::spaces::SpaceChangeKind::Runs,
            )
            .await;
        }
        Ok(())
    }

    /// Enqueues this identity's waiting outbound rows
    /// (TS `delivery.send` by identity).
    async fn send_identity(&self, identity_id: &str) {
        let ids: Vec<String> = sqlx::query_scalar(
            r#"SELECT id FROM messaging_outbound
               WHERE "identityId" = $1 AND status = 'pending'
               ORDER BY "createdAt" ASC"#,
        )
        .bind(identity_id)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        self.send_rows(&ids).await;
    }

    /// Enqueues due-now send jobs for the given rows (the
    /// backup rows carry the delayed retry).
    async fn send_rows(&self, outbound_ids: &[String]) {
        if outbound_ids.is_empty() {
            return;
        }
        let mut tx = match self.pool.begin().await {
            Ok(tx) => tx,
            Err(error) => {
                tracing::warn!(%error, "messaging send enqueue failed; backup job still queued");
                return;
            }
        };
        for id in outbound_ids {
            if let Err(error) = rakazo_db::PgJobQueue::enqueue_in(
                &mut tx,
                &rakazo_db::Job {
                    name: "messaging.send".to_owned(),
                    payload: json!({ "outboundId": id }),
                    queue_name: None,
                    available_at: None,
                    max_attempts: Some(rakazo_db::messaging_outbound::SEND_MAX_ATTEMPTS),
                    replace_key: Some(rakazo_db::messaging_outbound::send_job_key(id)),
                },
            )
            .await
            {
                tracing::warn!(%error, outbound_id = %id, "messaging send enqueue failed");
            }
        }
        if let Err(error) = tx.commit().await {
            tracing::warn!(%error, "messaging send enqueue commit failed");
        }
    }

    /// First-contact provisioning (D8; TS
    /// `provisionMessagingIdentity`): synthetic user =
    /// sha256(provider,address), their first live space or
    /// a bootstrapped personal one, their first bot or a
    /// fresh Assistant, and the identity row — every step
    /// resumable, a lost race returning the winner's ids.
    async fn provision(
        &self,
        event: &MessagingInboundMessage,
        observed_at: DateTime<Utc>,
        display_name: Option<&str>,
    ) -> Result<DeliverIds, SinkFailure> {
        let address = &event.from;
        if address.is_empty() || address.len() > 128 || address.chars().any(char::is_whitespace) {
            return Err(SinkFailure(format!(
                "Invalid messaging address for {}",
                event.provider
            )));
        }
        if let Some(identity) = load_identity(&self.pool, &event.provider, address)
            .await
            .map_err(db_failure)?
        {
            let thread_id = self.require_thread(&identity).await?;
            return Ok(DeliverIds {
                user_id: identity.user_id,
                space_id: identity.space_id,
                bot_id: identity.bot_id,
                thread_id,
            });
        }
        let user_id = synthetic_user_id(&event.provider, address);
        let email = self
            .ensure_synthetic_user(&user_id, &event.provider, address, display_name)
            .await?;
        let space_id = self.ensure_user_space(&user_id).await?;
        let bot_id = self
            .ensure_user_bot(&user_id, &space_id, &email, address, &event.provider)
            .await?;
        let thread_id = first_bot_thread(&self.pool, &bot_id)
            .await?
            .ok_or_else(|| SinkFailure(format!("bot {bot_id} has no thread after createBot")))?;
        let identity_id = chat_blocks::new_id("identity");
        let inserted = sqlx::query(
            r#"INSERT INTO messaging_identities
                 (id, provider, address, "displayName", "dmThreadId",
                  "lastInboundAt", "userId", "spaceId", "botId",
                  "outboundSinceInbound", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 0, now(), now())
               ON CONFLICT DO NOTHING"#,
        )
        .bind(&identity_id)
        .bind(&event.provider)
        .bind(address)
        .bind(display_name)
        .bind(&event.thread_id)
        .bind(observed_at)
        .bind(&user_id)
        .bind(&space_id)
        .bind(&bot_id)
        .execute(&self.pool)
        .await
        .map_err(db_failure)?;
        if inserted.rows_affected() == 0 {
            // A concurrent first-inbound won; pair with the
            // winner's bot and thread (TS).
            let winner = load_identity(&self.pool, &event.provider, address)
                .await
                .map_err(db_failure)?
                .ok_or_else(|| {
                    SinkFailure(format!(
                        "messaging identity for {} vanished after create failed",
                        event.provider
                    ))
                })?;
            let mut tx = self.pool.begin().await.map_err(db_failure)?;
            advance_last_inbound_at(&mut tx, &winner.id, observed_at)
                .await
                .map_err(db_failure)?;
            tx.commit().await.map_err(db_failure)?;
            let winner_thread = if winner.bot_id == bot_id {
                thread_id.clone()
            } else {
                first_bot_thread(&self.pool, &winner.bot_id)
                    .await?
                    .ok_or_else(|| SinkFailure(format!("bot {} has no thread", winner.bot_id)))?
            };
            return Ok(DeliverIds {
                user_id: winner.user_id,
                space_id: winner.space_id,
                bot_id: winner.bot_id,
                thread_id: winner_thread,
            });
        }
        Ok(DeliverIds {
            user_id,
            space_id,
            bot_id,
            thread_id,
        })
    }

    async fn ensure_synthetic_user(
        &self,
        user_id: &str,
        provider: &str,
        address: &str,
        display_name: Option<&str>,
    ) -> Result<String, SinkFailure> {
        let existing: Option<String> =
            sqlx::query_scalar(r#"SELECT email FROM "user" WHERE id = $1"#)
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_failure)?;
        if let Some(email) = existing {
            return Ok(email);
        }
        let fallback = format!(
            "{}{} {}",
            provider
                .chars()
                .next()
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or_default(),
            &provider[provider
                .char_indices()
                .nth(1)
                .map_or(provider.len(), |(i, _)| i)..],
            &address[address.len().saturating_sub(4)..]
        );
        let name = match display_name {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => rakazo_core::search_text::display_name(&fallback, &fallback),
        };
        let email = format!("msg-{}@messaging.invalid", random_hex(16));
        sqlx::query(
            r#"INSERT INTO "user" (id, name, email, "emailVerified", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, false, now(), now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(user_id)
        .bind(&name)
        .bind(&email)
        .execute(&self.pool)
        .await
        .map_err(db_failure)?;
        let stored: Option<String> =
            sqlx::query_scalar(r#"SELECT email FROM "user" WHERE id = $1"#)
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_failure)?;
        stored.ok_or_else(|| SinkFailure("synthetic user vanished".into()))
    }

    async fn ensure_user_space(&self, user_id: &str) -> Result<String, SinkFailure> {
        let existing: Option<String> = sqlx::query_scalar(
            r#"SELECT sm."spaceId" FROM space_members sm
               JOIN spaces s ON s.id = sm."spaceId"
               WHERE sm."userId" = $1 AND s."deletingAt" IS NULL
               ORDER BY sm."createdAt" ASC, sm.id ASC LIMIT 1"#,
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_failure)?;
        if let Some(space_id) = existing {
            return Ok(space_id);
        }
        // TS bootstrapUserSpace: a personal organization
        // whose id is the default space's id; every step
        // joins an existing row on conflict.
        let org_slug = format!("user-{}", &user_id[..user_id.len().min(12)]);
        let mut tx = self.pool.begin().await.map_err(db_failure)?;
        let org_id: String =
            match sqlx::query_scalar::<_, String>(r#"SELECT id FROM organization WHERE slug = $1"#)
                .bind(&org_slug)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_failure)?
            {
                Some(id) => id,
                None => {
                    sqlx::query(
                        r#"INSERT INTO organization (id, slug, name, "createdAt")
                       VALUES ($1, $2, 'Personal', now()) ON CONFLICT DO NOTHING"#,
                    )
                    .bind(random_hex(16))
                    .bind(&org_slug)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_failure)?;
                    sqlx::query_scalar::<_, String>(
                        r#"SELECT id FROM organization WHERE slug = $1"#,
                    )
                    .bind(&org_slug)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db_failure)?
                }
            };
        sqlx::query(
            r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'owner', now()) ON CONFLICT DO NOTHING"#,
        )
        .bind(random_hex(16))
        .bind(&org_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(db_failure)?;
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdByUserId", "createdAt")
               VALUES ($1, $1, 'Personal', true, $2, now()) ON CONFLICT DO NOTHING"#,
        )
        .bind(&org_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(db_failure)?;
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $2, $3, 'owner', now()) ON CONFLICT DO NOTHING"#,
        )
        .bind(random_hex(16))
        .bind(&org_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(db_failure)?;
        sqlx::query(
            r#"INSERT INTO memory_documents (id, "spaceId", "userId", scope, path, content, "createdAt", "updatedAt")
               SELECT $1, $2, $3, 'user', 'MEMORY.md',
                      '# Space memory' || chr(10) || chr(10) ||
                      'Preferences and context kept within this space live here.' || chr(10),
                      now(), now()
               WHERE NOT EXISTS (SELECT 1 FROM memory_documents
                                 WHERE "spaceId" = $2 AND "userId" = $3 AND scope = 'user' AND path = 'MEMORY.md')
               ON CONFLICT DO NOTHING"#,
        )
        .bind(random_hex(16))
        .bind(&org_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(db_failure)?;
        sqlx::query(
            r#"INSERT INTO notification_preferences (id, "spaceId", "userId")
               VALUES ($1, $2, $3) ON CONFLICT DO NOTHING"#,
        )
        .bind(random_hex(16))
        .bind(&org_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(db_failure)?;
        sqlx::query(
            r#"INSERT INTO deployment_settings (id, "updatedAt") VALUES ('default', now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .execute(&mut *tx)
        .await
        .map_err(db_failure)?;
        tx.commit().await.map_err(db_failure)?;
        Ok(org_id)
    }

    async fn ensure_user_bot(
        &self,
        user_id: &str,
        space_id: &str,
        email: &str,
        address: &str,
        provider: &str,
    ) -> Result<String, SinkFailure> {
        let existing: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM bots
               WHERE "spaceId" = $1 AND "userId" = $2 AND "archivedAt" IS NULL
               ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
        )
        .bind(space_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_failure)?;
        if let Some(bot_id) = existing {
            return Ok(bot_id);
        }
        let actor = Actor {
            user_id: rakazo_contracts::ids::Id::new(user_id.to_owned())
                .map_err(|error| SinkFailure(error.to_string()))?,
            space_id: rakazo_contracts::ids::Id::new(space_id.to_owned())
                .map_err(|error| SinkFailure(error.to_string()))?,
            email: email.to_owned(),
            is_deployment_owner: false,
        };
        let input = rakazo_contracts::bots::CreateBotInput {
            name: "Assistant".to_owned(),
            description: format!(
                "Personal agent for {address} ({provider}), auto-created on first message."
            ),
            instructions: DEFAULT_BOT_INSTRUCTIONS.to_owned(),
            notify_on_finish: true,
            ..Default::default()
        };
        let mut tx = self.pool.begin().await.map_err(db_failure)?;
        let bot_id = self
            .store
            .create_bot_on(&mut tx, &actor, &input, BotNameSource::Request)
            .await
            .map_err(|error| SinkFailure(error.to_string()))?;
        tx.commit().await.map_err(db_failure)?;
        // A concurrent provision may have created the bot
        // this attempt found none of; TS keeps the bot it
        // created and the identity race resolves the rest.
        Ok(bot_id)
    }
}

/// The deliverable ids for one direct message (TS
/// `ProvisionedMessagingIdentity`).
struct DeliverIds {
    user_id: String,
    space_id: String,
    bot_id: String,
    thread_id: String,
}

enum ExistingOutcome {
    Done,
    Deliver(DeliverIds),
}

/// The sender's cleaned display name (TS `senderName`).
fn sender_name(event: &MessagingInboundMessage) -> Option<String> {
    let label = event.from_label.as_deref()?;
    let cleaned = sanitize_messaging_label(label);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn db_failure(error: impl std::fmt::Display) -> SinkFailure {
    SinkFailure(error.to_string())
}

fn turn_failure(error: TurnError) -> SinkFailure {
    match error {
        TurnError::SpaceDeleting => SinkFailure("space is paused or being deleted".into()),
        TurnError::ChatMoved => SinkFailure("owner chat moved".into()),
        TurnError::Db(error) => SinkFailure(error.to_string()),
    }
}

/// TS `messagingUserId`: sha256 of the JSON `[provider,
/// address]` tuple, hex, `-msg` suffix.
fn synthetic_user_id(provider: &str, address: &str) -> String {
    use sha2::{Digest, Sha256};
    let encoded = serde_json::to_string(&[provider, address]).unwrap_or_default();
    let digest = Sha256::digest(encoded.as_bytes());
    format!("{digest:x}-msg")
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).expect("random bytes");
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn first_bot_thread(pool: &PgPool, bot_id: &str) -> Result<Option<String>, SinkFailure> {
    sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "botId" = $1
           ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(bot_id)
    .fetch_optional(pool)
    .await
    .map_err(db_failure)
}

/// D12's answered check: the run failed or was cancelled,
/// or it was mirrored and none of its bot replies still
/// has an unsent or handle-less outbound row.
async fn run_answered(pool: &PgPool, run_id: &str) -> bool {
    let row: Option<(String, Option<DateTime<Utc>>)> =
        sqlx::query_as(r#"SELECT status, "messagingMirroredAt" FROM runs WHERE id = $1"#)
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let Some((status, mirrored_at)) = row else {
        return false;
    };
    if status == "failed" || status == "cancelled" {
        return true;
    }
    if mirrored_at.is_none() {
        return false;
    }
    let replies: Vec<String> =
        sqlx::query_scalar(r#"SELECT id FROM messages WHERE "runId" = $1 AND role = 'bot'"#)
            .bind(run_id)
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    if replies.is_empty() {
        return true;
    }
    let unsent: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messaging_outbound
           WHERE "sourceMessageId" = ANY($1)
             AND (status <> 'sent' OR "providerHandle" IS NULL)"#,
    )
    .bind(&replies)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    unsent == 0
}
