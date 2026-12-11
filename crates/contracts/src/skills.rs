//! TS source: packages/contracts/src/skills/agent-skills.ts (AgentSkill, catalog, create/update),
//! packages/contracts/src/skills/taught-skills.ts (TaughtSkill, playbook, recording),
//! packages/contracts/src/skills/skills-rpc.ts (skills/agentSkills/availability RPC shapes).
//! `SpaceAvailability` mirrors packages/contracts/src/account/space-availability.ts
//! (defined in account.rs; duplicated shape here to keep modules independent).

use serde::{Deserialize, Serialize};

use crate::ids::Id;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceAvailability {
    pub all_spaces: bool,
    pub space_ids: Vec<Id>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSkillSource {
    User,
    Builtin,
    Plugin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AvailabilityKind {
    Skill,
    McpServer,
    Install,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountItem {
    pub kind: AvailabilityKind,
    pub id: Id,
    pub name: String,
    pub availability: SpaceAvailability,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkill {
    pub id: Id,
    pub name: String,
    pub description: String,
    pub content: String,
    pub source: AgentSkillSource,
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<SpaceAvailability>,
    pub created_at: String,
    pub updated_at: String,
}

/// Catalog entry: AgentSkill without content/createdAt/updatedAt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkillCatalogEntry {
    pub id: Id,
    pub name: String,
    pub description: String,
    pub source: AgentSkillSource,
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<SpaceAvailability>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAgentSkillInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<bool>,
}

pub const MAX_SKILL_FILE_PATH_LENGTH: usize = 240;
pub const MAX_SKILL_FILE_BYTES: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSkillFileInput {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAgentSkillInput {
    pub skill_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Add or replace one reference file; kept separate from document edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<AgentSkillFileInput>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaughtSkillStatus {
    Recording,
    Drafting,
    Draft,
    Saved,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillPlaybook {
    pub when_to_use: String,
    pub inputs: Vec<String>,
    pub steps: Vec<String>,
    pub how_to_check: String,
    pub what_to_return: String,
    pub approval_boundaries: String,
    pub failure_handling: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeachRecordingEventKind {
    Pointer,
    Key,
    Clipboard,
    Snapshot,
    Scroll,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeachRecordingEvent {
    pub at: String,
    pub kind: TeachRecordingEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub button: Option<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub event_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitive: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeachSnapshot {
    pub at: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeachRecording {
    pub events: Vec<TeachRecordingEvent>,
    pub snapshots: Vec<TeachSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_lease_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaughtSkill {
    pub id: Id,
    pub bot_id: Id,
    pub name: String,
    pub goal: String,
    pub status: TaughtSkillStatus,
    pub playbook: SkillPlaybook,
    pub recording: TeachRecording,
    pub started_at: Option<String>,
    pub expires_at: Option<String>,
    pub stopped_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// skills.* / agentSkills.* / availability.* RPC inputs and outputs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BotIdInput {
    #[serde(rename = "botId")]
    pub bot_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillIdInput {
    pub skill_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartTeachingInput {
    pub bot_id: Id,
    pub goal: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppendEventInput {
    pub skill_id: Id,
    pub event: TeachRecordingEvent,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDraftInput {
    pub skill_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub playbook: SkillPlaybook,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveTaughtSkillInput {
    pub skill_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillTestRunInput {
    pub skill_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetAgentSkillInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAvailabilityInput {
    pub kind: AvailabilityKind,
    pub id: Id,
    #[serde(flatten)]
    pub availability: SpaceAvailability,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailabilityItemRef {
    pub kind: AvailabilityKind,
    pub id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChooseForSpaceInput {
    pub space_id: Id,
    pub items: Vec<AvailabilityItemRef>,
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
    fn agent_skill_round_trips() {
        let json = r##"{"id":"s1","name":"Email","description":"d","content":"# Skill","source":"user","readOnly":false,"availability":{"allSpaces":false,"spaceIds":["sp1"]},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z"}"##;
        let skill: AgentSkill = serde_json::from_str(json).unwrap();
        let wire = round_trip(skill);
        assert!(wire.contains(r#""readOnly":false"#), "{wire}");
        assert!(wire.contains(r#""allSpaces":false"#), "{wire}");
    }

    #[test]
    fn taught_skill_and_inputs_round_trip() {
        let json = r##"{"id":"t1","botId":"b1","name":"Teach","goal":"order","status":"draft","playbook":{"whenToUse":"w","inputs":[],"steps":["a"],"howToCheck":"h","whatToReturn":"r","approvalBoundaries":"none","failureHandling":"stop"},"recording":{"events":[{"at":"2026-01-01T00:00:00Z","kind":"pointer","x":1.5,"y":2.0}],"snapshots":[]},"startedAt":null,"expiresAt":null,"stoppedAt":null,"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z"}"##;
        round_trip(serde_json::from_str::<TaughtSkill>(json).unwrap());
        let input: CreateAgentSkillInput =
            serde_json::from_str(r#"{"name":"N","description":"D","body":"B"}"#).unwrap();
        round_trip(input);
        let set: SetAvailabilityInput = serde_json::from_str(
            r#"{"kind":"mcpServer","id":"m1","allSpaces":true,"spaceIds":["s1"]}"#,
        )
        .unwrap();
        let wire = round_trip(set);
        assert!(wire.contains(r#""kind":"mcpServer""#), "{wire}");
    }
}
