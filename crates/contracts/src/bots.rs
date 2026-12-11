//! TS source: ~/projects/rakazo/packages/contracts/src/bots/bot.ts
//! TS source: ~/projects/rakazo/packages/contracts/src/bots/agent-secret-name.ts
//! TS source: ~/projects/rakazo/packages/contracts/src/bots/bot-settings-layout.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.
//! Note: TS `.trim()` transforms are not applied on deserialize (length checks
//! still run); synthesis may add trimmed-string deserializers.

use crate::bots_avatar::{BOT_AVATAR_VALUE_MAX_LENGTH, BotAvatarSet, validate_bot_avatar_value};
use crate::bots_builtin::validate_disabled_builtin_tools;
use crate::bots_memory::MemoryScopeSchema;
use crate::threads_message_blocks::BotSettingsValues;
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// TS `AGENT_SECRET_NAME_PATTERN` = `/^[A-Z_][A-Z0-9_]{0,63}$/` (manual check, no regex dep).
pub const AGENT_SECRET_NAME_PATTERN: &str = "^[A-Z_][A-Z0-9_]{0,63}$";

/// Manual equivalent of `AGENT_SECRET_NAME_PATTERN`.
pub fn is_agent_secret_name(value: &str) -> bool {
    let mut chars = value.chars();
    let valid_first = matches!(chars.next(), Some(c) if c.is_ascii_uppercase() || c == '_');
    valid_first
        && value.chars().count() <= 64
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// validator custom fn for agent secret names.
pub fn validate_agent_secret_name(value: &str) -> Result<(), ValidationError> {
    if is_agent_secret_name(value) {
        Ok(())
    } else {
        Err(ValidationError::new("agent_secret_name"))
    }
}

/// TS `ThinkingLevelSchema` (ids.ts; local copy until ids child lands).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

/// The effort a thinking model runs at when nothing chose one.
pub const DEFAULT_THINKING_LEVEL: ThinkingLevel = ThinkingLevel::Medium;

/// TS `ReplyModeSchema` (ids.ts; local copy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum ReplyMode {
    #[default]
    Chat,
    Messages,
}


/// TS `ConversationModeSchema` (ids.ts; local copy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum ConversationMode {
    #[default]
    Shared,
    Private,
}


/// TS `ComputerModeSchema` (computers/computer.ts; local copy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerMode {
    Team,
    Dedicated,
}

/// The spawn key of the bot a new account starts with.
pub const FIRST_BOT_SPAWN_KEY: &str = "onboarding:first";

/// TS `AgentSecretSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct AgentSecret {
    pub id: String,
    #[validate(custom(function = "validate_agent_secret_name"))]
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
}

/// TS `AgentSecretInputSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct AgentSecretInput {
    #[validate(custom(function = "validate_agent_secret_name"))]
    pub name: String,
    #[validate(length(min = 1, max = 16384))]
    pub value: String,
}

/// TS `InstructionVersionSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionVersion {
    pub id: String,
    pub instructions: String,
    pub reason: String,
    pub created_at: String,
}

/// TS `BotSchema.incomingCall` object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotIncomingCall {
    pub call_id: String,
    pub reason: String,
    pub opening: String,
    pub expires_at: String,
}

fn default_true() -> bool {
    true
}

/// TS `BotSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meetings_enabled: Option<bool>,
    pub id: String,
    pub space_id: String,
    /// The member who made the bot; only they can share it as a template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    pub name: String,
    /// Always empty; installed mobile apps still read it.
    pub title: String,
    pub description: String,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_history: Option<Vec<InstructionVersion>>,
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<BotAvatarSet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set_pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_avatar_set: Option<BotAvatarSet>,
    pub notify_on_finish: bool,
    pub pinned: bool,
    pub section_id: Option<String>,
    pub archived_at: Option<String>,
    pub unread: bool,
    /// Hidden from the viewer's chat list until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<Option<String>>,
    pub parent_bot_id: Option<String>,
    pub memory_scope: Option<MemoryScopeSchema>,
    pub thread_id: String,
    pub preview: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_status: Option<String>,
    #[serde(default)]
    pub run_error_id: Option<String>,
    pub computer_mode: ComputerMode,
    pub updated_at: String,
    pub created_at: String,
    pub voice_id: Option<String>,
    pub auto_speak: bool,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    /// The connection the model runs on, when its owner picked one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_credential_id: Option<Option<String>>,
    pub thinking_level: Option<ThinkingLevel>,
    pub team_chat_ambient_enabled: bool,
    pub team_chat_rules: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_space_communication: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_check_ins: Option<bool>,
    #[serde(default = "default_true")]
    pub fleet_management: bool,
    #[serde(default)]
    pub reply_mode: ReplyMode,
    #[serde(default)]
    pub conversation_mode: ConversationMode,
    /// The viewer may switch conversationMode: the bot's creator or a Space owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_change_conversation_mode: Option<bool>,
    #[serde(default)]
    pub disabled_builtin_tools: Vec<String>,
    pub webhook_configured: bool,
    /// Present when created with an idempotency key (e.g. onboarding:first).
    pub spawn_key: Option<String>,
    /// The bot is ringing the user right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incoming_call: Option<Option<BotIncomingCall>>,
}

