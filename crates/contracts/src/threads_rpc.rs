//! TS source: ~/projects/rakazo/packages/contracts/src/threads/threads-rpc.ts
//! Ported oRPC procedure inputs/outputs as serde structs; JSON names identical.
//! Native-calendar request/response types (personal-calendar domain) are opaque
//! `serde_json::Value` until that child lands; see unresolved.

use crate::bots::IncomingBotCall;
use crate::bots_secrets::{LOGIN_FIELD_LIMIT, LoginFieldInput};
use crate::threads::{
    ChatAlert, ThreadMessagePage, ThreadSendOutput, ThreadSnapshot, ThreadTarget, validate_uuid,
};
use crate::threads_search::SearchQueryOutput;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use validator::{Validate, ValidationError};

/// TS `MESSAGE_REACTIONS` (reactions.ts).
pub const MESSAGE_REACTIONS: [&str; 6] = ["👍", "👎", "❤️", "😂", "🎉", "😮"];

/// TS `MessageReactionSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageReaction {
    #[serde(rename = "👍")]
    ThumbsUp,
    #[serde(rename = "👎")]
    ThumbsDown,
    #[serde(rename = "❤️")]
    Heart,
    #[serde(rename = "😂")]
    Laugh,
    #[serde(rename = "🎉")]
    Party,
    #[serde(rename = "😮")]
    Wow,
}

/// TS `{ ok: true }` output shared by many thread procedures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

/// TS `threads.head` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadHeadOutput {
    pub thread_id: String,
    pub cursor: i64,
}

/// TS `threads.messages` input `around`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct MessagesAround {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0))]
    pub seq: Option<i64>,
}

/// TS `threads.messages` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ThreadMessagesInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0))]
    pub before: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_peer_runs: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_peer_receipts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub around: Option<MessagesAround>,
}

/// Re-exported so callers name the messages output once.
pub type ThreadMessagesOutput = ThreadMessagePage;

/// TS `threads.get` output.
pub type ThreadGetOutput = ThreadSnapshot;

/// TS `threads.exportMarkdown` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportMarkdownOutput {
    pub file_name: String,
    pub markdown: String,
}

/// TS `threads.subscribe` input (output is the ProductEvent iterator).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSubscribeInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    #[serde(default)]
    pub cursor: i64,
}

/// TS `threads.sendWithRoutines` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendWithRoutinesOutput {
    pub routine_run_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send: Option<ThreadSendOutput>,
}

/// TS `threads.setPin` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetPinInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    pub message_id: String,
    pub pinned: bool,
}

/// TS `threads.react` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ReactInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    pub message_id: String,
    pub reaction: MessageReaction,
    #[validate(length(min = 1, max = 200))]
    pub client_nonce: String,
}

/// TS `threads.react` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactOutput {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_ids: Option<Vec<String>>,
}

/// TS `threads.skipImage` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkipImageInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    pub message_id: String,
    pub artifact_id: String,
}

/// TS `threads.retry` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    pub run_id: String,
}

/// TS `threads.retry` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryOutput {
    pub run_id: String,
}

/// TS `threads.stopHelper` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopHelperInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    pub message_id: String,
}

/// TS `threads.followUp` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct FollowUpInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    #[validate(length(min = 1))]
    pub text: String,
    /// Carries the call id, so a turn taken mid-run stays in the call's card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 200))]
    pub client_nonce: Option<String>,
    /// The chat the call is in; refused when the bot's chat for this person moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_thread_id: Option<String>,
}

/// validator custom fn: call id without ':' (TS regex `^[^:]+$`).
pub fn validate_call_id(value: &str) -> Result<(), ValidationError> {
    if !value.is_empty() && !value.contains(':') {
        Ok(())
    } else {
        Err(ValidationError::new("call_id_colon"))
    }
}

/// TS `threads.endCall` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct EndCallInput {
    pub bot_id: String,
    #[validate(length(min = 1, max = 200), custom(function = "validate_call_id"))]
    pub call_id: String,
    /// How long the call was connected, measured from pickup on the caller's client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0, max = 604800))]
    pub duration_seconds: Option<i64>,
}

/// TS `threads.answerCall` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct AnswerCallInput {
    pub bot_id: String,
    #[validate(length(min = 1, max = 200), custom(function = "validate_call_id"))]
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_uuid"))]
    pub answer_key: Option<String>,
}

/// TS `threads.answerCall` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerCallOutput {
    pub opening: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_key: Option<String>,
}

