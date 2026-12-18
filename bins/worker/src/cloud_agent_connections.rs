//! A person's own cloud-agent environments
//! (TOOL-26): the `UserCloudAgents` seam over
//! Postgres — MCP servers the person connected
//! over OAuth, usable in the space, speaking the
//! T3 Code protocol. New work needs a grant that
//! may still start work; existing agents keep
//! their key across reconnects and end expired
//! when the server is gone. TS source:
//! `t3code-connections.ts` over the MCP OAuth
//! broker's stored grants (`mcp-oauth.ts`).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

use rakazo_adapters::cloud_agents::mcp_transport::{McpTransport, SafeHttpMcpTransport};
use rakazo_adapters::cloud_agents::t3code::{McpTokenSource, T3CodeCloudAgentProvider};

use crate::cloud_agent_grants::{SKEW_MS, StoredGrant, now_ms, oauth_of};
use rakazo_adapters::cloud_agents::t3code_protocol::{matches_protocol, protocol_tools};
use rakazo_adapters::cloud_agents::{
    CloudAgentActor, CloudAgentConnection, CloudAgentError, CloudAgentInfo, CloudAgentProvider,
    CloudCallContext, LaunchRequest, RejectReason, ReplyRequest, Snapshot,
    USER_CLOUD_AGENT_KEY_PREFIX, UserCloudAgents,
};
use rakazo_adapters::types::AbortSignal;

const OPERATE_SCOPE: &str = "orchestration:operate";
const READ_SCOPE: &str = "orchestration:read";
const FINGERPRINT_TTL: Duration = Duration::from_secs(60);
const FINGERPRINT_CAP: usize = 256;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// One `mcp_servers` row the seam reads.
#[derive(Clone, Debug)]
pub(crate) struct ServerRow {
    pub(crate) id: String,
    pub(crate) endpoint: Option<String>,
    pub(crate) secret_id: Option<String>,
    pub(crate) all_bots: bool,
    pub(crate) revision: i32,
}

fn server_from(row: &sqlx::postgres::PgRow) -> ServerRow {
    ServerRow {
        id: row.get("id"),
        endpoint: row.get("endpoint"),
        secret_id: row.get("secretId"),
        all_bots: row.get("allBots"),
        revision: row.get("revision"),
    }
}


/// URL with one trailing slash removed after
/// normalization (TS `new URL(url).href`).
fn normalize_url(text: &str) -> String {
    match reqwest::Url::parse(text) {
        Ok(url) => url.to_string().strip_suffix('/').map(str::to_owned).unwrap_or_else(|| url.to_string()),
        Err(_) => text.to_owned(),
    }
}

fn same_url(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => normalize_url(a) == normalize_url(b),
        _ => false,
    }
}

fn origin_of(text: &str) -> Option<String> {
    let url = reqwest::Url::parse(text).ok()?;
    let mut origin = format!("{}://{}", url.scheme(), url.host_str()?);
    if let Some(port) = url.port() {
        origin.push_str(&format!(":{port}"));
    }
    Some(origin)
}

/// The wrapper that rechecks assignment permission
/// before a launch or follow-up (T24-23): status
/// and cancel stay unguarded, so cleanup remains.
struct AuthorizedProvider {
    inner: Arc<T3CodeCloudAgentProvider>,
    seam: Arc<PgUserCloudAgents>,
    server_id: String,
    actor_space: String,
    actor_user: String,
}

impl AuthorizedProvider {
    async fn authorize(&self, cx: &CloudCallContext) -> Result<(), CloudAgentError> {
        let allowed = cx.user_id == self.actor_user
            && cx.space_id == self.actor_space
            && !cx.bot_id.is_empty()
            && self
                .seam
                .authorized(&self.server_id, &self.actor_space, &self.actor_user, std::slice::from_ref(&cx.bot_id))
                .await;
        if allowed {
            Ok(())
        } else {
            Err(CloudAgentError::rejected(RejectReason::Expired))
        }
    }
}

#[async_trait]
impl CloudAgentProvider for AuthorizedProvider {
    fn describe(&self) -> CloudAgentInfo {
        self.inner.describe()
    }

    async fn launch(
        &self,
        request: &LaunchRequest,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        self.authorize(cx).await?;
        self.inner.launch(request, cx).await
    }

    async fn get(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        self.inner.get(id, run, cx).await
    }

    async fn reply(
        &self,
        id: &str,
        request: &ReplyRequest,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        self.authorize(cx).await?;
        self.inner.reply(id, request, cx).await
    }

    async fn cancel(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        self.inner.cancel(id, run, cx).await
    }
}

