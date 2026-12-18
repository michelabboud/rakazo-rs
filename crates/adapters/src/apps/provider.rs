//! App connectors (CON-10): the trait every integration
//! provider answers through — catalog, sign-in, identity,
//! tool discovery, and streamed execution — plus the
//! context and errors its calls carry. TS
//! `packages/adapter-kit/src/interfaces.ts` (the
//! `ComposioConnectorLike` surface) and `connectors.ts`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde_json::{Map, Value};
use sqlx::PgConnection;

use rakazo_contracts::integrations::ConnectionCatalogItem;

/// One call's stream (TS `AsyncIterable<ConnectorEvent>`).
pub type ConnectorStream =
    Pin<Box<dyn futures_util::Stream<Item = Result<ConnectorEvent, AppError>> + Send>>;

/// The recheck a prepared connector carries (TS
/// `prepareForTransaction`'s boolean): still configured
/// with the same saved bytes.
pub type PreparedRecheck = Arc<
    dyn for<'a> Fn(&'a mut PgConnection) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>
        + Send
        + Sync,
>;

/// A connector prepared for one transaction together with
/// its recheck (plan contract).
pub struct PreparedConnector {
    pub connector: Arc<dyn AppConnector>,
    pub recheck: PreparedRecheck,
}

/// Signal to work in progress (TS `AdapterContext.signal`).
#[derive(Clone, Default)]
pub struct CancelSignal {
    flag: Arc<AtomicBool>,
}

impl CancelSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// One tool-call hook (TS `(tool, args) => Promise<void>`).
pub type ToolCallHook =
    Arc<dyn Fn(&ToolSpec, &Map<String, Value>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// The compaction hook (TS
/// `(estimatedTokens) => Promise<void>`).
pub type CompactionHook = Arc<dyn Fn(usize) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Who a connector call acts for, and what it may touch
/// (TS `AdapterContext`, narrowed to the apps surface).
#[derive(Clone)]
pub struct AppContext {
    pub operation_id: String,
    pub space_id: String,
    pub user_id: String,
    pub organization_id: Option<String>,
    pub connected_accounts: Vec<ConnectedAccount>,
    pub signal: CancelSignal,
    pub deadline: Option<Instant>,
    pub on_tool_call: Option<ToolCallHook>,
    pub on_compaction: Option<CompactionHook>,
}

impl AppContext {
    pub fn new(space_id: &str, user_id: &str, connected_accounts: Vec<ConnectedAccount>) -> Self {
        Self {
            operation_id: rakazo_auth::generate_session_token()
                .unwrap_or_else(|_| "operation".to_string()),
            space_id: space_id.to_string(),
            user_id: user_id.to_string(),
            organization_id: None,
            connected_accounts,
            signal: CancelSignal::new(),
            deadline: None,
            on_tool_call: None,
            on_compaction: None,
        }
    }

    pub fn with_organization(mut self, organization_id: &str) -> Self {
        self.organization_id = Some(organization_id.to_string());
        self
    }

    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn is_cancelled(&self) -> bool {
        self.signal.is_cancelled()
    }
}

/// One locally authorized connection a call may use (TS
/// `ConnectedAccount` / `ConnectedConnector`).
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectedAccount {
    pub connection_id: String,
    pub connector_id: String,
    pub external_id: String,
    pub subject: String,
    /// The person's name for this connection (TS
    /// `displayName`).
    pub display_name: String,
    /// The provider's own reference for the remote
    /// account, when recorded (TS `providerRef`).
    pub provider_ref: Option<String>,
    pub organization_id: Option<String>,
}

/// How a connector failed, in the words the caller
/// repeats (TS `AppError`).
#[derive(Clone, Debug, PartialEq)]
pub enum AppError {
    /// The provider still needs a person at its sign-in
    /// page: the redirect to open, and the wait hint.
    NeedsSignIn { redirect_url: String, retry_after_ms: u64 },
    /// The connected account is dead: reconnect it.
    ReconnectNeeded,
    /// The sign-in is still pending; read the row again in
    /// `retry_after_ms`.
    StillPending { retry_after_ms: u64 },
    /// The provider refused specifically this request;
    /// retrying it unchanged will not help.
    Refused(String),
    /// The provider or network failed; retrying may work.
    Unavailable(String),
    /// A directory (catalog) read failed.
    DirectoryUnavailable(String),
    /// The connector is not signed in to this account.
    NotSignedIn,
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppError::NeedsSignIn { redirect_url, .. } => {
                write!(f, "sign-in needed: {redirect_url}")
            }
            AppError::ReconnectNeeded => f.write_str("this connection needs reconnecting"),
            AppError::StillPending { .. } => f.write_str("sign-in is still pending"),
            AppError::Refused(message) => f.write_str(message),
            AppError::Unavailable(message) => f.write_str(message),
            AppError::DirectoryUnavailable(message) => f.write_str(message),
            AppError::NotSignedIn => f.write_str("not signed in"),
        }
    }
}

