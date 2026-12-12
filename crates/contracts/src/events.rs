//! TS source: ~/projects/rakazo/packages/contracts/src/threads/events.ts
//! Port of `ProductEventType` (46 variants), `ThreadActivityPayload`,
//! `hasThinkingActivityMarker`, and `ProductEvent` with its
//! `thread.meta` thinking-activity refinement.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use validator::{Validate, ValidationError, ValidationErrors};

use crate::ids::Id;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProductEventType {
    #[serde(rename = "thread.message.created")]
    ThreadMessageCreated,
    #[serde(rename = "thread.cleared")]
    ThreadCleared,
    #[serde(rename = "thread.message.updated")]
    ThreadMessageUpdated,
    #[serde(rename = "thread.message.reaction")]
    ThreadMessageReaction,
    #[serde(rename = "thread.progress")]
    ThreadProgress,
    #[serde(rename = "thread.artifact")]
    ThreadArtifact,
    #[serde(rename = "thread.ask")]
    ThreadAsk,
    #[serde(rename = "thread.choice")]
    ThreadChoice,
    #[serde(rename = "thread.meta")]
    ThreadMeta,
    #[serde(rename = "thread.computer")]
    ThreadComputer,
    #[serde(rename = "thread.subagent")]
    ThreadSubagent,
    #[serde(rename = "thread.cloud_agent")]
    ThreadCloudAgent,
    #[serde(rename = "thread.call.ended")]
    ThreadCallEnded,
    #[serde(rename = "run.started")]
    RunStarted,
    #[serde(rename = "run.steering.claimed")]
    RunSteeringClaimed,
    #[serde(rename = "run.checkpointed")]
    RunCheckpointed,
    #[serde(rename = "run.waiting_input")]
    RunWaitingInput,
    #[serde(rename = "run.completed")]
    RunCompleted,
    #[serde(rename = "run.failed")]
    RunFailed,
    #[serde(rename = "run.cancelled")]
    RunCancelled,
    #[serde(rename = "computer.status")]
    ComputerStatus,
    #[serde(rename = "computer.takeover.requested")]
    ComputerTakeoverRequested,
    #[serde(rename = "computer.takeover.granted")]
    ComputerTakeoverGranted,
    #[serde(rename = "computer.takeover.released")]
    ComputerTakeoverReleased,
    #[serde(rename = "computer.command")]
    ComputerCommand,
    #[serde(rename = "memory.revised")]
    MemoryRevised,
    #[serde(rename = "routine.created")]
    RoutineCreated,
    #[serde(rename = "routine.updated")]
    RoutineUpdated,
    #[serde(rename = "routine.fired")]
    RoutineFired,
    #[serde(rename = "skill.teaching.started")]
    SkillTeachingStarted,
    #[serde(rename = "skill.teaching.stopped")]
    SkillTeachingStopped,
    #[serde(rename = "skill.draft.created")]
    SkillDraftCreated,
    #[serde(rename = "skill.saved")]
    SkillSaved,
    #[serde(rename = "effect.recorded")]
    EffectRecorded,
    #[serde(rename = "agent.tool.called")]
    AgentToolCalled,
    #[serde(rename = "agent.tool.completed")]
    AgentToolCompleted,
    #[serde(rename = "effect.reconciled")]
    EffectReconciled,
    #[serde(rename = "usage.recorded")]
    UsageRecorded,
    #[serde(rename = "bot.spawned")]
    BotSpawned,
    #[serde(rename = "bot.updated")]
    BotUpdated,
    #[serde(rename = "bot.archived")]
    BotArchived,
    #[serde(rename = "bot.deleted")]
    BotDeleted,
    #[serde(rename = "group.created")]
    GroupCreated,
    #[serde(rename = "group.updated")]
    GroupUpdated,
    #[serde(rename = "group.handoff")]
    GroupHandoff,
    /// Liveness only: never persisted, never applied to a snapshot, always seq 0.
    #[serde(rename = "heartbeat")]
    Heartbeat,
}

