//! TS source: packages/contracts/src/spaces/space.ts (Space, members, invites, navigation),
//! packages/contracts/src/spaces/groups.ts (Group, Create/UpdateGroupInput),
//! packages/contracts/src/spaces/person.ts, packages/contracts/src/spaces/organization.ts,
//! packages/contracts/src/spaces/space-policy.ts, packages/contracts/src/spaces/spaces-rpc.ts.
//! `ListedBot` fields mirror packages/contracts/src/bots/bot.ts `BotSchema` picks;
//! `ExternalConversation` mirrors packages/contracts/src/threads/external-conversations.ts;
//! `BotAvatarSet` is a plain string here to avoid coupling to the bots module.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{ConversationMode, Id};

pub const GROUP_MEMBER_MIN: usize = 2;
pub const GROUP_MEMBER_MAX: usize = 10;
pub const GROUP_NAME_MAX_LENGTH: usize = 80;
pub const SPACE_ALLOWED_TOOLS_MAX: usize = 5000;
pub const CAPABILITY_READ_PATHS: [&str; 5] = [
    "capabilities/list",
    "agentSkills/list",
    "agentSkills/get",
    "mcp/servers/list",
    "spacePolicy/get",
];

fn default_shared() -> ConversationMode {
    ConversationMode::Shared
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

/// ListedBot pick used by Space (bots/bot.ts BotSchema fields).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceBot {
    pub id: Id,
    pub space_id: Id,
    pub name: String,
    pub title: String,
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<String>,
    pub notify_on_finish: bool,
    pub pinned: bool,
    pub section_id: Option<Id>,
    pub unread: bool,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub snoozed_until: Option<Option<String>>,
    pub parent_bot_id: Option<Id>,
    pub preview: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_status: Option<String>,
    #[serde(default)]
    pub run_error_id: Option<Id>,
    pub updated_at: String,
    #[serde(default = "default_shared")]
    pub conversation_mode: ConversationMode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotSection {
    pub id: Id,
    pub name: String,
    pub position: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupMember {
    pub bot_id: Id,
    pub name: String,
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Preserve pick order and the group name limit without splitting a surrogate pair.
pub fn default_group_name(names: &[String]) -> String {
    let joined = names.join(", ");
    let trimmed = joined.trim();
    // TS slices UTF-16 code units and drops a lone trailing surrogate;
    // taking whole chars is the Rust-safe equivalent (no surrogates exist).
    trimmed
        .chars()
        .take(GROUP_NAME_MAX_LENGTH)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub id: Id,
    pub space_id: Id,
    pub name: String,
    pub pinned: bool,
    pub section_id: Option<Id>,
    pub archived_at: Option<String>,
    pub members: Vec<GroupMember>,
    pub thread_id: Id,
    pub preview: String,
    pub unread: bool,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub snoozed_until: Option<Option<String>>,
    pub updated_at: String,
    pub created_at: String,
}

/// Group pick used inside Space.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceGroup {
    pub id: Id,
    pub space_id: Id,
    pub name: String,
    pub pinned: bool,
    pub section_id: Option<Id>,
    pub members: Vec<GroupMember>,
    pub preview: String,
    pub unread: bool,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub snoozed_until: Option<Option<String>>,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomatedSender {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalConversation {
    pub id: Id,
    pub space_id: Id,
    pub bot_id: Id,
    pub provider: String,
    pub display_name: Option<String>,
    pub participant_names: Vec<String>,
    pub team_chat_ambient_enabled: Option<bool>,
    pub team_chat_rules: Option<String>,
    #[serde(default)]
    pub automated_sender_policies: BTreeMap<String, Value>,
    pub automated_senders: Vec<AutomatedSender>,
    pub thread_id: Id,
    pub preview: String,
    pub unread: bool,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Space {
    pub id: Id,
    pub name: String,
    pub is_default: bool,
    pub has_content: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_rename: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_delete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_guests: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_count: Option<i64>,
    pub bots: Vec<SpaceBot>,
    pub groups: Vec<SpaceGroup>,
    pub external_conversations: Vec<ExternalConversation>,
    pub bot_sections: Vec<BotSection>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Person {
    pub user_id: Id,
    pub name: String,
    pub email: String,
    pub image: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceRole {
    Owner,
    Member,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceMember {
    #[serde(flatten)]
    pub person: Person,
    pub role: SpaceRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceMembers {
    pub space_name: String,
    pub members: Vec<SpaceMember>,
    pub can_manage: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_invites: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addable: Option<Vec<Person>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceInviteLink {
    pub url: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emailed: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceInvitePreview {
    pub space_id: Id,
    pub space_name: String,
    pub inviter_name: String,
    pub already_member: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceNavigationCurrent {
    pub id: Id,
    pub name: String,
    pub bots: Vec<Value>,
    pub groups: Vec<Group>,
    pub external_conversations: Vec<ExternalConversation>,
    pub bot_sections: Vec<BotSection>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceNavigation {
    pub current: SpaceNavigationCurrent,
    pub spaces: Vec<Space>,
    #[serde(default = "default_true")]
    pub first_bot_due: bool,
}

/// bots/bot-memory.ts MemoryScopeSchema (`isolated`/`shared`), used by SpaceMemoryConfig.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotMemoryScope {
    Isolated,
    Shared,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceMemoryConfig {
    pub provider: String,
    pub settings: BTreeMap<String, String>,
    pub default_memory_scope: BotMemoryScope,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_label: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SpaceChangeKind {
    ComputerUpdates,
    BrowserRouting,
    Capabilities,
    DeploymentModel,
    BotTemplates,
    Runs,
    Routines,
    Meetings,
    Artifacts,
    Board,
    MeetingCalendar,
    Pages,
    Pins,
    Collections,
    Mail,
    NativeCalendar,
    Preferences,
    Memory,
    MessagePins,
    Integrations,
    Vault,
    DeviceWork,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateGroupInput {
    pub name: String,
    pub bot_ids: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateGroupInput {
    pub group_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_ids: Option<Vec<Id>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_bot_ids: Option<Vec<Id>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub section_id: Option<Option<Id>>,
}

/// Group plus optional messages (ThreadMessage mirrors threads/thread-message.ts as Value).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupDetail {
    #[serde(flatten)]
    pub group: Group,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<Value>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrganizationRole {
    Owner,
    Admin,
    Member,
}

/// organizations.members.setRole excludes `owner`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrganizationRoleNonOwner {
    Admin,
    Member,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationMember {
    #[serde(flatten)]
    pub person: Person,
    pub role: OrganizationRole,
    pub manageable: bool,
    pub role_changeable: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationInvitation {
    pub id: Id,
    pub email: String,
    pub url: String,
    pub expires_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationMembers {
    pub members: Vec<OrganizationMember>,
    pub invitations: Vec<OrganizationInvitation>,
    pub can_manage: bool,
    pub allowed_domains: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationInvitationPreview {
    pub organization_name: String,
    pub inviter_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationListEntry {
    pub id: Id,
    pub name: String,
    pub default_space_id: Id,
    pub space_ids: Vec<Id>,
    pub can_manage: bool,
    pub role: OrganizationRole,
    pub member_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_unread: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationList {
    pub active_organization_id: Id,
    pub organizations: Vec<OrganizationListEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceToolKind {
    App,
    Mcp,
    Capability,
}

pub fn space_tool_key(kind: SpaceToolKind, id: &str) -> String {
    let id = if kind == SpaceToolKind::App {
        id.trim().to_lowercase()
    } else {
        id.to_owned()
    };
    let prefix = match kind {
        SpaceToolKind::App => "app",
        SpaceToolKind::Mcp => "mcp",
        SpaceToolKind::Capability => "capability",
    };
    format!("{prefix}:{id}")
}

pub fn space_tool_allowed(allowed_tools: Option<&[String]>, keys: &[String]) -> bool {
    match allowed_tools {
        None => true,
        Some(allowed) => keys.iter().any(|k| allowed.contains(k)),
    }
}

pub fn allowed_space_tool_ids(allowed_tools: &[String], kind: SpaceToolKind) -> Vec<String> {
    let prefix = match kind {
        SpaceToolKind::App => "app:",
        SpaceToolKind::Mcp => "mcp:",
        SpaceToolKind::Capability => "capability:",
    };
    allowed_tools
        .iter()
        .filter_map(|k| k.strip_prefix(prefix).map(str::to_owned))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpacePolicyModel {
    pub provider: String,
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpacePolicy {
    pub model: Option<SpacePolicyModel>,
    pub members_create_bots: bool,
    pub allowed_tools: Option<Vec<String>>,
}

impl SpacePolicy {
    pub fn no_policy() -> Self {
        Self {
            model: None,
            members_create_bots: true,
            allowed_tools: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceToolEntry {
    pub key: String,
    pub kind: SpaceToolKind,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpacePolicyView {
    #[serde(flatten)]
    pub policy: SpacePolicy,
    pub can_edit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<SpaceToolEntry>>,
}

/// settings-scope.ts SpaceSetting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceSetting {
    Models,
    Voice,
    Confirmations,
    Credentials,
}

/// settings-scope.ts SettingsScope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsScope {
    Account,
    Space,
}

/// spaces-rpc.ts / organizations.* / groups.* / spaceSettings.* inputs and outputs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpacesListInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_files: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSpaceInput {
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameSpaceInput {
    pub space_id: Id,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdNameOutput {
    pub id: Id,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceIdInput {
    pub space_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveSpaceOutput {
    pub ok: bool,
    pub active_space_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceMemberInput {
    pub space_id: Id,
    pub user_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteCreateInput {
    pub space_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InviteTokenInput {
    pub token: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptInviteOutput {
    pub space_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateOrganizationOutput {
    pub id: Id,
    pub name: String,
    pub default_space_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameOrganizationInput {
    pub organization_id: Id,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationIdInput {
    pub organization_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetOrganizationRoleInput {
    pub organization_id: Id,
    pub user_id: Id,
    pub role: OrganizationRoleNonOwner,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedDomainInput {
    pub organization_id: Id,
    pub domain: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedDomainsOutput {
    pub allowed_domains: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationInviteCreateInput {
    pub organization_id: Id,
    pub email: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationInviteCreateOutput {
    pub url: String,
    pub emailed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationInvitationInput {
    pub organization_id: Id,
    pub invitation_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationIdInput {
    pub invitation_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupIdInput {
    #[serde(rename = "groupId")]
    pub group_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSpaceSettingOverrideInput {
    pub setting: SpaceSetting,
    pub enabled: bool,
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
    fn space_and_policy_round_trip() {
        let json = r##"{"id":"sp1","name":"Work","isDefault":true,"hasContent":false,"bots":[],"groups":[],"externalConversations":[],"botSections":[]}"##;
        let space: Space = serde_json::from_str(json).unwrap();
        let wire = round_trip(space);
        assert!(wire.contains(r#""isDefault":true"#), "{wire}");
        let policy: SpacePolicyView = serde_json::from_str(
            r#"{"model":null,"membersCreateBots":true,"allowedTools":null,"canEdit":true}"#,
        )
        .unwrap();
        round_trip(policy);
        assert_eq!(space_tool_key(SpaceToolKind::App, " Slack "), "app:slack");
        assert!(SpacePolicy::no_policy().members_create_bots);
    }

    #[test]
    fn group_org_and_rpcs_round_trip() {
        let json = r##"{"id":"g1","spaceId":"sp1","name":"Team","pinned":false,"sectionId":null,"archivedAt":null,"members":[{"botId":"b1","name":"A","color":"#fff"}],"threadId":"t1","preview":"","unread":false,"updatedAt":"2026-01-01T00:00:00Z","createdAt":"2026-01-01T00:00:00Z"}"##;
        round_trip(serde_json::from_str::<Group>(json).unwrap());
        let members: OrganizationMembers = serde_json::from_str(
            r#"{"members":[{"userId":"u1","name":"A","email":"a@x.com","image":null,"role":"owner","manageable":false,"roleChangeable":false}],"invitations":[],"canManage":true,"allowedDomains":[]}"#,
        )
        .unwrap();
        let wire = round_trip(members);
        assert!(wire.contains(r#""roleChangeable":false"#), "{wire}");
        assert_eq!(
            default_group_name(&["Alice".into(), "Bob".into()]),
            "Alice, Bob"
        );
        round_trip(RemoveSpaceOutput {
            ok: true,
            active_space_id: Id::new("sp2").unwrap(),
        });
    }
}
