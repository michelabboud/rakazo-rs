//! TS source: ~/projects/rakazo/packages/db/src/database/transaction-retry.ts
//! TS source: ~/projects/rakazo/packages/db/src/spaces/organization-members.ts (advisory lock form)
//!
//! Cross-space transactions: a transaction that row security does not
//! narrow, for work that legitimately spans spaces (the ORG-1
//! foundation step in docs/plans/muse/00-common.md).

use sqlx::{ConnectOptions, PgConnection, PgPool, Postgres, Transaction};

use crate::row_security::{DbContext, LOCAL_SETTINGS_SQL, rls_bypass_key, settings_for};

/// Whole-operation attempts for a conflicting transaction, commit included.
pub const MAX_ATTEMPTS: usize = 3;

/// Isolation level for a system transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// `BEGIN ISOLATION LEVEL READ COMMITTED`.
    ReadCommitted,
    /// `BEGIN ISOLATION LEVEL REPEATABLE READ`.
    RepeatableRead,
    /// `BEGIN ISOLATION LEVEL SERIALIZABLE`.
    Serializable,
}

impl Isolation {
    pub(crate) fn begin_sql(self) -> &'static str {
        match self {
            Isolation::ReadCommitted => "BEGIN ISOLATION LEVEL READ COMMITTED",
            Isolation::RepeatableRead => "BEGIN ISOLATION LEVEL REPEATABLE READ",
            Isolation::Serializable => "BEGIN ISOLATION LEVEL SERIALIZABLE",
        }
    }
}

/// True for a serialization failure (40001) or deadlock (40P01), including
/// one reported at commit: the whole operation may run again.
pub fn is_conflict(error: &sqlx::Error) -> bool {
    is_conflict_code(error.as_database_error().and_then(|db| db.code()).as_deref())
}

fn is_conflict_code(code: Option<&str>) -> bool {
    matches!(code, Some("40001" | "40P01"))
}

/// Take the transaction-scoped advisory lock on `name`, held to the end of
/// the transaction. Same statement form as TS, so both servers exclude
/// each other on the same name.
pub async fn lock_name(tx: &mut PgConnection, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// The shared form (TS `pg_advisory_xact_lock_shared`):
/// held until the transaction ends, so an exclusive
/// taker (a deletion claim, a pause) either committed
/// first and is seen by the caller or waits for it.
pub async fn lock_name_shared(tx: &mut PgConnection, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1::text, 0))")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Begin a system transaction: row security does not narrow it, so every
/// query on it must itself name the user, space or organization.
///
/// Order: BEGIN at `isolation`, the system context through
/// [`LOCAL_SETTINGS_SQL`] with this pool's bypass key, UTC as the local
/// time zone, then proof that the bypass took effect. Databases without
/// TS policies have no `app_rls_bypass()` to prove it with; there the
/// settings above already took effect, following the guarded probe in
/// `set_workspace_system` (bins/api). Where the function exists, a false
/// result is a configuration error.
/// Apply the system context (settings plus UTC) transaction-locally
/// on a transaction the caller began itself, for shapes [`begin`]
/// does not offer (a repeatable-read read-only snapshot). The bypass
/// proof stays with [`begin`]; callers here do not touch the audited
/// tables the proof samples.
pub async fn apply_system_context(
    tx: &mut PgConnection,
    connection_url: &str,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let context = DbContext::system(reason);
    let key = rls_bypass_key(Some(connection_url));
    let settings = settings_for(Some(&context), &key);
    let [space_id, user_id, bypass, bypass_key] = settings.params();
    sqlx::query(LOCAL_SETTINGS_SQL)
        .bind(space_id)
        .bind(user_id)
        .bind(bypass)
        .bind(bypass_key)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await?;
    Ok(())
}

pub async fn begin<'pool>(
    pool: &'pool PgPool,
    reason: &str,
    isolation: Isolation,
) -> Result<Transaction<'pool, Postgres>, sqlx::Error> {
    let mut tx = pool.begin_with(isolation.begin_sql()).await?;
    apply_system_context(
        &mut tx,
        pool.connect_options().to_url_lossy().as_str(),
        reason,
    )
    .await?;
    // Proof is owed only where row security actually narrows this caller
    // (an owner role with no FORCE ROW LEVEL sees the rows anyway); the
    // guarded shape follows set_workspace_system (bins/api).
    let restricted: bool = sqlx::query_scalar(
        r#"SELECT to_regprocedure('app_rls_bypass()') IS NOT NULL
            AND EXISTS (SELECT 1 FROM unnest($1::text[]) AS rls_table(name)
                        WHERE row_security_active(rls_table.name))"#,
    )
    .bind(["audit_events", "security_events"].to_vec())
    .fetch_one(&mut *tx)
    .await?;
    if restricted {
        let bypassed: bool = sqlx::query_scalar("SELECT app_rls_bypass()")
            .fetch_one(&mut *tx)
            .await?;
        if !bypassed {
            return Err(sqlx::Error::Configuration(
                "system transaction requires the database system context".into(),
            ));
        }
    }
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_codes() {
        assert!(is_conflict_code(Some("40001")));
        assert!(is_conflict_code(Some("40P01")));
        assert!(!is_conflict_code(Some("23505")));
        assert!(!is_conflict_code(None));
    }

    #[test]
    fn isolation_levels_are_distinct_begin_statements() {
        let read_committed = Isolation::ReadCommitted.begin_sql();
        let serializable = Isolation::Serializable.begin_sql();
        assert_ne!(read_committed, serializable);
        assert!(read_committed.contains("READ COMMITTED"));
        assert!(serializable.contains("SERIALIZABLE"));
    }
}
