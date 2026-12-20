//! Stored messaging connections on PostgreSQL (MSG-1): the
//! `MessagingConnections` reader behind the platform registry. TS
//! sources: `deployment-messaging-settings.ts` (provider configs)
//! and `messaging-installations.ts` (`activeRow`, R13). Installation
//! reads run in a system transaction with the TS reason; provider
//! and space scoping happens in SQL, before the credential opens, so
//! an ineligible row never reaches the opener (and its ciphertext
//! state cannot change the answer). Sealed values open off-thread
//! (`open_secret` runs scrypt), as in `secrets/store.rs`.

use sqlx::{PgPool, Row};

use rakazo_auth::secret_seal::open_secret;
use rakazo_core::messaging_connections::{
    MessagingConnections, MessagingConnectionsError, MessagingConnectionsFuture,
    MessagingInstallationRecord, MessagingInstallationSummary, ProviderConfigRecord,
    ciphertext_digest,
};

use crate::system_tx::{Isolation, begin};

type StoreResult<T> = Result<T, MessagingConnectionsError>;

fn unavailable<T>(_: T) -> MessagingConnectionsError {
    MessagingConnectionsError::Unavailable
}

/// PostgreSQL reader for deployment messaging connections and Slack
/// workspace installations. Inline sealed values only: a remote
/// secret reference cannot be opened here and reads as unreadable.
pub struct PgMessagingConnections {
    pool: PgPool,
    encryption_key: String,
}

impl PgMessagingConnections {
    pub fn new(pool: PgPool, encryption_key: String) -> Self {
        Self {
            pool,
            encryption_key,
        }
    }

    async fn open(&self, record_id: &str, sealed: &str) -> StoreResult<String> {
        let key = self.encryption_key.clone();
        let record_id = record_id.to_string();
        let sealed = sealed.to_string();
        tokio::task::spawn_blocking(move || open_secret(&key, &record_id, &sealed))
            .await
            .map_err(unavailable)?
            .map_err(|_| MessagingConnectionsError::Unreadable)
    }
}

/// The active-installation query (R13 joins), matched by id.
const INSTALLATION_BY_ID_SQL: &str = "SELECT i.id, i.provider, i.\"workspaceId\", i.\"workspaceName\", i.\"spaceId\", i.\"userId\", i.\"botId\", i.ciphertext FROM messaging_installations i WHERE i.provider = $1 AND ($2::text IS NULL OR i.\"spaceId\" = $2) AND EXISTS (SELECT 1 FROM bots b WHERE b.id = i.\"botId\" AND b.\"spaceId\" = i.\"spaceId\" AND b.\"userId\" = i.\"userId\" AND b.\"archivedAt\" IS NULL) AND EXISTS (SELECT 1 FROM space_members m WHERE m.\"spaceId\" = i.\"spaceId\" AND m.\"userId\" = i.\"userId\") AND i.id = $3";
/// The same query, matched by workspace.
const INSTALLATION_BY_WORKSPACE_SQL: &str = "SELECT i.id, i.provider, i.\"workspaceId\", i.\"workspaceName\", i.\"spaceId\", i.\"userId\", i.\"botId\", i.ciphertext FROM messaging_installations i WHERE i.provider = $1 AND ($2::text IS NULL OR i.\"spaceId\" = $2) AND EXISTS (SELECT 1 FROM bots b WHERE b.id = i.\"botId\" AND b.\"spaceId\" = i.\"spaceId\" AND b.\"userId\" = i.\"userId\" AND b.\"archivedAt\" IS NULL) AND EXISTS (SELECT 1 FROM space_members m WHERE m.\"spaceId\" = i.\"spaceId\" AND m.\"userId\" = i.\"userId\") AND i.\"workspaceId\" = $3";

