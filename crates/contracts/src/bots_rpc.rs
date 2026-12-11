//! TS source: ~/projects/rakazo/packages/contracts/src/bots/bots-rpc.ts
//! Ported oRPC procedure inputs/outputs as serde structs; JSON names identical.
//! Cross-domain types (agent import, groups, space memory config, browser
//! egress, vault import) are opaque `serde_json::Value` until those children land.

use crate::bots::{AgentSecret, Bot, ComputerMode, validate_bot_section_name};
use crate::bots_email::parse_bot_email_name;
use crate::bots_memory::{
    MemoryDocument, MemoryScope, MemoryScopeSchema, MemorySuggestionList, ReviewMemoryDecision,
    ReviewMemorySuggestionInput, ScratchpadItem, ScratchpadItemStatus,
};
use crate::bots_secrets::{
    BotSecretMetadata, BotSecretPutInput, SettingsScopeInput, VaultBot, VaultListInput,
    VaultPutInput, VaultRevealInput, VaultRevealed, VaultUse,
};
use crate::bots_template::{
    BotTemplateListing, BotTemplateShare, BotTemplateShareStatus, BotTemplateSharing,
    CreateBotFromTemplateInput, CreateBotFromTemplateOutput, ReviewBotTemplateShareInput,
    ShareBotTemplateInput,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use validator::{Validate, ValidationError};

/// Cross-domain opaque outputs/inputs (see module note).
pub type AgentImportPreviewInput = serde_json::Value;
pub type AgentImportPlan = serde_json::Value;
pub type AgentImportCreateInput = serde_json::Value;
pub type AgentImportManyInput = serde_json::Value;
pub type AgentImportGroupsInput = serde_json::Value;
pub type AgentImportSetupStateInput = serde_json::Value;
pub type AgentImportSetupStateOutput = serde_json::Value;
pub type VaultImportInput = serde_json::Value;
pub type VaultImportResult = serde_json::Value;
pub type SpaceMemoryConfig = serde_json::Value;
pub type MemoryProviderDescriptor = serde_json::Value;
pub type GroupValue = serde_json::Value;
pub type BrowserEgressSettings = serde_json::Value;

/// TS `botId` input (`rpc/inputs.ts`): `{ botId }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotIdInput {
    pub bot_id: String,
}

/// TS `{ ok: true }` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

/// TS `bots.importMany` output item union.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)] // Mirrors the TS union shape; Bot stays unboxed.
pub enum ImportManyResultItem {
    Bot {
        bot: Bot,
    },
    Error {
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<BTreeMap<String, serde_json::Value>>,
    },
}

/// TS `bots.importGroups` output item union (Group is cross-domain opaque).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ImportGroupsResultItem {
    Group {
        group: GroupValue,
    },
    Error {
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<BTreeMap<String, serde_json::Value>>,
    },
}

/// TS `bots.templateShares` input (status defaults to "pending").
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateSharesInput {
    #[serde(default)]
    pub status: BotTemplateShareStatus,
}

/// TS `bots.restoreInstructions` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreInstructionsInput {
    pub bot_id: String,
    pub version_id: String,
    pub expected_instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<bool>,
}

/// TS `bots.setComputer` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetComputerInput {
    pub bot_id: String,
    pub mode: ComputerMode,
}

/// TS `bots.browserEgress` output (`setting` nullable, cross-domain opaque).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserEgressOutput {
    pub available: bool,
    pub setting: Option<BrowserEgressSettings>,
}

fn default_false() -> bool {
    false
}

/// TS `bots.remove` input (`deleteMemories` defaults false).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveBotInput {
    pub bot_id: String,
    #[serde(default = "default_false")]
    pub delete_memories: bool,
}

/// TS `bots.remove` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveBotOutput {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_group_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub already_removed: Option<bool>,
}

/// TS `bots.removePreview` output entry (a group this delete removes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovePreviewEntry {
    pub id: String,
    pub name: String,
}

/// validator custom fn: claimable bot email name (TS `BotEmailNameSchema`).
pub fn validate_claim_email_name(value: &str) -> Result<(), ValidationError> {
    parse_bot_email_name(value).map_err(|_| ValidationError::new("bot_email_name"))?;
    Ok(())
}

/// TS `bots.claimEmailAddress` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ClaimEmailAddressInput {
    pub bot_id: String,
    #[validate(custom(function = "validate_claim_email_name"))]
    pub name: String,
}

/// TS `bots.claimEmailAddress` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimEmailAddressOutput {
    pub address: String,
}

/// TS `bots.rotateWebhookSecret` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateWebhookSecretOutput {
    pub secret: String,
    pub path: String,
    pub webhook_configured: bool,
}

