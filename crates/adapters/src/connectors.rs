//! TS source (spec, wins on conflict): ~/projects/rakazo/packages/adapters/src/mcp/remote-mcp.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/mcp/mcp-transport.ts (stdio policy)
//! TS source: ~/projects/rakazo/packages/adapters/src/mcp/mcp-connector.ts (stdio timeouts)
//! TS source: ~/projects/rakazo/packages/adapters/src/mcp/mcp-connector.tool-definition.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/integrations/connector-registry.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/integrations/integration-provider-settings.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/integration/composio/composio-connector.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/integration/pipedream/pipedream-connector.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/assembly/run-runtime.ts (env names)
//! Templates (adapted): ~/projects/nod-agents-rs/crates/nod-providers/src/composio_provider.rs
//! (descriptor/settings shape), TS `composio-fake.ts` + `third-party-connector-emulator.ts`
//! (the fake/emulator twin every live connector ships beside).
//!
//! Scope is descriptors only: env/settings resolution, the stdio allowlist
//! shape, tool caps, and tool-search request builders. No session, HTTP, or
//! process is started here; [`FakeConnector`] is the offline twin and the
//! live transports land behind these descriptors in later waves. Env var
//! names are unchanged from TS.

use std::collections::HashMap;
use std::fmt;

use serde_json::{Value, json};

use crate::agent_runtime::{ConnectorTool, ToolSearchHit, ToolSearchNext, ToolSearchRequest};

/// TS `DEFAULT_MAX_MCP_TOOLS` (remote-mcp.ts): one server lists at most
/// this many tools per run. Env override: `MCP_MAX_TOOLS`.
pub const MAX_TOOLS: usize = 250;
/// TS `DEFAULT_MAX_MCP_PAGES`. Env override: `MCP_MAX_PAGES`.
pub const MAX_PAGES: u64 = 20;
/// TS `DEFAULT_MCP_STDIO_STARTUP_TIMEOUT_MS` (30s). Env: `MCP_STDIO_STARTUP_TIMEOUT_MS`.
pub const DEFAULT_MCP_STDIO_STARTUP_TIMEOUT_MS: u64 = 30_000;
/// TS `DEFAULT_MCP_STDIO_IDLE_MS` (15m). Env: `MCP_STDIO_IDLE_MS` (0 allowed).
pub const DEFAULT_MCP_STDIO_IDLE_MS: u64 = 15 * 60_000;
/// TS `DEFAULT_MCP_INSTALL_TIMEOUT_MS` (180s). Env: `MCP_STDIO_INSTALL_TIMEOUT_MS`.
pub const DEFAULT_MCP_STDIO_INSTALL_TIMEOUT_MS: u64 = 180_000;
/// TS `DEFAULT_MCP_DISCOVERY_TIMEOUT_MS` (20s). Env: `MCP_DISCOVERY_TIMEOUT_MS` (0 allowed).
pub const DEFAULT_MCP_DISCOVERY_TIMEOUT_MS: u64 = 20_000;
/// TS `MCP_TIMEOUT_MS`: connect/list waits (30s).
pub const MCP_TIMEOUT_MS: u64 = 30_000;
/// TS `MCP_TOOL_TIMEOUT_MS`: a tool call may go this long without progress (6m).
pub const MCP_TOOL_TIMEOUT_MS: u64 = 6 * 60_000;
/// TS `DISCOVERY_BACKOFF_MS` / `DISCOVERY_BACKOFF_MAX_MS` (30s doubling to 5m).
pub const DISCOVERY_BACKOFF_MS: u64 = 30_000;
pub const DISCOVERY_BACKOFF_MAX_MS: u64 = 5 * 60_000;
/// TS `RECONNECT_BACKOFF_MS` (60m): credentials/config failures wait longer.
pub const RECONNECT_BACKOFF_MS: u64 = 60 * 60_000;

/// TS `MAX_PIPEDREAM_RESPONSE_BYTES` (2 MiB).
pub const MAX_PIPEDREAM_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// TS `API_BASE` (pipedream-connector.ts).
pub const PIPEDREAM_API_BASE: &str = "https://api.pipedream.com";
/// TS `MCP_ENDPOINT` (pipedream-connector.ts).
pub const PIPEDREAM_MCP_ENDPOINT: &str = "https://remote.mcp.pipedream.net/v3";

/// The connector a request names when it names none. Stored cards and
/// older clients predate connector ids, so this cannot change.
/// TS `DEFAULT_CONNECTOR_ID`.
pub const DEFAULT_CONNECTOR_ID: &str = "composio";
/// TS `UNAVAILABLE_TOOL`: route name of the stand-in for a server whose
/// discovery failed.
pub const UNAVAILABLE_TOOL: &str = "__rakazo_unavailable";

