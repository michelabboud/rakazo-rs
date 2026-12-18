//! The toolkit directory (D1-D6): every app page of 50
//! from the catalog owner's session, at the same time the
//! toolkit details (by 1,000) and auth configs (by 100).
//! Details failing leaves apps without details; only auth
//! configs failing hides nobody. Kept 1 h; older lists are
//! served at once while one refresh runs; a failed refresh
//! keeps the old list; the first load is shared and its
//! error goes to every caller.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::Notify;

use super::accounts::slug_key;
use super::client::ComposioClient;
use super::errors::ApiError;
use super::sessions::SessionCache;
use crate::apps::provider::CancelSignal;

pub const DIRECTORY_TTL: Duration = Duration::from_secs(60 * 60);
const CATALOG_OWNER: &str = "__rakazo_catalog__";

#[derive(Clone, Debug, PartialEq)]
pub struct DirectoryEntry {
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub logo: Option<String>,
    pub no_auth: bool,
    pub needs_sign_in_setup: bool,
}

struct DirectoryState {
    entry: Option<(Vec<DirectoryEntry>, Instant)>,
    loading: bool,
}

pub struct DirectoryCache {
    client: ComposioClient,
    sessions: Arc<SessionCache>,
    ttl: Duration,
    state: Arc<Mutex<DirectoryState>>,
    changed: Arc<Notify>,
}

impl DirectoryCache {
    pub fn new(client: ComposioClient, sessions: Arc<SessionCache>, ttl: Duration) -> Self {
        Self {
            client,
            sessions,
            ttl,
            state: Arc::new(Mutex::new(DirectoryState {
                entry: None,
                loading: false,
            })),
            changed: Arc::new(Notify::new()),
        }
    }

