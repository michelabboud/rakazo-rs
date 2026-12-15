//! TS source: packages/contracts/src/integrations/connections.ts, approvals.ts,
//! integration-settings.ts, connection-setup-error.ts, connector-errors.ts, messaging.ts,
//! mcp-app.ts, mcp-oauth-return.ts, organization-vault.ts, organization-vault-problems.ts,
//! outgoing-draft.ts, tool-question.ts, mcp.ts, plugins.ts, agent-import.ts,
//! agent-import-setup.ts, agent-import-limits.ts, vault-import.ts, vault-items.ts,
//! integrations-rpc.ts (inputs/outputs not already covered by the domain schemas).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::account::SpaceAvailability;
use crate::ids::Id;
use crate::spaces::SettingsScope;

/// Distinguishes explicit JSON `null` from an omitted field for `Option<Option<T>>`.
pub(crate) fn de_opt_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let value = Option::<T>::deserialize(deserializer)?;
    Ok(Some(value))
}

/// connection-setup-error.ts ConnectionSetupError.
#[derive(Debug)]
pub struct ConnectionSetupError(pub String);

impl fmt::Display for ConnectionSetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConnectionSetupError {}

pub const CONNECTOR_AUTH_UNAVAILABLE: &str = "CONNECTOR_AUTH_UNAVAILABLE";
pub const MCP_OAUTH_CLIENT_REQUIRED: &str = "MCP_OAUTH_CLIENT_REQUIRED";
pub const MCP_OAUTH_REDIRECT_MISMATCH: &str = "MCP_OAUTH_REDIRECT_MISMATCH";
pub const MCP_SERVER_IN_ORGANIZATION: &str = "MCP_SERVER_IN_ORGANIZATION";
pub const ORGANIZATION_CONNECTION_NAME_TAKEN: &str = "ORGANIZATION_CONNECTION_NAME_TAKEN";
pub const CONNECTION_LABEL_MAX_LENGTH: usize = 80;
pub const CATALOG_SEARCH_QUERY_MIN_LENGTH: usize = 2;
pub const CATALOG_SEARCH_QUERY_MAX_LENGTH: usize = 253;
pub const APPROVAL_RULES_CHANGED: &str = "APPROVAL_RULES_CHANGED";
pub const ALWAYS_ALLOW_BATCH_LABEL: &str = "Always allow these tools";
pub const ANY_SITE_RULE_VALUE: &str = "*";
pub const ALLOW_ANY_SITE_ANSWER: &str = "always_any_site";
pub const MCP_APP_EXTENSION: &str = "io.modelcontextprotocol/ui";
pub const MCP_APP_MIME_TYPE: &str = "text/html;profile=mcp-app";
pub const MCP_APP_PROTOCOL_VERSION: &str = "2026-01-26";
pub const MCP_OAUTH_ENV_FIELDS: [&str; 7] = [
    "access_token",
    "refresh_token",
    "client_id",
    "client_secret",
    "expires_at",
    "scope",
    "token_type",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    Pending,
    Connected,
    Revoked,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: Id,
    pub connector_id: String,
    pub provider: String,
    pub display_name: String,
    pub status: ConnectionStatus,
    pub capabilities: Vec<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manageable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_app: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionCatalogItem {
    pub connector_id: String,
    pub slug: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub logo: Option<String>,
    pub connected: bool,
    pub no_auth: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_app: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationCatalogSurfaceKind {
    Mcp,
    Openapi,
    Graphql,
    Cli,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogAuthType {
    None,
    Bearer,
    Header,
    Oauth,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogAuth {
    #[serde(rename = "type")]
    pub auth_type: CatalogAuthType,
    pub header_name: Option<String>,
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IntegrationCatalogSurface {
    pub kind: IntegrationCatalogSurfaceKind,
    pub slug: String,
    pub source: Option<String>,
    pub auth: Option<CatalogAuth>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationCatalogResult {
    pub domain: String,
    pub name: String,
    pub description: String,
    pub page_url: Option<String>,
    pub surfaces: Vec<IntegrationCatalogSurface>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveApprovalTarget {
    pub scope: SettingsScope,
    pub space_id: Id,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionApprovalEffect {
    AlwaysAllow,
    RequireApproval,
    Deny,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionApprovalMatchKind {
    Tool,
    Connector,
    Category,
    Site,
    ConnectionTool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionApprovalRule {
    pub id: Id,
    pub effect: ActionApprovalEffect,
    pub match_kind: ActionApprovalMatchKind,
    pub match_value: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopedBatchAction {
    pub connection_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_revision: Option<i64>,
    pub path: String,
    pub connection_name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    Never,
    Auto,
    Ask,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionAutoReviewSettings {
    pub mode: ApprovalMode,
    pub enabled: bool,
    pub checker_available: bool,
    pub skip_approvals: bool,
}

/// integration-settings.ts IntegrationProviderConfigSchema (provider + string fields).
pub type IntegrationProviderConfig = BTreeMap<String, String>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationProviderState {
    pub id: String,
    pub configured: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationSetupState {
    pub can_configure: bool,
    pub needs_setup: bool,
    pub web_url: String,
    pub providers: Vec<IntegrationProviderState>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingLinkedIdentity {
    pub id: Id,
    pub provider: String,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub bot_id: Id,
    pub bot_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_space_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingBotChoice {
    pub id: Id,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingInstallationSummary {
    pub id: Id,
    pub provider: String,
    pub workspace_name: String,
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bots: Option<Vec<MessagingBotChoice>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingInstallationsStatus {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_link_available: Option<bool>,
    pub installations: Vec<MessagingInstallationSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bots: Option<Vec<MessagingBotChoice>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingLinkableBot {
    pub id: Id,
    pub name: String,
    pub space_id: Id,
    pub space_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingChannelBot {
    pub bot_id: Id,
    pub provider: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingStatus {
    pub enabled: bool,
    pub providers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addresses: Option<BTreeMap<String, String>>,
    pub open_signup: bool,
    pub identities: Vec<MessagingLinkedIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linkable_bots: Option<Vec<MessagingLinkableBot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_workspace_bot: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_bots: Option<Vec<MessagingChannelBot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_providers: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagingChannelMembershipStatus {
    Invited,
    Approved,
    Declined,
    Left,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingChannelMembership {
    pub id: Id,
    pub channel_id: Id,
    pub identity_id: Id,
    pub provider: String,
    pub name: Option<String>,
    pub status: MessagingChannelMembershipStatus,
    pub member_count: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagingAgentConnectionStatus {
    Pending,
    Approved,
    Declined,
    Revoked,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingAgentConnection {
    pub id: Id,
    pub bot_id: Id,
    pub peer_bot_name: String,
    pub peer_owner_label: String,
    pub status: MessagingAgentConnectionStatus,
    pub incoming: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpAppCsp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_domains: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_domains: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultKind {
    Login,
    Card,
    Contact,
    ApiKey,
    Variable,
}

/// vault-items.ts vaultKind: login/card/contact pass through, command is a
/// variable, every other auth type is an API key. `auth_type` is the TS
/// BotSecretAuthType string (bots/bot-secrets.ts, sibling-owned).
pub fn vault_kind(auth_type: &str) -> VaultKind {
    match auth_type {
        "login" => VaultKind::Login,
        "card" => VaultKind::Card,
        "contact" => VaultKind::Contact,
        "command" => VaultKind::Variable,
        _ => VaultKind::ApiKey,
    }
}

pub fn has_vault_access(kind: VaultKind) -> bool {
    kind != VaultKind::Contact
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationLogin {
    pub id: Id,
    pub origin: String,
    pub name: String,
    pub bot_ids: Vec<Id>,
    pub has_session: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgVaultAgent {
    pub id: Id,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgVaultSettings {
    pub sign_in_available: bool,
    pub agents: Vec<OrgVaultAgent>,
    pub logins: Vec<OrganizationLogin>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgVaultSignInInput {
    pub login_id: Id,
    pub url: String,
    pub username_label: String,
    pub username: String,
    pub password_label: String,
    pub password: String,
    pub submit_label: String,
    pub success_heading: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgVaultCreateLoginInput {
    pub origin: String,
    pub name: String,
    pub bot_ids: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgVaultSetAgentsInput {
    pub login_id: Id,
    pub bot_ids: Vec<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_bot_ids: Option<Vec<Id>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrgLoginIdInput {
    #[serde(rename = "loginId")]
    pub login_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum OutgoingDraftValues {
    Email {
        to: String,
        subject: String,
        body: String,
    },
    Message {
        to: String,
        body: String,
    },
    Post {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        body: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutgoingDraftKeys {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutgoingDraftBatch {
    pub items: String,
    pub action: String,
    pub arguments: String,
    pub operation: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutgoingDraft {
    pub source: String,
    pub values: OutgoingDraftValues,
    pub keys: OutgoingDraftKeys,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<OutgoingDraftBatch>,
}

pub const TOOL_QUESTION_MESSAGE_MAX: usize = 1_000;
pub const TOOL_QUESTION_LABEL_MAX: usize = 120;
pub const TOOL_QUESTION_FIELDS_MAX: usize = 10;
pub const TOOL_QUESTION_TEXT_MAX: usize = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolQuestionTextFormat {
    #[serde(rename = "email")]
    Email,
    #[serde(rename = "uri")]
    Uri,
    #[serde(rename = "date")]
    Date,
    #[serde(rename = "date-time")]
    DateTime,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolQuestionChoiceOption {
    pub value: String,
    pub label: String,
}

/// tool-question.ts ToolQuestionFieldSchema discriminated union on `type`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ToolQuestionField {
    Text {
        name: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        required: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<ToolQuestionTextFormat>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_length: Option<i64>,
        max_length: i64,
        #[serde(rename = "default", default, skip_serializing_if = "Option::is_none")]
        default_value: Option<String>,
    },
    Number {
        name: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        required: bool,
        integer: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minimum: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        maximum: Option<f64>,
        #[serde(rename = "default", default, skip_serializing_if = "Option::is_none")]
        default_value: Option<f64>,
    },
    Boolean {
        name: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        required: bool,
        #[serde(rename = "default", default, skip_serializing_if = "Option::is_none")]
        default_value: Option<bool>,
    },
    Choice {
        name: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        required: bool,
        options: Vec<ToolQuestionChoiceOption>,
        #[serde(rename = "default", default, skip_serializing_if = "Option::is_none")]
        default_value: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolQuestion {
    pub source: String,
    pub message: String,
    pub fields: Vec<ToolQuestionField>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolQuestionValue {
    Text(String),
    Number(f64),
    Boolean(bool),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ToolQuestionAnswer {
    Accept {
        values: BTreeMap<String, ToolQuestionValue>,
    },
    Decline,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    StreamableHttp,
    Sse,
    Stdio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpRemoteTransport {
    StreamableHttp,
    Sse,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpDeviceFlow {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSourcePreset {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_auth: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub featured: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_help_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_flow: Option<McpDeviceFlow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthClientFields {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_params: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStdioOAuthClient {
    #[serde(flatten)]
    pub fields: McpOAuthClientFields,
    pub authorization_server: String,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerBaseInput {
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbatim_results: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_credential: Option<bool>,
}

/// mcp.ts McpServerConfigInput discriminated union on `transport`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "transport",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum McpServerConfigInput {
    StreamableHttp {
        #[serde(flatten)]
        base: McpServerBaseInput,
        endpoint: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret: Option<String>,
        #[serde(
            default,
            deserialize_with = "de_opt_nullable",
            skip_serializing_if = "Option::is_none"
        )]
        oauth_client: Option<Option<McpOAuthClientFields>>,
    },
    Sse {
        #[serde(flatten)]
        base: McpServerBaseInput,
        endpoint: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret: Option<String>,
        #[serde(
            default,
            deserialize_with = "de_opt_nullable",
            skip_serializing_if = "Option::is_none"
        )]
        oauth_client: Option<Option<McpOAuthClientFields>>,
    },
    Stdio {
        #[serde(flatten)]
        base: McpServerBaseInput,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        files: Option<BTreeMap<String, String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret: Option<String>,
        #[serde(
            default,
            deserialize_with = "de_opt_nullable",
            skip_serializing_if = "Option::is_none"
        )]
        oauth_client: Option<Option<McpStdioOAuthClient>>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerAccountInput {
    pub id: Id,
    pub name: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub oauth_client: Option<Option<McpOAuthClientFields>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_transport: Option<McpRemoteTransport>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerHealthStatus {
    Unknown,
    Installing,
    Ok,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerHealth {
    pub status: McpServerHealthStatus,
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub tool_count: Option<i64>,
    pub checked_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpOAuthStatus {
    None,
    Connected,
    Reconnect,
}

/// mcp.ts McpServerSchema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServer {
    pub id: Id,
    pub space_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_id: Option<Option<Id>>,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub transport: McpTransport,
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<Option<String>>,
    pub command: Option<String>,
    pub has_args: bool,
    pub env_keys: Vec<String>,
    pub file_keys: Vec<String>,
    pub header_keys: Vec<String>,
    pub has_secret: bool,
    pub oauth_status: McpOAuthStatus,
    pub oauth_client_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub oauth_authorization_server: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_redirect_uri: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub account_of_id: Option<Option<Id>>,
    pub health: McpServerHealth,
    pub enabled: bool,
    #[serde(default)]
    pub verbatim_results: bool,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<SpaceAvailability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_bots: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manageable: Option<bool>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotMcpServer {
    pub id: Id,
    pub bot_id: Id,
    pub server_id: Id,
    pub allow_all_tools: bool,
    pub allowed_tools: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpDefaultOAuthClient {
    pub issuer: String,
    pub client_id: String,
    pub secret_saved: bool,
    pub servers: Vec<String>,
    pub scope: Option<String>,
    pub authorization_params: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpDefaultOAuthClients {
    pub clients: Vec<McpDefaultOAuthClient>,
    pub from_environment: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpDefaultOAuthClientInput {
    pub issuer: String,
    #[serde(flatten)]
    pub fields: McpOAuthClientFields,
    pub servers: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityInstallKind {
    Skill,
    Plugin,
    Mcp,
    Api,
    Graphql,
    Connection,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityInstall {
    pub id: Id,
    pub kind: CapabilityInstallKind,
    pub name: String,
    pub source: String,
    pub version: Option<String>,
    pub digest: Option<String>,
    pub secret_configured: bool,
    pub config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manageable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<SpaceAvailability>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginPreviewSkill {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginPreviewMcpServer {
    pub name: String,
    pub transport: McpRemoteTransport,
    pub endpoint: String,
    pub static_header_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client_required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_authorization_server: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginPreviewSkippedKind {
    McpStdio,
    McpInvalid,
    SkillInvalid,
    EditorOnly,
    UnsupportedTransport,
    UnsupportedField,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginPreviewSkipped {
    pub kind: PluginPreviewSkippedKind,
    pub name: String,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginPreviewFormat {
    #[serde(rename = "agent-plugins")]
    AgentPlugins,
    #[serde(rename = "cursor")]
    Cursor,
    #[serde(rename = "grok")]
    Grok,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginPreview {
    pub format: PluginPreviewFormat,
    pub name: String,
    pub version: Option<String>,
    pub description: String,
    pub author: Option<String>,
    pub homepage: Option<String>,
    pub repository: Option<String>,
    pub license: Option<String>,
    pub keywords: Vec<String>,
    pub resolved_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_source: Option<String>,
    pub digest: String,
    pub skills: Vec<PluginPreviewSkill>,
    pub mcp_servers: Vec<PluginPreviewMcpServer>,
    pub skipped: Vec<PluginPreviewSkipped>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin_names: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginPart {
    Connector,
    Skills,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginMarketplaceEntry {
    pub id: String,
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub keywords: Vec<String>,
    pub category: Option<String>,
    pub logo: Option<String>,
    pub homepage: Option<String>,
    pub domains: Vec<String>,
    pub registry: String,
    pub source: String,
    pub installed_source: String,
    pub has_connector: bool,
    pub skill_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub featured: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginMarketplaceCatalog {
    pub entries: Vec<PluginMarketplaceEntry>,
    pub unavailable_registries: Vec<String>,
    pub skipped_entries: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillDirectoryEntry {
    pub id: String,
    pub name: String,
    pub source: String,
    pub repository: String,
    pub installs: i64,
}

pub const PLUGIN_SUBMISSIONS_PATH: &str = "/api/v1/plugin-submissions";
pub const PLUGIN_SUBMISSION_PREVIEW_PATH: &str = "/api/v1/plugin-submissions/preview";
pub const APPROVED_PLUGINS_PATH: &str = "/api/v1/plugin-submissions/approved";
pub const INTEGRATION_CLAIMS_PATH: &str = "/api/v1/integration-claims";
pub const INTEGRATION_CLAIM_CONFIRM_PATH: &str = "/api/v1/integration-claims/confirm";
pub const SUBMIT_PLUGIN_URL: &str = "https://rakazo.com/plugins/submit/";
pub const INTEGRATIONS_DIRECTORY_URL: &str = "https://rakazo.com/integrations/";

pub fn integration_page_url(slug: &str) -> String {
    format!("{INTEGRATIONS_DIRECTORY_URL}{slug}/")
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginSubmissionPreviewInput {
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSubmissionPreview {
    pub name: String,
    pub description: Option<String>,
    pub website: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub logo: Option<Option<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSubmissionInput {
    pub email: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    pub source: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tested: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_page: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_page_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationClaimInput {
    pub claim: String,
    pub email: String,
    pub name: String,
    pub website: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IntegrationClaim {
    pub slug: String,
    pub website: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovedPluginAction {
    pub name: String,
    pub description: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovedPluginListing {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub logo: Option<String>,
    pub website: Option<String>,
    pub category: Option<String>,
    pub has_connector: bool,
    pub skill_count: i64,
    #[serde(default)]
    pub actions: Vec<ApprovedPluginAction>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSubmissionStatus {
    Pending,
    Approved,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginSubmissionCounts {
    pub pending: i64,
    pub approved: i64,
    pub rejected: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSubmissionRelatedClaim {
    pub slug: String,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSubmission {
    pub id: String,
    pub email: String,
    pub name: String,
    pub website: Option<String>,
    pub logo: Option<String>,
    pub source: Option<String>,
    pub testing: Option<String>,
    pub description: String,
    pub claim: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_claim: Option<Option<PluginSubmissionRelatedClaim>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_plugins: Option<Vec<String>>,
    pub status: PluginSubmissionStatus,
    pub reason: Option<String>,
    pub created_at: String,
    pub reviewed_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PluginSubmissionReview {
    Approve { id: Id },
    Reject { id: Id, reason: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentImportNeed {
    ApiKey { provider: String },
    Credentials { names: Vec<String> },
    Env { names: Vec<String> },
    Program { name: String },
    LocalPaths,
    Requires { names: Vec<String> },
    TurnOn,
    Webhook,
    EmailAddress,
    ChatApp { provider: String },
    BundledFiles,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentImportUnsupportedReason {
    UnsupportedCommand,
    NotInCatalog,
    OtherPlatform,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentImportStatus {
    Ready,
    NeedsSetup {
        needs: Vec<AgentImportNeed>,
    },
    NeedsReview {
        reason: String,
    },
    Unsupported {
        reason: AgentImportUnsupportedReason,
    },
}

fn default_agent_import_status() -> AgentImportStatus {
    AgentImportStatus::Ready
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentImportWarning {
    NeedsSetup,
    BundledFiles,
    RunsCode,
    UnsupportedCommand,
    LocalPath,
    DroppedSettings,
    ChangedSchedule,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportSetupStateInput {
    pub bot_id: String,
    pub providers: Vec<String>,
    pub server_ids: Vec<String>,
    pub routine_ids: Vec<String>,
}

/// serverIds values are boolean or the literal "unverifiable".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportSetupState {
    pub providers: BTreeMap<String, bool>,
    pub server_ids: BTreeMap<String, Value>,
    pub routine_ids: BTreeMap<String, bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentImportSetupItem {
    Model {
        title: String,
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_name: Option<String>,
    },
    Mcp {
        #[serde(rename = "serverId")]
        server_id: String,
        name: String,
        needs: Vec<AgentImportNeed>,
    },
    Routine {
        #[serde(rename = "routineId")]
        routine_id: String,
        name: String,
    },
    Skill {
        name: String,
        needs: Vec<AgentImportNeed>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentImportErrorReason {
    SelectionMismatch,
    CannotRunHere,
    ModelNeedsKey,
    InstructionsTooLong,
    ImportReused,
    NameJustTaken,
    KeyRejected,
    KeyUnverified,
    KeyCheckFailed,
    NameRequired,
    WorkspaceFileBlocked,
    GroupTooFewMembers,
    GroupTooManyMembers,
}

pub const AGENT_IMPORT_ERROR_REASONS: [AgentImportErrorReason; 13] = [
    AgentImportErrorReason::SelectionMismatch,
    AgentImportErrorReason::CannotRunHere,
    AgentImportErrorReason::ModelNeedsKey,
    AgentImportErrorReason::InstructionsTooLong,
    AgentImportErrorReason::ImportReused,
    AgentImportErrorReason::NameJustTaken,
    AgentImportErrorReason::KeyRejected,
    AgentImportErrorReason::KeyUnverified,
    AgentImportErrorReason::KeyCheckFailed,
    AgentImportErrorReason::NameRequired,
    AgentImportErrorReason::WorkspaceFileBlocked,
    AgentImportErrorReason::GroupTooFewMembers,
    AgentImportErrorReason::GroupTooManyMembers,
];

pub const AGENT_IMPORT_MAX_FILES: usize = 500;
pub const AGENT_IMPORT_MAX_FILE_LENGTH: usize = 100_000;
pub const AGENT_IMPORT_MAX_WORKSPACE_FILES: usize = 50;
pub const AGENT_IMPORT_MAX_TOTAL_LENGTH: usize = 4_000_000;
pub const AGENT_IMPORT_MAX_BATCH: usize = 100;
pub const GROK_BOT_EXPORT_PATH: &str = "grok-bot-export.json";
pub const RAKAZO_BOT_EXPORT_PATH: &str = "rakazo-bot-export.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentImportFile {
    pub path: String,
    pub content: String,
}

/// Relative Markdown or known settings path check (isAgentImportPath).
pub fn is_agent_import_path(path: &str) -> bool {
    if path == GROK_BOT_EXPORT_PATH || path == RAKAZO_BOT_EXPORT_PATH {
        return true;
    }
    let lower = path.to_lowercase();
    let config_suffixes = [
        "openclaw.json",
        ".env",
        "config.yaml",
        "auth.json",
        "cron/jobs.json",
        "skills/.bundled_manifest",
    ];
    // TS regex allows one optional leading folder segment before a config path.
    let without_first_segment = match path.split_once('/') {
        Some((_first, rest)) => rest,
        None => path,
    };
    let is_config = config_suffixes
        .iter()
        .any(|suffix| path == *suffix || without_first_segment == *suffix);
    if !lower.ends_with(".md") && !is_config {
        return false;
    }
    if path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path.as_bytes().get(1) == Some(&b':')
    {
        return false;
    }
    path.split('/')
        .all(|s| !s.is_empty() && s != "." && s != "..")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentImportSource {
    Openclaw,
    Hermes,
    Document,
    Template,
    GrokBot,
    Rakazo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentImportInstructionRole {
    Persona,
    Working,
}

fn default_working_role() -> AgentImportInstructionRole {
    AgentImportInstructionRole::Working
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportInstruction {
    pub id: String,
    pub title: String,
    pub content: String,
    #[serde(default = "default_working_role")]
    pub role: AgentImportInstructionRole,
    #[serde(default)]
    pub stock: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains_key: Option<bool>,
    #[serde(default)]
    pub mentions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportMemory {
    pub id: String,
    pub title: String,
    pub content: String,
    pub path: String,
    pub space_path: String,
    #[serde(default)]
    pub stock: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains_key: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportSkill {
    pub id: String,
    pub title: String,
    pub name: String,
    pub description: String,
    pub content: String,
    #[serde(default)]
    pub warnings: Vec<AgentImportWarning>,
    #[serde(default = "default_agent_import_status")]
    pub status: AgentImportStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains_key: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentImportModelStatus {
    Ready,
    NeedsKey,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportModel {
    pub id: String,
    pub title: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    pub model_id: String,
    pub status: AgentImportModelStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportMcpServer {
    pub id: String,
    pub title: String,
    pub name: String,
    pub content: String,
    #[serde(default)]
    pub warnings: Vec<AgentImportWarning>,
    #[serde(default = "default_agent_import_status")]
    pub status: AgentImportStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportRoutine {
    pub id: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub warnings: Vec<AgentImportWarning>,
    #[serde(default = "default_agent_import_status")]
    pub status: AgentImportStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentImportApiKey {
    pub id: String,
    pub title: String,
    pub provider: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentImportSkipReason {
    Runtime,
    InvalidSkill,
    Builtin,
    Unsupported,
    Connected,
    InvalidFile,
    Default,
    Reconnect,
    ContainsKey,
    NotCopied,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportLeftover {
    pub id: String,
    pub title: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains_key: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentImportWorkspaceFile {
    pub id: String,
    pub path: String,
    pub title: String,
    pub content: String,
    pub size: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentImportSkipped {
    pub path: String,
    pub reason: AgentImportSkipReason,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportPlan {
    pub source: AgentImportSource,
    pub suggested_name: String,
    #[serde(default)]
    pub suggested_description: String,
    pub instructions: Vec<AgentImportInstruction>,
    pub memory: Vec<AgentImportMemory>,
    pub skills: Vec<AgentImportSkill>,
    pub model: Option<AgentImportModel>,
    pub mcp_servers: Vec<AgentImportMcpServer>,
    pub routines: Vec<AgentImportRoutine>,
    pub api_keys: Vec<AgentImportApiKey>,
    #[serde(default)]
    pub leftovers: Vec<AgentImportLeftover>,
    #[serde(default)]
    pub workspace_files: Vec<AgentImportWorkspaceFile>,
    pub skipped: Vec<AgentImportSkipped>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentImportMemoryDestination {
    Bot,
    Space,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentImportMemoryRef {
    pub id: String,
    pub destination: AgentImportMemoryDestination,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportSelection {
    pub instructions: Vec<String>,
    pub memory: Vec<AgentImportMemoryRef>,
    pub skills: Vec<String>,
    #[serde(default)]
    pub model: bool,
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    #[serde(default)]
    pub routines: Vec<String>,
    #[serde(default)]
    pub api_keys: Vec<String>,
    #[serde(default)]
    pub leftovers: Vec<String>,
    #[serde(default)]
    pub workspace_files: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportPreviewInput {
    pub files: Vec<AgentImportFile>,
    #[serde(default)]
    pub include_secrets: bool,
    #[serde(default)]
    pub skill_files: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportCreateInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_key: Option<String>,
    pub files: Vec<AgentImportFile>,
    #[serde(default)]
    pub include_secrets: bool,
    #[serde(default)]
    pub skill_files: BTreeMap<String, Vec<String>>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// computers/computer.ts ComputerModeSchema wire value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<String>,
    pub selection: AgentImportSelection,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportManyAgent {
    pub import_key: String,
    pub files: Vec<AgentImportFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_files: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentImportManyInput {
    pub agents: Vec<AgentImportManyAgent>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImportGroupRef {
    pub name: String,
    pub bot_ids: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentImportGroupsInput {
    pub groups: Vec<AgentImportGroupRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RakazoBotImportLeftOut {
    Files,
    History,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RakazoBotImportBot {
    pub name: String,
    pub description: String,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RakazoBotImport {
    pub version: i64,
    pub memory: Vec<crate::account::ExportManifestMemoryFile>,
    pub routines: Vec<crate::account::ExportManifestRoutine>,
    pub bot: RakazoBotImportBot,
    pub left_out: Vec<RakazoBotImportLeftOut>,
}

pub const VAULT_IMPORT_FILE_LIMIT: usize = 5_000_000;
pub const VAULT_IMPORT_BATCH_LIMIT: usize = 100;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VaultImportRow {
    pub title: String,
    pub origin: String,
    pub username: String,
    pub password: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultImportInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    pub rows: Vec<VaultImportRow>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultImportSkipped {
    pub not_https: i64,
    pub no_password: i64,
    pub duplicate: i64,
    pub invalid: i64,
    pub limit: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VaultImportReason {
    #[serde(rename = "notHttps")]
    NotHttps,
    #[serde(rename = "noPassword")]
    NoPassword,
    #[serde(rename = "duplicate")]
    Duplicate,
    #[serde(rename = "invalid")]
    Invalid,
    #[serde(rename = "limit")]
    Limit,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VaultImportNotSaved {
    pub index: i64,
    pub reason: VaultImportReason,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VaultImportResult {
    pub added: i64,
    pub skipped: VaultImportSkipped,
    #[serde(rename = "notSaved")]
    pub not_saved: Vec<VaultImportNotSaved>,
}

pub fn none_skipped() -> VaultImportSkipped {
    VaultImportSkipped::default()
}

/// integrations-rpc.ts inputs/outputs beyond the domain schemas above.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum McpOAuthBeginOutput {
    AuthorizationRequired {
        #[serde(rename = "sessionId")]
        session_id: Id,
        #[serde(rename = "authorizationUrl")]
        authorization_url: String,
    },
    AlreadyConnected,
    AuthorizationNotRequested,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCardDecisionInput {
    pub bot_id: Id,
    pub server_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerAccessInput {
    pub all_bots: bool,
    #[serde(default)]
    pub bot_ids: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerEditInput {
    pub id: Id,
    pub config: McpServerConfigInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPermissionTool {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionBeginInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector_id: Option<String>,
    pub provider: String,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionBeginOutput {
    pub connection_id: Id,
    pub authorization_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UrlOutput {
    pub url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRuleSetMatchKind {
    Tool,
    Connector,
    Site,
    ConnectionTool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRuleSetInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_target: Option<EffectiveApprovalTarget>,
    pub effect: ActionApprovalEffect,
    pub match_kind: ApprovalRuleSetMatchKind,
    pub match_value: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRuleRemoveInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_target: Option<EffectiveApprovalTarget>,
    pub id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoReviewSetInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_target: Option<EffectiveApprovalTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_approvals: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalEffectiveOutput {
    pub target: EffectiveApprovalTarget,
    pub rules: Vec<ActionApprovalRule>,
    pub mode: ApprovalMode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrustSiteInput {
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrustSiteOutput {
    pub site: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoveTrustedSiteInput {
    pub site: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketplaceCatalogInput {
    #[serde(default)]
    pub query: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillDirectorySearchInput {
    pub query: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillDirectorySearchOutput {
    pub results: Vec<SkillDirectoryEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubmissionsInput {
    #[serde(default = "default_pending_status")]
    pub status: PluginSubmissionStatus,
}

fn default_pending_status() -> PluginSubmissionStatus {
    PluginSubmissionStatus::Pending
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceFlowBeginInput {
    #[serde(rename = "presetId")]
    pub preset_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceFlowBeginOutput {
    pub session_token: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: i64,
    pub interval: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceFlowPollInput {
    #[serde(rename = "sessionToken")]
    pub session_token: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeviceFlowPollOutput {
    Pending,
    SlowDown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval: Option<i64>,
    },
    Expired,
    Denied,
    Connected {
        install: Box<CapabilityInstall>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSearchInput {
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub use_public_catalog: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogSearchOutput {
    pub enabled: bool,
    pub results: Vec<IntegrationCatalogResult>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityInstallRpcKind {
    Skill,
    Plugin,
    Mcp,
    Api,
    Graphql,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityInstallRpcInput {
    pub kind: CapabilityInstallRpcKind,
    pub name: String,
    pub source: String,
    #[serde(default)]
    pub config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_parts: Option<Vec<PluginPart>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginPartsInput {
    pub id: Id,
    pub parts: Vec<PluginPart>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginPartsOutput {
    pub install: Option<CapabilityInstall>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginPreviewRpcInput {
    pub source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpOAuthClientKind {
    Mobile,
    Exact,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConnectInput {
    pub name: String,
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<McpOAuthClientKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captures_loopback: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConnectOutput {
    pub server: McpServer,
    pub sign_in: McpOAuthBeginOutput,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCreateForBotsInput {
    pub config: McpServerConfigInput,
    pub bot_ids: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerSecretUpdateInput {
    pub id: Id,
    pub secret: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerSaveInput {
    #[serde(flatten)]
    pub edit: McpServerEditInput,
    pub access: McpServerAccessInput,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpServerIdInput {
    pub id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerAgentsInput {
    pub id: Id,
    #[serde(flatten)]
    pub access: McpServerAccessInput,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerAgentsOutput {
    pub server: McpServer,
    pub assignments: Vec<BotMcpServer>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpDefaultClientRemoveInput {
    pub issuer: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssignmentsBotInput {
    #[serde(rename = "botId")]
    pub bot_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignmentEntryInput {
    pub server_id: Id,
    #[serde(default = "default_true")]
    pub allow_all_tools: bool,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignmentsReplaceInput {
    pub bot_id: Id,
    pub assignments: Vec<AssignmentEntryInput>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthCardRef {
    pub bot_id: Id,
    pub thread_id: Id,
    pub message_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthBeginRpcInput {
    pub server_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<McpOAuthCardRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<McpOAuthClientKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captures_loopback: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthCompleteInput {
    pub session_id: Id,
    pub code: String,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectionsCatalogInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "connectorId")]
    pub connector_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionCompleteInput {
    pub connection_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionRenameInput {
    pub connection_id: Id,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionToolsInput {
    pub connector_id: String,
    pub provider: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectionIdInput {
    #[serde(rename = "connectionId")]
    pub connection_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingStartInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessagingCompleteInput {
    pub state: String,
    pub code: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessagingStatusInput {
    #[serde(
        rename = "includeLinkableBots",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub include_linkable_bots: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingLinkStartOutput {
    pub code: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingSetBotInput {
    pub identity_id: Id,
    pub bot_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingInstallationRefInput {
    pub id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingChannelRespondInput {
    pub membership_id: Id,
    pub accept: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagingConnectionRespondInput {
    pub connection_id: Id,
    pub accept: bool,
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
    fn connection_mcp_and_tool_question_round_trip() {
        let json = r#"{"id":"c1","connectorId":"slack","provider":"slack","displayName":"Slack","status":"connected","capabilities":[],"createdAt":"2026-01-01T00:00:00Z"}"#;
        let wire = round_trip(serde_json::from_str::<Connection>(json).unwrap());
        assert!(wire.contains(r#""connectorId":"slack""#), "{wire}");
        let question: ToolQuestion = serde_json::from_str(
            r#"{"source":"CRM","message":"Need details","fields":[{"type":"text","name":"email","label":"Email","required":true,"format":"email","maxLength":200}]}"#,
        )
        .unwrap();
        round_trip(question);
        assert!(is_agent_import_path("notes/todo.md"));
        assert!(is_agent_import_path("openclaw.json"));
        assert!(!is_agent_import_path("../secret.md"));
        assert_eq!(vault_kind("command"), VaultKind::Variable);
        assert!(!has_vault_access(VaultKind::Contact));
    }

    #[test]
    fn mcp_server_and_import_plan_round_trip() {
        let json = r#"{"id":"s1","spaceId":"sp1","slug":"gh","name":"GitHub","description":"","transport":"streamable_http","endpoint":"https://example.com/mcp","command":null,"hasArgs":false,"envKeys":[],"fileKeys":[],"headerKeys":[],"hasSecret":false,"oauthStatus":"none","oauthClientId":null,"health":{"status":"ok","message":null,"toolCount":3,"checkedAt":null},"enabled":true,"revision":1,"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z"}"#;
        let wire = round_trip(serde_json::from_str::<McpServer>(json).unwrap());
        assert!(wire.contains(r#""oauthStatus":"none""#), "{wire}");
        let plan: AgentImportPlan = serde_json::from_str(
            r#"{"source":"document","suggestedName":"Bot","instructions":[],"memory":[],"skills":[],"model":null,"mcpServers":[],"routines":[],"apiKeys":[],"skipped":[]}"#,
        )
        .unwrap();
        round_trip(plan);
        let result: VaultImportResult = serde_json::from_str(
            r#"{"added":1,"skipped":{"notHttps":0,"noPassword":0,"duplicate":0,"invalid":0,"limit":0},"notSaved":[]}"#,
        )
        .unwrap();
        round_trip(result);
    }
}
