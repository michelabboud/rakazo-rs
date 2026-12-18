//! Reading one provider's item list (TS
//! `fetchProviderCatalog`, L1-L7): one read per
//! connection at a time in this process (joiners share
//! it), one lease between processes, and a saved list
//! read while waiting counts when it is not older than
//! the call's start.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rakazo_contracts::bots_credentials::ProviderCatalogItem;
use serde::Deserialize;

use crate::leases::LeaseError;
use crate::space_changes;

use super::client::{Pairing, PayloadSpec, ProviderCall, ProviderCallError, call};
use super::store::{
    ProviderStoreError, StoredCatalog, StoredConnection, connection_key, load_catalog,
    save_catalog, save_catalog_failure,
};
use super::ProviderDeps;

/// How long a saved list counts as current (M1 reads
/// again once the last try is this old).
pub const CATALOG_FRESH_MS: i64 = 10 * 60_000;
/// How long a refresh waits for one read (M1).
pub const CATALOG_WAIT: Duration = Duration::from_secs(3);
const LEASE_TTL: Duration = Duration::from_secs(30);
const LEASE_TRIES: usize = 10;
const LEASE_DELAY: Duration = Duration::from_millis(300);

/// Why a catalog read produced no list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogError {
    /// The provider could not be read; the reason class
    /// is the Q7 public reason.
    Unreachable(ProviderCallError),
    /// The lease stayed held.
    Busy,
    /// No usable key on the connection.
    NotAllowed,
    /// Storage failed.
    Store(String),
}

