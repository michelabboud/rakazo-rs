//! The Composio connector (CON-20): catalog, sign-in
//! begin, account resolution, removal, cancellation, and
//! identity. Tools and execution are CON-21; calendars
//! are CON-25. Every provider message is redacted before
//! it leaves (E4).

pub mod accounts;
pub mod calendar;
pub mod calendar_google;
pub mod calendar_outlook;
pub mod client;
pub mod directory;
pub mod errors;
pub mod sessions;
pub mod windows_zones;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::apps::provider::{
    AccountIdentityLookup, AppConnector, AppContext, AppError, BeginSignInResult, CatalogItem,
    ConnectedAccount, ConnectorTraits,
};

use self::accounts::RevokeFailure;
use self::client::{ComposioClient, DEFAULT_BASE_URL};
use self::directory::{DirectoryCache, DIRECTORY_TTL};
use self::errors::ApiError;
use self::sessions::SessionCache;

/// The connector built from saved credentials
/// (`{provider: "composio", apiKey}`) by the settings
/// factory.
pub fn build_connector(credentials: &Value) -> Result<Arc<dyn AppConnector>, String> {
    let api_key = credentials
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(Arc::new(ComposioConnector::new(api_key, None)))
}

/// The environment fallback connector (TS assembly builds
/// it from `COMPOSIO_API_KEY`).
pub fn env_connector(api_key: String) -> Arc<dyn AppConnector> {
    Arc::new(ComposioConnector::new(Some(api_key), None))
}

pub struct ComposioConnector {
    client: ComposioClient,
    sessions: Arc<SessionCache>,
    directory: DirectoryCache,
}

impl ComposioConnector {
    pub fn new(api_key: Option<String>, base_url: Option<&str>) -> Self {
        Self::with_directory_ttl(api_key, base_url, DIRECTORY_TTL)
    }

    pub fn with_directory_ttl(
        api_key: Option<String>,
        base_url: Option<&str>,
        ttl: Duration,
    ) -> Self {
        let client = ComposioClient::new(api_key, base_url.unwrap_or(DEFAULT_BASE_URL));
        let sessions = Arc::new(SessionCache::new(client.clone()));
        let directory = DirectoryCache::new(client.clone(), sessions.clone(), ttl);
        Self {
            client,
            sessions,
            directory,
        }
    }

    /// The connected-calendars provider over the same
    /// client (TS `connector.calendarProvider`, CON-25).
    pub fn calendar_provider(&self) -> calendar::ComposioCalendars {
        calendar::ComposioCalendars::new(self.client.clone())
    }

    fn owner(context: &AppContext) -> String {
        accounts::owner_id(&context.user_id, context.organization_id.as_deref())
    }

    fn account_owner(context: &AppContext, account: &ConnectedAccount) -> String {
        match &account.organization_id {
            Some(org) => format!("organization:{org}"),
            None => Self::owner(context),
        }
    }

    async fn begin_with_link(
        &self,
        context: &AppContext,
        provider: &str,
        redirect_url: &str,
    ) -> Result<BeginSignInResult, AppError> {
        let owner = Self::owner(context);
        let session_id = self
            .sessions
            .session_for(&owner, &context.signal, context.deadline)
            .await
            .map_err(api_unavailable)?;
        let path = format!("/api/v3.1/tool_router/session/{session_id}/link");
        let body = json!({ "toolkit": provider, "callback_url": redirect_url });
        let answer = match self
            .client
            .request(
                reqwest::Method::POST,
                &path,
                &[],
                Some(&body),
                false,
                &context.signal,
                context.deadline,
            )
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                if errors::is_no_auth_toolkit(&error) {
                    return Ok(BeginSignInResult {
                        state: provider.to_string(),
                        authorization_url: None,
                        expires_at: None,
                        requires_completion: false,
                    });
                }
                if errors::is_no_managed_auth(&error) {
                    return Err(AppError::AuthUnavailable);
                }
                return Err(api_unavailable(error));
            }
        };
        let request_id = answer
            .get("connected_account_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let redirect = answer
            .get("redirect_url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(str::to_string);
        match redirect {
            Some(url) => {
                let state = request_id.ok_or_else(|| {
                    AppError::Unavailable(
                        "Authorization has no connection request ID.".to_string(),
                    )
                })?;
                Ok(BeginSignInResult {
                    state,
                    authorization_url: Some(url),
                    expires_at: None,
                    requires_completion: false,
                })
            }
            None => {
                let waited = match &request_id {
                    Some(id) => accounts::wait_for_connection(
                        &self.client,
                        id,
                        &context.signal,
                        context.deadline,
                    )
                    .await
                    .ok()
                    .flatten(),
                    None => None,
                };
                let state = waited
                    .clone()
                    .or_else(|| request_id.clone())
                    .unwrap_or_else(|| provider.to_string());
                let requires_completion = accounts::slug_key(provider) == "gmail"
                    || (context.organization_id.is_some()
                        && (waited.is_some() || request_id.is_some()));
                // The waited account id is the state when it
                // differs from the request id (B2 order).
                let state = waited.unwrap_or(state);
                Ok(BeginSignInResult {
                    state,
                    authorization_url: None,
                    expires_at: None,
                    requires_completion,
                })
            }
        }
    }
}

