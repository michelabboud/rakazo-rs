//! Live model lists for one Space catalog read (MOD-5 M6, M7, M16):
//! provider probe lists and ChatGPT account lists behind injected
//! sources, the saved choices that survive retirement filtering,
//! and the per-connection serving checks.
//!
//! TS sources: `providerLiveCatalogsForSpace`,
//! `savedCatalogSelections` and `providerLiveListsModel` in
//! `packages/adapters/src/runtime/pi/models/pi-live-catalog.ts`;
//! `codexLiveCatalogsForSpace` in `pi-codex-catalog.ts`;
//! `connectionServesModel` in `models/model-selection.ts`. All live
//! lists of a request run together, at most six at a time; a
//! provider that does not answer leaves the bundled entries.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use futures_util::stream::StreamExt;
use rakazo_adapters::models::allowlist::ProviderAllowlist;
use rakazo_adapters::models::catalog::{catalog_model_available_for_auth, Catalog, CatalogAuthKind};
use rakazo_adapters::models::codex_catalog::{CodexCatalogAccount, CodexCatalogCache, CodexCatalogModel};
use rakazo_adapters::models::endpoint::EndpointPolicy;
use rakazo_adapters::models::endpoint_transport::ModelHttp;
use rakazo_adapters::models::live_catalog::{catalog_version, ProviderCatalogCache};
use rakazo_adapters::safe_http::SystemResolver;
use rakazo_contracts::model_secret::{parse_model_secret, OAuthCredential, StoredModelSecret};
use rakazo_contracts::models::{canonical_pi_provider_id, ModelSettings};
use rakazo_db::model_connections::rows::{credentials_of_user, preferences_for_user, secret_ciphertext};
use rakazo_db::model_connections::CredentialRow;
use sqlx::{PgPool, Row};

use super::space_auth::{kind_of, SpaceAuth};
use super::{db_error, ModelsPgState};
use crate::rpc::RpcError;

/// How many live lists one request probes at the same time.
const MAX_CONCURRENT_LISTS: usize = 6;

/// One provider probe: the connection's client pieces plus the
/// cache key of its secret.
pub struct ProviderListQuery {
    pub http: Arc<ModelHttp<SystemResolver>>,
    pub policy: EndpointPolicy,
    pub catalog: Arc<Catalog>,
    pub provider: String,
    pub secret_id: String,
    pub version: String,
    pub api_key: Option<String>,
}

/// Provider API-key live lists (the MOD-2 probe cache in production).
pub trait ProviderLiveLists: Send + Sync {
    fn enabled(&self) -> bool;
    fn list(&self, query: ProviderListQuery) -> BoxFuture<'static, Option<Vec<String>>>;
}

/// The provider probe cache as a live-lists source.
pub struct ProviderCacheLive {
    pub cache: Arc<ProviderCatalogCache>,
}

impl ProviderLiveLists for ProviderCacheLive {
    fn enabled(&self) -> bool {
        self.cache.enabled()
    }
    fn list(&self, query: ProviderListQuery) -> BoxFuture<'static, Option<Vec<String>>> {
        let cache = self.cache.clone();
        Box::pin(async move {
            cache
                .read(
                    &query.http,
                    &query.policy,
                    &query.catalog,
                    &query.provider,
                    &query.secret_id,
                    &query.version,
                    query.api_key,
                    None,
                )
                .await
        })
    }
}

/// ChatGPT account live lists (the MOD-2 codex cache in production).
pub trait CodexLiveLists: Send + Sync {
    fn list(
        &self,
        user_id: String,
        account: Arc<dyn CodexCatalogAccount>,
    ) -> BoxFuture<'static, Option<Vec<CodexCatalogModel>>>;
}

/// The codex catalog cache as a live-lists source.
pub struct CodexCacheLive {
    pub cache: Arc<CodexCatalogCache>,
}

impl CodexLiveLists for CodexCacheLive {
    fn list(
        &self,
        user_id: String,
        account: Arc<dyn CodexCatalogAccount>,
    ) -> BoxFuture<'static, Option<Vec<CodexCatalogModel>>> {
        let cache = self.cache.clone();
        Box::pin(async move { cache.read(&user_id, &account, None).await })
    }
}

/// One ChatGPT sign-in as a catalog account: the access token while
/// unexpired, expiry announced once per read attempt (the MOD-8
/// refresh hook; a no-op until it lands).
pub struct OAuthAccountHandle {
    account_id: String,
    access: String,
    expires_ms: f64,
    on_expired: Arc<dyn Fn() + Send + Sync>,
}