impl ProductEventType {
    pub const ALL: [Self; 46] = [
        Self::ThreadMessageCreated,
        Self::ThreadCleared,
        Self::ThreadMessageUpdated,
        Self::ThreadMessageReaction,
        Self::ThreadProgress,
        Self::ThreadArtifact,
        Self::ThreadAsk,
        Self::ThreadChoice,
        Self::ThreadMeta,
        Self::ThreadComputer,
        Self::ThreadSubagent,
        Self::ThreadCloudAgent,
        Self::ThreadCallEnded,
        Self::RunStarted,
        Self::RunSteeringClaimed,
        Self::RunCheckpointed,
        Self::RunWaitingInput,
        Self::RunCompleted,
        Self::RunFailed,
        Self::RunCancelled,
        Self::ComputerStatus,
        Self::ComputerTakeoverRequested,
        Self::ComputerTakeoverGranted,
        Self::ComputerTakeoverReleased,
        Self::ComputerCommand,
        Self::MemoryRevised,
        Self::RoutineCreated,
        Self::RoutineUpdated,
        Self::RoutineFired,
        Self::SkillTeachingStarted,
        Self::SkillTeachingStopped,
        Self::SkillDraftCreated,
        Self::SkillSaved,
        Self::EffectRecorded,
        Self::AgentToolCalled,
        Self::AgentToolCompleted,
        Self::EffectReconciled,
        Self::UsageRecorded,
        Self::BotSpawned,
        Self::BotUpdated,
        Self::BotArchived,
        Self::BotDeleted,
        Self::GroupCreated,
        Self::GroupUpdated,
        Self::GroupHandoff,
        Self::Heartbeat,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ThreadMessageCreated => "thread.message.created",
            Self::ThreadCleared => "thread.cleared",
            Self::ThreadMessageUpdated => "thread.message.updated",
            Self::ThreadMessageReaction => "thread.message.reaction",
            Self::ThreadProgress => "thread.progress",
            Self::ThreadArtifact => "thread.artifact",
            Self::ThreadAsk => "thread.ask",
            Self::ThreadChoice => "thread.choice",
            Self::ThreadMeta => "thread.meta",
            Self::ThreadComputer => "thread.computer",
            Self::ThreadSubagent => "thread.subagent",
            Self::ThreadCloudAgent => "thread.cloud_agent",
            Self::ThreadCallEnded => "thread.call.ended",
            Self::RunStarted => "run.started",
            Self::RunSteeringClaimed => "run.steering.claimed",
            Self::RunCheckpointed => "run.checkpointed",
            Self::RunWaitingInput => "run.waiting_input",
            Self::RunCompleted => "run.completed",
            Self::RunFailed => "run.failed",
            Self::RunCancelled => "run.cancelled",
            Self::ComputerStatus => "computer.status",
            Self::ComputerTakeoverRequested => "computer.takeover.requested",
            Self::ComputerTakeoverGranted => "computer.takeover.granted",
            Self::ComputerTakeoverReleased => "computer.takeover.released",
            Self::ComputerCommand => "computer.command",
            Self::MemoryRevised => "memory.revised",
            Self::RoutineCreated => "routine.created",
            Self::RoutineUpdated => "routine.updated",
            Self::RoutineFired => "routine.fired",
            Self::SkillTeachingStarted => "skill.teaching.started",
            Self::SkillTeachingStopped => "skill.teaching.stopped",
            Self::SkillDraftCreated => "skill.draft.created",
            Self::SkillSaved => "skill.saved",
            Self::EffectRecorded => "effect.recorded",
            Self::AgentToolCalled => "agent.tool.called",
            Self::AgentToolCompleted => "agent.tool.completed",
            Self::EffectReconciled => "effect.reconciled",
            Self::UsageRecorded => "usage.recorded",
            Self::BotSpawned => "bot.spawned",
            Self::BotUpdated => "bot.updated",
            Self::BotArchived => "bot.archived",
            Self::BotDeleted => "bot.deleted",
            Self::GroupCreated => "group.created",
            Self::GroupUpdated => "group.updated",
            Self::GroupHandoff => "group.handoff",
            Self::Heartbeat => "heartbeat",
        }
    }
}

/// Coarse live run state. Never accepts provider reasoning content or partial messages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadActivityPayload {
    pub activity: ThreadActivity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadActivity {
    pub thinking: bool,
}

/// Distinguish this live lifecycle subtype from unrelated thread metadata.
pub fn has_thinking_activity_marker(payload: &Map<String, Value>) -> bool {
    matches!(payload.get("activity"), Some(Value::Object(activity)) if activity.contains_key("thinking"))
}

/// One product event on a thread stream (Zod: `ProductEventSchema`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProductEvent {
    pub id: Id,
    pub space_id: Id,
    pub thread_id: Id,
    pub bot_id: Id,
    /// Non-negative integer sequence; heartbeats are always seq 0.
    pub seq: u64,
    #[serde(rename = "type")]
    pub event_type: ProductEventType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Id>,
    pub created_at: String,
    pub payload: Map<String, Value>,
}