fn api_unavailable(error: ApiError) -> AppError {
    AppError::Unavailable(errors::redact_text(&error.message))
}

fn api_directory(error: ApiError) -> AppError {
    AppError::DirectoryUnavailable(errors::redact_text(&error.message))
}

#[async_trait::async_trait]
impl AppConnector for ComposioConnector {
    fn connector_id(&self) -> &str {
        "composio"
    }

    fn traits(&self) -> ConnectorTraits {
        // B8: resolves accounts, identifies accounts,
        // cancels authorizations. No before-sign-in list,
        // no unreferenced removal. Tools land in CON-21.
        ConnectorTraits {
            catalog: true,
            begin: true,
            identity: true,
            revoke: true,
            resolve_account: true,
            cancel_authorization: true,
            ..Default::default()
        }
    }

    async fn catalog(&self, context: &AppContext) -> Result<Vec<CatalogItem>, AppError> {
        let owner = Self::owner(context);
        let (directory, toolkits) = tokio::join!(
            self.directory.get(&context.signal, context.deadline),
            accounts::connected_toolkits(
                &self.client,
                &self.sessions,
                &owner,
                &context.signal,
                context.deadline,
            ),
        );
        let directory = directory.map_err(api_directory)?;
        let toolkits = toolkits.map_err(api_directory)?;
        let connected: std::collections::HashSet<String> = toolkits
            .iter()
            .filter(|toolkit| toolkit.connected_active || toolkit.no_auth)
            .map(|toolkit| accounts::slug_key(&toolkit.slug))
            .collect();
        let with_account: std::collections::HashSet<String> = toolkits
            .iter()
            .map(|toolkit| accounts::slug_key(&toolkit.slug))
            .collect();
        Ok(directory
            .into_iter()
            .filter(|entry| {
                let key = accounts::slug_key(&entry.slug);
                !(entry.needs_sign_in_setup
                    && !connected.contains(&key)
                    && !with_account.contains(&key))
            })
            .map(|entry| CatalogItem {
                connector_id: "composio".to_string(),
                connected: connected.contains(&accounts::slug_key(&entry.slug)),
                no_auth: entry.no_auth,
                slug: entry.slug,
                name: entry.name,
                description: entry.description,
                logo: entry.logo,
                chat_app: None,
            })
            .collect())
    }

    async fn connected_external_ids(&self, context: &AppContext) -> Result<Vec<String>, AppError> {
        let owner = Self::owner(context);
        let toolkits = accounts::connected_toolkits(
            &self.client,
            &self.sessions,
            &owner,
            &context.signal,
            context.deadline,
        )
        .await
        .map_err(api_unavailable)?;
        Ok(toolkits
            .iter()
            .filter(|toolkit| toolkit.connected_active || toolkit.no_auth)
            .map(|toolkit| toolkit.slug.clone())
            .collect())
    }

    async fn connection_ready(
        &self,
        context: &AppContext,
        account: &ConnectedAccount,
    ) -> Result<bool, AppError> {
        let owner = Self::account_owner(context, account);
        accounts::connection_ready(
            &self.client,
            &self.sessions,
            &owner,
            &account.external_id,
            &context.signal,
            context.deadline,
        )
        .await
        .map_err(api_unavailable)
    }

    async fn begin_sign_in(
        &self,
        context: &AppContext,
        provider: &str,
        redirect_url: &str,
    ) -> Result<BeginSignInResult, AppError> {
        self.begin_with_link(context, provider, redirect_url).await
    }

    async fn resolve_account_id_excluding(
        &self,
        context: &AppContext,
        provider: &str,
        reference: Option<&str>,
        exclude_ids: &[String],
    ) -> Result<Option<String>, AppError> {
        let owner = Self::owner(context);
        accounts::resolve_connected_account(
            &self.client,
            &self.sessions,
            &owner,
            provider,
            reference,
            exclude_ids,
            &context.signal,
            context.deadline,
        )
        .await
        .map_err(api_unavailable)
    }

    async fn resolve_account_id_for_ref(
        &self,
        context: &AppContext,
        provider: &str,
        reference: &str,
    ) -> Result<Option<String>, AppError> {
        self.resolve_account_id_excluding(context, provider, Some(reference), &[])
            .await
    }

