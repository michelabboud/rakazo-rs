//! One provider login of a vault (TS
//! `findProviderLogin` and the `saveLogin` rules,
//! R2-R7): a login-kind item whose value is a valid
//! provider reference.

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::bots_credentials::{
    ExternalLoginReference, ProviderLoginInput, encode_external_login_reference,
    item_https_sites, parse_external_login_reference,
};
use sqlx::PgPool;

use super::super::access::{auth_type, find_row_by_name};
use super::super::items::new_vault_item_name;
use super::super::save::{PrepareInput, SaveDeps, store_bot_secret};
use super::super::values::open_vault_value;
use super::super::{BotSecretScope, Result, VaultError};
use super::ProviderDeps;
use super::store::{ProviderStoreError, load_catalog, load_connection};

/// One provider login as saved, with its row.
#[derive(Clone, Debug)]
pub struct ProviderLoginRow {
    pub id: String,
    pub name: String,
    pub origin: String,
    pub title: String,
    pub note: String,
    pub updated_at: chrono::NaiveDateTime,
    pub ciphertext: String,
    pub reference: ExternalLoginReference,
}

/// Why a login save was refused, with its wire words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderLoginError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Vault(VaultError),
    Store(ProviderStoreError),
}

impl ProviderLoginError {
    pub fn message(&self) -> String {
        match self {
            ProviderLoginError::BadRequest(text)
            | ProviderLoginError::NotFound(text)
            | ProviderLoginError::Conflict(text) => text.clone(),
            ProviderLoginError::Vault(error) => error.message(),
            ProviderLoginError::Store(error) => error.message(),
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            ProviderLoginError::BadRequest(_) => 400,
            ProviderLoginError::NotFound(_) => 404,
            ProviderLoginError::Conflict(_) => 409,
            ProviderLoginError::Vault(error) => error.status(),
            ProviderLoginError::Store(error) => error.status(),
        }
    }

    pub fn code(&self) -> &'static str {
        match self.status() {
            400 => "BAD_REQUEST",
            404 => "NOT_FOUND",
            409 => "CONFLICT",
            _ => "INTERNAL",
        }
    }
}

impl std::fmt::Display for ProviderLoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ProviderLoginError {}

impl From<VaultError> for ProviderLoginError {
    fn from(error: VaultError) -> Self {
        ProviderLoginError::Vault(error)
    }
}

impl From<sqlx::Error> for ProviderLoginError {
    fn from(error: sqlx::Error) -> Self {
        ProviderLoginError::Vault(VaultError::Database(error.to_string()))
    }
}

impl From<ProviderStoreError> for ProviderLoginError {
    fn from(error: ProviderStoreError) -> Self {
        ProviderLoginError::Store(error)
    }
}

pub type LoginResult<T> = std::result::Result<T, ProviderLoginError>;

/// The login saved under `name`, when its value is a
/// provider reference (R2's reader). A value that
/// cannot be opened for good is no provider login; a
/// temporary outage propagates.
pub async fn find_provider_login(
    pool: &PgPool,
    store: &Arc<crate::secrets::store::SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    name: &str,
) -> Result<Option<ProviderLoginRow>> {
    let mut conn = pool.acquire().await?;
    let Some(row) = find_row_by_name(&mut conn, scope, name).await? else {
        return Ok(None);
    };
    if auth_type(&row.auth).is_none_or(|auth| auth.type_str() != "login") {
        return Ok(None);
    }
    let Some(plaintext) = open_vault_value(pool, store, ring, scope, &row)
        .await?
        .map(|text| text.into_string())
    else {
        return Ok(None);
    };
    let Some(reference) = parse_external_login_reference(&plaintext) else {
        return Ok(None);
    };
    Ok(Some(ProviderLoginRow {
        id: row.id,
        name: row.name,
        origin: row.origin,
        title: row.title,
        note: row.note,
        updated_at: row.updated_at,
        ciphertext: row.ciphertext,
        reference,
    }))
}

/// The host of a site origin, without `www.` (R6).
pub fn host_of_site(site: &str) -> String {
    let authority = site
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(site);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or(authority);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    host.strip_prefix("www.").unwrap_or(host).to_string()
}

/// The site an item may fill: one of its own HTTPS
/// addresses, as an origin (R5's `itemSite`).
pub fn item_site(urls: &[String], site: &str) -> Option<String> {
    let wanted = item_https_sites(&[site.to_string()]).into_iter().next()?;
    item_https_sites(urls).into_iter().find(|url| url == &wanted)
}

fn save_deps(deps: &ProviderDeps) -> SaveDeps {
    SaveDeps {
        store: Arc::clone(&deps.store),
        ring: deps.ring.clone(),
    }
}

