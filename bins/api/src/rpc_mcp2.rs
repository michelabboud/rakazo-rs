//! Wave 9 batch 1 (second module): MCP servers, MCP assignments and OAuth,
//! connection catalog/connections, MCP clients and MCP consent.
//! Procedures (33): `mcp/servers/{list,create,createForBots,
//! createForOrganization,connect,addAccount,update,save,test,tools,agents,
//! remove}`, `mcp/defaultClients/{get,save,remove}`,
//! `mcp/assignments/{list,all,approve,dismiss}`,
//! `mcp/oauth/{begin,complete,disconnect}`, `connections/{catalog,list,
//! begin,complete,reconnectOrganization,rename,revoke,tools}`,
//! `mcpClients/{list,disconnect}`, `mcpConsent`.
//! TS sources: apps/api/src/routes/mcp.ts (+ mcp-server-accounts.ts for
//! `addAccount`), routes/connections.ts, bot-access/api-key-routes.ts
//! (`mcpConsent`/`mcpClients`), contracts integrations-rpc.ts /
//! account-rpc.ts and integrations/{mcp,connections}.ts schemas. Tool
//! listing is capped at 250 (adapters `DEFAULT_MAX_MCP_TOOLS`, remote-mcp.ts).
//!
//! Store: module-scoped in-memory [`McpStore`] seeded like the rpc.rs
//! fixtures (TODO(wave-8+): swap for Postgres stores + actor/space scoping;
//! this module is actor-less like rpc_rrsm, so ownership checks from TS
//! (`personalOrOrganizationItemIn`, managed-org admins) collapse to the
//! single seeded owner and bot ids validate against the fixture roster
//! `bot_fixture_chief` / `bot_fixture_helper`). Connector descriptors and
//! emulator tools come from `rakazo-adapters` behind the [`ConnectorPort`]
//! trait; live MCP probing sits behind [`McpToolProbe`] (seeded impl only —
//! no network, no stdio process is started offline).
//!
//! Secrets never leave the store: inputs may carry `secret`, header/env/
//! file values and OAuth client secrets, but the wire DTO is the contracts
//! `McpServer` redacted shape (`hasSecret`, `*Keys`, `oauthClientId` only),
//! mirroring TS `mcpServerDto`.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_adapters::connectors::{
    ConnectorDescriptor, ConnectorRegistry, DEFAULT_CONNECTOR_ID, FakeConnector, PipedreamSettings,
    cap_tools_default, emulator_tools, search_tools,
};
use rakazo_contracts::{
    account::{McpClientSummary, McpConsentInput, McpConsentOutput},
    ids::Id,
    integrations::{
        AppPermissionTool, AssignmentsBotInput, BotMcpServer, Connection, ConnectionBeginInput,
        ConnectionBeginOutput, ConnectionCatalogItem, ConnectionCompleteInput, ConnectionIdInput,
        ConnectionRenameInput, ConnectionStatus, ConnectionToolsInput, ConnectionsCatalogInput,
        McpCardDecisionInput, McpConnectInput, McpConnectOutput, McpCreateForBotsInput,
        McpDefaultOAuthClient, McpDefaultOAuthClientInput, McpDefaultOAuthClients,
        McpOAuthBeginOutput, McpOAuthBeginRpcInput, McpOAuthCompleteInput, McpOAuthStatus,
        McpServer, McpServerAccessInput, McpServerAccountInput, McpServerAgentsInput,
        McpServerAgentsOutput, McpServerConfigInput, McpServerEditInput, McpServerHealth,
        McpServerHealthStatus, McpServerIdInput, McpServerSaveInput, McpServerSecretUpdateInput,
        McpTransport, OkOutput,
    },
};
use serde_json::{Value, json};

use crate::{
    auth_guard::ActorContext,
    rpc::{ClientErrorKind, RpcError, client_error_status},
    store::InMemoryStore,
};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
const FIXTURE_SPACE_ID: &str = "space_fixture";
/// TS `mcpOAuthCallbackUri(webOrigin)` with the fixture web origin.
const FIXTURE_OAUTH_REDIRECT_URI: &str = "https://rakazo.example/mcp/oauth/callback";
/// TS `MCP_OAUTH_PENDING_MESSAGE` (mcp-servers.ts).
const OAUTH_PENDING_MESSAGE: &str = "Connect this server's account to check it.";
const KNOWN_BOTS: [&str; 2] = ["bot_fixture_chief", "bot_fixture_helper"];
/// TS adapters `DEFAULT_MAX_MCP_TOOLS` (`remote-mcp.ts`): list at most 250.
pub const MAX_MCP_TOOLS: usize = 250;

fn now_string() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn id(value: &str) -> Id {
    Id::new(value.to_owned()).expect("seed id is non-empty without NUL")
}

fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

fn bad(message: impl Into<String>) -> RpcError {
    RpcError::bad_request(message)
}

fn not_found(procedure: &str, kind: &str, entity_id: &str) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: format!("{procedure}: {kind} {entity_id} not found"),
        status: client_error_status(ClientErrorKind::NotFound),
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Conflict),
    }
}

fn validation(message: impl Into<String>) -> RpcError {
    bad(message)
}

// -- Connector / probe seams (rakazo-adapters descriptors behind traits) --

/// One catalog row before the store stamps `connected` from its connections.
#[derive(Clone, Debug)]
pub struct CatalogSeed {
    pub connector_id: String,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub logo: Option<String>,
    pub no_auth: bool,
}

/// Managed-connector surface the connection procedures read: descriptors,
/// catalog rows, app tools and the authorize URL. The seeded impl serves
/// the adapters emulator (`composio` fake + pipedream descriptor) offline.
pub trait ConnectorPort: Send + Sync {
    fn descriptors(&self) -> Vec<ConnectorDescriptor>;
    fn has_connector(&self, connector_id: &str) -> bool {
        self.descriptors().iter().any(|d| d.id == connector_id)
    }
    fn default_connector_id(&self) -> &str {
        DEFAULT_CONNECTOR_ID
    }
    /// Catalog rows for `connector_id` (all connectors when `None`),
    /// narrowed by `query` through the adapters offline tool search.
    fn catalog(&self, query: Option<&str>, connector_id: Option<&str>) -> Vec<CatalogSeed>;
    /// Tools one connected provider exposes (already the port's list; the
    /// store dedupes by approval key and caps at [`MAX_MCP_TOOLS`]).
    fn tools(&self, connector_id: &str, provider: &str) -> Vec<AppPermissionTool>;
    fn authorization_url(&self, connection_id: &str, provider: &str) -> Option<String>;
    fn capabilities(&self, provider: &str) -> Vec<String>;
}

/// MCP server probing seam: list one saved server's tools. `Err` carries
/// the human-readable failure TS records in server health.
pub trait McpToolProbe: Send + Sync {
    fn list_tools(&self, server: &McpServer) -> Result<Vec<AppPermissionTool>, String>;
}

/// Seeded connector port over the adapters registry/emulator shapes.
pub struct SeededConnectorPort;

fn catalog_seeds() -> Vec<CatalogSeed> {
    let seed = |connector_id: &str, slug: &str, name: &str, description: &str, no_auth: bool| {
        CatalogSeed {
            connector_id: connector_id.to_owned(),
            slug: slug.to_owned(),
            name: name.to_owned(),
            description: Some(description.to_owned()),
            logo: None,
            no_auth,
        }
    };
    vec![
        seed(
            DEFAULT_CONNECTOR_ID,
            "gmail",
            "Gmail",
            "Read and send mail from the connected Gmail mailbox",
            false,
        ),
        seed(
            DEFAULT_CONNECTOR_ID,
            "slack",
            "Slack",
            "Post messages to the connected Slack workspace",
            false,
        ),
        seed(
            DEFAULT_CONNECTOR_ID,
            "github",
            "GitHub",
            "List issues and repositories on the connected GitHub account",
            false,
        ),
        seed(
            "pipedream",
            "http-requests",
            "HTTP requests",
            "Send HTTP requests through the connected Pipedream account",
            true,
        ),
    ]
}

impl ConnectorPort for SeededConnectorPort {
    fn descriptors(&self) -> Vec<ConnectorDescriptor> {
        let mut registry = ConnectorRegistry::new();
        let _ = registry.register(FakeConnector::new().descriptor());
        let _ = registry.register(PipedreamSettings::from_process_env().descriptor());
        registry
            .ids()
            .into_iter()
            .filter_map(|connector_id| registry.get(&connector_id).cloned())
            .collect()
    }

    fn catalog(&self, query: Option<&str>, connector_id: Option<&str>) -> Vec<CatalogSeed> {
        let mut rows: Vec<CatalogSeed> = catalog_seeds()
            .into_iter()
            .filter(|row| connector_id.is_none_or(|c| row.connector_id == c))
            .collect();
        if let Some(query) = query.map(str::trim).filter(|q| !q.is_empty()) {
            // Offline catalog search: adapters `search_tools` over the
            // emulator tools keeps a row when a matching tool's provider
            // prefix is the row slug, or the text itself names the row.
            let hits = search_tools(&emulator_tools(), query, MAX_MCP_TOOLS);
            let needle = query.to_lowercase();
            rows.retain(|row| {
                row.name.to_lowercase().contains(&needle)
                    || row.slug.to_lowercase().contains(&needle)
                    || hits.iter().any(|hit| {
                        hit.name
                            .split('_')
                            .next()
                            .is_some_and(|prefix| prefix == row.slug)
                    })
            });
        }
        rows
    }

    fn tools(&self, connector_id: &str, provider: &str) -> Vec<AppPermissionTool> {
        if !self.has_connector(connector_id) {
            return Vec::new();
        }
        let prefix = provider.trim().to_lowercase().replace('-', "_");
        emulator_tools()
            .into_iter()
            .filter(|tool| tool.name.starts_with(&prefix))
            .map(|tool| AppPermissionTool {
                name: tool.name.clone(),
                description: tool.description,
                read_only: tool.read_only,
                approval_key: Some(tool.name),
            })
            .collect()
    }

    fn authorization_url(&self, connection_id: &str, provider: &str) -> Option<String> {
        let no_auth = catalog_seeds()
            .iter()
            .any(|row| row.slug == provider && row.no_auth);
        if no_auth {
            return None;
        }
        Some(format!(
            "https://connect.example/{provider}/authorize?connection={connection_id}"
        ))
    }

    fn capabilities(&self, provider: &str) -> Vec<String> {
        let no_auth = catalog_seeds()
            .iter()
            .any(|row| row.slug == provider && row.no_auth);
        if no_auth {
            vec!["discover".to_owned()]
        } else {
            vec!["discover".to_owned(), "oauth".to_owned()]
        }
    }
}

/// Seeded probe: two tools per server, except the `mail-many` fixture
/// whose 300-tool listing proves the 250 cap.
pub struct SeededMcpProbe;

impl McpToolProbe for SeededMcpProbe {
    fn list_tools(&self, server: &McpServer) -> Result<Vec<AppPermissionTool>, String> {
        if server.slug == "mail-many" {
            return Ok((0..300)
                .map(|n| AppPermissionTool {
                    name: format!("mail_tool_{n}"),
                    description: format!("Mail tool {n}"),
                    read_only: Some(n % 2 == 0),
                    approval_key: Some(format!("mail_tool_{n}")),
                })
                .collect());
        }
        Ok(vec![
            AppPermissionTool {
                name: format!("{}_search", server.slug),
                description: format!("Search with {}", server.name),
                read_only: Some(true),
                approval_key: Some(format!("{}_search", server.slug)),
            },
            AppPermissionTool {
                name: format!("{}_fetch", server.slug),
                description: format!("Fetch with {}", server.name),
                read_only: Some(false),
                approval_key: Some(format!("{}_fetch", server.slug)),
            },
        ])
    }
}

// -- Store ------------------------------------------------------------------

/// One MCP server row plus the private credential material TS keeps in the
/// encrypted secret row. The material fields never serialize: only the
/// contracts DTO (`McpServer`) reaches the wire.
#[derive(Clone, Debug)]
struct ServerRecord {
    server: McpServer,
    secret: Option<String>,
    headers: BTreeMap<String, String>,
    env: BTreeMap<String, String>,
    files: BTreeMap<String, String>,
    has_args: bool,
    oauth_client_secret: Option<String>,
    oauth_scope: Option<String>,
    oauth_authorization_params: Option<String>,
}

impl ServerRecord {
    fn refresh_redaction(&mut self) {
        self.server.header_keys = self.headers.keys().cloned().collect();
        self.server.env_keys = self.env.keys().cloned().collect();
        self.server.file_keys = self.files.keys().cloned().collect();
        self.server.has_args = self.has_args;
        self.server.has_secret = self.secret.is_some()
            || self.oauth_client_secret.is_some()
            || !self.headers.is_empty()
            || !self.env.is_empty();
    }
}

#[derive(Clone, Debug)]
struct DefaultClientRecord {
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
    servers: Vec<String>,
    scope: Option<String>,
    authorization_params: Option<String>,
}

impl DefaultClientRecord {
    fn dto(&self) -> McpDefaultOAuthClient {
        McpDefaultOAuthClient {
            issuer: self.issuer.clone(),
            client_id: self.client_id.clone(),
            secret_saved: self.client_secret.is_some(),
            servers: self.servers.clone(),
            scope: self.scope.clone(),
            authorization_params: self.authorization_params.clone(),
        }
    }
}

#[derive(Clone, Debug)]
struct OAuthSession {
    server_id: Id,
    bot_id: Option<Id>,
    state: String,
}