impl OAuthAccountHandle {
    pub fn new(
        credential: &OAuthCredential,
        on_expired: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<OAuthAccountHandle> {
        Some(OAuthAccountHandle {
            account_id: oauth_credential_account_id(credential)?,
            access: credential.access().to_owned(),
            expires_ms: credential.expires(),
            on_expired,
        })
    }
}

impl CodexCatalogAccount for OAuthAccountHandle {
    fn account_id(&self) -> &str {
        &self.account_id
    }
    fn access_token<'a>(&'a self) -> BoxFuture<'a, Option<String>> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as f64)
            .unwrap_or(0.0);
        if self.expires_ms > now_ms {
            let access = self.access.clone();
            Box::pin(async move { Some(access) })
        } else {
            (self.on_expired)();
            Box::pin(async move { None })
        }
    }
}

/// The account id of a sign-in credential: its `accountId` field,
/// else the ChatGPT account claim of the access JWT.
pub fn oauth_credential_account_id(credential: &OAuthCredential) -> Option<String> {
    if let Some((_, value)) = credential
        .fields()
        .iter()
        .find(|(name, _)| name == "accountId")
        && let Some(text) = value.as_str()
        && !text.trim().is_empty()
    {
        return Some(text.to_owned());
    }
    let payload = decode_jwt_payload(credential.access())?;
    let namespaced = payload
        .get("https://api.openai.com/auth")
        .and_then(|value| value.as_object());
    let claim = |object: &serde_json::Map<String, serde_json::Value>| {
        object
            .get("chatgpt_account_id")
            .and_then(|value| value.as_str())
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
    };
    namespaced.and_then(claim).or_else(|| claim(&payload))
}

fn decode_jwt_payload(token: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let segment = token.split('.').nth(1)?;
    let bytes = base64url_decode(segment)?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .as_object()
        .cloned()
}

fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut values = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        values.push(value);
    }
    let mut out = Vec::with_capacity(values.len() * 3 / 4);
    for chunk in values.chunks(4) {
        let mut accumulator: u32 = 0;
        for (index, value) in chunk.iter().enumerate() {
            accumulator |= (*value as u32) << (18 - 6 * index);
        }
        match chunk.len() {
            4 => {
                out.push((accumulator >> 16) as u8);
                out.push((accumulator >> 8) as u8);
                out.push(accumulator as u8);
            }
            3 => {
                out.push((accumulator >> 16) as u8);
                out.push((accumulator >> 8) as u8);
            }
            2 => out.push((accumulator >> 16) as u8),
            _ => return None,
        }
    }
    Some(out)
}

/// Secrets opened once per request, seeded from the space auth read
/// and filled on demand by the serving checks.
#[derive(Default)]
pub struct SecretCache {
    opened: std::sync::Mutex<HashMap<String, StoredModelSecret>>,
    ciphertexts: std::sync::Mutex<HashMap<String, String>>,
    unreadable: std::sync::Mutex<HashSet<String>>,
}

impl SecretCache {
    pub fn from_auth(auth: &SpaceAuth) -> SecretCache {
        SecretCache {
            opened: std::sync::Mutex::new(auth.opened.clone()),
            ciphertexts: std::sync::Mutex::new(auth.ciphertexts.clone()),
            unreadable: std::sync::Mutex::new(HashSet::new()),
        }
    }

    pub fn ciphertext(&self, secret_id: &str) -> Option<String> {
        self.ciphertexts
            .lock()
            .expect("secret cache lock")
            .get(secret_id)
            .cloned()
    }

