//! Saved provider credentials (CON-10 S1-S6): a saved row
//! beats the environment, plaintext is opened through the
//! secret seal, digests cache the built connector, and a
//! prepared connector rechecks the row it was built from
//! inside the caller's transaction. TS
//! `packages/adapters/src/integrations/integration-provider-settings.ts`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use sqlx::PgPool;

use super::provider::{
    AccountIdentity, AccountRef, AppConnector, AppContext, AppError, BeginOutcome, BeginRequest,
    CatalogItem, ConnectedAccount, ConnectorCallSpec, ConnectorStream, PreparedConnector,
    ToolSpec,
};

/// The required() refusal when nothing is configured (TS
/// `ConfiguredIntegrationProvider.required`).
pub const NOT_SET_UP: &str = "Set up an integration provider in Integrations first";

/// Builds the inner connector from saved credentials
/// (TS `buildConnector`).
pub type ConnectorFactory =
    Arc<dyn Fn(&str, &Value) -> Result<Arc<dyn AppConnector>, String> + Send + Sync>;

/// The connector built when no factory is registered:
/// every call fails as unavailable (the provider impls
/// land with their own packages).
struct StubConnector {
    id: String,
}

#[async_trait::async_trait]
impl AppConnector for StubConnector {
    fn connector_id(&self) -> &str {
        &self.id
    }

    async fn catalog(&self, _context: &AppContext) -> Result<Vec<CatalogItem>, AppError> {
        Err(AppError::Unavailable(format!(
            "the {} connector is not built in this server",
            self.id
        )))
    }

    async fn execute(
        &self,
        _context: &AppContext,
        _call: &ConnectorCallSpec,
    ) -> Result<ConnectorStream, AppError> {
        Err(AppError::Unavailable(format!(
            "the {} connector is not built in this server",
            self.id
        )))
    }
}

struct Inner {
    pool: PgPool,
    secret_key: Option<String>,
    cache: Mutex<HashMap<String, CachedConnector>>,
    fallbacks: HashMap<String, Arc<dyn AppConnector>>,
    factory: ConnectorFactory,
}

struct Prepared {
    provider: Option<Arc<dyn AppConnector>>,
    /// The row ciphertext the connector was built from.
    reference: Option<String>,
}

/// Saved-rows-first provider settings (TS
/// `IntegrationProviderSettings`). Clone shares the cache.
type CachedConnector = (String, Arc<dyn AppConnector>);

#[derive(Clone)]
pub struct IntegrationProviderSettings {
    inner: Arc<Inner>,
}

impl IntegrationProviderSettings {
    pub fn new(pool: PgPool, secret_key: Option<String>) -> Self {
        let mut fallbacks: HashMap<String, Arc<dyn AppConnector>> = HashMap::new();
        // TS assembly builds the composio connector from
        // the deployment key when the environment carries
        // one (the env fallback under saved rows).
        if let Ok(key) = std::env::var("COMPOSIO_API_KEY")
            && !key.trim().is_empty()
        {
            fallbacks.insert("composio".to_string(), super::composio::env_connector(key));
        }
        Self {
            inner: Arc::new(Inner {
                pool,
                secret_key,
                cache: Mutex::new(HashMap::new()),
                fallbacks,
                factory: Arc::new(|id, credentials| {
                    if id == "composio" {
                        super::composio::build_connector(credentials)
                    } else {
                        Ok(Arc::new(StubConnector {
                            id: id.to_string(),
                        }) as Arc<dyn AppConnector>)
                    }
                }),
            }),
        }
    }

    /// Environment-built connectors by id (TS the
    /// `fallbacks` constructor argument). Call before
    /// sharing the settings.
    pub fn with_fallbacks(
        &mut self,
        fallbacks: HashMap<String, Arc<dyn AppConnector>>,
    ) -> &mut Self {
        Arc::get_mut(&mut self.inner)
            .expect("settings session before sharing")
            .fallbacks = fallbacks;
        self
    }

    pub fn with_factory(&mut self, factory: ConnectorFactory) -> &mut Self {
        Arc::get_mut(&mut self.inner)
            .expect("settings session before sharing")
            .factory = factory;
        self
    }

