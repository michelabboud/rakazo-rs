//! Removing what a connection flow left at the provider
//! (CON-12 D1-D4, H1-H4), at connection level: every
//! function runs inside the caller's scope-locked
//! transaction. TS
//! `packages/adapters/src/integrations/connection-cleanup.ts`.
//! The connections queries ride this crate's own `sqlx`
//! handle, as the settings reads do (CON-10 precedent:
//! `rakazo-db` already depends on this crate).

use std::time::{Duration, Instant};

use chrono::NaiveDateTime;
use serde_json::Value;
use sqlx::PgConnection;

use super::provider::{AppConnector, AppContext, AppError};
use super::scope::{CleanupOutcome, ConnectionCleanup, ConnectionOwner, ConnectionScope};

/// How a removal failed (TS throws through).
#[derive(Debug)]
pub enum CleanupError {
    /// The database could not be asked; never "no" (D1).
    Database(sqlx::Error),
    /// The provider call failed.
    Provider(AppError),
    /// A hosted sign-in link has not expired yet (H2).
    Conflict(String),
}

impl std::fmt::Display for CleanupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CleanupError::Database(error) => write!(f, "cleanup database: {error}"),
            CleanupError::Provider(error) => write!(f, "{error}"),
            CleanupError::Conflict(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CleanupError {}

impl From<sqlx::Error> for CleanupError {
    fn from(error: sqlx::Error) -> Self {
        CleanupError::Database(error)
    }
}

impl From<AppError> for CleanupError {
    fn from(error: AppError) -> Self {
        CleanupError::Provider(error)
    }
}

pub type CleanupResult<T> = Result<T, CleanupError>;

/// The context a cleanup calls the provider with (TS
/// `cleanupContext`): the attempt's 45-second budget
/// starts at the call.
pub fn cleanup_context(owner: &ConnectionOwner, operation_id: &str) -> AppContext {
    let mut context = AppContext::new(&owner.space_id, &owner.user_id, Vec::new());
    context.operation_id = operation_id.to_string();
    if let Some(organization_id) = &owner.organization_id {
        context.organization_id = Some(organization_id.clone());
    }
    context.deadline = Some(
        Instant::now() + Duration::from_millis(super::scope::CONNECTION_CLEANUP_ATTEMPT_MS as u64),
    );
    context
}

/// Dates stored without a zone (the connections table)
/// read as UTC instants.
pub fn naive_to_unix_ms(value: NaiveDateTime) -> i64 {
    use chrono::TimeZone;
    chrono::Utc
        .from_utc_datetime(&value)
        .timestamp_millis()
}

/// Whether an active row of the scope has saved this
/// authorization (D1). A database error is an error,
/// never "no".
pub async fn authorization_in_use(
    conn: &mut PgConnection,
    scope: &ConnectionScope,
    reference: &str,
) -> CleanupResult<bool> {
    let owner = scope.owner();
    let provider_index = owner.condition_binds().len() + 2;
    let sql = format!(
        "SELECT count(*) FROM connections WHERE {} \
           AND \"connectorId\" = ${} AND {} AND \"providerRef\" = ${} \
           AND status IN ('connected', 'pending', 'error')",
        owner.condition_sql(),
        owner.condition_binds().len() + 1,
        owner.provider_sql(provider_index),
        provider_index + 1,
    );
    let mut query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
    for bind in owner.condition_binds() {
        query = query.bind(bind);
    }
    let count = query
        .bind(&scope.connector_id)
        .bind(&scope.provider)
        .bind(reference)
        .fetch_one(&mut *conn)
        .await?;
    Ok(count > 0)
}

/// One kept-or-blocking row for D3 (TS
/// `concreteKeepAccountIds`).
struct KeptRow {
    provider: String,
    provider_ref: Option<String>,
    status: String,
}

/// Concrete account ids still referenced by active rows;
/// a slug or missing ref (outside a failed begin) blocks
/// unreferenced removal (D3).
fn concrete_keep_account_ids(rows: &[KeptRow]) -> (Vec<String>, bool) {
    let mut keep_ids = Vec::new();
    let mut can_revoke_unreferenced = true;
    for row in rows {
        let value = row.provider_ref.as_deref().map(str::trim);
        match value {
            None | Some("") => {
                if row.status != "error" {
                    can_revoke_unreferenced = false;
                }
            }
            Some(value) if value == row.provider => {
                can_revoke_unreferenced = false;
            }
            Some(value) => keep_ids.push(value.to_string()),
        }
    }
    (keep_ids, can_revoke_unreferenced)
}

/// Delete the provider's accounts for one app that no
/// active local row references (D3).
pub async fn drop_unreferenced_accounts(
    conn: &mut PgConnection,
    connector: &dyn AppConnector,
    scope: &ConnectionScope,
    context: &AppContext,
) -> CleanupResult<CleanupOutcome> {
    if !connector.traits().revoke_unreferenced {
        return Ok(CleanupOutcome::Done);
    }
    let owner = scope.owner();
    let provider_index = owner.condition_binds().len() + 2;
    let sql = format!(
        "SELECT provider, \"providerRef\", status FROM connections WHERE {} \
           AND \"connectorId\" = ${} AND {} \
           AND status IN ('connected', 'pending', 'error')",
        owner.condition_sql(),
        owner.condition_binds().len() + 1,
        owner.provider_sql(provider_index),
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in owner.condition_binds() {
        query = query.bind(bind);
    }
    let rows = query
        .bind(&scope.connector_id)
        .bind(&scope.provider)
        .fetch_all(&mut *conn)
        .await?;
    use sqlx::Row;
    let kept: Vec<KeptRow> = rows
        .iter()
        .map(|row| KeptRow {
            provider: row.try_get("provider").unwrap_or_default(),
            provider_ref: row.try_get("providerRef").ok().flatten(),
            status: row.try_get("status").unwrap_or_default(),
        })
        .collect();
    let (keep_ids, can_revoke) = concrete_keep_account_ids(&kept);
    if !can_revoke {
        return Ok(CleanupOutcome::Undecided);
    }
    connector
        .revoke_unreferenced_for(context, &scope.provider, &keep_ids)
        .await?;
    Ok(CleanupOutcome::Done)
}

/// Cancel an authorization request, or revoke the account
/// it became, unless an active row has saved it (D2).
async fn drop_authorization(
    conn: &mut PgConnection,
    connector: &dyn AppConnector,
    scope: &ConnectionScope,
    reference: &str,
    context: &AppContext,
) -> CleanupResult<()> {
    if authorization_in_use(conn, scope, reference).await? {
        return Ok(());
    }
    if connector.traits().cancel_authorization {
        connector
            .cancel_authorization_ref(context, &scope.provider, reference)
            .await?;
        return Ok(());
    }
    let account_id = if connector.traits().resolve_account {
        match connector
            .resolve_account_id_for_ref(context, &scope.provider, reference)
            .await?
        {
            Some(account_id) => account_id,
            None => return Ok(()),
        }
    } else {
        reference.to_string()
    };
    if account_id != reference && authorization_in_use(conn, scope, &account_id).await? {
        return Ok(());
    }
    connector
        .revoke_ref(context, &scope.provider, &account_id)
        .await?;
    Ok(())
}

/// One removal, by the caller holding the scope's lock
/// (D4's inner half).
pub async fn drop_leftover(
    conn: &mut PgConnection,
    connector: &dyn AppConnector,
    cleanup: &ConnectionCleanup,
    context: &AppContext,
) -> CleanupResult<CleanupOutcome> {
    let scope = cleanup.scope();
    match &cleanup.reference {
        None => drop_unreferenced_accounts(conn, connector, &scope, context).await,
        Some(reference) => {
            drop_authorization(conn, connector, &scope, reference, context).await?;
            Ok(CleanupOutcome::Done)
        }
    }
}

/// What a begin whose result is not saved leaves at the
/// provider (D4, TS `leftoverAuthorization`).
pub fn leftover_authorization(
    connector: &dyn AppConnector,
    scope: &ConnectionScope,
    state: Option<&str>,
) -> Option<ConnectionCleanup> {
    let reference = state?.trim();
    if reference.is_empty() {
        return None;
    }
    let mut cleanup = ConnectionCleanup {
        space_id: scope.space_id.clone(),
        user_id: scope.user_id.clone(),
        organization_id: scope.organization_id.clone(),
        connector_id: scope.connector_id.clone(),
        provider: scope.provider.clone(),
        reference: None,
        connection_id: None,
        remove_unreferenced: None,
        legacy_issued_at: None,
    };
    if reference != scope.provider {
        cleanup.reference = Some(reference.to_string());
        return Some(cleanup);
    }
    connector.traits().revoke_unreferenced.then_some(cleanup)
}

/// A revoked hosted sign-in row as settling reads it (TS
/// `HostedSignIn`).
#[derive(Clone, Debug)]
pub struct HostedSignInRow {
    pub id: String,
    pub provider: String,
    pub provider_ref: Option<String>,
    pub metadata: Value,
    pub updated_at: NaiveDateTime,
    pub connector_id: String,
}

/// The recorded hosted sign-in metadata (TS
/// `hostedSignInMetadata`): prior accounts and the
/// link's end. Unreadable metadata reads as `None`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostedSignIn {
    pub prior_account_ids: Option<Vec<String>>,
    pub expires_at_ms: Option<i64>,
}

/// Parse the metadata column (TS `readHostedSignIn`):
/// anything off-shape is unverified, never a guess.
pub fn read_hosted_sign_in(metadata: &Value) -> Option<HostedSignIn> {
    let object = metadata.as_object()?;
    let mut sign_in = HostedSignIn::default();
    if let Some(prior) = object.get("priorAccountIds") {
        let items = prior.as_array()?;
        let mut ids = Vec::with_capacity(items.len());
        for item in items {
            ids.push(item.as_str()?.to_string());
        }
        sign_in.prior_account_ids = Some(ids);
    }
    if let Some(expires) = object.get("expiresAt") {
        let text = expires.as_str()?;
        let parsed = chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|value| value.timestamp_millis())
            .or_else(|| {
                chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.fZ")
                    .ok()
                    .map(naive_to_unix_ms)
            })?;
        sign_in.expires_at_ms = Some(parsed);
    }
    Some(sign_in)
}

