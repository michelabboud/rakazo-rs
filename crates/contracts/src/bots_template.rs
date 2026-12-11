//! TS source: ~/projects/rakazo/packages/contracts/src/bots/bot-template.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.

use crate::bots::{
    BOT_DESCRIPTION_MAX_LENGTH, BOT_INSTRUCTIONS_MAX_LENGTH, BOT_NAME_MAX_LENGTH, Bot,
};
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// TS `hasNoNulByte` (ids.ts): Postgres stores no NUL byte in text.
pub fn has_no_nul_byte(value: &str) -> bool {
    !value.contains('\u{0}')
}

/// validator custom fn: no NUL byte.
pub fn validate_no_nul(value: &str) -> Result<(), ValidationError> {
    if has_no_nul_byte(value) {
        Ok(())
    } else {
        Err(ValidationError::new("nul_byte"))
    }
}

/// TS template slug: `^[a-z0-9]+(?:-[a-z0-9]+)*$`, max 64.
pub fn validate_slug(value: &str) -> Result<(), ValidationError> {
    let ok = !value.is_empty()
        && value.chars().count() <= 64
        && value.split('-').all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        });
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("slug"))
    }
}

/// TS template skill name: `^[A-Za-z][\w-]*(?: [A-Za-z][\w-]*){0,5}$`, max 64.
pub fn validate_template_skill_name(value: &str) -> Result<(), ValidationError> {
    let words: Vec<&str> = value.split(' ').collect();
    let ok = value.chars().count() <= 64
        && words.len() <= 6
        && words.iter().all(|w| {
            let mut cs = w.chars();
            matches!(cs.next(), Some(c) if c.is_ascii_alphabetic())
                && cs.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        });
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("template_skill_name"))
    }
}

/// TS `BotTemplateSchema` skill entry (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct BotTemplateSkill {
    /// Words a routine can mention as `@Name`.
    #[validate(custom(function = "validate_template_skill_name"))]
    pub name: String,
    #[validate(length(min = 1, max = 2000))]
    pub description: String,
    #[validate(length(min = 1, max = 20000))]
    pub body: String,
}

/// TS `BotTemplateSchema` routine entry (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct BotTemplateRoutine {
    #[validate(length(min = 1, max = 80))]
    pub name: String,
    #[validate(length(min = 1, max = 4000))]
    pub prompt: String,
    #[validate(length(min = 1, max = 5))]
    pub crons: Vec<String>,
}

/// A reviewed, ready-made bot template. No field for keys, memory, history, models or servers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct BotTemplate {
    #[validate(custom(function = "validate_slug"))]
    pub id: String,
    /// Bumped on any content change.
    #[validate(range(min = 1))]
    pub version: i64,
    #[validate(length(min = 1, max = 80))]
    pub name: String,
    /// One line.
    #[validate(length(min = 1, max = 120))]
    pub summary: String,
    /// Markdown example of what the bot sends. Built-in only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 2000))]
    pub sample: Option<String>,
    #[validate(length(max = 4000))]
    pub description: String,
    #[validate(length(min = 1, max = 20000))]
    pub instructions: String,
    #[validate(length(max = 5))]
    pub skills: Vec<BotTemplateSkill>,
    #[validate(length(max = 5))]
    pub routines: Vec<BotTemplateRoutine>,
    /// Connection catalog slugs.
    #[validate(length(max = 6))]
    pub apps: Vec<String>,
}

/// TS `BotTemplateListingSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotTemplateListing {
    #[serde(flatten)]
    pub template: BotTemplate,
    /// The bot an earlier create made, while it exists. Nullable, not optional.
    pub bot_id: Option<String>,
    /// Shared by someone on this server and approved by its admins, rather than built in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub community: Option<bool>,
}

/// TS `CreateBotFromTemplateInput` (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct CreateBotFromTemplateInput {
    #[validate(custom(function = "validate_slug"))]
    pub template_id: String,
    /// The version the user saw.
    #[validate(range(min = 1))]
    pub version: i64,
    /// The bot's name as the preview showed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 80))]
    pub name: Option<String>,
}

/// TS `CreateBotFromTemplateOutput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateBotFromTemplateOutput {
    pub bot: Bot,
    /// False when the template's bot already existed and was returned instead.
    pub created: bool,
}