/// TS `ListedBotSchema` = `BotSchema.omit({instructionHistory})`.
/// Alias sharing `Bot`; `instruction_history` is absent (None) on listed bots.
pub type ListedBot = Bot;

/// TS `IncomingBotCallSchema` (Bot pick + unwrapped incomingCall + optional threadId).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncomingBotCall {
    pub id: String,
    pub space_id: String,
    pub name: String,
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<BotAvatarSet>,
    pub incoming_call: BotIncomingCall,
    /// The chat the bot rings from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
}

/// validator custom fn: botIds distinct (TS `ReorderBotsInput` refine).
pub fn validate_distinct_ids(ids: &[String]) -> Result<(), ValidationError> {
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !seen.insert(id.as_str()) {
            return Err(ValidationError::new("botIds must be distinct"));
        }
    }
    Ok(())
}

/// TS `ReorderBotsInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ReorderBotsInput {
    #[validate(length(min = 1), custom(function = "validate_distinct_ids"))]
    pub bot_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_bot_ids: Option<Vec<String>>,
}

pub const BOT_SECTION_NAME_MAX_LENGTH: usize = 60;

/// validator custom fn for TS `BotSectionName` (trimmed, min 1, max 60).
pub fn validate_bot_section_name(value: &str) -> Result<(), ValidationError> {
    let trimmed = value.trim();
    if !trimmed.is_empty() && trimmed.chars().count() <= BOT_SECTION_NAME_MAX_LENGTH {
        Ok(())
    } else {
        Err(ValidationError::new("bot_section_name"))
    }
}

/// TS `BotSectionSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotSection {
    pub id: String,
    pub name: String,
    pub position: i64,
    pub created_at: String,
    pub updated_at: String,
}

pub const BOT_NAME_MAX_LENGTH: usize = 80;
pub const BOT_DESCRIPTION_MAX_LENGTH: usize = 4000;
pub const BOT_INSTRUCTIONS_MAX_LENGTH: usize = 20000;

/// validator custom fn: reserved create id `^c[a-z0-9]{24}$`.
pub fn validate_reserved_bot_id(value: &str) -> Result<(), ValidationError> {
    let ok = value.len() == 25
        && value.starts_with('c')
        && value[1..]
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("reserved_bot_id"))
    }
}

/// TS `CreateBotInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct CreateBotInput {
    /// Optional reserved identity so a creation preview uses the final bot seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_reserved_bot_id"))]
    pub id: Option<String>,
    #[validate(length(min = 1, max = 80))]
    pub name: String,
    #[serde(default)]
    #[validate(length(max = 4000))]
    pub description: String,
    #[serde(default)]
    #[validate(length(max = 20000))]
    pub instructions: String,
    #[serde(default = "default_true")]
    pub notify_on_finish: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_check_ins: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_management: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_bot_avatar_value"))]
    pub color: Option<String>,
    /// Ignored: a new bot takes its owner's set. Older apps still send one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<BotAvatarSet>,
    /// Organic body family (0-9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0, max = 9))]
    pub avatar_family: Option<i64>,
    /// Unset follows the deployment's default computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_mode: Option<ComputerMode>,
    /// Idempotency key within a space (unique with spaceId).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 120))]
    pub spawn_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_mode: Option<ConversationMode>,
}

impl Default for CreateBotInput {
    fn default() -> Self {
        CreateBotInput {
            id: None,
            name: String::new(),
            description: String::new(),
            instructions: String::new(),
            notify_on_finish: true,
            daily_check_ins: None,
            fleet_management: None,
            color: None,
            avatar_set: None,
            avatar_family: None,
            computer_mode: None,
            spawn_key: None,
            conversation_mode: None,
        }
    }
}

/// Schema-level TS `UpdateBotInput.superRefine`: model pair + credential rule.
pub fn validate_update_model_pair(input: &UpdateBotInput) -> Result<(), ValidationError> {
    let err = || ValidationError::new("model_pair");
    let provider_provided = input.model_provider.is_some();
    let model_provided = input.model_id.is_some();
    let credential_set = matches!(input.model_credential_id, Some(Some(_)));
    let provider_set = matches!(&input.model_provider, Some(Some(s)) if !s.trim().is_empty());
    if credential_set && !provider_set {
        return Err(err());
    }
    // voiceId max 120 when set (TS field bound).
    if let Some(Some(v)) = &input.voice_id
        && v.chars().count() > 120 {
            return Err(ValidationError::new("voiceId"));
        }
    if !provider_provided && !model_provided {
        return Ok(());
    }
    if provider_provided != model_provided {
        return Err(err());
    }
    let both_null =
        matches!(input.model_provider, Some(None)) && matches!(input.model_id, Some(None));
    let both_set = provider_set && matches!(&input.model_id, Some(Some(s)) if !s.trim().is_empty());
    if both_null || both_set {
        Ok(())
    } else {
        Err(err())
    }
}

