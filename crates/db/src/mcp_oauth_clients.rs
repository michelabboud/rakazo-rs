//! MCP OAuth rows (CON-29): the signing-key table (`jwks`), the resource
//! row (`oauthResource`), registered clients (`oauthClient`) and their
//! resource links (`oauthClientResource`). Table and column names are
//! case-sensitive in Postgres; quote them exactly as the Prisma schema
//! (`@@map`, camelCase fields) writes them. The TS server and the Rust
//! server share these rows.
//!
//! Timestamps in `oauthClient` are whole seconds (TS `iat`), stamped by
//! the caller; the columns carry no defaults.

use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row, types::Json};

use crate::error::{DbError, Result};
use crate::pg_timestamp::optional_utc_timestamp;

/// Row id for a row this module inserts (opaque to readers; the `jwks`
/// id doubles as the JWS `kid`).
fn new_row_id() -> String {
    if let Ok(token) = rakazo_auth::generate_session_token() {
        return token.chars().take(32).collect();
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let digest = Sha256::digest(
        format!("mcp-oauth:{}:{nanos}:{n}", std::process::id()).as_bytes(),
    );
    digest
        .iter()
        .take(24)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One `oauthClient` row, every column.
#[derive(Clone, Debug, PartialEq)]
pub struct OAuthClientRow {
    pub id: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub client_discovery_id: Option<String>,
    pub disabled: Option<bool>,
    pub skip_consent: Option<bool>,
    pub enable_end_session: Option<bool>,
    pub subject_type: Option<String>,
    pub scopes: Vec<String>,
    pub client_credentials_scopes: Vec<String>,
    pub user_id: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub name: Option<String>,
    pub uri: Option<String>,
    pub icon: Option<String>,
    pub contacts: Vec<String>,
    pub tos: Option<String>,
    pub policy: Option<String>,
    pub software_id: Option<String>,
    pub software_version: Option<String>,
    pub software_statement: Option<String>,
    pub redirect_uris: Vec<String>,
    pub post_logout_redirect_uris: Vec<String>,
    pub backchannel_logout_uri: Option<String>,
    pub backchannel_logout_session_required: Option<bool>,
    pub token_endpoint_auth_method: Option<String>,
    pub application_type: Option<String>,
    pub jwks: Option<String>,
    pub jwks_uri: Option<String>,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub require_pkce: Option<bool>,
    pub dpop_bound_access_tokens: Option<bool>,
    pub reference_id: Option<String>,
    pub metadata: Option<Value>,
}

/// The client insert (TS `oauthToSchema` + column defaults): array
/// columns are concrete lists (the Prisma `@default([])`), `disabled`
/// and `dpop_bound_access_tokens` carry their stored defaults.
#[derive(Clone, Debug)]
pub struct NewOAuthClient {
    pub client_id: String,
    /// Stored (hashed) secret; the clear value only reaches the response.
    pub client_secret: Option<String>,
    /// `cimd` for document-registered clients (CON-31), else null.
    pub client_discovery_id: Option<String>,
    pub subject_type: Option<String>,
    pub scopes: Vec<String>,
    pub user_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub name: Option<String>,
    pub uri: Option<String>,
    pub icon: Option<String>,
    pub contacts: Vec<String>,
    pub tos: Option<String>,
    pub policy: Option<String>,
    pub software_id: Option<String>,
    pub software_version: Option<String>,
    pub software_statement: Option<String>,
    pub redirect_uris: Vec<String>,
    pub post_logout_redirect_uris: Vec<String>,
    pub backchannel_logout_uri: Option<String>,
    pub backchannel_logout_session_required: Option<bool>,
    pub token_endpoint_auth_method: Option<String>,
    pub application_type: Option<String>,
    /// The `jwks` column: JSON text of the client's public key set.
    pub jwks: Option<String>,
    pub jwks_uri: Option<String>,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub dpop_bound_access_tokens: Option<bool>,
}

/// One `oauthResource` row.
#[derive(Clone, Debug, PartialEq)]
pub struct OAuthResourceRow {
    pub id: String,
    pub identifier: String,
    pub name: String,
    pub access_token_ttl: Option<i32>,
    pub refresh_token_ttl: Option<i32>,
    pub signing_algorithm: Option<String>,
    pub signing_key_id: Option<String>,
    pub allowed_scopes: Vec<String>,
    pub custom_claims: Option<Value>,
    pub dpop_bound_access_tokens_required: Option<bool>,
    pub disabled: Option<bool>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub policy_version: Option<i32>,
    pub metadata: Option<Value>,
}

/// One `jwks` row. `public_key` is the public JWK as JSON text;
/// `private_key` is a JSON string whose content is the sealed private
/// JWK (see CON-29 S1).
#[derive(Clone, Debug, PartialEq)]
pub struct JwkRow {
    pub id: String,
    pub public_key: String,
    pub private_key: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub alg: Option<String>,
    pub crv: Option<String>,
}

/// The key insert (TS `createJwk`).
#[derive(Clone, Debug)]
pub struct NewJwk {
    pub public_key: String,
    pub private_key: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub alg: Option<String>,
    pub crv: Option<String>,
}

const CLIENT_COLUMNS: &str = r#"
    "id", "clientId", "clientSecret", "clientDiscoveryId", "disabled",
    "skipConsent", "enableEndSession", "subjectType", "scopes",
    "clientCredentialsScopes", "userId", "createdAt", "updatedAt", "name",
    "uri", "icon", "contacts", "tos", "policy", "softwareId",
    "softwareVersion", "softwareStatement", "redirectUris",
    "postLogoutRedirectUris", "backchannelLogoutUri",
    "backchannelLogoutSessionRequired", "tokenEndpointAuthMethod",
    "applicationType", "jwks", "jwksUri", "grantTypes", "responseTypes",
    "requirePKCE", "dpopBoundAccessTokens", "referenceId", "metadata"
"#;

fn client_from_row(row: &sqlx::postgres::PgRow) -> Result<OAuthClientRow> {
    Ok(OAuthClientRow {
        id: row.try_get("id")?,
        client_id: row.try_get("clientId")?,
        client_secret: row.try_get("clientSecret")?,
        client_discovery_id: row.try_get("clientDiscoveryId")?,
        disabled: row.try_get("disabled")?,
        skip_consent: row.try_get("skipConsent")?,
        enable_end_session: row.try_get("enableEndSession")?,
        subject_type: row.try_get("subjectType")?,
        scopes: row.try_get("scopes")?,
        client_credentials_scopes: row.try_get("clientCredentialsScopes")?,
        user_id: row.try_get("userId")?,
        created_at: optional_utc_timestamp(row, "createdAt")?,
        updated_at: optional_utc_timestamp(row, "updatedAt")?,
        name: row.try_get("name")?,
        uri: row.try_get("uri")?,
        icon: row.try_get("icon")?,
        contacts: row.try_get("contacts")?,
        tos: row.try_get("tos")?,
        policy: row.try_get("policy")?,
        software_id: row.try_get("softwareId")?,
        software_version: row.try_get("softwareVersion")?,
        software_statement: row.try_get("softwareStatement")?,
        redirect_uris: row.try_get("redirectUris")?,
        post_logout_redirect_uris: row.try_get("postLogoutRedirectUris")?,
        backchannel_logout_uri: row.try_get("backchannelLogoutUri")?,
        backchannel_logout_session_required: row.try_get("backchannelLogoutSessionRequired")?,
        token_endpoint_auth_method: row.try_get("tokenEndpointAuthMethod")?,
        application_type: row.try_get("applicationType")?,
        jwks: row.try_get("jwks")?,
        jwks_uri: row.try_get("jwksUri")?,
        grant_types: row.try_get("grantTypes")?,
        response_types: row.try_get("responseTypes")?,
        require_pkce: row.try_get("requirePKCE")?,
        dpop_bound_access_tokens: row.try_get("dpopBoundAccessTokens")?,
        reference_id: row.try_get("referenceId")?,
        metadata: row
            .try_get::<Option<Json<Value>>, _>("metadata")?
            .map(|value| value.0),
    })
}

/// The client with this `clientId`, if one is registered.
pub async fn find_client(pool: &PgPool, client_id: &str) -> Result<Option<OAuthClientRow>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {CLIENT_COLUMNS} FROM \"oauthClient\" WHERE \"clientId\" = $1"
    )))
    .bind(client_id)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(client_from_row).transpose()
}

