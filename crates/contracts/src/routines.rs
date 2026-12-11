//! TS source: packages/contracts/src/routines/routine.ts (Routine, CreateRoutineInput),
//! packages/contracts/src/routines/routine-watch.ts (RoutineWatch, watch state),
//! packages/contracts/src/routines/routines-rpc.ts (RPC inputs/outputs).
//! Wire shapes match the Zod schemas exactly. Cross-field Zod refinements
//! (model provider/id pairing, trigger-required) are validation-layer rules
//! and are recorded here as constants/helpers, not serde constraints.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::ids::{Id, IsoDate, RunStatus, ThinkingLevel};

/// runs.ts RoutineRunCursorSchema (sibling-owned runs module mirrors the same shape).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineRunCursor {
    pub id: Id,
    pub created_at: IsoDate,
}

/// runs.ts RoutineRunSchema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineRun {
    pub id: Id,
    pub bot_id: Id,
    pub group_id: Option<Id>,
    pub status: RunStatus,
    pub error: Option<String>,
    pub created_at: IsoDate,
    pub started_at: Option<IsoDate>,
    pub late_since: Option<IsoDate>,
    pub completed_at: Option<IsoDate>,
    pub message_id: Option<Id>,
}

/// runs.ts RoutineHistorySchema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineHistory {
    pub runs: Vec<RoutineRun>,
    pub next_cursor: Option<RoutineRunCursor>,
}

pub const ROUTINE_MENTION_BATCH_MAX: usize = 100;
pub const ROUTINE_NAME_MAX_LENGTH: usize = 80;
pub const ROUTINE_TRIGGER_REQUIRED: &str =
    "Add a schedule, webhook, GitHub, message, email, or change trigger";
pub const ROUTINE_EVENT_CONTAINS_MAX: usize = 10;
pub const ROUTINE_EVENT_PHRASE_MAX_LENGTH: usize = 200;
pub const ROUTINE_EVENT_WHERE_MAX: usize = 5;
pub const ROUTINE_EVENT_FIELD_MAX_LENGTH: usize = 100;
pub const ROUTINE_EVENT_FIELD_VALUES_MAX: usize = 50;
pub const ROUTINE_EVENT_FILTER_NEEDS_TRIGGER: &str =
    "Add this trigger before limiting which of its events start the routine";
pub const ROUTINE_EVENT_FILTER_NEEDS_TRACK: &str =
    "Track the fields of the watched items before limiting which changes start the routine";
pub const ROUTINE_EVENT_TRIGGERS: [&str; 5] = ["webhook", "git", "email", "chat", "watch"];
pub const ROUTINE_EVENT_FIELDS_EMAIL: [&str; 5] =
    ["from", "subject", "reply", "authenticated", "attachments"];
pub const ROUTINE_EVENT_FIELDS_CHAT: [&str; 2] = ["from", "channel"];
pub const ROUTINE_EVENT_FIELDS_GIT: [&str; 6] = [
    "action",
    "repository",
    "pull_request",
    "from",
    "branch",
    "result",
];
pub const RESTOCK_VARIANT_MAX: usize = 200;
pub const ROUTINE_WATCH_DEFAULT_MINUTES: i64 = 15;
pub const ROUTINE_WATCH_MIN_MINUTES: i64 = 5;
pub const ROUTINE_WATCH_KINDS: [&str; 6] = ["files", "command", "tool", "http", "mcp", "restock"];
pub const ROUTINE_WATCH_OUTCOMES: [&str; 4] = ["baseline", "unchanged", "changed", "failed"];

/// Whose authenticated mail starts an email routine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineEmailSenders {
    Owner,
    Domain,
}

/// What one trigger's events must have to start the routine; every part given must pass.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoutineEventFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#where: Option<BTreeMap<String, Vec<String>>>,
}

/// Conditions by trigger (`webhook`/`git`/`email`/`chat`/`watch` keys).
pub type RoutineEventFilters = BTreeMap<String, RoutineEventFilter>;

/// Whether a change trigger can be narrowed: a connected-app event, or a tool
/// or command whose tracked items are compared one by one.
pub fn routine_watch_narrowable(kind: &str, track: Option<&[String]>) -> bool {
    kind == "mcp" || ((kind == "tool" || kind == "command") && track.is_some_and(|t| !t.is_empty()))
}