/// Env var names, unchanged from TS (`runRuntimeEnvFromProcess`).
pub mod env {
    pub const MCP_MAX_TOOLS: &str = "MCP_MAX_TOOLS";
    pub const MCP_MAX_PAGES: &str = "MCP_MAX_PAGES";
    pub const MCP_STDIO_ENABLED: &str = "MCP_STDIO_ENABLED";
    pub const MCP_STDIO_ALLOWED_COMMANDS: &str = "MCP_STDIO_ALLOWED_COMMANDS";
    pub const MCP_STDIO_STARTUP_TIMEOUT_MS: &str = "MCP_STDIO_STARTUP_TIMEOUT_MS";
    pub const MCP_STDIO_IDLE_MS: &str = "MCP_STDIO_IDLE_MS";
    pub const MCP_STDIO_INSTALL_TIMEOUT_MS: &str = "MCP_STDIO_INSTALL_TIMEOUT_MS";
    pub const MCP_DISCOVERY_TIMEOUT_MS: &str = "MCP_DISCOVERY_TIMEOUT_MS";
    pub const MCP_ALLOW_PRIVATE_ENDPOINT: &str = "MCP_ALLOW_PRIVATE_ENDPOINT";
    pub const COMPOSIO_API_KEY: &str = "COMPOSIO_API_KEY";
    pub const PIPEDREAM_CLIENT_ID: &str = "PIPEDREAM_CLIENT_ID";
    pub const PIPEDREAM_CLIENT_SECRET: &str = "PIPEDREAM_CLIENT_SECRET";
    pub const PIPEDREAM_PROJECT_ID: &str = "PIPEDREAM_PROJECT_ID";
    pub const PIPEDREAM_ENVIRONMENT: &str = "PIPEDREAM_ENVIRONMENT";
}

/// A read-only env source. Tests pass a map so nothing mutates the
/// process environment (and stays offline and parallel-safe).
pub type EnvMap = HashMap<String, String>;

fn env_value<'a>(env: &'a EnvMap, name: &str) -> Option<&'a str> {
    env.get(name).map(|v| v.as_str())
}

/// The process env as an [`EnvMap`]. Used only at composition roots.
pub fn process_env() -> EnvMap {
    std::env::vars().collect()
}

/// TS `positiveIntegerOrDefault`: a safe positive integer, else fallback.
fn positive_integer_or_default(raw: Option<&str>, fallback: u64) -> u64 {
    match raw.and_then(|v| v.trim().parse::<i64>().ok()) {
        Some(parsed) if parsed > 0 => parsed as u64,
        _ => fallback,
    }
}

/// TS `positiveInteger(value, true)`: like above but 0 is accepted.
fn positive_integer_or_zero(raw: Option<&str>, fallback: u64) -> u64 {
    match raw.and_then(|v| v.trim().parse::<i64>().ok()) {
        Some(parsed) if parsed >= 0 => parsed as u64,
        _ => fallback,
    }
}

/// Remote MCP listing caps (remote-mcp.ts `listMcpTools`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpLimits {
    pub max_tools: usize,
    pub max_pages: u64,
}

impl Default for McpLimits {
    fn default() -> Self {
        Self {
            max_tools: MAX_TOOLS,
            max_pages: MAX_PAGES,
        }
    }
}

impl McpLimits {
    pub fn from_env(env: &EnvMap) -> Self {
        Self {
            max_tools: positive_integer_or_default(
                env_value(env, env::MCP_MAX_TOOLS),
                MAX_TOOLS as u64,
            ) as usize,
            max_pages: positive_integer_or_default(env_value(env, env::MCP_MAX_PAGES), MAX_PAGES),
        }
    }

    pub fn from_process_env() -> Self {
        Self::from_env(&process_env())
    }
}

/// Truncates a discovered tool list to the shared cap (TS: each page
/// contributes at most `maxTools - tools.length` visible tools).
pub fn cap_tools<T>(tools: Vec<T>, max_tools: usize) -> Vec<T> {
    let mut tools = tools;
    tools.truncate(max_tools);
    tools
}

/// [`cap_tools`] at the default [`MAX_TOOLS`] cap.
pub fn cap_tools_default<T>(tools: Vec<T>) -> Vec<T> {
    cap_tools(tools, MAX_TOOLS)
}

/// TS `connectorActorId` (integrations/connector-accounts.ts): the stateless
/// `rkz_<hmac-sha256 hex>` id a provider keys a person's connections by —
/// over `organization:<org>` when an organization is present (non-empty,
/// mirroring JS truthiness), else `<space>:<user>`. Changing it orphans
/// the person's provider connections, so the bytes must match TS exactly.
pub fn connector_actor_id(
    identity_secret: &str,
    organization_id: Option<&str>,
    space_id: &str,
    user_id: &str,
) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let message = match organization_id.filter(|org| !org.is_empty()) {
        Some(org) => format!("organization:{org}"),
        None => format!("{space_id}:{user_id}"),
    };
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(identity_secret.as_bytes())
        .expect("HMAC accepts keys of any length");
    mac.update(message.as_bytes());
    let hex: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("rkz_{hex}")
}

/// Stdio launch timings (mcp-connector.ts `mcpStdioOptionsFromEnv`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpStdioTimings {
    pub install_timeout_ms: u64,
    pub startup_timeout_ms: u64,
    pub idle_ms: u64,
    pub discovery_timeout_ms: u64,
}

impl Default for McpStdioTimings {
    fn default() -> Self {
        Self {
            install_timeout_ms: DEFAULT_MCP_STDIO_INSTALL_TIMEOUT_MS,
            startup_timeout_ms: DEFAULT_MCP_STDIO_STARTUP_TIMEOUT_MS,
            idle_ms: DEFAULT_MCP_STDIO_IDLE_MS,
            discovery_timeout_ms: DEFAULT_MCP_DISCOVERY_TIMEOUT_MS,
        }
    }
}