impl std::error::Error for AppError {}

/// Writing arguments a tool drafts itself (TS
/// `OutgoingDraftDescriptor`).
#[derive(Clone, Debug, PartialEq)]
pub enum OutgoingDraft {
    Email {
        source: String,
        defaults: HashMap<String, String>,
        keys_to: String,
        keys_body: String,
        keys_subject: Option<String>,
        recipient_alias: Option<String>,
    },
    Post {
        source: String,
        defaults: HashMap<String, String>,
        keys_body: String,
        keys_reply_to: Option<String>,
        post_link: Option<String>,
    },
}

/// Where a batch tool's named actions live (TS
/// `ToolBatch`, without its resolve closure).
#[derive(Clone, Debug, PartialEq)]
pub struct ToolBatch {
    pub items: String,
    pub action: String,
    pub arguments: String,
    pub accepts_single: bool,
    pub approval_connection_id: Option<String>,
    pub approval_connection_name: Option<String>,
    pub approval_connection_revision: Option<u64>,
    pub outgoing_drafts: HashMap<String, OutgoingDraft>,
}

/// In-process routing metadata for one tool (TS
/// `ConnectorRoute`).
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectorRoute {
    pub connector_id: String,
    pub tool_name: String,
    pub resource_id: Option<String>,
    pub resource_revision: Option<Value>,
    pub connection_id: Option<String>,
    pub catalog_group: Option<String>,
    pub app_resource_uri: Option<String>,
}

/// One tool during discovery and execution (TS
/// `ConnectorTool`).
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub previous_name: Option<String>,
    pub description: String,
    pub input_schema: Value,
    pub outgoing_draft: Option<OutgoingDraft>,
    pub read_only: Option<bool>,
    pub tool_discovery: bool,
    pub explicit_approval: bool,
    pub batch: Option<ToolBatch>,
    pub label: Option<String>,
    pub route: Option<Box<ConnectorRoute>>,
    pub app_resource_uri: Option<String>,
}

/// The parts a connector implements beyond the required
/// surface (TS `traits()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConnectorTraits {
    pub catalog: bool,
    pub before_sign_in: bool,
    pub begin: bool,
    pub discover: bool,
    pub app_tools: bool,
    pub direct_tools: bool,
    pub execute: bool,
    pub identity: bool,
    pub revoke: bool,
    pub resolve_account: bool,
    pub account_refs: bool,
}

/// One recorded app-side account (TS `ConnectedAccount`
/// passed to the connector).
#[derive(Clone, Debug, PartialEq)]
pub struct AccountRef {
    pub connector_id: String,
    pub connection_id: String,
    pub external_id: String,
    pub subject: Option<String>,
}

/// Start a sign-in (TS `BeginRequest.begin`).
#[derive(Clone, Debug, PartialEq)]
pub struct BeginRequest {
    pub connector: String,
    pub user_id: String,
    pub space_id: String,
    pub organization_id: Option<String>,
}

impl BeginRequest {
    /// Whether the request came through a named connector
    /// rather than an implicit default.
    pub fn is_named(&self) -> bool {
        !self.connector.is_empty()
    }
}

/// What starting a sign-in produced; the redirect is the
/// only piece a person acts on (TS `BeginOutcome`).
#[derive(Clone, Debug, PartialEq)]
pub enum BeginOutcome {
    Redirect { url: String },
    SignInStarted { account: ConnectedAccount },
    AlreadySignedIn { account: ConnectedAccount },
}

/// The prefix a tool call was resolved from (TS
/// `ConnectorCatalogItem`).
pub type CatalogItem = ConnectionCatalogItem;

/// What one signed-in identity says (TS
/// `AccountIdentity`).
#[derive(Clone, Debug, PartialEq)]
pub struct AccountIdentity {
    pub username: Option<String>,
    pub profile_url: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}

/// An MCP app shown for one successful call (TS
/// `ConnectorApp`).
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectorApp {
    pub server: String,
    pub html: String,
    pub connect_domains: Vec<String>,
    pub resource_domains: Vec<String>,
    pub prefers_border: bool,
}

/// One streamed execution event (TS `ConnectorEvent`).
#[derive(Clone, Debug, PartialEq)]
pub enum ConnectorEvent {
    Log { message: String },
    Result { data: Value },
    App { app: ConnectorApp },
    Error { message: String, log_ids: Vec<String> },
}