/// HTTPS URL with no credentials, port or fragment (http/restock watches).
pub fn is_routine_watch_https_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    if rest.contains('#') {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    !authority.is_empty() && !authority.contains('@') && !authority.contains(':')
}

/// Where a sender posts to start a bot's routines.
pub fn bot_inbound_path(bot_id: &str, kind: &str) -> String {
    format!("/api/v1/bots/{bot_id}/{kind}")
}

/// The full address a sender posts to.
pub fn bot_inbound_url(origin: &str, bot_id: &str, kind: &str) -> String {
    let base = origin.strip_suffix('/').unwrap_or(origin);
    format!("{base}{}", bot_inbound_path(bot_id, kind))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpRoutineEvent {
    #[serde(rename = "serverId")]
    pub server_id: Id,
    pub name: String,
    #[serde(default)]
    pub arguments: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpEventArgumentFieldType {
    String,
    Number,
    Integer,
    Boolean,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpEventArgumentField {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub field_type: McpEventArgumentFieldType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpRoutineEventType {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub argument_names: Vec<String>,
    pub required_arguments: Vec<String>,
    pub accepts_arguments: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_fields: Option<Vec<McpEventArgumentField>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineWatchKind {
    Files,
    Command,
    Tool,
    Http,
    Mcp,
    Restock,
}

fn default_watch_minutes() -> i64 {
    ROUTINE_WATCH_DEFAULT_MINUTES
}

/// A routine that starts "when something changes".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineWatch {
    pub kind: RoutineWatchKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_event: Option<McpRoutineEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default = "default_watch_minutes")]
    pub every_minutes: i64,
    #[serde(default)]
    pub loud: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestockAvailability {
    Available,
    Unavailable,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestockLastKnownAvailability {
    Available,
    Unavailable,
}

/// What a restock check read from the product page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestockObservation {
    pub availability: RestockAvailability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_known_availability: Option<RestockLastKnownAvailability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_checks: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seller: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineWatchOutcome {
    Baseline,
    Unchanged,
    Changed,
    Failed,
}

/// What the last check saw (client-visible view; cursor state is internal).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineWatchState {
    pub checked_at: String,
    pub outcome: RoutineWatchOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrying: Option<bool>,
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<BTreeMap<String, String>>,
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restock: Option<RestockObservation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoutineWatchMcpState {
    pub revision: i64,
    pub cursor: Option<String>,
    pub seen: Vec<String>,
}

/// Stored watch state including internal MCP cursor state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredRoutineWatchState {
    #[serde(flatten)]
    pub base: RoutineWatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<RoutineWatchMcpState>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineRunsAs {
    pub name: String,
    pub is_viewer: bool,
}

/// Distinguishes an explicit JSON `null` (clear) from an omitted field for
/// `Option<Option<T>>` fields: absent uses the serde default (`None`),
/// present `null` becomes `Some(None)`, present value `Some(Some(v))`.
pub(crate) fn de_opt_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    let value = Option::<T>::deserialize(deserializer)?;
    Ok(Some(value))
}

fn default_true() -> bool {
    true
}
fn default_timezone() -> String {
    "UTC".to_owned()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Routine {
    pub id: Id,
    pub bot_id: Id,
    pub name: String,
    pub prompt: String,
    pub crons: Vec<String>,
    pub timezone: String,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run_id: Option<Id>,
    pub notify: bool,
    #[serde(default)]
    pub in_chat: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remember_items: Option<bool>,
    pub webhook_enabled: bool,
    pub github_enabled: bool,
    pub message_provider: Option<String>,
    #[serde(default)]
    pub email_senders: Option<RoutineEmailSenders>,
    #[serde(default)]
    pub event_filters: RoutineEventFilters,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    pub watch: Option<RoutineWatch>,
    pub watch_state: Option<RoutineWatchState>,
    pub last_run_at: Option<String>,
    pub next_run_at: Option<String>,
    #[serde(default)]
    pub ends_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_delayed: Option<bool>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_use_inbound_triggers: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub runs_as: Option<Option<RoutineRunsAs>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_computer: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRoutineInput {
    pub bot_id: Id,
    pub name: String,
    pub prompt: String,
    #[serde(default)]
    pub crons: Vec<String>,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default = "default_true")]
    pub notify: bool,
    #[serde(default)]
    pub in_chat: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remember_items: Option<bool>,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub webhook_enabled: bool,
    #[serde(default)]
    pub github_enabled: bool,
    #[serde(default)]
    pub message_provider: Option<String>,
    #[serde(default)]
    pub email_senders: Option<RoutineEmailSenders>,
    #[serde(default)]
    pub event_filters: RoutineEventFilters,
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub watch: Option<RoutineWatch>,
    #[serde(default)]
    pub ends_at: Option<IsoDate>,
}

/// `routines.update` input. Nullable fields use `Option<Option<T>>` so an
/// explicit `null` (clear) stays distinct from an omitted field.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateRoutineInput {
    pub routine_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crons: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_chat: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remember_items: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_computer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub message_provider: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub email_senders: Option<Option<RoutineEmailSenders>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_filters: Option<RoutineEventFilters>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub model_provider: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub model_id: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_level: Option<Option<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_at: Option<IsoDate>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub watch: Option<Option<RoutineWatch>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub ends_at: Option<Option<IsoDate>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpEventServerOutput {
    pub id: Id,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpEventTypesInput {
    pub bot_id: Id,
    pub server_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListForMentionsInput {
    pub bot_ids: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListForMentionsOutput {
    pub bot_id: Id,
    pub routines: Vec<Routine>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutinesListInput {
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_active_runs: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopRunInput {
    pub bot_id: Id,
    pub routine_id: Id,
    pub run_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineHistoryInput {
    pub routine_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<RoutineRunCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

pub type RoutineHistoryOutput = RoutineHistory;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestRunInput {
    pub routine_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_nonce: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestRunOutput {
    pub run_id: Id,
    pub group_id: Option<Id>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: T) -> String
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(&value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
        json
    }

    #[test]
    fn routine_round_trips() {
        let json = r#"{"id":"r1","botId":"b1","name":"Morning","prompt":"do it","crons":["0 9 * * *"],"timezone":"UTC","active":true,"notify":true,"inChat":false,"webhookEnabled":false,"githubEnabled":false,"messageProvider":null,"emailSenders":null,"eventFilters":{"email":{"contains":["invoice"],"where":{"from":["boss@example.com"]}}},"modelProvider":null,"modelId":null,"thinkingLevel":null,"watch":{"kind":"http","url":"https://example.com/feed","everyMinutes":15,"loud":false},"watchState":null,"lastRunAt":null,"nextRunAt":"2026-01-02T09:00:00Z","endsAt":null,"createdAt":"2026-01-01T00:00:00Z"}"#;
        let routine: Routine = serde_json::from_str(json).unwrap();
        round_trip(routine);
        assert!(is_routine_watch_https_url("https://example.com/x"));
        assert!(!is_routine_watch_https_url("https://user@example.com/x"));
        assert!(!is_routine_watch_https_url("http://example.com/x"));
        assert_eq!(bot_inbound_path("b1", "webhook"), "/api/v1/bots/b1/webhook");
    }

    #[test]
    fn create_input_defaults_and_update_null_semantics() {
        let created: CreateRoutineInput =
            serde_json::from_str(r#"{"botId":"b1","name":"N","prompt":"p"}"#).unwrap();
        assert_eq!(created.timezone, "UTC");
        assert!(created.notify && !created.active && created.crons.is_empty());
        let updated: UpdateRoutineInput =
            serde_json::from_str(r#"{"routineId":"r1","watch":null,"name":"X"}"#).unwrap();
        assert_eq!(updated.watch, Some(None));
        assert_eq!(updated.model_id, None);
        let wire = round_trip(updated);
        assert!(wire.contains(r#""watch":null"#), "{wire}");
        assert!(!wire.contains("modelId"), "{wire}");
    }

    #[test]
    fn watch_and_rpc_shapes_round_trip() {
        let watch: RoutineWatch =
            serde_json::from_str(r#"{"kind":"restock","url":"https://shop.example/p","variant":"Blue / M","everyMinutes":30}"#)
                .unwrap();
        assert!(!watch.loud);
        round_trip(watch);
        round_trip(TestRunOutput {
            run_id: Id::new("run1").unwrap(),
            group_id: None,
        });
        round_trip(McpEventTypesInput {
            bot_id: Id::new("b1").unwrap(),
            server_id: Id::new("s1").unwrap(),
        });
    }
}
