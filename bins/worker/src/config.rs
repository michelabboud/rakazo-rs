//! TS source: ~/projects/rakazo/apps/worker/src/index.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/client.ts (`parsePositiveInteger`)
//!
//! Environment resolution for the worker. Env names are unchanged from the
//! TypeScript worker: `WAKEUP_DRIVER`, `DATABASE_URL`, `DB_POOL_MAX`,
//! `RUN_DRAIN_ENABLED`, `AGENT_RUNTIME`. The TS worker boots through
//! Graphile (`WAKEUP_DRIVER=graphile`, the default) and refuses to start
//! without `DATABASE_URL`; this port swaps Graphile for the Wave-3
//! Postgres lease queue (`PgJobQueue`, same job names and payloads) and,
//! per the Wave-5 assignment, falls back to the in-memory queue with a
//! warning when no database URL is present, so a bare `cargo run` and the
//! test harness both boot without Postgres. Store selection is
//! single-mode (review H3): the resolved kind picks Postgres or memory
//! for BOTH the queue and the run store; explicit Postgres with an
//! unreachable database is a fatal startup error, never a per-store
//! fallback.

use rakazo_db::parse_positive_integer;

/// Queue backend selected from `WAKEUP_DRIVER` + database availability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueKind {
    /// `WAKEUP_DRIVER=memory` (TS tests), or the no-database fallback.
    Memory,
    /// `WAKEUP_DRIVER=graphile` (default) with a database URL present.
    Pg,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("DB_POOL_MAX must be at least 6 for the Graphile worker")]
    PoolTooSmall,
    #[error("unknown WAKEUP_DRIVER value: {0:?} (expected graphile, postgres, or memory)")]
    UnknownWakeupDriver(String),
    #[error("unknown RAKAZO_STORE value: {0:?} (expected postgres or memory)")]
    UnknownStoreKind(String),
    #[error("conflicting storage mode: RAKAZO_STORE={store} cannot be combined with WAKEUP_DRIVER={driver}")]
    ConflictingStorageMode { store: String, driver: String },
    #[error("Postgres worker mode requires DATABASE_URL")]
    MissingDatabaseUrl,
}

/// Resolved worker configuration. Pure data built from an env getter so
/// tests never mutate the process environment.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub queue_kind: QueueKind,
    /// Set when the queue fell back to memory; logged once at boot.
    pub queue_warning: Option<String>,
    /// `DATABASE_URL`; None when unset (`TEST_DATABASE_URL` is test-only).
    pub database_url: Option<String>,
    pub pool_max: u32,
    /// TS: `process.env.RUN_DRAIN_ENABLED === "true"` (index.ts `drainRuns`).
    pub run_drain_enabled: bool,
    /// TS: `process.env.AGENT_RUNTIME === "scripted"` selects the scripted
    /// runtime; anything else selects Pi (see `crate::runtime` selection:
    /// Pi when a model key resolves, scripted-with-warning otherwise).
    pub agent_runtime_scripted: bool,
    /// Raw `AGENT_RUNTIME` value, for boot logging/selection parity.
    pub agent_runtime: Option<String>,
    pub worker_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreChoice {
    Memory,
    Postgres,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriverChoice {
    Memory,
    Graphile,
    Postgres,
}

fn parse_store_choice(raw: Option<&str>) -> Result<Option<StoreChoice>, ConfigError> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("memory") {
        return Ok(Some(StoreChoice::Memory));
    }
    if trimmed.eq_ignore_ascii_case("postgres") {
        return Ok(Some(StoreChoice::Postgres));
    }
    Err(ConfigError::UnknownStoreKind(trimmed.to_owned()))
}

fn parse_driver_choice(raw: Option<&str>) -> Result<Option<DriverChoice>, ConfigError> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("memory") {
        return Ok(Some(DriverChoice::Memory));
    }
    if trimmed.eq_ignore_ascii_case("graphile") {
        return Ok(Some(DriverChoice::Graphile));
    }
    if trimmed.eq_ignore_ascii_case("postgres") {
        return Ok(Some(DriverChoice::Postgres));
    }
    Err(ConfigError::UnknownWakeupDriver(trimmed.to_owned()))
}

