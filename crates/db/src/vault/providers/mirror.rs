//! Keeping the vault's provider logins in step with
//! what each paired provider offers (TS
//! `provider-logins-sync.ts`, M1-M10): reads refresh
//! stale lists (waiting at most 3 s), then the vault
//! is mirrored under a per-vault lease, one login
//! transaction at a time, each write lease-checked.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rakazo_contracts::bots_credentials::{
    ExternalLoginReference, ProviderCatalogItem, encode_external_login_reference,
    item_https_sites, parse_external_login_reference,
};
use serde_json::{Map, Value};

use crate::leases::HeldLease;
use crate::security_events::{Caller, SecurityEvent};
use crate::settings_scope::{SpaceSetting, settings_target};
use crate::space_changes;

use super::super::access::{VaultRow, auth_type, vault_fields, vault_rows};
use super::super::items::new_vault_item_name;
use super::super::save::{PrepareInput, SaveDeps, store_bot_secret};
use super::super::values::open_vault_value;
use super::super::{BotSecretScope, Result, VaultError};
use super::catalog::{CATALOG_FRESH_MS, CATALOG_WAIT, fetch_provider_catalog};
use super::forget::forget_mirrored_login;
use super::logins::{ProviderLoginRow, host_of_site};
use super::store::{
    ProviderStoreError, StoredCatalog, StoredConnection, connection_key, list_connections,
    load_catalog, load_mirror_mark, save_mirror_mark,
};
use super::ProviderDeps;

const LEASE_TTL: Duration = Duration::from_secs(30);
const LEASE_TRIES: usize = 10;
const LEASE_DELAY: Duration = Duration::from_millis(300);

fn store_err(error: ProviderStoreError) -> VaultError {
    VaultError::Database(error.message())
}

fn mirrored(origins: &[String], connection: &StoredConnection) -> bool {
    connection_key(connection).is_some() && origins.contains(&connection.origin)
}

async fn load_mirrored(
    deps: &ProviderDeps,
    user_id: &str,
    origins: &[String],
) -> Result<(Vec<StoredConnection>, HashMap<String, StoredCatalog>)> {
    let connections = list_connections(&deps.pool, &deps.store, user_id)
        .await
        .map_err(store_err)?;
    let mut catalogs = HashMap::new();
    for connection in connections.iter().filter(|c| mirrored(origins, c)) {
        if let Some(catalog) = load_catalog(&deps.pool, &deps.store, user_id, connection)
            .await
            .map_err(store_err)?
        {
            catalogs.insert(connection.id.clone(), catalog);
        }
    }
    Ok((connections, catalogs))
}

/// The lists a vault mirrors, in connection order, and
/// the mark that names them (M3): the JSON text of the
/// sorted `[connection id, syncedAt or null]` list.
fn mirror_plan(
    origins: &[String],
    connections: &[StoredConnection],
    catalogs: &HashMap<String, StoredCatalog>,
) -> (Vec<(String, Vec<ProviderCatalogItem>)>, String) {
    let mut lists: Vec<(String, Vec<ProviderCatalogItem>)> = Vec::new();
    for connection in connections.iter().filter(|c| mirrored(origins, c)) {
        if let Some(catalog) = catalogs.get(&connection.id)
            && catalog.synced_at.is_some()
        {
            lists.push((connection.id.clone(), catalog.items.clone()));
        }
    }
    let listed: HashSet<&str> = lists.iter().map(|(id, _)| id.as_str()).collect();
    let mut entries: Vec<(String, Option<String>)> = connections
        .iter()
        .map(|connection| {
            let synced = if listed.contains(connection.id.as_str()) {
                catalogs
                    .get(&connection.id)
                    .and_then(|catalog| catalog.synced_at.clone())
            } else {
                None
            };
            (connection.id.clone(), synced)
        })
        .collect();
    entries.sort_by(|a, b| {
        let key = |entry: &(String, Option<String>)| {
            format!("{},{}", entry.0, entry.1.as_deref().unwrap_or(""))
        };
        key(a).cmp(&key(b))
    });
    let mark = serde_json::to_string(&entries).unwrap_or_default();
    (lists, mark)
}

/// One change the mirror makes to one login (M5/M6),
/// in the order the mirror applies them.
#[derive(Clone, Debug)]
pub enum MirrorChange {
    Delete {
        login: ProviderLoginRow,
        connection: String,
    },
    Update {
        login: ProviderLoginRow,
        reference: ExternalLoginReference,
    },
    Create {
        connection: String,
        item: ProviderCatalogItem,
        site: String,
        title: String,
    },
}