    fn open(&self, id: &str, ciphertext: &str) -> Result<String, String> {
        if let Some(plain) = ciphertext.strip_prefix("plain:") {
            return Ok(plain.to_string());
        }
        let key = self
            .inner
            .secret_key
            .clone()
            .or_else(|| std::env::var("BETTER_AUTH_SECRET").ok())
            .ok_or_else(|| "secret store is unavailable".to_string())?;
        rakazo_auth::secret_seal::open_secret(&key, id, ciphertext)
            .map_err(|_| "saved provider credentials could not be opened".to_string())
    }

    async fn prepare_inner(&self, id: &str) -> Result<Prepared, String> {
        let row: Option<String> = sqlx::query_scalar(
            "SELECT ciphertext FROM integration_provider_configs WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|error| format!("saved provider lookup failed: {error}"))?;
        if let Some(ciphertext) = row {
            let plaintext = self.open(id, &ciphertext)?;
            let value: Value = serde_json::from_str(&plaintext)
                .map_err(|_| "saved provider credentials are unreadable".to_string())?;
            if value.get("provider").and_then(Value::as_str) != Some(id) {
                return Err(format!(
                    "Integration provider configuration does not match {id}"
                ));
            }
            let digest = rakazo_auth::hash_session_token(&plaintext);
            let mut cache = self.inner.cache.lock().expect("settings cache lock");
            if let Some((cached_digest, connector)) = cache.get(id)
                && *cached_digest == digest
            {
                return Ok(Prepared {
                    provider: Some(connector.clone()),
                    reference: Some(ciphertext),
                });
            }
            let connector = (self.inner.factory)(id, &value)?;
            cache.insert(id.to_string(), (digest, connector.clone()));
            return Ok(Prepared {
                provider: Some(connector),
                reference: Some(ciphertext),
            });
        }
        if let Some(fallback) = self.inner.fallbacks.get(id) {
            return Ok(Prepared {
                provider: Some(fallback.clone()),
                reference: None,
            });
        }
        Ok(Prepared {
            provider: None,
            reference: None,
        })
    }

    /// Resolve the connector for an id when configured
    /// (TS `resolve`): saved credentials first, then the
    /// environment fallback.
    pub async fn resolve(&self, id: &str) -> Result<Option<Arc<dyn AppConnector>>, String> {
        Ok(self.prepare_inner(id).await?.provider)
    }

    /// Whether the connector can be built at all (TS
    /// `configured`).
    pub async fn configured(&self, id: &str) -> Result<bool, String> {
        let saved: Option<String> = sqlx::query_scalar(
            "SELECT ciphertext FROM integration_provider_configs WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(|error| format!("saved provider lookup failed: {error}"))?;
        if saved.is_some() {
            return Ok(true);
        }
        Ok(self.inner.fallbacks.contains_key(id))
    }

    /// Every configured provider id (TS `configuredIds`).
    pub async fn configured_ids(&self) -> Result<Vec<String>, String> {
        let mut ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM integration_provider_configs")
                .fetch_all(&self.inner.pool)
                .await
                .map_err(|error| format!("saved provider lookup failed: {error}"))?;
        for id in self.inner.fallbacks.keys() {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        Ok(ids)
    }

    /// The wrapper a caller queues behind (TS
    /// `prepare`): always present, answering from resolve.
    pub async fn prepare(
        &self,
        id: &str,
    ) -> Result<Arc<dyn AppConnector>, String> {
        Ok(self.wrap(id))
    }

    /// The same wrapper, synchronously, for registry
    /// wiring at process start.
    pub fn wrap(&self, id: &str) -> Arc<dyn AppConnector> {
        Arc::new(ConfiguredConnector {
            id: id.to_string(),
            settings: self.clone(),
            prepared: None,
        })
    }
}

/// The queue-facing wrapper (TS
/// `ConfiguredIntegrationProvider`): reads answer empty
/// when unconfigured; work answers NOT_SET_UP.
pub struct ConfiguredConnector {
    id: String,
    settings: IntegrationProviderSettings,
    prepared: Option<Arc<dyn AppConnector>>,
}

impl ConfiguredConnector {
    async fn resolve(&self) -> Result<Option<Arc<dyn AppConnector>>, AppError> {
        match &self.prepared {
            Some(connector) => Ok(Some(connector.clone())),
            None => self
                .settings
                .resolve(&self.id)
                .await
                .map_err(AppError::Unavailable),
        }
    }

    async fn required(&self) -> Result<Arc<dyn AppConnector>, AppError> {
        self.resolve()
            .await?
            .ok_or_else(|| AppError::Unavailable(NOT_SET_UP.to_string()))
    }
}

#[async_trait::async_trait]
impl AppConnector for ConfiguredConnector {
    fn connector_id(&self) -> &str {
        &self.id
    }

    fn traits(&self) -> super::provider::ConnectorTraits {
        // Callers branch on the prepared connector's parts
        // only through resolve(); the wrapper itself
        // exposes the full managed surface (TS binds the
        // prepared provider's optional parts).
        match &self.prepared {
            Some(connector) => connector.traits(),
            None => super::provider::ConnectorTraits {
                catalog: true,
                begin: true,
                discover: true,
                app_tools: true,
                execute: true,
                identity: true,
                revoke: true,
                ..Default::default()
            },
        }
    }

    async fn prepare_for_transaction(
        &self,
        pool: &PgPool,
    ) -> Result<Option<PreparedConnector>, AppError> {
        let _ = pool;
        let prepared = self
            .settings
            .prepare_inner(&self.id)
            .await
            .map_err(AppError::Unavailable)?;
        let reference = prepared.reference.clone();
        let pool = self.settings.inner.pool.clone();
        let id = self.id.clone();
        let connector: Arc<dyn AppConnector> = Arc::new(ConfiguredConnector {
            id: self.id.clone(),
            settings: self.settings.clone(),
            prepared: prepared.provider.clone(),
        });
        let recheck: super::provider::PreparedRecheck = Arc::new(move |conn| {
            let reference = reference.clone();
            let id = id.clone();
            let pool = pool.clone();
            Box::pin(async move {
                let _ = &pool;
                let current: Option<String> = sqlx::query_scalar(
                    "SELECT ciphertext FROM integration_provider_configs WHERE id = $1",
                )
                .bind(&id)
                .fetch_optional(&mut *conn)
                .await
                .ok()
                .flatten();
                current == reference
            })
        });
        Ok(Some(PreparedConnector {
            connector,
            recheck,
        }))
    }

    async fn catalog(&self, context: &AppContext) -> Result<Vec<CatalogItem>, AppError> {
        match self.resolve().await? {
            Some(connector) => connector.catalog(context).await,
            None => Ok(Vec::new()),
        }
    }

    async fn list_app_tools(
        &self,
        context: &AppContext,
        account_slug: &str,
    ) -> Result<Vec<ToolSpec>, AppError> {
        match self.resolve().await? {
            Some(connector) => {
                if connector.traits().app_tools {
                    connector.list_app_tools(context, account_slug).await
                } else {
                    connector.discover_tools(context).await
                }
            }
            None => Ok(Vec::new()),
        }
    }

    async fn discover_tools(&self, context: &AppContext) -> Result<Vec<ToolSpec>, AppError> {
        match self.resolve().await? {
            Some(connector) => connector.discover_tools(context).await,
            None => Ok(Vec::new()),
        }
    }

    async fn resolve_call(
        &self,
        context: &AppContext,
        call: &ConnectorCallSpec,
    ) -> Result<Option<(ConnectorCallSpec, ToolSpec)>, AppError> {
        let provider = if call.route.is_some() {
            Some(self.required().await?)
        } else {
            self.resolve().await?
        };
        match provider {
            Some(connector) => connector.resolve_call(context, call).await,
            None => Ok(None),
        }
    }

    async fn execute(
        &self,
        context: &AppContext,
        call: &ConnectorCallSpec,
    ) -> Result<ConnectorStream, AppError> {
        self.required().await?.execute(context, call).await
    }

    async fn connected_external_ids(&self, context: &AppContext) -> Result<Vec<String>, AppError> {
        match self.resolve().await? {
            Some(connector) => connector.connected_external_ids(context).await,
            None => Ok(Vec::new()),
        }
    }

    async fn connected_refs(&self, context: &AppContext) -> Result<Vec<AccountRef>, AppError> {
        match self.resolve().await? {
            Some(connector) => connector.connected_refs(context).await,
            None => Ok(Vec::new()),
        }
    }

    async fn reconnect_refs(
        &self,
        context: &AppContext,
        refs: &[AccountRef],
    ) -> Result<Vec<AccountRef>, AppError> {
        match self.resolve().await? {
            Some(connector) => connector.reconnect_refs(context, refs).await,
            None => Ok(Vec::new()),
        }
    }

    async fn needs_reconnect(
        &self,
        context: &AppContext,
        account: &ConnectedAccount,
    ) -> Result<bool, AppError> {
        match self.resolve().await? {
            Some(connector) => connector.needs_reconnect(context, account).await,
            None => Ok(false),
        }
    }

    async fn connection_ready(
        &self,
        context: &AppContext,
        account: &ConnectedAccount,
    ) -> Result<bool, AppError> {
        self.required().await?.connection_ready(context, account).await
    }

    async fn begin(
        &self,
        context: &AppContext,
        request: &BeginRequest,
    ) -> Result<BeginOutcome, AppError> {
        self.required().await?.begin(context, request).await
    }

    async fn complete(&self, context: &AppContext, account: &ConnectedAccount) -> Result<(), AppError> {
        self.required().await?.complete(context, account).await
    }

    async fn revoke(&self, context: &AppContext, account: &ConnectedAccount) -> Result<(), AppError> {
        self.required().await?.revoke(context, account).await
    }

    async fn resolve_account_id(
        &self,
        context: &AppContext,
        call: &ConnectorCallSpec,
    ) -> Result<Option<String>, AppError> {
        match self.resolve().await? {
            Some(connector) => connector.resolve_account_id(context, call).await,
            None => Ok(None),
        }
    }

    async fn accounts_before_sign_in(
        &self,
        context: &AppContext,
    ) -> Result<Option<Vec<ConnectedAccount>>, AppError> {
        match &self.prepared {
            Some(connector) => connector.accounts_before_sign_in(context).await,
            None => Ok(None),
        }
    }

    async fn account_identity(
        &self,
        context: &AppContext,
        account: &ConnectedAccount,
    ) -> Result<Option<AccountIdentity>, AppError> {
        match &self.prepared {
            Some(connector) => connector.account_identity(context, account).await,
            None => match self.resolve().await? {
                Some(connector) => connector.account_identity(context, account).await,
                None => Ok(None),
            },
        }
    }

    async fn cancel_authorization(
        &self,
        context: &AppContext,
        account: &ConnectedAccount,
    ) -> Result<(), AppError> {
        match &self.prepared {
            Some(connector) => connector.cancel_authorization(context, account).await,
            None => Ok(()),
        }
    }

    async fn revoke_unreferenced(&self, context: &AppContext) -> Result<(), AppError> {
        match &self.prepared {
            Some(connector) => connector.revoke_unreferenced(context).await,
            None => Ok(()),
        }
    }

    fn legacy_sign_in_lifetime_ms(&self) -> Option<u64> {
        match &self.prepared {
            Some(connector) => connector.legacy_sign_in_lifetime_ms(),
            None => None,
        }
    }

    async fn revoke_ref(
        &self,
        context: &AppContext,
        provider: &str,
        reference: &str,
    ) -> Result<(), AppError> {
        match &self.prepared {
            Some(connector) => connector.revoke_ref(context, provider, reference).await,
            None => self
                .required()
                .await?
                .revoke_ref(context, provider, reference)
                .await,
        }
    }

    async fn cancel_authorization_ref(
        &self,
        context: &AppContext,
        provider: &str,
        reference: &str,
    ) -> Result<(), AppError> {
        match &self.prepared {
            Some(connector) => {
                connector
                    .cancel_authorization_ref(context, provider, reference)
                    .await
            }
            None => Ok(()),
        }
    }

    async fn resolve_account_id_for_ref(
        &self,
        context: &AppContext,
        provider: &str,
        reference: &str,
    ) -> Result<Option<String>, AppError> {
        match &self.prepared {
            Some(connector) => {
                connector
                    .resolve_account_id_for_ref(context, provider, reference)
                    .await
            }
            None => match self.resolve().await? {
                Some(connector) => {
                    connector
                        .resolve_account_id_for_ref(context, provider, reference)
                        .await
                }
                None => Ok(None),
            },
        }
    }

    async fn revoke_unreferenced_for(
        &self,
        context: &AppContext,
        provider: &str,
        keep_ids: &[String],
    ) -> Result<(), AppError> {
        match &self.prepared {
            Some(connector) => {
                connector
                    .revoke_unreferenced_for(context, provider, keep_ids)
                    .await
            }
            None => Ok(()),
        }
    }

    async fn list_account_ids_before_sign_in(
        &self,
        context: &AppContext,
        provider: &str,
    ) -> Result<Option<Vec<String>>, AppError> {
        match &self.prepared {
            Some(connector) => {
                connector
                    .list_account_ids_before_sign_in(context, provider)
                    .await
            }
            None => match self.resolve().await? {
                Some(connector) => {
                    connector
                        .list_account_ids_before_sign_in(context, provider)
                        .await
                }
                None => Ok(None),
            },
        }
    }

    async fn begin_sign_in(
        &self,
        context: &AppContext,
        provider: &str,
        redirect_url: &str,
    ) -> Result<super::provider::BeginSignInResult, AppError> {
        match &self.prepared {
            Some(connector) => {
                connector.begin_sign_in(context, provider, redirect_url).await
            }
            None => {
                self.required()
                    .await?
                    .begin_sign_in(context, provider, redirect_url)
                    .await
            }
        }
    }

    async fn complete_sign_in(
        &self,
        context: &AppContext,
        provider: &str,
        state: &str,
        code: Option<&str>,
    ) -> Result<(), AppError> {
        match &self.prepared {
            Some(connector) => {
                connector.complete_sign_in(context, provider, state, code).await
            }
            None => {
                self.required()
                    .await?
                    .complete_sign_in(context, provider, state, code)
                    .await
            }
        }
    }

    async fn resolve_account_id_excluding(
        &self,
        context: &AppContext,
        provider: &str,
        reference: Option<&str>,
        exclude_ids: &[String],
    ) -> Result<Option<String>, AppError> {
        match &self.prepared {
            Some(connector) => {
                connector
                    .resolve_account_id_excluding(context, provider, reference, exclude_ids)
                    .await
            }
            None => match self.resolve().await? {
                Some(connector) => {
                    connector
                        .resolve_account_id_excluding(context, provider, reference, exclude_ids)
                        .await
                }
                None => Ok(None),
            },
        }
    }

    async fn prepare_account_identity_lookup(
        &self,
        context: &AppContext,
        provider: &str,
    ) -> Result<Option<super::provider::AccountIdentityLookup>, AppError> {
        match &self.prepared {
            Some(connector) => {
                connector.prepare_account_identity_lookup(context, provider).await
            }
            None => match self.resolve().await? {
                Some(connector) => {
                    connector.prepare_account_identity_lookup(context, provider).await
                }
                None => Ok(None),
            },
        }
    }

    async fn connected_account_identity(
        &self,
        context: &AppContext,
        provider: &str,
        reference: &str,
    ) -> Result<Option<String>, AppError> {
        match &self.prepared {
            Some(connector) => {
                connector
                    .connected_account_identity(context, provider, reference)
                    .await
            }
            None => match self.resolve().await? {
                Some(connector) => {
                    connector
                        .connected_account_identity(context, provider, reference)
                        .await
                }
                None => Ok(None),
            },
        }
    }

    async fn list_connected_refs(
        &self,
        context: &AppContext,
    ) -> Result<Option<Vec<String>>, AppError> {
        match &self.prepared {
            Some(connector) => connector.list_connected_refs(context).await,
            None => match self.resolve().await? {
                Some(connector) => connector.list_connected_refs(context).await,
                None => Ok(None),
            },
        }
    }

    async fn list_reconnect_refs(
        &self,
        context: &AppContext,
    ) -> Result<Vec<String>, AppError> {
        match &self.prepared {
            Some(connector) => connector.list_reconnect_refs(context).await,
            None => match self.resolve().await? {
                Some(connector) => connector.list_reconnect_refs(context).await,
                None => Ok(Vec::new()),
            },
        }
    }

    async fn warm_directory(&self, context: &AppContext) -> Result<(), AppError> {
        match self.resolve().await? {
            Some(connector) => connector.warm_directory(context).await,
            None => Ok(()),
        }
    }

    async fn end_run(&self, context: &AppContext) -> Result<(), AppError> {
        match &self.prepared {
            Some(connector) => connector.end_run(context).await,
            None => Ok(()),
        }
    }
}

/// Prepare any connector for one transaction (TS
/// `prepareManagedConnectorForTransaction`): a configured
/// connector rechecks its row; any other connector is
/// itself with no recheck.
pub async fn prepare_managed_for_transaction(
    connector: &Arc<dyn AppConnector>,
    pool: &PgPool,
) -> Result<PreparedConnector, AppError> {
    match connector.prepare_for_transaction(pool).await? {
        Some(prepared) => Ok(prepared),
        None => Ok(PreparedConnector {
            connector: connector.clone(),
            recheck: Arc::new(|_conn| Box::pin(async { true })),
        }),
    }
}