impl Validate for ProductEvent {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        errors.merge_self("id", self.id.validate());
        errors.merge_self("spaceId", self.space_id.validate());
        errors.merge_self("threadId", self.thread_id.validate());
        errors.merge_self("botId", self.bot_id.validate());
        if let Some(run_id) = &self.run_id {
            errors.merge_self("runId", run_id.validate());
        }
        // superRefine: a thread.meta thinking-activity payload must belong
        // to a run and match the strict ThreadActivityPayload shape.
        if self.event_type == ProductEventType::ThreadMeta
            && has_thinking_activity_marker(&self.payload)
        {
            let payload_ok = self.run_id.is_some()
                && serde_json::from_value::<ThreadActivityPayload>(Value::Object(
                    self.payload.clone(),
                ))
                .is_ok();
            if !payload_ok {
                let mut error = ValidationError::new("custom");
                error.message = Some("Invalid run activity".into());
                errors.add("payload", error);
            }
        }
        if errors.errors().is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::*;

    fn sample_event(event_type: ProductEventType, run_id: Option<&str>) -> ProductEvent {
        ProductEvent {
            id: Id::new("evt_1").unwrap(),
            space_id: Id::new("space_1").unwrap(),
            thread_id: Id::new("thread_1").unwrap(),
            bot_id: Id::new("bot_1").unwrap(),
            seq: 7,
            event_type,
            run_id: run_id.map(|value| Id::new(value).unwrap()),
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            payload: Map::new(),
        }
    }

