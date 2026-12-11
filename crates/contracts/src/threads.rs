//! TS source: ~/projects/rakazo/packages/contracts/src/threads/thread.ts
//! TS source: ~/projects/rakazo/packages/contracts/src/threads/thread-message.ts
//! TS source: ~/projects/rakazo/packages/contracts/src/threads/thread-send.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.
//! External-domain fields (GroupMember, ComputerStatus, NativeCalendarDeviceKey)
//! are `serde_json::Value`/String placeholders until those children land.

use crate::runs::Run;
use crate::threads_attachments::ATTACHMENT_COUNT_CEILING;
use crate::threads_message_blocks::{MessageBlock, MessageRole};
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// Simple UUID shape check (8-4-4-4-12 hex groups); version-agnostic.
pub fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// validator custom fn: UUID shape.
pub fn validate_uuid(value: &str) -> Result<(), ValidationError> {
    if is_uuid(value) {
        Ok(())
    } else {
        Err(ValidationError::new("uuid"))
    }
}

/// TS `ChatAlertSchema.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatAlertKind {
    Completion,
    Failure,
    Help,
    Takeover,
}

/// A run alert the server also pushes to phones, filtered by chat mute settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAlert {
    pub kind: ChatAlertKind,
    pub title: String,
    pub body: String,
    pub space_id: String,
    pub bot_id: String,
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Set when the thread is a team-chat conversation's, which opens on its own page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_conversation_id: Option<String>,
}

pub fn chat_alert_needs_attention(kind: ChatAlertKind) -> bool {
    matches!(
        kind,
        ChatAlertKind::Help | ChatAlertKind::Takeover | ChatAlertKind::Failure
    )
}

/// Selected-text excerpt carried by a reply; capped so a quote stays a quote.
pub const REPLY_QUOTE_MAX_LENGTH: usize = 2_000;

/// One chat message's text bound (UTF-16 code units, as JS `string.length`).
pub const THREAD_MESSAGE_TEXT_MAX_LENGTH: usize = 100_000;

/// UTF-16 code-unit count, matching TS `string.length` semantics.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Whether the server accepts this text (UTF-16 units, as `string.length` does).
pub fn message_text_fits(text: &str) -> bool {
    utf16_len(text) <= THREAD_MESSAGE_TEXT_MAX_LENGTH
}

/// Cap an excerpt at the quote limit without splitting a surrogate pair.
pub fn truncate_reply_quote(value: &str) -> String {
    let mut units: Vec<u16> = value.encode_utf16().take(REPLY_QUOTE_MAX_LENGTH).collect();
    if let Some(last) = units.last()
        && (0xD800..=0xDBFF).contains(last) {
            units.pop();
        }
    String::from_utf16_lossy(&units)
}

/// TS `ThreadMessagePageSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadMessagePage {
    pub thread_id: String,
    pub messages: Vec<ThreadMessage>,
    pub older_cursor: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_through_seq: Option<i64>,
}

/// TS `ThreadSnapshotSchema`. `members`/`computer` are TS GroupMember /
/// ComputerStatus objects from other domains: opaque until those children land.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSnapshot {
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    pub cursor: i64,
    pub messages: Vec<ThreadMessage>,
    pub older_cursor: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<serde_json::Value>>,
    pub run: Option<Run>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_runs: Option<Vec<Run>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer: Option<serde_json::Value>,
}

/// The person who wrote a user message, when known.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageAuthor {
    pub id: String,
    pub name: String,
}

/// TS `ReplyPreviewSchema.attachment.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyPreviewAttachmentKind {
    Image,
    File,
}

/// TS `ReplyPreviewSchema.attachment`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyPreviewAttachment {
    pub kind: ReplyPreviewAttachmentKind,
    pub artifact_id: String,
    pub mime_type: String,
    pub name: String,
}

/// TS `ReplyPreviewSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyPreview {
    pub role: MessageRole,
    /// The parent is a page card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<MessageAuthor>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<ReplyPreviewAttachment>,
}

/// How many passages one reply may quote.
pub const MAX_REPLY_QUOTES: usize = 10;
pub const REPLY_QUOTE_COMMENT_MAX_LENGTH: usize = 500;

