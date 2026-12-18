//! The stored OAuth grant behind one connected
//! MCP server (TOOL-26): token reads, renewal
//! under the credential lock, and dropping a
//! refused grant. TS source: the read side of
//! `mcp-oauth.ts` (`StoredMcpOAuthProvider`,
//! `refreshGrant`, `requestRefresh`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_adapters::cloud_agents::t3code::{McpTokenSource, TokenGrant};

use crate::cloud_agent_connections::ServerRow;

pub(crate) const SKEW_MS: i64 = 60_000;

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The stored grant of one server: tokens renew
/// in place under the credential lock, a refused
/// token renews or drops.
pub(crate) struct StoredGrant {
    pool: PgPool,
    store: Arc<rakazo_db::secrets::SecretStore>,
    server: ServerRow,
    actor_space: String,
    actor_user: String,
    material: std::sync::Mutex<Value>,
    renew_gate: tokio::sync::Mutex<()>,
}

impl StoredGrant {
    pub(crate) fn new(
        pool: PgPool,
        store: Arc<rakazo_db::secrets::SecretStore>,
        server: ServerRow,
        actor_space: String,
        actor_user: String,
        material: Value,
    ) -> Self {
        Self {
            pool,
            store,
            server,
            actor_space,
            actor_user,
            material: std::sync::Mutex::new(material),
            renew_gate: tokio::sync::Mutex::new(()),
        }
    }
}

pub(crate) fn oauth_of(material: &Value) -> Option<&Value> {
    material.get("oauth")
}

fn tokens_of(material: &Value) -> Option<Value> {
    oauth_of(material)?.get("tokens").cloned()
}

fn expires_at_ms(material: &Value) -> Option<i64> {
    let oauth = oauth_of(material)?;
    let obtained = oauth.get("obtainedAt").and_then(Value::as_i64)?;
    let lifetime = oauth.get("tokens")?.get("expires_in").and_then(Value::as_i64)?;
    Some(obtained + lifetime * 1_000)
}

fn expired(material: &Value, now: i64) -> bool {
    let has_refresh = oauth_of(material)
        .and_then(|oauth| oauth.get("tokens"))
        .and_then(|tokens| tokens.get("refresh_token"))
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty());
    has_refresh
        && expires_at_ms(material).is_some_and(|expires| now >= expires - SKEW_MS)
}

impl StoredGrant {
    fn grant_from(material: &Value) -> Option<TokenGrant> {
        let tokens = tokens_of(material)?;
        let access = tokens.get("access_token").and_then(Value::as_str)?;
        Some(TokenGrant {
            access_token: access.to_owned(),
            scope: tokens.get("scope").and_then(Value::as_str).map(str::to_owned),
        })
    }