    #[test]
    fn product_event_type_count_matches_ts_source() {
        assert_eq!(ProductEventType::ALL.len(), 46);
        let wires: HashSet<&str> = ProductEventType::ALL.iter().map(|t| t.as_str()).collect();
        assert_eq!(wires.len(), 46, "wire values must be unique");
        for expected in [
            "thread.message.created",
            "thread.cleared",
            "thread.message.updated",
            "thread.message.reaction",
            "thread.progress",
            "thread.artifact",
            "thread.ask",
            "thread.choice",
            "thread.meta",
            "thread.computer",
            "thread.subagent",
            "thread.cloud_agent",
            "thread.call.ended",
            "run.started",
            "run.steering.claimed",
            "run.checkpointed",
            "run.waiting_input",
            "run.completed",
            "run.failed",
            "run.cancelled",
            "computer.status",
            "computer.takeover.requested",
            "computer.takeover.granted",
            "computer.takeover.released",
            "computer.command",
            "memory.revised",
            "routine.created",
            "routine.updated",
            "routine.fired",
            "skill.teaching.started",
            "skill.teaching.stopped",
            "skill.draft.created",
            "skill.saved",
            "effect.recorded",
            "agent.tool.called",
            "agent.tool.completed",
            "effect.reconciled",
            "usage.recorded",
            "bot.spawned",
            "bot.updated",
            "bot.archived",
            "bot.deleted",
            "group.created",
            "group.updated",
            "group.handoff",
            "heartbeat",
        ] {
            assert!(wires.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn product_event_type_serde_round_trips_every_variant() {
        for value in ProductEventType::ALL {
            let json = serde_json::to_string(&value).unwrap();
            assert_eq!(json, serde_json::to_string(value.as_str()).unwrap());
            assert_eq!(
                serde_json::from_str::<ProductEventType>(&json).unwrap(),
                value
            );
        }
        assert!(serde_json::from_str::<ProductEventType>("\"thread.unknown\"").is_err());
    }

    #[test]
    fn product_event_round_trips_with_and_without_run_id() {
        let mut event = sample_event(ProductEventType::RunStarted, Some("run_1"));
        event.payload = json!({ "text": "hi" }).as_object().unwrap().clone();
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"run.started\""), "{json}");
        assert!(json.contains("\"spaceId\":\"space_1\""), "{json}");
        assert!(json.contains("\"runId\":\"run_1\""), "{json}");
        assert_eq!(serde_json::from_str::<ProductEvent>(&json).unwrap(), event);
        assert!(event.validate().is_ok());

        let mut no_run = sample_event(ProductEventType::Heartbeat, None);
        no_run.seq = 0;
        let json = serde_json::to_string(&no_run).unwrap();
        assert!(!json.contains("runId"), "{json}");
        assert_eq!(serde_json::from_str::<ProductEvent>(&json).unwrap(), no_run);
        assert!(no_run.validate().is_ok());
    }

    #[test]
    fn product_event_rejects_negative_seq() {
        let json = r#"{"id":"e1","spaceId":"s1","threadId":"t1","botId":"b1","seq":-1,"type":"heartbeat","createdAt":"2026-01-01T00:00:00Z","payload":{}}"#;
        assert!(serde_json::from_str::<ProductEvent>(json).is_err());
    }

    #[test]
    fn thinking_marker_detection_matches_ts() {
        let with_marker = json!({ "activity": { "thinking": true } })
            .as_object()
            .unwrap()
            .clone();
        assert!(has_thinking_activity_marker(&with_marker));
        let null_thinking = json!({ "activity": { "thinking": null } })
            .as_object()
            .unwrap()
            .clone();
        assert!(has_thinking_activity_marker(&null_thinking));
        for payload in [
            json!({}).as_object().unwrap().clone(),
            json!({ "activity": null }).as_object().unwrap().clone(),
            json!({ "activity": {} }).as_object().unwrap().clone(),
            json!({ "activity": "thinking" })
                .as_object()
                .unwrap()
                .clone(),
        ] {
            assert!(!has_thinking_activity_marker(&payload));
        }
    }

    #[test]
    fn thread_meta_thinking_activity_requires_run_and_strict_payload() {
        // Marker present, no runId: invalid (TS superRefine).
        let mut event = sample_event(ProductEventType::ThreadMeta, None);
        event.payload = json!({ "activity": { "thinking": true } })
            .as_object()
            .unwrap()
            .clone();
        assert!(event.validate().is_err());

        // Marker present with runId and strict-valid payload: valid.
        let mut ok = sample_event(ProductEventType::ThreadMeta, Some("run_1"));
        ok.payload = event.payload.clone();
        assert!(ok.validate().is_ok());

        // Marker present with runId but non-boolean thinking: invalid.
        let mut bad_thinking = sample_event(ProductEventType::ThreadMeta, Some("run_1"));
        bad_thinking.payload = json!({ "activity": { "thinking": "yes" } })
            .as_object()
            .unwrap()
            .clone();
        assert!(bad_thinking.validate().is_err());

        // Marker present with runId but extra strict keys: invalid.
        let mut extra = sample_event(ProductEventType::ThreadMeta, Some("run_1"));
        extra.payload = json!({ "activity": { "thinking": true, "detail": "x" } })
            .as_object()
            .unwrap()
            .clone();
        assert!(extra.validate().is_err());
        let mut extra_top = sample_event(ProductEventType::ThreadMeta, Some("run_1"));
        extra_top.payload = json!({ "activity": { "thinking": true }, "other": 1 })
            .as_object()
            .unwrap()
            .clone();
        assert!(extra_top.validate().is_err());

        // No marker: unrelated thread.meta metadata needs no runId.
        let mut unrelated = sample_event(ProductEventType::ThreadMeta, None);
        unrelated.payload = json!({ "title": "Renamed" }).as_object().unwrap().clone();
        assert!(unrelated.validate().is_ok());

        // Marker on a non-thread.meta event: refinement does not apply.
        let mut other = sample_event(ProductEventType::ThreadProgress, None);
        other.payload = json!({ "activity": { "thinking": true } })
            .as_object()
            .unwrap()
            .clone();
        assert!(other.validate().is_ok());
    }

    /// B6 (qa-comparison): the subagent card event and the group handoff
    /// event are first-class product events with their TS wire names
    /// (`thread.subagent`, `group.handoff` in threads/events.ts).
    #[test]
    fn thread_subagent_and_group_handoff_events_round_trip() {
        let mut subagent = sample_event(ProductEventType::ThreadSubagent, Some("run_1"));
        subagent.payload = json!({
            "agentId": "agent_1",
            "name": "helper",
            "task": "research venues",
            "status": "running"
        })
        .as_object()
        .unwrap()
        .clone();
        let json = serde_json::to_string(&subagent).unwrap();
        assert!(json.contains("\"type\":\"thread.subagent\""), "{json}");
        assert_eq!(
            serde_json::from_str::<ProductEvent>(&json).unwrap(),
            subagent
        );
        assert!(subagent.validate().is_ok());

        let mut handoff = sample_event(ProductEventType::GroupHandoff, Some("run_1"));
        handoff.payload = json!({ "targetBotId": "bot_2", "message": "over to you" })
            .as_object()
            .unwrap()
            .clone();
        let json = serde_json::to_string(&handoff).unwrap();
        assert!(json.contains("\"type\":\"group.handoff\""), "{json}");
        assert_eq!(
            serde_json::from_str::<ProductEvent>(&json).unwrap(),
            handoff
        );
        assert!(handoff.validate().is_ok());
    }
}