fn title_of(item: &ProviderCatalogItem, site: &str) -> String {
    // The item's trimmed title cut to 120 UTF-16 units,
    // or the host without `www.` (M6).
    let trimmed = item.title.trim();
    let mut out = String::new();
    let mut units = 0usize;
    for ch in trimmed.chars() {
        let width = ch.len_utf16();
        if units + width > 120 {
            break;
        }
        units += width;
        out.push(ch);
    }
    if out.is_empty() {
        host_of_site(site)
    } else {
        out
    }
}

/// Plans one mirror pass (M5, M6) without touching the
/// vault. `lists` is in connection order.
pub fn plan_mirror(
    known: &HashSet<String>,
    lists: &[(String, Vec<ProviderCatalogItem>)],
    logins: &[ProviderLoginRow],
) -> Vec<MirrorChange> {
    let mut covered: HashSet<(String, String)> = HashSet::new();
    let mut changes = Vec::new();
    for login in logins {
        let connection = login.reference.connection.clone();
        let items = lists.iter().find(|(id, _)| *id == connection).map(|(_, items)| items);
        if items.is_none() && known.contains(&connection) {
            continue;
        }
        let item = items.and_then(|items| {
            items.iter().find(|entry| entry.id == login.reference.item)
        });
        let auto = login.reference.auto == Some(true);
        if auto
            && item.is_none_or(|item| {
                !item_https_sites(&item.urls).contains(&login.origin)
            })
        {
            changes.push(MirrorChange::Delete {
                login: login.clone(),
                connection,
            });
            continue;
        }
        let Some(item) = item else { continue };
        covered.insert((connection.clone(), item.id.clone()));
        let mut wanted = login.reference.clone();
        wanted.fields = item.fields.clone();
        wanted.code = item.code;
        if wanted != login.reference {
            changes.push(MirrorChange::Update {
                login: login.clone(),
                reference: wanted,
            });
        }
    }
    for (connection, items) in lists {
        for item in items {
            let Some(site) = item_https_sites(&item.urls).into_iter().next() else {
                continue;
            };
            if covered.contains(&(connection.clone(), item.id.clone())) {
                continue;
            }
            let title = title_of(item, &site);
            changes.push(MirrorChange::Create {
                connection: connection.clone(),
                item: item.clone(),
                site,
                title,
            });
        }
    }
    changes
}

async fn provider_logins_in(
    deps: &ProviderDeps,
    scope: &BotSecretScope,
) -> Result<Vec<ProviderLoginRow>> {
    let mut conn = deps.pool.acquire().await?;
    let rows = vault_rows(&mut conn, scope).await?;
    let mut out = Vec::new();
    for row in &rows {
        if auth_type(&row.auth).is_none_or(|auth| auth.type_str() != "login") {
            continue;
        }
        // A login that cannot be opened stops the mirror
        // (M7): its item would be added twice. A value
        // that opens to a non-reference is simply not a
        // provider login.
        let Some(plaintext) = open_vault_value(&deps.pool, &deps.store, deps.ring.as_ref(), scope, row)
            .await?
            .map(|text| text.into_string())
        else {
            // M7: a login that cannot be opened stops the
            // mirror; its item would be added twice.
            return Err(VaultError::Database(
                "vault login cannot be opened".to_string(),
            ));
        };
        let Some(reference) = parse_external_login_reference(&plaintext) else {
            continue;
        };
        out.push(ProviderLoginRow {
            id: row.id.clone(),
            name: row.name.clone(),
            origin: row.origin.clone(),
            title: row.title.clone(),
            note: row.note.clone(),
            updated_at: row.updated_at,
            ciphertext: row.ciphertext.clone(),
            reference,
        });
    }
    Ok(out)
}

async fn mirror_event(
    deps: &ProviderDeps,
    scope: &BotSecretScope,
    kind: &'static str,
    connection: &str,
    name: &str,
) {
    let mut metadata = Map::new();
    metadata.insert(
        "procedure".to_string(),
        Value::String("credentialProviders.mirror".to_string()),
    );
    metadata.insert(
        "kind".to_string(),
        Value::String("credential_provider_login".to_string()),
    );
    metadata.insert(
        "connectionId".to_string(),
        Value::String(connection.to_string()),
    );
    metadata.insert("name".to_string(), Value::String(name.to_string()));
    let caller = Caller::default();
    let event = SecurityEvent::new(kind, &caller, &metadata)
        .with_user_space(Some(scope.user_id.as_str()), Some(scope.space_id.as_str()));
    crate::security_events::record(&deps.pool, &event).await;
}