/// Saves one provider login (R4-R7) and reads it back.
pub async fn save_provider_login(
    deps: &ProviderDeps,
    scope: &BotSecretScope,
    input: &ProviderLoginInput,
    origins: &[String],
) -> LoginResult<ProviderLoginRow> {
    let existing = match &input.name {
        Some(name) => {
            let found = find_provider_login(
                &deps.pool,
                &deps.store,
                deps.ring.as_ref(),
                scope,
                name,
            )
            .await?;
            match found {
                Some(login) => Some(login),
                None => {
                    return Err(ProviderLoginError::NotFound(
                        "Provider login not found".to_string(),
                    ));
                }
            }
        }
        None => None,
    };
    let (reference, site) = match &existing {
        Some(login) => {
            let mut reference = login.reference.clone();
            // A login the person renamed or noted is
            // theirs: it stays when its item goes (R4).
            if (input.title.is_some() && input.title.as_deref() != Some(login.title.as_str()))
                || (input.note.is_some() && input.note.as_deref() != Some(login.note.as_str()))
            {
                reference.auto = None;
            }
            // Whether the provider makes its codes
            // follows the last sync (R4).
            if let Ok(Some(connection)) = load_connection(
                &deps.pool,
                &deps.store,
                &scope.user_id,
                &reference.connection,
            )
            .await
            && let Ok(Some(item)) = load_catalog(&deps.pool, &deps.store, &scope.user_id, &connection)
                .await
                .map(|catalog| {
                    catalog.and_then(|catalog| {
                        catalog.items.into_iter().find(|entry| entry.id == reference.item)
                    })
                })
            {
                reference.code = item.code;
            }
            (reference, login.origin.clone())
        }
        None => {
            let (Some(connection_id), Some(item_id), Some(site_input)) =
                (&input.connection_id, &input.item_id, &input.site)
            else {
                return Err(ProviderLoginError::BadRequest(
                    "Pick a provider item and its site.".to_string(),
                ));
            };
            let connection = load_connection(&deps.pool, &deps.store, &scope.user_id, connection_id)
                .await?
                .ok_or(ProviderLoginError::Store(ProviderStoreError::NotFound))?;
            if !origins.contains(&connection.origin) {
                return Err(ProviderLoginError::BadRequest(
                    "This provider isn't available here.".to_string(),
                ));
            }
            let item = load_catalog(&deps.pool, &deps.store, &scope.user_id, &connection)
                .await?
                .and_then(|catalog| catalog.items.into_iter().find(|entry| entry.id == *item_id));
            let Some(item) = item else {
                return Err(ProviderLoginError::BadRequest(
                    "Pick one of the item's HTTPS sites.".to_string(),
                ));
            };
            let Some(site) = item_site(&item.urls, site_input) else {
                return Err(ProviderLoginError::BadRequest(
                    "Pick one of the item's HTTPS sites.".to_string(),
                ));
            };
            (
                ExternalLoginReference {
                    v: 1,
                    connection: connection.id.clone(),
                    item: item.id.clone(),
                    fields: item.fields.clone(),
                    code: item.code,
                    auto: None,
                },
                site,
            )
        }
    };
    let title = match &input.title {
        Some(title) => title.clone(),
        None => match &existing {
            Some(login) => login.title.clone(),
            None => host_of_site(&site),
        },
    };
    let deps_save = save_deps(deps);
    let name = match (&input.name, &existing) {
        (Some(name), Some(login)) => {
            store_bot_secret(
                &deps.pool,
                &deps_save,
                PrepareInput {
                    scope: scope.clone(),
                    destination: rakazo_contracts::bots_secrets::BotSecretDestination {
                        name: name.clone(),
                        origin: site.clone(),
                        auth: rakazo_contracts::bots_secrets::BotSecretAuth::Login,
                    },
                    plaintext: encode_external_login_reference(&reference),
                    create_only: false,
                    unchanged: Some((login.id.clone(), login.ciphertext.clone())),
                    replaces: None,
                    title: Some(title),
                    note: input.note.clone(),
                    policy: None,
                    also_on: None,
                    bots: None,
                    new_login_only: None,
                    expected_default_vault: None,
                    credential_provider: true,
                },
                None,
            )
            .await
            .map_err(|error| {
                if error.is_already_saved() {
                    ProviderLoginError::Conflict("The login was not saved.".to_string())
                } else {
                    ProviderLoginError::Vault(error)
                }
            })?;
            name.clone()
        }
        _ => {
            let mut conn = deps.pool.acquire().await?;
            let fresh = new_vault_item_name(&mut conn, scope, &title, "login").await?;
            drop(conn);
            store_bot_secret(
                &deps.pool,
                &deps_save,
                PrepareInput {
                    scope: scope.clone(),
                    destination: rakazo_contracts::bots_secrets::BotSecretDestination {
                        name: fresh.clone(),
                        origin: site.clone(),
                        auth: rakazo_contracts::bots_secrets::BotSecretAuth::Login,
                    },
                    plaintext: encode_external_login_reference(&reference),
                    create_only: true,
                    unchanged: None,
                    replaces: None,
                    title: Some(title),
                    note: input.note.clone(),
                    policy: None,
                    also_on: None,
                    bots: None,
                    new_login_only: None,
                    expected_default_vault: None,
                    credential_provider: true,
                },
                None,
            )
            .await?;
            fresh
        }
    };
    let saved = find_provider_login(&deps.pool, &deps.store, deps.ring.as_ref(), scope, &name).await?;
    saved.ok_or_else(|| ProviderLoginError::Conflict("The login was not saved.".to_string()))
}