/// One tool invocation (TS `ConnectorCall`).
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectorCallSpec {
    pub tool: String,
    pub args: Map<String, Value>,
    pub connection_id: Option<String>,
    pub execution_id: String,
    pub route: Option<ConnectorRoute>,
    pub with_app: bool,
    pub with_catalog_schemas: bool,
}

/// The one connector surface (CON-10 contract): required
/// methods answer every call; optional parts default to
/// the TS absence behavior and `traits()` says which are
/// present.
#[async_trait::async_trait]
pub trait AppConnector: Send + Sync {
    fn connector_id(&self) -> &str;

    fn traits(&self) -> ConnectorTraits {
        ConnectorTraits::default()
    }

    /// Prepare for one transaction: the connector to use
    /// and its recheck, when configured connectors differ.
    async fn prepare_for_transaction(
        &self,
        _pool: &sqlx::PgPool,
    ) -> Result<Option<PreparedConnector>, AppError> {
        Ok(None)
    }

    async fn catalog(&self, _context: &AppContext) -> Result<Vec<CatalogItem>, AppError> {
        Err(AppError::Unavailable("catalog is not available".to_string()))
    }

    async fn list_app_tools(
        &self,
        _context: &AppContext,
        _account_slug: &str,
    ) -> Result<Vec<ToolSpec>, AppError> {
        Ok(Vec::new())
    }

    async fn discover_tools(
        &self,
        _context: &AppContext,
    ) -> Result<Vec<ToolSpec>, AppError> {
        Ok(Vec::new())
    }

    async fn resolve_call(
        &self,
        _context: &AppContext,
        _call: &ConnectorCallSpec,
    ) -> Result<Option<(ConnectorCallSpec, ToolSpec)>, AppError> {
        Ok(None)
    }

    async fn execute(
        &self,
        _context: &AppContext,
        _call: &ConnectorCallSpec,
    ) -> Result<ConnectorStream, AppError> {
        Err(AppError::Unavailable("execution is not available".to_string()))
    }

    async fn connected_external_ids(
        &self,
        _context: &AppContext,
    ) -> Result<Vec<String>, AppError> {
        Ok(Vec::new())
    }

    async fn connected_refs(&self, _context: &AppContext) -> Result<Vec<AccountRef>, AppError> {
        Ok(Vec::new())
    }

    async fn reconnect_refs(
        &self,
        _context: &AppContext,
        _refs: &[AccountRef],
    ) -> Result<Vec<AccountRef>, AppError> {
        Ok(Vec::new())
    }

    async fn needs_reconnect(
        &self,
        _context: &AppContext,
        account: &ConnectedAccount,
    ) -> Result<bool, AppError> {
        let _ = account;
        Ok(false)
    }

    async fn connection_ready(
        &self,
        _context: &AppContext,
        _account: &ConnectedAccount,
    ) -> Result<bool, AppError> {
        Ok(true)
    }

    async fn begin(
        &self,
        _context: &AppContext,
        request: &BeginRequest,
    ) -> Result<BeginOutcome, AppError> {
        let _ = request;
        Err(AppError::Unavailable("sign-in is not available".to_string()))
    }

    async fn complete(&self, _context: &AppContext, _account: &ConnectedAccount) -> Result<(), AppError> {
        Ok(())
    }

    async fn revoke(&self, _context: &AppContext, _account: &ConnectedAccount) -> Result<(), AppError> {
        Ok(())
    }

    async fn resolve_account_id(
        &self,
        _context: &AppContext,
        _call: &ConnectorCallSpec,
    ) -> Result<Option<String>, AppError> {
        Ok(None)
    }

    async fn accounts_before_sign_in(
        &self,
        _context: &AppContext,
    ) -> Result<Option<Vec<ConnectedAccount>>, AppError> {
        Ok(None)
    }

    async fn account_identity(
        &self,
        _context: &AppContext,
        _account: &ConnectedAccount,
    ) -> Result<Option<AccountIdentity>, AppError> {
        Ok(None)
    }

    async fn cancel_authorization(
        &self,
        _context: &AppContext,
        _account: &ConnectedAccount,
    ) -> Result<(), AppError> {
        Ok(())
    }

    async fn revoke_unreferenced(&self, _context: &AppContext) -> Result<(), AppError> {
        Ok(())
    }

    async fn warm_directory(&self, _context: &AppContext) -> Result<(), AppError> {
        Ok(())
    }

    async fn end_run(&self, _context: &AppContext) -> Result<(), AppError> {
        Ok(())
    }
}