/// TS `threads.confirmCallAnswer` / `releaseCallAnswer` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct BotCallUuidInput {
    pub bot_id: String,
    #[validate(custom(function = "validate_uuid"))]
    pub call_id: String,
    #[validate(custom(function = "validate_uuid"))]
    pub answer_key: String,
}

/// TS `threads.declineCall` outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeclineCallOutcome {
    Declined,
    Missed,
}

/// TS `threads.declineCall` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct DeclineCallInput {
    pub bot_id: String,
    #[validate(length(min = 1, max = 200), custom(function = "validate_call_id"))]
    pub call_id: String,
    pub outcome: DeclineCallOutcome,
}

/// TS `savesLogin`: `remember: false` needs website-login fields or username.
pub fn card_answer_saves_login(answer: &CardAnswer) -> bool {
    answer.remember.is_none() || answer.fields.is_some() || answer.username.is_some()
}

/// TS `answersOrDismisses`.
pub fn card_answer_answers_or_dismisses(answer: &CardAnswer) -> bool {
    if answer.dismiss == Some(true) {
        answer.answer.is_empty()
            && answer.username.is_none()
            && answer.fields.is_none()
            && answer.client_nonce.is_none()
    } else if answer.fields.is_some() {
        answer.answer.is_empty() && answer.username.is_none()
    } else {
        !answer.answer.is_empty()
    }
}

/// validator schema fn porting both `threads.answer` refines, in TS order.
pub fn validate_card_answer_schema(answer: &CardAnswer) -> Result<(), ValidationError> {
    if !card_answer_saves_login(answer) {
        return Err(ValidationError::new(
            "Only a website login can be used without saving it",
        ));
    }
    if !card_answer_answers_or_dismisses(answer) {
        return Err(ValidationError::new("Send either an answer or a dismissal"));
    }
    Ok(())
}

/// TS `answerFields` (`CardAnswer`): an answer to a run's waiting card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_card_answer_schema"))]
pub struct CardAnswer {
    pub run_id: String,
    pub message_id: String,
    pub answer: String,
    /// Carries the call id for an answer spoken during a call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 200))]
    pub client_nonce: Option<String>,
    /// A login card's answer, one per requested field; `answer` is then empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 8))]
    pub fields: Option<Vec<LoginFieldInput>>,
    /// A login card's answer from apps that predate `fields`; `answer` carries its password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 512))]
    pub username: Option<String>,
    /// Only for a login card: use the login for this run only instead of saving it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remember: Option<bool>,
    /// Turns down a pending secret request; `answer` is then empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismiss: Option<bool>,
}

/// Field cap for `CardAnswer.fields` (TS `LOGIN_FIELD_LIMIT`).
pub const CARD_ANSWER_FIELDS_MAX: usize = LOGIN_FIELD_LIMIT;

/// TS `threads.answer` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ThreadAnswerInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    #[serde(flatten)]
    pub answer: CardAnswer,
    /// The chat a call is in; refused when the bot's chat for this person moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_thread_id: Option<String>,
}

/// TS `TOOL_QUESTION_FIELDS_MAX` (integrations/tool-question.ts).
pub const TOOL_QUESTION_FIELDS_MAX: usize = 10;

/// validator custom fn: tool-question values keys (max 10 keys, key max 64 chars).
pub fn validate_tool_question_values(
    values: &BTreeMap<String, serde_json::Value>,
) -> Result<(), ValidationError> {
    if values.len() > TOOL_QUESTION_FIELDS_MAX || values.keys().any(|k| k.chars().count() > 64) {
        Err(ValidationError::new("tool_question_values"))
    } else {
        Ok(())
    }
}

/// TS `threads.answerToolQuestion.action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerToolQuestionAction {
    Accept,
    Decline,
}

/// TS `threads.answerToolQuestion` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct AnswerToolQuestionInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    pub message_id: String,
    pub action: AnswerToolQuestionAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_tool_question_values"))]
    pub values: Option<BTreeMap<String, serde_json::Value>>,
}

/// TS `threads.markRead` input (`displayedSeq` caps the advance; omitted reads to latest).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct MarkReadInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0))]
    pub displayed_seq: Option<i64>,
}

/// TS `threads.markRead` output (`unreadAfterSeq` null when nothing was unread).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkReadOutput {
    pub ok: bool,
    pub unread_after_seq: Option<i64>,
}