impl McpStdioTimings {
    pub fn from_env(env: &EnvMap) -> Self {
        Self {
            install_timeout_ms: positive_integer_or_default(
                env_value(env, env::MCP_STDIO_INSTALL_TIMEOUT_MS),
                DEFAULT_MCP_STDIO_INSTALL_TIMEOUT_MS,
            ),
            startup_timeout_ms: positive_integer_or_default(
                env_value(env, env::MCP_STDIO_STARTUP_TIMEOUT_MS),
                DEFAULT_MCP_STDIO_STARTUP_TIMEOUT_MS,
            ),
            idle_ms: positive_integer_or_zero(
                env_value(env, env::MCP_STDIO_IDLE_MS),
                DEFAULT_MCP_STDIO_IDLE_MS,
            ),
            discovery_timeout_ms: positive_integer_or_zero(
                env_value(env, env::MCP_DISCOVERY_TIMEOUT_MS),
                DEFAULT_MCP_DISCOVERY_TIMEOUT_MS,
            ),
        }
    }
}

/// Deployment stdio settings, as `MCP_STDIO_ENABLED` and
/// `MCP_STDIO_ALLOWED_COMMANDS` set them (mcp-transport.ts).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpStdioPolicy {
    pub stdio_enabled: bool,
    pub allowed_commands: Vec<String>,
}

impl McpStdioPolicy {
    pub fn from_env(env: &EnvMap) -> Self {
        Self {
            stdio_enabled: env_value(env, env::MCP_STDIO_ENABLED) == Some("true"),
            allowed_commands: env_value(env, env::MCP_STDIO_ALLOWED_COMMANDS)
                .unwrap_or_default()
                .split(',')
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect(),
        }
    }

    pub fn from_process_env() -> Self {
        Self::from_env(&process_env())
    }
}

/// TS `mcpStdioAvailable`: stdio needs the flag and a non-empty allowlist.
pub fn mcp_stdio_available(policy: &McpStdioPolicy) -> bool {
    policy.stdio_enabled && !policy.allowed_commands.is_empty()
}

/// TS `isAllowedStdioCommand`: exact membership after trimming.
pub fn is_allowed_stdio_command(command: &str, allowed: &[String]) -> bool {
    let trimmed = command.trim();
    !trimmed.is_empty() && allowed.iter().any(|a| a == trimmed)
}

fn basename(command: &str) -> &str {
    let trimmed = command.trim();
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}

fn has_runner_suffix(base: &str, names: &[&str], suffixes: &[&str]) -> bool {
    let lower = base.to_lowercase();
    names.iter().any(|name| {
        lower == *name
            || suffixes.iter().any(|suffix| {
                lower
                    .strip_suffix(&format!(".{suffix}"))
                    .is_some_and(|stem| stem == *name)
            })
    })
}

/// TS `isNpxCommand`: `npx[.cmd|.exe]` as the basename, case-insensitive.
pub fn is_npx_command(command: &str) -> bool {
    has_runner_suffix(basename(command), &["npx"], &["cmd", "exe"])
}

/// TS `isPackageRunnerCommand`: package managers/runners that fetch and
/// run packages Rakazo cannot vet (npm, pnpm, yarn, bun, deno, uv, …).
pub fn is_package_runner_command(command: &str) -> bool {
    has_runner_suffix(
        basename(command),
        &[
            "npm", "pnpm", "pnpx", "yarn", "yarnpkg", "corepack", "bun", "bunx", "deno", "uv",
            "uvx", "pipx",
        ],
        &["cmd", "exe", "ps1"],
    )
}

const PACKAGE_RUNNER_REFUSAL: &str = "Only npx can launch packages here";

/// TS `mcpStdioRefusal`: why this deployment cannot run a stdio server
/// with `command`, or `None` when it can.
pub fn mcp_stdio_refusal(command: &str, policy: &McpStdioPolicy) -> Option<String> {
    if !mcp_stdio_available(policy) {
        return Some("Stdio MCP servers aren't available here".to_string());
    }
    if !is_allowed_stdio_command(command, &policy.allowed_commands) {
        return Some("This stdio command isn't allowed here".to_string());
    }
    if is_package_runner_command(command) {
        return Some(PACKAGE_RUNNER_REFUSAL.to_string());
    }
    None
}

/// A stdio server launch descriptor (TS `McpStdioOptions`): command,
/// args, cwd, and env — env keys filtered to `[A-Za-z_][A-Za-z0-9_]*`
/// exactly as `stdioParams` does. Nothing is launched here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpStdioDescriptor {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    /// A bin path Rakazo's installer issued; when present it replaces
    /// `command` (the allowlist still applies to `command`).
    pub installed_bin: Option<String>,
}

impl McpStdioDescriptor {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: HashMap::new(),
            installed_bin: None,
        }
    }

    /// Keeps only env entries whose keys are valid shell identifiers.
    pub fn with_env(mut self, env: HashMap<String, String>) -> Self {
        self.env = env
            .into_iter()
            .filter(|(key, _)| is_valid_env_key(key))
            .collect();
        self
    }

    /// The effective launch command: the installed bin when present.
    pub fn effective_command(&self) -> &str {
        self.installed_bin.as_deref().unwrap_or(&self.command)
    }

    /// TS `stdioParams` refusals, in order: deployment policy, allowlist,
    /// package runners, then the npx-only-installed-bin rule.
    pub fn validate(&self, policy: &McpStdioPolicy) -> Result<(), String> {
        if let Some(refusal) = mcp_stdio_refusal(&self.command, policy) {
            return Err(refusal);
        }
        if self.installed_bin.is_none() && is_npx_command(&self.command) {
            return Err("npx only launches a package bin Rakazo installed".to_string());
        }
        Ok(())
    }
}

fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Connector capabilities shared by the managed providers
/// (TS `ConnectorRegistry.describe` / provider `describe()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectorCapabilities {
    pub discover: bool,
    pub oauth: bool,
    pub secrets_brokered: bool,
}

impl ConnectorCapabilities {
    pub const MANAGED: Self = Self {
        discover: true,
        oauth: true,
        secrets_brokered: true,
    };
}

/// A connector provider descriptor: identity and capabilities only.
/// TS `AdapterDescriptor<ConnectorProviderCapabilities>` per provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorDescriptor {
    pub id: String,
    pub contract_version: String,
    pub adapter_version: String,
    pub capabilities: ConnectorCapabilities,
}

impl ConnectorDescriptor {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            contract_version: "1".to_string(),
            adapter_version: "0.1.0".to_string(),
            capabilities: ConnectorCapabilities::MANAGED,
        }
    }
}

/// TS `mcpToolName` (mcp-tool-permissions.ts).
pub fn mcp_tool_name(slug: &str, tool_name: &str) -> String {
    format!("mcp__{slug}__{tool_name}")
}

/// Where a connector tool call routes (TS `ConnectorTool.route`, carried
/// beside the tool here because the runtime `ConnectorTool` has no route
/// field yet).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorRoute {
    pub connector_id: String,
    pub resource_id: Option<String>,
    /// TS `resourceRevision` (server revision the tool was listed under).
    pub resource_revision: Option<u64>,
    pub tool_name: String,
    pub catalog_group: Option<String>,
}

/// TS `unavailableTool` (mcp-connector.tool-definition.ts): the stand-in
/// for an assigned server whose tools could not be listed, so the model
/// can say why instead of concluding it is not assigned. The 400-char
/// brief keeps the reason bounded.
pub fn unavailable_tool(
    slug: &str,
    server_name: &str,
    server_id: &str,
    revision: u64,
    reason: &str,
    catalog_group: Option<String>,
) -> (ConnectorTool, ConnectorRoute) {
    let brief = if reason.chars().count() > 400 {
        let cut: String = reason.chars().take(400).collect();
        format!("{cut}...")
    } else {
        reason.to_string()
    };
    let tool = ConnectorTool {
        name: mcp_tool_name(slug, "unavailable"),
        previous_name: None,
        description: format!(
            "The MCP server \"{server_name}\" is assigned to you but is unavailable right now, so none of its tools can be used. Reason: {brief}. Tell the user it failed to start rather than saying it is not assigned. Calling this tool returns the same error."
        ),
        input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        read_only: Some(true),
        label: None,
    };
    let route = ConnectorRoute {
        connector_id: "mcp".to_string(),
        resource_id: Some(server_id.to_string()),
        resource_revision: Some(revision),
        tool_name: UNAVAILABLE_TOOL.to_string(),
        catalog_group,
    };
    (tool, route)
}

/// Composio settings (TS `ComposioConnector({ apiKey })` from
/// `COMPOSIO_API_KEY`; the persisted-config shape in
/// integration-provider-settings.ts is `{ provider: "composio", apiKey }`).
/// The key is never Debug-formatted.
#[derive(Clone, PartialEq, Eq)]
pub struct ComposioSettings {
    api_key: Option<String>,
}

impl ComposioSettings {
    pub fn from_env(env: &EnvMap) -> Self {
        Self {
            api_key: env_value(env, env::COMPOSIO_API_KEY)
                .filter(|v| !v.trim().is_empty())
                .map(str::to_string),
        }
    }

    pub fn from_process_env() -> Self {
        Self::from_env(&process_env())
    }

    pub fn new(api_key: impl Into<String>) -> Self {
        let key = api_key.into();
        Self {
            api_key: if key.trim().is_empty() {
                None
            } else {
                Some(key)
            },
        }
    }

    /// TS `isComposioEnabled`: a key is configured (the TS test-runtime
    /// exclusion has no Rust twin here).
    pub fn is_enabled(&self) -> bool {
        self.api_key.as_deref().is_some_and(|k| !k.is_empty())
    }

    pub fn has_api_key(&self) -> bool {
        self.is_enabled()
    }

    pub fn descriptor(&self) -> ConnectorDescriptor {
        ConnectorDescriptor::new(DEFAULT_CONNECTOR_ID)
    }
}

impl fmt::Debug for ComposioSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ComposioSettings")
            .field("api_key_present", &self.has_api_key())
            .finish()
    }
}

/// Pipedream environment (TS `pipedreamConfigFromEnv`): only the exact
/// value `"production"` selects production; anything else is development.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PipedreamEnvironment {
    Production,
    #[default]
    Development,
}

impl PipedreamEnvironment {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Development => "development",
        }
    }

    fn from_env_value(raw: Option<&str>) -> Self {
        if raw == Some("production") {
            Self::Production
        } else {
            Self::Development
        }
    }
}