/// Insert the client and its resource link in one transaction; a
/// failing link insert leaves no client row.
pub async fn insert_client_with_link(
    pool: &PgPool,
    client: &NewOAuthClient,
    resource_identifier: Option<&str>,
) -> Result<OAuthClientRow> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO \"oauthClient\" (
            \"id\", \"clientId\", \"clientSecret\", \"clientDiscoveryId\",
            \"disabled\", \"skipConsent\", \"enableEndSession\", \"subjectType\",
            \"scopes\", \"clientCredentialsScopes\", \"userId\", \"createdAt\",
            \"updatedAt\", \"name\", \"uri\", \"icon\", \"contacts\", \"tos\",
            \"policy\", \"softwareId\", \"softwareVersion\", \"softwareStatement\",
            \"redirectUris\", \"postLogoutRedirectUris\", \"backchannelLogoutUri\",
            \"backchannelLogoutSessionRequired\", \"tokenEndpointAuthMethod\",
            \"applicationType\", \"jwks\", \"jwksUri\", \"grantTypes\",
            \"responseTypes\", \"requirePKCE\", \"dpopBoundAccessTokens\",
            \"referenceId\", \"metadata\"
        ) VALUES (
            $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
            $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28,
            $29, $30, $31, $32, $33, $34, $35, $36
        ) RETURNING {CLIENT_COLUMNS}"
    )))
    .bind(new_row_id())
    .bind(&client.client_id)
    .bind(&client.client_secret)
    .bind(&client.client_discovery_id)
    .bind(Some(false))
    .bind(None::<bool>)
    .bind(None::<bool>)
    .bind(&client.subject_type)
    .bind(&client.scopes)
    .bind(Vec::<String>::new())
    .bind(&client.user_id)
    .bind(client.created_at)
    .bind(client.updated_at)
    .bind(&client.name)
    .bind(&client.uri)
    .bind(&client.icon)
    .bind(&client.contacts)
    .bind(&client.tos)
    .bind(&client.policy)
    .bind(&client.software_id)
    .bind(&client.software_version)
    .bind(&client.software_statement)
    .bind(&client.redirect_uris)
    .bind(&client.post_logout_redirect_uris)
    .bind(&client.backchannel_logout_uri)
    .bind(client.backchannel_logout_session_required)
    .bind(&client.token_endpoint_auth_method)
    .bind(&client.application_type)
    .bind(&client.jwks)
    .bind(&client.jwks_uri)
    .bind(&client.grant_types)
    .bind(&client.response_types)
    .bind(None::<bool>)
    .bind(client.dpop_bound_access_tokens)
    .bind(None::<String>)
    .bind(None::<Json<Value>>)
    .fetch_one(&mut *tx)
    .await?;
    let stored = client_from_row(&row)?;
    if let Some(resource_id) = resource_identifier {
        sqlx::query(
            "INSERT INTO \"oauthClientResource\" \
             (\"id\", \"clientId\", \"resourceId\", \"metadata\", \"createdAt\") \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (\"clientId\", \"resourceId\") DO NOTHING",
        )
        .bind(new_row_id())
        .bind(&client.client_id)
        .bind(resource_id)
        .bind(None::<Json<Value>>)
        .bind(Utc::now())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(stored)
}