/// TS `UpdateBotInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_update_model_pair"))]
pub struct UpdateBotInput {
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 80))]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 4000))]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 20000))]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 20000))]
    pub expected_instructions: Option<String>,
    /// Ignored; installed mobile apps may still send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_update_instructions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_finish: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_bot_avatar_value"))]
    pub color: Option<String>,
    /// The exact stored value the avatar editor opened, including older encodings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 200000))]
    pub expected_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_avatar_set: Option<BotAvatarSet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_default_avatar_set: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<BotAvatarSet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_scope: Option<Option<MemoryScopeSchema>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_speak: Option<bool>,
    /// Nullable-optional; trimmed length 1..80 checked in `validate_update_model_pair`
    /// for emptiness and by the pair rule (see bots.rs note).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<Option<String>>,
    /// The connection to run the model on; a model change without it clears the pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_credential_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<Option<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_chat_ambient_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 4000))]
    pub team_chat_rules: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_space_communication: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_check_ins: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_management: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_mode: Option<ReplyMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_mode: Option<ConversationMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_disabled_builtin_tools"))]
    pub disabled_builtin_tools: Option<Vec<String>>,
    /// Replace the disabled tools only while this set still holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_disabled_builtin_tools"))]
    pub expected_disabled_builtin_tools: Option<Vec<String>>,
    /// Write only while these settings still hold, as an undo does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_settings: Option<BotSettingsValues>,
}

/// Shared section membership and order (TS `BOT_SETTINGS_SECTIONS`).
pub const BOT_SETTINGS_OPEN_WORK: [&str; 1] = ["scratchpad"];
pub const BOT_SETTINGS_MEMORY: [&str; 1] = ["knowledge"];
pub const BOT_SETTINGS_ADVANCED: [&str; 17] = [
    "model",
    "thinking",
    "computer",
    "memoryScope",
    "readAloud",
    "voice",
    "dailyCheckIns",
    "crossSpaceCommunication",
    "fleetManagement",
    "replyMode",
    "instructions",
    "description",
    "disabledTools",
    "credentials",
    "skills",
    "export",
    "clear",
];
/// TS `BOT_COMPUTER_MODES`.
pub const BOT_COMPUTER_MODES: [&str; 2] = ["team", "dedicated"];
pub const BOT_AVATAR_VALUE_MAX: usize = BOT_AVATAR_VALUE_MAX_LENGTH;

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    fn create_with(name: String, instructions: String) -> CreateBotInput {
        CreateBotInput {
            name,
            instructions,
            ..Default::default()
        }
    }

    #[test]
    fn bot_name_max_80() {
        assert!(
            create_with("a".repeat(80), String::new())
                .validate()
                .is_ok()
        );
        assert!(
            create_with("a".repeat(81), String::new())
                .validate()
                .is_err()
        );
        assert!(
            create_with(String::new(), String::new())
                .validate()
                .is_err()
        );
    }

    #[test]
    fn bot_instructions_max_20000() {
        assert!(
            create_with("ok".into(), "a".repeat(20000))
                .validate()
                .is_ok()
        );
        assert!(
            create_with("ok".into(), "a".repeat(20001))
                .validate()
                .is_err()
        );
    }

    #[test]
    fn update_model_pair_rules() {
        let base = |p: Option<Option<String>>, m: Option<Option<String>>| UpdateBotInput {
            bot_id: "b1".into(),
            name: None,
            description: None,
            instructions: None,
            expected_instructions: None,
            self_update_instructions: None,
            notify_on_finish: None,
            color: None,
            expected_color: None,
            expected_avatar_set: None,
            follow_default_avatar_set: None,
            avatar_set: None,
            pinned: None,
            memory_scope: None,
            section_id: None,
            voice_id: None,
            auto_speak: None,
            model_provider: p,
            model_id: m,
            model_credential_id: None,
            thinking_level: None,
            team_chat_ambient_enabled: None,
            team_chat_rules: None,
            cross_space_communication: None,
            daily_check_ins: None,
            fleet_management: None,
            reply_mode: None,
            conversation_mode: None,
            disabled_builtin_tools: None,
            expected_disabled_builtin_tools: None,
            expected_settings: None,
        };
        let some = |s: &str| Some(Some(s.to_string()));
        assert!(base(None, None).validate().is_ok());
        assert!(base(some("openai"), some("gpt-5")).validate().is_ok());
        assert!(base(Some(None), Some(None)).validate().is_ok());
        assert!(base(some("openai"), None).validate().is_err());
        assert!(base(some("openai"), Some(None)).validate().is_err());
        assert!(base(None, some("gpt-5")).validate().is_err());
    }

    #[test]
    fn agent_secret_name_pattern() {
        assert!(is_agent_secret_name("OPENAI_KEY"));
        assert!(!is_agent_secret_name("openai_key"));
        assert!(!is_agent_secret_name("1KEY"));
        assert_eq!(BOT_NAME_MAX_LENGTH, 80);
        assert_eq!(BOT_INSTRUCTIONS_MAX_LENGTH, 20000);
    }
}
