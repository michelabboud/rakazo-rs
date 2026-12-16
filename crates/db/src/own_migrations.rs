//! Rust-owned migration steps and the currency check (OPS-2 S1, M6).
//!
//! From now on Rust owns the schema. Steps are files
//! `crates/db/migrations/NNNN_name.sql`, listed in
//! [`shipped_migrations`]. Until the owner declares the way back
//! closed (OPS-21), a step only adds: no drop, no rename, no new
//! NOT NULL without default, no changed meaning.

use std::collections::HashSet;

use sqlx::{PgPool, Row as _};

use crate::deferred::is_deferred;
use crate::error::Result;
use crate::migrate::{BASE_MIGRATION_NAME, LIST_APPLIED_SQL, Migration, base_migrations};
use crate::schema_export::BASE_SCHEMA_SQL;

const RUST_TABLES_SQL: &str = include_str!("../migrations/0010_rust_tables.sql");
const QUEUE_TRIGGERS_SQL: &str = include_str!("../migrations/0011_queue_triggers.sql");

/// Every migration this release ships, in name order: the TS-made base
/// (`0001_base`) followed by Rust's own additive steps.
pub fn shipped_migrations() -> Vec<Migration> {
    let mut shipped = base_migrations();
    shipped.push(Migration::new("0010_rust_tables", RUST_TABLES_SQL));
    shipped.push(Migration::new("0011_queue_triggers", QUEUE_TRIGGERS_SQL));
    shipped
}

/// What [`ensure_current`] found recorded against what this release
/// ships: `missing` blocks startup, `unknown` only warns (M6), so the
/// previous release keeps running beside the next one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CurrencyCheck {
    /// Shipped steps (deferred ones excepted) with no recorded row.
    pub missing: Vec<String>,
    /// Recorded steps this release does not know.
    pub unknown: Vec<String>,
}

impl CurrencyCheck {
    /// The M6 refusal text, when steps are missing.
    pub fn refusal(&self) -> Option<String> {
        if self.missing.is_empty() {
            None
        } else {
            Some(format!(
                "The database is not up to date: run rakazo_migrate first (missing: {}).",
                self.missing.join(", ")
            ))
        }
    }
}

/// Read `rakazo_schema_migrations` and compare it with the shipped
/// list. A database without the table is missing everything. Runs on
/// the caller's pool; the runtime login holds SELECT on the table (R4).
pub async fn ensure_current(pool: &PgPool) -> Result<CurrencyCheck> {
    let shipped = shipped_migrations();
    let table_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.\"rakazo_schema_migrations\"') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    let mut recorded: HashSet<String> = HashSet::new();
    if table_exists {
        let rows = sqlx::query(LIST_APPLIED_SQL).fetch_all(pool).await?;
        for row in &rows {
            let name: String = row.try_get("name")?;
            recorded.insert(name);
        }
    }
    let shipped_names: HashSet<&str> = shipped.iter().map(|m| m.name.as_str()).collect();
    let missing = shipped
        .iter()
        .filter(|m| !recorded.contains(&m.name) && !is_deferred(&m.sql))
        .map(|m| m.name.clone())
        .collect();
    let mut unknown: Vec<String> = recorded
        .iter()
        .filter(|name| !shipped_names.contains(name.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    Ok(CurrencyCheck { missing, unknown })
}

/// The base step on its own, schema and name (adopt's T2 records it).
pub fn base_migration() -> Migration {
    debug_assert_eq!(shipped_migrations()[0].name, BASE_MIGRATION_NAME);
    Migration::new(BASE_MIGRATION_NAME, BASE_SCHEMA_SQL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_list_is_base_then_rust_steps_in_order() {
        let shipped = shipped_migrations();
        let names: Vec<&str> = shipped.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["0001_base", "0010_rust_tables", "0011_queue_triggers"]
        );
        assert_eq!(shipped[0].sql, BASE_SCHEMA_SQL);
        assert!(shipped[1].sql.contains("rakazo_jobs"));
        assert!(shipped[2].sql.contains("schedule_run_reply_delivery"));
    }

    #[test]
    fn refusal_names_the_missing_steps() {
        let check = CurrencyCheck {
            missing: vec!["0010_rust_tables".to_owned()],
            unknown: Vec::new(),
        };
        assert_eq!(
            check.refusal().as_deref(),
            Some(
                "The database is not up to date: run rakazo_migrate first \
                 (missing: 0010_rust_tables)."
            )
        );
        assert!(CurrencyCheck::default().refusal().is_none());
    }
}
