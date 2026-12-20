//! MSG-14: the team-chat bridge and inbound handler
//! (TS `team-chat-bridge.ts`, `team-chat-inbound.ts` and
//! `toTeamChatInbound` in `team-chat-messaging.ts`): a
//! workspace team message is mapped, its thread history
//! backfilled, the message recorded with its backup job,
//! its files kept, its transcript mirrored, and then a
//! routine wake or the bot's agent answers it — exactly
//! one of them, claimed in the transaction that starts
//! their run.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use rakazo_adapters::messaging_receive::SinkFailure;
use rakazo_adapters::messaging_receive::files::FileFetchError;
use rakazo_adapters::messaging_twa::{
    MessagingInboundAttachment, MessagingInboundMessage, TeamChatMessageKind,
};
use rakazo_contracts::ids::{Actor, Id};
use rakazo_contracts::threads::SendArtifactRef;
use rakazo_contracts::threads_attachments::ATTACHMENT_MAX_COUNT;
use rakazo_core::inbound_files::{
    inbound_attachment_mime_type, inbound_attachment_refusal, unavailable_file_line,
};
use rakazo_db::inbound_routines::DeliverError;
use rakazo_db::messaging_groups::{GroupTarget, RoutineWakeEvent, WakeFile};
use rakazo_db::team_chat::{ConversationRow, MirrorFiles, NewTeamMessage, TeamChatRepository};

use crate::auth_guard::ActorContext;
use crate::messaging_direct::MessagingDirectState;
use crate::messaging_receipts::HandledCheck;

/// One mapped team-chat message (TS
/// `TeamChatInboundMessage`).
#[derive(Clone, Debug)]
pub struct TeamChatInbound {
    /// The platform that delivered it (file tokens).
    pub provider: String,
    pub event_id: String,
    pub workspace_id: String,
    pub kind: &'static str,
    pub conversation_key: String,
    pub conversation_id: String,
    pub conversation_name: Option<String>,
    pub participant_names: Vec<String>,
    pub reply_thread_id: Option<String>,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_is_bot: bool,
    pub content: String,
    pub attachments: Vec<MessagingInboundAttachment>,
}

impl TeamChatInbound {
    fn as_new(&self) -> NewTeamMessage<'_> {
        NewTeamMessage {
            event_id: &self.event_id,
            kind: self.kind,
            sender_id: &self.sender_id,
            sender_name: &self.sender_name,
            sender_is_bot: self.sender_is_bot,
            content: &self.content,
            reply_thread_id: self.reply_thread_id.as_deref(),
        }
    }
}

/// Whether the text mentions somebody (TS
/// `looksLikeMention`): an `@name` at the start or after
/// whitespace; with no channel name and no `@` at all,
/// never.
fn looks_like_mention(content: &str, channel_name: Option<&str>) -> bool {
    if channel_name.is_none() && !content.contains('@') {
        return false;
    }
    let mut chars = content.chars().peekable();
    let mut at_start = true;
    while let Some(ch) = chars.next() {
        if at_start
            && ch == '@'
            && chars
                .peek()
                .is_some_and(|next| next.is_ascii_alphanumeric() || matches!(next, '_' | '.' | '-'))
        {
            return true;
        }
        at_start = ch.is_whitespace();
    }
    false
}

/// Maps one platform message into a team-chat message,
/// or `None` when it carries neither text nor files
/// (TS `toTeamChatInbound`).
pub fn to_team_chat_inbound(event: &MessagingInboundMessage) -> Option<TeamChatInbound> {
    let media_url = if event.attachments.is_empty() {
        event.media_url.as_deref().map(str::trim).unwrap_or("")
    } else {
        ""
    };
    let content = if media_url.is_empty() {
        event.content.trim().to_owned()
    } else {
        format!("{}\n{media_url}", event.content).trim().to_owned()
    };
    if content.is_empty() && event.attachments.is_empty() {
        return None;
    }
    let kind: &'static str = if event.is_direct {
        "direct"
    } else {
        match event.kind {
            Some(TeamChatMessageKind::Direct) => "direct",
            Some(TeamChatMessageKind::Mention) => "mention",
            Some(TeamChatMessageKind::Ambient) => "ambient",
            None => {
                if looks_like_mention(&event.content, event.channel_name.as_deref()) {
                    "mention"
                } else {
                    "ambient"
                }
            }
        }
    };
    let sender_name = event
        .from_label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or(&event.from)
        .to_owned();
    Some(TeamChatInbound {
        provider: event.provider.clone(),
        event_id: event.handle.clone(),
        workspace_id: event
            .workspace_id
            .clone()
            .unwrap_or_else(|| event.provider.clone()),
        kind,
        conversation_key: event
            .conversation_key
            .clone()
            .unwrap_or_else(|| event.thread_id.clone()),
        conversation_id: event.thread_id.clone(),
        conversation_name: event.channel_name.clone(),
        participant_names: event.participants.clone(),
        reply_thread_id: event.reply_thread_id.clone().flatten(),
        sender_id: event.from.clone(),
        sender_name,
        sender_is_bot: event.sender_is_bot.unwrap_or(false),
        content,
        attachments: event.attachments.clone(),
    })
}

