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
        && (0xD800..=0xDBFF).contains(last)
    {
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

/// How a parent message's text is read when verifying a quoted passage:
/// user text reads plain, bot text reads as rendered Markdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuoteTextFormat {
    Markdown,
    PlainText,
}

/// The text a reply saves: quotes' comments in order, ahead of its own words.
pub fn reply_text_with_comments(comments: &[Option<String>], text: Option<&str>) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for comment in comments.iter().flatten() {
        if !comment.is_empty() {
            parts.push(comment);
        }
    }
    if let Some(t) = text
        && !t.trim().is_empty()
    {
        parts.push(t.trim());
    }
    parts.join("\n\n")
}

/// The first nonblank reply line, capped without splitting a surrogate pair.
pub fn compact_reply_excerpt(text: &str) -> String {
    let first = text
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut excerpt: String = first.chars().take(280).collect();
    if excerpt.ends_with('\u{fffd}') {
        excerpt.pop();
    }
    excerpt
}

fn short_link_label(url: &str) -> String {
    let after_scheme = match url.split_once("://") {
        Some((_, rest)) => rest,
        None => url,
    };
    let (authority, raw_path) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, ""),
    };
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or(authority)
        .trim_start_matches("www.")
        .to_string();
    let path = raw_path.trim_end_matches('/');
    // Bounded version of TS linkLabel: host + short path head.
    let room = 60usize.saturating_sub(host.len()).max(10);
    if path.chars().count() <= room {
        format!("{host}{path}")
    } else {
        format!("{host}{}", path.chars().take(room).collect::<String>())
    }
}

/// Bounded Markdown-to-visible-text conversion (TS `visibleTextFromMarkdown`
/// via mdast/hast): strips formatting, keeps link labels (shortened bare
/// URLs when `short_links`), image alt text, and table cell text. Quotes of
/// exotic Markdown (nested HTML in cells, reference links) may fail to
/// verify and drop, exactly like a TS derivation failure.
pub fn visible_text_from_markdown(markdown: &str, short_links: bool) -> String {
    let mut out_lines: Vec<String> = Vec::new();
    for raw_line in markdown.lines() {
        let mut line = raw_line.to_string();
        let trimmed = line.trim();
        // Table separator row (|---|---|) renders nothing.
        if trimmed.starts_with('|')
            && trimmed.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
            && trimmed.contains('-')
        {
            continue;
        }
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            continue;
        }
        // Fenced code keeps its content (hast text), fence markers drop.
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            continue;
        }
        // Headings / blockquotes / list markers.
        let mut t = line.as_str();
        loop {
            let tt = t.trim_start();
            if let Some(rest) = tt
                .strip_prefix("###### ")
                .or_else(|| tt.strip_prefix("##### "))
                .or_else(|| tt.strip_prefix("#### "))
                .or_else(|| tt.strip_prefix("### "))
                .or_else(|| tt.strip_prefix("## "))
                .or_else(|| tt.strip_prefix("# "))
                .or_else(|| tt.strip_prefix("> "))
            {
                t = rest;
                continue;
            }
            break;
        }
        line = t.to_string();
        line = line.replace('|', " ");
        // Images first: ![alt](url) -> alt
        line = replace_md_images(&line);
        // Links: [label](url) -> label (shortened when bare + short_links)
        line = replace_md_links(&line, short_links);
        // Autolinks <https://...> -> text form
        line = replace_autolinks(&line, short_links);
        // Inline code + emphasis markers.
        line = strip_emphasis(&line);
        // HTML tags dropped, inner text kept; <br> becomes a newline.
        line = strip_html_tags(&line);
        // Entities (common set).
        line = line
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&apos;", "'")
            .replace("&nbsp;", " ");
        out_lines.push(line);
    }
    out_lines.join("\n")
}

fn find_closing(s: &str, start: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in s[start..].char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(start + i);
            }
        }
    }
    None
}

