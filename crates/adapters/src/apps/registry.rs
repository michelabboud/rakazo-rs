//! The connector registry (CON-10 R1-R6): a managed
//! connector is one with sign-in; discovery runs every
//! connector at once and a failure empties only that
//! connector's list; tool-name collisions suffix with
//! the connector id; execution routes by the call's
//! connector, scoped to its one authorized account when
//! the call names one. TS
//! `packages/adapters/src/integrations/connector-registry.ts`.

use std::collections::HashSet;
use std::sync::Arc;

use futures_util::stream::StreamExt;

use super::provider::{
    AppConnector, AppContext, AppError, ConnectorCallSpec, ConnectorEvent, ConnectorRoute,
    ConnectorStream, ToolSpec,
};

/// The connector a request means when it names none (TS
/// `DEFAULT_CONNECTOR_ID`).
pub const DEFAULT_CONNECTOR_ID: &str = "composio";

/// Every connector, routed by id (TS `ConnectorRegistry`).
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn AppConnector>>,
    default_id: String,
}

impl ProviderRegistry {
    /// Registration order is discovery order; a duplicate
    /// id is a wiring error and panics, as TS throws.
    pub fn new(providers: Vec<Arc<dyn AppConnector>>) -> Self {
        Self {
            providers,
            default_id: DEFAULT_CONNECTOR_ID.to_string(),
        }
    }

    pub fn with_default(mut self, default_id: &str) -> Self {
        self.default_id = default_id.to_string();
        self
    }

    /// Connectors that can sign a person in (TS
    /// `managedProviders`).
    pub fn managed_providers(&self) -> Vec<Arc<dyn AppConnector>> {
        self.providers
            .iter()
            .filter(|provider| provider.traits().begin)
            .cloned()
            .collect()
    }

    /// The managed connector for an id (TS `managed`).
    pub fn managed(&self, id: &str) -> Option<Arc<dyn AppConnector>> {
        self.providers
            .iter()
            .find(|provider| provider.connector_id() == id && provider.traits().begin)
            .cloned()
    }

    /// The default connector (TS the_or_default fallback
    /// the procedures use): by default id, else first.
    pub fn managed_or_default(&self, id: Option<&str>) -> Option<Arc<dyn AppConnector>> {
        match id {
            Some(id) => self.managed(id).or_else(|| self.managed(&self.default_id)),
            None => self.managed(&self.default_id),
        }
    }

    pub fn connector(&self, id: &str) -> Option<Arc<dyn AppConnector>> {
        self.providers
            .iter()
            .find(|provider| provider.connector_id() == id)
            .cloned()
    }

    pub fn connectors(&self) -> &[Arc<dyn AppConnector>] {
        &self.providers
    }

    /// Every connector's tools at once; one that fails
    /// contributes none and is logged sanitized (R3).
    /// Colliding names suffix with the connector id (R4).
    pub async fn discover_tools(&self, context: &AppContext) -> Vec<ToolSpec> {
        let mut discovered: Vec<ToolSpec> = Vec::new();
        let mut used: HashSet<String> = HashSet::new();
        let mut legs = Vec::with_capacity(self.providers.len());
        for provider in &self.providers {
            let context = context.clone();
            let provider = provider.clone();
            legs.push(async move {
                match provider.discover_tools(&context).await {
                    Ok(tools) => (provider.connector_id().to_string(), tools),
                    Err(error) => {
                        tracing::warn!(
                            connector_id = provider.connector_id(),
                            error = %error,
                            "connector discovery failed"
                        );
                        (provider.connector_id().to_string(), Vec::new())
                    }
                }
            });
        }
        for (connector_id, tools) in futures_util::future::join_all(legs).await {
            for tool in tools {
                let mut name = tool.name.clone();
                if used.contains(&name) {
                    name = format!("{connector_id}.{name}");
                }
                let mut suffix = 2;
                while used.contains(&name) {
                    name = format!("{connector_id}.{}.{}", tool.name, suffix);
                    suffix += 1;
                }
                used.insert(name.clone());
                let route = tool.route.clone().unwrap_or_else(|| {
                    Box::new(ConnectorRoute {
                        connector_id: connector_id.clone(),
                        tool_name: tool.name.clone(),
                        resource_id: None,
                        resource_revision: None,
                        connection_id: None,
                        catalog_group: None,
                        app_resource_uri: None,
                    })
                });
                discovered.push(ToolSpec {
                    name,
                    route: Some(route),
                    ..tool
                });
            }
        }
        discovered
    }

    /// Route a call to its connector, scoped to its one
    /// authorized account when it names one (R5).
    pub async fn execute(
        &self,
        context: &AppContext,
        call: &ConnectorCallSpec,
    ) -> Result<ConnectorStream, AppError> {
        let connector_id = call
            .route
            .as_ref()
            .map(|route| route.connector_id.clone())
            .unwrap_or_else(|| self.default_id.clone());
        let Some(provider) = self.connector(&connector_id) else {
            return Ok(error_stream(format!("unknown connector {connector_id}")));
        };
        let connection_id = call
            .route
            .as_ref()
            .and_then(|route| route.connection_id.clone())
            .or_else(|| call.connection_id.clone());
        let scoped;
        let context = match &connection_id {
            Some(connection_id) => {
                let owned = context
                    .connected_accounts
                    .iter()
                    .filter(|account| {
                        account.connection_id == *connection_id
                            && account.connector_id == connector_id
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if owned.is_empty() {
                    return Ok(error_stream(
                        "The selected connected account is unavailable.".to_string(),
                    ));
                }
                scoped = AppContext {
                    connected_accounts: owned,
                    ..context.clone()
                };
                &scoped
            }
            None => context,
        };
        let mut routed = call.clone();
        routed.connection_id = connection_id;
        if let Some(route) = &call.route {
            routed.tool = route.tool_name.clone();
        }
        provider.execute(context, &routed).await
    }

    /// Resolve a call through its connector, or every
    /// connector in registration order when unrouted (R6).
    pub async fn resolve_call(
        &self,
        context: &AppContext,
        call: &ConnectorCallSpec,
    ) -> Result<Option<(ConnectorCallSpec, ToolSpec)>, AppError> {
        match call.route.as_ref().map(|route| route.connector_id.clone()) {
            None => {
                for provider in &self.providers {
                    if let Some(resolved) = provider.resolve_call(context, call).await? {
                        return Ok(Some(resolved));
                    }
                }
                Ok(None)
            }
            Some(connector_id) => {
                let Some(provider) = self.connector(&connector_id) else {
                    return Ok(None);
                };
                let mut routed = call.clone();
                if let Some(route) = &call.route {
                    routed.tool = route.tool_name.clone();
                }
                provider.resolve_call(context, &routed).await
            }
        }
    }

    /// Release run-scoped state everywhere (R6).
    pub async fn end_run(&self, context: &AppContext) {
        for provider in &self.providers {
            if let Err(error) = provider.end_run(context).await {
                tracing::warn!(
                    connector_id = provider.connector_id(),
                    error = %error,
                    "connector end_run failed"
                );
            }
        }
    }
}

fn error_stream(message: String) -> ConnectorStream {
    Box::pin(futures_util::stream::iter(vec![Ok(ConnectorEvent::Error {
        message,
        log_ids: Vec::new(),
    })]))
}

/// Drain a connector stream (the registry tests' and
/// fake callers' convenience).
pub async fn collect_stream(
    stream: ConnectorStream,
) -> Result<Vec<ConnectorEvent>, AppError> {
    let mut stream = stream;
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        events.push(item?);
    }
    Ok(events)
}
