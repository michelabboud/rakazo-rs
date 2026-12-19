//! MSG-11: downloading and storing one direct
//! message's files (TS `storeInboundMedia` in
//! `direct-intake.ts`, `storeInboundAttachment` in
//! `content/artifacts.ts`, `download-budget.ts`, F6-F9).

use std::sync::Arc;
use std::time::Instant;

use rakazo_adapters::messaging_receive::SinkFailure;
use rakazo_adapters::messaging_receive::files::FileFetchError;
use rakazo_adapters::messaging_twa::MessagingInboundMessage;

use rakazo_contracts::ids::{Actor, Id};
use rakazo_contracts::threads::SendArtifactRef;
use rakazo_contracts::threads_attachments::{ATTACHMENT_MAX_COUNT, is_attachment_audio_mime_type};
use rakazo_core::inbound_files::{
    DIRECT_ATTACHMENT_ATTEMPTS, DIRECT_ATTACHMENT_TIMEOUT, DOWNLOAD_RETRY_DELAYS,
    VOICE_TRANSCRIBE_BUDGET, inbound_attachment_mime_type, inbound_attachment_refusal,
    messaging_attachment_nonce, normalize_voice_transcript, unavailable_file_line,
};

use crate::auth_guard::ActorContext;
use crate::messaging_direct::{DeliverIds, MessagingDirectState, db_failure};
use crate::messaging_intake::StoredMedia;

/// Platform bot tokens for file downloads, by provider
/// and Slack installation when the event carries one.
struct StoredOne {
    reference: SendArtifactRef,
    audio_bytes: Option<Vec<u8>>,
}

impl MessagingDirectState {
    /// Downloads the message's files into thread
    /// artifacts, then transcribes voice notes (TS
    /// `storeInboundMedia`): files past the count limit
    /// are never fetched, each refusal says why, and the
    /// sender controls the name, so lines are sanitized
    /// before they can reach a prompt (F6-F9).
    pub(crate) async fn store_media(
        &self,
        event: &MessagingInboundMessage,
        ids: &DeliverIds,
        deadline: Instant,
    ) -> Result<StoredMedia, SinkFailure> {
        let max_bytes = self.max_upload_bytes;
        let mut stored: Vec<StoredOne> = Vec::new();
        let mut unavailable: Vec<String> = Vec::new();
        for (index, attachment) in event.attachments.iter().enumerate() {
            let label = |reason: &str| unavailable_file_line(&attachment.name, Some(reason));
            if index >= ATTACHMENT_MAX_COUNT {
                unavailable.push(label("not received"));
                continue;
            }
            match self
                .store_one_file(event, ids, index, attachment, max_bytes, deadline)
                .await
            {
                Ok(one) => stored.push(one),
                Err(reason) => {
                    tracing::warn!(reason, file = %attachment.name, "inbound attachment was not stored");
                    unavailable.push(label(reason));
                }
            }
        }
        // Transcribe only after every download, so a slow
        // transcription cannot use up the download
        // deadline of the files that follow it (F8).
        let transcribe_deadline = Instant::now() + VOICE_TRANSCRIBE_BUDGET;
        let mut refs = Vec::with_capacity(stored.len());
        for mut one in stored {
            one.reference.transcript = self
                .with_voice_transcript(
                    ids,
                    &one.reference,
                    one.audio_bytes.as_deref(),
                    transcribe_deadline,
                )
                .await;
            refs.push(one.reference);
        }
        Ok(StoredMedia { refs, unavailable })
    }

