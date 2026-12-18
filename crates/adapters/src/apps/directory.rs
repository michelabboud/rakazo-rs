//! The app directory load (CON-24 D1/D2): TS
//! `connections.catalog` in `routes/connections.ts`.
//! One connector's catalog plus, outside a search, the
//! refs it reports dead; the matching of rows to what
//! the provider reports (M1-M6) lives in `rakazo-db`
//! next to the rows and the policy.

use rakazo_contracts::integrations::ConnectionCatalogItem;

use super::provider::{AppConnector, AppContext, AppError};

/// One connector's directory answer.
pub struct ConnectorDirectory {
    /// The catalog items exactly as the connector gave
    /// them (chat-app marking is the caller's list).
    pub items: Vec<ConnectionCatalogItem>,
    /// Slugs the provider reports connected.
    pub connected_slugs: Vec<String>,
    /// Refs the provider reports dead (empty in a search).
    pub reconnect_refs: Vec<String>,
}

/// Load one connector's catalog (D1/D2). A search asks
/// for nothing else; outside a search the dead refs are
/// asked alongside, and their failure reads as none
/// (TS `.catch(() => [])`).
pub async fn load_connector_catalog(
    connector: &dyn AppConnector,
    context: &AppContext,
    query: Option<&str>,
) -> Result<ConnectorDirectory, AppError> {
    let is_search = query.is_some_and(|text| !text.trim().is_empty());
    let mut items = connector.catalog(context).await?;
    if let Some(text) = query.map(str::trim).filter(|text| !text.is_empty()) {
        // The trait carries no search text (CON-10); the
        // directory filters locally until connectors take
        // the query themselves.
        let needle = text.to_lowercase();
        items.retain(|item| {
            item.slug.to_lowercase().contains(&needle)
                || item.name.to_lowercase().contains(&needle)
                || item
                    .description
                    .as_deref()
                    .is_some_and(|description| description.to_lowercase().contains(&needle))
        });
    }
    let reconnect_refs = if is_search {
        Vec::new()
    } else {
        connector
            .list_reconnect_refs(context)
            .await
            .unwrap_or_default()
    };
    let connected_slugs: Vec<String> = items
        .iter()
        .filter(|item| item.connected)
        .map(|item| item.slug.clone())
        .collect();
    Ok(ConnectorDirectory {
        items,
        connected_slugs,
        reconnect_refs,
    })
}