/// The resource row with this `identifier`, if one is seeded.
pub async fn find_resource(
    pool: &PgPool,
    identifier: &str,
) -> Result<Option<OAuthResourceRow>> {
    let row = sqlx::query(
        "SELECT \"id\", \"identifier\", \"name\", \"accessTokenTtl\", \
         \"refreshTokenTtl\", \"signingAlgorithm\", \"signingKeyId\", \
         \"allowedScopes\", \"customClaims\", \
         \"dpopBoundAccessTokensRequired\", \"disabled\", \"createdAt\", \
         \"updatedAt\", \"policyVersion\", \"metadata\" \
         FROM \"oauthResource\" WHERE \"identifier\" = $1",
    )
    .bind(identifier)
    .fetch_optional(pool)
    .await?;
    match row {
        None => Ok(None),
        Some(row) => Ok(Some(OAuthResourceRow {
            id: row.try_get("id")?,
            identifier: row.try_get("identifier")?,
            name: row.try_get("name")?,
            access_token_ttl: row.try_get("accessTokenTtl")?,
            refresh_token_ttl: row.try_get("refreshTokenTtl")?,
            signing_algorithm: row.try_get("signingAlgorithm")?,
            signing_key_id: row.try_get("signingKeyId")?,
            allowed_scopes: row.try_get("allowedScopes")?,
            custom_claims: row
                .try_get::<Option<Json<Value>>, _>("customClaims")?
                .map(|value| value.0),
            dpop_bound_access_tokens_required: row
                .try_get("dpopBoundAccessTokensRequired")?,
            disabled: row.try_get("disabled")?,
            created_at: optional_utc_timestamp(&row, "createdAt")?,
            updated_at: optional_utc_timestamp(&row, "updatedAt")?,
            policy_version: row.try_get("policyVersion")?,
            metadata: row
                .try_get::<Option<Json<Value>>, _>("metadata")?
                .map(|value| value.0),
        })),
    }
}

