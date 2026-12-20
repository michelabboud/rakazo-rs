//! MSG-12: group-chat membership and fan-out (G1-G15), plus the
//! messaging routine wakes (W1/W4/W6/W9/W10) that share the
//! inbound delivery path.
//! TS sources: `apps/api/src/messaging/messaging-channel-events.ts`
//! (`handleChannelEvent`, departures, the roster transaction,
//! invites, intro, fan-out), `messaging-routine-wakes.ts`
//! (`wakeMessageRoutines`), `inbound-delivery.prompt.ts`
//! (`formatMessagingEventPrompt`), and the ordinary-turn send in
//! `packages/db/src/threads/events.ts` (`sendUserMessage`).

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::error::Error as SqlxError;

use crate::chat_blocks;
use crate::error::{DbError, Result};
use crate::inbound_routines::DeliverError;
use crate::messaging_outbound::{Lane, MessagingOutboundRepository, NewOutboundRow, send_job_key};
use crate::pg_row::column;
use crate::pg_timestamp::optional_utc_timestamp;
use crate::space_keys::SharedKeyRing;
use crate::system_tx::{Isolation, begin as begin_tx};

/// One inbound attachment as the wake payload sees it (TS
/// `MessagingInboundAttachment` minus its fetch thunk; artifacts
/// and their blocks belong to MSG-11 and are not stored here).
#[derive(Clone, Debug, Default)]
pub struct GroupAttachment {
    pub name: String,
    pub mime_type: String,
    pub size: Option<i64>,
    pub transcript: Option<String>,
}

/// G2's departures (TS `event.departures`).
#[derive(Clone, Debug, Default)]
pub struct GroupDepartures {
    pub addresses: Vec<String>,
    pub bot_left: bool,
}

/// The group event the handler consumes (TS
/// `MessagingInboundMessage` restricted to `isDirect: false`).
#[derive(Clone, Debug)]
pub struct GroupChannelEvent<'a> {
    pub provider: &'a str,
    /// The platform thread id (TS `threadId`), e.g. a Telegram
    /// chat id.
    pub thread_id: &'a str,
    pub from: &'a str,
    pub channel_name: Option<&'a str>,
    pub participants: &'a [String],
    /// When the platform reported this roster, epoch ms (TS
    /// `rosterAt`).
    pub roster_at_ms: Option<i64>,
    pub departures: Option<GroupDepartures>,
    pub content: &'a str,
    pub media_url: Option<&'a str>,
    pub transport: Option<&'a str>,
    /// The platform message id for idempotency (TS `handle`).
    pub handle: &'a str,
    pub from_label: Option<&'a str>,
    pub attachments: &'a [GroupAttachment],
}

/// One file the wake prompt lists (TS `files` entries).
#[derive(Clone, Debug)]
pub struct WakeFile<'a> {
    pub name: &'a str,
    pub mime_type: &'a str,
    pub size: Option<i64>,
}

/// The event a messaging routine wake reads (TS
/// `wakeMessageRoutines` over direct and group messages):
/// the prompt payload fields plus the transcripts and
/// files the condition and prompt carry.
#[derive(Clone, Debug)]
pub struct RoutineWakeEvent<'a> {
    pub provider: &'a str,
    pub handle: &'a str,
    pub from: &'a str,
    pub from_label: Option<&'a str>,
    pub channel_name: Option<&'a str>,
    pub content: &'a str,
    pub media_url: Option<&'a str>,
    pub is_direct: bool,
    /// (file name, transcript) per transcribed attachment.
    pub transcripts: Vec<(&'a str, &'a str)>,
    pub files: Vec<WakeFile<'a>>,
    /// Lines for files that did not arrive (direct only).
    pub unavailable: Vec<String>,
}

/// One routine-wake or ordinary-turn target: a member's linked
/// chat (TS `target` in `messaging-channel-events.ts`).
#[derive(Clone, Debug)]
pub struct GroupTarget {
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub thread_id: String,
}