/// Validates and resolves single-mode storage from `RAKAZO_STORE`,
/// `WAKEUP_DRIVER`, and `DATABASE_URL` (review H3). Rejects unknown or
/// contradictory values and refuses explicit Postgres without `DATABASE_URL`.
pub fn resolve_storage_mode(
    store: Option<&str>,
    driver: Option<&str>,
    database_url: Option<&str>,
) -> Result<(QueueKind, Option<String>), ConfigError> {
    let parsed_store = parse_store_choice(store)?;
    let parsed_driver = parse_driver_choice(driver)?;
    let has_db = database_url.is_some_and(|u| !u.trim().is_empty());

    match (parsed_store, parsed_driver) {
        (Some(StoreChoice::Postgres), Some(DriverChoice::Memory))
        | (Some(StoreChoice::Memory), Some(DriverChoice::Graphile | DriverChoice::Postgres)) => {
            return Err(ConfigError::ConflictingStorageMode {
                store: store.unwrap_or("").trim().to_owned(),
                driver: driver.unwrap_or("").trim().to_owned(),
            });
        }
        (Some(StoreChoice::Memory), _) | (None, Some(DriverChoice::Memory)) => {
            return Ok((QueueKind::Memory, None));
        }
        (Some(StoreChoice::Postgres), _)
        | (None, Some(DriverChoice::Graphile | DriverChoice::Postgres)) => {
            if !has_db {
                return Err(ConfigError::MissingDatabaseUrl);
            }
            return Ok((QueueKind::Pg, None));
        }
        (None, None) => {}
    }

    if has_db {
        Ok((QueueKind::Pg, None))
    } else {
        Ok((
            QueueKind::Memory,
            Some(
                "DATABASE_URL is not set; falling back to the in-memory job queue (jobs will not survive a restart)"
                    .to_string(),
            ),
        ))
    }
}

/// The queue choice, isolated for tests: memory driver always wins; the
/// graphile/default driver needs a database URL to select Postgres.
pub fn resolve_queue_kind(
    driver: Option<&str>,
    database_url: Option<&str>,
) -> (QueueKind, Option<String>) {
    let driver = driver.unwrap_or("").trim();
    if driver.eq_ignore_ascii_case("memory") {
        return (QueueKind::Memory, None);
    }
    match database_url {
        Some(url) if !url.trim().is_empty() => (QueueKind::Pg, None),
        _ => (
            QueueKind::Memory,
            Some(
                "WAKEUP_DRIVER=graphile (the default) but DATABASE_URL is not set; \
                 falling back to the in-memory job queue (jobs will not survive a restart)"
                    .to_string(),
            ),
        ),
    }
}

fn present(value: Option<String>) -> Option<String> {
    value
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_string())
}

fn generate_worker_id() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        let mut hex = String::with_capacity(16);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        format!("rakazo-worker-{}-{hex}", std::process::id())
    } else {
        format!("rakazo-worker-{}", std::process::id())
    }
}