    /// The connection's secret, opened once; unreadable reads as
    /// absent, a store outage fails the call.
    pub async fn get(
        &self,
        pool: PgPool,
        user_id: String,
        secret_id: String,
    ) -> Result<Option<StoredModelSecret>, RpcError> {
        {
            let opened = self.opened.lock().expect("secret cache lock");
            if let Some(secret) = opened.get(&secret_id) {
                return Ok(Some(secret.clone()));
            }
        }
        if self
            .unreadable
            .lock()
            .expect("secret cache lock")
            .contains(&secret_id)
        {
            return Ok(None);
        }
        let mut tx = pool.begin().await.map_err(db_error)?;
        let ciphertext = secret_ciphertext(&mut tx, &secret_id, &user_id)
            .await
            .map_err(db_error)?;
        tx.rollback().await.map_err(db_error)?;
        let Some(ciphertext) = ciphertext else {
            self.unreadable
                .lock()
                .expect("secret cache lock")
                .insert(secret_id.to_owned());
            return Ok(None);
        };
        self.ciphertexts
            .lock()
            .expect("secret cache lock")
            .insert(secret_id.to_owned(), ciphertext.clone());
        match super::open_for(&secret_id, &ciphertext).await {
            Ok(plaintext) => match parse_model_secret(&plaintext) {
                Ok(secret) => {
                    self.opened
                        .lock()
                        .expect("secret cache lock")
                        .insert(secret_id.to_owned(), secret.clone());
                    Ok(Some(secret))
                }
                Err(_) => {
                    self.unreadable
                        .lock()
                        .expect("secret cache lock")
                        .insert(secret_id.to_owned());
                    Ok(None)
                }
            },
            Err(error) if error.status == 503 => Err(error),
            Err(_) => {
                self.unreadable
                    .lock()
                    .expect("secret cache lock")
                    .insert(secret_id.to_owned());
                Ok(None)
            }
        }
    }
}

fn oauth_codex_secret_ids(auth: &SpaceAuth) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    if auth.by_provider.get("openai-codex") == Some(&CatalogAuthKind::Oauth)
        && let Some(id) = auth.secret_id_by_provider.get("openai-codex")
        && !ids.contains(id)
    {
        ids.push(id.clone());
    }
    if let Some(models) = auth.by_model.get("openai-codex") {
        for (model_id, kind) in models {
            if *kind == CatalogAuthKind::Oauth
                && let Some(id) = auth.secret_id_by_model.get("openai-codex").and_then(|by| by.get(model_id))
                && !ids.contains(id)
            {
                ids.push(id.clone());
            }
        }
    }
    ids
}

/// ChatGPT accounts' live lists, keyed by secret id (M6). An expired
/// token gives no list this round.
pub async fn codex_live_catalogs_for_space(
    deps: Arc<LiveDeps>,
    user_id: String,
    auth: Arc<SpaceAuth>,
    cache: Arc<SecretCache>,
) -> Result<HashMap<String, Vec<CodexCatalogModel>>, RpcError> {
    let secret_ids = oauth_codex_secret_ids(&auth);
    if secret_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut accounts: Vec<(String, Arc<dyn CodexCatalogAccount>)> = Vec::new();
    for secret_id in secret_ids {
        let Some(secret) = cache.get(deps.pool.clone(), user_id.clone(), secret_id.clone()).await? else {
            continue;
        };
        if let StoredModelSecret::Oauth {
            credential: Some(credential),
            reconnect_required: false,
            ..
        } = &secret
            && let Some(handle) = OAuthAccountHandle::new(
                credential,
                Arc::new(|| {}),
            )
        {
            accounts.push((secret_id, Arc::new(handle)));
        }
    }
    let source = deps.codex_live.clone();
    let mut live: HashMap<String, Vec<CodexCatalogModel>> = HashMap::new();
    for chunk in accounts.chunks(MAX_CONCURRENT_LISTS) {
        let mut running = futures_util::stream::FuturesUnordered::new();
        for (secret_id, account) in chunk {
            running.push(codex_list_one(
                source.clone(),
                user_id.clone(),
                secret_id.clone(),
                account.clone(),
            ));
        }
        while let Some((secret_id, models)) = running.next().await {
            if let Some(models) = models {
                live.insert(secret_id, models);
            }
        }
    }
    Ok(live)
}

async fn codex_list_one(
    source: Arc<dyn CodexLiveLists>,
    user_id: String,
    secret_id: String,
    account: Arc<dyn CodexCatalogAccount>,
) -> (String, Option<Vec<CodexCatalogModel>>) {
    let models = source.list(user_id, account).await;
    (secret_id, models)
}

