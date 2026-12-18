//! Cloud coding agents (TOOL-24): the provider
//! trait every remote agent service speaks, the
//! deployment connection built from the environment,
//! and the seam a person's own environments plug
//! into (TOOL-26). TS source:
//! `packages/adapter-kit/src/cloud-agents.ts` and
//! `packages/adapters/src/cloud-agents/`.

pub mod cursor;
pub mod emulator;
pub mod env;
pub mod mcp_transport;
pub mod t3code;
pub mod t3code_protocol;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::types::AbortSignal;

/// Where a remote agent run stands (TS
/// `CloudAgentStatus`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudAgentStatus {
    Running,
    Finished,
    Failed,
    Cancelled,
    Expired,
}

impl CloudAgentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CloudAgentStatus::Running => "running",
            CloudAgentStatus::Finished => "finished",
            CloudAgentStatus::Failed => "failed",
            CloudAgentStatus::Cancelled => "cancelled",
            CloudAgentStatus::Expired => "expired",
        }
    }

    pub fn parse(text: &str) -> Self {
        match text {
            "finished" => CloudAgentStatus::Finished,
            "failed" => CloudAgentStatus::Failed,
            "cancelled" => CloudAgentStatus::Cancelled,
            "expired" => CloudAgentStatus::Expired,
            _ => CloudAgentStatus::Running,
        }
    }
}

/// What a provider can do (TS `CloudAgentCapabilities`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloudAgentCapabilities {
    pub launch: bool,
    pub reply: bool,
    pub cancel: bool,
    /// True when the adapter never leaves the process.
    pub offline: bool,
}

/// A provider's self-description.
#[derive(Clone, Debug)]
pub struct CloudAgentInfo {
    pub id: String,
    pub contract_version: &'static str,
    pub adapter_version: &'static str,
    pub capabilities: CloudAgentCapabilities,
}

/// One picture on a launch or reply (TS
/// `CloudAgentImage`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloudAgentImage {
    Url { url: String },
    Data { mime_type: String, data: String },
}

impl CloudAgentImage {
    pub fn to_json(&self) -> Value {
        match self {
            CloudAgentImage::Url { url } => json!({ "url": url }),
            CloudAgentImage::Data { mime_type, data } => {
                json!({ "data": data, "mimeType": mime_type })
            }
        }
    }
}

/// A launch request. Repeated launches with the
/// idempotency key resolve to the same remote agent.
#[derive(Clone, Debug)]
pub struct LaunchRequest {
    pub idempotency_key: String,
    pub prompt: String,
    pub repository: Option<String>,
    pub images: Vec<CloudAgentImage>,
    pub open_pr: Option<bool>,
}

/// A follow-up request.
#[derive(Clone, Debug)]
pub struct ReplyRequest {
    pub prompt: String,
    pub images: Vec<CloudAgentImage>,
}

/// One remote agent as a provider sees it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub id: String,
    pub title: String,
    pub status: CloudAgentStatus,
    pub url: String,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    pub latest_run_id: Option<String>,
}

/// Why a provider definitively refused (TS
/// `CloudAgentRequestRejected` reasons).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    NotFound,
    Expired,
    Invalid,
}

/// Why a provider asks the caller to retry later
/// (TS `CloudAgentRetryLater` reasons).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryReason {
    Credential,
    RateLimited,
    Unavailable,
}

/// How a provider call failed. `Unclear` carries no
/// provider text: bodies and secrets never reach a
/// log, a card, or the model (T24-26).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudAgentError {
    Rejected(RejectReason),
    RetryLater { reason: RetryReason, after: Option<Duration> },
    Unclear,
}

impl CloudAgentError {
    pub fn rejected(reason: RejectReason) -> Self {
        CloudAgentError::Rejected(reason)
    }

    pub fn retry_later(reason: RetryReason, after: Option<Duration>) -> Self {
        CloudAgentError::RetryLater { reason, after }
    }
}

impl std::fmt::Display for CloudAgentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloudAgentError::Rejected(_) => {
                write!(formatter, "Cloud agent request was rejected. Check the provider configuration and request.")
            }
            CloudAgentError::RetryLater { reason: RetryReason::Credential, .. } => {
                write!(formatter, "Cloud agent credential was rejected.")
            }
            CloudAgentError::RetryLater { reason: RetryReason::RateLimited, .. } => {
                write!(formatter, "Cloud agent requests are rate limited.")
            }
            CloudAgentError::RetryLater { reason: RetryReason::Unavailable, .. } => {
                write!(formatter, "Cloud agent provider is unavailable.")
            }
            CloudAgentError::Unclear => write!(formatter, "Cloud agent operation unclear."),
        }
    }
}