    /// Rewrite the secret row with the given
    /// material (the broker's persist step).
    async fn persist_material(
        &self,
        pool: &PgPool,
        conn: &mut sqlx::PgConnection,
        secret_id: &str,
        material: &Value,
    ) -> Result<(), String> {
        let sealed = self
            .store
            .put(
                pool,
                &material.to_string(),
                rakazo_db::secrets::PutOptions {
                    record_id: Some(secret_id.to_owned()),
                    ephemeral: false,
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        sqlx::query(r#"UPDATE secrets SET ciphertext = $2 WHERE id = $1"#)
            .bind(secret_id)
            .bind(&sealed.reference)
            .execute(&mut *conn)
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Read the scoped secret fresh (inside the
    /// refresh lock): (secret id, material).
    async fn snapshot(
        &self,
        conn: &mut sqlx::PgConnection,
    ) -> Result<Option<(String, Value)>, String> {
        let secret_id = self.server.secret_id.clone().ok_or("no secret")?;
        let org = rakazo_db::space_policy::sharing_organization_id(
            conn,
            &self.actor_space,
            &self.actor_user,
        )
        .await
        .map_err(|error| error.to_string())?;
        let row = sqlx::query(
            r#"SELECT ciphertext FROM secrets
                WHERE id = $1
                  AND (("userId" = $2 AND ("spaceId" = $3 OR "spaceId" IS NULL))
                       OR ($4::text IS NOT NULL AND "organizationId" = $4))"#,
        )
        .bind(&secret_id)
        .bind(&self.actor_user)
        .bind(&self.actor_space)
        .bind(org)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| error.to_string())?;
        let Some(row) = row else {
            return Ok(None);
        };
        let ciphertext: String = row.get("ciphertext");
        let opened = self
            .store
            .load(&ciphertext, &secret_id)
            .await
            .map_err(|error| error.to_string())?;
        let material: Value =
            serde_json::from_str(opened.as_str()).map_err(|error| error.to_string())?;
        Ok(Some((secret_id, material)))
    }
}

#[async_trait]
impl McpTokenSource for StoredGrant {
    async fn tokens(&self) -> Option<TokenGrant> {
        let snapshot = self.material.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
        if expired(&snapshot, now_ms()) {
            let _ = self.renew().await;
        }
        let snapshot = self.material.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
        Self::grant_from(&snapshot)
    }

    async fn replace_rejected_token(&self) -> Result<(), ()> {
        let held = {
            let material = self.material.lock().unwrap_or_else(|poison| poison.into_inner());
            tokens_of(&material)
        };
        let renewed = self.renew().await;
        let current = {
            let material = self.material.lock().unwrap_or_else(|poison| poison.into_inner());
            tokens_of(&material)
        };
        if current != held && current.is_some() {
            return Ok(());
        }
        if renewed.is_ok() {
            return Ok(());
        }
        // No replacement landed: drop the dead
        // grant so the server reads as reconnect.
        let mut material = self
            .material
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if let Some(oauth) = material.get_mut("oauth").and_then(Value::as_object_mut) {
            oauth.remove("tokens");
            oauth.remove("obtainedAt");
        }
        if let Some(secret_id) = self.server.secret_id.clone()
            && let Ok(mut conn) = self.pool.acquire().await
        {
            let _ = self.persist_material(&self.pool, &mut conn, &secret_id, &material).await;
        }
        *self.material.lock().unwrap_or_else(|poison| poison.into_inner()) = material;
        Err(())
    }

    fn discovery_state(&self) -> Option<Value> {
        let material = self.material.lock().unwrap_or_else(|poison| poison.into_inner());
        oauth_of(&material)
            .and_then(|oauth| oauth.get("discoveryState"))
            .cloned()
    }

    fn access_token_expires_at(&self) -> Option<i64> {
        let material = self.material.lock().unwrap_or_else(|poison| poison.into_inner());
        expires_at_ms(&material)
    }
}

impl StoredGrant {
    /// Renew under the credential lock; concurrent
    /// callers share one refresh (the gate).
    async fn renew(&self) -> Result<(), String> {
        let _gate = self.renew_gate.lock().await;
        let held = {
            let material = self.material.lock().unwrap_or_else(|poison| poison.into_inner());
            tokens_of(&material)
                .and_then(|tokens| tokens.get("refresh_token").and_then(Value::as_str).map(str::to_owned))
        };
        let Some(held) = held else {
            return Err("no refresh token".to_owned());
        };
        let mut tx = self.pool.begin().await.map_err(|error| error.to_string())?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtext('mcp-oauth-material'), hashtext($1))",
        )
        .bind(&self.server.id)
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
        let Some((secret_id, snapshot)) = self.snapshot(&mut tx).await? else {
            return Err("grant unreadable".to_owned());
        };
        let current = tokens_of(&snapshot)
            .and_then(|tokens| tokens.get("refresh_token").and_then(Value::as_str).map(str::to_owned));
        if current.as_deref() != Some(held.as_str()) && !expired(&snapshot, now_ms()) {
            // Another process rotated the grant:
            // adopt the stored one, spend nothing.
            let mut material = self.material.lock().unwrap_or_else(|poison| poison.into_inner());
            if let (Some(target), Some(source)) = (
                material.get_mut("oauth").and_then(Value::as_object_mut),
                oauth_of(&snapshot).cloned(),
            ) {
                if let Some(tokens) = source.get("tokens") {
                    target.insert("tokens".to_owned(), tokens.clone());
                }
                if let Some(obtained_at) = source.get("obtainedAt") {
                    target.insert("obtainedAt".to_owned(), obtained_at.clone());
                }
            }
            return Ok(());
        }
        let grant = match refresh_grant(&snapshot).await {
            Ok(grant) => grant,
            Err(RefreshError::CredentialRefused) => {
                // Drop the dead grant in place.
                let mut material = snapshot.clone();
                if let Some(oauth) = material.get_mut("oauth").and_then(Value::as_object_mut) {
                    oauth.remove("tokens");
                    oauth.remove("obtainedAt");
                }
                self.persist_material(&self.pool, &mut tx, &secret_id, &material).await?;
                tx.commit().await.map_err(|error| error.to_string())?;
                let mut ours = self.material.lock().unwrap_or_else(|poison| poison.into_inner());
                *ours = material;
                return Err("credential refused".to_owned());
            }
            Err(RefreshError::Other(message)) => return Err(message),
        };
        let mut material = snapshot.clone();
        if let Some(oauth) = material.get_mut("oauth").and_then(Value::as_object_mut) {
            oauth.insert("tokens".to_owned(), grant.clone());
            oauth.insert("obtainedAt".to_owned(), json!(now_ms()));
        }
        self.persist_material(&self.pool, &mut tx, &secret_id, &material).await?;
        tx.commit().await.map_err(|error| error.to_string())?;
        let mut ours = self.material.lock().unwrap_or_else(|poison| poison.into_inner());
        *ours = material;
        Ok(())
    }
}

enum RefreshError {
    CredentialRefused,
    Other(String),
}

/// One refresh-token grant against the stored
/// authorization server (TS `requestRefresh`):
/// the client is the stored pre-registered or
/// dynamically registered one; operator default
/// clients have no Rust config yet, so a grant
/// signed in with one cannot renew here.
async fn refresh_grant(material: &Value) -> Result<Value, RefreshError> {
    let oauth = oauth_of(material).ok_or_else(|| RefreshError::Other("no oauth state".into()))?;
    let discovery = oauth
        .get("discoveryState")
        .ok_or_else(|| RefreshError::Other("no discovery state".into()))?;
    let refresh_token = oauth
        .get("tokens")
        .and_then(|tokens| tokens.get("refresh_token"))
        .and_then(Value::as_str)
        .ok_or_else(|| RefreshError::Other("no refresh token".into()))?
        .to_owned();
    let client = oauth
        .get("clientInformation")
        .or_else(|| material.get("oauthClient"))
        .ok_or(RefreshError::CredentialRefused)?;
    let client_id = client
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or(RefreshError::CredentialRefused)?
        .to_owned();
    let client_secret = client
        .get("client_secret")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let auth_method = client
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .unwrap_or(if client_secret.is_some() { "client_secret_basic" } else { "none" })
        .to_owned();
    let token_endpoint = match discovery
        .get("authorizationServerMetadata")
        .and_then(|metadata| metadata.get("token_endpoint"))
        .and_then(Value::as_str)
    {
        Some(endpoint) => endpoint.to_owned(),
        None => {
            let issuer = discovery
                .get("authorizationServerUrl")
                .and_then(Value::as_str)
                .ok_or_else(|| RefreshError::Other("no authorization server".into()))?;
            let doc = fetch_json(
                &format!("{}/.well-known/oauth-authorization-server", issuer.trim_end_matches('/')),
                None,
            )
            .await?;
            doc.get("token_endpoint")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| RefreshError::Other("no token endpoint".into()))?
        }
    };
    let mut form: Vec<(String, String)> = vec![
        ("grant_type".to_owned(), "refresh_token".to_owned()),
        ("refresh_token".to_owned(), refresh_token),
        ("client_id".to_owned(), client_id.clone()),
    ];
    if let Some(resource) = discovery
        .get("resourceMetadata")
        .and_then(|metadata| metadata.get("resource"))
        .and_then(Value::as_str)
    {
        form.push(("resource".to_owned(), resource.to_owned()));
    }
    let mut authorization: Option<String> = None;
    match auth_method.as_str() {
        "client_secret_basic" => {
            let secret = client_secret.ok_or(RefreshError::CredentialRefused)?;
            let encoded = base64::engine::general_purpose::STANDARD
                .encode(format!("{client_id}:{secret}"));
            authorization = Some(format!("Basic {encoded}"));
        }
        "client_secret_post" => {
            let secret = client_secret.ok_or(RefreshError::CredentialRefused)?;
            form.push(("client_secret".to_owned(), secret));
        }
        "none" => {}
        _ => return Err(RefreshError::Other("unsupported token auth".into())),
    }
    let body = form_urlencoded(&form);
    let response = post_form(&token_endpoint, body, authorization.as_deref()).await?;
    if response.status == 400 || response.status == 401 {
        // The authorization server refused the grant.
        let refused = response
            .json
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
            == Some("invalid_grant");
        if refused || response.status == 401 {
            return Err(RefreshError::CredentialRefused);
        }
        return Err(RefreshError::Other("refresh failed".into()));
    }
    if !(200..300).contains(&response.status) {
        return Err(RefreshError::Other("refresh failed".into()));
    }
    let tokens = response
        .json
        .ok_or_else(|| RefreshError::Other("refresh unreadable".into()))?;
    if tokens.get("access_token").and_then(Value::as_str).is_none() {
        return Err(RefreshError::Other("refresh unreadable".into()));
    }
    Ok(tokens)
}

struct FormResponse {
    status: u16,
    json: Option<Value>,
}

async fn fetch_json(url: &str, bearer: Option<&str>) -> Result<Value, RefreshError> {
    let text = safe_get(url, bearer).await?;
    serde_json::from_str(&text).map_err(|_| RefreshError::Other("unreadable".into()))
}

async fn safe_get(url: &str, bearer: Option<&str>) -> Result<String, RefreshError> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(bearer) = bearer {
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {bearer}").parse().map_err(|_| RefreshError::Other("bad header".into()))?,
        );
    }
    let port = reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.port())
        .unwrap_or(443);
    let response = rakazo_adapters::safe_http::fetch_safe_http_request(
        url,
        rakazo_adapters::safe_http::SafeHttpRequest {
            method: reqwest::Method::GET,
            headers,
            body: None,
        },
        rakazo_adapters::safe_http::SafeHttpOptions {
            allowed_ports: &[port],
            timeout: Duration::from_secs(30),
            max_response_bytes: 1_000_000,
        },
        &rakazo_adapters::safe_http::SystemResolver,
    )
    .await
    .map_err(|_| RefreshError::Other("request failed".into()))?;
    if response.truncated {
        return Err(RefreshError::Other("oversize".into()));
    }
    String::from_utf8(response.body).map_err(|_| RefreshError::Other("unreadable".into()))
}

