//! Same-person duplicate detection (CON-11 D1): TS
//! `apps/api/src/integrations/connection-identity.ts`
//! (`findDuplicateAccount`). Only a connector that can
//! tell identities apart participates; a lookup failure
//! means "wait", never "no duplicate".

use sqlx::PgConnection;

use super::cleanup::CleanupError;
use super::provider::{AppConnector, AppContext};
use super::scope::ConnectionScope;

/// What the duplicate check answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DuplicateOutcome {
    /// No sibling is the same person (or no identity for
    /// the new account).
    None,
    /// The identity lookup failed; the poll waits (D1).
    Retry,
    /// This connected sibling is the same person.
    Found(String),
}

/// Find a connected sibling row whose saved account is
/// the same person as `account_id` (D1). The sibling
/// provider match is case-insensitive, as in TS.
pub async fn find_duplicate_account(
    conn: &mut PgConnection,
    connector: &dyn AppConnector,
    scope: &ConnectionScope,
    current_id: &str,
    account_id: &str,
    context: &AppContext,
) -> Result<DuplicateOutcome, CleanupError> {
    if !connector.traits().identity_lookup {
        return Ok(DuplicateOutcome::None);
    }
    let owner = scope.owner();
    let binds = owner.condition_binds();
    let sql = format!(
        "SELECT id, provider, \"providerRef\" FROM connections WHERE {} \
           AND \"connectorId\" = ${} AND provider ILIKE ${} \
           AND status = 'connected' AND id <> ${}",
        owner.condition_sql(),
        binds.len() + 1,
        binds.len() + 2,
        binds.len() + 3,
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    let rows = query
        .bind(&scope.connector_id)
        .bind(&scope.provider)
        .bind(current_id)
        .fetch_all(&mut *conn)
        .await?;
    use sqlx::Row;
    struct Candidate {
        id: String,
        reference: String,
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for row in &rows {
        let provider: String = row.try_get("provider").unwrap_or_default();
        let reference: Option<String> = row.try_get("providerRef").ok().flatten();
        if let Some(reference) = reference
            && reference != provider
            && reference != account_id
        {
            candidates.push(Candidate {
                id: row.try_get("id").unwrap_or_default(),
                reference,
            });
        }
    }
    let prepared = connector
        .prepare_account_identity_lookup(context, &scope.provider)
        .await;
    let identity = match &prepared {
        Ok(Some(lookup)) => lookup(account_id.to_string()).await,
        Ok(None) => {
            connector
                .connected_account_identity(context, &scope.provider, account_id)
                .await
        }
        Err(error) => Err(error.clone()),
    };
    let identity = match identity {
        Ok(Some(identity)) => identity,
        Ok(None) => return Ok(DuplicateOutcome::None),
        Err(error) => {
            tracing::warn!(
                connection_id = %current_id,
                error = %error,
                "connections.complete could not verify account identity"
            );
            return Ok(DuplicateOutcome::Retry);
        }
    };
    for candidate in &candidates {
        let other = match &prepared {
            Ok(Some(lookup)) => lookup(candidate.reference.clone()).await,
            _ => {
                connector
                    .connected_account_identity(
                        context,
                        &scope.provider,
                        &candidate.reference,
                    )
                    .await
            }
        };
        match other {
            Ok(Some(other)) if other == identity => {
                return Ok(DuplicateOutcome::Found(candidate.id.clone()));
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    connection_id = %current_id,
                    error = %error,
                    "connections.complete could not verify account identity"
                );
                return Ok(DuplicateOutcome::Retry);
            }
        }
    }
    Ok(DuplicateOutcome::None)
}