/// TS `BotTemplateContentSchema` (template without id and version).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct BotTemplateContent {
    #[validate(length(min = 1, max = 80))]
    pub name: String,
    #[validate(length(min = 1, max = 120))]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 2000))]
    pub sample: Option<String>,
    #[validate(length(max = 4000))]
    pub description: String,
    #[validate(length(min = 1, max = 20000))]
    pub instructions: String,
    #[validate(length(max = 5))]
    pub skills: Vec<BotTemplateSkill>,
    #[validate(length(max = 5))]
    pub routines: Vec<BotTemplateRoutine>,
    #[validate(length(max = 6))]
    pub apps: Vec<String>,
}

impl From<&BotTemplate> for BotTemplateContent {
    fn from(t: &BotTemplate) -> Self {
        BotTemplateContent {
            name: t.name.clone(),
            summary: t.summary.clone(),
            sample: t.sample.clone(),
            description: t.description.clone(),
            instructions: t.instructions.clone(),
            skills: t.skills.clone(),
            routines: t.routines.clone(),
            apps: t.apps.clone(),
        }
    }
}

/// A community template's id prefix: one listing per shared bot.
pub const SHARED_BOT_TEMPLATE_PREFIX: &str = "shared-";
/// Import key prefix for a template's bot; agent imports cannot use them.
pub const BOT_TEMPLATE_IMPORT_KEY_PREFIX: &str = "template:";
/// Sent as the error's `data.reason` when the template changed after it was shown.
pub const BOT_TEMPLATE_CHANGED: &str = "template_changed";

/// TS `BotTemplateShareStatusSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum BotTemplateShareStatus {
    #[default]
    Pending,
    Approved,
    Rejected,
}


/// TS `BotTemplateShareSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotTemplateShare {
    pub id: String,
    pub status: BotTemplateShareStatus,
    /// Why an admin turned it down.
    pub reason: Option<String>,
    pub template: BotTemplateContent,
    pub created_at: String,
}

/// TS `BotTemplateSharingSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotTemplateSharing {
    /// Identifies what the bot shares now.
    pub fingerprint: String,
    pub latest: Option<BotTemplateShare>,
    pub listed: bool,
}

/// TS `ShareBotTemplateInput` (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ShareBotTemplateInput {
    pub bot_id: String,
    /// The `fingerprint` read when the owner opened sharing.
    pub fingerprint: String,
    /// The owner writes the listing's summary; the rest is read from the bot.
    #[validate(length(min = 1, max = 120), custom(function = "validate_no_nul"))]
    pub summary: String,
}

/// TS `ReviewBotTemplateShareInput` discriminated union on `decision` (strict objects).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "decision",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ReviewBotTemplateShareInput {
    Approve {
        id: String,
    },
    Reject {
        id: String,
        #[serde(deserialize_with = "de_reason")]
        reason: String,
    },
}

fn de_reason<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(d).map_err(|e| serde::de::Error::custom(format!("{e}")))?;
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 1000 || !has_no_nul_byte(trimmed) {
        return Err(serde::de::Error::custom("review reason invalid"));
    }
    Ok(s)
}

/// TS `isBotTemplateChanged` on an error value's `data.reason`.
pub fn is_bot_template_changed(error: &serde_json::Value) -> bool {
    error
        .get("data")
        .and_then(|d| d.get("reason"))
        .and_then(|r| r.as_str())
        == Some(BOT_TEMPLATE_CHANGED)
}

// Re-exported length constants keep validator bounds next to their TS source names.
pub const TEMPLATE_NAME_MAX: usize = BOT_NAME_MAX_LENGTH;
pub const TEMPLATE_DESCRIPTION_MAX: usize = BOT_DESCRIPTION_MAX_LENGTH;
pub const TEMPLATE_INSTRUCTIONS_MAX: usize = BOT_INSTRUCTIONS_MAX_LENGTH;

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    #[test]
    fn slug_and_review_union() {
        assert!(validate_slug("my-template-1").is_ok());
        assert!(validate_slug("-bad").is_err());
        assert!(validate_slug("Bad").is_err());
        let approve: ReviewBotTemplateShareInput =
            serde_json::from_value(serde_json::json!({"id":"x","decision":"approve"})).unwrap();
        assert!(matches!(
            approve,
            ReviewBotTemplateShareInput::Approve { .. }
        ));
        let input = ShareBotTemplateInput {
            bot_id: "b1".into(),
            fingerprint: "f".into(),
            summary: "s".into(),
        };
        assert!(input.validate().is_ok());
    }
}