#[derive(Default)]
struct Inner {
    servers: Vec<ServerRecord>,
    assignments: Vec<BotMcpServer>,
    default_clients: Vec<DefaultClientRecord>,
    connections: Vec<Connection>,
    mcp_clients: Vec<McpClientSummary>,
    oauth_sessions: HashMap<Id, OAuthSession>,
    next_server: u64,
    next_assignment: u64,
    next_connection: u64,
    next_session: u64,
}

/// In-memory MCP/connections store. TODO(wave-8+): Postgres swap behind
/// the same `dispatch` seam, with actor/space scoping.
pub struct McpStore {
    inner: Mutex<Inner>,
    assignments_store: Option<Arc<InMemoryStore>>,
    connectors: Arc<dyn ConnectorPort>,
    probe: Arc<dyn McpToolProbe>,
}

impl Default for McpStore {
    fn default() -> Self {
        Self::new_seeded()
    }
}

impl McpStore {
    pub fn new_seeded() -> Self {
        Self::with_ports(Arc::new(SeededConnectorPort), Arc::new(SeededMcpProbe))
    }

    /// Store over caller-owned connector/probe seams (tests, live swap).
    pub fn with_ports(connectors: Arc<dyn ConnectorPort>, probe: Arc<dyn McpToolProbe>) -> Self {
        Self {
            inner: Mutex::new(seed_inner()),
            assignments_store: None,
            connectors,
            probe,
        }
    }

