//! Schema comparison for the real base schema (OPS-1 B7).
//!
//! `describe` renders the `public` and `rakazo_private` schemas of one
//! database as sorted text lines: tables with columns (name, type, null,
//! default), indexes, constraints, triggers, functions, policies, RLS
//! switches and sequences. `diff` reports the symmetric difference of two
//! descriptions, so a Rust-made database and a TypeScript-made one can be
//! proven equal (or shown to differ) without comparing dump text.
//!
//! The tracking tables `_prisma_migrations`, `_deferred_migrations` and
//! `rakazo_schema_migrations` are excluded: the two migration lists record
//! the same history in different tables, and neither belongs to the schema
//! being compared.

use sqlx::postgres::PgConnection;
use sqlx::{AssertSqlSafe, Row};

use crate::error::{DbError, Result};

/// Tables that record migration history rather than application schema.
const EXCLUDED_TABLES: &[&str] = &[
    "_prisma_migrations",
    "_deferred_migrations",
    "rakazo_schema_migrations",
];

const COUNTED_SCHEMAS: &str = "('public', 'rakazo_private')";

/// One database's schema rendered as sorted, deduplicated text lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaDescription {
    pub lines: Vec<String>,
}

fn excluded_list() -> String {
    EXCLUDED_TABLES
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Collapse a multi-line definition (function bodies above all) onto one
/// line so every description entry is a single comparable line.
fn one_line(definition: &str) -> String {
    definition.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn fetch_lines(
    conn: &mut PgConnection,
    query: String,
    render: impl Fn(&sqlx::postgres::PgRow) -> std::result::Result<String, DbError>,
) -> Result<Vec<String>> {
    // The query text is built only from the constant schema and table
    // lists above; no caller input reaches it.
    let rows = sqlx::query(AssertSqlSafe(query))
        .fetch_all(&mut *conn)
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(render(row)?);
    }
    Ok(out)
}

/// Describe the counted schemas of the database behind `conn`.
///
/// The connection's `search_path` does not matter: every query names its
/// catalogs and schemas explicitly.
pub async fn describe(conn: &mut PgConnection) -> Result<SchemaDescription> {
    let excluded = excluded_list();
    let mut lines: Vec<String> = Vec::new();

    // Tables and their RLS switches.
    let query = format!(
        "SELECT n.nspname, c.relname, c.relrowsecurity, c.relforcerowsecurity \
         FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind = 'r' AND n.nspname IN {COUNTED_SCHEMAS} \
           AND c.relname NOT IN ({excluded})"
    );
    lines.extend(
        fetch_lines(conn, query, |row| {
            let schema: String = row.try_get(0)?;
            let table: String = row.try_get(1)?;
            let enabled: bool = row.try_get(2)?;
            let forced: bool = row.try_get(3)?;
            // One render, two lines; split apart after the fetch.
            Ok(format!(
                "table|{schema}|{table}\nrls|{schema}|{table}|{enabled}|{forced}"
            ))
        })
        .await?
        .into_iter()
        .flat_map(|pair| pair.split('\n').map(str::to_owned).collect::<Vec<_>>()),
    );

    // Columns: name, type (with typmod), nullability, default.
    let query = format!(
        "SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod), \
           a.attnotnull, pg_get_expr(ad.adbin, ad.adrelid) \
         FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
         LEFT JOIN pg_attrdef ad ON ad.adrelid = c.oid AND ad.adnum = a.attnum \
         WHERE c.relkind = 'r' AND n.nspname IN {COUNTED_SCHEMAS} \
           AND c.relname NOT IN ({excluded})"
    );
    lines.extend(
        fetch_lines(conn, query, |row| {
            let schema: String = row.try_get(0)?;
            let table: String = row.try_get(1)?;
            let column: String = row.try_get(2)?;
            let ty: String = row.try_get(3)?;
            let not_null: bool = row.try_get(4)?;
            let default: Option<String> = row.try_get(5)?;
            Ok(format!(
                "column|{schema}|{table}|{column}|{ty}|{}|{}",
                if not_null { "notnull" } else { "null" },
                default.unwrap_or_default()
            ))
        })
        .await?,
    );

    // Indexes.
    let query = format!(
        "SELECT n.nspname, t.relname, i.relname, pg_get_indexdef(i.oid) \
         FROM pg_index ix \
         JOIN pg_class i ON i.oid = ix.indexrelid \
         JOIN pg_class t ON t.oid = ix.indrelid \
         JOIN pg_namespace n ON n.oid = t.relnamespace \
         JOIN pg_namespace in_ns ON in_ns.oid = i.relnamespace \
         WHERE n.nspname IN {COUNTED_SCHEMAS} AND in_ns.nspname IN {COUNTED_SCHEMAS} \
           AND t.relname NOT IN ({excluded})"
    );
    lines.extend(
        fetch_lines(conn, query, |row| {
            let schema: String = row.try_get(0)?;
            let table: String = row.try_get(1)?;
            let index: String = row.try_get(2)?;
            let def: String = row.try_get(3)?;
            Ok(format!("index|{schema}|{table}|{index}|{}", one_line(&def)))
        })
        .await?,
    );

    // Constraints. `pg_get_constraintdef` omits the name, so it is kept apart.
    let query = format!(
        "SELECT n.nspname, c.relname, con.conname, pg_get_constraintdef(con.oid) \
         FROM pg_constraint con \
         JOIN pg_class c ON c.oid = con.conrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname IN {COUNTED_SCHEMAS} AND c.relname NOT IN ({excluded})"
    );
    lines.extend(
        fetch_lines(conn, query, |row| {
            let schema: String = row.try_get(0)?;
            let table: String = row.try_get(1)?;
            let name: String = row.try_get(2)?;
            let def: String = row.try_get(3)?;
            Ok(format!(
                "constraint|{schema}|{table}|{name}|{}",
                one_line(&def)
            ))
        })
        .await?,
    );

    // Non-internal triggers.
    let query = format!(
        "SELECT n.nspname, c.relname, tg.tgname, pg_get_triggerdef(tg.oid) \
         FROM pg_trigger tg \
         JOIN pg_class c ON c.oid = tg.tgrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE NOT tg.tgisinternal AND n.nspname IN {COUNTED_SCHEMAS} \
           AND c.relname NOT IN ({excluded})"
    );
    lines.extend(
        fetch_lines(conn, query, |row| {
            let schema: String = row.try_get(0)?;
            let table: String = row.try_get(1)?;
            let name: String = row.try_get(2)?;
            let def: String = row.try_get(3)?;
            Ok(format!(
                "trigger|{schema}|{table}|{name}|{}",
                one_line(&def)
            ))
        })
        .await?,
    );

    // Functions.
    let query = format!(
        "SELECT n.nspname, p.proname, pg_get_function_identity_arguments(p.oid), \
           pg_get_functiondef(p.oid) \
         FROM pg_proc p \
         JOIN pg_namespace n ON n.oid = p.pronamespace \
         WHERE n.nspname IN {COUNTED_SCHEMAS}"
    );
    lines.extend(
        fetch_lines(conn, query, |row| {
            let schema: String = row.try_get(0)?;
            let name: String = row.try_get(1)?;
            let args: String = row.try_get(2)?;
            let def: String = row.try_get(3)?;
            Ok(format!(
                "function|{schema}|{name}({args})|{}",
                one_line(&def)
            ))
        })
        .await?,
    );

    // Policies.
    let query = format!(
        "SELECT schemaname, tablename, policyname, cmd, roles::text, \
           coalesce(qual, ''), coalesce(with_check, ''), permissive \
         FROM pg_policies \
         WHERE schemaname IN {COUNTED_SCHEMAS} AND tablename NOT IN ({excluded})"
    );
    lines.extend(
        fetch_lines(conn, query, |row| {
            let schema: String = row.try_get(0)?;
            let table: String = row.try_get(1)?;
            let name: String = row.try_get(2)?;
            let cmd: String = row.try_get(3)?;
            let roles: String = row.try_get(4)?;
            let qual: String = row.try_get(5)?;
            let check: String = row.try_get(6)?;
            let permissive: String = row.try_get(7)?;
            Ok(format!(
                "policy|{schema}|{table}|{name}|{cmd}|{roles}|{permissive}|{qual}|{check}"
            ))
        })
        .await?,
    );

    // Sequences.
    let query = format!(
        "SELECT schemaname, sequencename, data_type::text, start_value::text, \
           increment_by::text, min_value::text, max_value::text, cache_size::text, \
           cycle::text \
         FROM pg_sequences WHERE schemaname IN {COUNTED_SCHEMAS}"
    );
    lines.extend(
        fetch_lines(conn, query, |row| {
            let schema: String = row.try_get(0)?;
            let name: String = row.try_get(1)?;
            let ty: String = row.try_get(2)?;
            let start: String = row.try_get(3)?;
            let increment: String = row.try_get(4)?;
            let min: String = row.try_get(5)?;
            let max: String = row.try_get(6)?;
            let cache: String = row.try_get(7)?;
            let cycle: String = row.try_get(8)?;
            Ok(format!(
                "sequence|{schema}|{name}|{ty}|{start}|{increment}|{min}|{max}|{cache}|{cycle}"
            ))
        })
        .await?,
    );

    lines.sort();
    lines.dedup();
    Ok(SchemaDescription { lines })
}

/// Lines present in exactly one description: `- ` for lines only in `a`,
/// `+ ` for lines only in `b`, sorted. Empty when the schemas are equal.
pub fn diff(a: &SchemaDescription, b: &SchemaDescription) -> Vec<String> {
    let a_lines: std::collections::HashSet<&str> = a.lines.iter().map(String::as_str).collect();
    let b_lines: std::collections::HashSet<&str> = b.lines.iter().map(String::as_str).collect();
    let mut out: Vec<String> = Vec::new();
    for line in &a.lines {
        if !b_lines.contains(line.as_str()) {
            out.push(format!("- {line}"));
        }
    }
    for line in &b.lines {
        if !a_lines.contains(line.as_str()) {
            out.push(format!("+ {line}"));
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(lines: &[&str]) -> SchemaDescription {
        SchemaDescription {
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
        }
    }

    #[test]
    fn diff_is_empty_for_equal_descriptions() {
        let a = desc(&[
            "table|public|spaces",
            "column|public|spaces|id|text|notnull|",
        ]);
        let b = desc(&[
            "table|public|spaces",
            "column|public|spaces|id|text|notnull|",
        ]);
        assert!(diff(&a, &b).is_empty());
    }

    #[test]
    fn diff_reports_added_removed_and_changed_lines() {
        let a = desc(&[
            "column|public|t|id|text|notnull|",
            "index|public|t|t_id_idx|CREATE INDEX t_id_idx ON public.t USING btree (id)",
            "policy|public|t|t_tenant|SELECT|{public}|PERMISSIVE|(org = CURRENT_SETTING('x'))|",
        ]);
        let b = desc(&["column|public|t|id|uuid|notnull|", "table|public|extra"]);
        assert_eq!(
            diff(&a, &b),
            vec![
                "+ column|public|t|id|uuid|notnull|",
                "+ table|public|extra",
                "- column|public|t|id|text|notnull|",
                "- index|public|t|t_id_idx|CREATE INDEX t_id_idx ON public.t USING btree (id)",
                "- policy|public|t|t_tenant|SELECT|{public}|PERMISSIVE|(org = CURRENT_SETTING('x'))|",
            ]
        );
    }

    #[test]
    fn one_line_collapses_function_bodies() {
        assert_eq!(
            one_line("CREATE FUNCTION f()\nRETURNS void\nAS $$ BEGIN END $$;"),
            "CREATE FUNCTION f() RETURNS void AS $$ BEGIN END $$;"
        );
    }
}
