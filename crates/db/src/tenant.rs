//! Transaction-local tenant settings and membership checks for area queries.
//!
//! The tenant transaction entry point in docs/plans/muse/00-common.md:
//! [`Tenant::read`] takes a REPEATABLE READ READ ONLY snapshot for pure
//! reads; [`Tenant::begin`] takes the caller's isolation level and
//! shares the space and membership row locks to commit, so pause,
//! deletion and membership changes cannot slip in mid-work.

use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::row_security::{DbContext, LOCAL_SETTINGS_SQL, settings_for};
use crate::system_tx::Isolation;

/// Better Auth can assign several comma-separated roles to one member.
#[macro_export]
macro_rules! space_owner_role_sql {
    ($role:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM regexp_split_to_table(",
            $role,
            ", ',') AS assigned(value) WHERE assigned.value ~ '^[[:space:]]*owner[[:space:]]*$')"
        )
    };
}

#[derive(Clone, Copy)]
pub struct Tenant<'a> {
    pub space_id: &'a str,
    pub user_id: &'a str,
}

/// The actor's membership and the space state inside a tenant transaction.
#[derive(sqlx::FromRow)]
pub struct Membership {
    pub is_owner: bool,
    pub paused: bool,
    pub deleting: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum TenantError {
    #[error("no active space membership")]
    NoMembership,
    #[error("the space is paused")]
    Paused,
    /// The space is being deleted; the API answers 409 (TS
    /// `deletingSpace` refusal), distinct from a missing membership.
    #[error("the space is being deleted")]
    Deleting,
    #[error("tenant database operation failed")]
    Database(#[from] sqlx::Error),
}

#[derive(Clone, Copy)]
enum MembershipLock {
    Read,
    Share,
}

impl MembershipLock {
    fn clauses(self) -> (&'static str, &'static str) {
        match self {
            Self::Read => ("", ""),
            Self::Share => ("FOR SHARE", "FOR SHARE"),
        }
    }
}

impl Tenant<'_> {
    /// One REPEATABLE READ READ ONLY snapshot transaction: tenant
    /// settings, membership and pause/deleting checks, no row locks.
    pub async fn read(
        self,
        pool: &PgPool,
    ) -> Result<(Transaction<'_, Postgres>, Membership), TenantError> {
        self.begin_with(
            pool,
            "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
            MembershipLock::Read,
        )
        .await
    }

    /// A tenant transaction at `isolation` that shares the space and
    /// membership locks to commit, keeping membership, role and the
    /// space's state valid through the caller's work.
    pub async fn begin(
        self,
        pool: &PgPool,
        isolation: Isolation,
    ) -> Result<(Transaction<'_, Postgres>, Membership), TenantError> {
        self.begin_with(pool, isolation.begin_sql(), MembershipLock::Share)
            .await
    }

    /// A tenant transaction at `isolation` whose membership check
    /// takes no row locks. For callers that lock the member row
    /// `FOR UPDATE` themselves (TS `lockSpaceSettings`): sharing
    /// that row first would deadlock the upgrade against a
    /// concurrent writer doing the same.
    pub async fn begin_write(
        self,
        pool: &PgPool,
        isolation: Isolation,
    ) -> Result<(Transaction<'_, Postgres>, Membership), TenantError> {
        self.begin_with(pool, isolation.begin_sql(), MembershipLock::Read)
            .await
    }

    async fn begin_with<'pool>(
        self,
        pool: &'pool PgPool,
        begin_sql: &'static str,
        lock: MembershipLock,
    ) -> Result<(Transaction<'pool, Postgres>, Membership), TenantError> {
        let mut tx = pool.begin_with(begin_sql).await?;
        set_tenant(&mut tx, self.space_id, self.user_id).await?;
        let membership = self
            .membership(&mut tx, lock)
            .await?
            .ok_or(TenantError::NoMembership)?;
        if membership.deleting {
            return Err(TenantError::Deleting);
        }
        if membership.paused {
            return Err(TenantError::Paused);
        }
        // Existing Prisma columns can store UTC wall time without a time zone.
        sqlx::query("SET LOCAL TIME ZONE 'UTC'")
            .execute(&mut *tx)
            .await?;
        Ok((tx, membership))
    }

    /// Re-check membership inside an existing transaction, sharing the
    /// space and membership locks to its commit.
    pub async fn lock_membership(
        self,
        conn: &mut PgConnection,
    ) -> Result<Option<Membership>, sqlx::Error> {
        self.membership(conn, MembershipLock::Share).await
    }

    async fn membership(
        self,
        conn: &mut PgConnection,
        lock: MembershipLock,
    ) -> Result<Option<Membership>, sqlx::Error> {
        let (space_lock, member_lock) = lock.clauses();
        // The lateral check takes the member lock only after reading the locked space.
        let sql = format!(
            concat!(
                r#"WITH active_space AS MATERIALIZED (
                       SELECT s.id, s."organizationId", s."pausedAt", s."deletingAt" FROM spaces s
                       WHERE s.id = $1
                         AND EXISTS (
                             SELECT 1 FROM space_members m
                             WHERE m."spaceId" = s.id AND m."organizationId" = s."organizationId"
                               AND m."userId" = $2
                         )
                       {0}
                   )
                   SELECT "#,
                space_owner_role_sql!("m.role"),
                r#" AS is_owner, s."pausedAt" IS NOT NULL AS paused,
                      s."deletingAt" IS NOT NULL AS deleting
                   FROM active_space s JOIN LATERAL (
                       SELECT m.role FROM space_members m
                       WHERE m."spaceId" = s.id AND m."organizationId" = s."organizationId"
                         AND m."userId" = $2
                       {1}
                   ) m ON true"#,
            ),
            space_lock, member_lock,
        );
        sqlx::query_as::<_, Membership>(sqlx::AssertSqlSafe(sql))
            .bind(self.space_id)
            .bind(self.user_id)
            .fetch_optional(conn)
            .await
    }
}

/// Apply the tenant row-security settings transaction-locally.
pub async fn set_tenant(
    tx: &mut Transaction<'_, Postgres>,
    space_id: &str,
    user_id: &str,
) -> Result<(), sqlx::Error> {
    let context = DbContext::tenant(space_id, user_id);
    let settings = settings_for(Some(&context), "");
    let [space, user, bypass, key] = settings.params();
    sqlx::query(LOCAL_SETTINGS_SQL)
        .bind(space)
        .bind(user)
        .bind(bypass)
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
