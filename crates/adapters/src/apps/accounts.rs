//! Account-scoped tool naming (CON-10 A1-A3): each
//! approved account gets stable tool names and an opaque
//! local route, so siblings never collide and a call
//! never falls back to another account. TS
//! `packages/adapters/src/integrations/connector-accounts.ts`.

use sha2::{Digest, Sha256};

use super::provider::{AppContext, ConnectedAccount, ConnectorCallSpec, ConnectorRoute, ToolSpec};

/// The catalog group an account's tools carry (TS
/// `connectorAccountGroup`).
pub fn account_group(connection: &ConnectedAccount) -> String {
    format!(
        "{} ({}; {})",
        connection.external_id, connection.display_name, connection.connection_id
    )
}

/// The local route for one of an account's tools (TS
/// `connectorAccountRoute`).
pub fn account_route(tool: &ToolSpec, connection: &ConnectedAccount) -> ConnectorRoute {
    let existing = tool.route.as_deref();
    ConnectorRoute {
        connector_id: connection.connector_id.clone(),
        tool_name: existing
            .map(|route| route.tool_name.clone())
            .unwrap_or_else(|| tool.name.clone()),
        resource_id: existing
            .and_then(|route| route.resource_id.clone())
            .or_else(|| Some(connection.external_id.clone())),
        resource_revision: existing
            .and_then(|route| route.resource_revision.clone())
            .or_else(|| {
                connection
                    .provider_ref
                    .clone()
                    .map(serde_json::Value::String)
            }),
        connection_id: Some(connection.connection_id.clone()),
        catalog_group: Some(account_group(connection)),
        app_resource_uri: existing.and_then(|route| route.app_resource_uri.clone()),
    }
}

/// Each account gets stable tool names and an opaque
/// local route, even when siblings change (TS
/// `scopeConnectorTools`).
pub fn scope_tools(tools: &[ToolSpec], connection: &ConnectedAccount) -> Vec<ToolSpec> {
    tools
        .iter()
        .map(|tool| {
            let material = serde_json::json!([connection.connection_id, tool.name]).to_string();
            let mut hasher = Sha256::new();
            hasher.update(material.as_bytes());
            let suffix: String = hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
                .chars()
                .take(16)
                .collect();
            let name = if tool.name.chars().count() <= 46 {
                format!("{}__{suffix}", tool.name)
            } else {
                format!("account_{suffix}__{}", tool.name)
            };
            ToolSpec {
                name,
                description: format!(
                    "{}\nConnected account: {} ({})",
                    tool.description,
                    serde_json::to_string(&connection.display_name)
                        .unwrap_or_else(|_| connection.display_name.clone()),
                    connection.connection_id
                ),
                route: Some(Box::new(account_route(tool, connection))),
                ..tool.clone()
            }
        })
        .collect()
}

/// One approved account for an app (TS `approvedAccounts`
/// entries).
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovedAccount {
    pub id: String,
    pub label: String,
    pub connection_id: String,
    pub organization_id: Option<String>,
}

/// The accounts this workspace approved for `app`, so the
/// provider never picks one itself. A row holding only the
/// app slug cannot name its account and is skipped (TS
/// `approvedAccounts`).
pub fn approved_accounts(
    context: &AppContext,
    connector_id: &str,
    app: &str,
) -> Vec<ApprovedAccount> {
    let mut approved: Vec<ApprovedAccount> = Vec::new();
    for connection in &context.connected_accounts {
        if connection.connector_id != connector_id || connection.external_id != app {
            continue;
        }
        let Some(reference) = connection
            .provider_ref
            .as_deref()
            .map(str::trim)
            .filter(|reference| !reference.is_empty())
        else {
            continue;
        };
        if reference == app || approved.iter().any(|seen| seen.id == reference) {
            continue;
        }
        approved.push(ApprovedAccount {
            id: reference.to_string(),
            label: connection.display_name.clone(),
            connection_id: connection.connection_id.clone(),
            organization_id: connection.organization_id.clone(),
        });
    }
    approved
}

/// A stateless per-person id a provider keys connections
/// by (TS `connectorActorId`).
pub fn connector_actor_id(
    identity_secret: &str,
    organization_id: Option<&str>,
    space_id: &str,
    user_id: &str,
) -> String {
    use hmac::{Hmac, Mac};
    type HmacSha256 = Hmac<sha2::Sha256>;
    let material = match organization_id {
        Some(organization) => format!("organization:{organization}"),
        None => format!("{space_id}:{user_id}"),
    };
    let mut mac = HmacSha256::new_from_slice(identity_secret.as_bytes())
        .expect("hmac accepts any key length");
    mac.update(material.as_bytes());
    let digest = mac.finalize().into_bytes();
    format!(
        "rkz_{}",
        digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>()
    )
}

/// Older saved watches can use an action name only when
/// it identifies one account (TS `resolveAccountToolCall`).
pub fn resolve_account_call<'a>(
    call: &ConnectorCallSpec,
    tools: &'a [ToolSpec],
) -> Option<(&'a ToolSpec, ConnectorCallSpec)> {
    let exact = tools.iter().find(|tool| tool.name == call.tool);
    let matches: Vec<&ToolSpec> = tools
        .iter()
        .filter(|tool| {
            tool.route
                .as_deref()
                .is_some_and(|route| route.connection_id.is_some() && route.tool_name == call.tool)
        })
        .collect();
    let tool = exact.or_else(|| {
        if matches.len() == 1 {
            Some(matches[0])
        } else {
            None
        }
    })?;
    let mut resolved = call.clone();
    resolved.tool = tool.name.clone();
    resolved.route = tool.route.as_deref().cloned();
    Some((tool, resolved))
}