/// The Postgres `UserCloudAgents` (TOOL-26).
pub struct PgUserCloudAgents {
    pool: PgPool,
    store: Arc<rakazo_db::secrets::SecretStore>,
    transport: Arc<dyn McpTransport>,
    fingerprints: Arc<tokio::sync::Mutex<BTreeMap<String, Fingerprint>>>,
}

struct Fingerprint {
    at: Instant,
    cell: Arc<tokio::sync::OnceCell<bool>>,
}

impl PgUserCloudAgents {
    pub fn new(pool: PgPool, store: Arc<rakazo_db::secrets::SecretStore>) -> Self {
        Self::with_parts(pool, store, Arc::new(SafeHttpMcpTransport::new()))
    }

    pub fn with_parts(
        pool: PgPool,
        store: Arc<rakazo_db::secrets::SecretStore>,
        transport: Arc<dyn McpTransport>,
    ) -> Self {
        Self {
            pool,
            store,
            transport,
            fingerprints: Arc::new(tokio::sync::Mutex::new(BTreeMap::new())),
        }
    }

    /// The usable-server scope for one actor: the
    /// SQL fragment plus its binds, in order.
    async fn usable_scope(
        &self,
        conn: &mut sqlx::PgConnection,
        actor: &CloudAgentActor,
    ) -> Result<(String, Vec<String>, Option<String>, Option<Vec<String>>), Storage> {
        let org = rakazo_db::space_policy::sharing_organization_id(
            conn,
            &actor.space_id,
            &actor.user_id,
        )
        .await
        .map_err(|error| Storage::Message(error.to_string()))?;
        let allowance = rakazo_db::space_policy::tool_allowance(conn, &actor.space_id)
            .await
            .map_err(|error| Storage::Message(error.to_string()))?;
        Ok((
            r#"("endpoint" IS NOT NULL AND enabled AND (
                ("userId" = $2 AND ("spaceId" = $1 OR "allSpaces"
                    OR EXISTS (SELECT 1 FROM mcp_server_spaces s
                               WHERE s."serverId" = mcp_servers.id AND s."spaceId" = $1))
                OR ($3::text IS NOT NULL AND "organizationId" = $3)
            ) AND ($4::text[] IS NULL OR id = ANY($4))))"#
                .to_owned(),
            vec![actor.space_id.clone(), actor.user_id.clone()],
            org,
            allowance.mcp_ids,
        ))
    }

    async fn candidates(
        &self,
        actor: &CloudAgentActor,
    ) -> Result<Vec<ServerRow>, Storage> {
        let mut conn = self.pool.acquire().await.map_err(Storage::Sqlx)?;
        let (fragment, _binds, org, allowed) = self.usable_scope(&mut conn, actor).await?;
        let bot_clause = if actor.bot_ids.is_some() {
            r#" AND ("allBots" OR EXISTS (SELECT 1 FROM bot_mcp_servers a
                    WHERE a."serverId" = mcp_servers.id AND a."spaceId" = $1
                      AND a."botId" = ANY($5::text[])))"#
        } else {
            ""
        };
        let sql = sqlx::AssertSqlSafe(format!(
            r#"SELECT id, endpoint, "secretId", "allBots", revision FROM mcp_servers
                WHERE "secretId" IS NOT NULL AND {fragment}{bot_clause}
                ORDER BY "createdAt" ASC, id ASC"#
        ));
        let mut query = sqlx::query(sql)
            .bind(&actor.space_id)
            .bind(&actor.user_id)
            .bind(org)
            .bind(allowed);
        if let Some(bot_ids) = &actor.bot_ids {
            query = query.bind(bot_ids);
        }
        let rows = query.fetch_all(&mut *conn).await.map_err(Storage::Sqlx)?;
        Ok(rows.iter().map(server_from).collect())
    }

    async fn server_by_id(
        &self,
        id: &str,
        actor: &CloudAgentActor,
    ) -> Result<Option<ServerRow>, Storage> {
        let mut conn = self.pool.acquire().await.map_err(Storage::Sqlx)?;
        let (fragment, _binds, org, allowed) = self.usable_scope(&mut conn, actor).await?;
        let sql = sqlx::AssertSqlSafe(format!(
            r#"SELECT id, endpoint, "secretId", "allBots", revision FROM mcp_servers
                WHERE id = $5 AND {fragment}"#
        ));
        let row = sqlx::query(sql)
            .bind(&actor.space_id)
            .bind(&actor.user_id)
            .bind(org)
            .bind(allowed)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(Storage::Sqlx)?;
        Ok(row.as_ref().map(server_from))
    }

    /// Whether every named bot may use the whole
    /// protocol on this server (T24-23).
    async fn authorized(
        &self,
        server_id: &str,
        space_id: &str,
        user_id: &str,
        bot_ids: &[String],
    ) -> bool {
        if bot_ids.is_empty() {
            return false;
        }
        let actor = CloudAgentActor {
            space_id: space_id.to_owned(),
            user_id: user_id.to_owned(),
            bot_ids: None,
        };
        let Ok(server) = self.server_by_id(server_id, &actor).await else {
            return false;
        };
        let Some(server) = server else {
            return false;
        };
        let assignments = match sqlx::query(
            r#"SELECT "botId", "allowAllTools", "allowedTools" FROM bot_mcp_servers
                WHERE "serverId" = $1 AND "userId" = $2 AND "spaceId" = $3 AND "botId" = ANY($4)"#,
        )
        .bind(server_id)
        .bind(user_id)
        .bind(space_id)
        .bind(bot_ids)
        .fetch_all(&self.pool)
        .await
        {
            Ok(rows) => rows,
            Err(_) => return false,
        };
        let protocol = protocol_tools();
        bot_ids.iter().all(|bot_id| {
            let assignment = assignments
                .iter()
                .find(|row| row.get::<String, _>("botId") == *bot_id);
            match assignment {
                None => server.all_bots,
                Some(row) => {
                    row.get::<bool, _>("allowAllTools")
                        || protocol.iter().all(|tool| {
                            row.get::<Value, _>("allowedTools")
                                .as_array()
                                .is_some_and(|list| {
                                    list.iter().any(|item| item.as_str() == Some(tool))
                                })
                        })
                }
            }
        })
    }

    async fn load_grant(
        &self,
        server: &ServerRow,
        actor: &CloudAgentActor,
    ) -> Result<Option<Arc<StoredGrant>>, Storage> {
        let Some(secret_id) = &server.secret_id else {
            return Ok(None);
        };
        let mut conn = self.pool.acquire().await.map_err(Storage::Sqlx)?;
        let org = rakazo_db::space_policy::sharing_organization_id(
            &mut conn,
            &actor.space_id,
            &actor.user_id,
        )
        .await
        .map_err(|error| Storage::Message(error.to_string()))?;
        let row = sqlx::query(
            r#"SELECT ciphertext FROM secrets
                WHERE id = $1
                  AND (("userId" = $2 AND ("spaceId" = $3 OR "spaceId" IS NULL))
                       OR ($4::text IS NOT NULL AND "organizationId" = $4))"#,
        )
        .bind(secret_id)
        .bind(&actor.user_id)
        .bind(&actor.space_id)
        .bind(org)
        .fetch_optional(&mut *conn)
        .await
        .map_err(Storage::Sqlx)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let ciphertext: String = row.get("ciphertext");
        drop(conn);
        let opened = self
            .store
            .load(&ciphertext, secret_id)
            .await
            .map_err(|error| Storage::Message(error.to_string()))?;
        let material: Value =
            serde_json::from_str(opened.as_str()).map_err(|error| Storage::Message(error.to_string()))?;
        if oauth_of(&material).is_none() {
            return Ok(None);
        }
        Ok(Some(Arc::new(StoredGrant::new(
            self.pool.clone(),
            self.store.clone(),
            server.clone(),
            actor.space_id.clone(),
            actor.user_id.clone(),
            material,
        ))))
    }

    async fn fingerprint(&self, server: &ServerRow, token: &str) -> bool {
        let key_input = json!([
            server.id,
            server.revision,
            server.endpoint.clone().unwrap_or_default(),
            token,
        ])
        .to_string();
        let digest = Sha256::digest(key_input.as_bytes());
        let key: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let cell = {
            let mut cache = self.fingerprints.lock().await;
            if cache.len() >= FINGERPRINT_CAP
                && !cache.contains_key(&key)
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, entry)| entry.at)
                    .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
            cache
                .entry(key)
                .or_insert_with(|| Fingerprint {
                    at: Instant::now(),
                    cell: Arc::new(tokio::sync::OnceCell::new()),
                })
                .cell
                .clone()
        };
        if let Some(done) = cell.get() {
            return *done;
        }
        let endpoint = server.endpoint.clone().unwrap_or_default();
        let transport = self.transport.clone();
        let token_owned = token.to_owned();
        let probed = async move {
            match transport
                .list_tools(&endpoint, Some(&token_owned), PROBE_TIMEOUT, &AbortSignal::new())
                .await
            {
                Ok(tools) => {
                    let shaped: Vec<(String, Value)> = tools
                        .iter()
                        .map(|tool| {
                            (
                                tool.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(),
                                tool.get("inputSchema").cloned().unwrap_or(Value::Null),
                            )
                        })
                        .collect();
                    matches_protocol(&shaped)
                }
                Err(_) => false,
            }
        };
        // One probe per key: racing callers await
        // the same cell through their own futures.
        let _ = cell.set(probed.await);
        *cell.get().unwrap_or(&false)
    }

    async fn connect(
        self: &Arc<Self>,
        server: &ServerRow,
        actor: &CloudAgentActor,
        connected_only: bool,
    ) -> Result<Option<Arc<CloudAgentConnection>>, Storage> {
        let grant = match self.load_grant(server, actor).await? {
            Some(grant) => grant,
            None => return Ok(None),
        };
        let discovery = grant.discovery_state();
        let resource = discovery
            .as_ref()
            .and_then(|value| value.get("resourceMetadata"));
        let resource_url = resource
            .and_then(|value| value.get("resource"))
            .and_then(Value::as_str);
        if (connected_only || resource_url.is_some())
            && !same_url(resource_url, server.endpoint.as_deref())
        {
            return Ok(None);
        }
        let tokens = grant.tokens().await;
        let token = tokens.as_ref().map(|grant| grant.access_token.clone());
        if connected_only {
            let operates = tokens.as_ref().is_some_and(|grant| {
                grant
                    .scope
                    .as_deref()
                    .is_some_and(|scope| scope.split_whitespace().any(|part| part == OPERATE_SCOPE))
            });
            let expires = grant.access_token_expires_at();
            let lapsed = expires.is_some_and(|at| now_ms() >= at - SKEW_MS);
            if token.is_none() || !operates || lapsed {
                return Ok(None);
            }
            let endpoint = server.endpoint.clone().unwrap_or_default();
            let origin = origin_of(&endpoint);
            let mut issuers: Vec<String> = Vec::new();
            if let Some(value) = discovery
                .as_ref()
                .and_then(|value| value.get("authorizationServerUrl"))
                .and_then(Value::as_str)
            {
                issuers.push(value.to_owned());
            }
            if let Some(value) = discovery
                .as_ref()
                .and_then(|value| value.get("authorizationServerMetadata"))
                .and_then(|value| value.get("issuer"))
                .and_then(Value::as_str)
            {
                issuers.push(value.to_owned());
            }
            if let Some(list) = resource
                .and_then(|value| value.get("authorization_servers"))
                .and_then(Value::as_array)
            {
                for item in list.iter().filter_map(Value::as_str) {
                    issuers.push(item.to_owned());
                }
            }
            for issuer in &issuers {
                match origin_of(issuer) {
                    Some(issuer_origin) if Some(&issuer_origin) == origin.as_ref() => {}
                    _ => return Ok(None),
                }
            }
            if let Some(scopes) = resource
                .and_then(|value| value.get("scopes_supported"))
                .and_then(Value::as_array)
            {
                let supported: Vec<&str> = scopes.iter().filter_map(Value::as_str).collect();
                if ![READ_SCOPE, OPERATE_SCOPE].iter().all(|scope| supported.contains(scope)) {
                    return Ok(None);
                }
            }
            if !self.fingerprint(server, token.as_deref().unwrap_or_default()).await {
                return Ok(None);
            }
        }
        let weak: Arc<dyn McpTokenSource> = grant.clone();
        let hook_source = grant.clone();
        let hook: rakazo_adapters::cloud_agents::t3code::TokenRejectedHook =
            Arc::new(move || {
                let source = hook_source.clone();
                Box::pin(async move { source.replace_rejected_token().await.map_err(|_| ()) })
                    as Pin<Box<dyn Future<Output = Result<(), ()>> + Send>>
            });
        let inner = Arc::new(
            T3CodeCloudAgentProvider::new(
                server.endpoint.clone().unwrap_or_default(),
                None,
                self.transport.clone(),
            )
            .with_token_source(grant.clone())
            .with_token_rejected_hook(hook),
        );
        let _ = weak;
        let provider: Arc<dyn CloudAgentProvider> = Arc::new(AuthorizedProvider {
            inner,
            seam: self.clone(),
            server_id: server.id.clone(),
            actor_space: actor.space_id.clone(),
            actor_user: actor.user_id.clone(),
        });
        Ok(Some(Arc::new(CloudAgentConnection {
            provider,
            key: format!("{USER_CLOUD_AGENT_KEY_PREFIX}{}", server.id),
            base_url: server.endpoint.clone(),
            space_id: Some(actor.space_id.clone()),
        })))
    }

    async fn connections(
        self: &Arc<Self>,
        actor: &CloudAgentActor,
        first_only: bool,
    ) -> Vec<Arc<CloudAgentConnection>> {
        let servers = match self.candidates(actor).await {
            Ok(servers) => servers,
            Err(error) => {
                tracing::warn!(error = %error, "cloud agent candidate scan failed");
                return Vec::new();
            }
        };
        let mut found = Vec::new();
        for server in &servers {
            if let Some(bot_ids) = &actor.bot_ids
                && !self.authorized(&server.id, &actor.space_id, &actor.user_id, bot_ids).await
            {
                continue;
            }
            match self.connect(server, actor, true).await {
                Ok(Some(connection)) => found.push(connection),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(server_id = %server.id, error = %error, "cloud agent connection unreadable");
                }
            }
        }
        if first_only {
            found.truncate(1);
        }
        found
    }
}