/// TS `threads.markUnread` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkUnreadInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// validator custom fn: ISO datetime with offset (TS `z.iso.datetime({offset:true})`).
pub fn validate_iso_datetime_offset(value: &str) -> Result<(), ValidationError> {
    if chrono::DateTime::parse_from_rfc3339(value).is_ok() {
        Ok(())
    } else {
        Err(ValidationError::new("iso_datetime_offset"))
    }
}

/// TS `threads.snooze` input (`until` null wakes the chat now).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct SnoozeInput {
    #[serde(flatten)]
    pub target: ThreadTarget,
    #[validate(custom(function = "validate_iso_datetime_offset"))]
    pub until: Option<String>,
}

/// TS `notifications.subscribe` frame kind: alert/roster/organizations/heartbeat
/// plus every `SpaceChangeKind` (spaces/space.ts) value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationSubscribeKind {
    #[serde(rename = "alert")]
    Alert,
    #[serde(rename = "roster")]
    Roster,
    #[serde(rename = "computerUpdates")]
    ComputerUpdates,
    #[serde(rename = "browserRouting")]
    BrowserRouting,
    #[serde(rename = "capabilities")]
    Capabilities,
    #[serde(rename = "deploymentModel")]
    DeploymentModel,
    #[serde(rename = "botTemplates")]
    BotTemplates,
    #[serde(rename = "runs")]
    Runs,
    #[serde(rename = "routines")]
    Routines,
    #[serde(rename = "meetings")]
    Meetings,
    #[serde(rename = "artifacts")]
    Artifacts,
    #[serde(rename = "board")]
    Board,
    #[serde(rename = "meetingCalendar")]
    MeetingCalendar,
    #[serde(rename = "pages")]
    Pages,
    #[serde(rename = "pins")]
    Pins,
    #[serde(rename = "collections")]
    Collections,
    #[serde(rename = "mail")]
    Mail,
    #[serde(rename = "nativeCalendar")]
    NativeCalendar,
    #[serde(rename = "preferences")]
    Preferences,
    #[serde(rename = "memory")]
    Memory,
    #[serde(rename = "messagePins")]
    MessagePins,
    #[serde(rename = "integrations")]
    Integrations,
    #[serde(rename = "vault")]
    Vault,
    #[serde(rename = "deviceWork")]
    DeviceWork,
    #[serde(rename = "organizations")]
    Organizations,
    #[serde(rename = "heartbeat")]
    Heartbeat,
}

/// TS `notifications.subscribe` event iterator item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationSubscribeEvent {
    #[serde(rename = "type")]
    pub type_: NotificationSubscribeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<ChatAlert>,
}

/// TS `notifications.subscribeCalls` frame kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubscribeCallsKind {
    #[serde(rename = "incoming.calls")]
    IncomingCalls,
    #[serde(rename = "heartbeat")]
    Heartbeat,
}

/// TS `notifications.subscribeCalls` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeCallsPayload {
    pub calls: Vec<IncomingBotCall>,
}

/// TS `notifications.subscribeCalls` event iterator item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeCallsEvent {
    #[serde(rename = "type")]
    pub type_: SubscribeCallsKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<SubscribeCallsPayload>,
}

/// TS `notifications.declineIncomingCall` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct DeclineIncomingCallInput {
    #[validate(custom(function = "validate_uuid"))]
    pub call_id: String,
}

/// validator custom fn: no whitespace (push tokens carry no spaces).
pub fn validate_no_whitespace(value: &str) -> Result<(), ValidationError> {
    if value.chars().any(|c| c.is_whitespace()) {
        Err(ValidationError::new("no_whitespace"))
    } else {
        Ok(())
    }
}

/// validator custom fn: hex token of 64..200 chars (VoIP token).
pub fn validate_voip_token(value: &str) -> Result<(), ValidationError> {
    let ok = (64..=200).contains(&value.len()) && value.chars().all(|c| c.is_ascii_hexdigit());
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("voip_token"))
    }
}

/// validator custom fn: hex token of 64..512 chars (work-activity token).
pub fn validate_work_token(value: &str) -> Result<(), ValidationError> {
    let ok = (64..=512).contains(&value.len()) && value.chars().all(|c| c.is_ascii_hexdigit());
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("work_token"))
    }
}

/// TS `notifications.registerCallPush.platform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallPushPlatform {
    Ios,
    Android,
}

/// validator schema fn: expo token, or iOS VoIP token, must be present.
pub fn validate_register_call_push_schema(
    input: &RegisterCallPushInput,
) -> Result<(), ValidationError> {
    let ok = input.expo_token.is_some()
        || (input.platform == CallPushPlatform::Ios && input.voip_token.is_some());
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("call_push_token_required"))
    }
}

