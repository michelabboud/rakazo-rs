//! TS source: ~/projects/rakazo/packages/contracts/src/runs/runs.ts
//! TS source: ~/projects/rakazo/packages/contracts/src/runs/runs-rpc.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.

use serde::{Deserialize, Serialize};

/// TS source: ~/projects/rakazo/packages/contracts/src/ids.ts (`RunStatus`)
/// Local copy until the ids child lands; parent synthesis dedups to one type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Leased,
    Running,
    WaitingInput,
    WaitingTakeover,
    Completed,
    Failed,
    Cancelled,
}

/// The computer provider refused a request at its own rate limit.
pub const COMPUTER_RATE_LIMIT_ERROR: &str = "Too many computer requests. Try again later.";
/// The organization spent this period's computer allowance.
pub const COMPUTER_ALLOWANCE_USED_ERROR: &str = "No computer hours left.";
/// The deployment's computer provider account cannot start computers.
pub const COMPUTER_PROVIDER_UNAVAILABLE_ERROR: &str =
    "Computers are unavailable right now. Try again later.";
/// A running computer did not answer a request.
pub const COMPUTER_UNRESPONSIVE_ERROR: &str = "The computer stopped responding. Try again.";
/// The computer did not start or could not be set up.
pub const COMPUTER_START_FAILED_ERROR: &str = "The computer did not start. Try again.";
/// The computer's system can no longer run programs.
pub const COMPUTER_DAMAGED_ERROR: &str =
    "This computer's system is damaged. Recover the computer to rebuild it.";
/// The computer is isolated until its owner recovers it.
pub const COMPUTER_RECOVERY_REQUIRED_ERROR: &str =
    "This computer stopped working. Recover the computer to rebuild it.";

/// Whether an error says the computer hours are spent.
pub fn is_computer_allowance_used(message: Option<&str>) -> bool {
    message
        .map(|m| m.starts_with(COMPUTER_ALLOWANCE_USED_ERROR))
        .unwrap_or(false)
}

/// TS `RUN_TRIGGERS` (19), order preserved.
pub const RUN_TRIGGERS: [&str; 19] = [
    "user",
    "routine",
    "resume",
    "follow_up",
    "reaction",
    "call_end",
    "spawn",
    "skill",
    "bot_message",
    "webhook",
    "messaging",
    "cloud_agent",
    "purchase",
    "media",
    "phone_call",
    "created",
    "tickets",
    "helper",
    "helper_result",
];

/// TS `RunTriggerSchema = z.enum(RUN_TRIGGERS)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    User,
    Routine,
    Resume,
    FollowUp,
    Reaction,
    CallEnd,
    Spawn,
    Skill,
    BotMessage,
    Webhook,
    Messaging,
    CloudAgent,
    Purchase,
    Media,
    PhoneCall,
    Created,
    Tickets,
    Helper,
    HelperResult,
}

impl RunTrigger {
    pub const ALL: [RunTrigger; 19] = [
        RunTrigger::User,
        RunTrigger::Routine,
        RunTrigger::Resume,
        RunTrigger::FollowUp,
        RunTrigger::Reaction,
        RunTrigger::CallEnd,
        RunTrigger::Spawn,
        RunTrigger::Skill,
        RunTrigger::BotMessage,
        RunTrigger::Webhook,
        RunTrigger::Messaging,
        RunTrigger::CloudAgent,
        RunTrigger::Purchase,
        RunTrigger::Media,
        RunTrigger::PhoneCall,
        RunTrigger::Created,
        RunTrigger::Tickets,
        RunTrigger::Helper,
        RunTrigger::HelperResult,
    ];
    pub fn as_str(&self) -> &'static str {
        RUN_TRIGGERS[Self::ALL.iter().position(|t| t == self).unwrap_or(0)]
    }
}

/// TS `RUN_ERROR_KINDS` (9), order preserved.
pub const RUN_ERROR_KINDS: [&str; 9] = [
    "key", "credit", "spending", "rate", "auth", "access", "model", "context", "output",
];

/// Whose problem a failed run is; every kind except "output" is the user's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunErrorKind {
    Key,
    Credit,
    Spending,
    Rate,
    Auth,
    Access,
    Model,
    Context,
    Output,
}

const PROVIDER_QUOTA_MIN_RESET_MS: i64 = 60 * 60_000;
const MAX_DATE_TIMESTAMP_MS: i64 = 8_640_000_000_000_000;

/// Extract the digit run after `key` (skipping `? " : =` and spaces), TS regex equivalent.
/// `not_dot_after` mirrors the `(?![\d.])` guard used for Retry-After.
fn digits_after<'a>(text: &'a str, key: &str, not_dot_after: bool) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    let start = lower.find(key)? + key.len();
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() && matches!(bytes[i], b'?' | b'"' | b':' | b'=' | b' ' | b'\\') {
        i += 1;
    }
    let digit_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if digit_start == i {
        return None;
    }
    if not_dot_after && i < bytes.len() && (bytes[i] == b'.' || bytes[i].is_ascii_digit()) {
        return None;
    }
    Some(&text[digit_start..i])
}