enum Storage {
    Db(rakazo_db::error::DbError),
    Sqlx(sqlx::Error),
    Message(String),
}

impl std::fmt::Display for Storage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Storage::Db(error) => write!(formatter, "{error}"),
            Storage::Sqlx(error) => write!(formatter, "{error}"),
            Storage::Message(text) => write!(formatter, "{text}"),
        }
    }
}

#[async_trait]
impl UserCloudAgents for PgUserCloudAgents {
    async fn for_actor(
        &self,
        actor: &CloudAgentActor,
    ) -> Option<Arc<CloudAgentConnection>> {
        self.connections_arc(actor, true).await.into_iter().next()
    }

    async fn list_for_actor(
        &self,
        actor: &CloudAgentActor,
    ) -> Vec<Arc<CloudAgentConnection>> {
        self.connections_arc(actor, false).await
    }

    async fn for_key(
        &self,
        key: &str,
        actor: &CloudAgentActor,
    ) -> Option<Arc<CloudAgentConnection>> {
        let server_id = key.strip_prefix(USER_CLOUD_AGENT_KEY_PREFIX)?;
        if let Some(bot_ids) = &actor.bot_ids
            && !self.authorized(server_id, &actor.space_id, &actor.user_id, bot_ids).await
        {
            return None;
        }
        let server = self.server_by_id(server_id, actor).await.ok().flatten();
        match server {
            Some(server) => match self.connect_arc(&server, actor, false).await {
                Ok(Some(connection)) => Some(connection),
                Ok(None) => Some(Self::expired_connection(key, actor, &self.transport)),
                Err(error) => {
                    tracing::warn!(server_id, error = %error, "cloud agent connection unreadable");
                    None
                }
            },
            None => Some(Self::expired_connection(key, actor, &self.transport)),
        }
    }
}