/// What one `receive` settled (TS `TeamChatInboundTarget`).
pub struct ReceiveTarget {
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub external_message_id: String,
    pub deferred: bool,
}

/// The bridge for one bot in one workspace (TS
/// `TeamChatBridge`): it records, backs up and answers
/// the workspace's messages. The provider it records
/// under is always Slack, as in TS.
pub struct TeamChatBridge {
    repo: Arc<TeamChatRepository>,
    pub(crate) direct: Arc<MessagingDirectState>,
    bot_id: String,
    workspace_id: Option<String>,
    pub(crate) installation_id: Option<String>,
    target: StdMutex<Option<(String, String)>>,
    backfills: StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(crate) slack_api_base: String,
}

/// TS `TEAM_CHAT_THREAD_HISTORY_LIMIT`.
pub const TEAM_CHAT_THREAD_HISTORY_LIMIT: usize = 50;
const HISTORY_DOWNLOAD_BUDGET: Duration = Duration::from_secs(2);
const FILE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(2);
const SLACK_API_BASE: &str = "https://slack.com/api";

fn fail<T>(error: impl std::fmt::Display) -> Result<T, SinkFailure> {
    Err(SinkFailure(error.to_string()))
}

impl TeamChatBridge {
    pub fn new(
        repo: Arc<TeamChatRepository>,
        direct: Arc<MessagingDirectState>,
        bot_id: String,
        workspace_id: Option<String>,
        installation_id: Option<String>,
    ) -> Self {
        Self {
            repo,
            direct,
            bot_id,
            workspace_id,
            installation_id,
            target: StdMutex::new(None),
            backfills: StdMutex::new(HashMap::new()),
            slack_api_base: SLACK_API_BASE.to_owned(),
        }
    }

    /// Test seam: where Slack API reads go (a loopback fake).
    pub fn with_slack_api_base(mut self, base: String) -> Self {
        self.slack_api_base = base;
        self
    }