/// Provider probe lists for the governing connections, keyed by
/// secret id (M7).
pub async fn provider_live_catalogs_for_space(
    deps: Arc<LiveDeps>,
    auth: Arc<SpaceAuth>,
) -> HashMap<String, Vec<String>> {
    if !deps.provider_live.enabled() {
        return HashMap::new();
    }
    let mut slots: HashMap<String, String> = HashMap::new();
    for (provider, kind) in &auth.by_provider {
        if *kind == CatalogAuthKind::ApiKey
            && deps.catalog.probe_base_url(provider).is_some()
            && let Some(id) = auth.secret_id_by_provider.get(provider)
        {
            slots.insert(id.clone(), provider.clone());
        }
    }
    for (provider, models) in &auth.by_model {
        if deps.catalog.probe_base_url(provider).is_none() {
            continue;
        }
        for (model_id, kind) in models {
            if *kind == CatalogAuthKind::ApiKey
                && let Some(id) = auth
                    .secret_id_by_model
                    .get(provider)
                    .and_then(|by| by.get(model_id))
            {
                slots.insert(id.clone(), provider.clone());
            }
        }
    }
    if slots.is_empty() {
        return HashMap::new();
    }
    let items: Vec<(String, String)> = slots.into_iter().collect();
    let mut live: HashMap<String, Vec<String>> = HashMap::new();
    for chunk in items.chunks(MAX_CONCURRENT_LISTS) {
        let mut running = futures_util::stream::FuturesUnordered::new();
        for (secret_id, provider) in chunk {
            running.push(provider_list_one(
                deps.clone(),
                auth.clone(),
                secret_id.clone(),
                provider.clone(),
            ));
        }
        while let Some((secret_id, ids)) = running.next().await {
            if let Some(ids) = ids {
                live.insert(secret_id, ids);
            }
        }
    }
    live
}

async fn provider_list_one(
    deps: Arc<LiveDeps>,
    auth: Arc<SpaceAuth>,
    secret_id: String,
    provider: String,
) -> (String, Option<Vec<String>>) {
    let api_key = match auth.secret(&secret_id) {
        Some(StoredModelSecret::ApiKey { key, .. }) => Some(key.clone()),
        _ => None,
    };
    let version = auth
        .ciphertexts
        .get(&secret_id)
        .map(|ciphertext| catalog_version(ciphertext))
        .unwrap_or_default();
    let ids = deps.provider_live.list(ProviderListQuery {
        http: deps.http.clone(),
        policy: deps.policy.clone(),
        catalog: deps.catalog.clone(),
        provider,
        secret_id: secret_id.clone(),
        version,
        api_key,
    }).await;
    (secret_id, ids)
}