/// TS `notifications.registerCallPush` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_register_call_push_schema"))]
pub struct RegisterCallPushInput {
    #[validate(custom(function = "validate_uuid"))]
    pub device_id: String,
    pub platform: CallPushPlatform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(
        length(min = 8, max = 512),
        custom(function = "validate_no_whitespace")
    )]
    pub expo_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_voip_token"))]
    pub voip_token: Option<String>,
}

/// TS `notifications.registerPush` input (no whitespace in the token).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct RegisterPushInput {
    #[validate(
        length(min = 8, max = 512),
        custom(function = "validate_no_whitespace")
    )]
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<String>,
}

/// TS `notifications.followWorkActivity` input (token omitted = support check only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct FollowWorkActivityInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_work_token"))]
    pub token: Option<String>,
}

/// TS `notifications.followWorkActivity` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FollowWorkActivityOutput {
    pub following: bool,
}

/// TS `notifications.registerWorkActivityStarts` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct RegisterWorkActivityStartsInput {
    #[validate(custom(function = "validate_work_token"))]
    pub token: String,
}

/// TS `search.query` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct SearchQueryInput {
    #[validate(length(max = 200))]
    pub q: String,
}

/// TS `links.favicon` input (longest origin: scheme, 253-char host, port).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct FaviconInput {
    #[validate(length(max = 267))]
    pub origin: String,
}

/// TS `links.favicon` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaviconOutput {
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<bool>,
}

/// TS `externalConversations` target input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalConversationTargetInput {
    pub external_conversation_id: String,
}

/// TS `externalConversations.botChoices` output entry (one bot this conversation can answer as).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotChoice {
    pub id: String,
    pub name: String,
}

/// TS `externalConversations.answer` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ExternalConversationAnswerInput {
    pub external_conversation_id: String,
    #[serde(flatten)]
    pub answer: CardAnswer,
}

/// TS `NativeCalendarRequest` (personal-calendar domain): opaque until that child lands.
pub type NativeCalendarRequest = serde_json::Value;
/// TS `CalendarResponse` (personal-calendar domain): opaque until that child lands.
pub type CalendarResponse = serde_json::Value;

/// TS `threads.nativeCalendarPending` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct NativeCalendarPendingInput {
    pub bot_id: String,
    #[validate(custom(function = "validate_uuid"))]
    pub device_key: String,
}

/// TS `threads.nativeCalendarClaim` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct NativeCalendarClaimInput {
    pub id: String,
    pub run_id: String,
    pub thread_id: String,
    #[validate(custom(function = "validate_uuid"))]
    pub device_key: String,
}

/// TS `threads.nativeCalendarResult` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct NativeCalendarResultInput {
    pub id: String,
    pub run_id: String,
    pub thread_id: String,
    #[validate(custom(function = "validate_uuid"))]
    pub device_key: String,
    pub response: CalendarResponse,
}

/// TS `threads.nativeCalendarResult` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeCalendarResultOutput {
    pub accepted: bool,
}

/// TS `ProductEvent` iterator item for `threads.subscribe`.
pub type ThreadSubscribeEvent = crate::threads_events::ProductEvent;
/// TS `SearchQueryOutputSchema` re-exported for the search procedure output.
pub type SearchQueryRpcOutput = SearchQueryOutput;

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    fn answer() -> CardAnswer {
        CardAnswer {
            run_id: "r1".into(),
            message_id: "m1".into(),
            answer: "yes".into(),
            client_nonce: None,
            fields: None,
            username: None,
            remember: None,
            dismiss: None,
        }
    }

    #[test]
    fn card_answer_rules_and_reaction_wire() {
        assert!(answer().validate().is_ok());
        let mut dismiss = answer();
        dismiss.answer = String::new();
        dismiss.dismiss = Some(true);
        assert!(dismiss.validate().is_ok());
        let mut bad_dismiss = dismiss.clone();
        bad_dismiss.answer = "x".into();
        assert!(bad_dismiss.validate().is_err());
        let mut remember_only = answer();
        remember_only.remember = Some(false);
        assert!(remember_only.validate().is_err());
        assert_eq!(
            serde_json::to_string(&MessageReaction::Heart).unwrap(),
            "\"❤️\""
        );
        assert_eq!(MESSAGE_REACTIONS.len(), 6);
        assert!(validate_iso_datetime_offset("2026-01-01T08:00:00+08:00").is_ok());
        assert!(validate_iso_datetime_offset("2026-01-01").is_err());
    }
}