impl std::error::Error for CloudAgentError {}

/// The call context one provider operation runs
/// under (TS `AdapterContext`): the agent row's
/// identity, never provider or model text.
#[derive(Clone, Debug)]
pub struct CloudCallContext {
    pub operation_id: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub signal: AbortSignal,
}

impl CloudCallContext {
    pub fn new(
        operation_id: impl Into<String>,
        space_id: impl Into<String>,
        user_id: impl Into<String>,
        bot_id: impl Into<String>,
    ) -> Self {
        Self {
            operation_id: operation_id.into(),
            space_id: space_id.into(),
            user_id: user_id.into(),
            bot_id: bot_id.into(),
            signal: AbortSignal::new(),
        }
    }

    pub fn with_signal(mut self, signal: AbortSignal) -> Self {
        self.signal = signal;
        self
    }
}

/// A remote cloud agent service (TOOL-24 contract).
#[async_trait]
pub trait CloudAgentProvider: Send + Sync {
    fn describe(&self) -> CloudAgentInfo;

    async fn launch(
        &self,
        request: &LaunchRequest,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError>;

    async fn get(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError>;

    async fn reply(
        &self,
        id: &str,
        request: &ReplyRequest,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError>;

    async fn cancel(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError>;
}

/// A credential bound to one authorized space (TS
/// `CloudAgentConnection`): rotation fails closed
/// for existing agents because the key changes.
pub struct CloudAgentConnection {
    pub provider: Arc<dyn CloudAgentProvider>,
    pub key: String,
    /// A user's own environment, disclosed for
    /// consent; a new one asks again.
    pub base_url: Option<String>,
    /// Only the offline emulator may be available
    /// in every space.
    pub space_id: Option<String>,
}

impl CloudAgentConnection {
    pub fn enabled_for(&self, space_id: &str) -> bool {
        cloud_agents_enabled_conn(self, space_id)
    }
}

fn cloud_agents_enabled_conn(connection: &CloudAgentConnection, space_id: &str) -> bool {
    match &connection.space_id {
        Some(named) => named == space_id,
        None => connection.provider.describe().capabilities.offline,
    }
}

/// Whether a connection may serve this space (T24-1/T24-2).
pub fn cloud_agents_enabled(
    connection: Option<&CloudAgentConnection>,
    space_id: &str,
) -> bool {
    connection.is_some_and(|connection| cloud_agents_enabled_conn(connection, space_id))
}

/// Who may start work for an actor (TOOL-26 seam,
/// defined by TOOL-24): a person's own connected
/// environments. `bot_ids` present means each
/// agent's permission must cover the whole bridge
/// protocol; absent lists for owner consent.
#[derive(Clone, Debug)]
pub struct CloudAgentActor {
    pub space_id: String,
    pub user_id: String,
    pub bot_ids: Option<Vec<String>>,
}

#[async_trait]
pub trait UserCloudAgents: Send + Sync {
    /// The actor's connection for new agents, if any.
    async fn for_actor(
        &self,
        actor: &CloudAgentActor,
    ) -> Option<Arc<CloudAgentConnection>>;

    /// Every environment the actor connected in the space.
    async fn list_for_actor(
        &self,
        actor: &CloudAgentActor,
    ) -> Vec<Arc<CloudAgentConnection>>;

    /// Resolve a stored key; with `bot_ids`, require
    /// current permission to start new work.
    async fn for_key(
        &self,
        key: &str,
        actor: &CloudAgentActor,
    ) -> Option<Arc<CloudAgentConnection>>;
}

/// The prefix a person's own environments are keyed
/// by (TS `USER_CLOUD_AGENT_KEY_PREFIX`).
pub const USER_CLOUD_AGENT_KEY_PREFIX: &str = "mcp:";

/// An https address without userinfo, as stored on
/// a card or row (TS `cloudAgentHttpsUrl`): the
/// value itself when it qualifies, else `None`.
pub fn cloud_agent_https_url(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    let rest = value.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || authority.bytes().any(|byte| byte <= b' ')
    {
        return None;
    }
    // A port, when present, must be numeric or empty
    // (the URL parser refuses the whole value for a
    // non-numeric port). A bracketed host's colons are
    // inside the brackets, never a port split.
    let port = if authority.starts_with('[') {
        authority.rsplit_once("]:").map(|(_, port)| port)
    } else {
        authority.rsplit_once(':').map(|(_, port)| port)
    };
    if let Some(port) = port
        && !port.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(value.to_owned())
}