    pub(crate) fn with_memory_assignments(mut self, store: Arc<InMemoryStore>) -> Self {
        self.assignments_store = Some(store);
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn health(
    status: McpServerHealthStatus,
    message: Option<String>,
    tool_count: Option<i64>,
) -> McpServerHealth {
    McpServerHealth {
        status,
        message,
        code: None,
        tool_count,
        checked_at: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn seed_server(
    server_id: &str,
    slug: &str,
    name: &str,
    transport: McpTransport,
    endpoint: Option<&str>,
    command: Option<&str>,
    oauth_status: McpOAuthStatus,
    health_status: McpServerHealthStatus,
    tool_count: Option<i64>,
) -> ServerRecord {
    let mut record = ServerRecord {
        server: McpServer {
            id: id(server_id),
            space_id: id(FIXTURE_SPACE_ID),
            install_id: None,
            slug: slug.to_owned(),
            name: name.to_owned(),
            description: String::new(),
            transport,
            endpoint: endpoint.map(str::to_owned),
            logo: None,
            command: command.map(str::to_owned),
            has_args: false,
            env_keys: Vec::new(),
            file_keys: Vec::new(),
            header_keys: Vec::new(),
            has_secret: false,
            oauth_status,
            oauth_client_id: None,
            oauth_authorization_server: None,
            oauth_redirect_uri: None,
            account_of_id: None,
            health: health(health_status, None, tool_count),
            enabled: true,
            verbatim_results: false,
            revision: 1,
            availability: None,
            all_bots: Some(true),
            organization: None,
            manageable: Some(true),
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        },
        secret: None,
        headers: BTreeMap::new(),
        env: BTreeMap::new(),
        files: BTreeMap::new(),
        has_args: false,
        oauth_client_secret: None,
        oauth_scope: None,
        oauth_authorization_params: None,
    };
    record.refresh_redaction();
    record
}

fn seed_inner() -> Inner {
    let mut docs = seed_server(
        "mcp_server_fixture_docs",
        "docs",
        "Docs",
        McpTransport::StreamableHttp,
        Some("https://docs.example.com/mcp"),
        None,
        McpOAuthStatus::None,
        McpServerHealthStatus::Ok,
        Some(2),
    );
    docs.headers
        .insert("Authorization".to_owned(), "Bearer seed-secret".to_owned());
    docs.secret = Some("seed-static-secret".to_owned());
    docs.refresh_redaction();

    let mut mail = seed_server(
        "mcp_server_fixture_mail",
        "mail-many",
        "Mail (many tools)",
        McpTransport::Sse,
        Some("https://mail.example.com/sse"),
        None,
        McpOAuthStatus::Connected,
        McpServerHealthStatus::Ok,
        Some(250),
    );
    mail.oauth_client_id_set("fixture-mail-client");
    mail.secret = Some("seed-mail-secret".to_owned());
    mail.refresh_redaction();

    let mut local = seed_server(
        "mcp_server_fixture_local",
        "local-tools",
        "Local tools",
        McpTransport::Stdio,
        None,
        Some("npx"),
        McpOAuthStatus::None,
        McpServerHealthStatus::Unknown,
        None,
    );
    local
        .env
        .insert("API_KEY".to_owned(), "seed-env-secret".to_owned());
    local.has_args = true;
    local.refresh_redaction();

    let org = seed_server(
        "mcp_server_fixture_org",
        "org-wiki",
        "Org wiki",
        McpTransport::StreamableHttp,
        Some("https://wiki.example.com/mcp"),
        None,
        McpOAuthStatus::None,
        McpServerHealthStatus::Unknown,
        None,
    );
    let mut org = org;
    org.server.organization = Some(true);
    org.server.all_bots = Some(true);

    Inner {
        servers: vec![docs, mail, local, org],
        assignments: vec![BotMcpServer {
            id: id("bot_mcp_fixture_docs_chief"),
            bot_id: id(KNOWN_BOTS[0]),
            server_id: id("mcp_server_fixture_docs"),
            allow_all_tools: true,
            allowed_tools: Vec::new(),
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        }],
        default_clients: vec![DefaultClientRecord {
            issuer: "https://accounts.example.com".to_owned(),
            client_id: "fixture-default-client".to_owned(),
            client_secret: Some("seed-default-client-secret".to_owned()),
            servers: vec!["https://docs.example.com/mcp".to_owned()],
            scope: None,
            authorization_params: None,
        }],
        connections: vec![
            Connection {
                id: id("connection_fixture_gmail"),
                connector_id: DEFAULT_CONNECTOR_ID.to_owned(),
                provider: "gmail".to_owned(),
                display_name: "Work Gmail".to_owned(),
                status: ConnectionStatus::Connected,
                capabilities: vec!["discover".to_owned(), "oauth".to_owned()],
                created_at: SEED_TIME.to_owned(),
                organization: None,
                manageable: Some(true),
                chat_app: None,
            },
            Connection {
                id: id("connection_fixture_org_slack"),
                connector_id: DEFAULT_CONNECTOR_ID.to_owned(),
                provider: "slack".to_owned(),
                display_name: "Org Slack".to_owned(),
                status: ConnectionStatus::Connected,
                capabilities: vec!["discover".to_owned(), "oauth".to_owned()],
                created_at: SEED_TIME.to_owned(),
                organization: Some(true),
                manageable: Some(true),
                chat_app: None,
            },
        ],
        mcp_clients: vec![
            McpClientSummary {
                id: id("mcp-client-fixture-1"),
                label: Some("client.example.com".to_owned()),
            },
            McpClientSummary {
                id: id("mcp-client-fixture-2"),
                label: None,
            },
        ],
        oauth_sessions: HashMap::new(),
        next_server: 1,
        next_assignment: 1,
        next_connection: 1,
        next_session: 1,
    }
}

impl ServerRecord {
    fn oauth_client_id_set(&mut self, client_id: &str) {
        self.server.oauth_client_id = Some(client_id.to_owned());
        self.server.oauth_redirect_uri = Some(FIXTURE_OAUTH_REDIRECT_URI.to_owned());
    }
}

// -- Validation (contracts zod rules, ported) --------------------------------

fn validate_slug(slug: &str) -> Result<(), RpcError> {
    let ok = !slug.is_empty()
        && slug.len() <= 64
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        && slug
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(validation("slug must match ^[a-z0-9][a-z0-9_-]{0,63}$"))
    }
}

fn validate_label(value: &str, max: usize, field: &str) -> Result<String, RpcError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().count() > max {
        return Err(validation(format!("{field} must be 1 to {max} characters")));
    }
    if trimmed.contains('\0') {
        return Err(validation(format!("{field} must not contain a NUL byte")));
    }
    Ok(trimmed.to_owned())
}

/// TS `McpRemoteEndpointSchema`: http(s) URL, no credentials/fragment.
fn validate_remote_endpoint(endpoint: &str, field: &str) -> Result<(), RpcError> {
    let bad_ep = || {
        validation(format!(
            "{field} must be an HTTP(S) URL without credentials or a fragment"
        ))
    };
    if endpoint.len() > 2048 || endpoint.ends_with('#') || endpoint.contains('#') {
        return Err(bad_ep());
    }
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return Err(bad_ep());
    };
    if scheme != "http" && scheme != "https" {
        return Err(bad_ep());
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') || authority.contains('\0') {
        return Err(bad_ep());
    }
    Ok(())
}

fn endpoint_key(endpoint: &str) -> String {
    // Spellings differing only by a trailing slash are one endpoint (TS).
    endpoint.trim_end_matches('/').to_owned()
}

fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+.^_`|~-".contains(c))
}

fn validate_headers(headers: &BTreeMap<String, String>) -> Result<(), RpcError> {
    if headers.len() > 32 {
        return Err(validation("At most 32 headers are allowed"));
    }
    for (name, value) in headers {
        if !is_header_name(name) {
            return Err(validation(format!("invalid header name {name:?}")));
        }
        if value.chars().count() > 4096 {
            return Err(validation("header values must be at most 4096 characters"));
        }
    }
    Ok(())
}

fn is_env_key(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_uppercase() || c == '_' => {}
        _ => return false,
    }
    name.chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn validate_env_map(
    map: &BTreeMap<String, String>,
    max_entries: usize,
    max_value: usize,
    field: &str,
) -> Result<(), RpcError> {
    if map.len() > max_entries {
        return Err(validation(format!(
            "{field}: at most {max_entries} entries are allowed"
        )));
    }
    for (key, value) in map {
        if !is_env_key(key) {
            return Err(validation(format!("{field}: invalid key {key:?}")));
        }
        if value.chars().count() > max_value {
            return Err(validation(format!(
                "{field}: values must be at most {max_value} characters"
            )));
        }
    }
    Ok(())
}

const OAUTH_FLOW_PARAMS: [&str; 8] = [
    "response_type",
    "client_id",
    "redirect_uri",
    "scope",
    "state",
    "code_challenge",
    "code_challenge_method",
    "resource",
];

fn validate_oauth_fields(
    client_id: &str,
    client_secret: Option<&str>,
    scope: Option<&str>,
    authorization_params: Option<&str>,
) -> Result<(), RpcError> {
    let trimmed = client_id.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 512 {
        return Err(validation(
            "oauthClient.clientId must be 1 to 512 characters",
        ));
    }
    if let Some(secret) = client_secret
        && secret.chars().count() > 4096
    {
        return Err(validation(
            "oauthClient.clientSecret must be at most 4096 characters",
        ));
    }
    if let Some(scope) = scope
        && scope.trim().chars().count() > 2000
    {
        return Err(validation(
            "oauthClient.scope must be at most 2000 characters",
        ));
    }
    if let Some(params) = authorization_params {
        if params.chars().count() > 1000 {
            return Err(validation(
                "oauthClient.authorizationParams must be at most 1000 characters",
            ));
        }
        for pair in params.trim().trim_start_matches('?').split('&') {
            if pair.is_empty() {
                continue;
            }
            let key = pair.split('=').next().unwrap_or_default();
            if OAUTH_FLOW_PARAMS.contains(&key) {
                return Err(validation(format!(
                    "{key} is set by the OAuth flow and cannot be an extra parameter"
                )));
            }
        }
    }
    Ok(())
}

fn validate_access(access: &McpServerAccessInput) -> Result<(), RpcError> {
    if access.bot_ids.len() > 500 {
        return Err(validation("botIds must have at most 500 entries"));
    }
    Ok(())
}

fn require_known_bots(bot_ids: &[Id], procedure: &str) -> Result<(), RpcError> {
    for bot_id in bot_ids {
        if !KNOWN_BOTS.contains(&bot_id.as_str()) {
            return Err(not_found(procedure, "bot", bot_id.as_str()));
        }
    }
    Ok(())
}

/// OAuth client tri-state from a config input: omitted keeps the stored
/// client, `null` removes it, a value replaces it (TS update semantics).
#[derive(Clone, Debug)]
enum OAuthClientSpec {
    Keep,
    Clear,
    Set {
        client_id: String,
        client_secret: Option<String>,
        scope: Option<String>,
        authorization_params: Option<String>,
        authorization_server: Option<String>,
    },
}

/// Flattened, validated view of one `McpServerConfigInput` variant.
#[derive(Clone, Debug)]
struct ConfigView {
    slug: String,
    name: String,
    description: String,
    enabled: bool,
    verbatim_results: Option<bool>,
    clear_credential: bool,
    transport: McpTransport,
    endpoint: Option<String>,
    command: Option<String>,
    args: Vec<String>,
    headers: BTreeMap<String, String>,
    env: BTreeMap<String, String>,
    files: Option<BTreeMap<String, String>>,
    secret: Option<String>,
    oauth_client: OAuthClientSpec,
}

fn oauth_spec_remote(
    spec: &Option<Option<rakazo_contracts::integrations::McpOAuthClientFields>>,
) -> OAuthClientSpec {
    match spec {
        None => OAuthClientSpec::Keep,
        Some(None) => OAuthClientSpec::Clear,
        Some(Some(fields)) => OAuthClientSpec::Set {
            client_id: fields.client_id.clone(),
            client_secret: fields.client_secret.clone(),
            scope: fields.scope.clone(),
            authorization_params: fields.authorization_params.clone(),
            authorization_server: None,
        },
    }
}

fn validate_config(config: &McpServerConfigInput) -> Result<ConfigView, RpcError> {
    use rakazo_contracts::integrations::McpServerConfigInput as Cfg;
    let (slug, name, description, enabled, verbatim, clear) = match config {
        Cfg::StreamableHttp { base, .. } | Cfg::Sse { base, .. } | Cfg::Stdio { base, .. } => (
            base.slug.clone(),
            base.name.clone(),
            base.description.clone(),
            base.enabled,
            base.verbatim_results,
            base.clear_credential.unwrap_or(false),
        ),
    };
    validate_slug(&slug)?;
    let name = validate_label(&name, 120, "name")?;
    if description.chars().count() > 2000 {
        return Err(validation("description must be at most 2000 characters"));
    }
    let view = match config {
        Cfg::StreamableHttp {
            endpoint,
            headers,
            secret,
            oauth_client,
            ..
        }
        | Cfg::Sse {
            endpoint,
            headers,
            secret,
            oauth_client,
            ..
        } => {
            validate_remote_endpoint(endpoint, "endpoint")?;
            validate_headers(headers)?;
            if let Some(s) = secret
                && s.chars().count() > 16384
            {
                return Err(validation("secret must be at most 16384 characters"));
            }
            let spec = oauth_spec_remote(oauth_client);
            if let OAuthClientSpec::Set {
                client_id,
                client_secret,
                scope,
                authorization_params,
                ..
            } = &spec
            {
                validate_oauth_fields(
                    client_id,
                    client_secret.as_deref(),
                    scope.as_deref(),
                    authorization_params.as_deref(),
                )?;
            }
            ConfigView {
                slug,
                name,
                description,
                enabled,
                verbatim_results: verbatim,
                clear_credential: clear,
                transport: if matches!(config, Cfg::StreamableHttp { .. }) {
                    McpTransport::StreamableHttp
                } else {
                    McpTransport::Sse
                },
                endpoint: Some(endpoint.clone()),
                command: None,
                args: Vec::new(),
                headers: headers.clone(),
                env: BTreeMap::new(),
                files: None,
                secret: secret.clone(),
                oauth_client: spec,
            }
        }
        Cfg::Stdio {
            command,
            args,
            env,
            files,
            secret,
            oauth_client,
            ..
        } => {
            if command.trim().is_empty() || command.chars().count() > 512 {
                return Err(validation("command must be 1 to 512 characters"));
            }
            if args.len() > 64 || args.iter().any(|a| a.chars().count() > 2048) {
                return Err(validation(
                    "args must have at most 64 entries of 2048 characters",
                ));
            }
            validate_env_map(env, 32, 4096, "env")?;
            if let Some(files) = files {
                validate_env_map(files, 8, 65536, "files")?;
            }
            if let Some(s) = secret
                && s.chars().count() > 16384
            {
                return Err(validation("secret must be at most 16384 characters"));
            }
            let spec = match oauth_client {
                None => OAuthClientSpec::Keep,
                Some(None) => OAuthClientSpec::Clear,
                Some(Some(client)) => {
                    validate_remote_endpoint(
                        &client.authorization_server,
                        "oauthClient.authorizationServer",
                    )?;
                    OAuthClientSpec::Set {
                        client_id: client.fields.client_id.clone(),
                        client_secret: client.fields.client_secret.clone(),
                        scope: client.fields.scope.clone(),
                        authorization_params: client.fields.authorization_params.clone(),
                        authorization_server: Some(client.authorization_server.clone()),
                    }
                }
            };
            if let OAuthClientSpec::Set {
                client_id,
                client_secret,
                scope,
                authorization_params,
                ..
            } = &spec
            {
                validate_oauth_fields(
                    client_id,
                    client_secret.as_deref(),
                    scope.as_deref(),
                    authorization_params.as_deref(),
                )?;
            }
            ConfigView {
                slug,
                name,
                description,
                enabled,
                verbatim_results: verbatim,
                clear_credential: clear,
                transport: McpTransport::Stdio,
                endpoint: None,
                command: Some(command.clone()),
                args: args.clone(),
                headers: BTreeMap::new(),
                env: env.clone(),
                files: files.clone(),
                secret: secret.clone(),
                oauth_client: spec,
            }
        }
    };
    Ok(view)
}

/// TS `deriveMcpSlug` core shape: lowercase words joined by `-`, max 64.
fn derive_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true;
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 64 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "mcp-server".to_owned()
    } else {
        slug.to_owned()
    }
}

fn short_hash(value: &str, len: usize) -> String {
    // FNV-1a hex, trimmed: deterministic offline twin of the TS sha256 tag.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in value.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")[..len.min(16)].to_owned()
}

/// TS `accountSlug` (mcp-server-accounts.ts): parent slug shortened to fit
/// the label's slug, hashed when it had to shrink.
fn account_slug(parent_slug: &str, label: &str) -> String {
    let own = if label.chars().any(|c| c.is_ascii_alphanumeric()) {
        derive_slug(label).chars().take(40).collect::<String>()
    } else {
        format!(
            "account-{}",
            short_hash(label.trim().to_lowercase().as_str(), 10)
        )
    };
    let room = 63usize.saturating_sub(own.len());
    let parent = if parent_slug.len() > room {
        let keep = room.saturating_sub(7);
        format!("{}-{}", &parent_slug[..keep], short_hash(parent_slug, 6))
    } else {
        parent_slug.to_owned()
    };
    format!("{parent}-{own}")
}

// -- Server helpers ----------------------------------------------------------

fn find_server(inner: &Inner, server_id: &Id) -> Option<usize> {
    inner.servers.iter().position(|r| r.server.id == *server_id)
}

fn slug_taken(inner: &Inner, slug: &str, except: Option<&Id>) -> bool {
    inner
        .servers
        .iter()
        .any(|r| r.server.slug == slug && except != Some(&r.server.id))
}

fn insert_from_view(
    inner: &mut Inner,
    view: &ConfigView,
    all_bots: Option<bool>,
    organization: bool,
) -> Result<McpServer, RpcError> {
    if slug_taken(inner, &view.slug, None) {
        return Err(conflict("An MCP server with that name already exists."));
    }
    let n = inner.next_server;
    inner.next_server += 1;
    let now = now_string();
    let mut record = ServerRecord {
        server: McpServer {
            id: id(&format!("mcp_server_{n}")),
            space_id: id(FIXTURE_SPACE_ID),
            install_id: None,
            slug: view.slug.clone(),
            name: view.name.clone(),
            description: view.description.clone(),
            transport: view.transport,
            endpoint: view.endpoint.clone(),
            logo: None,
            command: view.command.clone(),
            has_args: false,
            env_keys: Vec::new(),
            file_keys: Vec::new(),
            header_keys: Vec::new(),
            has_secret: false,
            oauth_status: McpOAuthStatus::None,
            oauth_client_id: None,
            oauth_authorization_server: None,
            oauth_redirect_uri: None,
            account_of_id: None,
            health: health(McpServerHealthStatus::Unknown, None, None),
            enabled: view.enabled,
            verbatim_results: view.verbatim_results.unwrap_or(false),
            revision: 1,
            availability: None,
            all_bots,
            organization: organization.then_some(true),
            manageable: Some(true),
            created_at: now.clone(),
            updated_at: now,
        },
        secret: view.secret.clone().filter(|s| !s.is_empty()),
        headers: view.headers.clone(),
        env: view.env.clone(),
        files: view.files.clone().unwrap_or_default(),
        has_args: !view.args.is_empty(),
        oauth_client_secret: None,
        oauth_scope: None,
        oauth_authorization_params: None,
    };
    if let OAuthClientSpec::Set {
        client_id,
        client_secret,
        scope,
        authorization_params,
        authorization_server,
    } = &view.oauth_client
    {
        record.oauth_client_id_set(client_id);
        record.oauth_client_secret = client_secret.clone();
        record.oauth_scope = scope.clone();
        record.oauth_authorization_params = authorization_params.clone();
        if let Some(server) = authorization_server {
            record.server.oauth_authorization_server = Some(Some(server.clone()));
        }
    }
    record.refresh_redaction();
    let dto = record.server.clone();
    inner.servers.push(record);
    Ok(dto)
}

fn apply_view_to_record(record: &mut ServerRecord, view: &ConfigView) -> Result<(), RpcError> {
    let is_account = record.server.account_of_id.is_some();
    let mut view = view.clone();
    if is_account {
        let same_address = match (&record.server.endpoint, &view.endpoint) {
            (Some(old), Some(new)) => endpoint_key(old) == endpoint_key(new),
            _ => view.endpoint.is_none(),
        };
        let has_credentials = view.headers.values().any(|v| !v.is_empty())
            || view.secret.as_deref().is_some_and(|s| !s.is_empty())
            || matches!(view.oauth_client, OAuthClientSpec::Set { .. });
        if !same_address && has_credentials {
            return Err(conflict(
                "This server's address changed. Reopen the account and try again.",
            ));
        }
        if !same_address {
            view.endpoint = record.server.endpoint.clone();
            view.transport = record.server.transport;
        }
    }
    let endpoint_changed = match (&record.server.endpoint, &view.endpoint) {
        (Some(old), Some(new)) => endpoint_key(old) != endpoint_key(new),
        (old, new) => old.is_some() != new.is_some(),
    };
    record.server.slug = view.slug.clone();
    record.server.name = view.name.clone();
    record.server.description = view.description.clone();
    record.server.enabled = view.enabled;
    record.server.transport = view.transport;
    record.server.endpoint = view.endpoint.clone();
    record.server.command = view.command.clone();
    if let Some(verbatim) = view.verbatim_results {
        record.server.verbatim_results = verbatim;
    }
    if view.transport == McpTransport::Stdio {
        record.headers.clear();
        record.env = view.env.clone();
        if let Some(files) = &view.files {
            record.files = files.clone();
        }
        if !view.args.is_empty() {
            record.has_args = true;
        }
    } else {
        record.headers = view.headers.clone();
        record.env.clear();
        record.files.clear();
        record.has_args = false;
    }
    if view.clear_credential {
        record.secret = None;
        record.headers.clear();
        record.env.clear();
    } else if let Some(secret) = view.secret.clone().filter(|s| !s.is_empty()) {
        record.secret = Some(secret);
    }
    match &view.oauth_client {
        OAuthClientSpec::Keep => {}
        OAuthClientSpec::Clear => {
            record.server.oauth_client_id = None;
            record.server.oauth_authorization_server = None;
            record.server.oauth_redirect_uri = None;
            record.oauth_client_secret = None;
            record.oauth_scope = None;
            record.oauth_authorization_params = None;
        }
        OAuthClientSpec::Set {
            client_id,
            client_secret,
            scope,
            authorization_params,
            authorization_server,
        } => {
            record.oauth_client_id_set(client_id);
            record.oauth_client_secret = client_secret.clone();
            record.oauth_scope = scope.clone();
            record.oauth_authorization_params = authorization_params.clone();
            record.server.oauth_authorization_server = authorization_server.clone().map(Some);
        }
    }
    if endpoint_changed {
        record.server.oauth_status = McpOAuthStatus::None;
    }
    record.server.health = health(McpServerHealthStatus::Unknown, None, None);
    record.server.revision += 1;
    record.server.updated_at = now_string();
    record.refresh_redaction();
    Ok(())
}

fn upsert_assignment(inner: &mut Inner, bot_id: &Id, server_id: &Id) -> BotMcpServer {
    if let Some(existing) = inner
        .assignments
        .iter()
        .find(|a| a.bot_id == *bot_id && a.server_id == *server_id)
    {
        return existing.clone();
    }
    let n = inner.next_assignment;
    inner.next_assignment += 1;
    let now = now_string();
    let assignment = BotMcpServer {
        id: id(&format!("bot_mcp_{n}")),
        bot_id: bot_id.clone(),
        server_id: server_id.clone(),
        allow_all_tools: true,
        allowed_tools: Vec::new(),
        created_at: now.clone(),
        updated_at: now,
    };
    inner.assignments.push(assignment.clone());
    assignment
}

/// TS `chooseMcpServerBots`: the server ends with `bot_ids` alone (deduped).
fn choose_bots(inner: &mut Inner, server_id: &Id, bot_ids: &[Id]) {
    let mut chosen: Vec<Id> = Vec::new();
    for bot_id in bot_ids {
        if !chosen.contains(bot_id) {
            chosen.push(bot_id.clone());
        }
    }
    inner
        .assignments
        .retain(|a| a.server_id != *server_id || chosen.contains(&a.bot_id));
    for bot_id in &chosen {
        upsert_assignment(inner, bot_id, server_id);
    }
}

fn begin_oauth_inner(
    inner: &mut Inner,
    server_id: &Id,
    bot_id: Option<Id>,
    redirect_uri: Option<&str>,
    procedure: &str,
) -> Result<McpOAuthBeginOutput, RpcError> {
    let index = find_server(inner, server_id)
        .ok_or_else(|| not_found(procedure, "mcp server", server_id.as_str()))?;
    if let Some(redirect) = redirect_uri
        && redirect != FIXTURE_OAUTH_REDIRECT_URI
    {
        return Err(bad(
            "The sign-in address does not match this server's configuration.",
        ));
    }
    let record = &inner.servers[index];
    if record.server.oauth_status == McpOAuthStatus::Connected {
        return Ok(McpOAuthBeginOutput::AlreadyConnected);
    }
    if record.server.transport == McpTransport::Stdio {
        return Ok(McpOAuthBeginOutput::AuthorizationNotRequested);
    }
    let n = inner.next_session;
    inner.next_session += 1;
    let session_id = id(&format!("mcp_oauth_session_{n}"));
    let state = format!("state-{n}");
    let endpoint = record.server.endpoint.clone().unwrap_or_default();
    inner.oauth_sessions.insert(
        session_id.clone(),
        OAuthSession {
            server_id: server_id.clone(),
            bot_id,
            state: state.clone(),
        },
    );
    Ok(McpOAuthBeginOutput::AuthorizationRequired {
        session_id,
        authorization_url: format!(
            "{endpoint}?response_type=code&state={state}&redirect_uri={FIXTURE_OAUTH_REDIRECT_URI}"
        ),
    })
}

impl McpStore {
    fn servers_list(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        let mut servers: Vec<McpServer> = inner.servers.iter().map(|r| r.server.clone()).collect();
        servers.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(to_value(&servers))
    }

    fn servers_create(&self, input: &Value) -> Result<Value, RpcError> {
        let config: McpServerConfigInput = parse(input, "mcp.servers.create")?;
        let view = validate_config(&config)?;
        let mut inner = self.lock();
        let dto = insert_from_view(&mut inner, &view, Some(true), false)?;
        Ok(to_value(&dto))
    }

    fn servers_create_for_bots(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpCreateForBotsInput = parse(input, "mcp.servers.createForBots")?;
        if parsed.bot_ids.len() > 500 {
            return Err(validation("botIds must have at most 500 entries"));
        }
        require_known_bots(&parsed.bot_ids, "mcp.servers.createForBots")?;
        let view = validate_config(&parsed.config)?;
        let mut inner = self.lock();
        let dto = insert_from_view(&mut inner, &view, Some(false), false)?;
        choose_bots(&mut inner, &dto.id, &parsed.bot_ids);
        Ok(to_value(&dto))
    }

    fn servers_create_for_organization(&self, input: &Value) -> Result<Value, RpcError> {
        let config: McpServerConfigInput = parse(input, "mcp.servers.createForOrganization")?;
        let view = validate_config(&config)?;
        let mut inner = self.lock();
        let dto = insert_from_view(&mut inner, &view, Some(true), true)?;
        Ok(to_value(&dto))
    }

    fn servers_connect(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpConnectInput = parse(input, "mcp.servers.connect")?;
        let name = validate_label(&parsed.name, 120, "name")?;
        validate_remote_endpoint(&parsed.endpoint, "endpoint")?;
        if let Some(bot_id) = &parsed.bot_id {
            require_known_bots(std::slice::from_ref(bot_id), "mcp.servers.connect")?;
        }
        let mut inner = self.lock();
        let existing = inner
            .servers
            .iter()
            .find(|r| {
                r.server.enabled
                    && r.server.account_of_id.is_none()
                    && r.server
                        .endpoint
                        .as_deref()
                        .is_some_and(|e| endpoint_key(e) == endpoint_key(&parsed.endpoint))
            })
            .map(|r| r.server.clone());
        let server = match existing {
            Some(found) => found,
            None => {
                let mut slug = derive_slug(&name);
                let base = slug.clone();
                let mut suffix = 2u64;
                while slug_taken(&inner, &slug, None) {
                    slug = format!("{base}-{suffix}");
                    suffix += 1;
                }
                let view = ConfigView {
                    slug,
                    name: name.clone(),
                    description: String::new(),
                    enabled: true,
                    verbatim_results: None,
                    clear_credential: false,
                    transport: McpTransport::StreamableHttp,
                    endpoint: Some(parsed.endpoint.clone()),
                    command: None,
                    args: Vec::new(),
                    headers: BTreeMap::new(),
                    env: BTreeMap::new(),
                    files: None,
                    secret: None,
                    oauth_client: OAuthClientSpec::Keep,
                };
                insert_from_view(&mut inner, &view, Some(true), false)?
            }
        };
        let sign_in = begin_oauth_inner(
            &mut inner,
            &server.id,
            parsed.bot_id.clone(),
            parsed.redirect_uri.as_deref(),
            "mcp.servers.connect",
        )?;
        if !matches!(sign_in, McpOAuthBeginOutput::AuthorizationRequired { .. })
            && let Some(bot_id) = &parsed.bot_id
        {
            upsert_assignment(&mut inner, bot_id, &server.id);
        }
        let dto = inner.servers
            [find_server(&inner, &server.id).expect("connected server still stored")]
        .server
        .clone();
        Ok(to_value(&McpConnectOutput {
            server: dto,
            sign_in,
        }))
    }

    fn servers_add_account(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpServerAccountInput = parse(input, "mcp.servers.addAccount")?;
        let label = validate_label(&parsed.name, 60, "name")?;
        validate_headers(&parsed.headers)?;
        if let OAuthClientSpec::Set {
            client_id,
            client_secret,
            scope,
            authorization_params,
            ..
        } = oauth_spec_remote(&parsed.oauth_client)
        {
            validate_oauth_fields(
                &client_id,
                client_secret.as_deref(),
                scope.as_deref(),
                authorization_params.as_deref(),
            )?;
        }
        let mut inner = self.lock();
        let parent_index = find_server(&inner, &parsed.id)
            .ok_or_else(|| not_found("mcp.servers.addAccount", "mcp server", parsed.id.as_str()))?;
        let parent = inner.servers[parent_index].server.clone();
        if parent.transport == McpTransport::Stdio
            || parent.endpoint.is_none()
            || parent.account_of_id.is_some()
            || parent.install_id.is_some()
        {
            return Err(bad("This MCP server cannot have other accounts."));
        }
        let has_credentials = parsed.headers.values().any(|v| !v.is_empty())
            || matches!(parsed.oauth_client, Some(Some(_)));
        let matches_expected = parsed.expected_transport.is_none_or(|t| {
            matches!(
                (t, parent.transport),
                (
                    rakazo_contracts::integrations::McpRemoteTransport::StreamableHttp,
                    McpTransport::StreamableHttp
                ) | (
                    rakazo_contracts::integrations::McpRemoteTransport::Sse,
                    McpTransport::Sse
                )
            )
        }) && parsed.expected_endpoint.as_deref().is_none_or(|expected| {
            parent
                .endpoint
                .as_deref()
                .is_some_and(|e| endpoint_key(e) == endpoint_key(expected))
        });
        if has_credentials && !matches_expected {
            return Err(conflict(
                "This server's address changed. Reopen the account and try again.",
            ));
        }
        let slug = account_slug(&parent.slug, &label);
        if slug_taken(&inner, &slug, None) {
            return Err(conflict("An MCP server with that name already exists."));
        }
        let budget = 117usize.saturating_sub(label.chars().count());
        let parent_name: String = parent.name.chars().take(budget).collect();
        let view = ConfigView {
            slug,
            name: format!("{parent_name} ({label})").trim().to_owned(),
            description: parent.description.clone(),
            enabled: parent.enabled,
            verbatim_results: Some(parent.verbatim_results),
            clear_credential: false,
            transport: parent.transport,
            endpoint: parent.endpoint.clone(),
            command: None,
            args: Vec::new(),
            headers: parsed.headers.clone(),
            env: BTreeMap::new(),
            files: None,
            secret: None,
            oauth_client: oauth_spec_remote(&parsed.oauth_client),
        };
        let dto = insert_from_view(&mut inner, &view, parent.all_bots, false)?;
        let index = find_server(&inner, &dto.id).expect("account just inserted");
        inner.servers[index].server.account_of_id = Some(Some(parent.id.clone()));
        let parent_assignments: Vec<BotMcpServer> = inner
            .assignments
            .iter()
            .filter(|a| a.server_id == parent.id)
            .cloned()
            .collect();
        for assignment in parent_assignments {
            upsert_assignment(&mut inner, &assignment.bot_id.clone(), &dto.id.clone());
        }
        let dto = inner.servers[index].server.clone();
        Ok(to_value(&dto))
    }

    fn apply_edit(
        inner: &mut Inner,
        edit: &McpServerEditInput,
        access: Option<&McpServerAccessInput>,
        procedure: &str,
    ) -> Result<McpServer, RpcError> {
        let index = find_server(inner, &edit.id)
            .ok_or_else(|| not_found(procedure, "mcp server", edit.id.as_str()))?;
        if let Some(expected) = edit.expected_revision
            && expected != inner.servers[index].server.revision
        {
            return Err(conflict(
                "This server changed. Reopen it to edit credential files.",
            ));
        }
        let view = validate_config(&edit.config)?;
        if slug_taken(inner, &view.slug, Some(&edit.id)) {
            return Err(conflict("An MCP server with that name already exists."));
        }
        if let Some(access) = access {
            validate_access(access)?;
            if !access.all_bots {
                require_known_bots(&access.bot_ids, procedure)?;
            }
        }
        let dto = {
            let record = &mut inner.servers[index];
            apply_view_to_record(record, &view)?;
            if let Some(access) = access
                && record.server.organization != Some(true)
            {
                record.server.all_bots = Some(access.all_bots);
            }
            record.server.clone()
        };
        if let Some(access) = access
            && !access.all_bots
            && dto.organization != Some(true)
        {
            let bot_ids = access.bot_ids.clone();
            choose_bots(inner, &dto.id, &bot_ids);
        }
        Ok(inner.servers[index].server.clone())
    }

    fn servers_update(&self, input: &Value) -> Result<Value, RpcError> {
        let mut inner = self.lock();
        if input.get("config").is_some() {
            let edit: McpServerEditInput = parse(input, "mcp.servers.update")?;
            let dto = Self::apply_edit(&mut inner, &edit, None, "mcp.servers.update")?;
            return Ok(to_value(&dto));
        }
        let parsed: McpServerSecretUpdateInput = parse(input, "mcp.servers.update")?;
        if parsed.secret.is_empty() || parsed.secret.chars().count() > 16384 {
            return Err(validation("secret must be 1 to 16384 characters"));
        }
        let index = find_server(&inner, &parsed.id)
            .ok_or_else(|| not_found("mcp.servers.update", "mcp server", parsed.id.as_str()))?;
        let record = &mut inner.servers[index];
        if record.server.transport == McpTransport::Stdio {
            return Err(bad("A remote MCP server is required"));
        }
        record.secret = Some(parsed.secret.clone());
        record.server.health = health(McpServerHealthStatus::Unknown, None, None);
        record.server.revision += 1;
        record.server.updated_at = now_string();
        record.refresh_redaction();
        Ok(to_value(&record.server.clone()))
    }

    fn servers_save(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpServerSaveInput = parse(input, "mcp.servers.save")?;
        let mut inner = self.lock();
        let dto = Self::apply_edit(
            &mut inner,
            &parsed.edit,
            Some(&parsed.access),
            "mcp.servers.save",
        )?;
        Ok(to_value(&dto))
    }

    fn servers_remove(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpServerIdInput = parse(input, "mcp.servers.remove")?;
        let mut inner = self.lock();
        let index = find_server(&inner, &parsed.id)
            .ok_or_else(|| not_found("mcp.servers.remove", "mcp server", parsed.id.as_str()))?;
        inner.servers.remove(index);
        inner.assignments.retain(|a| a.server_id != parsed.id);
        inner.oauth_sessions.retain(|_, s| s.server_id != parsed.id);
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn servers_test(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpServerIdInput = parse(input, "mcp.servers.test")?;
        let mut inner = self.lock();
        let index = find_server(&inner, &parsed.id)
            .ok_or_else(|| not_found("mcp.servers.test", "mcp server", parsed.id.as_str()))?;
        let record = &mut inner.servers[index];
        if record.server.oauth_status == McpOAuthStatus::Reconnect {
            record.server.health = health(
                McpServerHealthStatus::Unknown,
                Some(OAUTH_PENDING_MESSAGE.to_owned()),
                None,
            );
            record.server.health.checked_at = Some(now_string());
        } else {
            let dto = record.server.clone();
            match self.probe.list_tools(&dto) {
                Ok(tools) => {
                    let count = tools.len().min(MAX_MCP_TOOLS) as i64;
                    record.server.health = health(McpServerHealthStatus::Ok, None, Some(count));
                    record.server.health.checked_at = Some(now_string());
                }
                Err(message) => {
                    record.server.health =
                        health(McpServerHealthStatus::Error, Some(message), None);
                    record.server.health.checked_at = Some(now_string());
                }
            }
        }
        Ok(to_value(&record.server.clone()))
    }

    fn servers_tools(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpServerIdInput = parse(input, "mcp.servers.tools")?;
        let inner = self.lock();
        let record = inner
            .servers
            .iter()
            .find(|r| r.server.id == parsed.id)
            .ok_or_else(|| not_found("mcp.servers.tools", "mcp server", parsed.id.as_str()))?;
        if record.server.oauth_status == McpOAuthStatus::Reconnect {
            return Err(conflict(OAUTH_PENDING_MESSAGE));
        }
        let mut tools = self
            .probe
            .list_tools(&record.server)
            .map_err(|message| RpcError {
                code: "SERVICE_UNAVAILABLE",
                message,
                status: client_error_status(ClientErrorKind::ServiceUnavailable),
            })?;
        tools.truncate(MAX_MCP_TOOLS);
        Ok(to_value(&tools))
    }

    fn servers_agents(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpServerAgentsInput = parse(input, "mcp.servers.agents")?;
        validate_access(&parsed.access)?;
        if !parsed.access.all_bots {
            require_known_bots(&parsed.access.bot_ids, "mcp.servers.agents")?;
        }
        let mut inner = self.lock();
        let index = find_server(&inner, &parsed.id)
            .ok_or_else(|| not_found("mcp.servers.agents", "mcp server", parsed.id.as_str()))?;
        let is_org = inner.servers[index].server.organization == Some(true);
        if is_org {
            inner.servers[index].server.all_bots = Some(true);
        } else {
            inner.servers[index].server.all_bots = Some(parsed.access.all_bots);
            if !parsed.access.all_bots {
                choose_bots(&mut inner, &parsed.id, &parsed.access.bot_ids.clone());
            }
        }
        let server = inner.servers[index].server.clone();
        let assignments: Vec<BotMcpServer> = inner
            .assignments
            .iter()
            .filter(|a| a.server_id == parsed.id)
            .cloned()
            .collect();
        Ok(to_value(&McpServerAgentsOutput {
            server,
            assignments,
        }))
    }

    // -- assignments ---------------------------------------------------------

    fn assignments_list(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: AssignmentsBotInput = parse(input, "mcp.assignments.list")?;
        require_known_bots(std::slice::from_ref(&parsed.bot_id), "mcp.assignments.list")?;
        let inner = self.lock();
        let rows: Vec<BotMcpServer> = inner
            .assignments
            .iter()
            .filter(|a| a.bot_id == parsed.bot_id)
            .cloned()
            .collect();
        Ok(to_value(&rows))
    }

    fn assignments_all(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(to_value(&inner.assignments))
    }

    fn assignments_approve(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpCardDecisionInput = parse(input, "mcp.assignments.approve")?;
        require_known_bots(
            std::slice::from_ref(&parsed.bot_id),
            "mcp.assignments.approve",
        )?;
        let mut inner = self.lock();
        let server_ok = inner
            .servers
            .iter()
            .any(|r| r.server.id == parsed.server_id && r.server.enabled);
        if !server_ok {
            return Err(not_found(
                "mcp.assignments.approve",
                "mcp server",
                parsed.server_id.as_str(),
            ));
        }
        let assignment = upsert_assignment(&mut inner, &parsed.bot_id, &parsed.server_id);
        Ok(to_value(&assignment))
    }

    fn assignments_dismiss(&self, input: &Value) -> Result<Value, RpcError> {
        // TS resolves the chat card only; assignments are never touched.
        let _parsed: McpCardDecisionInput = parse(input, "mcp.assignments.dismiss")?;
        Ok(to_value(&OkOutput { ok: true }))
    }

    // -- default OAuth clients ------------------------------------------------

    fn default_clients_output(inner: &Inner) -> McpDefaultOAuthClients {
        McpDefaultOAuthClients {
            clients: inner.default_clients.iter().map(|c| c.dto()).collect(),
            from_environment: inner.default_clients.is_empty(),
        }
    }

    fn default_clients_get(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(to_value(&Self::default_clients_output(&inner)))
    }

    fn default_clients_save(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpDefaultOAuthClientInput = parse(input, "mcp.defaultClients.save")?;
        validate_remote_endpoint(&parsed.issuer, "issuer")?;
        if parsed.servers.is_empty() || parsed.servers.len() > 100 {
            return Err(validation("servers must have 1 to 100 entries"));
        }
        for server in &parsed.servers {
            validate_remote_endpoint(server, "servers")?;
        }
        validate_oauth_fields(
            &parsed.fields.client_id,
            parsed.fields.client_secret.as_deref(),
            parsed.fields.scope.as_deref(),
            parsed.fields.authorization_params.as_deref(),
        )?;
        let mut inner = self.lock();
        if let Some(existing) = inner
            .default_clients
            .iter_mut()
            .find(|c| c.issuer == parsed.issuer)
        {
            existing.client_id = parsed.fields.client_id.clone();
            if parsed.fields.client_secret.is_some() {
                existing.client_secret = parsed.fields.client_secret.clone();
            }
            if parsed.fields.scope.is_some() {
                existing.scope = parsed.fields.scope.clone();
            }
            if parsed.fields.authorization_params.is_some() {
                existing.authorization_params = parsed.fields.authorization_params.clone();
            }
            existing.servers = parsed.servers.clone();
        } else {
            inner.default_clients.push(DefaultClientRecord {
                issuer: parsed.issuer.clone(),
                client_id: parsed.fields.client_id.clone(),
                client_secret: parsed.fields.client_secret.clone(),
                servers: parsed.servers.clone(),
                scope: parsed.fields.scope.clone(),
                authorization_params: parsed.fields.authorization_params.clone(),
            });
        }
        Ok(to_value(&Self::default_clients_output(&inner)))
    }

    fn default_clients_remove(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: rakazo_contracts::integrations::McpDefaultClientRemoveInput =
            parse(input, "mcp.defaultClients.remove")?;
        if parsed.issuer.is_empty() || parsed.issuer.chars().count() > 2048 {
            return Err(validation("issuer must be 1 to 2048 characters"));
        }
        let mut inner = self.lock();
        inner.default_clients.retain(|c| c.issuer != parsed.issuer);
        Ok(to_value(&Self::default_clients_output(&inner)))
    }

    // -- MCP OAuth -------------------------------------------------------------

    fn oauth_begin(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpOAuthBeginRpcInput = parse(input, "mcp.oauth.begin")?;
        let bot_id = parsed.card.as_ref().map(|c| c.bot_id.clone());
        if let Some(bot) = &bot_id {
            require_known_bots(std::slice::from_ref(bot), "mcp.oauth.begin")?;
        }
        let mut inner = self.lock();
        let out = begin_oauth_inner(
            &mut inner,
            &parsed.server_id,
            bot_id,
            parsed.redirect_uri.as_deref(),
            "mcp.oauth.begin",
        )?;
        Ok(to_value(&out))
    }

    fn oauth_complete(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpOAuthCompleteInput = parse(input, "mcp.oauth.complete")?;
        if parsed.code.is_empty() || parsed.state.is_empty() {
            return Err(validation("code and state must not be empty"));
        }
        let mut inner = self.lock();
        let session = inner
            .oauth_sessions
            .get(&parsed.session_id)
            .cloned()
            .ok_or_else(|| {
                not_found(
                    "mcp.oauth.complete",
                    "oauth session",
                    parsed.session_id.as_str(),
                )
            })?;
        if session.state != parsed.state {
            return Err(bad("MCP sign-in state does not match"));
        }
        inner.oauth_sessions.remove(&parsed.session_id);
        let index = find_server(&inner, &session.server_id).ok_or_else(|| {
            not_found(
                "mcp.oauth.complete",
                "mcp server",
                session.server_id.as_str(),
            )
        })?;
        let record = &mut inner.servers[index];
        record.server.oauth_status = McpOAuthStatus::Connected;
        record.server.revision += 1;
        record.server.health = health(McpServerHealthStatus::Unknown, None, None);
        record.server.health.checked_at = Some(now_string());
        record.server.updated_at = now_string();
        if let Some(bot_id) = &session.bot_id {
            upsert_assignment(&mut inner, bot_id, &session.server_id.clone());
        }
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn oauth_disconnect(&self, input: &Value) -> Result<Value, RpcError> {
        // TS input is `{serverId}` (integrations-rpc.ts oauth.disconnect).
        #[derive(serde::Deserialize)]
        struct DisconnectInput {
            #[serde(rename = "serverId")]
            server_id: Id,
        }
        let parsed: DisconnectInput = parse(input, "mcp.oauth.disconnect")?;
        let mut inner = self.lock();
        let index = find_server(&inner, &parsed.server_id).ok_or_else(|| {
            not_found(
                "mcp.oauth.disconnect",
                "mcp server",
                parsed.server_id.as_str(),
            )
        })?;
        let record = &mut inner.servers[index];
        record.server.oauth_status = McpOAuthStatus::None;
        record.server.revision += 1;
        record.server.health = health(
            McpServerHealthStatus::Unknown,
            Some(OAUTH_PENDING_MESSAGE.to_owned()),
            None,
        );
        record.server.health.checked_at = Some(now_string());
        record.server.updated_at = now_string();
        Ok(to_value(&OkOutput { ok: true }))
    }

    // -- connections -----------------------------------------------------------

    fn connections_catalog(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ConnectionsCatalogInput = parse(input, "connections.catalog")?;
        let seeds = self
            .connectors
            .catalog(parsed.query.as_deref(), parsed.connector_id.as_deref());
        let inner = self.lock();
        let items: Vec<ConnectionCatalogItem> = seeds
            .into_iter()
            .map(|seed| {
                let connected = inner.connections.iter().any(|c| {
                    c.connector_id == seed.connector_id
                        && c.provider.eq_ignore_ascii_case(&seed.slug)
                        && c.status == ConnectionStatus::Connected
                });
                ConnectionCatalogItem {
                    connector_id: seed.connector_id,
                    slug: seed.slug,
                    name: seed.name,
                    description: seed.description,
                    logo: seed.logo,
                    connected,
                    no_auth: seed.no_auth,
                    chat_app: None,
                }
            })
            .collect();
        Ok(to_value(&items))
    }

    fn connections_list(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(to_value(&inner.connections))
    }

    fn connection_name_taken(
        inner: &Inner,
        connector_id: &str,
        provider: &str,
        display_name: &str,
        except: Option<&Id>,
    ) -> bool {
        inner.connections.iter().any(|c| {
            c.connector_id == connector_id
                && c.provider.eq_ignore_ascii_case(provider)
                && c.display_name.eq_ignore_ascii_case(display_name)
                && c.status != ConnectionStatus::Revoked
                && except != Some(&c.id)
        })
    }

    fn connections_begin_inner(
        &self,
        inner: &mut Inner,
        connector_id: Option<&str>,
        provider: &str,
        display_name: &str,
        organization: bool,
        procedure: &str,
    ) -> Result<ConnectionBeginOutput, RpcError> {
        let connector_id = connector_id
            .unwrap_or_else(|| self.connectors.default_connector_id())
            .to_owned();
        if !self.connectors.has_connector(&connector_id) {
            return Err(bad(format!("Connector {connector_id} is not configured")));
        }
        if Self::connection_name_taken(inner, &connector_id, provider, display_name, None) {
            return Err(conflict("A connection with that name already exists."));
        }
        let _ = procedure;
        let n = inner.next_connection;
        inner.next_connection += 1;
        let connection_id = id(&format!("connection_{n}"));
        let now = now_string();
        inner.connections.push(Connection {
            id: connection_id.clone(),
            connector_id,
            provider: provider.to_owned(),
            display_name: display_name.to_owned(),
            status: ConnectionStatus::Pending,
            capabilities: Vec::new(),
            created_at: now,
            organization: organization.then_some(true),
            manageable: Some(true),
            chat_app: None,
        });
        Ok(ConnectionBeginOutput {
            connection_id: connection_id.clone(),
            authorization_url: self
                .connectors
                .authorization_url(connection_id.as_str(), provider),
        })
    }

    fn connections_begin(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ConnectionBeginInput = parse(input, "connections.begin")?;
        let provider = validate_label(&parsed.provider, 120, "provider")?;
        let display_name = validate_label(&parsed.display_name, 80, "displayName")?;
        let mut inner = self.lock();
        let out = self.connections_begin_inner(
            &mut inner,
            parsed.connector_id.as_deref(),
            &provider,
            &display_name,
            false,
            "connections.begin",
        )?;
        Ok(to_value(&out))
    }

    fn connections_complete(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ConnectionCompleteInput = parse(input, "connections.complete")?;
        let mut inner = self.lock();
        let index = inner
            .connections
            .iter()
            .position(|c| c.id == parsed.connection_id)
            .ok_or_else(|| {
                not_found(
                    "connections.complete",
                    "connection",
                    parsed.connection_id.as_str(),
                )
            })?;
        let connection = &mut inner.connections[index];
        match connection.status {
            ConnectionStatus::Revoked => {
                return Err(conflict("This connection was revoked."));
            }
            ConnectionStatus::Connected => {}
            ConnectionStatus::Pending | ConnectionStatus::Error => {
                connection.status = ConnectionStatus::Connected;
                connection.capabilities =
                    self.connectors.capabilities(&connection.provider.clone());
            }
        }
        Ok(to_value(&connection.clone()))
    }

    fn connections_reconnect_organization(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ConnectionIdInput = parse(input, "connections.reconnectOrganization")?;
        let mut inner = self.lock();
        let index = inner
            .connections
            .iter()
            .position(|c| c.id == parsed.connection_id)
            .ok_or_else(|| {
                not_found(
                    "connections.reconnectOrganization",
                    "connection",
                    parsed.connection_id.as_str(),
                )
            })?;
        let connection = &mut inner.connections[index];
        if connection.organization != Some(true) || connection.status == ConnectionStatus::Revoked {
            return Err(not_found(
                "connections.reconnectOrganization",
                "connection",
                parsed.connection_id.as_str(),
            ));
        }
        if connection.status == ConnectionStatus::Pending {
            connection.status = ConnectionStatus::Connected;
            let provider = connection.provider.clone();
            connection.capabilities = self.connectors.capabilities(&provider);
            return Ok(to_value(&ConnectionBeginOutput {
                connection_id: connection.id.clone(),
                authorization_url: None,
            }));
        }
        connection.status = ConnectionStatus::Pending;
        let url = self
            .connectors
            .authorization_url(connection.id.as_str(), &connection.provider.clone());
        Ok(to_value(&ConnectionBeginOutput {
            connection_id: connection.id.clone(),
            authorization_url: url,
        }))
    }

    fn connections_rename(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ConnectionRenameInput = parse(input, "connections.rename")?;
        let display_name = validate_label(&parsed.display_name, 80, "displayName")?;
        let mut inner = self.lock();
        let index = inner
            .connections
            .iter()
            .position(|c| c.id == parsed.connection_id)
            .ok_or_else(|| {
                not_found(
                    "connections.rename",
                    "connection",
                    parsed.connection_id.as_str(),
                )
            })?;
        let (connector_id, provider) = {
            let c = &inner.connections[index];
            (c.connector_id.clone(), c.provider.clone())
        };
        if Self::connection_name_taken(
            &inner,
            &connector_id,
            &provider,
            &display_name,
            Some(&parsed.connection_id),
        ) {
            return Err(conflict("A connection with that name already exists."));
        }
        inner.connections[index].display_name = display_name;
        Ok(to_value(&inner.connections[index].clone()))
    }

    fn connections_revoke(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ConnectionIdInput = parse(input, "connections.revoke")?;
        let mut inner = self.lock();
        let index = inner
            .connections
            .iter()
            .position(|c| c.id == parsed.connection_id)
            .ok_or_else(|| {
                not_found(
                    "connections.revoke",
                    "connection",
                    parsed.connection_id.as_str(),
                )
            })?;
        inner.connections[index].status = ConnectionStatus::Revoked;
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn connections_tools(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ConnectionToolsInput = parse(input, "connections.tools")?;
        if !self.connectors.has_connector(&parsed.connector_id) {
            return Ok(to_value(&Vec::<AppPermissionTool>::new()));
        }
        let inner = self.lock();
        let connected = inner.connections.iter().any(|c| {
            c.connector_id == parsed.connector_id
                && c.provider.eq_ignore_ascii_case(&parsed.provider)
                && c.status == ConnectionStatus::Connected
        });
        if !connected {
            return Ok(to_value(&Vec::<AppPermissionTool>::new()));
        }
        // Dedupe by approval key (lowercased); a write tool wins over a
        // read-only twin, mirroring connections.tools in TS.
        let mut deduped: Vec<AppPermissionTool> = Vec::new();
        for tool in self
            .connectors
            .tools(&parsed.connector_id, &parsed.provider)
        {
            let key = tool
                .approval_key
                .clone()
                .unwrap_or_else(|| tool.name.clone())
                .to_lowercase();
            if let Some(existing) = deduped.iter_mut().find(|t| {
                t.approval_key
                    .clone()
                    .unwrap_or_else(|| t.name.clone())
                    .to_lowercase()
                    == key
            }) {
                if tool.read_only == Some(false) {
                    existing.read_only = Some(false);
                }
            } else {
                deduped.push(tool);
            }
        }
        let capped = cap_tools_default(deduped);
        Ok(to_value(&capped))
    }

    // -- MCP clients + consent --------------------------------------------------

    fn mcp_clients_list(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(to_value(&inner.mcp_clients))
    }

    fn mcp_clients_disconnect(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpServerIdInput = parse(input, "mcpClients.disconnect")?;
        let mut inner = self.lock();
        let index = inner
            .mcp_clients
            .iter()
            .position(|c| c.id == parsed.id)
            .ok_or_else(|| RpcError {
                code: "NOT_FOUND",
                message: "MCP client connection not found".to_owned(),
                status: client_error_status(ClientErrorKind::NotFound),
            })?;
        inner.mcp_clients.remove(index);
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn mcp_consent(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpConsentInput = parse(input, "mcpConsent")?;
        if parsed.query.is_empty() || parsed.query.chars().count() > 32768 {
            return Err(validation("query must be 1 to 32768 characters"));
        }
        let params = parse_query(&parsed.query);
        let signed = params.get("sig").is_some_and(|v| !v.is_empty());
        let redirect_uri = params.get("redirect_uri").filter(|v| !v.is_empty());
        let Some(redirect_uri) = redirect_uri.filter(|_| signed) else {
            return Err(bad("Could not continue MCP authorization"));
        };
        let mut url = redirect_uri.clone();
        let separator = if url.contains('?') { '&' } else { '?' };
        if parsed.accept {
            url.push(separator);
            url.push_str("code=mcp_consent_fixture");
            if let Some(state) = params.get("state") {
                url.push_str(&format!("&state={state}"));
            }
            let client_id = params
                .get("client_id")
                .filter(|v| !v.is_empty())
                .cloned()
                .unwrap_or_else(|| "mcp-client-fixture-1".to_owned());
            let label = mcp_client_label(redirect_uri);
            let mut inner = self.lock();
            if let Ok(client_id) = Id::new(client_id)
                && !inner.mcp_clients.iter().any(|c| c.id == client_id)
            {
                inner.mcp_clients.push(McpClientSummary {
                    id: client_id,
                    label,
                });
            }
        } else {
            url.push(separator);
            url.push_str("error=access_denied");
            if let Some(state) = params.get("state") {
                url.push_str(&format!("&state={state}"));
            }
        }
        Ok(to_value(&McpConsentOutput { url }))
    }

    /// Dispatch one procedure by `(domain, procedure)`; 3-segment TS paths
    /// arrive as procedure `"servers/list"` under domain `"mcp"`.
    pub fn dispatch(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("mcp", "servers/list") => self.servers_list(),
            ("mcp", "servers/create") => self.servers_create(input),
            ("mcp", "servers/createForBots") => self.servers_create_for_bots(input),
            ("mcp", "servers/createForOrganization") => self.servers_create_for_organization(input),
            ("mcp", "servers/connect") => self.servers_connect(input),
            ("mcp", "servers/addAccount") => self.servers_add_account(input),
            ("mcp", "servers/update") => self.servers_update(input),
            ("mcp", "servers/save") => self.servers_save(input),
            ("mcp", "servers/remove") => self.servers_remove(input),
            ("mcp", "servers/test") => self.servers_test(input),
            ("mcp", "servers/tools") => self.servers_tools(input),
            ("mcp", "servers/agents") => self.servers_agents(input),
            ("mcp", "defaultClients/get") => self.default_clients_get(),
            ("mcp", "defaultClients/save") => self.default_clients_save(input),
            ("mcp", "defaultClients/remove") => self.default_clients_remove(input),
            ("mcp", "assignments/list") => self.assignments_list(input),
            ("mcp", "assignments/all") => self.assignments_all(),
            ("mcp", "assignments/approve") => self.assignments_approve(input),
            ("mcp", "assignments/dismiss") => self.assignments_dismiss(input),
            ("mcp", "oauth/begin") => self.oauth_begin(input),
            ("mcp", "oauth/complete") => self.oauth_complete(input),
            ("mcp", "oauth/disconnect") => self.oauth_disconnect(input),
            ("connections", "catalog") => self.connections_catalog(input),
            ("connections", "list") => self.connections_list(),
            ("connections", "begin") => self.connections_begin(input),
            ("connections", "complete") => self.connections_complete(input),
            ("connections", "reconnectOrganization") => {
                self.connections_reconnect_organization(input)
            }
            ("connections", "rename") => self.connections_rename(input),
            ("connections", "revoke") => self.connections_revoke(input),
            ("connections", "tools") => self.connections_tools(input),
            ("mcpClients", "list") => self.mcp_clients_list(),
            ("mcpClients", "disconnect") => self.mcp_clients_disconnect(input),
            ("mcpConsent", "") => self.mcp_consent(input),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }
}

/// TS `mcpClientLabel(redirectUri)`: host, else scheme without `:`.
fn mcp_client_label(redirect_uri: &str) -> Option<String> {
    let Some((scheme, rest)) = redirect_uri.split_once("://") else {
        return redirect_uri
            .split(':')
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let authority = authority.rsplit('@').next().unwrap_or_default();
    if authority.is_empty() {
        Some(scheme.to_owned())
    } else {
        Some(authority.to_owned())
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(byte);
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for pair in query.trim().trim_start_matches('?').split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.insert(percent_decode(key), percent_decode(value));
    }
    params
}

// -- Router ---------------------------------------------------------------------

fn procedure_route(domain: &'static str, procedure: &'static str) -> MethodRouter<Arc<McpStore>> {
    post(
        move |State(store): State<Arc<McpStore>>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            handle_envelope(&store, actor.as_deref(), domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &McpStore,
    actor: Option<&ActorContext>,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    let result = match (&store.assignments_store, domain, procedure) {
        (Some(shared), "mcp", "assignments/list" | "assignments/all") => (|| {
            let actor = actor.ok_or_else(RpcError::unauthorized)?;
            let bot = if procedure == "assignments/list" {
                Some(parse::<AssignmentsBotInput>(&input, "mcp.assignments.list")?.bot_id)
            } else {
                None
            };
            let rows = shared
                .bot_mcp_assignments(&actor.actor, bot.as_ref().map(Id::as_str))
                .map_err(|_| RpcError::not_found("Not found"))?;
            Ok(to_value(&rows))
        })(),
        _ => store.dispatch(domain, procedure, &input),
    };
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// Router over a fresh seeded store.
pub fn router() -> Router {
    router_with_store(Arc::new(McpStore::new_seeded()))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
pub fn router_with_store(store: Arc<McpStore>) -> Router {
    build_router(store, true)
}

/// Router without the connection routes: in Postgres mode
/// the connections mount serves `revoke` over the real
/// tables (CON-12), so the seeded routes must not shadow it.
pub fn router_with_store_without_connections(store: Arc<McpStore>) -> Router {
    build_router(store, false)
}

fn build_router(store: Arc<McpStore>, include_connections: bool) -> Router {
    let router = Router::new()
        .route(
            "/rpc/mcp/servers/list",
            procedure_route("mcp", "servers/list"),
        )
        .route(
            "/rpc/mcp/servers/create",
            procedure_route("mcp", "servers/create"),
        )
        .route(
            "/rpc/mcp/servers/createForBots",
            procedure_route("mcp", "servers/createForBots"),
        )
        .route(
            "/rpc/mcp/servers/createForOrganization",
            procedure_route("mcp", "servers/createForOrganization"),
        )
        .route(
            "/rpc/mcp/servers/connect",
            procedure_route("mcp", "servers/connect"),
        )
        .route(
            "/rpc/mcp/servers/addAccount",
            procedure_route("mcp", "servers/addAccount"),
        )
        .route(
            "/rpc/mcp/servers/update",
            procedure_route("mcp", "servers/update"),
        )
        .route(
            "/rpc/mcp/servers/save",
            procedure_route("mcp", "servers/save"),
        )
        .route(
            "/rpc/mcp/servers/remove",
            procedure_route("mcp", "servers/remove"),
        )
        .route(
            "/rpc/mcp/servers/test",
            procedure_route("mcp", "servers/test"),
        )
        .route(
            "/rpc/mcp/servers/tools",
            procedure_route("mcp", "servers/tools"),
        )
        .route(
            "/rpc/mcp/servers/agents",
            procedure_route("mcp", "servers/agents"),
        )
        .route(
            "/rpc/mcp/defaultClients/get",
            procedure_route("mcp", "defaultClients/get"),
        )
        .route(
            "/rpc/mcp/defaultClients/save",
            procedure_route("mcp", "defaultClients/save"),
        )
        .route(
            "/rpc/mcp/defaultClients/remove",
            procedure_route("mcp", "defaultClients/remove"),
        )
        .route(
            "/rpc/mcp/assignments/list",
            procedure_route("mcp", "assignments/list"),
        )
        .route(
            "/rpc/mcp/assignments/all",
            procedure_route("mcp", "assignments/all"),
        )
        .route(
            "/rpc/mcp/assignments/approve",
            procedure_route("mcp", "assignments/approve"),
        )
        .route(
            "/rpc/mcp/assignments/dismiss",
            procedure_route("mcp", "assignments/dismiss"),
        )
        .route(
            "/rpc/mcp/oauth/begin",
            procedure_route("mcp", "oauth/begin"),
        )
        .route(
            "/rpc/mcp/oauth/complete",
            procedure_route("mcp", "oauth/complete"),
        )
        .route(
            "/rpc/mcp/oauth/disconnect",
            procedure_route("mcp", "oauth/disconnect"),
        )
        .route(
            "/rpc/mcpClients/list",
            procedure_route("mcpClients", "list"),
        )
        .route(
            "/rpc/mcpClients/disconnect",
            procedure_route("mcpClients", "disconnect"),
        )
        .route("/rpc/mcpConsent", procedure_route("mcpConsent", ""));
    let router = if include_connections {
        router
            .route("/rpc/connections/catalog", procedure_route("connections", "catalog"))
            .route("/rpc/connections/list", procedure_route("connections", "list"))
            .route("/rpc/connections/begin", procedure_route("connections", "begin"))
            .route("/rpc/connections/complete", procedure_route("connections", "complete"))
            .route("/rpc/connections/reconnectOrganization", procedure_route("connections", "reconnectOrganization"))
            .route("/rpc/connections/rename", procedure_route("connections", "rename"))
            .route("/rpc/connections/revoke", procedure_route("connections", "revoke"))
            .route("/rpc/connections/tools", procedure_route("connections", "tools"))
    } else {
        router
    };
    router.with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn store() -> McpStore {
        McpStore::new_seeded()
    }

    fn remote_config(slug: &str, endpoint: &str) -> Value {
        json!({
            "transport": "streamable_http",
            "slug": slug,
            "name": "New Server",
            "endpoint": endpoint,
            "headers": {"X-Api-Key": "header-secret-value"},
            "secret": "static-secret-value",
            "oauthClient": {"clientId": "cid-1", "clientSecret": "oauth-secret-value"}
        })
    }

    fn server_by_slug(store: &McpStore, slug: &str) -> Value {
        let listed = store.dispatch("mcp", "servers/list", &Value::Null).unwrap();
        listed
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["slug"] == slug)
            .unwrap_or_else(|| panic!("server {slug} seeded or created"))
            .clone()
    }

    #[test]
    fn servers_list_seeded_sorted_and_redacted() {
        let store = store();
        let listed = store.dispatch("mcp", "servers/list", &Value::Null).unwrap();
        let rows = listed.as_array().unwrap();
        assert_eq!(rows.len(), 4);
        let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec!["Docs", "Local tools", "Mail (many tools)", "Org wiki"]
        );
        let wire = listed.to_string();
        assert!(
            !wire.contains("seed-static-secret"),
            "secret leaked: {wire}"
        );
        assert!(
            !wire.contains("seed-env-secret"),
            "env value leaked: {wire}"
        );
        assert!(!wire.contains("seed-mail-secret"), "secret leaked: {wire}");
        let docs = server_by_slug(&store, "docs");
        assert_eq!(docs["hasSecret"], true);
        assert_eq!(docs["headerKeys"], json!(["Authorization"]));
        assert_eq!(docs["health"]["status"], "ok");
        let local = server_by_slug(&store, "local-tools");
        assert_eq!(local["envKeys"], json!(["API_KEY"]));
        assert_eq!(local["hasArgs"], true);
        assert_eq!(local["transport"], "stdio");
    }

    #[test]
    fn servers_create_happy_redacts_and_conflicts_on_slug() {
        let store = store();
        let created = store
            .dispatch(
                "mcp",
                "servers/create",
                &remote_config("new-docs", "https://new.example.com/mcp"),
            )
            .unwrap();
        assert_eq!(created["slug"], "new-docs");
        assert_eq!(created["hasSecret"], true);
        assert_eq!(created["headerKeys"], json!(["X-Api-Key"]));
        assert_eq!(created["oauthClientId"], "cid-1");
        assert_eq!(created["revision"], 1);
        let wire = created.to_string();
        assert!(
            !wire.contains("static-secret-value"),
            "secret leaked: {wire}"
        );
        assert!(
            !wire.contains("header-secret-value"),
            "header leaked: {wire}"
        );
        assert!(
            !wire.contains("oauth-secret-value"),
            "oauth secret leaked: {wire}"
        );

        let duplicate = store
            .dispatch(
                "mcp",
                "servers/create",
                &remote_config("new-docs", "https://other.example.com/mcp"),
            )
            .unwrap_err();
        assert_eq!((duplicate.code, duplicate.status), ("CONFLICT", 409));
    }

    #[test]
    fn servers_create_validation() {
        let store = store();
        let mut bad_slug = remote_config("Bad Slug!", "https://new.example.com/mcp");
        let err = store
            .dispatch("mcp", "servers/create", &bad_slug)
            .unwrap_err();
        assert_eq!((err.code, err.status), ("BAD_REQUEST", 400));
        bad_slug["slug"] = json!("ok-slug");
        bad_slug["endpoint"] = json!("ftp://new.example.com/mcp");
        let err = store
            .dispatch("mcp", "servers/create", &bad_slug)
            .unwrap_err();
        assert_eq!(err.status, 400);
        bad_slug["endpoint"] = json!("https://user:pass@new.example.com/mcp");
        let err = store
            .dispatch("mcp", "servers/create", &bad_slug)
            .unwrap_err();
        assert_eq!(err.status, 400);
        // 33 headers exceed the cap.
        bad_slug["endpoint"] = json!("https://new.example.com/mcp");
        bad_slug["headers"] = json!(std::collections::BTreeMap::from_iter(
            (0..33).map(|n| (format!("X-{n}"), "v".to_owned()))
        ));
        let err = store
            .dispatch("mcp", "servers/create", &bad_slug)
            .unwrap_err();
        assert_eq!(err.status, 400);
        // OAuth flow params cannot be smuggled as extra authorization params.
        let mut flow = remote_config("flow-slug", "https://flow.example.com/mcp");
        flow["oauthClient"]["authorizationParams"] = json!("state=evil");
        let err = store.dispatch("mcp", "servers/create", &flow).unwrap_err();
        assert_eq!(err.status, 400);
        // Stdio env keys must be SCREAMING names.
        let stdio = json!({
            "transport": "stdio", "slug": "local-x", "name": "Local X",
            "command": "npx", "env": {"lower": "v"}
        });
        let err = store.dispatch("mcp", "servers/create", &stdio).unwrap_err();
        assert_eq!(err.status, 400);
    }

    #[test]
    fn servers_create_for_bots_and_organization() {
        let store = store();
        let created = store
            .dispatch(
                "mcp",
                "servers/createForBots",
                &json!({
                    "config": remote_config("scoped", "https://scoped.example.com/mcp"),
                    "botIds": ["bot_fixture_helper"]
                }),
            )
            .unwrap();
        assert_eq!(created["allBots"], false);
        let assignments = store
            .dispatch(
                "mcp",
                "assignments/list",
                &json!({"botId": "bot_fixture_helper"}),
            )
            .unwrap();
        assert_eq!(assignments.as_array().unwrap().len(), 1);
        assert_eq!(assignments[0]["serverId"], created["id"]);

        let unknown = store
            .dispatch(
                "mcp",
                "servers/createForBots",
                &json!({
                    "config": remote_config("scoped-2", "https://scoped2.example.com/mcp"),
                    "botIds": ["bot_nope"]
                }),
            )
            .unwrap_err();
        assert_eq!((unknown.code, unknown.status), ("NOT_FOUND", 404));

        let org = store
            .dispatch(
                "mcp",
                "servers/createForOrganization",
                &remote_config("org-new", "https://orgnew.example.com/mcp"),
            )
            .unwrap();
        assert_eq!(org["organization"], true);
        assert_eq!(org["allBots"], true);
    }

    #[test]
    fn servers_update_revision_secret_and_save_access() {
        let store = store();
        let docs = server_by_slug(&store, "docs");
        let edit = json!({"id": docs["id"], "config": remote_config("docs", "https://docs.example.com/mcp"), "expectedRevision": 99});
        let err = store.dispatch("mcp", "servers/update", &edit).unwrap_err();
        assert_eq!((err.code, err.status), ("CONFLICT", 409));

        let mut good = edit.clone();
        good["expectedRevision"] = json!(1);
        good["config"]["name"] = json!("Docs Renamed");
        let updated = store.dispatch("mcp", "servers/update", &good).unwrap();
        assert_eq!(updated["name"], "Docs Renamed");
        assert_eq!(updated["revision"], 2);

        // Secret-only update: remote ok, stdio refused.
        let secret = store
            .dispatch(
                "mcp",
                "servers/update",
                &json!({"id": docs["id"], "secret": "rotated-secret-value"}),
            )
            .unwrap();
        assert_eq!(secret["hasSecret"], true);
        assert!(!secret.to_string().contains("rotated-secret-value"));
        let local = server_by_slug(&store, "local-tools");
        let err = store
            .dispatch(
                "mcp",
                "servers/update",
                &json!({"id": local["id"], "secret": "x"}),
            )
            .unwrap_err();
        assert_eq!(err.status, 400);

        // Save with access narrows the server to the helper alone.
        let current = server_by_slug(&store, "docs");
        let save = json!({
            "id": docs["id"],
            "config": remote_config("docs", "https://docs.example.com/mcp"),
            "expectedRevision": current["revision"],
            "access": {"allBots": false, "botIds": ["bot_fixture_helper"]}
        });
        let saved = store.dispatch("mcp", "servers/save", &save).unwrap();
        assert_eq!(saved["allBots"], false);
        let chief = store
            .dispatch("mcp", "assignments/list", &json!({"botId": KNOWN_BOTS[0]}))
            .unwrap();
        assert!(chief.as_array().unwrap().is_empty());
        let helper = store
            .dispatch("mcp", "assignments/list", &json!({"botId": KNOWN_BOTS[1]}))
            .unwrap();
        assert_eq!(helper.as_array().unwrap().len(), 1);
    }

    #[test]
    fn servers_connect_reuse_add_account_and_agents() {
        let store = store();
        let connected = store
            .dispatch(
                "mcp",
                "servers/connect",
                &json!({
                    "name": "Fresh API", "endpoint": "https://fresh.example.com/mcp",
                    "botId": "bot_fixture_chief", "client": "exact", "capturesLoopback": false
                }),
            )
            .unwrap();
        assert_eq!(connected["server"]["slug"], "fresh-api");
        assert_eq!(connected["signIn"]["status"], "authorization_required");
        assert!(
            !connected["signIn"]["authorizationUrl"]
                .as_str()
                .unwrap()
                .is_empty()
        );

        // Same address, trailing-slash spelling: the same server is reused.
        let again = store
            .dispatch(
                "mcp",
                "servers/connect",
                &json!({
                    "name": "Fresh API", "endpoint": "https://fresh.example.com/mcp/",
                    "client": "mobile", "capturesLoopback": true
                }),
            )
            .unwrap();
        assert_eq!(again["server"]["id"], connected["server"]["id"]);

        // addAccount on a stdio server is refused; on docs it copies bots.
        let local = server_by_slug(&store, "local-tools");
        let err = store
            .dispatch(
                "mcp",
                "servers/addAccount",
                &json!({"id": local["id"], "name": "Work"}),
            )
            .unwrap_err();
        assert_eq!(err.status, 400);

        let docs = server_by_slug(&store, "docs");
        let account = store
            .dispatch(
                "mcp",
                "servers/addAccount",
                &json!({
                    "id": docs["id"], "name": "Work",
                    "headers": {"X-Work": "work-secret-value"},
                    "expectedEndpoint": "https://docs.example.com/mcp"
                }),
            )
            .unwrap();
        assert_eq!(account["accountOfId"], docs["id"]);
        assert_eq!(account["slug"], "docs-work");
        assert_eq!(account["headerKeys"], json!(["X-Work"]));
        assert!(!account.to_string().contains("work-secret-value"));
        let chief = store
            .dispatch("mcp", "assignments/list", &json!({"botId": KNOWN_BOTS[0]}))
            .unwrap();
        assert_eq!(chief.as_array().unwrap().len(), 2);

        // Credential-bearing addAccount against a moved address conflicts.
        let err = store
            .dispatch(
                "mcp",
                "servers/addAccount",
                &json!({
                    "id": docs["id"], "name": "Home",
                    "headers": {"X-Home": "v"},
                    "expectedEndpoint": "https://moved.example.com/mcp"
                }),
            )
            .unwrap_err();
        assert_eq!((err.code, err.status), ("CONFLICT", 409));

        // agents narrows access to the chief alone.
        let agents = store
            .dispatch(
                "mcp",
                "servers/agents",
                &json!({"id": docs["id"], "allBots": false, "botIds": ["bot_fixture_chief"]}),
            )
            .unwrap();
        assert_eq!(agents["server"]["allBots"], false);
        assert_eq!(agents["assignments"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn servers_test_and_tools_cap_at_250() {
        let store = store();
        let docs = server_by_slug(&store, "docs");
        let tools = store
            .dispatch("mcp", "servers/tools", &json!({"id": docs["id"]}))
            .unwrap();
        assert_eq!(tools.as_array().unwrap().len(), 2);
        assert_eq!(tools[0]["name"], "docs_search");

        let mail = server_by_slug(&store, "mail-many");
        let many = store
            .dispatch("mcp", "servers/tools", &json!({"id": mail["id"]}))
            .unwrap();
        assert_eq!(many.as_array().unwrap().len(), 250);
        let tested = store
            .dispatch("mcp", "servers/test", &json!({"id": mail["id"]}))
            .unwrap();
        assert_eq!(tested["health"]["status"], "ok");
        assert_eq!(tested["health"]["toolCount"], 250);

        let unknown = store
            .dispatch("mcp", "servers/tools", &json!({"id": "mcp_server_nope"}))
            .unwrap_err();
        assert_eq!((unknown.code, unknown.status), ("NOT_FOUND", 404));
    }

    #[test]
    fn servers_remove_cascades_assignments() {
        let store = store();
        let docs = server_by_slug(&store, "docs");
        let removed = store
            .dispatch("mcp", "servers/remove", &json!({"id": docs["id"]}))
            .unwrap();
        assert_eq!(removed, json!({"ok": true}));
        let listed = store.dispatch("mcp", "servers/list", &Value::Null).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 3);
        let assignments = store
            .dispatch("mcp", "assignments/all", &Value::Null)
            .unwrap();
        assert!(assignments.as_array().unwrap().is_empty());
        let err = store
            .dispatch("mcp", "servers/remove", &json!({"id": docs["id"]}))
            .unwrap_err();
        assert_eq!(err.status, 404);
    }

    #[test]
    fn assignments_approve_dismiss_and_404s() {
        let store = store();
        let docs = server_by_slug(&store, "docs");
        let approved = store
            .dispatch(
                "mcp",
                "assignments/approve",
                &json!({"botId": "bot_fixture_helper", "serverId": docs["id"]}),
            )
            .unwrap();
        assert_eq!(approved["botId"], "bot_fixture_helper");
        assert_eq!(approved["allowAllTools"], true);
        // Approve is an upsert: a second call returns the same row.
        let again = store
            .dispatch(
                "mcp",
                "assignments/approve",
                &json!({"botId": "bot_fixture_helper", "serverId": docs["id"]}),
            )
            .unwrap();
        assert_eq!(again["id"], approved["id"]);

        let err = store
            .dispatch(
                "mcp",
                "assignments/approve",
                &json!({"botId": "bot_nope", "serverId": docs["id"]}),
            )
            .unwrap_err();
        assert_eq!(err.status, 404);
        let err = store
            .dispatch(
                "mcp",
                "assignments/approve",
                &json!({"botId": "bot_fixture_helper", "serverId": "mcp_server_nope"}),
            )
            .unwrap_err();
        assert_eq!(err.status, 404);
        let err = store
            .dispatch("mcp", "assignments/list", &json!({"botId": "bot_nope"}))
            .unwrap_err();
        assert_eq!(err.status, 404);

        // Dismiss resolves a card only: the assignment survives.
        let dismissed = store
            .dispatch(
                "mcp",
                "assignments/dismiss",
                &json!({"botId": "bot_fixture_helper", "serverId": docs["id"]}),
            )
            .unwrap();
        assert_eq!(dismissed, json!({"ok": true}));
        let all = store
            .dispatch("mcp", "assignments/all", &Value::Null)
            .unwrap();
        assert_eq!(all.as_array().unwrap().len(), 2);
    }

    #[test]
    fn default_clients_get_save_remove_redact() {
        let store = store();
        let got = store
            .dispatch("mcp", "defaultClients/get", &Value::Null)
            .unwrap();
        assert_eq!(got["fromEnvironment"], false);
        assert_eq!(got["clients"][0]["secretSaved"], true);
        assert!(!got.to_string().contains("seed-default-client-secret"));

        let saved = store
            .dispatch(
                "mcp",
                "defaultClients/save",
                &json!({
                    "issuer": "https://accounts.example.com",
                    "clientId": "fixture-default-client",
                    "servers": ["https://docs.example.com/mcp", "https://mail.example.com/sse"]
                }),
            )
            .unwrap();
        // Secret omitted on replace keeps the stored secret.
        assert_eq!(saved["clients"][0]["secretSaved"], true);
        assert_eq!(saved["clients"][0]["servers"].as_array().unwrap().len(), 2);

        let err = store
            .dispatch(
                "mcp",
                "defaultClients/save",
                &json!({
                    "issuer": "https://idp.example.com", "clientId": "c", "servers": []
                }),
            )
            .unwrap_err();
        assert_eq!(err.status, 400);

        let removed = store
            .dispatch(
                "mcp",
                "defaultClients/remove",
                &json!({"issuer": "https://accounts.example.com"}),
            )
            .unwrap();
        assert_eq!(removed["fromEnvironment"], true);
        assert!(removed["clients"].as_array().unwrap().is_empty());
    }

    #[test]
    fn oauth_begin_complete_disconnect_flow() {
        let store = store();
        let docs = server_by_slug(&store, "docs");
        let begin = store
            .dispatch(
                "mcp",
                "oauth/begin",
                &json!({
                    "serverId": docs["id"],
                    "card": {"botId": "bot_fixture_helper", "threadId": "thread_1", "messageId": "msg_1"},
                    "client": "exact", "capturesLoopback": false
                }),
            )
            .unwrap();
        assert_eq!(begin["status"], "authorization_required");
        let session_id = begin["sessionId"].as_str().unwrap().to_owned();
        assert!(
            begin["authorizationUrl"]
                .as_str()
                .unwrap()
                .contains("state=state-1")
        );

        let wrong_state = store
            .dispatch(
                "mcp",
                "oauth/complete",
                &json!({"sessionId": session_id, "code": "abc", "state": "nope"}),
            )
            .unwrap_err();
        assert_eq!(wrong_state.status, 400);

        let completed = store
            .dispatch(
                "mcp",
                "oauth/complete",
                &json!({"sessionId": session_id, "code": "abc", "state": "state-1"}),
            )
            .unwrap();
        assert_eq!(completed, json!({"ok": true}));
        let after = server_by_slug(&store, "docs");
        assert_eq!(after["oauthStatus"], "connected");
        // The card bot gained the server when the sign-in finished.
        let helper = store
            .dispatch("mcp", "assignments/list", &json!({"botId": KNOWN_BOTS[1]}))
            .unwrap();
        assert_eq!(helper.as_array().unwrap().len(), 1);

        // Already-connected and stdio branches.
        let mail = server_by_slug(&store, "mail-many");
        let begin = store
            .dispatch(
                "mcp",
                "oauth/begin",
                &json!({"serverId": mail["id"], "client": "mobile", "capturesLoopback": true}),
            )
            .unwrap();
        assert_eq!(begin["status"], "already_connected");
        let local = server_by_slug(&store, "local-tools");
        let begin = store
            .dispatch(
                "mcp",
                "oauth/begin",
                &json!({"serverId": local["id"], "client": "mobile", "capturesLoopback": true}),
            )
            .unwrap();
        assert_eq!(begin["status"], "authorization_not_requested");

        let err = store
            .dispatch(
                "mcp",
                "oauth/begin",
                &json!({"serverId": "mcp_server_nope", "client": "mobile", "capturesLoopback": true}),
            )
            .unwrap_err();
        assert_eq!(err.status, 404);
        let err = store
            .dispatch(
                "mcp",
                "oauth/complete",
                &json!({"sessionId": "mcp_oauth_session_nope", "code": "x", "state": "state-1"}),
            )
            .unwrap_err();
        assert_eq!(err.status, 404);
        let err = store
            .dispatch(
                "mcp",
                "oauth/begin",
                &json!({
                    "serverId": docs["id"],
                    "redirectUri": "https://evil.example.com/callback",
                    "client": "mobile", "capturesLoopback": true
                }),
            )
            .unwrap_err();
        assert_eq!(err.status, 400);

        let disconnected = store
            .dispatch("mcp", "oauth/disconnect", &json!({"serverId": mail["id"]}))
            .unwrap();
        assert_eq!(disconnected, json!({"ok": true}));
        let after = server_by_slug(&store, "mail-many");
        assert_eq!(after["oauthStatus"], "none");
        assert_eq!(
            after["health"]["message"],
            "Connect this server's account to check it."
        );
    }

    #[test]
    fn connections_catalog_list_begin_complete_rename_revoke() {
        let store = store();
        let catalog = store
            .dispatch("connections", "catalog", &json!({}))
            .unwrap();
        let rows = catalog.as_array().unwrap();
        assert_eq!(rows.len(), 4);
        let gmail = rows.iter().find(|r| r["slug"] == "gmail").unwrap();
        assert_eq!(gmail["connected"], true);
        let slack = rows.iter().find(|r| r["slug"] == "slack").unwrap();
        assert_eq!(slack["connected"], true);

        let searched = store
            .dispatch("connections", "catalog", &json!({"query": "git"}))
            .unwrap();
        assert_eq!(searched.as_array().unwrap().len(), 1);
        assert_eq!(searched[0]["slug"], "github");
        let scoped = store
            .dispatch(
                "connections",
                "catalog",
                &json!({"connectorId": "pipedream"}),
            )
            .unwrap();
        assert_eq!(scoped.as_array().unwrap().len(), 1);
        assert_eq!(scoped[0]["noAuth"], true);
        let unknown = store
            .dispatch("connections", "catalog", &json!({"connectorId": "nope"}))
            .unwrap();
        assert!(unknown.as_array().unwrap().is_empty());

        // Begin -> duplicate-name conflict -> unknown connector -> complete.
        let begun = store
            .dispatch(
                "connections",
                "begin",
                &json!({"provider": "github", "displayName": "Work GitHub"}),
            )
            .unwrap();
        assert_eq!(begun["connectionId"], "connection_1");
        assert!(
            begun["authorizationUrl"]
                .as_str()
                .unwrap()
                .contains("github")
        );
        let dup = store
            .dispatch(
                "connections",
                "begin",
                &json!({"provider": "github", "displayName": "work github"}),
            )
            .unwrap_err();
        assert_eq!((dup.code, dup.status), ("CONFLICT", 409));
        let err = store
            .dispatch(
                "connections",
                "begin",
                &json!({"connectorId": "nope", "provider": "github", "displayName": "X"}),
            )
            .unwrap_err();
        assert_eq!(err.status, 400);
        let err = store
            .dispatch(
                "connections",
                "begin",
                &json!({"provider": "github", "displayName": "   "}),
            )
            .unwrap_err();
        assert_eq!(err.status, 400);

        let completed = store
            .dispatch(
                "connections",
                "complete",
                &json!({"connectionId": "connection_1", "code": "abc"}),
            )
            .unwrap();
        assert_eq!(completed["status"], "connected");
        assert!(
            completed["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!("oauth"))
        );

        let renamed = store
            .dispatch(
                "connections",
                "rename",
                &json!({"connectionId": "connection_1", "displayName": "Personal GitHub"}),
            )
            .unwrap();
        assert_eq!(renamed["displayName"], "Personal GitHub");
        // Renaming onto a second same-provider name conflicts (TS
        // throwConnectionNameConflict).
        store
            .dispatch(
                "connections",
                "begin",
                &json!({"provider": "github", "displayName": "Second GitHub"}),
            )
            .unwrap();
        let conflict_err = store
            .dispatch(
                "connections",
                "rename",
                &json!({"connectionId": "connection_1", "displayName": "Second GitHub"}),
            )
            .unwrap_err();
        assert_eq!((conflict_err.code, conflict_err.status), ("CONFLICT", 409));
        let not_found = store
            .dispatch(
                "connections",
                "rename",
                &json!({"connectionId": "connection_nope", "displayName": "X"}),
            )
            .unwrap_err();
        assert_eq!(not_found.status, 404);

        let revoked = store
            .dispatch(
                "connections",
                "revoke",
                &json!({"connectionId": "connection_fixture_gmail"}),
            )
            .unwrap();
        assert_eq!(revoked, json!({"ok": true}));
        let err = store
            .dispatch(
                "connections",
                "complete",
                &json!({"connectionId": "connection_fixture_gmail"}),
            )
            .unwrap_err();
        assert_eq!(err.status, 409);
        let err = store
            .dispatch(
                "connections",
                "revoke",
                &json!({"connectionId": "connection_nope"}),
            )
            .unwrap_err();
        assert_eq!(err.status, 404);
    }

    #[test]
    fn connections_tools_and_reconnect_organization() {
        let store = store();
        let tools = store
            .dispatch(
                "connections",
                "tools",
                &json!({"connectorId": "composio", "provider": "gmail"}),
            )
            .unwrap();
        assert_eq!(tools.as_array().unwrap().len(), 2);
        assert_eq!(tools[0]["name"], "gmail_fetch_emails");
        assert_eq!(tools[0]["readOnly"], true);
        assert_eq!(tools[1]["readOnly"], false);

        // Not connected yet / unknown connector both read empty (TS).
        let slack_tools = store
            .dispatch(
                "connections",
                "tools",
                &json!({"connectorId": "composio", "provider": "github"}),
            )
            .unwrap();
        assert!(slack_tools.as_array().unwrap().is_empty());
        let unknown = store
            .dispatch(
                "connections",
                "tools",
                &json!({"connectorId": "nope", "provider": "gmail"}),
            )
            .unwrap();
        assert!(unknown.as_array().unwrap().is_empty());

        // Personal connection cannot reconnect as an organization one.
        let err = store
            .dispatch(
                "connections",
                "reconnectOrganization",
                &json!({"connectionId": "connection_fixture_gmail"}),
            )
            .unwrap_err();
        assert_eq!(err.status, 404);
        // Org Slack: connected -> pending + url -> connected + null url.
        let again = store
            .dispatch(
                "connections",
                "reconnectOrganization",
                &json!({"connectionId": "connection_fixture_org_slack"}),
            )
            .unwrap();
        assert!(
            again["authorizationUrl"]
                .as_str()
                .unwrap()
                .contains("slack")
        );
        let settled = store
            .dispatch(
                "connections",
                "reconnectOrganization",
                &json!({"connectionId": "connection_fixture_org_slack"}),
            )
            .unwrap();
        assert_eq!(settled["authorizationUrl"], Value::Null);
        let listed = store.dispatch("connections", "list", &Value::Null).unwrap();
        let org = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "connection_fixture_org_slack")
            .unwrap();
        assert_eq!(org["status"], "connected");
        assert_eq!(org["organization"], true);
    }

    #[test]
    fn mcp_clients_and_consent_flow() {
        let store = store();
        let clients = store.dispatch("mcpClients", "list", &Value::Null).unwrap();
        assert_eq!(clients.as_array().unwrap().len(), 2);
        assert_eq!(clients[0]["label"], "client.example.com");
        assert_eq!(clients[1]["label"], Value::Null);

        let gone = store
            .dispatch(
                "mcpClients",
                "disconnect",
                &json!({"id": "mcp-client-fixture-2"}),
            )
            .unwrap();
        assert_eq!(gone, json!({"ok": true}));
        let err = store
            .dispatch("mcpClients", "disconnect", &json!({"id": "missing-client"}))
            .unwrap_err();
        assert_eq!((err.code, err.status), ("NOT_FOUND", 404));
        assert_eq!(err.message, "MCP client connection not found");

        // Signed consent query: accept registers the client and redirects
        // with a code; deny redirects with an error and registers nothing.
        let query = "sig=fixture&state=xyz&client_id=new-client-1&redirect_uri=https%3A%2F%2Fapp.example.com%2Fcallback";
        let accepted = store
            .dispatch("mcpConsent", "", &json!({"accept": true, "query": query}))
            .unwrap();
        assert_eq!(
            accepted["url"],
            "https://app.example.com/callback?code=mcp_consent_fixture&state=xyz"
        );
        let clients = store.dispatch("mcpClients", "list", &Value::Null).unwrap();
        let registered = clients
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "new-client-1")
            .expect("consented client registered");
        assert_eq!(registered["label"], "app.example.com");

        let denied = store
            .dispatch(
                "mcpConsent",
                "",
                &json!({"accept": false, "query": query.replace("new-client-1", "denied-client")}),
            )
            .unwrap();
        assert!(
            denied["url"]
                .as_str()
                .unwrap()
                .contains("error=access_denied")
        );
        let clients = store.dispatch("mcpClients", "list", &Value::Null).unwrap();
        assert!(
            !clients
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["id"] == "denied-client")
        );

        // Unsigned or empty queries cannot continue authorization.
        let err = store
            .dispatch(
                "mcpConsent",
                "",
                &json!({"accept": true, "query": "redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb"}),
            )
            .unwrap_err();
        assert_eq!(err.status, 400);
        let err = store
            .dispatch("mcpConsent", "", &json!({"accept": true, "query": ""}))
            .unwrap_err();
        assert_eq!(err.status, 400);
    }

    #[test]
    fn unknown_procedure_is_typed_not_found() {
        let store = store();
        let err = store
            .dispatch("mcp", "servers/nope", &Value::Null)
            .unwrap_err();
        assert_eq!((err.code, err.status), ("NOT_FOUND", 404));
    }

    #[tokio::test]
    async fn router_serves_envelope_paths() {
        let app = router();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/mcp/servers/list")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":null}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["json"].as_array().unwrap().len(), 4);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/mcpConsent")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"accept":false,"query":"sig=x&redirect_uri=https://a.example/cb"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
}