/// TS `providerQuotaResetAt`: reset epoch/Retry-After over an hour away. `now_ms` = Date.now().
pub fn provider_quota_reset_at(text: &str, now_ms: i64) -> Option<i64> {
    let epoch =
        digits_after(text, "x-ratelimit-reset", false).filter(|e| (10..=13).contains(&e.len()));
    let delay = digits_after(text, "retry-after", true);
    let reset_at: i64 = if let Some(e) = epoch {
        let v: i64 = e.parse().ok()?;
        if e.len() > 10 { v } else { v * 1000 }
    } else {
        let d = delay?;
        now_ms + d.parse::<i64>().ok()? * 1000
    };
    if reset_at.abs() <= MAX_DATE_TIMESTAMP_MS && reset_at - now_ms > PROVIDER_QUOTA_MIN_RESET_MS {
        Some(reset_at)
    } else {
        None
    }
}

/// TS `RoutineRunSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineRun {
    pub id: String,
    pub bot_id: String,
    pub group_id: Option<String>,
    pub status: RunStatus,
    pub error: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    /// When a scheduled run started well after its due time; null otherwise.
    pub late_since: Option<String>,
    pub completed_at: Option<String>,
    pub message_id: Option<String>,
}

/// TS `RoutineRunCursorSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineRunCursor {
    pub id: String,
    pub created_at: String,
}

/// Runs per history page; the first page a screen shows is shorter.
pub const ROUTINE_HISTORY_PAGE_SIZE: usize = 20;
pub const ROUTINE_HISTORY_FIRST_PAGE_SIZE: usize = 5;

/// TS `RoutineHistorySchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineHistory {
    pub runs: Vec<RoutineRun>,
    pub next_cursor: Option<RoutineRunCursor>,
}

/// TS `RunActivityChatFilterSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunActivityChatFilter {
    pub bots: Vec<String>,
    pub groups: Vec<String>,
}

/// TS `RunActivityRowSchema.agentMessage` discriminated union on `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RunAgentMessage {
    Update { from_bot_name: String, text: String },
    Request { from_bot_name: String, text: String },
    Unknown,
}

/// TS `RunActivityRowSchema` (internal; `RunsListOutputSchema` is the wire type).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunActivityRow {
    pub run_id: String,
    pub bot_id: String,
    pub bot_name: String,
    pub group_id: Option<String>,
    pub group_name: Option<String>,
    pub thread_id: String,
    pub status: RunStatus,
    pub trigger: RunTrigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_egress_route: Option<BrowserEgressRoute>,
    pub notifications_enabled: bool,
    pub prompt_snippet: String,
    pub agent_message: Option<RunAgentMessage>,
    pub updated_at: String,
}

/// `browserEgressRoute` values from TS `RunActivityRowSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserEgressRoute {
    Desktop,
    Cloud,
}

/// TS `RunsListOutputSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunsListOutput {
    pub runs: Vec<RunActivityRow>,
}

/// TS `RunSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    pub bot_id: String,
    pub thread_id: String,
    pub task_id: String,
    pub status: RunStatus,
    pub trigger: RunTrigger,
    pub routine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine_name: Option<Option<String>>,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub error: Option<String>,
    /// The worker confirmed that this failure can start a fresh reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub created_at: String,
}

/// TS `runsRpc.runs.list` input (`runs-rpc.ts`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunsListInput {
    pub filter: RunsListFilter,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<RunStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chats: Option<RunActivityChatFilter>,
}

/// TS `runs.list` `filter` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunsListFilter {
    Active,
    Recent,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_and_error_kind_counts() {
        assert_eq!(RUN_TRIGGERS.len(), 19);
        assert_eq!(RunTrigger::ALL.len(), 19);
        assert_eq!(RUN_ERROR_KINDS.len(), 9);
        assert_eq!(
            serde_json::to_string(&RunTrigger::FollowUp).unwrap(),
            "\"follow_up\""
        );
        assert_eq!(
            serde_json::to_string(&RunErrorKind::Output).unwrap(),
            "\"output\""
        );
    }

    #[test]
    fn quota_reset_reads_epoch_and_retry_after() {
        let now: i64 = 1_792_819_200_000;
        let tomorrow = now + 43_200_000;
        assert_eq!(
            provider_quota_reset_at(&format!("X-RateLimit-Reset: {tomorrow}"), now),
            Some(tomorrow)
        );
        assert_eq!(
            provider_quota_reset_at(&format!("x-ratelimit-reset={}", tomorrow / 1000), now),
            Some(tomorrow)
        );
        assert_eq!(
            provider_quota_reset_at("Retry-After: 7200", now),
            Some(now + 7_200_000)
        );
        assert_eq!(provider_quota_reset_at("Retry-After: 30", now), None);
        assert_eq!(provider_quota_reset_at("no reset here", now), None);
    }

    #[test]
    fn run_json_field_names_camel_case() {
        let run: Run = serde_json::from_value(serde_json::json!({
            "id":"r1","botId":"b1","threadId":"t1","taskId":"tk1",
            "status":"running","trigger":"user","routineId":null,
            "modelProvider":null,"modelId":null,"error":null,
            "startedAt":null,"completedAt":null,"createdAt":"2026-01-01T00:00:00Z"
        }))
        .unwrap();
        let v = serde_json::to_value(&run).unwrap();
        assert!(v.get("botId").is_some() && v.get("bot_id").is_none());
        assert!(v.get("routineId").is_some());
    }
}
