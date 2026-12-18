//! Shared-account health (CON-24 H1/H2): TS
//! `organizationHealth` in `routes/connections.ts` and
//! `loadOrganizationReconnectCheck` in
//! `connection-context.ts`. One provider request per
//! key is shared by concurrent callers and kept 30
//! seconds, failures included; the check runs detached
//! from any caller's cancellation, bounded at 4 seconds.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::{Mutex, Notify};

use super::provider::{AppConnector, AppContext, AppError};

/// How long a health answer is kept (H1).
pub const HEALTH_TTL: Duration = Duration::from_secs(30);
/// The provider request's bound (H1).
pub const HEALTH_REQUEST_BOUND: Duration = Duration::from_secs(4);
/// Entries kept before the oldest leaves (H1).
pub const HEALTH_MAX_ENTRIES: usize = 1_000;

/// Whether one shared row needs reconnecting (H2's
/// returned predicate).
pub type ReconnectCheck = Arc<dyn Fn(&str, Option<&str>) -> bool + Send + Sync>;

/// Load the reconnect predicate for one connector (H2):
/// the provider's live refs when it can list them,
/// otherwise its dead refs.
pub async fn load_reconnect_check(
    connector: &dyn AppConnector,
    context: &AppContext,
) -> Result<ReconnectCheck, AppError> {
    let active = connector.list_connected_refs(context).await?;
    let refs: Vec<String> = match &active {
        Some(refs) => refs.clone(),
        None => connector.list_reconnect_refs(context).await?,
    };
    let has_active = active.is_some();
    Ok(Arc::new(move |provider: &str, provider_ref: Option<&str>| {
        provider_ref.is_some_and(|reference| {
            reference != provider
                && if has_active {
                    !refs.iter().any(|id| id == reference)
                } else {
                    refs.iter().any(|id| id == reference)
                }
        })
    }))
}

/// One shared check outcome: the detached task fills
/// it, every waiter reads it (H1's shared request).
struct SharedHealth {
    value: Mutex<Option<Option<ReconnectCheck>>>,
    ready: Notify,
}

impl SharedHealth {
    fn new() -> Self {
        Self {
            value: Mutex::new(None),
            ready: Notify::new(),
        }
    }

    async fn set(&self, value: Option<ReconnectCheck>) {
        *self.value.lock().await = Some(value);
        self.ready.notify_waiters();
    }

    async fn wait(&self) -> Option<ReconnectCheck> {
        loop {
            if let Some(value) = self.value.lock().await.as_ref() {
                return value.clone();
            }
            self.ready.notified().await;
        }
    }
}

struct HealthEntry {
    expires_at: Instant,
    cell: Arc<SharedHealth>,
}

/// The shared health cache (H1). Keys are the
/// organization, the connector, and the sorted
/// `"<id>:<updatedAt ms>"` of the checked rows, so a
/// saved change (which writes `updatedAt`) re-checks.
#[derive(Default)]
pub struct OrganizationHealth {
    entries: Mutex<HashMap<String, HealthEntry>>,
    order: Mutex<VecDeque<String>>,
}

impl OrganizationHealth {
    pub fn new() -> Self {
        Self::default()
    }

    /// The health answer for one connector's shared
    /// rows, shared and cached per H1. `None` means the
    /// check failed or timed out: rows answer as stored.
    pub async fn check(
        self: &Arc<Self>,
        connector: Arc<dyn AppConnector>,
        mut context: AppContext,
        organization_id: &str,
        connector_id: &str,
        rows: &[(String, i64)],
    ) -> Option<ReconnectCheck> {
        let mut stamps: Vec<String> = rows
            .iter()
            .map(|(id, updated_ms)| format!("{id}:{updated_ms}"))
            .collect();
        stamps.sort();
        let key = json!([organization_id, connector_id, stamps]).to_string();
        let now = Instant::now();
        let (cell, spawn) = {
            let mut entries = self.entries.lock().await;
            if let Some(entry) = entries.get(&key)
                && entry.expires_at > now
            {
                (entry.cell.clone(), false)
            } else {
                let cell = Arc::new(SharedHealth::new());
                entries.insert(
                    key.clone(),
                    HealthEntry {
                        expires_at: now + HEALTH_TTL,
                        cell: cell.clone(),
                    },
                );
                self.order.lock().await.push_back(key.clone());
                while entries.len() > HEALTH_MAX_ENTRIES {
                    let Some(oldest) = self.order.lock().await.pop_front() else {
                        break;
                    };
                    entries.remove(&oldest);
                }
                (cell, true)
            }
        };
        if spawn {
            context.deadline = Some(Instant::now() + HEALTH_REQUEST_BOUND);
            let cell_for_task = cell.clone();
            // Detached: one caller's leaving must not
            // cancel the request the others wait on (H1).
            tokio::spawn(async move {
                let result = tokio::time::timeout(
                    HEALTH_REQUEST_BOUND,
                    load_reconnect_check(connector.as_ref(), &context),
                )
                .await;
                let value = match result {
                    Ok(Ok(check)) => Some(check),
                    Ok(Err(error)) => {
                        tracing::warn!(error = %error, "check organization app sign-ins failed");
                        None
                    }
                    Err(_elapsed) => {
                        tracing::warn!("check organization app sign-ins timed out");
                        None
                    }
                };
                cell_for_task.set(value).await;
            });
        }
        cell.wait().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::fake::FakeConnector;

    #[tokio::test]
    async fn failed_check_is_cached_and_shared() {
        let mut fake = FakeConnector::new("composio");
        fake.connected_refs = None;
        fake.reconnect_refs = vec!["dead-1".to_string()];
        let connector: Arc<dyn AppConnector> = Arc::new(fake.clone());
        let health = Arc::new(OrganizationHealth::new());
        let context = AppContext::new("space", "user", Vec::new());
        let rows = vec![("row-1".to_string(), 42i64)];
        let first = health
            .check(connector.clone(), context.clone(), "org", "composio", &rows)
            .await;
        let check = first.expect("predicate");
        assert!(check("gmail", Some("dead-1")));
        assert!(!check("gmail", Some("live-1")));
        assert!(!check("gmail", Some("gmail")));
        let calls = fake
            .calls()
            .iter()
            .filter(|call| call.starts_with("listReconnectRefs"))
            .count();
        assert_eq!(calls, 1);
        // Same key again: cached, no new provider call.
        let _ = health
            .check(connector, context, "org", "composio", &rows)
            .await;
        let calls = fake
            .calls()
            .iter()
            .filter(|call| call.starts_with("listReconnectRefs"))
            .count();
        assert_eq!(calls, 1);
    }
}