    async fn prepare_account_identity_lookup(
        &self,
        context: &AppContext,
        provider: &str,
    ) -> Result<Option<AccountIdentityLookup>, AppError> {
        if accounts::slug_key(provider) != "gmail" {
            return Ok(None);
        }
        let owner = Self::owner(context);
        let refs = accounts::account_ids(
            &self.client,
            &owner,
            &[provider.to_string()],
            &["ACTIVE"],
            &context.signal,
            context.deadline,
        )
        .await
        .map_err(|error| {
            if context.signal.is_cancelled() {
                AppError::Unavailable("cancelled".to_string())
            } else {
                api_unavailable(error)
            }
        })?;
        let active: std::collections::HashSet<String> = refs.into_iter().collect();
        let client = self.client.clone();
        let signal = context.signal.clone();
        let deadline = context.deadline;
        Ok(Some(Arc::new(move |reference: String| {
            let client = client.clone();
            let signal = signal.clone();
            let active = active.clone();
            Box::pin(async move {
                if !active.contains(&reference) {
                    return Ok(None);
                }
                accounts::account_identity(&client, &reference, &signal, deadline)
                    .await
                    .map_err(api_unavailable)
            })
        })))
    }

    async fn connected_account_identity(
        &self,
        context: &AppContext,
        provider: &str,
        reference: &str,
    ) -> Result<Option<String>, AppError> {
        if accounts::slug_key(provider) != "gmail" {
            return Ok(None);
        }
        let owner = Self::owner(context);
        let refs = accounts::account_ids(
            &self.client,
            &owner,
            &[provider.to_string()],
            &["ACTIVE"],
            &context.signal,
            context.deadline,
        )
        .await
        .map_err(|error| {
            if context.signal.is_cancelled() {
                AppError::Unavailable("cancelled".to_string())
            } else {
                api_unavailable(error)
            }
        })?;
        if !refs.iter().any(|id| id == reference) {
            return Ok(None);
        }
        accounts::account_identity(
            &self.client,
            reference,
            &context.signal,
            context.deadline,
        )
        .await
        .map_err(api_unavailable)
    }

    async fn revoke_ref(
        &self,
        context: &AppContext,
        _provider: &str,
        reference: &str,
    ) -> Result<(), AppError> {
        let owner = Self::owner(context);
        match accounts::revoke_ref(
            &self.client,
            &self.sessions,
            &owner,
            reference,
            &context.signal,
            context.deadline,
        )
        .await
        {
            Ok(()) => Ok(()),
            Err(RevokeFailure::BeforeDelete(message)) => Err(AppError::BeforeDelete(message)),
            Err(RevokeFailure::Uncertain(message)) => Err(AppError::Uncertain(message)),
            Err(RevokeFailure::Plain(message)) => Err(AppError::Unavailable(message)),
        }
    }

    async fn revoke(
        &self,
        context: &AppContext,
        account: &ConnectedAccount,
    ) -> Result<(), AppError> {
        let reference = account
            .provider_ref
            .as_deref()
            .unwrap_or(&account.external_id);
        self.revoke_ref(context, &account.external_id, reference).await
    }

    async fn cancel_authorization_ref(
        &self,
        context: &AppContext,
        _provider: &str,
        reference: &str,
    ) -> Result<(), AppError> {
        accounts::cancel_authorization(
            &self.client,
            reference,
            &context.signal,
            context.deadline,
        )
        .await
        .map_err(api_unavailable)
    }

    async fn cancel_authorization(
        &self,
        context: &AppContext,
        account: &ConnectedAccount,
    ) -> Result<(), AppError> {
        let reference = account
            .provider_ref
            .as_deref()
            .unwrap_or(&account.external_id);
        self.cancel_authorization_ref(context, &account.external_id, reference)
            .await
    }

    async fn list_connected_refs(
        &self,
        context: &AppContext,
    ) -> Result<Option<Vec<String>>, AppError> {
        let owner = Self::owner(context);
        accounts::account_ids(
            &self.client,
            &owner,
            &[],
            &["ACTIVE"],
            &context.signal,
            context.deadline,
        )
        .await
        .map(Some)
        .map_err(api_unavailable)
    }

    async fn list_reconnect_refs(&self, context: &AppContext) -> Result<Vec<String>, AppError> {
        let owner = Self::owner(context);
        accounts::account_ids(
            &self.client,
            &owner,
            &[],
            &accounts::RECONNECT_STATUSES,
            &context.signal,
            context.deadline,
        )
        .await
        .map_err(api_unavailable)
    }

    async fn warm_directory(&self, context: &AppContext) -> Result<(), AppError> {
        self.directory
            .get(&context.signal, context.deadline)
            .await
            .map(|_| ())
            .map_err(api_directory)
    }
}