/// The messaging groups repository (MSG-12).
pub struct MessagingGroupsRepository {
    pub(super) pool: sqlx::PgPool,
    pub(super) ring: Option<SharedKeyRing>,
}

struct ChannelRow {
    id: String,
    thread_id: String,
    name: Option<String>,
    intro_posted_at: Option<DateTime<Utc>>,
}

#[derive(Clone)]
struct IdentityRow {
    id: String,
    user_id: String,
    space_id: String,
    bot_id: String,
}

impl MessagingGroupsRepository {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool, ring: None }
    }

    pub fn with_keyring(pool: sqlx::PgPool, ring: SharedKeyRing) -> Self {
        Self {
            pool,
            ring: Some(ring),
        }
    }

    pub fn pool(&self) -> &sqlx::PgPool {
        &self.pool
    }

    fn outbound(&self) -> MessagingOutboundRepository {
        MessagingOutboundRepository::new(self.pool.clone())
    }

    /// Handle one group event (TS `handleChannelEvent`): upsert
    /// the channel, apply departures, record membership and
    /// invites, post the intro once, then fan the message out to
    /// each approved member's bot. Returns the channel id.
    pub async fn handle_channel_event(
        &self,
        event: &GroupChannelEvent<'_>,
    ) -> Result<Option<String>> {
        let now_ms = Utc::now().timestamp_millis();
        // G1: upsert the channel (concurrent webhooks race on the
        // unique key; an absent name never clears a known one).
        let channel_id = chat_blocks::new_id("channel");
        let row = sqlx::query(
            r#"INSERT INTO messaging_channels (id, provider, "threadId", name, "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,now(),now())
               ON CONFLICT ("threadId") DO UPDATE
                 SET name = COALESCE(EXCLUDED.name, messaging_channels.name)
               RETURNING id, "threadId" AS thread_id, name, "introPostedAt", "rosterSeenAt""#,
        )
        .bind(&channel_id)
        .bind(event.provider)
        .bind(event.thread_id)
        .bind(event.channel_name)
        .fetch_one(&self.pool)
        .await
        .map_err(DbError::from)?;
        let channel = ChannelRow {
            id: column(&row, "id")?,
            thread_id: column(&row, "thread_id")?,
            name: column(&row, "name")?,
            intro_posted_at: optional_utc_timestamp(&row, "introPostedAt")?,
        };
        // G2: departures settle membership and end the event.
        if event.departures.is_some() {
            self.apply_departures(event).await?;
            return Ok(Some(channel.id));
        }
        // G3: a deactivated sender's group messages go nowhere.
        let sender_identity = self
            .identity_for_address(event.provider, event.from)
            .await?;
        if let Some(identity) = &sender_identity
            && self.account_deactivated_in_pool(&identity.user_id).await?
        {
            return Ok(Some(channel.id));
        }
        // G4-G10: the membership transaction.
        let membership = self.record_membership(event, &channel, now_ms).await?;
        for invite in &membership.invites {
            self.announce_invite(&channel, invite.identity_id.as_str())
                .await;
        }
        if !membership.invites.is_empty() {
            self.send_outbound_now(
                &membership
                    .invites
                    .iter()
                    .map(|invite| invite.outbound_id.as_str())
                    .collect::<Vec<_>>(),
            )
            .await;
        }
        // G11: the intro, once, when someone is still unlinked.
        if membership.has_unlinked && channel.intro_posted_at.is_none() {
            self.post_intro(&channel).await?;
        }
        // G12: a service message carries nothing for a bot to read.
        if event.content.trim().is_empty()
            && event.media_url.is_none()
            && event.attachments.is_empty()
        {
            return Ok(Some(channel.id));
        }
        self.fan_out(event, &channel).await?;
        Ok(Some(channel.id))
    }

    /// G2: departed addresses (or everyone, when the bot itself
    /// left) move from invited/approved to `left`, in this
    /// provider's channels for this platform thread and its
    /// sub-threads (`<threadId>:…`).
    async fn apply_departures(&self, event: &GroupChannelEvent<'_>) -> Result<()> {
        let departures = event.departures.as_ref().expect("checked by caller");
        // G2: leaving the chat ends membership in every
        // conversation of it; the chat is the thread's first
        // two segments (`<provider>:<chat>`), topics included.
        let chat = event
            .thread_id
            .split(':')
            .take(2)
            .collect::<Vec<_>>()
            .join(":");
        let mut tx = begin_tx(
            &self.pool,
            "apply messaging departures",
            Isolation::ReadCommitted,
        )
        .await?;
        if departures.bot_left {
            sqlx::query(
                r#"UPDATE messaging_channel_members m
                   SET status = 'left', "updatedAt" = now()
                   FROM messaging_channels c
                   WHERE m."channelId" = c.id AND c.provider = $1
                     AND (c."threadId" = $2 OR left(c."threadId", length($2) + 1) = $2 || ':')
                     AND m.status IN ('invited', 'approved')"#,
            )
            .bind(event.provider)
            .bind(&chat)
            .execute(&mut *tx)
            .await?;
        } else if !departures.addresses.is_empty() {
            sqlx::query(
                r#"UPDATE messaging_channel_members m
                   SET status = 'left', "updatedAt" = now()
                   FROM messaging_channels c
                   WHERE m."channelId" = c.id AND c.provider = $1
                     AND (c."threadId" = $2 OR left(c."threadId", length($2) + 1) = $2 || ':')
                     AND m.address = ANY($3::text[])
                     AND m.status IN ('invited', 'approved')"#,
            )
            .bind(event.provider)
            .bind(&chat)
            .bind(&departures.addresses)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The identity a platform address resolves to, if any.
    async fn identity_for_address(
        &self,
        provider: &str,
        address: &str,
    ) -> Result<Option<IdentityRow>> {
        let row = sqlx::query(
            r#"SELECT id, "userId" AS user_id, "spaceId" AS space_id, "botId" AS bot_id
               FROM messaging_identities WHERE provider = $1 AND address = $2"#,
        )
        .bind(provider)
        .bind(address)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(IdentityRow {
                id: column(&row, "id")?,
                user_id: column(&row, "user_id")?,
                space_id: column(&row, "space_id")?,
                bot_id: column(&row, "bot_id")?,
            })),
            None => Ok(None),
        }
    }

    async fn identity_by_id(&self, id: &str) -> Result<Option<IdentityRow>> {
        let row = sqlx::query(
            r#"SELECT id, "userId" AS user_id, "spaceId" AS space_id, "botId" AS bot_id
               FROM messaging_identities WHERE id = $1"#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(IdentityRow {
                id: column(&row, "id")?,
                user_id: column(&row, "user_id")?,
                space_id: column(&row, "space_id")?,
                bot_id: column(&row, "bot_id")?,
            })),
            None => Ok(None),
        }
    }

    /// TS `accountDeactivated` on the pool (the membership
    /// transaction inlines its own copy so it holds no second
    /// connection).
    async fn account_deactivated_in_pool(&self, user_id: &str) -> Result<bool> {
        let deactivated_at: Option<Option<chrono::NaiveDateTime>> =
            sqlx::query_scalar(r#"SELECT "deactivatedAt" FROM "user" WHERE id = $1"#)
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(deactivated_at.flatten().is_some())
    }

    /// TS `isSharedBotIdentity`: the bot exists, belongs to the
    /// identity's owner, and is not a private-chats bot.
    async fn is_shared_bot_identity(&self, identity: &IdentityRow) -> Result<bool> {
        let row = sqlx::query(
            r#"SELECT "userId" AS user_id, "conversationMode" AS mode FROM bots WHERE id = $1"#,
        )
        .bind(&identity.bot_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let mode: Option<String> = column(&row, "mode")?;
        let bot_user: String = column(&row, "user_id")?;
        Ok(bot_user == identity.user_id && mode.as_deref() != Some("private"))
    }

    /// TS `spacePaused`.
    async fn space_paused(&self, space_id: &str) -> Result<bool> {
        let paused_at: Option<Option<chrono::NaiveDateTime>> =
            sqlx::query_scalar(r#"SELECT "pausedAt" FROM spaces WHERE id = $1"#)
                .bind(space_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(paused_at.flatten().is_some())
    }

    /// G4-G10: the membership transaction. Returns the invites it
    /// recorded (identity id + outbound row id, for the announce
    /// and immediate send after commit) and whether anyone in the
    /// roster is still unlinked.
    async fn record_membership(
        &self,
        event: &GroupChannelEvent<'_>,
        channel: &ChannelRow,
        now_ms: i64,
    ) -> Result<MembershipOutcome> {
        // G5: a roster timestamped in the future is not evidence.
        let roster_at_ms = if event.participants.is_empty() {
            None
        } else {
            event.roster_at_ms
        };
        if roster_at_ms.is_some_and(|at| at > now_ms + 300_000) {
            return Ok(MembershipOutcome::default());
        }
        let mut participants: Vec<String> = event.participants.to_vec();
        if !participants.iter().any(|address| address == event.from) {
            participants.push(event.from.to_owned());
        }
        let mut tx = begin_tx(
            &self.pool,
            "record messaging channel membership",
            Isolation::ReadCommitted,
        )
        .await?;
        // Lock the channel row so concurrent roster writers agree
        // on the version they are seeing (G6).
        let locked = sqlx::query(
            r#"SELECT "rosterSeenAt" FROM messaging_channels WHERE id = $1 FOR UPDATE"#,
        )
        .bind(&channel.id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(locked) = locked else {
            tx.commit().await?;
            return Ok(MembershipOutcome::default());
        };
        if let Some(roster_at) = roster_at_ms {
            let seen =
                optional_utc_timestamp(&locked, "rosterSeenAt")?.map(|dt| dt.timestamp_millis());
            // G6: a roster no newer than one already recorded
            // changes nothing.
            if seen.is_some_and(|seen| roster_at <= seen) {
                tx.commit().await?;
                return Ok(MembershipOutcome::default());
            }
            let at = crate::pg_timestamp::from_epoch_millis(roster_at)?;
            sqlx::query(
                r#"UPDATE messaging_channels
                   SET "rosterSeenAt" = $2, "updatedAt" = now() WHERE id = $1"#,
            )
            .bind(&channel.id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        }
        let outbound = self.outbound();
        let mut pending_invites: Vec<PendingInvite> = Vec::new();
        let mut has_unlinked = false;
        for address in &participants {
            // G7: the linked identity, only when it is a shared
            // bot of this person in an unpaused space.
            let linked = identity_in_tx(&mut tx, event.provider, address).await?;
            let identity = match &linked {
                Some(candidate) if is_shared_identity_in_tx(&mut tx, candidate).await? => {
                    if space_paused_in_tx(&mut tx, &candidate.space_id).await? {
                        continue;
                    }
                    Some(candidate.clone())
                }
                _ => None,
            };
            let member = sqlx::query(
                r#"SELECT id, "identityId" AS identity_id, status
                   FROM messaging_channel_members
                   WHERE "channelId" = $1 AND address = $2"#,
            )
            .bind(&channel.id)
            .bind(address)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(member) = member {
                let member_identity: Option<String> = column(&member, "identity_id")?;
                let member_status: String = column(&member, "status")?;
                // G8: a re-linked member re-enters as invited and
                // is invited again.
                if let Some(identity) = &identity
                    && member_identity.as_deref() != Some(identity.id.as_str())
                {
                    sqlx::query(
                        r#"UPDATE messaging_channel_members
                           SET "identityId" = $2, "updatedAt" = now() WHERE id = $1"#,
                    )
                    .bind(column::<String>(&member, "id")?)
                    .bind(&identity.id)
                    .execute(&mut *tx)
                    .await?;
                    if member_status == "invited" {
                        queue_invite_in_tx(&mut tx, channel, identity, &mut pending_invites)
                            .await?;
                    }
                }
                if member_status == "left" {
                    sqlx::query(
                        r#"UPDATE messaging_channel_members
                           SET status = 'invited', "updatedAt" = now() WHERE id = $1"#,
                    )
                    .bind(column::<String>(&member, "id")?)
                    .execute(&mut *tx)
                    .await?;
                    if let Some(identity) = &identity {
                        queue_invite_in_tx(&mut tx, channel, identity, &mut pending_invites)
                            .await?;
                    }
                }
                if identity.is_none() {
                    has_unlinked = true;
                }
                continue;
            }
            // G9: a new member starts invited.
            sqlx::query(
                r#"INSERT INTO messaging_channel_members
                     (id, "channelId", address, "identityId", status, "createdAt", "updatedAt")
                   VALUES ($1,$2,$3,$4,'invited',now(),now())
                   ON CONFLICT ("channelId", address) DO NOTHING"#,
            )
            .bind(chat_blocks::new_id("member"))
            .bind(&channel.id)
            .bind(address)
            .bind(identity.as_ref().map(|identity| identity.id.as_str()))
            .execute(&mut *tx)
            .await?;
            if let Some(identity) = &identity {
                queue_invite_in_tx(&mut tx, channel, identity, &mut pending_invites).await?;
            } else {
                has_unlinked = true;
            }
        }
        // G6 sweep: only a real roster says who is gone.
        if !event.participants.is_empty() {
            sqlx::query(
                r#"UPDATE messaging_channel_members
                   SET status = 'left', "updatedAt" = now()
                   WHERE "channelId" = $1 AND address <> ALL($2::text[])
                     AND status IN ('invited', 'approved')"#,
            )
            .bind(&channel.id)
            .bind(&participants)
            .execute(&mut *tx)
            .await?;
        }
        // G10: invites are recorded in identity-id order so two
        // groups inviting the same people cannot deadlock on
        // their conversation lanes.
        pending_invites.sort_by(|a, b| a.identity_id.cmp(&b.identity_id));
        let mut invites = Vec::new();
        for pending in &pending_invites {
            let outbound_id = chat_blocks::new_id("outbound");
            let recorded = outbound
                .record_in(
                    &mut tx,
                    &Lane::Dm(pending.identity_id.clone()),
                    &[NewOutboundRow {
                        id: outbound_id.clone(),
                        idempotency_key: pending.key.clone(),
                        kind: "dm".to_owned(),
                        identity_id: Some(pending.identity_id.clone()),
                        thread_id: None,
                        body: pending.body.clone(),
                        source_message_id: None,
                    }],
                    true,
                )
                .await?;
            for id in recorded {
                invites.push(RecordedInvite {
                    identity_id: pending.identity_id.clone(),
                    outbound_id: id,
                });
            }
        }
        tx.commit().await?;
        Ok(MembershipOutcome {
            invites,
            has_unlinked,
        })
    }

    /// G10's announcement in the invitee's linked chat (TS
    /// `announceInvite`): one system meta line, after the commit.
    async fn announce_invite(&self, channel: &ChannelRow, identity_id: &str) {
        let Ok(Some(identity)) = self.identity_by_id(identity_id).await else {
            return;
        };
        let Ok(Some(thread)) = self.shared_thread_for_bot(&identity.bot_id).await else {
            return;
        };
        let name = channel.name.as_deref().unwrap_or("a group chat");
        let blocks = json!([{
            "kind": "meta",
            "text": format!(
                "You were added to the group chat \"{name}\". Reply YES in this conversation to join it with your agent."
            ),
        }]);
        let repo = match &self.ring {
            Some(ring) => {
                crate::RoutineRepository::new(self.pool.clone()).with_keyring(ring.clone())
            }
            None => crate::RoutineRepository::new(self.pool.clone()),
        };
        if let Err(error) = repo
            .post_watch_line(
                &identity.space_id,
                &thread,
                &identity.bot_id,
                "system",
                &blocks,
            )
            .await
        {
            tracing::warn!(%error, identity_id = %identity.id, "invite announcement not posted");
        }
    }

    /// G11: the intro row and its stamp, in one transaction.
    async fn post_intro(&self, channel: &ChannelRow) -> Result<()> {
        let outbound = self.outbound();
        let mut tx = begin_tx(
            &self.pool,
            "record messaging group intro",
            Isolation::ReadCommitted,
        )
        .await?;
        let recorded = outbound
            .record_in(
                &mut tx,
                &Lane::Thread(channel.thread_id.clone()),
                &[NewOutboundRow {
                    id: chat_blocks::new_id("outbound"),
                    idempotency_key: format!("intro:{}", channel.id),
                    kind: "intro".to_owned(),
                    identity_id: None,
                    thread_id: Some(channel.thread_id.clone()),
                    body: "Hi. This line hosts Rakazo personal agents. Some people in this group haven't messaged it yet; send any message to this line first if you want your own agent here.".to_owned(),
                    source_message_id: None,
                }],
                false,
            )
            .await?;
        sqlx::query(
            r#"UPDATE messaging_channels
               SET "introPostedAt" = now(), "updatedAt" = now() WHERE id = $1"#,
        )
        .bind(&channel.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.send_outbound_now(&recorded.iter().map(|id| id.as_str()).collect::<Vec<_>>())
            .await;
        Ok(())
    }

    /// TS `delivery.send`: enqueue the send jobs due now for rows
    /// just recorded (their backup rows carry the delayed retry).
    async fn send_outbound_now(&self, outbound_ids: &[&str]) {
        if outbound_ids.is_empty() {
            return;
        }
        let mut tx = match begin_tx(
            &self.pool,
            "send messaging outbound now",
            Isolation::ReadCommitted,
        )
        .await
        {
            Ok(tx) => tx,
            Err(error) => {
                tracing::warn!(%error, "messaging send enqueue failed; backup job still queued");
                return;
            }
        };
        for id in outbound_ids {
            if let Err(error) = crate::PgJobQueue::enqueue_in(
                &mut tx,
                &crate::Job {
                    name: "messaging.send".to_owned(),
                    payload: json!({ "outboundId": id }),
                    queue_name: None,
                    available_at: None,
                    max_attempts: Some(crate::messaging_outbound::SEND_MAX_ATTEMPTS),
                    replace_key: Some(send_job_key(id)),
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

    /// The bot's shared chat thread (TS `linkedChatThread` for a
    /// shared bot; group fan-out never reaches a private bot).
    pub(super) async fn shared_thread_for_bot(&self, bot_id: &str) -> Result<Option<String>> {
        let thread: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM threads
               WHERE "botId" = $1 AND "memberUserId" IS NULL
                 AND "externalConversationId" IS NULL
               ORDER BY id LIMIT 1"#,
        )
        .bind(bot_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(thread)
    }

    /// G12-G15: serve one group message to each approved member's
    /// bot, routines first, then the ordinary turn.
    async fn fan_out(&self, event: &GroupChannelEvent<'_>, channel: &ChannelRow) -> Result<()> {
        let sender_member = sqlx::query(
            r#"SELECT "identityId" AS identity_id, status FROM messaging_channel_members
               WHERE "channelId" = $1 AND address = $2"#,
        )
        .bind(&channel.id)
        .bind(event.from)
        .fetch_optional(&self.pool)
        .await?;
        let Some(sender_member) = sender_member else {
            return Ok(());
        };
        let sender_status: String = column(&sender_member, "status")?;
        if sender_status != "approved" {
            return Ok(());
        }
        let sender_identity_id: Option<String> = column(&sender_member, "identity_id")?;
        let sender_identity = match &sender_identity_id {
            Some(id) => self.identity_by_id(id).await?,
            None => None,
        };
        let from_label = match &sender_identity {
            Some(identity) => self.owner_first_name(&identity.user_id, event.from).await?,
            None => event.from.to_owned(),
        };
        let approved_rows = sqlx::query(
            r#"SELECT "identityId" AS identity_id FROM messaging_channel_members
               WHERE "channelId" = $1 AND status = 'approved' AND "identityId" IS NOT NULL
               ORDER BY id"#,
        )
        .bind(&channel.id)
        .fetch_all(&self.pool)
        .await?;
        let mut block = Map::new();
        block.insert("kind".to_owned(), json!("channel_message"));
        block.insert("provider".to_owned(), json!(event.provider));
        if let Some(transport) = event.transport {
            block.insert("transport".to_owned(), json!(transport));
        }
        block.insert("channelId".to_owned(), json!(channel.id));
        block.insert("fromAddress".to_owned(), json!(event.from));
        block.insert("fromLabel".to_owned(), json!(from_label));
        block.insert("text".to_owned(), json!(event.content));
        block.insert("hop".to_owned(), json!(0));
        let block_value = Value::Object(block);
        let prompt = format!(
            "[Group \"{}\", {from_label}]: {}",
            channel.name.as_deref().unwrap_or("group"),
            event.content
        );
        for row in &approved_rows {
            let Some(identity_id) = column::<Option<String>>(row, "identity_id")? else {
                continue;
            };
            let Some(identity) = self.identity_by_id(&identity_id).await? else {
                continue;
            };
            if self.account_deactivated_in_pool(&identity.user_id).await? {
                continue;
            }
            if self.space_paused(&identity.space_id).await? {
                continue;
            }
            if !self.is_shared_bot_identity(&identity).await? {
                continue;
            }
            let Some(thread_id) = self.shared_thread_for_bot(&identity.bot_id).await? else {
                continue;
            };
            let target = GroupTarget {
                space_id: identity.space_id.clone(),
                user_id: identity.user_id.clone(),
                bot_id: identity.bot_id.clone(),
                thread_id: thread_id.clone(),
            };
            // One member's failure never keeps the message from
            // the others (G15); a storage failure still fails the
            // delivery so the platform retries it whole.
            match self.wake_message_routines(&target, event).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(DeliverError::SpaceDeleting) => continue,
                Err(error) => return Err(deliver_error_into(error, &target)),
            }
            if event.content.trim().is_empty() {
                continue;
            }
            let nonce = format!("messaging:{}:{}", event.provider, event.handle);
            match self
                .send_group_turn(&target, &block_value, &prompt, &channel.id, &nonce)
                .await
            {
                Ok(sent) => {
                    if let Some(run_id) = &sent.run_id {
                        chat_blocks::wake_run(&self.pool, run_id).await;
                    }
                    if let Some(seq) = sent.event_seq {
                        chat_blocks::notify_thread(&self.pool, &thread_id, seq).await;
                    }
                }
                // SendClaimLostError (G15): the chat moved under
                // the claim; this member is skipped, not failed.
                Err(DeliverError::ChatMoved) => continue,
                Err(DeliverError::SpaceDeleting) => continue,
                Err(error) => return Err(deliver_error_into(error, &target)),
            }
        }
        Ok(())
    }

    /// TS `ownerFirstName`: the sanitized first word of the
    /// owner's display name, else the platform address.
    async fn owner_first_name(&self, user_id: &str, fallback: &str) -> Result<String> {
        let name: Option<String> = sqlx::query_scalar(r#"SELECT name FROM "user" WHERE id = $1"#)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .flatten();
        let display = rakazo_core::search_text::display_name(&name.unwrap_or_default(), "");
        let first = display.split_whitespace().next().unwrap_or("");
        if first.is_empty() {
            Ok(fallback.to_owned())
        } else {
            Ok(rakazo_core::bot_messages::sanitize_messaging_label(first))
        }
    }
}

/// What the membership transaction recorded.
#[derive(Default)]
struct MembershipOutcome {
    invites: Vec<RecordedInvite>,
    has_unlinked: bool,
}

struct PendingInvite {
    identity_id: String,
    key: String,
    body: String,
}

struct RecordedInvite {
    identity_id: String,
    outbound_id: String,
}

async fn identity_in_tx(
    tx: &mut sqlx::PgConnection,
    provider: &str,
    address: &str,
) -> Result<Option<IdentityRow>> {
    let row = sqlx::query(
        r#"SELECT id, "userId" AS user_id, "spaceId" AS space_id, "botId" AS bot_id
           FROM messaging_identities WHERE provider = $1 AND address = $2"#,
    )
    .bind(provider)
    .bind(address)
    .fetch_optional(&mut *tx)
    .await?;
    match row {
        Some(row) => Ok(Some(IdentityRow {
            id: column(&row, "id")?,
            user_id: column(&row, "user_id")?,
            space_id: column(&row, "space_id")?,
            bot_id: column(&row, "bot_id")?,
        })),
        None => Ok(None),
    }
}

async fn is_shared_identity_in_tx(
    tx: &mut sqlx::PgConnection,
    identity: &IdentityRow,
) -> Result<bool> {
    let row = sqlx::query(
        r#"SELECT "userId" AS user_id, "conversationMode" AS mode FROM bots WHERE id = $1"#,
    )
    .bind(&identity.bot_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let mode: Option<String> = column(&row, "mode")?;
    let bot_user: String = column(&row, "user_id")?;
    Ok(bot_user == identity.user_id && mode.as_deref() != Some("private"))
}

async fn space_paused_in_tx(tx: &mut sqlx::PgConnection, space_id: &str) -> Result<bool> {
    let paused_at: Option<Option<chrono::NaiveDateTime>> =
        sqlx::query_scalar(r#"SELECT "pausedAt" FROM spaces WHERE id = $1"#)
            .bind(space_id)
            .fetch_optional(&mut *tx)
            .await?;
    Ok(paused_at.flatten().is_some())
}

/// TS `queueInvite`: a deactivated person is not invited anywhere;
/// the same invite queues once.
async fn queue_invite_in_tx(
    tx: &mut sqlx::PgConnection,
    channel: &ChannelRow,
    identity: &IdentityRow,
    invites: &mut Vec<PendingInvite>,
) -> Result<bool> {
    let deactivated_at: Option<Option<chrono::NaiveDateTime>> =
        sqlx::query_scalar(r#"SELECT "deactivatedAt" FROM "user" WHERE id = $1"#)
            .bind(&identity.user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if deactivated_at.flatten().is_some() {
        return Ok(false);
    }
    let name = channel.name.as_deref().unwrap_or("a group chat");
    let key = format!("invite:{}:{}", channel.id, identity.id);
    if invites.iter().any(|invite| invite.key == key) {
        return Ok(true);
    }
    invites.push(PendingInvite {
        identity_id: identity.id.clone(),
        key,
        body: format!(
            "\"{name}\" was linked to your Rakazo agent. Reply YES to let your agent join the conversation there, or NO to stay out."
        ),
    });
    Ok(true)
}

fn deliver_error_into(error: DeliverError, _target: &GroupTarget) -> DbError {
    match error {
        DeliverError::Db(error) => error,
        DeliverError::ClaimLost => {
            DbError::from(SqlxError::Protocol("team chat claim lost".to_owned()))
        }
        DeliverError::ChatMoved => DbError::from(SqlxError::Protocol("bot chat moved".to_owned())),
        DeliverError::SpaceDeleting => {
            DbError::from(SqlxError::Protocol("space deleting".to_owned()))
        }
    }
}