/// Q1: insert the resource row; an existing row is never changed (an
/// operator may have disabled it).
pub async fn ensure_resource(
    pool: &PgPool,
    identifier: &str,
    name: &str,
    allowed_scopes: &[String],
) -> Result<()> {
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO \"oauthResource\" (\
            \"id\", \"identifier\", \"name\", \"accessTokenTtl\", \
            \"refreshTokenTtl\", \"signingAlgorithm\", \"signingKeyId\", \
            \"allowedScopes\", \"customClaims\", \
            \"dpopBoundAccessTokensRequired\", \"disabled\", \"createdAt\", \
            \"updatedAt\", \"policyVersion\", \"metadata\"\
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
        ON CONFLICT (\"identifier\") DO NOTHING",
    )
    .bind(new_row_id())
    .bind(identifier)
    .bind(name)
    .bind(None::<i32>)
    .bind(None::<i32>)
    .bind(None::<String>)
    .bind(None::<String>)
    .bind(allowed_scopes)
    .bind(None::<Json<Value>>)
    .bind(Some(false))
    .bind(Some(false))
    .bind(now)
    .bind(now)
    .bind(Some(1i32))
    .bind(None::<Json<Value>>)
    .execute(pool)
    .await?;
    Ok(())
}

/// R13: delete at most `limit` abandoned registrations — older than
/// 30 days compared in SQL, ownerless, not discovered clients, and
/// without a consent row. Returns how many rows went.
pub async fn prune_unused_clients(pool: &PgPool, limit: u32) -> Result<u64> {
    let deleted = sqlx::query(
        "DELETE FROM \"oauthClient\" \
         WHERE \"id\" IN (\
             SELECT \"id\" FROM \"oauthClient\" \
             WHERE \"createdAt\" < statement_timestamp() - interval '30 days' \
               AND \"userId\" IS NULL AND \"clientDiscoveryId\" IS NULL \
               AND NOT EXISTS (\
                   SELECT 1 FROM \"oauthConsent\" \
                   WHERE \"oauthConsent\".\"clientId\" = \"oauthClient\".\"clientId\"\
               ) \
             LIMIT $1\
         )",
    )
    .bind(i64::from(limit))
    .execute(pool)
    .await?;
    Ok(deleted.rows_affected())
}

fn jwk_from_row(row: &sqlx::postgres::PgRow) -> Result<JwkRow> {
    Ok(JwkRow {
        id: row.try_get("id")?,
        public_key: row.try_get("publicKey")?,
        private_key: row.try_get("privateKey")?,
        created_at: crate::pg_timestamp::utc_timestamp(row, "createdAt")?,
        expires_at: optional_utc_timestamp(row, "expiresAt")?,
        alg: row.try_get("alg")?,
        crv: row.try_get("crv")?,
    })
}

const JWK_COLUMNS: &str =
    "\"id\", \"publicKey\", \"privateKey\", \"createdAt\", \"expiresAt\", \"alg\", \"crv\"";

/// Every key row, oldest first (the JWKS document order).
pub async fn list_jwks(pool: &PgPool) -> Result<Vec<JwkRow>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {JWK_COLUMNS} FROM \"jwks\" ORDER BY \"createdAt\" ASC, \"id\" ASC"
    )))
    .fetch_all(pool)
    .await?;
    rows.iter().map(jwk_from_row).collect()
}

/// Every key row, newest first (signing-key selection).
pub async fn list_jwks_newest_first(pool: &PgPool) -> Result<Vec<JwkRow>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {JWK_COLUMNS} FROM \"jwks\" ORDER BY \"createdAt\" DESC, \"id\" DESC"
    )))
    .fetch_all(pool)
    .await?;
    rows.iter().map(jwk_from_row).collect()
}

/// Insert one key row and return it as stored.
pub async fn insert_jwk(pool: &PgPool, jwk: &NewJwk) -> Result<JwkRow> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO \"jwks\" (\"id\", \"publicKey\", \"privateKey\", \
         \"createdAt\", \"expiresAt\", \"alg\", \"crv\") \
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {JWK_COLUMNS}"
    )))
    .bind(new_row_id())
    .bind(&jwk.public_key)
    .bind(&jwk.private_key)
    .bind(jwk.created_at)
    .bind(jwk.expires_at)
    .bind(&jwk.alg)
    .bind(&jwk.crv)
    .fetch_one(pool)
    .await
    .map_err(DbError::from)?;
    jwk_from_row(&row)
}