impl CatalogError {
    /// The Q7 reason text for the 503 answer.
    pub fn reason(&self) -> &'static str {
        match self {
            CatalogError::Unreachable(error) => error.unreachable_reason(),
            CatalogError::Busy => "unavailable",
            CatalogError::NotAllowed => "not_allowed",
            CatalogError::Store(_) => "unavailable",
        }
    }
}

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CatalogError::Unreachable(error) => write!(f, "{error}"),
            CatalogError::Busy => f.write_str("credential provider catalog busy"),
            CatalogError::NotAllowed => f.write_str("credential provider not allowed"),
            CatalogError::Store(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for CatalogError {}

impl From<ProviderStoreError> for CatalogError {
    fn from(error: ProviderStoreError) -> Self {
        CatalogError::Store(error.message())
    }
}

impl From<LeaseError> for CatalogError {
    fn from(error: LeaseError) -> Self {
        match error {
            LeaseError::Held(_) => CatalogError::Busy,
            other => CatalogError::Store(other.to_string()),
        }
    }
}

/// The parsed payload of `GET /v1/catalog` (L3).
#[derive(Debug, Deserialize)]
struct CatalogAnswer {
    items: Vec<serde_json::Value>,
    #[serde(default)]
    saves: Option<serde_json::Value>,
}

/// The usable items of a catalog payload, and whether
/// it takes new logins. Throws (Err) when the payload
/// is not a catalog; an item that breaks the contract
/// is left out (L3).
pub fn parse_provider_catalog(plaintext: &str) -> Result<(Vec<ProviderCatalogItem>, bool), ProviderCallError> {
    let answer: CatalogAnswer =
        serde_json::from_str(plaintext).map_err(|_| ProviderCallError::Invalid)?;
    if answer.items.len() > 500 {
        return Err(ProviderCallError::Invalid);
    }
    let saves = answer.saves.as_ref().is_some_and(|value| value == &serde_json::json!(true));
    if answer.saves.is_some() && !saves {
        return Err(ProviderCallError::Invalid);
    }
    let mut items = Vec::new();
    for raw in &answer.items {
        if let Ok(item) = serde_json::from_value::<ProviderCatalogItem>(raw.clone())
            && rakazo_contracts::bots_credentials::provider_catalog_item_ok(&item)
        {
            items.push(item);
        }
    }
    Ok((items, saves))
}

/// The shared read result type, and the map of reads
/// under way in this process, keyed by
/// `<user>:<connection>`; joiners wait on the watch.
type SharedRead = tokio::sync::watch::Sender<Option<Result<StoredCatalog, CatalogError>>>;
type ReadingMap = HashMap<String, Arc<SharedRead>>;

fn reading_map() -> &'static Mutex<ReadingMap> {
    static READING: OnceLock<Mutex<ReadingMap>> = OnceLock::new();
    READING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lease_key(user_id: &str, connection_id: &str) -> String {
    format!("credential-provider-catalog:{user_id}:{connection_id}")
}

/// Reads the provider's items and saves them (L1-L7).
/// A caller in this process joins the read under way;
/// one in another process waits for its lease, then
/// takes what that read saved.
pub async fn fetch_provider_catalog(
    deps: &ProviderDeps,
    user_id: &str,
    space_id: &str,
    connection: StoredConnection,
) -> Result<StoredCatalog, CatalogError> {
    let map_key = format!("{user_id}:{}", connection.id);
    enum Slot {
        Join(Arc<tokio::sync::watch::Sender<Option<Result<StoredCatalog, CatalogError>>>>),
        Start(Arc<tokio::sync::watch::Sender<Option<Result<StoredCatalog, CatalogError>>>>),
    }
    let slot = {
        let mut map = reading_map().lock().unwrap();
        match map.get(&map_key) {
            Some(existing) => Slot::Join(Arc::clone(existing)),
            None => {
                let (sender, _rx) = tokio::sync::watch::channel(None);
                let sender = Arc::new(sender);
                map.insert(map_key.clone(), Arc::clone(&sender));
                Slot::Start(sender)
            }
        }
    };
    let sender = match slot {
        Slot::Join(existing) => {
            let mut rx = existing.subscribe();
            return match rx.wait_for(|slot| slot.is_some()).await {
                Ok(slot) => (*slot).clone().expect("watch holds the read result"),
                Err(_) => Err(CatalogError::Busy),
            };
        }
        Slot::Start(sender) => sender,
    };
    let started_ms = chrono::Utc::now().timestamp_millis();
    let result = read_with_lease_retries(deps, user_id, space_id, &connection, started_ms).await;
    let _ = sender.send(Some(result.clone()));
    reading_map().lock().unwrap().remove(&map_key);
    result
}

async fn read_with_lease_retries(
    deps: &ProviderDeps,
    user_id: &str,
    space_id: &str,
    connection: &StoredConnection,
    started_ms: i64,
) -> Result<StoredCatalog, CatalogError> {
    let key = lease_key(user_id, &connection.id);
    let mut attempt = 0;
    loop {
        attempt += 1;
        let outcome = crate::leases::with_lease(
            &deps.pool,
            &key,
            LEASE_TTL,
            || std::future::ready(Ok(true)),
            |lease| async move {
                read_catalog(deps, user_id, space_id, connection, started_ms, lease).await
            },
        )
        .await;
        match outcome {
            Ok(catalog) => return Ok(catalog),
            Err(CatalogError::Busy) if attempt < LEASE_TRIES => {
                tokio::time::sleep(LEASE_DELAY).await;
            }
            Err(error) => {
                // One warning per failed read (L7), value-free.
                match &error {
                    CatalogError::Unreachable(reason) => {
                        tracing::warn!(
                            connection_id = %connection.id,
                            reason = reason.unreachable_reason(),
                            "credential provider catalog failed"
                        );
                    }
                    CatalogError::Busy => {
                        tracing::warn!(
                            connection_id = %connection.id,
                            reason = "busy",
                            "credential provider catalog failed"
                        );
                    }
                    CatalogError::NotAllowed => {
                        tracing::warn!(
                            connection_id = %connection.id,
                            reason = "not_allowed",
                            "credential provider catalog failed"
                        );
                    }
                    CatalogError::Store(_) => {
                        tracing::warn!(
                            connection_id = %connection.id,
                            reason = "unknown",
                            "credential provider catalog failed"
                        );
                    }
                }
                return Err(error);
            }
        }
    }
}

async fn read_catalog(
    deps: &ProviderDeps,
    user_id: &str,
    space_id: &str,
    connection: &StoredConnection,
    started_ms: i64,
    lease: crate::leases::HeldLease,
) -> Result<StoredCatalog, CatalogError> {
    let saved = load_catalog(&deps.pool, &deps.store, user_id, connection).await?;
    if let Some(synced_at) = saved.as_ref().and_then(|s| s.synced_at.as_deref())
        && let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(synced_at)
        && parsed.timestamp_millis() >= started_ms
    {
        return Ok(saved.expect("synced catalog present"));
    }
    let Some(key) = connection_key(connection) else {
        return Err(CatalogError::NotAllowed);
    };
    let pairing = Pairing {
        connection_id: connection.id.clone(),
        user_id: user_id.to_string(),
        origin: connection.origin.clone(),
        key,
    };
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let listed = async {
        let opened = call(
            deps.transport.as_ref(),
            &pairing,
            &ProviderCall::Get { path: "/v1/catalog" },
            Some(PayloadSpec {
                kind: "catalog",
                item_id: "",
                origin: "",
            }),
            &cancelled,
        )
        .await?;
        let text = opened.ok_or(ProviderCallError::Invalid)?;
        parse_provider_catalog(&text)
    }
    .await;
    let (items, saves) = match listed {
        Ok(listed) => listed,
        Err(error) => {
            // Kept for every process, so a down provider
            // is not asked again on each read (L5).
            let _ = save_catalog_failure(&deps.pool, &deps.store, user_id, connection, lease).await;
            return Err(CatalogError::Unreachable(error));
        }
    };
    let _ = space_id;
    let catalog = save_catalog(
        &deps.pool,
        &deps.store,
        user_id,
        connection,
        items,
        lease,
        saves,
    )
    .await?;
    space_changes::publish(
        &deps.pool,
        &space_changes::vault_scope(user_id),
        rakazo_contracts::spaces::SpaceChangeKind::Vault,
    )
    .await;
    Ok(catalog)
}