/// TS `bots.ensureWebhookSecret` output (`secret` set only when this call made it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnsureWebhookSecretOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    pub path: String,
    pub webhook_configured: bool,
}

/// TS `bots.revealWebhookSecret` output (`url` when webhooks publish at a public address).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevealWebhookSecretOutput {
    pub secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// validator schema fn: at most one of botId or groupId (TS botSections.create).
pub fn validate_create_bot_section_schema(
    input: &CreateBotSectionInput,
) -> Result<(), ValidationError> {
    if input.bot_id.is_some() && input.group_id.is_some() {
        Err(ValidationError::new(
            "Provide at most one of botId or groupId",
        ))
    } else {
        Ok(())
    }
}

/// TS `botSections.create` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_create_bot_section_schema"))]
pub struct CreateBotSectionInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[validate(custom(function = "validate_bot_section_name"))]
    pub name: String,
}

/// TS `botSections.update` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct UpdateBotSectionInput {
    pub section_id: String,
    #[validate(custom(function = "validate_bot_section_name"))]
    pub name: String,
}

/// TS `botSections.remove` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveBotSectionInput {
    pub section_id: String,
}

/// TS `botSections.remove` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveBotSectionOutput {
    pub id: String,
    pub released_bots: i64,
    pub released_groups: i64,
}

/// TS `memory.list` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryListInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<MemoryScope>,
}

/// TS `memory.budget` / `memory.suggestions` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryBotInput {
    pub bot_id: String,
}

/// TS `memory.update` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct MemoryUpdateInput {
    pub document_id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 1))]
    pub expected_revision: Option<i64>,
}

/// TS `memory.remove` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRemoveInput {
    pub document_id: String,
}

/// TS `memory.exportMarkdown` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryExportInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

/// validator custom fn: memory connection version `^[a-f0-9]{64}$`.
pub fn validate_memory_connection_version(value: &str) -> Result<(), ValidationError> {
    let ok = value.len() == 64
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("memory_connection_version"))
    }
}

fn default_memory_scope() -> MemoryScopeSchema {
    MemoryScopeSchema::Isolated
}

/// TS `memory.connectProvider` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ConnectMemoryProviderInput {
    #[serde(flatten)]
    pub scope: SettingsScopeInput,
    #[validate(length(min = 1))]
    pub provider: String,
    pub settings: BTreeMap<String, String>,
    pub credentials: BTreeMap<String, String>,
    #[serde(default = "default_memory_scope")]
    pub default_memory_scope: MemoryScopeSchema,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_empty: Option<bool>,
}

/// TS `memory.setDefaultScope` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct SetDefaultMemoryScopeInput {
    #[serde(flatten)]
    pub scope: SettingsScopeInput,
    pub default_memory_scope: MemoryScopeSchema,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_memory_connection_version"))]
    pub expected_connection: Option<String>,
}

/// TS `memory.updateProvider` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMemoryProviderInput {
    #[serde(flatten)]
    pub scope: SettingsScopeInput,
    pub settings: BTreeMap<String, String>,
    /// Credentials left out keep the stored ones.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_memory_connection_version"))]
    pub expected_connection: Option<String>,
}

/// TS `memory.disconnectProvider` input (the whole input is optional in TS).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct DisconnectMemoryProviderInput {
    #[serde(flatten)]
    pub scope: SettingsScopeInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_memory_connection_version"))]
    pub expected_connection: Option<String>,
}

/// TS `scratchpad.list` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScratchpadListInput {
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ScratchpadItemStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_done: Option<bool>,
}

/// validator custom fn re-export shim target on `Option<String>` titles is handled
/// by `validate_scratchpad_title` in bots_memory; used via the shim below.
pub fn validate_scratchpad_title_opt(value: &str) -> Result<(), ValidationError> {
    crate::bots_memory::validate_scratchpad_title(value)
}

/// TS `scratchpad.update` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ScratchpadUpdateInput {
    pub item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_scratchpad_title_opt"))]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ScratchpadItemStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 4000))]
    pub notes: Option<String>,
}

/// TS `scratchpad.remove` / `agentSecrets.remove` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveByIdInput {
    pub id: String,
}

/// TS `scratchpad.remove` input (itemId instead of id).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScratchpadRemoveInput {
    pub item_id: String,
}

/// validator custom fn: stored bot secret name (re-exported bound from bots_secrets).
pub fn validate_stored_name(value: &str) -> Result<(), ValidationError> {
    crate::bots_secrets::validate_stored_bot_secret_name(value)
}