/// Pipedream settings (TS `PipedreamConnectorConfig` minus the identity
/// secret, which stays with the secrets layer; pass it to `is_enabled`).
/// Secrets are never Debug-formatted.
#[derive(Clone, PartialEq, Eq)]
pub struct PipedreamSettings {
    pub client_id: String,
    client_secret: Option<String>,
    pub project_id: String,
    pub environment: PipedreamEnvironment,
}

impl PipedreamSettings {
    pub fn from_env(env: &EnvMap) -> Self {
        Self {
            client_id: env_value(env, env::PIPEDREAM_CLIENT_ID)
                .unwrap_or_default()
                .to_string(),
            client_secret: env_value(env, env::PIPEDREAM_CLIENT_SECRET)
                .filter(|v| !v.is_empty())
                .map(str::to_string),
            project_id: env_value(env, env::PIPEDREAM_PROJECT_ID)
                .unwrap_or_default()
                .to_string(),
            environment: PipedreamEnvironment::from_env_value(env_value(
                env,
                env::PIPEDREAM_ENVIRONMENT,
            )),
        }
    }

    pub fn from_process_env() -> Self {
        Self::from_env(&process_env())
    }

    pub fn has_client_secret(&self) -> bool {
        self.client_secret.as_deref().is_some_and(|s| !s.is_empty())
    }

    /// TS `isPipedreamEnabled`: every field plus the identity secret.
    pub fn is_enabled(&self, identity_secret: &str) -> bool {
        !self.client_id.is_empty()
            && self.has_client_secret()
            && !self.project_id.is_empty()
            && !identity_secret.is_empty()
    }

    pub fn descriptor(&self) -> ConnectorDescriptor {
        ConnectorDescriptor::new("pipedream")
    }

    pub fn api_base(&self) -> &'static str {
        PIPEDREAM_API_BASE
    }

    pub fn mcp_endpoint(&self) -> &'static str {
        PIPEDREAM_MCP_ENDPOINT
    }
}

impl fmt::Debug for PipedreamSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipedreamSettings")
            .field("client_id", &self.client_id)
            .field("client_secret_present", &self.has_client_secret())
            .field("project_id", &self.project_id)
            .field("environment", &self.environment)
            .finish()
    }
}

/// MCP deployment settings: listing caps, stdio policy/timings, and the
/// private-endpoint escape (`MCP_ALLOW_PRIVATE_ENDPOINT === "true"`).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct McpSettings {
    pub limits: McpLimits,
    pub stdio_policy: McpStdioPolicy,
    pub stdio_timings: McpStdioTimings,
    pub allow_private_endpoint: bool,
}

impl McpSettings {
    pub fn from_env(env: &EnvMap) -> Self {
        Self {
            limits: McpLimits::from_env(env),
            stdio_policy: McpStdioPolicy::from_env(env),
            stdio_timings: McpStdioTimings::from_env(env),
            allow_private_endpoint: env_value(env, env::MCP_ALLOW_PRIVATE_ENDPOINT) == Some("true"),
        }
    }

    pub fn from_process_env() -> Self {
        Self::from_env(&process_env())
    }

    pub fn descriptor(&self) -> ConnectorDescriptor {
        ConnectorDescriptor::new("mcp")
    }
}

/// Descriptor registry (TS `ConnectorRegistry`): duplicate ids are an
/// error at registration, and an unnamed connector means
/// [`DEFAULT_CONNECTOR_ID`].
#[derive(Clone, Debug, Default)]
pub struct ConnectorRegistry {
    descriptors: HashMap<String, ConnectorDescriptor>,
}

impl ConnectorRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// TS: `Duplicate connector id <id>`.
    pub fn register(&mut self, descriptor: ConnectorDescriptor) -> Result<(), String> {
        if self.descriptors.contains_key(&descriptor.id) {
            return Err(format!("Duplicate connector id {}", descriptor.id));
        }
        self.descriptors.insert(descriptor.id.clone(), descriptor);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&ConnectorDescriptor> {
        self.descriptors.get(id)
    }

    /// The named connector, or the default when unnamed (or absent).
    pub fn resolve(&self, id: Option<&str>) -> Option<&ConnectorDescriptor> {
        match id {
            Some(id) => self.descriptors.get(id),
            None => self.descriptors.get(DEFAULT_CONNECTOR_ID),
        }
    }

    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.descriptors.keys().cloned().collect();
        ids.sort();
        ids
    }

    pub fn len(&self) -> usize {
        self.descriptors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }
}

/// Builds a `find_tool` word-query request (TS `ToolSearchRequest.Query`):
/// what the model calls for a thing, ranked alongside caller hits.
pub fn build_find_tool_request(
    query: impl Into<String>,
    limit: usize,
    alongside: Vec<ToolSearchHit>,
) -> ToolSearchRequest {
    ToolSearchRequest::Query {
        query: query.into(),
        limit,
        alongside,
    }
}

/// Builds a `find_tool` exact-id request (TS `ToolSearchRequest.Ids`).
pub fn build_find_tool_by_ids(ids: Vec<String>) -> ToolSearchRequest {
    ToolSearchRequest::Ids { ids }
}