/// The fields a document refresh writes (CON-31 D3): every document
/// field replaces the stored one (omitted lists empty, omitted
/// scalars null), while operator columns (`disabled`,
/// `skipConsent`, …) are not named here and so never change.
/// `subject_type: None` keeps the stored value; `metadata: None`
/// keeps the stored metadata.
#[derive(Clone, Debug)]
pub struct DocumentRefresh {
    pub scopes: Vec<String>,
    pub name: Option<String>,
    pub uri: Option<String>,
    pub icon: Option<String>,
    pub contacts: Vec<String>,
    pub tos: Option<String>,
    pub policy: Option<String>,
    pub software_id: Option<String>,
    pub software_version: Option<String>,
    pub software_statement: Option<String>,
    pub redirect_uris: Vec<String>,
    pub post_logout_redirect_uris: Vec<String>,
    pub token_endpoint_auth_method: String,
    pub application_type: Option<String>,
    pub jwks: Option<String>,
    pub jwks_uri: Option<String>,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub dpop_bound_access_tokens: Option<bool>,
    pub subject_type: Option<Option<String>>,
    pub metadata: Option<Value>,
    pub updated_at: DateTime<Utc>,
}

/// D3: update the `cimd` row for this client and ensure its resource
/// link, in one transaction. `None` when no row matched (the client
/// vanished or changed registration source).
pub async fn refresh_client_with_link(
    pool: &PgPool,
    client_id: &str,
    refresh: &DocumentRefresh,
    resource_identifier: Option<&str>,
) -> Result<Option<OAuthClientRow>> {
    let mut tx = pool.begin().await?;
    let mut update = sqlx::QueryBuilder::new(
        "UPDATE \"oauthClient\" SET \"scopes\" = ",
    );
    update
        .push_bind(&refresh.scopes)
        .push(", \"name\" = ")
        .push_bind(&refresh.name)
        .push(", \"uri\" = ")
        .push_bind(&refresh.uri)
        .push(", \"icon\" = ")
        .push_bind(&refresh.icon)
        .push(", \"contacts\" = ")
        .push_bind(&refresh.contacts)
        .push(", \"tos\" = ")
        .push_bind(&refresh.tos)
        .push(", \"policy\" = ")
        .push_bind(&refresh.policy)
        .push(", \"softwareId\" = ")
        .push_bind(&refresh.software_id)
        .push(", \"softwareVersion\" = ")
        .push_bind(&refresh.software_version)
        .push(", \"softwareStatement\" = ")
        .push_bind(&refresh.software_statement)
        .push(", \"redirectUris\" = ")
        .push_bind(&refresh.redirect_uris)
        .push(", \"postLogoutRedirectUris\" = ")
        .push_bind(&refresh.post_logout_redirect_uris)
        .push(", \"backchannelLogoutUri\" = NULL")
        .push(", \"tokenEndpointAuthMethod\" = ")
        .push_bind(&refresh.token_endpoint_auth_method)
        .push(", \"applicationType\" = ")
        .push_bind(&refresh.application_type)
        .push(", \"jwks\" = ")
        .push_bind(&refresh.jwks)
        .push(", \"jwksUri\" = ")
        .push_bind(&refresh.jwks_uri)
        .push(", \"grantTypes\" = ")
        .push_bind(&refresh.grant_types)
        .push(", \"responseTypes\" = ")
        .push_bind(&refresh.response_types)
        .push(", \"dpopBoundAccessTokens\" = ")
        .push_bind(refresh.dpop_bound_access_tokens)
        .push(", \"updatedAt\" = ")
        .push_bind(refresh.updated_at);
    if let Some(subject_type) = &refresh.subject_type {
        update
            .push(", \"subjectType\" = ")
            .push_bind(subject_type);
    }
    if let Some(metadata) = &refresh.metadata {
        update
            .push(", \"metadata\" = ")
            .push_bind(Json(metadata));
    }
    update
        .push(" WHERE \"clientId\" = ")
        .push_bind(client_id)
        .push(" AND \"clientDiscoveryId\" = 'cimd' RETURNING ")
        .push(CLIENT_COLUMNS);
    let row = update.build().fetch_optional(&mut *tx).await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored = client_from_row(&row)?;
    if let Some(resource_id) = resource_identifier {
        sqlx::query(
            "INSERT INTO \"oauthClientResource\" \
             (\"id\", \"clientId\", \"resourceId\", \"metadata\", \"createdAt\") \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (\"clientId\", \"resourceId\") DO NOTHING",
        )
        .bind(new_row_id())
        .bind(client_id)
        .bind(resource_id)
        .bind(None::<Json<Value>>)
        .bind(Utc::now())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Some(stored))
}
