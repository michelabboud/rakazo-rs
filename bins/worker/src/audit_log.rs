//! Audit log retention and forwarding reconciler (ACC-2).
//! TS source: packages/adapters/src/webhooks/audit-forwarding.ts,
//! packages/db/src/history/retention-days.ts,
//! packages/db/src/account/audit-events.ts (prune),
//! packages/db/src/account/security-events.ts (prune).
//!
//! Pruning and forwarding are independent (F5): a failure of one is
//! logged as `audit.event.reconcile_failed` and does not stop the
//! other. Only one worker forwards at a time, held by the session
//! advisory lock `audit-log-reconciler` on a dedicated connection.

use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::PgPool;

use rakazo_adapters::AbortSignal;
use rakazo_db::audit_log::{
    RetentionTable, dto, forwarding_batch, forwarding_state, parse_retention_days, prune,
    store_forwarding_failure, store_forwarding_success,
};
use rakazo_db::system_tx::{Isolation, begin};

const SETTLE_SECS: i64 = 60;
const BATCH_SIZE: i64 = 500;
const MAX_BATCHES_PER_PASS: usize = 10;
const MAX_BACKOFF_SECS: i64 = 60 * 60;
const PRUNE_INTERVAL_SECS: i64 = 60 * 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Webhook {
    pub url: String,
    pub authorization: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditLogConfig {
    pub audit_retention_days: i64,
    pub security_retention_days: i64,
    pub webhook: Option<Webhook>,
}

impl AuditLogConfig {
    /// Read the deployment settings; a bad value refuses the start
    /// with the TS texts (P1, F1).
    pub fn from_env() -> Result<Self, String> {
        Self::parse_with(&|name| std::env::var(name).ok())
    }

    pub fn parse_with(read: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let audit_retention_days = parse_retention_days(
            "AUDIT_EVENT_RETENTION_DAYS",
            read("AUDIT_EVENT_RETENTION_DAYS").as_deref(),
            365,
        )?;
        let security_retention_days = parse_retention_days(
            "SECURITY_EVENT_RETENTION_DAYS",
            read("SECURITY_EVENT_RETENTION_DAYS").as_deref(),
            90,
        )?;
        let url = read("AUDIT_LOG_WEBHOOK_URL").unwrap_or_default();
        let url = url.trim();
        let webhook = if url.is_empty() {
            None
        } else {
            validate_webhook_url(url)?;
            let authorization = read("AUDIT_LOG_WEBHOOK_AUTHORIZATION")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            Some(Webhook {
                url: url.to_owned(),
                authorization,
            })
        };
        Ok(Self {
            audit_retention_days,
            security_retention_days,
            webhook,
        })
    }
}

/// F1: https anywhere, or http to a loopback host only.
fn validate_webhook_url(url: &str) -> Result<(), String> {
    let refused = || "AUDIT_LOG_WEBHOOK_URL must be an https URL".to_owned();
    let parsed = reqwest::Url::parse(url).map_err(|_| refused())?;
    let loopback = matches!(
        parsed.host_str(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    );
    if parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback) {
        Ok(())
    } else {
        Err(refused())
    }
}

/// The reconciler state: the config plus the last prune instant
/// (the hourly gate lives here, as in TS `createRetentionPruner`).
pub struct AuditLogWorker {
    config: AuditLogConfig,
    last_prune_at: Option<NaiveDateTime>,
}

impl AuditLogWorker {
    pub fn new(config: AuditLogConfig) -> Self {
        Self {
            config,
            last_prune_at: None,
        }
    }

    /// One pass (F5): prune when due, then forward when configured.
    /// Each half logs its own failure and carries on.
    pub async fn tick(&mut self, pool: &PgPool, http: &reqwest::Client, now: DateTime<Utc>) {
        if let Err(error) = self.prune_due(pool, now).await {
            tracing::error!(error = %error, "audit.event.reconcile_failed");
        }
        if self.config.webhook.is_some()
            && let Err(error) = self.forward(pool, http, now).await
        {
            tracing::error!(error = %error, "audit.event.reconcile_failed");
        }
    }

    async fn prune_due(&mut self, pool: &PgPool, now: DateTime<Utc>) -> Result<(), String> {
        let at = now.naive_utc();
        if self
            .last_prune_at
            .is_some_and(|last| (at - last).num_seconds() < PRUNE_INTERVAL_SECS)
        {
            return Ok(());
        }
        self.last_prune_at = Some(at);
        let mut tx = begin(pool, "prune the audit log", Isolation::ReadCommitted)
            .await
            .map_err(|error| error.to_string())?;
        let audit_cutoff = at - chrono::Duration::days(self.config.audit_retention_days);
        let removed = prune(&mut tx, RetentionTable::AuditEvents, audit_cutoff)
            .await
            .map_err(|error| error.to_string())?;
        if removed > 0 {
            tracing::info!(removed, "audit.event.pruned");
        }
        let security_cutoff = at - chrono::Duration::days(self.config.security_retention_days);
        let removed = prune(&mut tx, RetentionTable::SecurityEvents, security_cutoff)
            .await
            .map_err(|error| error.to_string())?;
        if removed > 0 {
            tracing::info!(removed, "security.event.pruned");
        }
        tx.commit().await.map_err(|error| error.to_string())
    }

    async fn forward(
        &self,
        pool: &PgPool,
        http: &reqwest::Client,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let webhook = self.config.webhook.clone().expect("webhook configured");
        let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
        let locked: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_lock(hashtextextended('audit-log-reconciler', 0))",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| error.to_string())?;
        if !locked {
            return Ok(());
        }
        let result = self.forward_pass(pool, http, &webhook, now).await;
        let _ =
            sqlx::query("SELECT pg_advisory_unlock(hashtextextended('audit-log-reconciler', 0))")
                .execute(&mut *conn)
                .await;
        result
    }

    async fn forward_pass(
        &self,
        pool: &PgPool,
        http: &reqwest::Client,
        webhook: &Webhook,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let at = now.naive_utc();
        let state = {
            let mut tx = begin(pool, "forward the audit log", Isolation::ReadCommitted)
                .await
                .map_err(|error| error.to_string())?;
            let state = forwarding_state(&mut tx)
                .await
                .map_err(|error| error.to_string())?;
            tx.commit().await.map_err(|error| error.to_string())?;
            state
        };
        if state.next_attempt_at.is_some_and(|next| next > at) {
            return Ok(());
        }
        let mut cursor = match (&state.last_created_at, &state.last_event_id) {
            (Some(created_at), Some(id)) => Some((*created_at, id.clone())),
            _ => None,
        };
        let mut failures = state.failures;
        let settled = at - chrono::Duration::seconds(SETTLE_SECS);
        for _ in 0..MAX_BATCHES_PER_PASS {
            let rows = {
                let mut tx = begin(pool, "forward the audit log", Isolation::ReadCommitted)
                    .await
                    .map_err(|error| error.to_string())?;
                let after = cursor
                    .as_ref()
                    .map(|(created_at, id)| (*created_at, id.as_str()));
                let rows = forwarding_batch(&mut tx, after, settled, BATCH_SIZE)
                    .await
                    .map_err(|error| error.to_string())?;
                tx.commit().await.map_err(|error| error.to_string())?;
                rows
            };
            if rows.is_empty() {
                return Ok(());
            }
            let last = rows
                .last()
                .map(|row| (row.created_at, row.id.clone()))
                .expect("non-empty batch");
            let short = (rows.len() as i64) < BATCH_SIZE;
            let mut body = String::new();
            for row in rows {
                body.push_str(
                    &serde_json::to_string(&dto(row)).map_err(|error| error.to_string())?,
                );
                body.push('\n');
            }
            match post(http, webhook, body).await {
                Ok(()) => {
                    let mut tx = begin(pool, "forward the audit log", Isolation::ReadCommitted)
                        .await
                        .map_err(|error| error.to_string())?;
                    store_forwarding_success(&mut tx, last.0, &last.1)
                        .await
                        .map_err(|error| error.to_string())?;
                    tx.commit().await.map_err(|error| error.to_string())?;
                    failures = 0;
                    cursor = Some(last);
                    if short {
                        return Ok(());
                    }
                }
                Err(reason) => {
                    failures += 1;
                    let delay = backoff_secs(failures);
                    let next_attempt_at = at + chrono::Duration::seconds(delay);
                    let mut tx = begin(pool, "forward the audit log", Isolation::ReadCommitted)
                        .await
                        .map_err(|error| error.to_string())?;
                    store_forwarding_failure(&mut tx, failures, next_attempt_at)
                        .await
                        .map_err(|error| error.to_string())?;
                    tx.commit().await.map_err(|error| error.to_string())?;
                    tracing::warn!(failures, reason, "audit.event.forward_failed");
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// F4 backoff: 30 s × 2^(failures−1), capped at one hour.
fn backoff_secs(failures: i32) -> i64 {
    if failures <= 1 {
        return 30;
    }
    let shift = (failures - 1).min(31) as u32;
    (30i64 << shift).min(MAX_BACKOFF_SECS)
}

/// F3: one POST of JSON Lines. The reason names the status or an
/// error class only — never a response body (F4).
async fn post(http: &reqwest::Client, webhook: &Webhook, body: String) -> Result<(), String> {
    let mut request = http
        .post(&webhook.url)
        .header("content-type", "application/x-ndjson")
        .body(body);
    if let Some(authorization) = &webhook.authorization {
        request = request.header("authorization", authorization);
    }
    match request.send().await {
        Ok(response) => {
            let status = response.status();
            let _ = response.bytes().await;
            if status.is_success() {
                Ok(())
            } else {
                Err(format!("status {}", status.as_u16()))
            }
        }
        Err(error) => Err(error_class(&error)),
    }
}

fn error_class(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "TimeoutError".to_owned()
    } else if error.is_connect() || error.is_request() {
        "TypeError".to_owned()
    } else {
        "Error".to_owned()
    }
}

/// The 30 s reconciler loop. A bad deployment setting refuses here,
/// so the worker start fails with the TS text (P1, F1). Redirects
/// are not followed and one post may take at most 10 s (F3).
pub fn spawn(pool: PgPool, stopping: AbortSignal) -> Result<tokio::task::JoinHandle<()>, String> {
    let config = AuditLogConfig::from_env()?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;
    Ok(tokio::spawn(async move {
        let mut worker = AuditLogWorker::new(config);
        while !stopping.is_aborted() {
            worker.tick(&pool, &http, Utc::now()).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !stopping.is_aborted() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(pairs: &[(&str, &str)]) -> Result<AuditLogConfig, String> {
        AuditLogConfig::parse_with(&|name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn defaults_and_webhook_gate() {
        let config = parse(&[]).unwrap();
        assert_eq!(config.audit_retention_days, 365);
        assert_eq!(config.security_retention_days, 90);
        assert!(config.webhook.is_none());
        let config = parse(&[("AUDIT_LOG_WEBHOOK_URL", " http://localhost:9000/hook ")]).unwrap();
        assert_eq!(
            config.webhook.expect("webhook").url,
            "http://localhost:9000/hook"
        );
        assert!(parse(&[("AUDIT_LOG_WEBHOOK_URL", "http://[::1]/hook")]).is_ok());
        assert!(parse(&[("AUDIT_LOG_WEBHOOK_URL", "https://hooks.example.com/x")]).is_ok());
        for bad in ["http://hooks.example.com/x", "ftp://x", "not a url"] {
            let err = parse(&[("AUDIT_LOG_WEBHOOK_URL", bad)]).unwrap_err();
            assert_eq!(err, "AUDIT_LOG_WEBHOOK_URL must be an https URL");
        }
    }

    #[test]
    fn retention_refusals_name_the_setting() {
        let err = parse(&[("SECURITY_EVENT_RETENTION_DAYS", "0")]).unwrap_err();
        assert_eq!(
            err,
            "SECURITY_EVENT_RETENTION_DAYS must be a whole number of days from 1 to 36500"
        );
        let err = parse(&[("AUDIT_EVENT_RETENTION_DAYS", "soon")]).unwrap_err();
        assert_eq!(
            err,
            "AUDIT_EVENT_RETENTION_DAYS must be a whole number of days from 1 to 36500"
        );
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_secs(1), 30);
        assert_eq!(backoff_secs(2), 60);
        assert_eq!(backoff_secs(3), 120);
        assert_eq!(backoff_secs(8), 3600);
        assert_eq!(backoff_secs(40), 3600);
    }
}