impl PgMessagingConnections {
    async fn installation(
        &self,
        sql: &'static str,
        provider: &str,
        space_id: Option<&str>,
        match_value: &str,
    ) -> StoreResult<Option<MessagingInstallationRecord>> {
        let mut tx = begin(
            &self.pool,
            "resolve verified messaging installation",
            Isolation::ReadCommitted,
        )
        .await
        .map_err(unavailable)?;
        let row = sqlx::query(sql)
            .bind(provider)
            .bind(space_id)
            .bind(match_value)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        let Some(row) = row else { return Ok(None) };
        let sealed: String = row.try_get("ciphertext").map_err(unavailable)?;
        let id: String = row.try_get("id").map_err(unavailable)?;
        let credential = self.open(&id, &sealed).await?;
        Ok(Some(MessagingInstallationRecord {
            id,
            provider: row.try_get("provider").map_err(unavailable)?,
            workspace_id: row.try_get("workspaceId").map_err(unavailable)?,
            workspace_name: row.try_get("workspaceName").map_err(unavailable)?,
            space_id: row.try_get("spaceId").map_err(unavailable)?,
            user_id: row.try_get("userId").map_err(unavailable)?,
            bot_id: row.try_get("botId").map_err(unavailable)?,
            credential,
            ciphertext_digest: ciphertext_digest(&sealed),
        }))
    }
}

impl MessagingConnections for PgMessagingConnections {
    fn provider_config<'a>(
        &'a self,
        provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Option<ProviderConfigRecord>> {
        Box::pin(async move {
            let row_id = format!("messaging-{provider}");
            let row =
                sqlx::query(r#"SELECT ciphertext FROM integration_provider_configs WHERE id = $1"#)
                    .bind(&row_id)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(unavailable)?;
            let Some(row) = row else { return Ok(None) };
            let sealed: String = row.try_get("ciphertext").map_err(unavailable)?;
            let record_id = format!("integration-provider:{row_id}");
            let plaintext = self.open(&record_id, &sealed).await?;
            Ok(Some(ProviderConfigRecord {
                plaintext,
                ciphertext_digest: ciphertext_digest(&sealed),
            }))
        })
    }

    fn installation_by_id<'a>(
        &'a self,
        id: &'a str,
        provider: &'a str,
        space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async move {
            self.installation(INSTALLATION_BY_ID_SQL, provider, space_id, id)
                .await
        })
    }

    fn installation_by_workspace<'a>(
        &'a self,
        provider: &'a str,
        workspace_id: &'a str,
        space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async move {
            self.installation(
                INSTALLATION_BY_WORKSPACE_SQL,
                provider,
                space_id,
                workspace_id,
            )
            .await
        })
    }

    fn installations<'a>(
        &'a self,
        provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Vec<MessagingInstallationSummary>> {
        Box::pin(async move {
            let mut tx = begin(
                &self.pool,
                "list messaging workspaces",
                Isolation::ReadCommitted,
            )
            .await
            .map_err(unavailable)?;
            let rows = sqlx::query(
                r#"SELECT id, provider, "workspaceId", "workspaceName", "spaceId",
                          "userId", "botId"
                   FROM messaging_installations
                   WHERE provider = $1
                   ORDER BY "createdAt" ASC, id ASC"#,
            )
            .bind(provider)
            .fetch_all(&mut *tx)
            .await
            .map_err(unavailable)?;
            tx.commit().await.map_err(unavailable)?;
            rows.iter()
                .map(|row| {
                    Ok(MessagingInstallationSummary {
                        id: row.try_get("id").map_err(unavailable)?,
                        provider: row.try_get("provider").map_err(unavailable)?,
                        workspace_id: row.try_get("workspaceId").map_err(unavailable)?,
                        workspace_name: row.try_get("workspaceName").map_err(unavailable)?,
                        space_id: row.try_get("spaceId").map_err(unavailable)?,
                        user_id: row.try_get("userId").map_err(unavailable)?,
                        bot_id: row.try_get("botId").map_err(unavailable)?,
                    })
                })
                .collect::<Result<Vec<_>, MessagingConnectionsError>>()
        })
    }
}