impl PgUserCloudAgents {
    fn expired_connection(
        key: &str,
        actor: &CloudAgentActor,
        transport: &Arc<dyn McpTransport>,
    ) -> Arc<CloudAgentConnection> {
        Arc::new(CloudAgentConnection {
            provider: Arc::new(T3CodeCloudAgentProvider::new("", None, transport.clone())),
            key: key.to_owned(),
            base_url: None,
            space_id: Some(actor.space_id.clone()),
        })
    }

    /// `connections` through an Arc self (the
    /// provider wrapper holds one). Trait callers
    /// with only `&self` route here via a fresh
    /// shared shell over the same parts; the
    /// fingerprint cache is per shell then, which
    /// matches a per-process seam built once by
    /// the composition root.
    async fn connections_arc(
        &self,
        actor: &CloudAgentActor,
        first_only: bool,
    ) -> Vec<Arc<CloudAgentConnection>> {
        let shell = Arc::new(PgUserCloudAgents {
            pool: self.pool.clone(),
            store: self.store.clone(),
            transport: self.transport.clone(),
            fingerprints: self.fingerprints.clone(),
        });
        shell.connections(actor, first_only).await
    }

    async fn connect_arc(
        &self,
        server: &ServerRow,
        actor: &CloudAgentActor,
        connected_only: bool,
    ) -> Result<Option<Arc<CloudAgentConnection>>, Storage> {
        let shell = Arc::new(PgUserCloudAgents {
            pool: self.pool.clone(),
            store: self.store.clone(),
            transport: self.transport.clone(),
            fingerprints: self.fingerprints.clone(),
        });
        shell.connect(server, actor, connected_only).await
    }
}

/// The process seam: absent without an encryption
/// key, so user environments simply stay unused.
pub fn seam_for_pool(pool: PgPool) -> Option<Arc<dyn rakazo_adapters::cloud_agents::UserCloudAgents>> {
    let store = rakazo_db::secrets::SecretStore::from_process_env().ok()?;
    Some(Arc::new(PgUserCloudAgents::new(pool, Arc::new(store))))
}