impl WorkerConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_get(&|k| std::env::var(k).ok())
    }

    pub fn from_get(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let database_url = present(get("DATABASE_URL"));
        let (queue_kind, queue_warning) = resolve_storage_mode(
            get("RAKAZO_STORE").as_deref(),
            get("WAKEUP_DRIVER").as_deref(),
            database_url.as_deref(),
        )?;
        let pool_max = parse_positive_integer(get("DB_POOL_MAX").as_deref(), 8);
        // index.ts: three queue listeners plus reconciliation leadership
        // need headroom; refuse a stalled worker at boot. Only the Postgres
        // path can stall this way, so the guard follows the resolved kind.
        if queue_kind == QueueKind::Pg && pool_max < 6 {
            return Err(ConfigError::PoolTooSmall);
        }
        Ok(Self {
            queue_kind,
            queue_warning,
            database_url,
            pool_max,
            run_drain_enabled: get("RUN_DRAIN_ENABLED").as_deref() == Some("true"),
            agent_runtime_scripted: get("AGENT_RUNTIME").as_deref() == Some("scripted"),
            agent_runtime: present(get("AGENT_RUNTIME")),
            worker_id: generate_worker_id(),
        })
    }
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
    fn memory_driver_always_selects_memory() {
        let c = WorkerConfig::from_get(&env(&[
            ("WAKEUP_DRIVER", "memory"),
            ("DATABASE_URL", "postgres://u:p@h/db"),
        ]))
        .unwrap();
        assert_eq!(c.queue_kind, QueueKind::Memory);
        assert!(c.queue_warning.is_none());
    }

    #[test]
    fn graphile_with_database_url_selects_pg() {
        let c = WorkerConfig::from_get(&env(&[
            ("WAKEUP_DRIVER", "graphile"),
            ("DATABASE_URL", "postgres://u:p@h/db"),
        ]))
        .unwrap();
        assert_eq!(c.queue_kind, QueueKind::Pg);
        assert!(c.queue_warning.is_none());
    }

    #[test]
    fn default_driver_without_database_falls_back_to_memory_with_warning() {
        let c = WorkerConfig::from_get(&env(&[])).unwrap();
        assert_eq!(c.queue_kind, QueueKind::Memory);
        let warning = c.queue_warning.expect("warning recorded");
        assert!(warning.contains("DATABASE_URL"), "{warning}");
    }

    #[test]
    fn test_database_url_is_ignored_in_runtime_config() {
        let c =
            WorkerConfig::from_get(&env(&[("TEST_DATABASE_URL", "postgres://u:p@h/db")])).unwrap();
        assert_eq!(c.queue_kind, QueueKind::Memory);
        assert!(c.database_url.is_none());
        assert!(c.queue_warning.is_some());
    }

    #[test]
    fn explicit_postgres_modes_reject_missing_database_url() {
        for pairs in [
            vec![("WAKEUP_DRIVER", "graphile")],
            vec![("WAKEUP_DRIVER", "postgres")],
            vec![("RAKAZO_STORE", "postgres")],
        ] {
            let err = WorkerConfig::from_get(&env(&pairs)).unwrap_err();
            assert_eq!(err, ConfigError::MissingDatabaseUrl, "{pairs:?}");
        }
    }

    #[test]
    fn unknown_and_conflicting_storage_modes_are_rejected() {
        assert_eq!(
            WorkerConfig::from_get(&env(&[("WAKEUP_DRIVER", "redis")])).unwrap_err(),
            ConfigError::UnknownWakeupDriver("redis".to_owned())
        );
        assert_eq!(
            WorkerConfig::from_get(&env(&[("RAKAZO_STORE", "sqlite")])).unwrap_err(),
            ConfigError::UnknownStoreKind("sqlite".to_owned())
        );
        assert_eq!(
            WorkerConfig::from_get(&env(&[
                ("RAKAZO_STORE", "postgres"),
                ("WAKEUP_DRIVER", "memory"),
                ("DATABASE_URL", "postgres://u:p@h/db"),
            ]))
            .unwrap_err(),
            ConfigError::ConflictingStorageMode {
                store: "postgres".to_owned(),
                driver: "memory".to_owned(),
            }
        );
        assert_eq!(
            WorkerConfig::from_get(&env(&[
                ("RAKAZO_STORE", "memory"),
                ("WAKEUP_DRIVER", "graphile"),
            ]))
            .unwrap_err(),
            ConfigError::ConflictingStorageMode {
                store: "memory".to_owned(),
                driver: "graphile".to_owned(),
            }
        );
    }

    #[test]
    fn worker_ids_carry_distinct_random_incarnation_suffixes() {
        let a = WorkerConfig::from_get(&env(&[])).unwrap();
        let b = WorkerConfig::from_get(&env(&[])).unwrap();
        assert_ne!(a.worker_id, b.worker_id);
        assert!(a.worker_id.starts_with(&format!("rakazo-worker-{}-", std::process::id())));
    }

    #[test]
    fn pg_pool_max_guard_matches_ts_message() {
        let err = WorkerConfig::from_get(&env(&[
            ("DATABASE_URL", "postgres://u:p@h/db"),
            ("DB_POOL_MAX", "4"),
        ]))
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "DB_POOL_MAX must be at least 6 for the Graphile worker"
        );
        // The memory path never stalls on pool size, so no guard there.
        let c = WorkerConfig::from_get(&env(&[("WAKEUP_DRIVER", "memory"), ("DB_POOL_MAX", "4")]))
            .unwrap();
        assert_eq!(c.pool_max, 4);
    }

    #[test]
    fn drain_gate_is_exact_true_only() {
        for (value, expected) in [
            ("true", true),
            ("True", false),
            ("1", false),
            (" true ", false),
        ] {
            let c = WorkerConfig::from_get(&env(&[("RUN_DRAIN_ENABLED", value)])).unwrap();
            assert_eq!(c.run_drain_enabled, expected, "{value:?}");
        }
        let c = WorkerConfig::from_get(&env(&[])).unwrap();
        assert!(!c.run_drain_enabled);
    }
}