    /// The bridge provider id (TS `providerId`).
    pub fn provider_id(&self) -> &'static str {
        "slack"
    }

    /// The bot this bridge answers as.
    pub fn bot_id(&self) -> &str {
        &self.bot_id
    }

    /// Whether the bot's space is paused, so its
    /// messages drop unrecorded (TS `paused`).
    pub async fn paused(&self) -> Result<bool, SinkFailure> {
        self.repo
            .paused(&self.bot_id)
            .await
            .map_err(|error| SinkFailure(error.to_string()))
    }

    /// The bot, space and person cached across messages
    /// (TS `loadTarget`): a failed lookup is retried by
    /// the next message.
    async fn load_target(&self) -> Result<(String, String), SinkFailure> {
        if let Some(cached) = self.target.lock().expect("target lock").clone() {
            return Ok(cached);
        }
        let found = self
            .repo
            .load_target(&self.bot_id)
            .await
            .map_err(|error| SinkFailure(error.to_string()))?;
        let Some(pair) = found else {
            return fail(format!(
                "Team chat target bot {} was not found",
                self.bot_id
            ));
        };
        *self.target.lock().expect("target lock") = Some(pair.clone());
        Ok(pair)
    }

    async fn upsert_conversation(
        &self,
        message: &TeamChatInbound,
    ) -> Result<ConversationRow, SinkFailure> {
        let (space_id, user_id) = self.load_target().await?;
        self.repo
            .upsert_conversation(&rakazo_db::team_chat::UpsertConversation {
                provider: self.provider_id(),
                workspace_id: &message.workspace_id,
                conversation_key: &message.conversation_key,
                conversation_id: &message.conversation_id,
                display_name: message.conversation_name.as_deref(),
                participant_names: &message.participant_names,
                space_id,
                user_id,
                bot_id: self.bot_id.clone(),
            })
            .await
            .map_err(|error| SinkFailure(error.to_string()))
    }

    /// Records one message (TS `receive`): backfill,
    /// upsert, record with its backup job, keep its
    /// files, mirror them, and answer now unless the
    /// caller deferred the message for routine routing.
    pub async fn receive(
        &self,
        message: TeamChatInbound,
        defer: bool,
    ) -> Result<ReceiveTarget, SinkFailure> {
        if let Some(workspace_id) = &self.workspace_id
            && workspace_id != &message.workspace_id
        {
            return fail("Messaging workspace mismatch");
        }
        if let Some(installation_id) = &self.installation_id {
            let active = self
                .repo
                .installation_active(installation_id)
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
            if !active {
                return fail("Messaging workspace unavailable");
            }
        }
        self.backfill_thread_history(&message).await?;
        let conversation = self.upsert_conversation(&message).await?;
        let status = if defer {
            "deferred"
        } else if message.kind == "ambient" {
            "observed"
        } else {
            "received"
        };
        let recorded = self
            .repo
            .record(&conversation.id, &message.as_new(), status)
            .await
            .map_err(|error| SinkFailure(error.to_string()))?;
        if message.kind != "ambient" {
            let repo = self.repo.clone();
            let external_id = recorded.id.clone();
            let handled: HandledCheck = Arc::new(move || {
                let repo = repo.clone();
                let external_id = external_id.clone();
                Box::pin(async move { repo.handled(&external_id).await.unwrap_or(false) })
            });
            self.direct
                .receipts
                .acknowledge(&message.conversation_id, &message.event_id, handled);
        }
        if recorded.thread_message_id.is_none() {
            let files = self
                .store_files(
                    &recorded.id,
                    &conversation,
                    &message.provider,
                    &message.attachments,
                    ATTACHMENT_MAX_COUNT,
                    None,
                )
                .await;
            self.repo
                .mirror_transcript(&recorded, &conversation, Some(files))
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
        }
        if recorded.status == "received" {
            self.repo
                .start_agent_run(&recorded.id, &["received"])
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
        }
        let thread_id = conversation
            .thread_id
            .clone()
            .ok_or_else(|| SinkFailure("Team chat conversation has no thread".to_owned()))?;
        Ok(ReceiveTarget {
            space_id: conversation.space_id.clone(),
            user_id: conversation.user_id.clone(),
            bot_id: conversation.bot_id.clone(),
            thread_id,
            external_message_id: recorded.id.clone(),
            deferred: recorded.status == "deferred",
        })
    }

    /// Loads the earlier messages of a thread the bot
    /// joins before the live one (TS `backfillThreadHistory`):
    /// one backfill per thread at a time, skipped when the
    /// thread is known, ambient, or off Slack; a failed
    /// load only warns.
    async fn backfill_thread_history(&self, message: &TeamChatInbound) -> Result<(), SinkFailure> {
        let Some(reply_thread_id) = &message.reply_thread_id else {
            return Ok(());
        };
        let key = format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            self.provider_id(),
            message.workspace_id,
            message.conversation_key,
            reply_thread_id
        );
        let (gate, owner) = {
            let mut backfills = self.backfills.lock().expect("backfill lock");
            match backfills.get(&key) {
                Some(gate) => (gate.clone(), false),
                None => {
                    let gate = Arc::new(tokio::sync::Mutex::new(()));
                    backfills.insert(key.clone(), gate.clone());
                    (gate, true)
                }
            }
        };
        // One backfill per thread at a time: a twin waits
        // for the running one, then finds the thread known.
        let _guard = gate.lock().await;
        if !owner {
            return Ok(());
        }
        let outcome = self.backfill_once(message, reply_thread_id).await;
        self.backfills.lock().expect("backfill lock").remove(&key);
        outcome
    }

    async fn backfill_once(
        &self,
        message: &TeamChatInbound,
        reply_thread_id: &str,
    ) -> Result<(), SinkFailure> {
        if message.kind == "ambient" || message.provider != "slack" {
            return Ok(());
        }
        let known = self
            .repo
            .knows_reply_thread(
                self.provider_id(),
                &message.workspace_id,
                &message.conversation_key,
                reply_thread_id,
                &message.event_id,
            )
            .await
            .map_err(|error| SinkFailure(error.to_string()))?;
        if known {
            return Ok(());
        }
        let deadline = Instant::now() + HISTORY_DOWNLOAD_BUDGET;
        match self.fetch_slack_history(message).await {
            Ok(history) => {
                if let Err(error) = self.receive_history(message, history, deadline).await {
                    tracing::warn!(%error, "team chat thread history was not loaded");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "team chat thread history was not loaded");
            }
        }
        Ok(())
    }

    /// Records fetched history as transcript-only rows
    /// (TS `receiveHistory`): each message's files are
    /// kept within the shared budget, newest first.
    async fn receive_history(
        &self,
        live: &TeamChatInbound,
        history: Vec<TeamChatInbound>,
        deadline: Instant,
    ) -> Result<(), SinkFailure> {
        if history.is_empty() {
            return Ok(());
        }
        let conversation = self.upsert_conversation(live).await?;
        let counts: Vec<usize> = history.iter().map(|item| item.attachments.len()).collect();
        let limits =
            rakazo_core::team_chat::newest_first_file_limits(&counts, ATTACHMENT_MAX_COUNT);
        for (index, item) in history.iter().enumerate() {
            let recorded = self
                .repo
                .record_history(&conversation.id, &item.as_new())
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
            if recorded.thread_message_id.is_some() {
                continue;
            }
            let files = self
                .store_files(
                    &recorded.id,
                    &conversation,
                    &item.provider,
                    &item.attachments,
                    limits[index],
                    Some(deadline),
                )
                .await;
            self.repo
                .mirror_transcript(&recorded, &conversation, Some(files))
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
        }
        Ok(())
    }

    /// Keeps a message's files (TS bridge `storeFiles`):
    /// in order under the nonce by external message id,
    /// past the limit or failed ones becoming
    /// unavailable lines. Bytes are not kept for audio
    /// here: team chat never transcribes.
    async fn store_files(
        &self,
        external_message_id: &str,
        conversation: &ConversationRow,
        provider: &str,
        attachments: &[MessagingInboundAttachment],
        limit: usize,
        deadline: Option<Instant>,
    ) -> MirrorFiles {
        let mut files = MirrorFiles::default();
        for (index, attachment) in attachments.iter().enumerate() {
            let label = unavailable_file_line(&attachment.name, None);
            if index >= limit {
                files.unavailable.push(label);
                continue;
            }
            let nonce = format!("teamchat-attachment:{external_message_id}:{index}");
            match self
                .store_one(conversation, provider, attachment, &nonce, deadline)
                .await
            {
                Some(reference) => files.refs.push(reference),
                None => files.unavailable.push(label),
            }
        }
        files
    }

    /// Stores one platform file (TS
    /// `storeInboundAttachment` without a download
    /// budget): a replayed file is reused, refusals are
    /// judged before any download, and one try runs
    /// inside the shared deadline.
    async fn store_one(
        &self,
        conversation: &ConversationRow,
        provider: &str,
        attachment: &MessagingInboundAttachment,
        nonce: &str,
        deadline: Option<Instant>,
    ) -> Option<SendArtifactRef> {
        let direct = &self.direct;
        let name: String = attachment.name.chars().take(255).collect();
        let mime_type = inbound_attachment_mime_type(&name, &attachment.mime_type);
        if let Some(row) = replayed_artifact(
            &direct.pool,
            &conversation.space_id,
            &conversation.user_id,
            nonce,
        )
        .await
        {
            let expected_member = private_member_for(
                &direct.pool,
                &conversation.space_id,
                &conversation.user_id,
                &conversation.bot_id,
            )
            .await;
            if row.bot_id.as_deref() == Some(conversation.bot_id.as_str())
                && row.group_id.is_none()
                && row.member_user_id == expected_member
            {
                return Some(SendArtifactRef {
                    id: row.id,
                    name: row.name,
                    mime_type: row.mime_type,
                    size: row.size,
                    transcript: None,
                });
            }
            return None;
        }
        if inbound_attachment_refusal(
            &attachment.name,
            &attachment.mime_type,
            attachment.size,
            direct.max_upload_bytes,
        )
        .is_some()
        {
            return None;
        }
        let reference = attachment.reference.clone()?;
        let remaining = deadline
            .map(|limit| limit.saturating_duration_since(Instant::now()))
            .unwrap_or(FILE_DOWNLOAD_TIMEOUT);
        let timeout = remaining.min(FILE_DOWNLOAD_TIMEOUT);
        if timeout.is_zero() {
            return None;
        }
        let token = direct
            .tokens
            .token(provider, self.installation_id.as_deref())
            .await;
        let fetch = direct.fetcher.fetch(
            provider,
            &reference,
            token.as_deref(),
            direct.max_upload_bytes,
            timeout,
        );
        let bytes = match tokio::time::timeout(timeout, fetch).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(FileFetchError::TooLarge)) => return None,
            Ok(Err(FileFetchError::Failed(_))) | Err(_) => return None,
        };
        if bytes.is_empty() || bytes.len() > direct.max_upload_bytes {
            return None;
        }
        self.persist_file(conversation, &name, &mime_type, nonce, &bytes)
            .await
    }

    /// Writes the bytes and the artifact row (TS
    /// `storeOwnedArtifact`): a standalone file of the
    /// bot, replayed by nonce.
    async fn persist_file(
        &self,
        conversation: &ConversationRow,
        name: &str,
        mime_type: &str,
        nonce: &str,
        bytes: &[u8],
    ) -> Option<SendArtifactRef> {
        let direct = &self.direct;
        let email: String = sqlx::query_scalar(r#"SELECT email FROM "user" WHERE id = $1"#)
            .bind(&conversation.user_id)
            .fetch_optional(&direct.pool)
            .await
            .ok()?
            .unwrap_or_default();
        let actor = ActorContext {
            actor: Actor {
                user_id: Id::new(conversation.user_id.clone()).ok()?,
                space_id: Id::new(conversation.space_id.clone()).ok()?,
                email,
                is_deployment_owner: false,
            },
            session_id: None,
            space_paused: None,
            user_labs: Default::default(),
            browser_session_cookie: None,
            native_session_id: None,
        };
        let bot_id = Id::new(conversation.bot_id.clone()).ok()?;
        let artifact = direct
            .artifacts
            .create_stream(
                &actor,
                Some(&bot_id),
                None,
                None,
                name,
                mime_type,
                Some(nonce),
                std::io::Cursor::new(bytes.to_vec()),
            )
            .await
            .ok()?;
        Some(SendArtifactRef {
            id: artifact.id.as_str().to_owned(),
            name: artifact.name,
            mime_type: artifact.mime_type,
            size: artifact.size,
            transcript: None,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ReplayedArtifact {
    id: String,
    #[sqlx(rename = "botId")]
    bot_id: Option<String>,
    #[sqlx(rename = "groupId")]
    group_id: Option<String>,
    #[sqlx(rename = "memberUserId")]
    member_user_id: Option<String>,
    name: String,
    #[sqlx(rename = "mimeType")]
    mime_type: String,
    size: i64,
}

/// The artifact stored under a nonce (space and user
/// scoped), as the direct intake reads replays.
async fn replayed_artifact(
    pool: &sqlx::PgPool,
    space_id: &str,
    user_id: &str,
    nonce: &str,
) -> Option<ReplayedArtifact> {
    sqlx::query_as::<_, ReplayedArtifact>(
        r#"SELECT id, "botId", "groupId", "memberUserId", name, "mimeType", size
           FROM artifacts
           WHERE "spaceId" = $1 AND "userId" = $2 AND "clientNonce" = $3"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(nonce)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

/// The member a private bot's files are stored for: its
/// person; a shared bot's files are the space's.
async fn private_member_for(
    pool: &sqlx::PgPool,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> Option<String> {
    let mode: Option<String> = sqlx::query_scalar(
        r#"SELECT "conversationMode" FROM bots WHERE id = $1 AND "spaceId" = $2"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    (mode.as_deref() == Some("private")).then(|| user_id.to_owned())
}

/// Routes one team-chat delivery (TS
/// `createTeamChatInboundHandler`): a paused space drops
/// it unrecorded; a message the mapping drops falls back
/// to the ordinary inbound path (the caller answers
/// `false`); a sender who may wake routines gets them
/// first with the message deferred; otherwise the
/// bridge records and answers it itself.
pub async fn handle_team_chat_inbound(
    bridge: &TeamChatBridge,
    event: &MessagingInboundMessage,
) -> Result<bool, SinkFailure> {
    if bridge.paused().await? {
        tracing::info!(reason = "space paused", "messaging inbound dropped");
        return Ok(true);
    }
    let Some(mapped) = to_team_chat_inbound(event) else {
        return Ok(false);
    };
    let can_wake = bridge
        .repo
        .sender_can_wake(
            &event.provider,
            &event.from,
            event.is_direct,
            &event.thread_id,
            event.sender_is_bot.unwrap_or(false),
        )
        .await
        .map_err(|error| SinkFailure(error.to_string()))?;
    if !can_wake {
        bridge.receive(mapped, false).await?;
        return Ok(true);
    }
    let kind = mapped.kind;
    let target = bridge.receive(mapped, true).await?;
    if !target.deferred {
        return Ok(true);
    }
    let group_target = GroupTarget {
        space_id: target.space_id.clone(),
        user_id: target.user_id.clone(),
        bot_id: target.bot_id.clone(),
        thread_id: target.thread_id.clone(),
    };
    let wake = RoutineWakeEvent {
        provider: &event.provider,
        handle: &event.handle,
        from: &event.from,
        from_label: event.from_label.as_deref(),
        channel_name: event.channel_name.as_deref(),
        content: &event.content,
        media_url: event.media_url.as_deref(),
        is_direct: event.is_direct,
        transcripts: Vec::new(),
        files: event
            .attachments
            .iter()
            .map(|attachment| WakeFile {
                name: &attachment.name,
                mime_type: &attachment.mime_type,
                size: attachment.size,
            })
            .collect(),
        unavailable: Vec::new(),
    };
    match bridge
        .repo
        .wake_team_routines(
            &group_target,
            &wake,
            &target.external_message_id,
            Vec::new(),
        )
        .await
    {
        Ok(true) => Ok(true),
        Ok(false) => {
            bridge
                .repo
                .route_to_agent(&target.external_message_id, kind)
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
            Ok(true)
        }
        Err(DeliverError::SpaceDeleting) => {
            // A space being deleted takes no message:
            // accepted and dropped, no agent fallback,
            // so the platform does not redeliver it.
            bridge
                .repo
                .drop_message(&target.external_message_id, &["deferred"])
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
            tracing::info!(reason = "space being deleted", "messaging inbound dropped");
            Ok(true)
        }
        Err(error) => {
            bridge
                .repo
                .route_to_agent(&target.external_message_id, kind)
                .await
                .map_err(|route| SinkFailure(route.to_string()))?;
            Err(SinkFailure(error.to_string()))
        }
    }
}

/// The channel's bot for team chat (W14): the recorded
/// bot while it is not archived; an archived channel bot
/// is replaced by the installation bot, once, under the
/// row lock a conditional update keeps.
pub struct DbChannelBotResolver {
    pub(crate) pool: Option<sqlx::PgPool>,
}

impl DbChannelBotResolver {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool: Some(pool) }
    }
}

impl crate::messaging_webhooks::ChannelBotResolver for DbChannelBotResolver {
    fn resolve<'a>(
        &'a self,
        workspace_id: &'a str,
        conversation_key: &'a str,
        installation_bot_id: &'a str,
    ) -> rakazo_adapters::object_storage::BoxFuture<'a, Result<String, SinkFailure>> {
        Box::pin(async move {
            let Some(pool) = &self.pool else {
                return Err(SinkFailure("channel bots unavailable".into()));
            };
            for _attempt in 0..5 {
                let row: Option<(String, Option<chrono::NaiveDateTime>)> = sqlx::query_as(
                    r#"SELECT c."botId", b."archivedAt"
                       FROM external_conversations c
                       JOIN bots b ON b.id = c."botId"
                       WHERE c.provider = 'slack' AND c."workspaceId" = $1
                         AND c."externalKey" = $2"#,
                )
                .bind(workspace_id)
                .bind(conversation_key)
                .fetch_optional(pool)
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
                let Some((bot_id, archived_at)) = row else {
                    return Ok(installation_bot_id.to_owned());
                };
                if archived_at.is_none() {
                    return Ok(bot_id);
                }
                let moved = sqlx::query(
                    r#"UPDATE external_conversations SET "botId" = $1
                       WHERE provider = 'slack' AND "workspaceId" = $2
                         AND "externalKey" = $3 AND "botId" = $4"#,
                )
                .bind(installation_bot_id)
                .bind(workspace_id)
                .bind(conversation_key)
                .bind(&bot_id)
                .execute(pool)
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
                if moved.rows_affected() == 1 {
                    return Ok(installation_bot_id.to_owned());
                }
            }
            Err(SinkFailure("channel bot kept changing".into()))
        })
    }
}
