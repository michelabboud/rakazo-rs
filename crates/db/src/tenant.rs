//! Transaction-local tenant settings and membership checks for area queries.

use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::row_security::{DbContext, LOCAL_SETTINGS_SQL, settings_for};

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

#[derive(sqlx::FromRow)]
pub struct Membership {
    pub is_owner: bool,
    pub paused: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum TenantError {
    #[error("no active space membership")]
    NoMembership,
    #[error("the space is paused")]
    Paused,
    #[error("tenant database operation failed")]
    Database(#[from] sqlx::Error),
}

/// Tenant rows the caller will update without changing their keys.
#[derive(Clone, Copy)]
pub enum TenantUpdate {
    Space,
    Membership,
    SpaceAndMembership,
}

#[derive(Clone, Copy)]
enum MembershipLock {
    Read,
    Share,
    Update(TenantUpdate),
}

impl MembershipLock {
    fn clauses(self) -> (&'static str, &'static str) {
        match self {
            Self::Read => ("", ""),
            Self::Share => ("FOR SHARE", "FOR SHARE"),
            Self::Update(TenantUpdate::Space) => ("FOR NO KEY UPDATE", "FOR SHARE"),
            Self::Update(TenantUpdate::Membership) => ("FOR SHARE", "FOR NO KEY UPDATE"),
            Self::Update(TenantUpdate::SpaceAndMembership) => {
                ("FOR NO KEY UPDATE", "FOR NO KEY UPDATE")
            }
        }
    }
}

impl Tenant<'_> {
    /// Check access without locking tenant rows. Allows idempotent lazy inserts.
    pub async fn read(
        self,
        pool: &PgPool,
    ) -> Result<(Transaction<'_, Postgres>, Membership), TenantError> {
        self.begin_with(pool, MembershipLock::Read).await
    }

    /// Keep membership, its role, and the space's state valid through commit.
    pub async fn begin(
        self,
        pool: &PgPool,
    ) -> Result<(Transaction<'_, Postgres>, Membership), TenantError> {
        self.begin_with(pool, MembershipLock::Share).await
    }

    /// Acquire the update lock up front for the space, the actor's membership, or both.
    pub async fn begin_update(
        self,
        pool: &PgPool,
        rows: TenantUpdate,
    ) -> Result<(Transaction<'_, Postgres>, Membership), TenantError> {
        self.begin_with(pool, MembershipLock::Update(rows)).await
    }

    async fn begin_with(
        self,
        pool: &PgPool,
        lock: MembershipLock,
    ) -> Result<(Transaction<'_, Postgres>, Membership), TenantError> {
        let mut tx = pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        set_tenant(&mut tx, self.space_id, self.user_id).await?;
        let membership = self
            .membership(&mut tx, lock)
            .await?
            .ok_or(TenantError::NoMembership)?;
        if membership.paused {
            return Err(TenantError::Paused);
        }
        // Existing Prisma columns can store UTC wall time without a time zone.
        sqlx::query("SET LOCAL TIME ZONE 'UTC'")
            .execute(&mut *tx)
            .await?;
        Ok((tx, membership))
    }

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
                       SELECT s.id, s."organizationId", s."pausedAt" FROM spaces s
                       WHERE s.id = $1 AND s."deletingAt" IS NULL
                         AND EXISTS (
                             SELECT 1 FROM space_members m
                             WHERE m."spaceId" = s.id AND m."organizationId" = s."organizationId"
                               AND m."userId" = $2
                         )
                       {0}
                   )
                   SELECT "#,
                space_owner_role_sql!("m.role"),
                r#" AS is_owner, s."pausedAt" IS NOT NULL AS paused
                   FROM active_space s JOIN LATERAL (
                       SELECT m.role FROM space_members m
                       WHERE m."spaceId" = s.id AND m."organizationId" = s."organizationId"
                         AND m."userId" = $2
                       {1}
                   ) m ON true"#,
            ),
            space_lock, member_lock,
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(self.space_id)
            .bind(self.user_id)
            .fetch_optional(conn)
            .await
    }
}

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