/// Offline twin of catalog search over a fixed tool list: every query
/// word must appear in the tool's name, label, or description; hits rank
/// by matched words, then name. This is the emulator search the live
/// catalog replaces — deterministic and network-free.
pub fn search_tools(tools: &[ConnectorTool], query: &str, limit: usize) -> Vec<ToolSearchHit> {
    let words: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let mut scored: Vec<(usize, &ConnectorTool)> = Vec::new();
    for tool in tools {
        let haystack = format!(
            "{} {} {}",
            tool.name.to_lowercase(),
            tool.label.as_deref().unwrap_or_default().to_lowercase(),
            tool.description.to_lowercase()
        );
        let matched = words
            .iter()
            .filter(|w| haystack.contains(w.as_str()))
            .count();
        if words.is_empty() || matched == words.len() {
            scored.push((matched, tool));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    scored.truncate(limit);
    scored
        .into_iter()
        .map(|(_, tool)| ToolSearchHit {
            id: tool.name.clone(),
            name: tool.name.clone(),
            description: tool.description.clone(),
            next: ToolSearchNext::UseTool,
            matched_name: None,
            input_schema: Some(tool.input_schema.clone()),
            details: None,
            connector_id: None,
        })
        .collect()
}

/// The canned catalog the fake connector serves (TS `composio-fake.ts`
/// directory spirit: Gmail/Slack/GitHub shapes, no network).
pub fn emulator_tools() -> Vec<ConnectorTool> {
    let tool = |name: &str, description: &str, read_only: bool, schema: Value| ConnectorTool {
        name: name.to_string(),
        previous_name: None,
        description: description.to_string(),
        input_schema: schema,
        read_only: Some(read_only),
        label: None,
    };
    vec![
        tool(
            "gmail_fetch_emails",
            "Fetch email messages from the connected Gmail mailbox",
            true,
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "max_results": { "type": "integer", "minimum": 1, "maximum": 500 }
                }
            }),
        ),
        tool(
            "gmail_send_email",
            "Send an email from the connected Gmail mailbox",
            false,
            json!({
                "type": "object",
                "properties": {
                    "to": { "type": "string" },
                    "subject": { "type": "string" },
                    "body": { "type": "string" }
                },
                "required": ["to", "subject", "body"]
            }),
        ),
        tool(
            "slack_post_message",
            "Post a message to a Slack channel",
            false,
            json!({
                "type": "object",
                "properties": {
                    "channel_id": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["channel_id", "text"]
            }),
        ),
        tool(
            "github_list_issues",
            "List issues in a GitHub repository",
            true,
            json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "repo": { "type": "string" }
                },
                "required": ["owner", "repo"]
            }),
        ),
    ]
}

/// Fake/emulator connector twin: serves [`emulator_tools`] capped at
/// [`MAX_TOOLS`] and echoes calls, so executor/approval/search flows run
/// fully offline before any live transport exists.
#[derive(Clone, Debug)]
pub struct FakeConnector {
    tools: Vec<ConnectorTool>,
}

impl Default for FakeConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeConnector {
    pub fn new() -> Self {
        Self {
            tools: emulator_tools(),
        }
    }

    pub fn with_tools(tools: Vec<ConnectorTool>) -> Self {
        Self { tools }
    }

    pub fn descriptor(&self) -> ConnectorDescriptor {
        ConnectorDescriptor::new(DEFAULT_CONNECTOR_ID)
    }

    /// Discovery, capped like a live listing.
    pub fn discover(&self) -> Vec<ConnectorTool> {
        cap_tools_default(self.tools.clone())
    }

    /// Offline search (see [`search_tools`]).
    pub fn search(&self, query: &str, limit: usize) -> Vec<ToolSearchHit> {
        search_tools(&self.tools, query, limit)
    }