fn replace_md_images(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        match rest.find("![") {
            None => {
                out.push_str(rest);
                break;
            }
            Some(at) => {
                out.push_str(&rest[..at]);
                let after = &rest[at + 2..];
                match find_closing(after, 0, '[', ']') {
                    Some(close) if after[close + 1..].starts_with('(') => {
                        out.push_str(&after[..close]);
                        match find_closing(after, close + 1, '(', ')') {
                            Some(paren_close) => {
                                rest = &after[close + 1 + paren_close + 1..];
                            }
                            None => {
                                out.push_str(&rest[at..]);
                                break;
                            }
                        }
                    }
                    _ => {
                        out.push_str(&rest[at..at + 2]);
                        rest = &rest[at + 2..];
                    }
                }
            }
        }
    }
    out
}

fn replace_md_links(line: &str, short_links: bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        match rest.find('[') {
            None => {
                out.push_str(rest);
                break;
            }
            Some(at) => {
                out.push_str(&rest[..at]);
                let inner = &rest[at + 1..];
                match find_closing(inner, 0, '[', ']') {
                    Some(close) if inner[close + 1..].starts_with('(') => {
                        let label = &inner[..close];
                        let url_part = &inner[close + 2..];
                        match url_part.find(')') {
                            Some(url_end) => {
                                let url = url_part[..url_end].trim().trim_matches('"');
                                if short_links && label == url {
                                    out.push_str(&short_link_label(url));
                                } else {
                                    out.push_str(label);
                                }
                                rest = &url_part[url_end + 1..];
                            }
                            None => {
                                out.push_str(&rest[at..]);
                                break;
                            }
                        }
                    }
                    _ => {
                        out.push('[');
                        rest = inner;
                    }
                }
            }
        }
    }
    out
}

fn replace_autolinks(line: &str, short_links: bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        match rest.find('<') {
            None => {
                out.push_str(rest);
                break;
            }
            Some(at) => match rest[at + 1..].find('>') {
                Some(end) => {
                    let inner = &rest[at + 1..at + 1 + end];
                    if inner.starts_with("http://") || inner.starts_with("https://") {
                        out.push_str(&rest[..at]);
                        if short_links {
                            out.push_str(&short_link_label(inner));
                        } else {
                            out.push_str(inner);
                        }
                        rest = &rest[at + 1 + end + 1..];
                    } else {
                        out.push_str(&rest[..at + 1]);
                        rest = &rest[at + 1..];
                    }
                }
                None => {
                    out.push_str(rest);
                    break;
                }
            },
        }
    }
    out
}

fn strip_emphasis(line: &str) -> String {
    let mut out = line.to_string();
    for marker in ["**", "__", "~~", "*", "_", "`"] {
        out = out.replace(marker, "");
    }
    out
}

fn strip_html_tags(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        match rest.find('<') {
            None => {
                out.push_str(rest);
                break;
            }
            Some(at) => match rest[at..].find('>') {
                Some(end) => {
                    let tag = &rest[at + 1..at + end];
                    out.push_str(&rest[..at]);
                    if tag.eq_ignore_ascii_case("br") || tag.eq_ignore_ascii_case("br/") {
                        out.push('\n');
                    }
                    rest = &rest[at + end + 1..];
                }
                None => {
                    out.push_str(rest);
                    break;
                }
            },
        }
    }
    out
}

struct NormalizedText {
    text: String,
    starts: Vec<usize>,
    ends: Vec<usize>,
}

fn normalize_with_offsets(value: &str) -> NormalizedText {
    // JS normalize("NFC") then collapse whitespace runs to single spaces,
    // tracking source byte offsets per normalized char (byte offsets here;
    // slicing uses the same string so results agree for valid UTF-8).
    let mut text = String::new();
    let mut starts: Vec<usize> = Vec::new();
    let mut ends: Vec<usize> = Vec::new();
    let mut whitespace_start: Option<usize> = None;
    for (index, ch) in value.char_indices() {
        if ch.is_whitespace() {
            if whitespace_start.is_none() {
                whitespace_start = Some(index);
            }
            continue;
        }
        if let Some(ws) = whitespace_start.take()
            && !text.is_empty()
        {
            text.push(' ');
            starts.push(ws);
            ends.push(index);
        }
        text.push(ch);
        starts.push(index);
        ends.push(index + ch.len_utf8());
    }
    NormalizedText { text, starts, ends }
}