    pub async fn get(
        &self,
        signal: &CancelSignal,
        deadline: Option<Instant>,
    ) -> Result<Vec<DirectoryEntry>, ApiError> {
        loop {
            enum Step {
                Fresh(Vec<DirectoryEntry>),
                Stale(Vec<DirectoryEntry>),
                Load,
                Wait,
            }
            let step = {
                let mut state = self.state.lock().expect("directory cache lock");
                match state.entry.clone() {
                    Some((items, fetched_at)) if fetched_at.elapsed() < self.ttl => {
                        Step::Fresh(items)
                    }
                    Some((items, _)) => {
                        if !state.loading {
                            state.loading = true;
                            self.spawn_refresh();
                        }
                        Step::Stale(items)
                    }
                    None if state.loading => Step::Wait,
                    None => {
                        state.loading = true;
                        Step::Load
                    }
                }
            };
            match step {
                Step::Fresh(items) | Step::Stale(items) => return Ok(items),
                Step::Load => {
                    let result = self.load(signal, deadline).await;
                    {
                        let mut state = self.state.lock().expect("directory cache lock");
                        state.loading = false;
                        if let Ok(items) = &result {
                            state.entry = Some((items.clone(), Instant::now()));
                        }
                    }
                    self.changed.notify_waiters();
                    return result;
                }
                Step::Wait => {
                    if signal.is_cancelled() {
                        return Err(ApiError::new(None, "cancelled"));
                    }
                    // The load may finish between the check
                    // above and this wait; the loop re-reads.
                    tokio::select! {
                        _ = self.changed.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                }
            }
        }
    }

    fn spawn_refresh(&self) {
        let client = self.client.clone();
        let sessions = self.sessions.clone();
        let state = self.state.clone();
        let changed = self.changed.clone();
        tokio::spawn(async move {
            let signal = CancelSignal::new();
            let result = load_directory(&client, &sessions, &signal, None).await;
            {
                let mut guard = state.lock().expect("directory cache lock");
                guard.loading = false;
                if let Ok(items) = result {
                    guard.entry = Some((items, Instant::now()));
                }
            }
            changed.notify_waiters();
        });
    }

    async fn load(
        &self,
        signal: &CancelSignal,
        deadline: Option<Instant>,
    ) -> Result<Vec<DirectoryEntry>, ApiError> {
        load_directory(&self.client, &self.sessions, signal, deadline).await
    }
}

async fn load_directory(
    client: &ComposioClient,
    sessions: &SessionCache,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<Vec<DirectoryEntry>, ApiError> {
    let session_id = sessions
        .session_for(CATALOG_OWNER, signal, deadline)
        .await?;
    let (toolkits, metadata) = tokio::join!(
        super::accounts::session_toolkit_pages(client, &session_id, &[], 200, signal, deadline),
        load_metadata(client, signal, deadline),
    );
        let toolkits = toolkits?;
        let metadata = metadata.unwrap_or_default();
        Ok(toolkits
            .into_iter()
            .map(|toolkit| {
                let details = metadata.get(&slug_key(&toolkit.slug));
                DirectoryEntry {
                    name: toolkit_display_name(&toolkit.slug, &toolkit.name),
                    slug: toolkit.slug.clone(),
                    description: details.and_then(|d| d.description.clone()),
                    logo: toolkit.logo.clone(),
                    no_auth: toolkit.no_auth,
                    needs_sign_in_setup: !toolkit.no_auth
                        && details.is_some_and(|d| d.needs_sign_in_setup),
                }
            })
            .collect())
    }

/// The details lookup: toolkit metadata joined with the
/// enabled auth configs. Any failure answers empty here;
/// the caller treats missing details as "unknown".
async fn load_metadata(
    client: &ComposioClient,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<std::collections::HashMap<String, ToolkitDetails>, ApiError> {
    let toolkits = collect_pages(
        client,
        "/api/v3.1/toolkits",
            &[("limit", "1000")],
            200,
            signal,
            deadline,
        )
        .await?;
        let configured = match collect_pages(
            client,
            "/api/v3.1/auth_configs",
            &[("limit", "100")],
            200,
            signal,
            deadline,
        )
        .await
        {
            Ok(configs) => Some(
                configs
                    .iter()
                    .filter(|config| config.get("status").and_then(Value::as_str) == Some("ENABLED"))
                    .filter_map(|config| {
                        config
                            .pointer("/toolkit/slug")
                            .and_then(Value::as_str)
                            .map(slug_key)
                    })
                    .collect::<std::collections::HashSet<String>>(),
            ),
            Err(_) => None,
        };
        let mut out = std::collections::HashMap::new();
        for toolkit in &toolkits {
            let Some(slug) = toolkit.get("slug").and_then(Value::as_str) else {
                continue;
            };
            let key = slug_key(slug);
            let managed = toolkit
                .get("composio_managed_auth_schemes")
                .and_then(Value::as_array);
            let needs = !toolkit
                .get("no_auth")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && managed.is_some_and(|schemes| schemes.is_empty())
                && configured.as_ref().is_some_and(|set| !set.contains(&key));
            out.insert(
                key,
                ToolkitDetails {
                    description: toolkit
                        .pointer("/meta/description")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    needs_sign_in_setup: needs,
                },
            );
        }
    Ok(out)
}

struct ToolkitDetails {
    description: Option<String>,
    needs_sign_in_setup: bool,
}

/// D2: the name the directory gets wrong.
fn toolkit_display_name(slug: &str, name: &str) -> String {
    if slug_key(slug) == "whatsapp" {
        "WhatsApp Business".to_string()
    } else {
        name.to_string()
    }
}

/// Page through a `{items, next_cursor}` list, at most
/// `max_pages` pages (TS `collectPages`).
pub(crate) async fn collect_pages(
    client: &ComposioClient,
    path: &str,
    params: &[(&str, &str)],
    max_pages: u32,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<Vec<Value>, ApiError> {
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..max_pages {
        let mut query: Vec<(String, String)> =
            params.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        if let Some(cursor) = &cursor {
            query.push(("cursor".to_string(), cursor.clone()));
        }
        let page = client
            .request(
                reqwest::Method::GET,
                path,
                &query,
                None,
                true,
                signal,
                deadline,
            )
            .await?;
        if let Some(page_items) = page.get("items").and_then(Value::as_array) {
            items.extend(page_items.iter().cloned());
        }
        cursor = page
            .get("next_cursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    Ok(items)
}

/// D6: the directory's spelling of each slug, else upper
/// case; unique by key, sorted. No directory → upper case.
pub fn canonical_slugs(directory: &[DirectoryEntry], slugs: &[String]) -> Vec<String> {
    let mut by_key: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for slug in slugs {
        let key = slug_key(slug);
        if !key.is_empty() && !by_key.contains_key(&key) {
            let spelling = directory
                .iter()
                .find(|entry| slug_key(&entry.slug) == key)
                .map(|entry| entry.slug.clone())
                .unwrap_or_else(|| slug.trim().to_uppercase());
            by_key.insert(key, spelling);
        }
    }
    let mut out: Vec<String> = by_key.into_values().collect();
    out.sort();
    out
}
