//! TS source: ~/projects/rakazo/packages/contracts/src/threads/events.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.

use serde::{Deserialize, Serialize};
use validator::ValidationError;

/// TS `ProductEventType` (46 values, TS order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    pub const ALL: [ProductEventType; 46] = [
        ProductEventType::ThreadMessageCreated,
        ProductEventType::ThreadCleared,
        ProductEventType::ThreadMessageUpdated,
        ProductEventType::ThreadMessageReaction,
        ProductEventType::ThreadProgress,
        ProductEventType::ThreadArtifact,
        ProductEventType::ThreadAsk,
        ProductEventType::ThreadChoice,
        ProductEventType::ThreadMeta,
        ProductEventType::ThreadComputer,
        ProductEventType::ThreadSubagent,
        ProductEventType::ThreadCloudAgent,
        ProductEventType::ThreadCallEnded,
        ProductEventType::RunStarted,
        ProductEventType::RunSteeringClaimed,
        ProductEventType::RunCheckpointed,
        ProductEventType::RunWaitingInput,
        ProductEventType::RunCompleted,
        ProductEventType::RunFailed,
        ProductEventType::RunCancelled,
        ProductEventType::ComputerStatus,
        ProductEventType::ComputerTakeoverRequested,
        ProductEventType::ComputerTakeoverGranted,
        ProductEventType::ComputerTakeoverReleased,
        ProductEventType::ComputerCommand,
        ProductEventType::MemoryRevised,
        ProductEventType::RoutineCreated,
        ProductEventType::RoutineUpdated,
        ProductEventType::RoutineFired,
        ProductEventType::SkillTeachingStarted,
        ProductEventType::SkillTeachingStopped,
        ProductEventType::SkillDraftCreated,
        ProductEventType::SkillSaved,
        ProductEventType::EffectRecorded,
        ProductEventType::AgentToolCalled,
        ProductEventType::AgentToolCompleted,
        ProductEventType::EffectReconciled,
        ProductEventType::UsageRecorded,
        ProductEventType::BotSpawned,
        ProductEventType::BotUpdated,
        ProductEventType::BotArchived,
        ProductEventType::BotDeleted,
        ProductEventType::GroupCreated,
        ProductEventType::GroupUpdated,
        ProductEventType::GroupHandoff,
        ProductEventType::Heartbeat,
    ];

    pub fn as_str(&self) -> &'static str {
        // Serializing the unit variant yields its exact wire string.
        match self {
            ProductEventType::ThreadMessageCreated => "thread.message.created",
            ProductEventType::ThreadCleared => "thread.cleared",
            ProductEventType::ThreadMessageUpdated => "thread.message.updated",
            ProductEventType::ThreadMessageReaction => "thread.message.reaction",
            ProductEventType::ThreadProgress => "thread.progress",
            ProductEventType::ThreadArtifact => "thread.artifact",
            ProductEventType::ThreadAsk => "thread.ask",
            ProductEventType::ThreadChoice => "thread.choice",
            ProductEventType::ThreadMeta => "thread.meta",
            ProductEventType::ThreadComputer => "thread.computer",
            ProductEventType::ThreadSubagent => "thread.subagent",
            ProductEventType::ThreadCloudAgent => "thread.cloud_agent",
            ProductEventType::ThreadCallEnded => "thread.call.ended",
            ProductEventType::RunStarted => "run.started",
            ProductEventType::RunSteeringClaimed => "run.steering.claimed",
            ProductEventType::RunCheckpointed => "run.checkpointed",
            ProductEventType::RunWaitingInput => "run.waiting_input",
            ProductEventType::RunCompleted => "run.completed",
            ProductEventType::RunFailed => "run.failed",
            ProductEventType::RunCancelled => "run.cancelled",
            ProductEventType::ComputerStatus => "computer.status",
            ProductEventType::ComputerTakeoverRequested => "computer.takeover.requested",
            ProductEventType::ComputerTakeoverGranted => "computer.takeover.granted",
            ProductEventType::ComputerTakeoverReleased => "computer.takeover.released",
            ProductEventType::ComputerCommand => "computer.command",
            ProductEventType::MemoryRevised => "memory.revised",
            ProductEventType::RoutineCreated => "routine.created",
            ProductEventType::RoutineUpdated => "routine.updated",
            ProductEventType::RoutineFired => "routine.fired",
            ProductEventType::SkillTeachingStarted => "skill.teaching.started",
            ProductEventType::SkillTeachingStopped => "skill.teaching.stopped",
            ProductEventType::SkillDraftCreated => "skill.draft.created",
            ProductEventType::SkillSaved => "skill.saved",
            ProductEventType::EffectRecorded => "effect.recorded",
            ProductEventType::AgentToolCalled => "agent.tool.called",
            ProductEventType::AgentToolCompleted => "agent.tool.completed",
            ProductEventType::EffectReconciled => "effect.reconciled",
            ProductEventType::UsageRecorded => "usage.recorded",
            ProductEventType::BotSpawned => "bot.spawned",
            ProductEventType::BotUpdated => "bot.updated",
            ProductEventType::BotArchived => "bot.archived",
            ProductEventType::BotDeleted => "bot.deleted",
            ProductEventType::GroupCreated => "group.created",
            ProductEventType::GroupUpdated => "group.updated",
            ProductEventType::GroupHandoff => "group.handoff",
            ProductEventType::Heartbeat => "heartbeat",
        }
    }
}