/// Saved choices (`provider:model`) that keep a retired entry
/// listed: preferences, the session Space's bots and routines, role
/// rows (image/video excluded; Space rows only while the member
/// overrides `models` there), and the operator default (M12).
pub async fn saved_catalog_selections(
    pool: PgPool,
    user_id: String,
    space_id: String,
) -> Result<HashSet<String>, RpcError> {
    let mut tx = pool.begin().await.map_err(db_error)?;
    let credentials = credentials_of_user(&mut tx, &user_id)
        .await
        .map_err(db_error)?;
    let preferences = preferences_for_user(&mut tx, &user_id)
        .await
        .map_err(db_error)?;
    let provider_by_credential: HashMap<String, String> = credentials
        .into_iter()
        .map(|row| (row.id, row.provider))
        .collect();
    let preference_models: Vec<(String, String)> = preferences
        .into_iter()
        .filter_map(|pref| {
            let model_id = pref.model_id?;
            let provider = provider_by_credential.get(&pref.credential_id)?;
            Some((provider.clone(), model_id))
        })
        .collect();
    let mut bot_routine_models: Vec<(Option<String>, Option<String>)> = Vec::new();
    for table in ["bots", "routines"] {
        let sql = match table {
            "bots" => r#"SELECT "modelProvider", "modelId" FROM bots
                         WHERE "userId" = $1 AND "spaceId" = $2"#,
            _ => r#"SELECT "modelProvider", "modelId" FROM routines
                     WHERE "userId" = $1 AND "spaceId" = $2"#,
        };
        let rows = sqlx::query(sql)
            .bind(&user_id)
            .bind(&space_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        for row in &rows {
            bot_routine_models.push((
                row.try_get("modelProvider").unwrap_or_default(),
                row.try_get("modelId").unwrap_or_default(),
            ));
        }
    }
    let role_models = |rows: &[sqlx::postgres::PgRow]| -> Vec<(String, String)> {
        rows.iter()
            .map(|row| {
                (
                    row.try_get::<String, _>("provider").unwrap_or_default(),
                    row.try_get::<String, _>("modelId").unwrap_or_default(),
                )
            })
            .collect()
    };
    let account_role_rows = sqlx::query(
        r#"SELECT provider, "modelId" FROM user_model_role_choices
           WHERE "userId" = $1 AND role NOT IN ('image', 'video')"#,
    )
    .bind(&user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_error)?;
    let account_roles = role_models(&account_role_rows);
    let space_override: bool = sqlx::query_scalar(
        r#"SELECT COUNT(*) > 0 FROM space_setting_overrides
           WHERE "spaceId" = $1 AND "userId" = $2 AND setting = 'models'"#,
    )
    .bind(&space_id)
    .bind(&user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_error)?;
    let space_roles: Vec<(String, String)> = if space_override {
        let rows = sqlx::query(
            r#"SELECT provider, "modelId" FROM space_model_role_choices
               WHERE "userId" = $1 AND "spaceId" = $2 AND role NOT IN ('image', 'video')"#,
        )
        .bind(&user_id)
        .bind(&space_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_error)?;
        role_models(&rows)
    } else {
        Vec::new()
    };
    let deployment: Option<(Option<String>, Option<String>)> = sqlx::query(
        r#"SELECT "defaultModelProvider", "defaultModelId"
           FROM deployment_settings WHERE id = 'default'"#,
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_error)?
    .map(|row| {
        (
            row.try_get::<Option<String>, _>("defaultModelProvider")
                .unwrap_or_default(),
            row.try_get::<Option<String>, _>("defaultModelId")
                .unwrap_or_default(),
        )
    });
    tx.rollback().await.map_err(db_error)?;

    let mut selected: HashSet<String> = HashSet::new();
    for (provider, model_id) in &preference_models {
        selected.insert(format!(
            "{}:{model_id}",
            canonical_pi_provider_id(provider)
        ));
    }
    for (provider, model_id) in &bot_routine_models {
        let shown_provider = provider
            .as_deref()
            .filter(|text| !text.is_empty())
            .map(canonical_pi_provider_id)
            .unwrap_or("");
        selected.insert(format!(
            "{shown_provider}:{}",
            model_id.as_deref().unwrap_or("null")
        ));
    }
    for (provider, model_id) in account_roles.iter().chain(space_roles.iter()) {
        selected.insert(format!(
            "{}:{model_id}",
            canonical_pi_provider_id(provider)
        ));
    }
    if let Some((provider, model_id)) = deployment {
        selected.insert(format!(
            "{}:{}",
            provider.as_deref().unwrap_or("null"),
            model_id.as_deref().unwrap_or("null")
        ));
    }
    Ok(selected)
}

/// Owned bundle of the state pieces the serving checks read, so
/// their futures capture values instead of references.
#[derive(Clone)]
pub struct LiveDeps {
    pub pool: PgPool,
    pub http: Arc<ModelHttp<SystemResolver>>,
    pub policy: EndpointPolicy,
    pub catalog: Arc<Catalog>,
    pub provider_live: Arc<dyn ProviderLiveLists>,
    pub codex_live: Arc<dyn CodexLiveLists>,
}

impl LiveDeps {
    pub fn from_state(state: &ModelsPgState) -> LiveDeps {
        LiveDeps {
            pool: state.pool.clone(),
            http: state.http.clone(),
            policy: state.policy.clone(),
            catalog: state.catalog.clone(),
            provider_live: state.provider_live.clone(),
            codex_live: state.codex_live.clone(),
        }
    }
}

fn bundled_entry(
    catalog: &Catalog,
    provider: &str,
    model_id: &str,
) -> Option<rakazo_contracts::models::ModelCatalogEntry> {
    catalog
        .entries(&ProviderAllowlist::unrestricted())
        .into_iter()
        .find(|entry| entry.provider == provider && entry.id == model_id)
}

fn is_catalog_model_choice(catalog: &Catalog, provider: &str, model_id: &str) -> bool {
    (provider == "scripted" && model_id == "scripted")
        || bundled_entry(catalog, provider, model_id).is_some()
}

fn model_auth_is_restricted(catalog: &Catalog, provider: &str, model_id: &str) -> bool {
    let Some(entry) = bundled_entry(catalog, provider, model_id) else {
        return false;
    };
    [
        CatalogAuthKind::Oauth,
        CatalogAuthKind::ApiKey,
        CatalogAuthKind::OpenaiCompatible,
        CatalogAuthKind::Disconnected,
    ]
    .iter()
    .any(|kind| {
        !catalog_model_available_for_auth(provider, model_id, *kind, entry.auth)
    })
}

async fn provider_live_lists_model(
    deps: Arc<LiveDeps>,
    user_id: String,
    credential: CredentialRow,
    provider: String,
    model_id: String,
    cache: Arc<SecretCache>,
    selections: Option<Arc<HashSet<String>>>,
) -> Result<bool, RpcError> {
    if !deps.provider_live.enabled()
        || deps.catalog.probe_base_url(&provider).is_none()
        || deps
            .catalog
            .live_entry(&provider, &model_id, &ModelSettings::default())
            .is_none()
    {
        return Ok(false);
    }
    let Some(secret) = cache.get(deps.pool.clone(), user_id.clone(), credential.secret_id.clone()).await? else {
        return Ok(false);
    };
    let StoredModelSecret::ApiKey { key, .. } = &secret else {
        return Ok(false);
    };
    let version = cache
        .ciphertext(&credential.secret_id)
        .as_deref()
        .map(catalog_version)
        .unwrap_or_default();
    let ids = deps
        .provider_live
        .list(ProviderListQuery {
            http: deps.http.clone(),
            policy: deps.policy.clone(),
            catalog: deps.catalog.clone(),
            provider: provider.clone(),
            secret_id: credential.secret_id.clone(),
            version,
            api_key: Some(key.clone()),
        })
        .await;
    let Some(ids) = ids else {
        return Ok(false);
    };
    if ids.iter().any(|id| id == &model_id) {
        return Ok(true);
    }
    Ok(selections.is_some_and(|saved| saved.contains(&format!("{provider}:{model_id}"))))
}

async fn credential_live_lists_model(
    deps: Arc<LiveDeps>,
    user_id: String,
    credential: CredentialRow,
    provider: String,
    model_id: String,
    cache: Arc<SecretCache>,
    selections: Option<Arc<HashSet<String>>>,
) -> Result<bool, RpcError> {
    if provider_live_lists_model(
        deps.clone(),
        user_id.clone(),
        credential.clone(),
        provider.clone(),
        model_id.clone(),
        cache.clone(),
        selections.clone(),
    )
    .await?
    {
        return Ok(true);
    }
    if provider != "openai-codex"
        || deps
            .catalog
            .live_entry(&provider, &model_id, &ModelSettings::default())
            .is_none()
    {
        return Ok(false);
    }
    let Some(secret) = cache.get(deps.pool.clone(), user_id.clone(), credential.secret_id.clone()).await? else {
        return Ok(false);
    };
    if let StoredModelSecret::Oauth {
        credential: Some(oauth),
        reconnect_required: false,
        ..
    } = &secret
        && let Some(handle) = OAuthAccountHandle::new(oauth, Arc::new(|| {}))
    {
        let account: Arc<dyn CodexCatalogAccount> = Arc::new(handle);
        if let Some(models) = deps.codex_live.list(user_id, account).await {
            return Ok(models.iter().any(|model| model.slug == model_id));
        }
    }
    Ok(false)
}

/// Whether this connection can run the model (M16): a bundled model
/// its sign-in or key can call, or one its own live catalog lists.
pub async fn connection_serves_model(
    deps: Arc<LiveDeps>,
    user_id: String,
    credential: CredentialRow,
    provider: String,
    model_id: String,
    cache: Arc<SecretCache>,
    selections: Option<Arc<HashSet<String>>>,
) -> Result<bool, RpcError> {
    let provider = canonical_pi_provider_id(&provider).to_owned();
    if is_catalog_model_choice(&deps.catalog, &provider, &model_id) {
        if !model_auth_is_restricted(&deps.catalog, &provider, &model_id) {
            return Ok(true);
        }
        // Auth-restricted bundled models serve only when the loaded
        // kind may call them; unreadable secrets are not a mismatch.
        let Some(secret) = cache.get(deps.pool.clone(), user_id.clone(), credential.secret_id.clone()).await? else {
            return Ok(true);
        };
        let entry_auth = bundled_entry(&deps.catalog, &provider, &model_id).and_then(|entry| entry.auth);
        return Ok(catalog_model_available_for_auth(
            &provider,
            &model_id,
            kind_of(&secret),
            entry_auth,
        ));
    }
    if deps
        .catalog
        .live_entry(&provider, &model_id, &ModelSettings::default())
        .is_none()
    {
        return Ok(true);
    }
    credential_live_lists_model(deps, user_id, credential, provider, model_id, cache, selections)
        .await
}