/// TS `vault.activity` / `vault.remove` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct VaultNameScopeInput {
    #[serde(flatten)]
    pub scope: SettingsScopeInput,
    #[validate(custom(function = "validate_stored_name"))]
    pub name: String,
}

/// TS `vault.remove` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultRemoveOutput {
    pub ok: bool,
    pub removed: bool,
}

/// TS `botAvatars.generation` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotAvatarGenerationOutput {
    pub available: bool,
}

/// TS `botSecrets.list` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotSecretsListInput {
    pub bot_id: String,
}

/// TS `botSecrets.remove` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct BotSecretsRemoveInput {
    pub bot_id: String,
    #[validate(custom(function = "validate_stored_name"))]
    pub name: String,
}

/// TS `botSecrets.remove` output (same shape as `vault.remove`).
pub type BotSecretsRemoveOutput = VaultRemoveOutput;

// ---- Named procedure IO aliases tying the owned domain types to botsRpc names ----

/// TS `bots.list` / `bots.listArchived` output.
pub type BotsListOutput = Vec<crate::bots::ListedBot>;
/// TS `bots.get` / `bots.create` / `bots.update` output.
pub type BotOutput = Bot;
/// TS `bots.templates` output.
pub type BotTemplatesOutput = Vec<BotTemplateListing>;
/// TS `bots.createFromTemplate` IO.
pub type CreateFromTemplateInput = CreateBotFromTemplateInput;
pub type CreateFromTemplateOutput = CreateBotFromTemplateOutput;
/// TS `bots.templateSharing` output.
pub type TemplateSharingOutput = BotTemplateSharing;
/// TS `bots.shareTemplate` input/output.
pub type ShareTemplateInput = ShareBotTemplateInput;
pub type ShareTemplateOutput = BotTemplateShare;
/// TS `bots.templateShares` output.
pub type TemplateSharesOutput = Vec<BotTemplateShare>;
/// TS `bots.reviewTemplateShare` input.
pub type ReviewTemplateShareInput = ReviewBotTemplateShareInput;
/// TS `botSections.list` output.
pub type BotSectionsListOutput = Vec<crate::bots::BotSection>;
/// TS `memory.list` output.
pub type MemoryListOutput = Vec<MemoryDocument>;
/// TS `memory.suggestions` output.
pub type MemorySuggestionsOutput = MemorySuggestionList;
/// TS `memory.reviewSuggestion` input/output.
pub type ReviewMemorySuggestionRpcInput = ReviewMemorySuggestionInput;
/// TS `memory.reviewSuggestion` decision re-export.
pub type MemoryReviewDecision = ReviewMemoryDecision;
/// TS `scratchpad.list` output.
pub type ScratchpadListOutput = Vec<ScratchpadItem>;
/// TS `agentSecrets.list` output.
pub type AgentSecretsListOutput = Vec<AgentSecret>;
/// TS `vault.list` output.
pub type VaultListOutput = Vec<BotSecretMetadata>;
/// TS `vault.bots` output.
pub type VaultBotsOutput = Vec<VaultBot>;
/// TS `vault.put` input/output.
pub type VaultPutRpcInput = VaultPutInput;
/// TS `vault.reveal` input/output.
pub type VaultRevealRpcInput = VaultRevealInput;
pub type VaultRevealOutput = VaultRevealed;
/// TS `vault.list` input.
pub type VaultListRpcInput = VaultListInput;
/// TS `vault.activity` output (capped at `VAULT_ACTIVITY_LIMIT` server-side).
pub type VaultActivityOutput = Vec<VaultUse>;
/// TS `botSecrets.put` input.
pub type BotSecretsPutInput = BotSecretPutInput;
/// TS `botSecrets.list` output.
pub type BotSecretsListOutput = Vec<BotSecretMetadata>;

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    #[test]
    fn section_and_remove_defaults() {
        let both = CreateBotSectionInput {
            bot_id: Some("b1".into()),
            group_id: Some("g1".into()),
            name: "Work".into(),
        };
        assert!(both.validate().is_err());
        let one = CreateBotSectionInput {
            bot_id: Some("b1".into()),
            group_id: None,
            name: "Work".into(),
        };
        assert!(one.validate().is_ok());
        let remove: RemoveBotInput =
            serde_json::from_value(serde_json::json!({"botId":"b1"})).unwrap();
        assert!(!remove.delete_memories);
        assert!(validate_memory_connection_version(&"a".repeat(64)).is_ok());
        assert!(validate_memory_connection_version("XYZ").is_err());
        assert_eq!(
            TemplateSharesInput::default().status,
            BotTemplateShareStatus::Pending
        );
    }
}