/// `ThreadActivityPayloadSchema.activity` (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadActivity {
    pub thinking: bool,
}

/// TS `ThreadActivityPayloadSchema` (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadActivityPayload {
    pub activity: ThreadActivity,
}

/// TS `hasThinkingActivityMarker`.
pub fn has_thinking_activity_marker(payload: &serde_json::Value) -> bool {
    payload
        .get("activity")
        .map(|a| a.is_object() && a.get("thinking").is_some())
        .unwrap_or(false)
}

/// Whether the payload exactly matches `ThreadActivityPayloadSchema` (strict keys).
pub fn is_valid_thread_activity_payload(payload: &serde_json::Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    if obj.keys().any(|k| k != "activity") || obj.len() != 1 {
        return false;
    }
    let Some(activity) = obj.get("activity").and_then(|a| a.as_object()) else {
        return false;
    };
    activity.len() == 1
        && activity
            .get("thinking")
            .map(|t| t.is_boolean())
            .unwrap_or(false)
}

/// TS `ProductEventSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProductEvent {
    pub id: String,
    pub space_id: String,
    pub thread_id: String,
    pub bot_id: String,
    pub seq: i64,
    #[serde(rename = "type")]
    pub type_: ProductEventType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub created_at: String,
    pub payload: serde_json::Value,
}

/// TS `ProductEventSchema` superRefine: thinking-activity meta needs a run and valid payload.
pub fn validate_product_event(event: &ProductEvent) -> Result<(), ValidationError> {
    if event.type_ != ProductEventType::ThreadMeta || !has_thinking_activity_marker(&event.payload)
    {
        return Ok(());
    }
    if event.run_id.is_none() || !is_valid_thread_activity_payload(&event.payload) {
        return Err(ValidationError::new("Invalid run activity"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_type_count_and_wire_names() {
        assert_eq!(ProductEventType::ALL.len(), 46);
        assert_eq!(ProductEventType::Heartbeat.as_str(), "heartbeat");
        let v = serde_json::to_string(&ProductEventType::RunWaitingInput).unwrap();
        assert_eq!(v, "\"run.waiting_input\"");
        let payload = serde_json::json!({"activity":{"thinking":true}});
        assert!(has_thinking_activity_marker(&payload));
        assert!(is_valid_thread_activity_payload(&payload));
        assert!(!is_valid_thread_activity_payload(
            &serde_json::json!({"activity":{"thinking":true,"x":1}})
        ));
    }
}
