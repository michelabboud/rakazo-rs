//! TS source: ~/projects/rakazo/packages/contracts/src/threads/external-conversations.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.

use crate::threads::ThreadMessage;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use validator::{Validate, ValidationError, ValidationErrors};

pub const TEAM_CHAT_RULES_MAX_LENGTH: usize = 4000;

/// TS `AutomatedSenderPolicyModeSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomatedSenderPolicyMode {
    Ignore,
    Rollup,
    Action,
    User,
}

/// validator schema fn: rollup policies require rollupHours (TS superRefine).
pub fn validate_automated_sender_policy_schema(
    p: &AutomatedSenderPolicy,
) -> Result<(), ValidationError> {
    if p.mode == AutomatedSenderPolicyMode::Rollup && p.rollup_hours.is_none() {
        Err(ValidationError::new("Rollup policies require a frequency"))
    } else {
        Ok(())
    }
}

/// TS `AutomatedSenderPolicySchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_automated_sender_policy_schema"))]
pub struct AutomatedSenderPolicy {
    #[validate(length(min = 1, max = 120))]
    pub name: String,
    pub mode: AutomatedSenderPolicyMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 1, max = 720))]
    pub rollup_hours: Option<i64>,
}

/// TS `AutomatedSenderPoliciesSchema`: record of policies, at most 50 entries,
/// keys trimmed length 1..200.
pub type AutomatedSenderPolicies = BTreeMap<String, AutomatedSenderPolicy>;

/// Validates an `AutomatedSenderPolicies` map like the TS schema.
pub fn validate_automated_sender_policies(
    policies: &AutomatedSenderPolicies,
) -> Result<(), ValidationErrors> {
    let mut errors = ValidationErrors::new();
    if policies.len() > 50 {
        errors.add(
            "automated_sender_policies",
            ValidationError::new("At most 50 automated sender policies are allowed"),
        );
        return Err(errors);
    }
    for (key, policy) in policies {
        let trimmed = key.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 200 {
            errors.add(
                "automated_sender_policy_key",
                ValidationError::new("automated_sender_policy_key"),
            );
            return Err(errors);
        }
        policy.validate()?;
    }
    Ok(())
}

/// TS `AutomatedSenderSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct AutomatedSender {
    #[validate(length(min = 1, max = 200))]
    pub id: String,
    #[validate(length(min = 1, max = 120))]
    pub name: String,
}

/// TS `ExternalConversationPolicySchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalConversationPolicy {
    pub team_chat_ambient_enabled: Option<bool>,
    #[serde(deserialize_with = "de_team_chat_rules")]
    pub team_chat_rules: Option<String>,
    pub automated_sender_policies: AutomatedSenderPolicies,
}

fn de_team_chat_rules<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<String>::deserialize(d)?;
    if let Some(s) = &v
        && s.chars().count() > TEAM_CHAT_RULES_MAX_LENGTH {
            return Err(serde::de::Error::custom("teamChatRules too long"));
        }
    Ok(v)
}

impl Validate for ExternalConversationPolicy {
    fn validate(&self) -> Result<(), ValidationErrors> {
        validate_automated_sender_policies(&self.automated_sender_policies)
    }
}

/// TS `UpdateExternalConversationPolicyInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateExternalConversationPolicyInput {
    #[serde(flatten)]
    pub policy: ExternalConversationPolicy,
    pub external_conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_policy: Option<ExternalConversationPolicy>,
    /// Another of the linking member's bots to answer this conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

/// TS `ExternalConversationSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalConversation {
    pub id: String,
    pub space_id: String,
    pub bot_id: String,
    pub provider: String,
    pub display_name: Option<String>,
    pub participant_names: Vec<String>,
    pub team_chat_ambient_enabled: Option<bool>,
    pub team_chat_rules: Option<String>,
    pub automated_sender_policies: AutomatedSenderPolicies,
    pub automated_senders: Vec<AutomatedSender>,
    pub thread_id: String,
    pub preview: String,
    pub unread: bool,
    pub updated_at: String,
}

/// TS `PAGE_WEB_APP_SPACE_PARAM` (artifacts/page-apps.ts).
pub const PAGE_WEB_APP_SPACE_PARAM: &str = "space";

fn encode_uri_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// TS `externalConversationAsksPath`.
pub fn external_conversation_asks_path(external_conversation_id: &str, space_id: &str) -> String {
    format!(
        "/app/c/{}?{PAGE_WEB_APP_SPACE_PARAM}={}",
        encode_uri_component(external_conversation_id),
        encode_uri_component(space_id)
    )
}

/// A team-chat conversation's waiting requests, answered by its linking member.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalConversationAsks {
    pub title: String,
    pub messages: Vec<ThreadMessage>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    #[test]
    fn rollup_requires_hours_and_path_encoding() {
        let mut policy = AutomatedSenderPolicy {
            name: "Noisy".into(),
            mode: AutomatedSenderPolicyMode::Rollup,
            rollup_hours: None,
        };
        assert!(policy.validate().is_err());
        policy.rollup_hours = Some(24);
        assert!(policy.validate().is_ok());
        assert_eq!(
            external_conversation_asks_path("c 1", "s/2"),
            "/app/c/c%201?space=s%2F2"
        );
    }
}
