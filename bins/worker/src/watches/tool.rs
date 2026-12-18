//! The `tool` watch kind (MEM-26 T1–T7): call one connected tool
//! unattended, only when it is a declared read the owner's rules
//! allow without asking, and fingerprint its result. TS source:
//! `readTool` in `routine-watch.ts`.
//!
//! The connector seam is a trait: the live connector provider
//! (CON-7/10 discovery and execution) is not wired into the
//! worker yet, so production composition passes none and the kind
//! pauses unavailable, exactly TS without a connector.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};
use sqlx::Row;

use rakazo_contracts::routines::StoredRoutineWatchState;
use rakazo_core::approval_policy::watch_tool_refusal;
use rakazo_core::approval_rules::{
    AppToolRoute, connector_tool_approval_identity,
};
use rakazo_core::approvals::connector_kind_from_tool_name;
use rakazo_core::routines::watch::{
    compare_reading, read_items, sha256, stable_stringify, tool_result_text, utf16_slice,
};
use rakazo_db::RoutineRepository;

use super::args::resolve_watch_args;
use super::{WatchError, WatchKind, WatchOutcome, WatchTarget};

/// One tool as discovery describes it (TS `ConnectorTool` fields the check reads).
#[derive(Clone, Debug, PartialEq)]
pub struct WatchToolDescriptor {
    pub name: String,
    pub previous_name: Option<String>,
    pub read_only: Option<bool>,
    pub explicit_approval: bool,
    pub batch: bool,
    pub route: Option<WatchToolRoute>,
}

/// Where a call goes (TS `ConnectorTool.route`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchToolRoute {
    pub connector_id: String,
    pub tool_name: String,
    pub connection_id: Option<String>,
    pub resource_id: Option<String>,
}

/// What a call returned (TS's result/error stream events, settled).
#[derive(Clone, Debug)]
pub enum WatchToolOutcome {
    Data(Value),
    Error(String),
}

/// The context connectors see (TS `AdapterContext` + connected connections):
/// the kinds of this owner's connected integrations in this space.
#[derive(Clone, Debug)]
pub struct WatchToolContext {
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub connected_kinds: Vec<String>,
}

/// The connector seam (CON-7/10's provider when it lands).
#[async_trait]
pub trait WatchConnectors: Send + Sync {
    async fn discover(
        &self,
        ctx: &WatchToolContext,
    ) -> Result<Vec<WatchToolDescriptor>, WatchError>;
    async fn resolve(
        &self,
        ctx: &WatchToolContext,
        name: &str,
    ) -> Result<Option<WatchToolDescriptor>, WatchError>;
    async fn execute(
        &self,
        ctx: &WatchToolContext,
        name: &str,
        args: &Map<String, Value>,
        route: Option<&WatchToolRoute>,
    ) -> Result<WatchToolOutcome, String>;
}

pub struct ToolWatchKind {
    repo: RoutineRepository,
    connectors: Option<Arc<dyn WatchConnectors>>,
}

impl ToolWatchKind {
    pub fn new(repo: RoutineRepository, connectors: Option<Arc<dyn WatchConnectors>>) -> Self {
        Self { repo, connectors }
    }
}

/// A batch or explicit-approval tool is never a declared read.
fn declared_read(tool: &WatchToolDescriptor) -> Option<bool> {
    if tool.explicit_approval {
        Some(false)
    } else if tool.batch {
        None
    } else {
        tool.read_only
    }
}

fn clip(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.encode_utf16().count() > 500 {
        format!("{}…", utf16_slice(trimmed, 500))
    } else {
        trimmed.to_owned()
    }
}