    /// Stores one platform file (TS
    /// `storeInboundAttachment`): a replayed delivery's
    /// stored row is reused without downloading; refusal
    /// precedes the download; three tries inside the
    /// shared deadline, each reserving its reported size
    /// (or the whole limit) of the download budget.
    async fn store_one_file(
        &self,
        event: &MessagingInboundMessage,
        ids: &DeliverIds,
        index: usize,
        attachment: &rakazo_adapters::messaging_twa::MessagingInboundAttachment,
        max_bytes: usize,
        deadline: Instant,
    ) -> Result<StoredOne, &'static str> {
        let nonce = messaging_attachment_nonce(&event.provider, &event.handle, index);
        let name: String = attachment.name.chars().take(255).collect();
        let mime_type = inbound_attachment_mime_type(&name, &attachment.mime_type);
        // A replayed delivery already saved this file:
        // reuse it without downloading (F8). A replay
        // from another bot or audience is refused whole.
        if let Some(row) = self
            .replayed_artifact(&ids.space_id, &ids.user_id, &nonce)
            .await
        {
            let expected_member = self
                .private_member_for(&ids.space_id, &ids.user_id, &ids.bot_id)
                .await;
            if row.bot_id.as_deref() != Some(ids.bot_id.as_str())
                || row.group_id.is_some()
                || row.member_user_id != expected_member
            {
                return Err("download failed");
            }
            return Ok(StoredOne {
                reference: SendArtifactRef {
                    id: row.id,
                    name: row.name,
                    mime_type: row.mime_type,
                    size: row.size,
                    transcript: None,
                },
                audio_bytes: None,
            });
        }
        if let Some(reason) = inbound_attachment_refusal(
            &attachment.name,
            &attachment.mime_type,
            attachment.size,
            max_bytes,
        ) {
            return Err(reason);
        }
        // No locator: the platform gave us nothing to
        // fetch, so the file was never received (TS: an
        // attachment without a fetch is not in the list).
        let Some(reference) = attachment.reference.clone() else {
            return Err("not received");
        };
        let token = self
            .tokens
            .token(&event.provider, event.installation_id.as_deref())
            .await;
        let reserved = attachment
            .size
            .filter(|size| *size >= 0)
            .map(|size| size as usize)
            .unwrap_or(max_bytes);
        // Whether any try reached the platform: a file no
        // try reached was never received, not failed (F7).
        let mut fetched = false;
        let mut bytes: Option<Vec<u8>> = None;
        for attempt in 0..DIRECT_ATTACHMENT_ATTEMPTS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let try_timeout = remaining.min(DIRECT_ATTACHMENT_TIMEOUT);
            if try_timeout.is_zero() {
                return Err(if fetched {
                    "download failed"
                } else {
                    "not received"
                });
            }
            let try_deadline = Instant::now() + try_timeout;
            let Some(guard) = self
                .intake
                .budget
                .acquire(reserved, Some(try_deadline))
                .await
            else {
                return Err(if fetched {
                    "download failed"
                } else {
                    "not received"
                });
            };
            fetched = true;
            let fetcher = Arc::clone(&self.fetcher);
            let provider = event.provider.clone();
            let token = token.clone();
            let fetch_reference = reference.clone();
            let handle = tokio::spawn(async move {
                let outcome = fetcher
                    .fetch(
                        &provider,
                        &fetch_reference,
                        token.as_deref(),
                        max_bytes,
                        try_timeout,
                    )
                    .await;
                (outcome, guard)
            });
            match tokio::time::timeout(try_timeout, handle).await {
                Ok(Ok((Ok(got), _guard))) => {
                    bytes = Some(got);
                    break;
                }
                Ok(Ok((Err(FileFetchError::TooLarge), _guard))) => {
                    return Err("too large");
                }
                Ok(Ok((Err(FileFetchError::Failed(_)), _guard))) => {}
                Ok(Err(_join)) => {}
                Err(_elapsed) => {
                    // The download keeps running detached,
                    // holding its budget share, until it
                    // settles; its guard frees then (TS keeps
                    // its share the same way). The next try's
                    // reservation waits behind it in the
                    // budget, which bounds copies in memory.
                }
            }
            if attempt + 1 < DIRECT_ATTACHMENT_ATTEMPTS {
                let pause = DOWNLOAD_RETRY_DELAYS[attempt.min(DOWNLOAD_RETRY_DELAYS.len() - 1)];
                if Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(pause.min(deadline.saturating_duration_since(Instant::now())))
                    .await;
            }
        }
        let Some(bytes) = bytes else {
            return Err("download failed");
        };
        if bytes.is_empty() {
            return Err("download failed");
        }
        if bytes.len() > max_bytes {
            return Err("too large");
        }
        let stored = self
            .persist_inbound_file(ids, &name, &mime_type, &nonce, &bytes)
            .await
            .map_err(|_| "download failed")?;
        let audio_bytes = is_attachment_audio_mime_type(&stored.mime_type).then(|| bytes.clone());
        Ok(StoredOne {
            reference: stored,
            audio_bytes,
        })
    }

    /// The artifact a replayed delivery already stored
    /// under this nonce (space and user scoped).
    async fn replayed_artifact(
        &self,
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
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten()
    }

    /// The member a private bot's files are stored for:
    /// its person; a shared bot's files are the space's
    /// (TS `privateMemberFor`).
    async fn private_member_for(
        &self,
        space_id: &str,
        user_id: &str,
        bot_id: &str,
    ) -> Option<String> {
        let mode: Option<String> = sqlx::query_scalar(
            r#"SELECT "conversationMode" FROM bots WHERE id = $1 AND "spaceId" = $2"#,
        )
        .bind(bot_id)
        .bind(space_id)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();
        (mode.as_deref() == Some("private")).then(|| user_id.to_owned())
    }

    /// Writes the bytes and the artifact row through
    /// the upload store (TS `storeOwnedArtifact`): the
    /// row versions by name, replays by nonce, and the
    /// bot's chat audience is rechecked at commit.
    async fn persist_inbound_file(
        &self,
        ids: &DeliverIds,
        name: &str,
        mime_type: &str,
        nonce: &str,
        bytes: &[u8],
    ) -> Result<SendArtifactRef, SinkFailure> {
        let email: String = sqlx::query_scalar(r#"SELECT email FROM "user" WHERE id = $1"#)
            .bind(&ids.user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_failure)?
            .unwrap_or_default();
        let actor = ActorContext {
            actor: Actor {
                user_id: Id::new(ids.user_id.clone()).map_err(|e| SinkFailure(e.to_string()))?,
                space_id: Id::new(ids.space_id.clone()).map_err(|e| SinkFailure(e.to_string()))?,
                email,
                is_deployment_owner: false,
            },
            session_id: None,
            space_paused: None,
            user_labs: Default::default(),
            browser_session_cookie: None,
            native_session_id: None,
        };
        let bot_id = Id::new(ids.bot_id.clone()).map_err(|e| SinkFailure(e.to_string()))?;
        let thread_id = Id::new(ids.thread_id.clone()).map_err(|e| SinkFailure(e.to_string()))?;
        let artifact = self
            .artifacts
            .create_stream(
                &actor,
                Some(&bot_id),
                None,
                Some(&thread_id),
                name,
                mime_type,
                Some(nonce),
                std::io::Cursor::new(bytes.to_vec()),
            )
            .await
            .map_err(|error| SinkFailure(format!("{error:?}")))?;
        Ok(SendArtifactRef {
            id: artifact.id.as_str().to_owned(),
            name: artifact.name,
            mime_type: artifact.mime_type,
            size: artifact.size,
            transcript: None,
        })
    }

    /// Best-effort transcript for a stored audio file
    /// (TS `withVoiceTranscript`): no provider, oversize
    /// waits or a failed call leave the file unchanged.
    /// One shared budget covers all transcripts.
    async fn with_voice_transcript(
        &self,
        ids: &DeliverIds,
        reference: &SendArtifactRef,
        bytes: Option<&[u8]>,
        deadline: Instant,
    ) -> Option<String> {
        let transcriber = self.transcriber.as_ref()?;
        let bytes = bytes?;
        if !is_attachment_audio_mime_type(&reference.mime_type) {
            return None;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let call = transcriber.transcribe(&ids.space_id, &ids.user_id, bytes, &reference.mime_type);
        let transcript = tokio::time::timeout(remaining, call).await.ok()?;
        let normalized = normalize_voice_transcript(transcript.as_deref());
        (!normalized.is_empty()).then_some(normalized)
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