/// A passage a reply quotes and the sender's comment on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ReplyQuote {
    pub message_id: String,
    #[validate(length(min = 1))]
    pub quote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1))]
    pub comment: Option<String>,
}

/// TS `ReplyQuotesSchema`.
pub type ReplyQuotes = Vec<ReplyQuote>;

/// TS `ThreadMessageSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadMessage {
    pub id: String,
    pub thread_id: String,
    pub seq: i64,
    pub role: MessageRole,
    pub blocks: Vec<MessageBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<MessageAuthor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_quote: Option<String>,
    /// The passages a reply picked; older replies have only `replyQuote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_quotes: Option<ReplyQuotes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_preview: Option<Option<ReplyPreview>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Set when the message was sent from a live voice call; groups one call's transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub created_at: String,
}

/// TS `PinnedMessageSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinnedMessage {
    pub message_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<bool>,
}

/// TS `canReactToThreadMessage`.
pub fn can_react_to_thread_message(message_id: &str, blocks: &[MessageBlock]) -> bool {
    !message_id.starts_with("progress:")
        && !message_id.starts_with("subagent:")
        && !blocks
            .iter()
            .any(|b| matches!(b, MessageBlock::ChannelMessage { .. }))
}

/// The exact-one problem message, or None when exactly one target is present.
pub fn thread_target_problem(
    bot_id: &Option<String>,
    group_id: &Option<String>,
) -> Option<&'static str> {
    if bot_id.is_some() == group_id.is_some() {
        Some("Provide exactly one of botId or groupId")
    } else {
        None
    }
}

/// validator schema fn: exactly one of botId or groupId (TS `threadTarget`).
pub fn validate_thread_target_schema(t: &ThreadTarget) -> Result<(), ValidationError> {
    match thread_target_problem(&t.bot_id, &t.group_id) {
        Some(_) => Err(ValidationError::new(
            "Provide exactly one of botId or groupId",
        )),
        None => Ok(()),
    }
}

/// TS `threadTarget`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_thread_target_schema"))]
pub struct ThreadTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

/// A passage a send quotes: the picked text, checked against its message by the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ReplyQuoteInput {
    pub message_id: String,
    #[validate(length(min = 1, max = 2000))]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 500))]
    pub comment: Option<String>,
}

/// The code of a send refused because the bot switched between shared and private chats.
pub const CHAT_MOVED_ERROR_CODE: &str = "CHAT_MOVED";

/// TS `structuredMentionTarget` discriminated union on `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum StructuredMentionTarget {
    Bot { id: String },
    Group { id: String },
    Routine { id: String },
    Connector { id: String },
}

/// TS thread-send `mentions[]`: bare bot ids (legacy) or typed mention chips.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ThreadSendMention {
    Id(String),
    Structured(StructuredMentionTarget),
}

/// TS `threadSendFields.imageHandling`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageHandling {
    Confirm,
    File,
}

/// A send carries something: its own words, an attachment, or a quote it picked.
pub fn send_has_content(input: &ThreadSendInput) -> bool {
    input
        .text
        .as_ref()
        .map(|t| !t.trim().is_empty())
        .unwrap_or(false)
        || input
            .artifact_ids
            .as_ref()
            .map(|a| !a.is_empty())
            .unwrap_or(false)
        || input
            .reply_quotes
            .as_ref()
            .map(|q| !q.is_empty())
            .unwrap_or(false)
}

/// validator schema fn porting `threadSendInput` superRefine (+ threadTarget rule).
pub fn validate_thread_send_input_schema(input: &ThreadSendInput) -> Result<(), ValidationError> {
    let err = |code: &'static str| ValidationError::new(code);
    if thread_target_problem(&input.target.bot_id, &input.target.group_id).is_some() {
        return Err(err("Provide exactly one of botId or groupId"));
    }
    if !send_has_content(input) {
        return Err(err("Provide text, at least one attachment, or a quote"));
    }
    if input.reply_quotes.is_some()
        && (input.reply_to_message_id.is_some()
            || input.reply_quote.is_some()
            || input.from_page == Some(true))
    {
        return Err(err("replyQuotes replaces replyToMessageId and replyQuote"));
    }
    if let Some(quotes) = &input.reply_quotes {
        let mut parts: Vec<&str> = quotes.iter().filter_map(|q| q.comment.as_deref()).collect();
        let text = input.text.as_deref().map(str::trim).unwrap_or("");
        if !text.is_empty() {
            parts.push(text);
        }
        if !message_text_fits(&parts.join("\n\n")) {
            return Err(err("The message and its quote comments are too long"));
        }
    }
    if input.reply_quote.is_some() && input.reply_to_message_id.is_none() {
        return Err(err("replyQuote requires replyToMessageId"));
    }
    Ok(())
}