/// Strip Composio's per-call log references before tracking or fingerprinting.
fn without_call_logs(data: &Value) -> Value {
    match data {
        Value::Object(record) => Value::Object(
            record
                .iter()
                .filter(|(key, _)| key.as_str() != "logId" && key.as_str() != "logIds")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn error_text(error: &str) -> String {
    error.to_owned()
}

#[async_trait]
impl WatchKind for ToolWatchKind {
    async fn check(
        &self,
        target: &WatchTarget,
        now_iso: &str,
    ) -> Result<WatchOutcome, WatchError> {
        let Some(connectors) = &self.connectors else {
            return Err(WatchError::Permanent(
                "No integrations are available to check.".to_owned(),
            ));
        };
        let tool_name = target.watch.tool.clone().unwrap_or_default();
        let connected_kinds = self
            .connected_kinds(&target.space_id, &target.user_id)
            .await;
        let ctx = WatchToolContext {
            space_id: target.space_id.clone(),
            user_id: target.user_id.clone(),
            bot_id: target.bot_id.clone(),
            connected_kinds,
        };
        let tools = connectors.discover(&ctx).await.map_err(|error| {
            WatchError::ToolFailed(format!(
                "Could not list the integration's tools: {}",
                error_message(&error)
            ))
        })?;
        let empty_args = serde_json::Map::new();
        let args = resolve_watch_args(
            target.watch.args.as_ref().unwrap_or(&empty_args),
            chrono::DateTime::parse_from_rfc3339(now_iso)
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(0),
            target.timezone.as_deref(),
        );
        let resolved = match tools.iter().find(|tool| tool.name == tool_name) {
            Some(tool) => Some(tool.clone()),
            None => match connectors.resolve(&ctx, &tool_name).await {
                Ok(resolved) => resolved,
                Err(error) => {
                    tracing::warn!(
                        routine_id = %target.id,
                        class = "watch_tool_lookup",
                        reason = error_message(&error),
                        "routine watch tool lookup failed"
                    );
                    return Err(WatchError::ToolFailed(
                        "Could not look up the integration's tool.".to_owned(),
                    ));
                }
            },
        };
        let Some(resolved) = resolved else {
            return Err(WatchError::ToolFailed(format!(
                "No connected integration has a tool named {tool_name}."
            )));
        };
        let route = resolved.route.as_ref().map(|route| AppToolRoute {
            connection_id: route.connection_id.as_deref(),
            connector_id: route.connector_id.as_str(),
            resource_id: route.resource_id.as_deref(),
            tool_name: route.tool_name.as_str(),
        });
        let (approval_name, aliases) = connector_tool_approval_identity(
            &resolved.name,
            route.as_ref(),
            resolved.previous_name.as_deref(),
        );
        let connector_kind = connector_kind_from_tool_name(
            &approval_name,
            &ctx.connected_kinds
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        let rules = self.approval_rules(target).await?;
        let alias_refs: Vec<&str> = aliases.iter().map(String::as_str).collect();
        if let Some(refusal) = watch_tool_refusal(
            &approval_name,
            declared_read(&resolved),
            &alias_refs,
            Some(&connector_kind),
            &rules,
        ) {
            return Err(WatchError::Permanent(refusal));
        }
        let outcome = connectors
            .execute(&ctx, &tool_name, &args, resolved.route.as_ref())
            .await;
        let (data, failure): (Value, Option<String>) = match outcome {
            Ok(WatchToolOutcome::Data(data)) => {
                let failure = match &data {
                    Value::Object(record)
                        if record.get("isError") == Some(&Value::Bool(true))
                            || record
                                .get("error")
                                .is_some_and(|error| !error.is_null()) =>
                    {
                        let source = record
                            .get("error")
                            .filter(|error| !error.is_null())
                            .unwrap_or(&data);
                        let text = tool_result_text(source);
                        (!text.is_empty()).then_some(text)
                    }
                    _ => None,
                };
                (data, failure)
            }
            Ok(WatchToolOutcome::Error(message)) => (Value::Null, Some(message)),
            Err(message) => (Value::Null, Some(message)),
        };
        if let Some(failure) = failure {
            return Err(WatchError::ToolFailed(format!(
                "{tool_name} failed: {}",
                clip(&error_text(&failure))
            )));
        }
        // Strip Composio's per-call log references before tracking or fingerprinting; only the
        // note the bot reads is unwrapped.
        let compared = if resolved
            .route
            .as_ref()
            .is_some_and(|route| route.connector_id == "composio")
        {
            without_call_logs(&data)
        } else {
            data.clone()
        };
        let reading = match &target.watch.track {
            Some(track) => read_items(&compared, track, &[])
                .map_err(WatchError::Permanent)?,
            None => rakazo_core::routines::watch::Reading {
                fingerprint: sha256(&stable_stringify(&compared)),
                entries: None,
                detail: {
                    let text = clip(&tool_result_text(&data));
                    (!text.is_empty()).then_some(text)
                },
                secrets: Vec::new(),
                items: None,
            },
        };
        let (changed, state) = compare_reading(
            target.watch_state.as_ref(),
            reading,
            now_iso,
            target.event_filter.as_ref(),
        )
        .map_err(WatchError::Permanent)?;
        Ok(WatchOutcome {
            changed,
            state: StoredRoutineWatchState {
                base: state,
                mcp: None,
            },
            batch: None,
            delay_ms: 0,
        })
    }
}

fn error_message(error: &WatchError) -> String {
    match error {
        WatchError::Permanent(text) | WatchError::ToolFailed(text) => text.clone(),
        WatchError::Retry(Some(text)) => text.clone(),
        WatchError::Retry(None) => "retry".to_owned(),
        WatchError::KeysUnavailable => "vault keys unavailable".to_owned(),
        WatchError::CorruptMcpState => "corrupt MCP state".to_owned(),
        WatchError::Other => "unknown error".to_owned(),
    }
}

impl ToolWatchKind {
    /// The external ids of this owner's connections in this space
    /// (TS `connectedContextFor`'s kinds; the space-tool policy
    /// filter is CON's seam).
    async fn connected_kinds(&self, space_id: &str, user_id: &str) -> Vec<String> {
        let rows = sqlx::query(
            r#"SELECT "externalId" FROM connections WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(space_id)
        .bind(user_id)
        .fetch_all(self.repo.pool())
        .await;
        match rows {
            Ok(rows) => rows
                .iter()
                .filter_map(|row| row.try_get::<String, _>("externalId").ok())
                .collect(),
            Err(error) => {
                tracing::warn!(error = %error, class = "watch_connections", "connected kinds read failed");
                Vec::new()
            }
        }
    }

    /// The owner's approval rules (one copy, TS `listApprovalRules`).
    async fn approval_rules(
        &self,
        target: &WatchTarget,
    ) -> Result<Vec<rakazo_contracts::integrations::ActionApprovalRule>, WatchError> {
        let mut tx = self
            .repo
            .pool()
            .begin()
            .await
            .map_err(|_| WatchError::Other)?;
        let scope = rakazo_db::approval_settings::MemberScope {
            user_id: &target.user_id,
            space_id: &target.space_id,
        };
        let (_, rules) = rakazo_db::approval_settings::list_rules(&mut tx, &scope, None)
            .await
            .map_err(|_| WatchError::Other)?;
        Ok(rules)
    }
}
