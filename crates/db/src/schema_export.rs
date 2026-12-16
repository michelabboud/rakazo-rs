//! TS source: ~/projects/rakazo/packages/db/prisma/schema.prisma
//! TS source: ~/projects/rakazo/packages/db/prisma/migrations/
//!
//! Base schema exported from the Prisma schema by `scripts/export-schema.sh`:
//! one CREATE TABLE per model (182) with `@@map` names, embedded so the db
//! crate carries the SQLx base migration (`migrations/0001_base.sql`)
//! without a runtime file lookup. Regenerate with the python script; do not
//! hand-edit the SQL file.

/// Base migration DDL (`crates/db/migrations/0001_base.sql`).
pub const BASE_SCHEMA_SQL: &str = include_str!("../migrations/0001_base.sql");

/// Prisma model count the base file must cover.
pub const BASE_TABLE_COUNT: usize = 182;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_sql_covers_every_model() {
        assert_eq!(
            BASE_SCHEMA_SQL.matches("CREATE TABLE \"").count(),
            BASE_TABLE_COUNT
        );
        assert!(BASE_SCHEMA_SQL.contains("CREATE TABLE \"user\""));
        assert!(BASE_SCHEMA_SQL.contains("CREATE TABLE \"ai_data_consents\""));
        assert!(BASE_SCHEMA_SQL.contains("RoutineItemDecision"));
    }

    #[test]
    fn base_sql_has_primary_keys() {
        assert!(BASE_SCHEMA_SQL.matches("PRIMARY KEY").count() >= BASE_TABLE_COUNT);
    }
}