async fn post_form(
    url: &str,
    body: String,
    authorization: Option<&str>,
) -> Result<FormResponse, RefreshError> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        "application/x-www-form-urlencoded".parse().map_err(|_| RefreshError::Other("bad header".into()))?,
    );
    if let Some(authorization) = authorization {
        headers.insert(
            reqwest::header::AUTHORIZATION,
            authorization.parse().map_err(|_| RefreshError::Other("bad header".into()))?,
        );
    }
    let port = reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.port())
        .unwrap_or(443);
    let response = rakazo_adapters::safe_http::fetch_safe_http_request(
        url,
        rakazo_adapters::safe_http::SafeHttpRequest {
            method: reqwest::Method::POST,
            headers,
            body: Some(body.into_bytes()),
        },
        rakazo_adapters::safe_http::SafeHttpOptions {
            allowed_ports: &[port],
            timeout: Duration::from_secs(30),
            max_response_bytes: 1_000_000,
        },
        &rakazo_adapters::safe_http::SystemResolver,
    )
    .await
    .map_err(|_| RefreshError::Other("request failed".into()))?;
    let json = if response.truncated {
        None
    } else {
        serde_json::from_slice(&response.body).ok()
    };
    Ok(FormResponse {
        status: response.status.as_u16(),
        json,
    })
}

fn form_urlencoded(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", form_escape(key), form_escape(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn form_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