fn clean_visible_excerpt(value: &str) -> String {
    let unified = value.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = Vec::new();
    for line in unified.split('\n') {
        let mut collapsed = String::with_capacity(line.len());
        let mut in_ws = false;
        for ch in line.chars() {
            if ch.is_whitespace() {
                if !in_ws {
                    collapsed.push(' ');
                    in_ws = true;
                }
            } else {
                collapsed.push(ch);
                in_ws = false;
            }
        }
        lines.push(collapsed.trim().to_string());
    }
    let mut joined = lines.join("\n");
    while joined.contains("\n\n\n") {
        joined = joined.replace("\n\n\n", "\n\n");
    }
    joined
}

pub const MAX_QUOTABLE_SOURCE_LENGTH: usize = 100_000;

fn block_json(block: &MessageBlock) -> serde_json::Value {
    serde_json::to_value(block).unwrap_or(serde_json::Value::Null)
}

fn block_kind(block: &MessageBlock) -> String {
    block_json(block)
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

fn is_delivery_blocks(blocks: &[MessageBlock]) -> bool {
    blocks.iter().any(|b| block_kind(b) == "delivery")
}

fn quotable_text_blocks(blocks: &[MessageBlock]) -> Vec<&MessageBlock> {
    if is_delivery_blocks(blocks) {
        return Vec::new();
    }
    let mut length = 0usize;
    let mut out = Vec::new();
    for block in blocks {
        if block_kind(block) != "text" {
            continue;
        }
        if let MessageBlock::Text { text, .. } = block {
            length += text.len();
            if length > MAX_QUOTABLE_SOURCE_LENGTH {
                return Vec::new();
            }
            out.push(block);
        }
    }
    out
}

/// Resolve an untrusted selected-text hint to the authoritative parent
/// excerpt (TS `deriveMessageQuote`, bounded visible-text conversion).
pub fn derive_message_quote(
    blocks: &[MessageBlock],
    hint: &str,
    format: QuoteTextFormat,
) -> Option<String> {
    let hint = normalize_with_offsets(&truncate_reply_quote(hint.trim())).text;
    if hint.is_empty() {
        return None;
    }
    for block in quotable_text_blocks(blocks) {
        let MessageBlock::Text { text, .. } = block else {
            continue;
        };
        let forms: Vec<String> = match format {
            QuoteTextFormat::Markdown => vec![
                visible_text_from_markdown(text, true),
                visible_text_from_markdown(text, false),
            ],
            QuoteTextFormat::PlainText => vec![text.clone()],
        };
        let mut seen: Vec<String> = Vec::new();
        for form in forms {
            if seen.contains(&form) {
                continue;
            }
            seen.push(form.clone());
            let canonical = normalize_with_offsets(&form);
            let Some(byte_start) = canonical.text.find(&hint) else {
                continue;
            };
            let char_index = canonical.text[..byte_start].chars().count();
            let (Some(start), Some(end)) = (
                canonical.starts.get(char_index),
                canonical.ends.get(char_index + hint.chars().count() - 1),
            ) else {
                continue;
            };
            let slice = &form[*start..*end];
            return Some(truncate_reply_quote(&clean_visible_excerpt(slice)));
        }
    }
    None
}

fn verified_quote(blocks: &[MessageBlock], role: MessageRole, hint: &str) -> Option<String> {
    let format = if role == MessageRole::User {
        QuoteTextFormat::PlainText
    } else {
        QuoteTextFormat::Markdown
    };
    derive_message_quote(blocks, hint, format)
}

#[derive(Debug, Clone, PartialEq)]
pub struct PickedReplyQuotes {
    pub quotes: Vec<ReplyQuote>,
    /// Text the bot reads: kept quotes' comments, then dropped comments,
    /// then the sender's own words.
    pub text: String,
}

/// TS `pickReplyQuotes` over pre-loaded parent rows
/// `(message_id, role, blocks)`. Err is the TS missing-passages message.
pub fn pick_reply_quotes(
    rows: &[(String, MessageRole, Vec<MessageBlock>)],
    requested: &[ReplyQuoteInput],
    text: Option<&str>,
    has_attachments: bool,
) -> Result<PickedReplyQuotes, String> {
    let mut quotes: Vec<ReplyQuote> = Vec::new();
    let mut dropped: Vec<Option<String>> = Vec::new();
    for req in requested {
        let quote = rows
            .iter()
            .find(|(id, _, _)| id == &req.message_id)
            .and_then(|(_, role, blocks)| verified_quote(blocks, *role, &req.text));
        match quote {
            Some(quote) => quotes.push(ReplyQuote {
                message_id: req.message_id.clone(),
                quote,
                comment: req.comment.clone().filter(|c| !c.is_empty()),
            }),
            None => dropped.push(req.comment.clone()),
        }
    }
    let own_text = reply_text_with_comments(&dropped, text);
    if quotes.is_empty() && own_text.is_empty() && !has_attachments {
        return Err("The quoted passages are no longer in their messages.".to_string());
    }
    let kept_comments: Vec<Option<String>> = quotes.iter().map(|q| q.comment.clone()).collect();
    let full_text = reply_text_with_comments(&kept_comments, Some(&own_text));
    Ok(PickedReplyQuotes {
        quotes,
        text: full_text,
    })
}

fn is_question_ask(block: &MessageBlock) -> bool {
    let value = block_json(block);
    if value.get("kind").and_then(|v| v.as_str()) != Some("ask") {
        return false;
    }
    let secret = value.get("input").and_then(|v| v.as_str()) == Some("secret")
        && value.get("approvalEffectId").is_none();
    !secret && value.get("approvalEffectId").is_none() && value.get("instructionUpdate").is_none()
}

fn reply_block_text(block: &MessageBlock) -> String {
    let value = block_json(block);
    let get = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    match value
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
    {
        "text"
        | "ask"
        | "channel_message"
        | "computer"
        | "meta"
        | "progress"
        | "handoff"
        | "bot_message_sent"
        | "bot_message_received" => get("text"),
        "choice" => get("question"),
        "card" => value
            .get("lines")
            .and_then(|v| v.as_array())
            .map(|lines| {
                lines
                    .iter()
                    .map(|l| {
                        format!(
                            "{}: {}",
                            l.get("k").and_then(|v| v.as_str()).unwrap_or_default(),
                            l.get("v").and_then(|v| v.as_str()).unwrap_or_default()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default(),
        "steps" => value
            .get("steps")
            .and_then(|v| v.as_array())
            .map(|steps| {
                steps
                    .iter()
                    .filter_map(|s| s.get("label").and_then(|v| v.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default(),
        "voice_call" | "cloud_agent" | "page" => get("title"),
        "call_request" => get("reason"),
        "phone_call" => format!("Call to {}", get("toLabel")),
        "subagent" => {
            let name = get("name");
            if name.is_empty() { get("task") } else { name }
        }
        "child_bot" | "skill_draft" | "connect" | "app_connect" | "mcp_approval" | "chart"
        | "routine_event" => get("name"),
        "products" => value
            .get("items")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i.get("title").and_then(|v| v.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default(),
        "app" => get("server"),
        "tool_question" => value
            .get("question")
            .and_then(|q| q.get("source"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        "feedback_receipt" => get("description"),
        "import_setup" => {
            if value.get("undone").and_then(|v| v.as_bool()) == Some(true) {
                String::new()
            } else {
                value
                    .get("items")
                    .and_then(|v| v.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|i| {
                                i.get("name")
                                    .and_then(|v| v.as_str())
                                    .or_else(|| i.get("title").and_then(|v| v.as_str()))
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default()
            }
        }
        "image" | "file" => get("name"),
        _ => String::new(),
    }
}

fn message_reply_excerpt(blocks: &[MessageBlock], role: MessageRole) -> String {
    let mut ordered: Vec<&MessageBlock> = Vec::new();
    ordered.extend(blocks.iter().filter(|b| block_kind(b) == "text"));
    ordered.extend(blocks.iter().filter(|b| block_kind(b) == "channel_message"));
    ordered.extend(blocks.iter().filter(|b| is_question_ask(b)));
    ordered.extend(blocks.iter().filter(|b| {
        let kind = block_kind(b);
        kind != "text" && kind != "channel_message" && !is_question_ask(b)
    }));
    for block in ordered {
        let source: String = reply_block_text(block)
            .chars()
            .take(MAX_QUOTABLE_SOURCE_LENGTH)
            .collect();
        let visible = if block_kind(block) == "text" && role != MessageRole::User {
            visible_text_from_markdown(&source, false)
        } else {
            source
        };
        let excerpt = compact_reply_excerpt(&visible);
        if !excerpt.is_empty() {
            return excerpt;
        }
    }
    String::new()
}

fn reply_attachment(blocks: &[MessageBlock]) -> Option<ReplyPreviewAttachment> {
    let pick = blocks
        .iter()
        .find(|b| block_kind(b) == "image")
        .or_else(|| blocks.iter().find(|b| block_kind(b) == "file"))?;
    let value = block_json(pick);
    let kind = if block_kind(pick) == "image" {
        ReplyPreviewAttachmentKind::Image
    } else {
        ReplyPreviewAttachmentKind::File
    };
    Some(ReplyPreviewAttachment {
        kind,
        artifact_id: value
            .get("artifactId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        mime_type: value
            .get("mimeType")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        name: value
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
    })
}

/// TS `messageReplyPreview`: server-owned preview of a quoted parent.
pub fn message_reply_preview(
    blocks: &[MessageBlock],
    role: MessageRole,
    bot_id: Option<String>,
    author: Option<MessageAuthor>,
) -> ReplyPreview {
    if is_delivery_blocks(blocks) {
        return ReplyPreview {
            role,
            page: None,
            bot_id,
            author,
            text: String::new(),
            attachment: None,
        };
    }
    let attachment = reply_attachment(blocks);
    let caption_blocks: Vec<MessageBlock> = blocks
        .iter()
        .filter(|b| block_kind(b) != "image" && block_kind(b) != "file")
        .cloned()
        .collect();
    let caption = message_reply_excerpt(&caption_blocks, role);
    let text = if !caption.is_empty() {
        caption
    } else {
        match &attachment {
            Some(a) if a.kind == ReplyPreviewAttachmentKind::File => a.name.clone(),
            _ => String::new(),
        }
    };
    let page =
        (!blocks.is_empty() && blocks.iter().all(|b| block_kind(b) == "page")).then_some(true);
    ReplyPreview {
        role,
        page,
        bot_id,
        author,
        text,
        attachment,
    }
}

/// One resolved attachment row for block/prompt construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendArtifactRef {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size: i64,
    /// Normalized words transcribed from an inbound audio
    /// attachment (TS `transcript` on the stored attachment);
    /// prompt-only, never persisted on the artifact row.
    pub transcript: Option<String>,
}

pub fn attachment_is_image(mime_type: &str) -> bool {
    // Bounded: TS `isAttachmentImageMimeType` allowlist (image/* minus
    // svg-viewer forms it excludes); image/ prefix covers the send path.
    mime_type.starts_with("image/")
}

/// TS `messageBlockForArtifact`.
pub fn attachment_block(artifact: &SendArtifactRef) -> MessageBlock {
    if attachment_is_image(&artifact.mime_type) {
        MessageBlock::Image {
            image_handling: None,
            skip_model: None,
            artifact_id: artifact.id.clone(),
            mime_type: artifact.mime_type.clone(),
            name: artifact.name.clone(),
        }
    } else {
        MessageBlock::File {
            artifact_id: artifact.id.clone(),
            mime_type: artifact.mime_type.clone(),
            name: artifact.name.clone(),
            size: artifact.size,
        }
    }
}

/// TS `sendAttachmentBlocks`: intent changes representation, never the
/// owned artifact.
pub fn apply_image_handling(
    blocks: &[MessageBlock],
    artifacts: &[SendArtifactRef],
    handling: Option<ImageHandling>,
) -> Vec<MessageBlock> {
    blocks
        .iter()
        .map(|block| match block {
            MessageBlock::Image {
                artifact_id,
                mime_type,
                name,
                ..
            } => match handling {
                Some(ImageHandling::File) => {
                    let size = artifacts
                        .iter()
                        .find(|a| &a.id == artifact_id)
                        .map(|a| a.size)
                        .unwrap_or(0);
                    MessageBlock::File {
                        artifact_id: artifact_id.clone(),
                        mime_type: mime_type.clone(),
                        name: name.clone(),
                        size,
                    }
                }
                Some(ImageHandling::Confirm) => MessageBlock::Image {
                    image_handling: Some(serde_json::json!("confirm")),
                    skip_model: None,
                    artifact_id: artifact_id.clone(),
                    mime_type: mime_type.clone(),
                    name: name.clone(),
                },
                None => block.clone(),
            },
            other => other.clone(),
        })
        .collect()
}

/// TS `buildUserMessageBlocks`: trimmed caption first, then attachments.
pub fn build_user_message_blocks(
    text: Option<&str>,
    attachment_blocks: Vec<MessageBlock>,
) -> Vec<MessageBlock> {
    let mut blocks = Vec::new();
    if let Some(caption) = text
        && !caption.trim().is_empty()
    {
        blocks.push(MessageBlock::Text {
            text: caption.trim().to_string(),
            peer_inline: None,
        });
    }
    blocks.extend(attachment_blocks);
    blocks
}

/// TS `promptTextForAttachments`, with the voice-note
/// transcript line of MSG-11 F8.
pub fn prompt_text_for_attachments(text: Option<&str>, artifacts: &[SendArtifactRef]) -> String {
    let caption = text.unwrap_or("").trim();
    let notes: Vec<String> = artifacts
        .iter()
        .filter(|a| !attachment_is_image(&a.mime_type))
        .map(|a| {
            let note = format!(
                "User attached file {} ({}, {} bytes).",
                serde_json::to_string(&a.name).unwrap_or_else(|_| "\"\"".to_string()),
                a.mime_type,
                a.size
            );
            match &a.transcript {
                Some(transcript) if !transcript.is_empty() => {
                    format!("{note}\n[voice note transcript: {transcript}]")
                }
                _ => note,
            }
        })
        .collect();
    let mut parts = vec![caption.to_string()];
    parts.extend(notes);
    let joined = parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if joined.is_empty() {
        "See attached files.".to_string()
    } else {
        joined
    }
}

/// TS `buildSendPrompt` without connector mentions (connector resolution
/// stays with the integrations port).
pub fn build_send_prompt(text: Option<&str>, artifacts: &[SendArtifactRef]) -> String {
    prompt_text_for_attachments(text, artifacts)
}

/// Dedupe attachment ids in request order, enforcing the per-message cap
/// (TS `normalizeAttachmentIds`).
pub fn normalize_attachment_ids(
    ids: Option<&[String]>,
    max_count: usize,
) -> Result<Vec<String>, String> {
    let mut seen = Vec::new();
    for id in ids.unwrap_or_default() {
        if !seen.contains(id) {
            seen.push(id.clone());
        }
    }
    if seen.len() > max_count {
        return Err(format!("At most {max_count} attachments per message"));
    }
    Ok(seen)
}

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

#[cfg(test)]
mod send_content_tests {
    use super::*;

    fn text_block(text: &str) -> MessageBlock {
        MessageBlock::Text {
            text: text.to_string(),
            peer_inline: None,
        }
    }

    #[test]
    fn quote_derivation_plain_and_markdown() {
        let blocks = vec![text_block("Hello from the weekly demo")];
        assert_eq!(
            derive_message_quote(&blocks, "weekly demo", QuoteTextFormat::PlainText).as_deref(),
            Some("weekly demo")
        );
        assert_eq!(
            derive_message_quote(&blocks, "missing words", QuoteTextFormat::PlainText),
            None
        );

        let md = vec![text_block(
            "See [the docs](https://example.com/docs) for **details** now",
        )];
        assert_eq!(
            derive_message_quote(&md, "the docs", QuoteTextFormat::Markdown).as_deref(),
            Some("the docs")
        );
        assert_eq!(
            derive_message_quote(&md, "details now", QuoteTextFormat::Markdown).as_deref(),
            Some("details now")
        );
        // Whitespace-collapsed hints still verify (TS normalizeWithOffsets).
        assert_eq!(
            derive_message_quote(&blocks, "weekly   demo", QuoteTextFormat::PlainText).as_deref(),
            Some("weekly demo")
        );
    }

    #[test]
    fn pick_quotes_keeps_comments_and_rejects_empty() {
        let rows = vec![(
            "m1".to_string(),
            MessageRole::User,
            vec![text_block("alpha beta gamma")],
        )];
        let requested = vec![
            ReplyQuoteInput {
                message_id: "m1".to_string(),
                text: "beta".to_string(),
                comment: Some("kept".to_string()),
            },
            ReplyQuoteInput {
                message_id: "m2".to_string(),
                text: "gone".to_string(),
                comment: Some("dropped".to_string()),
            },
        ];
        let picked = pick_reply_quotes(&rows, &requested, Some("my words"), false).unwrap();
        assert_eq!(picked.quotes.len(), 1);
        assert_eq!(picked.quotes[0].quote, "beta");
        assert_eq!(picked.text, "kept\n\ndropped\n\nmy words");

        // A dropped passage with no comment, no words and no attachments
        // leaves nothing to send (TS missing-passages rejection).
        let bare = vec![ReplyQuoteInput {
            message_id: "m2".to_string(),
            text: "gone".to_string(),
            comment: None,
        }];
        let err = pick_reply_quotes(&[], &bare, None, false).unwrap_err();
        assert!(err.contains("no longer in their messages"), "{err}");
        // ...but its comment alone still sends.
        let commented = pick_reply_quotes(&[], &requested[1..], None, false).unwrap();
        assert_eq!(commented.text, "dropped");
    }

    #[test]
    fn preview_and_attachment_blocks() {
        let blocks = vec![
            text_block("Weekly agenda"),
            MessageBlock::File {
                artifact_id: "a1".to_string(),
                mime_type: "text/plain".to_string(),
                name: "notes.txt".to_string(),
                size: 42,
            },
        ];
        let preview = message_reply_preview(
            &blocks,
            MessageRole::User,
            None,
            Some(MessageAuthor {
                id: "u1".to_string(),
                name: "Ann".to_string(),
            }),
        );
        assert_eq!(preview.text, "Weekly agenda");
        assert_eq!(preview.attachment.unwrap().artifact_id, "a1");

        let artifact = SendArtifactRef {
            id: "a2".to_string(),
            name: "photo.png".to_string(),
            mime_type: "image/png".to_string(),
            size: 99,
            transcript: None,
        };
        let block = attachment_block(&artifact);
        let handled = apply_image_handling(
            std::slice::from_ref(&block),
            std::slice::from_ref(&artifact),
            Some(ImageHandling::File),
        );
        match &handled[0] {
            MessageBlock::File { size, .. } => assert_eq!(*size, 99),
            other => panic!("expected file block, got {other:?}"),
        }
        let built = build_user_message_blocks(Some("  caption  "), handled);
        assert_eq!(built.len(), 2);
        assert_eq!(
            prompt_text_for_attachments(
                Some("cap"),
                &[SendArtifactRef {
                    id: "a3".into(),
                    name: "n.pdf".into(),
                    mime_type: "application/pdf".into(),
                    size: 7,
                    transcript: None,
                }]
            ),
            "cap\n\nUser attached file \"n.pdf\" (application/pdf, 7 bytes)."
        );
    }
}