/// TS `threadSendInput` (threadTarget extended with the send fields).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_thread_send_input_schema"))]
pub struct ThreadSendInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_handling: Option<ImageHandling>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100000))]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100))]
    pub artifact_ids: Option<Vec<String>>,
    /// Bare bot ids (legacy) or typed mention chips from the composer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 64))]
    pub mentions: Option<Vec<ThreadSendMention>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 2000))]
    pub reply_quote: Option<String>,
    /// Passages picked from messages in this chat, in order, each with an optional comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 10), nested)]
    pub reply_quotes: Option<Vec<ReplyQuoteInput>>,
    /// TS `NativeCalendarDeviceKey` (personal-calendar domain): opaque string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_calendar_device_key: Option<String>,
    /// Sent from the open page: a reply to its card that quotes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_page: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 200))]
    pub client_nonce: Option<String>,
    /// The chat the client shows; refused when the bot's chat for this person moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_thread_id: Option<String>,
}

/// validator schema fn for `ThreadSendWithRoutinesInput` (target rule only, as in TS).
pub fn validate_thread_send_with_routines_schema(
    input: &ThreadSendWithRoutinesInput,
) -> Result<(), ValidationError> {
    match thread_target_problem(&input.target.bot_id, &input.target.group_id) {
        Some(_) => Err(ValidationError::new(
            "Provide exactly one of botId or groupId",
        )),
        None => Ok(()),
    }
}

/// TS `threadSendWithRoutinesInput`: without text or attachments, only routines run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_thread_send_with_routines_schema"))]
pub struct ThreadSendWithRoutinesInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_handling: Option<ImageHandling>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100000))]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100))]
    pub artifact_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 64))]
    pub mentions: Option<Vec<ThreadSendMention>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 2000))]
    pub reply_quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 10), nested)]
    pub reply_quotes: Option<Vec<ReplyQuoteInput>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_calendar_device_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_page: Option<bool>,
    #[validate(length(min = 1, max = 200))]
    pub client_nonce: String,
    #[validate(length(min = 1, max = 64))]
    pub routine_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_thread_id: Option<String>,
}

/// TS `threadSendOutput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSendOutput {
    pub task_id: String,
    pub run_id: String,
    pub seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_ids: Option<Vec<String>>,
}

// Keep the ceiling constant referenced so its TS unit bound stays visible here.
pub const SEND_ARTIFACT_IDS_MAX: usize = ATTACHMENT_COUNT_CEILING;

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    fn send_input() -> ThreadSendInput {
        ThreadSendInput {
            target: ThreadTarget {
                bot_id: Some("b1".into()),
                group_id: None,
            },
            image_handling: None,
            text: Some("hello".into()),
            artifact_ids: None,
            mentions: None,
            reply_to_message_id: None,
            reply_quote: None,
            reply_quotes: None,
            native_calendar_device_key: None,
            from_page: None,
            client_nonce: None,
            expected_thread_id: None,
        }
    }

    #[test]
    fn send_rules_and_text_limits() {
        assert!(send_input().validate().is_ok());
        let mut no_target = send_input();
        no_target.target.bot_id = None;
        assert!(no_target.validate().is_err());
        let mut empty = send_input();
        empty.text = None;
        assert!(empty.validate().is_err());
        let mut quoted_only = send_input();
        quoted_only.text = None;
        quoted_only.reply_quote = Some("q".into());
        assert!(quoted_only.validate().is_err());
        assert!(!message_text_fits(&"a".repeat(100_001)));
        assert!(message_text_fits(&"a".repeat(100_000)));
        let emoji = "\u{1F600}".repeat(50_001);
        assert!(!message_text_fits(&emoji));
        let clipped = truncate_reply_quote(&format!("{}😀x", "a".repeat(1999)));
        assert_eq!(clipped, "a".repeat(1999));
    }
}