/// Settle a cancelled hosted sign-in under the provider
/// lock (H1-H4). `Ok(false)` is unverified metadata: the
/// job ends and a later begin refuses. The not-yet-ended
/// link is the `Conflict` error (H2).
pub async fn settle_revoked_hosted_sign_in(
    conn: &mut PgConnection,
    connector: &dyn AppConnector,
    row: &HostedSignInRow,
    context: &AppContext,
) -> CleanupResult<bool> {
    if row.provider_ref.as_deref() != Some(row.provider.as_str())
        || !connector.traits().before_sign_in
    {
        return Ok(true);
    }
    let Some(sign_in) = read_hosted_sign_in(&row.metadata) else {
        tracing::warn!(
            connection_id = %row.id,
            "hosted sign-in metadata is invalid; automatic cleanup was skipped"
        );
        return Ok(false);
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let expiry_ms = match sign_in.expires_at_ms {
        Some(expires_at) => expires_at,
        None => match connector.legacy_sign_in_lifetime_ms() {
            Some(lifetime) => naive_to_unix_ms(row.updated_at) + lifetime as i64,
            None => i64::MAX,
        },
    };
    if expiry_ms > now_ms {
        return Err(CleanupError::Conflict(
            "Wait for the previous sign-in link to expire, then try again.".to_string(),
        ));
    }
    if let Some(prior_ids) = &sign_in.prior_account_ids {
        let accounts = connector
            .list_account_ids_before_sign_in(context, &row.provider)
            .await?
            .unwrap_or_default();
        let added: Vec<&String> = accounts
            .iter()
            .filter(|id| !prior_ids.contains(id))
            .collect();
        if added.len() == 1 {
            let candidate = added[0].clone();
            let scope = ConnectionScope {
                space_id: context.space_id.clone(),
                user_id: context.user_id.clone(),
                organization_id: context.organization_id.clone(),
                connector_id: row.connector_id.clone(),
                provider: row.provider.clone(),
            };
            if candidate != row.provider
                && !authorization_in_use(conn, &scope, &candidate).await?
            {
                connector
                    .revoke_ref(context, &row.provider, &candidate)
                    .await?;
            }
        }
        if added.len() > 1 {
            tracing::warn!(
                connection_id = %row.id,
                "a cancelled hosted sign-in left ambiguous authorizations"
            );
        }
    }
    sqlx::query(
        "UPDATE connections SET \"providerRef\" = NULL, \"updatedAt\" = clock_timestamp() \
         WHERE id = $1",
    )
    .bind(&row.id)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_ids_follow_ts_rules() {
        let rows = vec![
            KeptRow {
                provider: "gmail".to_string(),
                provider_ref: None,
                status: "error".to_string(),
            },
            KeptRow {
                provider: "gmail".to_string(),
                provider_ref: Some("acct-1".to_string()),
                status: "connected".to_string(),
            },
        ];
        let (keep, can) = concrete_keep_account_ids(&rows);
        assert!(can);
        assert_eq!(keep, vec!["acct-1".to_string()]);

        let mut rows = rows;
        rows[0].status = "pending".to_string();
        let (_, can) = concrete_keep_account_ids(&rows);
        assert!(!can);

        let slug = vec![KeptRow {
            provider: "gmail".to_string(),
            provider_ref: Some("gmail".to_string()),
            status: "connected".to_string(),
        }];
        let (_, can) = concrete_keep_account_ids(&slug);
        assert!(!can);
    }

    #[test]
    fn metadata_parsing_is_strict() {
        assert_eq!(
            read_hosted_sign_in(&serde_json::json!({})),
            Some(HostedSignIn::default())
        );
        let parsed = read_hosted_sign_in(&serde_json::json!({
            "priorAccountIds": ["a"],
            "expiresAt": "2030-01-02T03:04:05.000Z"
        }))
        .expect("valid");
        assert_eq!(parsed.prior_account_ids, Some(vec!["a".to_string()]));
        assert!(parsed.expires_at_ms.is_some());
        assert_eq!(read_hosted_sign_in(&serde_json::json!({"priorAccountIds": "a"})), None);
        assert_eq!(read_hosted_sign_in(&serde_json::json!({"expiresAt": "nope"})), None);
        assert_eq!(read_hosted_sign_in(&serde_json::json!([1])), None);
    }
}
