//! Account-owned sites for the external-link prompt. TS: routes/account.ts.

use sqlx::PgPool;

use crate::{
    pg_row::new_row_id,
    tenant::{Tenant, TenantError},
};

pub struct TrustedLinkSitesRepository {
    pool: PgPool,
}

impl TrustedLinkSitesRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn list(&self, tenant: Tenant<'_>) -> Result<Vec<String>, TenantError> {
        let (mut tx, _) = tenant.begin(&self.pool).await?;
        let sites = sqlx::query_scalar(
            r#"SELECT site FROM trusted_link_sites WHERE "userId" = $1 ORDER BY site ASC"#,
        )
        .bind(tenant.user_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(sites)
    }

    pub async fn trust(&self, tenant: Tenant<'_>, site: &str) -> Result<(), TenantError> {
        let (mut tx, _) = tenant.begin(&self.pool).await?;
        sqlx::query(
            r#"INSERT INTO trusted_link_sites (id, "userId", site) VALUES ($1, $2, $3)
               ON CONFLICT ("userId", site) DO NOTHING"#,
        )
        .bind(new_row_id()?)
        .bind(tenant.user_id)
        .bind(site)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn remove(&self, tenant: Tenant<'_>, site: &str) -> Result<(), TenantError> {
        let (mut tx, _) = tenant.begin(&self.pool).await?;
        sqlx::query(r#"DELETE FROM trusted_link_sites WHERE "userId" = $1 AND site = $2"#)
            .bind(tenant.user_id)
            .bind(site)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