    /// Echoes the call back as a successful result; unknown tools answer
    /// an error envelope, mirroring the live connectors' shape.
    pub fn execute(&self, tool_name: &str, args: &Value) -> Value {
        if self.tools.iter().any(|t| t.name == tool_name) {
            json!({ "ok": true, "tool": tool_name, "args": args })
        } else {
            json!({ "error": format!("unknown tool {tool_name}") })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn mcp_limits_default_to_250_tools_20_pages() {
        assert_eq!(MAX_TOOLS, 250);
        assert_eq!(McpLimits::default().max_tools, 250);
        assert_eq!(McpLimits::default().max_pages, 20);
        assert_eq!(McpLimits::from_env(&env(&[])), McpLimits::default());
        // Non-positive / non-numeric overrides fall back, like TS.
        let limits = McpLimits::from_env(&env(&[
            (env::MCP_MAX_TOOLS, "0"),
            (env::MCP_MAX_PAGES, "abc"),
        ]));
        assert_eq!(limits, McpLimits::default());
        let limits = McpLimits::from_env(&env(&[
            (env::MCP_MAX_TOOLS, "300"),
            (env::MCP_MAX_PAGES, "5"),
        ]));
        assert_eq!(limits.max_tools, 300);
        assert_eq!(limits.max_pages, 5);
    }

    #[test]
    fn cap_tools_truncates_at_the_cap() {
        let many: Vec<u32> = (0..300).collect();
        assert_eq!(cap_tools_default(many.clone()).len(), 250);
        assert_eq!(cap_tools(many, 3), vec![0, 1, 2]);
    }

    #[test]
    fn stdio_policy_and_timings_from_env() {
        let policy = McpStdioPolicy::from_env(&env(&[
            (env::MCP_STDIO_ENABLED, "true"),
            (env::MCP_STDIO_ALLOWED_COMMANDS, " node , /usr/bin/npx "),
        ]));
        assert!(policy.stdio_enabled);
        assert_eq!(policy.allowed_commands, vec!["node", "/usr/bin/npx"]);
        assert!(mcp_stdio_available(&policy));
        // Only the exact string "true" enables.
        assert!(!McpStdioPolicy::from_env(&env(&[(env::MCP_STDIO_ENABLED, "1")])).stdio_enabled);
        let timings = McpStdioTimings::from_env(&env(&[
            (env::MCP_STDIO_IDLE_MS, "0"),
            (env::MCP_STDIO_STARTUP_TIMEOUT_MS, "5000"),
            (env::MCP_STDIO_INSTALL_TIMEOUT_MS, "-1"),
        ]));
        assert_eq!(timings.idle_ms, 0);
        assert_eq!(timings.startup_timeout_ms, 5000);
        assert_eq!(
            timings.install_timeout_ms,
            DEFAULT_MCP_STDIO_INSTALL_TIMEOUT_MS
        );
    }

    #[test]
    fn stdio_refusals_match_ts_wording() {
        let off = McpStdioPolicy::default();
        assert_eq!(
            mcp_stdio_refusal("node", &off).as_deref(),
            Some("Stdio MCP servers aren't available here")
        );
        let policy = McpStdioPolicy {
            stdio_enabled: true,
            allowed_commands: vec!["node".to_string(), "pnpm".to_string(), "npx".to_string()],
        };
        assert_eq!(
            mcp_stdio_refusal("deno", &policy).as_deref(),
            Some("This stdio command isn't allowed here")
        );
        assert_eq!(
            mcp_stdio_refusal("pnpm", &policy).as_deref(),
            Some("Only npx can launch packages here")
        );
        assert_eq!(mcp_stdio_refusal(" node ", &policy), None);
        assert!(is_npx_command("/usr/local/bin/npx.cmd"));
        assert!(!is_npx_command("npx.ps1"));
        assert!(is_package_runner_command("bunx"));
        // Descriptor validation adds the npx-installed-bin rule.
        let npx = McpStdioDescriptor::new("npx");
        assert!(npx.validate(&policy).unwrap_err().contains("installed"));
        let with_bin = McpStdioDescriptor {
            installed_bin: Some("/pkgs/bin/server".to_string()),
            ..npx
        };
        assert!(with_bin.validate(&policy).is_ok());
        assert_eq!(with_bin.effective_command(), "/pkgs/bin/server");
    }

    #[test]
    fn stdio_descriptor_filters_env_keys() {
        let descriptor = McpStdioDescriptor::new("node").with_env(env(&[
            ("GOOD_KEY", "1"),
            ("bad-key", "2"),
            ("9BAD", "3"),
            ("_OK", "4"),
        ]));
        assert_eq!(descriptor.env.len(), 2);
        assert!(descriptor.env.contains_key("GOOD_KEY"));
        assert!(descriptor.env.contains_key("_OK"));
    }

    #[test]
    fn composio_settings_need_a_key_and_never_debug_it() {
        assert!(!ComposioSettings::from_env(&env(&[])).is_enabled());
        assert!(!ComposioSettings::from_env(&env(&[(env::COMPOSIO_API_KEY, " ")])).is_enabled());
        let settings = ComposioSettings::from_env(&env(&[(env::COMPOSIO_API_KEY, "s3cr3t-key")]));
        assert!(settings.is_enabled());
        assert_eq!(settings.descriptor().id, "composio");
        assert!(!format!("{settings:?}").contains("s3cr3t"));
    }

    #[test]
    fn pipedream_settings_env_rules() {
        let blank = PipedreamSettings::from_env(&env(&[]));
        assert_eq!(blank.environment, PipedreamEnvironment::Development);
        assert!(!blank.is_enabled("identity"));
        let full = PipedreamSettings::from_env(&env(&[
            (env::PIPEDREAM_CLIENT_ID, "cid"),
            (env::PIPEDREAM_CLIENT_SECRET, "shh-secret"),
            (env::PIPEDREAM_PROJECT_ID, "proj"),
            (env::PIPEDREAM_ENVIRONMENT, "production"),
        ]));
        assert_eq!(full.environment, PipedreamEnvironment::Production);
        assert!(full.is_enabled("identity"));
        assert!(!full.is_enabled(""));
        assert!(!format!("{full:?}").contains("shh-secret"));
        assert_eq!(full.mcp_endpoint(), "https://remote.mcp.pipedream.net/v3");
        // Anything but exact "production" is development (TS).
        let staging = PipedreamSettings::from_env(&env(&[(env::PIPEDREAM_ENVIRONMENT, "staging")]));
        assert_eq!(staging.environment, PipedreamEnvironment::Development);
    }

    #[test]
    fn unavailable_tool_shape_matches_ts() {
        let (tool, route) = unavailable_tool(
            "acme",
            "Acme",
            "srv-1",
            7,
            "timed out",
            Some("Acme".to_string()),
        );
        assert_eq!(tool.name, "mcp__acme__unavailable");
        assert_eq!(tool.read_only, Some(true));
        assert!(tool.description.contains("timed out"));
        assert_eq!(route.connector_id, "mcp");
        assert_eq!(route.resource_id.as_deref(), Some("srv-1"));
        assert_eq!(route.resource_revision, Some(7));
        assert_eq!(route.tool_name, UNAVAILABLE_TOOL);
        let long = "x".repeat(500);
        let (tool, _) = unavailable_tool("acme", "Acme", "srv-1", 1, &long, None);
        assert!(
            tool.description
                .contains(&format!("{}...", "x".repeat(400)))
        );
        assert_eq!(mcp_tool_name("acme", "search"), "mcp__acme__search");
    }

    #[test]
    fn registry_lookups_and_default_connector() {
        let mut registry = ConnectorRegistry::new();
        assert!(registry.is_empty());
        registry
            .register(ConnectorDescriptor::new("composio"))
            .unwrap();
        registry
            .register(ConnectorDescriptor::new("pipedream"))
            .unwrap();
        assert_eq!(
            registry.register(ConnectorDescriptor::new("pipedream")),
            Err("Duplicate connector id pipedream".to_string())
        );
        assert_eq!(registry.get("pipedream").unwrap().id, "pipedream");
        assert!(registry.get("nope").is_none());
        assert_eq!(registry.resolve(None).unwrap().id, DEFAULT_CONNECTOR_ID);
        assert_eq!(registry.resolve(Some("pipedream")).unwrap().id, "pipedream");
        assert!(registry.resolve(Some("nope")).is_none());
        assert_eq!(registry.ids(), vec!["composio", "pipedream"]);
    }

    #[test]
    fn tool_search_builders_and_offline_search() {
        let request = build_find_tool_request("send email", 5, Vec::new());
        match request {
            ToolSearchRequest::Query {
                query,
                limit,
                alongside,
            } => {
                assert_eq!(query, "send email");
                assert_eq!(limit, 5);
                assert!(alongside.is_empty());
            }
            other => panic!("expected Query, got {other:?}"),
        }
        match build_find_tool_by_ids(vec!["gmail_send_email".to_string()]) {
            ToolSearchRequest::Ids { ids } => assert_eq!(ids, vec!["gmail_send_email"]),
            other => panic!("expected Ids, got {other:?}"),
        }
        let fake = FakeConnector::new();
        let hits = fake.search("gmail email", 10);
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.next == ToolSearchNext::UseTool));
        assert!(hits.iter().any(|h| h.name == "gmail_send_email"));
        assert!(fake.search("nonexistentthing", 10).is_empty());
        assert_eq!(fake.search("gmail", 1).len(), 1);
    }

