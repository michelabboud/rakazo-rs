//! TS source: ~/projects/rakazo/packages/db/src/database/client.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/database-access.ts
//!
//! Three-role pool split, mirroring `createPool`/`createDb` (client.ts) and
//! `databaseUrls` (database-access.ts) with env names unchanged:
//! - app role: `DATABASE_URL` (runtime login, RLS-enforced)
//! - migration owner: `DATABASE_MIGRATION_URL`, else `DATABASE_URL`
//! - realtime: `REALTIME_DATABASE_URL`, else `DATABASE_URL` (long-lived
//!   LISTEN connections bypassing poolers), from apps/api/src/env.ts.

use std::str::FromStr;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::error::{DbError, Result};

/// client.ts `DEFAULT_POOL_MAX`.
pub const DEFAULT_POOL_MAX: u32 = 4;
/// apps/api app.ts: `parsePositiveInteger(process.env.DB_POOL_MAX, 8)`.
pub const DEFAULT_DB_POOL_MAX: u32 = 8;
/// database-access.ts `RUNTIME_ROLE`.
pub const RUNTIME_ROLE: &str = "rakazo_app";
/// database-access.ts `SINGLE_DATABASE_URL_WARNING`.
pub const SINGLE_DATABASE_URL_WARNING: &str = "DATABASE_URL is used for both migrations and the app, so row-level security is not enforced. Set DATABASE_MIGRATION_URL to the owner role and DATABASE_URL to a runtime login (docs/self-host-configuration.md#database-roles).";

/// Mirrors database-access.ts `DatabaseUrls`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseUrls {
    /// What the API and worker connect with (`DATABASE_URL`).
    pub app_url: String,
    /// `DATABASE_MIGRATION_URL`, else `DATABASE_URL`.
    pub migration_url: String,
    /// `REALTIME_DATABASE_URL`, else `DATABASE_URL`.
    pub realtime_url: String,
    /// False when migrations and the app share one login (policies bypassed).
    pub separate: bool,
}

/// database-access.ts `loginOf`: percent-decoded URL username.
pub fn login_of(url: &str) -> String {
    percent_decode(
        url.split("://")
            .nth(1)
            .unwrap_or("")
            .split('@')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or(""),
    )
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// database-access.ts `databaseUrls(env)`.
pub fn database_urls(get: &dyn Fn(&str) -> Option<String>) -> Result<DatabaseUrls> {
    let url = get("DATABASE_URL")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .ok_or(DbError::MissingEnv("DATABASE_URL"))?;
    let migration_url = get("DATABASE_MIGRATION_URL")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| url.clone());
    let realtime_url = get("REALTIME_DATABASE_URL")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| url.clone());
    let separate = login_of(&url) != login_of(&migration_url);
    Ok(DatabaseUrls {
        app_url: url,
        migration_url,
        realtime_url,
        separate,
    })
}

/// client.ts `parsePositiveInteger`.
pub fn parse_positive_integer(value: Option<&str>, fallback: u32) -> u32 {
    value
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(fallback)
}

/// `DB_POOL_MAX` with the API default of 8.
pub fn db_pool_max(get: &dyn Fn(&str) -> Option<String>) -> u32 {
    parse_positive_integer(get("DB_POOL_MAX").as_deref(), DEFAULT_DB_POOL_MAX)
}

impl DatabaseUrls {
    /// Read the live process environment (env names unchanged).
    pub fn from_env() -> Result<Self> {
        database_urls(&|k| std::env::var(k).ok())
    }

    /// App pool (`DATABASE_URL`) — client.ts `createPool` defaults:
    /// max 4 unless overridden, 10s check-out timeout, idle connections kept.
    pub async fn app_pool(
        &self,
        pool_max: Option<u32>,
        application_name: Option<&str>,
    ) -> Result<sqlx::PgPool> {
        connect(
            &self.app_url,
            pool_max.unwrap_or(DEFAULT_POOL_MAX),
            application_name,
        )
        .await
    }

    /// Migration-owner pool (`DATABASE_MIGRATION_URL` else `DATABASE_URL`).
    pub async fn migration_pool(&self, pool_max: Option<u32>) -> Result<sqlx::PgPool> {
        connect(
            &self.migration_url,
            pool_max.unwrap_or(DEFAULT_POOL_MAX),
            Some("rakazo-migrate"),
        )
        .await
    }

    /// Realtime pool (`REALTIME_DATABASE_URL` else `DATABASE_URL`); small
    /// fixed pool for long-lived LISTEN connections.
    pub async fn realtime_pool(&self) -> Result<sqlx::PgPool> {
        connect(&self.realtime_url, 2, Some("rakazo-realtime")).await
    }
}

async fn connect(url: &str, max: u32, application_name: Option<&str>) -> Result<sqlx::PgPool> {
    let mut opts = PgConnectOptions::from_str(url)
        .map_err(|e| DbError::InvalidUrl(sqlx::Error::Configuration(e.into())))?;
    if let Some(name) = application_name {
        opts = opts.application_name(name);
    }
    let pool = PgPoolOptions::new()
        .max_connections(max)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(10))
        .idle_timeout(None) // idleTimeoutMillis: 0 — never evict idle clients
        .connect_with(opts)
        .await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| m.get(k).cloned()
    }
    #[test]
    fn urls_require_database_url() {
        assert!(matches!(
            database_urls(&env(&[])),
            Err(DbError::MissingEnv("DATABASE_URL"))
        ));
        assert!(matches!(
            database_urls(&env(&[("DATABASE_URL", "  ")])),
            Err(DbError::MissingEnv("DATABASE_URL"))
        ));
    }
    #[test]
    fn urls_fallbacks_and_separate() {
        let u = database_urls(&env(&[("DATABASE_URL", "postgres://rakazo_app:p@h/db")])).unwrap();
        assert_eq!(u.app_url, "postgres://rakazo_app:p@h/db");
        assert_eq!(u.migration_url, u.app_url);
        assert_eq!(u.realtime_url, u.app_url);
        assert!(!u.separate);
        let u = database_urls(&env(&[
            ("DATABASE_URL", "postgres://rakazo_app:p@h/db"),
            ("DATABASE_MIGRATION_URL", "postgres://owner:p@h/db"),
            ("REALTIME_DATABASE_URL", "postgres://rt:p@h/db"),
        ]))
        .unwrap();
        assert!(u.separate);
        assert_eq!(u.migration_url, "postgres://owner:p@h/db");
        assert_eq!(u.realtime_url, "postgres://rt:p@h/db");
    }
    #[test]
    fn login_percent_decoded() {
        assert_eq!(login_of("postgres://user%40dom:p%40ss@h/db"), "user@dom");
    }
    #[test]
    fn pool_max_parsing() {
        assert_eq!(parse_positive_integer(None, 4), 4);
        assert_eq!(parse_positive_integer(Some("12"), 4), 12);
        assert_eq!(parse_positive_integer(Some("0"), 4), 4);
        assert_eq!(parse_positive_integer(Some("-1"), 4), 4);
        assert_eq!(parse_positive_integer(Some("x"), 4), 4);
        assert_eq!(db_pool_max(&env(&[])), 8);
        assert_eq!(db_pool_max(&env(&[("DB_POOL_MAX", "16")])), 16);
    }
}