fn save_deps(deps: &ProviderDeps) -> SaveDeps {
    SaveDeps {
        store: Arc::clone(&deps.store),
        ring: deps.ring.clone(),
    }
}

/// Applies one mirror pass (M5/M6/M8/M9). A refused
/// save skips that login with one warning (M7); any
/// other error stops the mirror.
async fn apply_mirror(
    deps: &ProviderDeps,
    scope: &BotSecretScope,
    changes: Vec<MirrorChange>,
    lease: &HeldLease,
) -> Result<bool> {
    let mut changed = false;
    for change in changes {
        match change {
            MirrorChange::Delete { login, connection } => {
                let row = VaultRow {
                    id: login.id.clone(),
                    user_id: scope.user_id.clone(),
                    space_id: None,
                    name: login.name.clone(),
                    origin: login.origin.clone(),
                    auth: Value::Null,
                    ciphertext: login.ciphertext.clone(),
                    title: login.title.clone(),
                    note: login.note.clone(),
                    policy: String::new(),
                    also_on: Vec::new(),
                    codes_stopped_at: None,
                    created_at: chrono::NaiveDateTime::default(),
                    updated_at: login.updated_at,
                };
                if forget_mirrored_login(&deps.pool, &deps.store, scope, &row, Some(lease)).await? {
                    mirror_event(deps, scope, "credential.deleted", &connection, &login.name).await;
                    changed = true;
                }
            }
            MirrorChange::Update { login, reference } => {
                let outcome = store_bot_secret(
                    &deps.pool,
                    &save_deps(deps),
                    PrepareInput {
                        scope: scope.clone(),
                        destination: rakazo_contracts::bots_secrets::BotSecretDestination {
                            name: login.name.clone(),
                            origin: login.origin.clone(),
                            auth: rakazo_contracts::bots_secrets::BotSecretAuth::Login,
                        },
                        plaintext: encode_external_login_reference(&reference),
                        create_only: false,
                        unchanged: Some((login.id.clone(), login.ciphertext.clone())),
                        replaces: None,
                        title: None,
                        note: None,
                        policy: None,
                        also_on: None,
                        bots: None,
                        new_login_only: None,
                        expected_default_vault: None,
                        credential_provider: true,
                    },
                    Some(lease),
                )
                .await;
                match outcome {
                    Ok(_) => {
                        mirror_event(
                            deps,
                            scope,
                            "credential.changed",
                            &reference.connection,
                            &login.name,
                        )
                        .await;
                        changed = true;
                    }
                    Err(error) if is_skippable(&error) => {
                        tracing::warn!(error_name = %error_name(&error), "provider login not mirrored");
                    }
                    Err(error) => return Err(error),
                }
            }
            MirrorChange::Create {
                connection,
                item,
                site,
                title,
            } => {
                let mut conn = deps.pool.acquire().await?;
                let name = new_vault_item_name(&mut conn, scope, &title, "login").await?;
                drop(conn);
                let reference = ExternalLoginReference {
                    v: 1,
                    connection: connection.clone(),
                    item: item.id.clone(),
                    fields: item.fields.clone(),
                    code: item.code,
                    auto: Some(true),
                };
                let outcome = store_bot_secret(
                    &deps.pool,
                    &save_deps(deps),
                    PrepareInput {
                        scope: scope.clone(),
                        destination: rakazo_contracts::bots_secrets::BotSecretDestination {
                            name: name.clone(),
                            origin: site,
                            auth: rakazo_contracts::bots_secrets::BotSecretAuth::Login,
                        },
                        plaintext: encode_external_login_reference(&reference),
                        create_only: true,
                        unchanged: None,
                        replaces: None,
                        title: Some(title),
                        note: None,
                        policy: None,
                        also_on: None,
                        bots: None,
                        new_login_only: None,
                        expected_default_vault: None,
                        credential_provider: true,
                    },
                    Some(lease),
                )
                .await;
                match outcome {
                    Ok(_) => {
                        mirror_event(deps, scope, "credential.created", &connection, &name).await;
                        changed = true;
                    }
                    Err(error) if is_skippable(&error) => {
                        tracing::warn!(error_name = %error_name(&error), "provider login not mirrored");
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(changed)
}

fn is_skippable(error: &VaultError) -> bool {
    matches!(error, VaultError::Refused(_) | VaultError::Full)
        || error.is_already_saved()
}

fn error_name(error: &VaultError) -> &'static str {
    match error {
        VaultError::Refused(_) => "VaultItemRefusedError",
        VaultError::Full => "VaultFullError",
        VaultError::AlreadySaved => "SecretAlreadySavedError",
        VaultError::LoginAlreadySaved => "LoginAlreadySavedError",
        VaultError::Database(_) => "DatabaseError",
        VaultError::ConflictRetry(_) => "ConflictRetry",
        VaultError::SpaceVaultNotInUse => "SpaceVaultNotInUseError",
        VaultError::Retry(_) => "RetryError",
    }
}

async fn mirror_vault(
    deps: &ProviderDeps,
    scope: &BotSecretScope,
    origins: &[String],
    connections: Vec<StoredConnection>,
    catalogs: HashMap<String, StoredCatalog>,
) -> Result<()> {
    // The vault is chosen once (M2), so the lease, the
    // mark and every login are of one vault even when
    // the Space switches vaults meanwhile.
    let mut conn = deps.pool.acquire().await?;
    let resolved = settings_target(
        &mut conn,
        &scope.space_id,
        &scope.user_id,
        SpaceSetting::Credentials,
        scope.vault,
    )
    .await?;
    let owner = BotSecretScope {
        vault: Some(resolved),
        ..scope.clone()
    };
    let vault = vault_fields(&mut conn, &owner).await?;
    drop(conn);
    let (_, mark) = mirror_plan(origins, &connections, &catalogs);
    let marked = load_mirror_mark(&deps.pool, &deps.store, &scope.user_id, vault.space_id.as_deref())
        .await
        .map_err(store_err)?;
    if marked.as_deref() == Some(mark.as_str())
        || (marked.is_none() && connections.is_empty())
    {
        return Ok(());
    }
    let lease_key = format!(
        "credential-provider-mirror:{}:{}",
        scope.user_id,
        vault.space_id.as_deref().unwrap_or("account")
    );
    let mut attempt = 0;
    let changed = loop {
        attempt += 1;
        if attempt > 1 {
            // Another mirror may have finished while this one waited.
            let (current, current_catalogs) =
                load_mirrored(deps, &scope.user_id, origins).await?;
            let (_, mark_now) = mirror_plan(origins, &current, &current_catalogs);
            let stored = load_mirror_mark(
                &deps.pool,
                &deps.store,
                &scope.user_id,
                vault.space_id.as_deref(),
            )
            .await
            .map_err(store_err)?;
            if stored.as_deref() == Some(mark_now.as_str()) {
                break false;
            }
        }
        let owner = owner.clone();
        let vault_space_id = vault.space_id.clone();
        let outcome = crate::leases::with_lease(
            &deps.pool,
            &lease_key,
            LEASE_TTL,
            || std::future::ready(Ok(true)),
            |lease| async move {
                let (current, current_catalogs) =
                    load_mirrored(deps, &scope.user_id, origins).await?;
                let (lists, mark) = mirror_plan(origins, &current, &current_catalogs);
                let stored = load_mirror_mark(
                    &deps.pool,
                    &deps.store,
                    &scope.user_id,
                    vault_space_id.as_deref(),
                )
                .await
                .map_err(store_err)?;
                if stored.as_deref() == Some(mark.as_str()) {
                    return Ok(false);
                }
                let known: HashSet<String> =
                    current.iter().map(|connection| connection.id.clone()).collect();
                let logins = provider_logins_in(deps, &owner).await?;
                let changes = plan_mirror(&known, &lists, &logins);
                let changed = apply_mirror(deps, &owner, changes, &lease).await?;
                save_mirror_mark(
                    &deps.pool,
                    &deps.store,
                    &scope.user_id,
                    vault_space_id.as_deref(),
                    &mark,
                    lease,
                )
                .await
                .map_err(store_err)?;
                Ok(changed)
            },
        )
        .await;
        match outcome {
            Ok(changed) => break changed,
            Err(error) => {
                let held = matches!(&error, VaultError::Database(text) if text.contains("lease"));
                if attempt < LEASE_TRIES && is_lease_held(&error) {
                    tokio::time::sleep(LEASE_DELAY).await;
                    continue;
                }
                let _ = held;
                return Err(error);
            }
        }
    };
    if changed {
        space_changes::publish(
            &deps.pool,
            &space_changes::vault_scope(&scope.user_id),
            rakazo_contracts::spaces::SpaceChangeKind::Vault,
        )
        .await;
    }
    Ok(())
}

fn is_lease_held(error: &VaultError) -> bool {
    matches!(error, VaultError::Database(text) if text.starts_with("Another process holds the lease"))
}

/// Brings the vault `scope` names up to date with every
/// saved provider list (M2-M9). Reads only saved lists.
pub async fn mirror_provider_logins(
    deps: &ProviderDeps,
    scope: &BotSecretScope,
) -> Result<()> {
    let origins = deps.origins_for(&scope.user_id);
    let (connections, catalogs) = load_mirrored(deps, &scope.user_id, &origins).await?;
    mirror_vault(deps, scope, &origins, connections, catalogs).await
}

/// Before the vault `scope` reads is listed (M1, M10):
/// each mirrored provider's list is read again when
/// stale (all at once, waiting at most 3 s), then the
/// vault is mirrored if what it mirrors changed. A
/// failed or late read leaves the saved list in use;
/// a late one mirrors once it finishes.
pub async fn refresh_provider_logins(
    deps: &ProviderDeps,
    scope: &BotSecretScope,
) -> Result<()> {
    let origins = deps.origins_for(&scope.user_id);
    if origins.is_empty() {
        return Ok(());
    }
    let connections = list_connections(&deps.pool, &deps.store, &scope.user_id)
        .await
        .map_err(store_err)?;
    let owner = scope.clone();
    let mut handles = Vec::new();
    for connection in connections.iter().filter(|c| mirrored(&origins, c)) {
        let deps = deps.clone();
        let owner = owner.clone();
        let connection = connection.clone();
        let user_id = scope.user_id.clone();
        let space_id = scope.space_id.clone();
        let connection_id = connection.id.clone();
        handles.push(tokio::spawn(async move {
            let loaded = load_catalog(&deps.pool, &deps.store, &user_id, &connection)
                .await
                .map_err(store_err)
                .ok()
                .flatten();
            let stale = match &loaded {
                None => true,
                Some(catalog) => match chrono::DateTime::parse_from_rfc3339(&catalog.tried_at) {
                    Ok(parsed) => {
                        chrono::Utc::now().timestamp_millis() - parsed.timestamp_millis()
                            >= CATALOG_FRESH_MS
                    }
                    Err(_) => false,
                },
            };
            let mut catalog = loaded;
            if stale {
                let timed_out = Arc::new(AtomicBool::new(false));
                let flag = Arc::clone(&timed_out);
                let (tx, rx) = tokio::sync::oneshot::channel();
                let late_deps = deps.clone();
                let late_owner = owner.clone();
                tokio::spawn(async move {
                    let fetched = fetch_provider_catalog(
                        &late_deps,
                        &user_id,
                        &space_id,
                        connection,
                    )
                    .await;
                    if flag.load(Ordering::SeqCst) && fetched.is_ok()
                        && let Err(error) =
                            mirror_provider_logins(&late_deps, &late_owner).await
                    {
                        tracing::warn!(
                            error = %error.message(),
                            "mirror late provider list failed"
                        );
                    }
                    let _ = tx.send(fetched);
                });
                match tokio::time::timeout(CATALOG_WAIT, rx).await {
                    Ok(Ok(Ok(fetched))) => {
                        catalog = Some(fetched);
                    }
                    Ok(Ok(Err(error))) => {
                        tracing::info!(error = %error, "credential provider list kept");
                    }
                    Ok(Err(_)) => {
                        tracing::info!("credential provider list kept");
                    }
                    Err(_) => {
                        // Late: the read goes on and mirrors when done (M1).
                        timed_out.store(true, Ordering::SeqCst);
                    }
                }
            }
            (connection_id, catalog)
        }));
    }
    let mut catalogs: HashMap<String, StoredCatalog> = HashMap::new();
    for handle in handles {
        if let Ok((id, Some(catalog))) = handle.await {
            catalogs.insert(id, catalog);
        }
    }
    mirror_vault(deps, scope, &origins, connections, catalogs).await
}