    #[test]
    fn fake_connector_is_the_offline_twin() {
        let fake = FakeConnector::new();
        assert_eq!(fake.descriptor().id, "composio");
        let discovered = fake.discover();
        assert_eq!(discovered.len(), emulator_tools().len());
        assert!(discovered.len() <= MAX_TOOLS);
        let ok = fake.execute("gmail_fetch_emails", &json!({ "query": "in:inbox" }));
        assert_eq!(ok["ok"], json!(true));
        assert_eq!(ok["tool"], json!("gmail_fetch_emails"));
        let bad = fake.execute("nope", &json!({}));
        assert!(bad.get("error").is_some());
        // Oversized listings still cap at MAX_TOOLS.
        let big = FakeConnector::with_tools(
            (0..300)
                .map(|i| ConnectorTool {
                    name: format!("t{i}"),
                    previous_name: None,
                    description: "x".to_string(),
                    input_schema: json!({}),
                    read_only: None,
                    label: None,
                })
                .collect(),
        );
        assert_eq!(big.discover().len(), MAX_TOOLS);
    }

    #[test]
    fn connector_actor_id_matches_ts() {
        // node:crypto vectors for TS `connectorActorId`
        // (integrations/connector-accounts.ts:94).
        assert_eq!(
            connector_actor_id("identity-secret-1", Some("org-1"), "space-1", "user-1"),
            "rkz_a95862193a7302fecf029534164c0c9158439853a86cd0ad9bc638dc39da2cbb"
        );
        assert_eq!(
            connector_actor_id("identity-secret-1", None, "space-1", "user-1"),
            "rkz_8f9d8217e79a2546c8eb0bf60d64d7645ef2f2c0ea3b344d5f4dc7addc6714c2"
        );
        // An empty organization id is falsy in JS and falls back to space:user.
        assert_eq!(
            connector_actor_id("identity-secret-1", Some(""), "space-1", "user-1"),
            "rkz_8f9d8217e79a2546c8eb0bf60d64d7645ef2f2c0ea3b344d5f4dc7addc6714c2"
        );
    }

    #[test]
    fn mcp_settings_from_env() {
        let settings = McpSettings::from_env(&env(&[
            (env::MCP_ALLOW_PRIVATE_ENDPOINT, "true"),
            (env::MCP_MAX_TOOLS, "10"),
        ]));
        assert!(settings.allow_private_endpoint);
        assert_eq!(settings.limits.max_tools, 10);
        assert_eq!(settings.descriptor().id, "mcp");
        let off = McpSettings::from_env(&env(&[(env::MCP_ALLOW_PRIVATE_ENDPOINT, "1")]));
        assert!(!off.allow_private_endpoint);
    }
}
