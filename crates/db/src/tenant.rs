//! Transaction-local tenant settings and a stable membership for area queries.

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

impl Tenant<'_> {
    /// Keep membership, its role, and the space's state valid through commit.
    pub async fn begin(
        self,
        pool: &PgPool,
    ) -> Result<(Transaction<'_, Postgres>, Membership), TenantError> {
        let mut tx = pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        set_tenant(&mut tx, self.space_id, self.user_id).await?;
        let membership = self
            .lock_membership(&mut tx)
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
        sqlx::query_as(concat!(
            "SELECT ",
            space_owner_role_sql!("m.role"),
            r#" AS is_owner, s."pausedAt" IS NOT NULL AS paused
               FROM spaces s JOIN space_members m
                 ON m."spaceId" = s.id AND m."organizationId" = s."organizationId"
               WHERE s.id = $1 AND m."userId" = $2 AND s."deletingAt" IS NULL
               FOR SHARE OF s, m"#,
        ))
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
