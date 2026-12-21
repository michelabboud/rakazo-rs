//! TS source: `packages/adapters/src/runs/lifecycle/work-activity.ts`
//! (`WorkActivityRow`, `WorkActivityState`, `WorkActivityPush`):
//! what a phone's live status card shows. Key order in the JSON
//! is contractual (W8): the state digest is taken over this
//! exact serialization.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// One bot at work, as a row on the card. Opens its chat when
/// tapped (TS `WorkActivityRow`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkActivityRow {
    /// `working` or `waiting`.
    pub status: String,
    /// The bot's display name.
    pub title: String,
    /// The bot's latest step, or empty while waiting.
    pub line: String,
    pub space_id: String,
    /// Present for a direct chat; absent for a group row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    /// Present for a group row; absent for a direct chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

impl WorkActivityRow {
    /// Keys in TS order: `status`, `title`, `line`, `spaceId`,
    /// then `groupId` for a group, else `botId` (W8).
    pub fn to_json(&self) -> Map<String, Value> {
        let mut row = Map::new();
        row.insert("status".to_owned(), json!(self.status));
        row.insert("title".to_owned(), json!(self.title));
        row.insert("line".to_owned(), json!(self.line));
        row.insert("spaceId".to_owned(), json!(self.space_id));
        match (&self.group_id, &self.bot_id) {
            (Some(group_id), _) => {
                row.insert("groupId".to_owned(), json!(group_id));
            }
            (None, Some(bot_id)) => {
                row.insert("botId".to_owned(), json!(bot_id));
            }
            (None, None) => {}
        }
        row
    }
}

/// What a phone's live status card shows: every bot of the
/// user's still at work (TS `WorkActivityState`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkActivityState {
    /// Bots at work, including those past the rows shown.
    pub count: i64,
    /// Bots waiting on the user.
    pub waiting: i64,
    /// Bots waiting on the user first, then the newest work.
    pub rows: Vec<WorkActivityRow>,
}

/// The empty state an ending card receives (TS `EMPTY_STATE`).
pub const EMPTY_WORK_ACTIVITY_STATE_JSON: &str = r#"{"count":0,"waiting":0,"rows":[]}"#;

impl WorkActivityState {
    /// Keys in TS order: `count`, `waiting`, `rows` (W8).
    pub fn to_json(&self) -> Map<String, Value> {
        let mut state = Map::new();
        state.insert("count".to_owned(), json!(self.count));
        state.insert("waiting".to_owned(), json!(self.waiting));
        state.insert(
            "rows".to_owned(),
            Value::Array(
                self.rows
                    .iter()
                    .map(WorkActivityRow::to_json)
                    .map(Value::Object)
                    .collect(),
            ),
        );
        state
    }

    /// The exact JSON text the digest and the push body carry:
    /// no spaces, keys as inserted.
    pub fn to_json_text(&self) -> String {
        serde_json::to_string(&self.to_json()).unwrap_or_default()
    }
}

/// One delivery to a live status card (TS `WorkActivityPush`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkActivityPush {
    pub state: WorkActivityState,
    /// Nothing is at work any more: the card goes away.
    pub ended: bool,
    /// Something new needs the user, or the card ends: show it at once.
    pub urgent: bool,
    /// Unix seconds, read before the state, so a later push
    /// never carries an older state.
    pub at: i64,
}

/// How a card delivery went (TS `"sent" | "invalid" | "unavailable"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityPushResult {
    Sent,
    /// Apple no longer knows this token; forget it.
    Invalid,
    /// Could not send now; the caller retries with back-off.
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_json_key_order_matches_typescript() {
        let state = WorkActivityState {
            count: 2,
            waiting: 1,
            rows: vec![
                WorkActivityRow {
                    status: "waiting".to_owned(),
                    title: "Helper".to_owned(),
                    line: String::new(),
                    space_id: "sp1".to_owned(),
                    bot_id: Some("b1".to_owned()),
                    group_id: None,
                },
                WorkActivityRow {
                    status: "working".to_owned(),
                    title: "Pal".to_owned(),
                    line: "writing tests".to_owned(),
                    space_id: "sp1".to_owned(),
                    bot_id: None,
                    group_id: Some("g1".to_owned()),
                },
            ],
        };
        assert_eq!(
            state.to_json_text(),
            r#"{"count":2,"waiting":1,"rows":[{"status":"waiting","title":"Helper","line":"","spaceId":"sp1","botId":"b1"},{"status":"working","title":"Pal","line":"writing tests","spaceId":"sp1","groupId":"g1"}]}"#
        );
        assert_eq!(
            WorkActivityState::default().to_json_text(),
            EMPTY_WORK_ACTIVITY_STATE_JSON
        );
    }
}
