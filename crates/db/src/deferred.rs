//! TS source: ~/projects/rakazo/packages/db/src/database/deferred-migrations.ts
//!
//! Deferred-migration rule ported 1:1 (selection logic only; the Prisma CLI
//! deploy orchestration has no Rust twin because SQLx migrations replace
//! `prisma migrate deploy`). A migration whose SQL starts with `-- deferred`
//! is held back the first run that sees it and applied on the next, so it
//! lands one release after the code that stops reading what it drops. A
//! failed deploy forgets the hold (see `forget`), so the hold lasts until a
//! run succeeds. A database with no applied migrations holds nothing.

use std::collections::HashSet;
use std::path::Path;

/// First line of a migration that may only run once the release before it stopped.
pub const DEFERRED_MIGRATION_MARKER: &str = "-- deferred";
/// Lock timeout for a deploy run, in milliseconds (`LOCK_TIMEOUT_MS`).
pub const LOCK_TIMEOUT_MS: u64 = 5_000;
/// Retry pauses after a lock-loss failure, in milliseconds (`LOCK_RETRY_DELAYS_MS`).
pub const LOCK_RETRY_DELAYS_MS: [u64; 2] = [2_000, 10_000];
/// Table recording first sight of deferred migrations (`_deferred_migrations`).
pub const CREATE_DEFERRED_MIGRATIONS_TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS \"_deferred_migrations\" (name TEXT PRIMARY KEY, seen_at TIMESTAMPTZ NOT NULL DEFAULT now())";
/// Records first sight; returns only the rows inserted by this run.
pub const RECORD_DEFERRED_SEEN_SQL: &str = "INSERT INTO \"_deferred_migrations\" (name) SELECT unnest($1::text[]) ON CONFLICT DO NOTHING RETURNING name";
/// Forgets a hold after a failed run (`forgetHeldBack`).
pub const FORGET_DEFERRED_SQL: &str = "DELETE FROM \"_deferred_migrations\" WHERE name = ANY($1)";

/// Whether migration SQL is marked deferred (file starts with the marker).
pub fn is_deferred(sql: &str) -> bool {
    sql.starts_with(DEFERRED_MIGRATION_MARKER)
}

/// Names of the deferred migrations among `(name, sql)` candidates, sorted.
pub fn deferred_names<'a>(candidates: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<String> {
    let mut names: Vec<String> = candidates
        .into_iter()
        .filter(|(_, sql)| is_deferred(sql))
        .map(|(name, _)| name.to_owned())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Deferred migrations in a migrations directory: subdirectories whose
/// `migration.sql` starts with the marker. A missing `migration.sql` is an
/// error, as `readFileSync` throws in the TS original.
pub fn deferred_migration_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let sql = std::fs::read_to_string(entry.path().join("migration.sql"))?;
        if is_deferred(&sql) {
            found.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    found.sort();
    Ok(found)
}

/// Rows this run inserts into `_deferred_migrations` (first sight only).
pub fn first_seen<'a>(
    pending: impl IntoIterator<Item = &'a str>,
    seen_before: &HashSet<String>,
) -> Vec<String> {
    pending
        .into_iter()
        .filter(|n| !seen_before.contains(*n))
        .map(str::to_owned)
        .collect()
}

/// Held-back selection from `heldBackMigrations`: names to leave out this run.
/// `applied` is None when `_prisma_migrations` does not exist; None or empty
/// holds nothing. When `previous` is supplied, every pending deferred name it
/// lacks is also held, so a failed rollout cannot advance the drop.
pub fn held_back(
    deferred: &[String],
    applied: Option<&HashSet<String>>,
    seen_before: &HashSet<String>,
    previous: Option<&HashSet<String>>,
) -> Vec<String> {
    if deferred.is_empty() {
        return Vec::new();
    }
    let Some(applied) = applied.filter(|a| !a.is_empty()) else {
        return Vec::new();
    };
    let pending: Vec<&str> = deferred
        .iter()
        .map(String::as_str)
        .filter(|n| !applied.contains(*n))
        .collect();
    if pending.is_empty() {
        return Vec::new();
    }
    let mut held: HashSet<String> = first_seen(pending.iter().copied(), seen_before)
        .into_iter()
        .collect();
    if let Some(previous) = previous {
        for name in &pending {
            if !previous.contains(*name) {
                held.insert((*name).to_owned());
            }
        }
    }
    let mut held: Vec<String> = held.into_iter().collect();
    held.sort();
    held
}

/// Seen-set after a failed run forgets this run's holds (`forgetHeldBack`).
pub fn forget(seen_before: &HashSet<String>, held: &[String]) -> HashSet<String> {
    seen_before
        .iter()
        .filter(|n| !held.contains(n))
        .cloned()
        .collect()
}

/// Strips `--` line comments and `/* */` block comments, like `SQL_COMMENTS`.
pub fn strip_sql_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '-' && chars.peek() == Some(&'-') {
            for c in chars.by_ref() {
                if c == '\n' {
                    out.push(c);
                    break;
                }
            }
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev = '\0';
            for c in chars.by_ref() {
                if prev == '*' && c == '/' {
                    break;
                }
                prev = c;
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether `word` occurs in `text` as a whole word, case-insensitively.
pub fn contains_word(text: &str, word: &str) -> bool {
    let word = word.to_ascii_lowercase();
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|token| token.eq_ignore_ascii_case(&word))
}

/// Whether a migration builds an index concurrently (comments ignored).
pub fn builds_index_concurrently(sql: &str) -> bool {
    contains_word(&strip_sql_comments(sql), "CONCURRENTLY")
}

/// Whether any not-yet-applied migration builds an index concurrently; such a
/// run gets no lock timeout, which would cancel that build.
pub fn pending_builds_index_concurrently<'a>(
    candidates: impl IntoIterator<Item = (&'a str, &'a str)>,
    applied: &HashSet<String>,
) -> bool {
    candidates
        .into_iter()
        .any(|(name, sql)| !applied.contains(name) && builds_index_concurrently(sql))
}

/// Whether failed-migration logs show a lock loss (`40P01` / `55P03`).
pub fn is_lock_conflict(logs: &str) -> bool {
    contains_word(logs, "40P01") || contains_word(logs, "55P03")
}

/// Whether migration SQL runs as one transaction (no CONCURRENTLY, no COMMIT).
pub fn is_one_transaction(sql: &str) -> bool {
    !contains_word(sql, "CONCURRENTLY") && !contains_word(sql, "COMMIT")
}

/// Whether a failed migration may be marked rolled back and retried:
/// it lost a lock to live traffic and ran as one transaction.
pub fn lock_conflict_retryable(logs: &str, sql: &str) -> bool {
    is_lock_conflict(logs) && is_one_transaction(sql)
}

/// Appends `-c lock_timeout=<ms>` to the `options` query parameter, mirroring
/// `withLockTimeout` (space encoded as `+`, `=` as `%3D`, fragment kept).
pub fn with_lock_timeout(url: &str, ms: u64) -> String {
    let token = format!("-c+lock_timeout%3D{ms}");
    let (base, fragment) = match url.split_once('#') {
        Some((b, f)) => (b, format!("#{f}")),
        None => (url, String::new()),
    };
    let Some((head, query)) = base.split_once('?') else {
        return format!("{base}?options={token}{fragment}");
    };
    let mut parts: Vec<String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    match parts.iter_mut().find(|p| p.starts_with("options=")) {
        Some(p) => {
            p.push('+');
            p.push_str(&token);
        }
        None => parts.push(format!("options={token}")),
    }
    format!("{head}?{}{fragment}", parts.join("&"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn marker_only_at_file_start() {
        assert!(is_deferred("-- deferred\nALTER TABLE t DROP COLUMN c;"));
        assert!(!is_deferred("\n-- deferred\nALTER TABLE t DROP COLUMN c;"));
        assert!(!is_deferred("ALTER TABLE t ADD COLUMN c INT;"));
        assert_eq!(
            deferred_names([
                ("b/apply", "ALTER TABLE t ADD COLUMN c INT;"),
                ("a/drop", "-- deferred\nALTER TABLE t DROP COLUMN c;")
            ]),
            vec!["a/drop".to_owned()]
        );
    }

    #[test]
    fn fresh_database_holds_nothing() {
        let deferred = vec!["drop_c".to_owned()];
        assert!(held_back(&deferred, None, &HashSet::new(), None).is_empty());
        assert!(held_back(&deferred, Some(&HashSet::new()), &HashSet::new(), None).is_empty());
        assert!(held_back(&deferred, None, &set(&["drop_c"]), Some(&HashSet::new())).is_empty());
    }

    #[test]
    fn first_sight_held_second_run_applied() {
        let deferred = vec!["add_c".to_owned(), "drop_c".to_owned()];
        let applied = set(&["add_c"]);
        assert_eq!(
            held_back(&deferred, Some(&applied), &HashSet::new(), None),
            vec!["drop_c".to_owned()]
        );
        assert!(held_back(&deferred, Some(&applied), &set(&["drop_c"]), None).is_empty());
        let done = set(&["add_c", "drop_c"]);
        assert!(held_back(&deferred, Some(&done), &HashSet::new(), None).is_empty());
    }

    #[test]
    fn previous_inventory_forces_hold_past_first_seen() {
        let deferred = vec!["drop_c".to_owned()];
        let applied = set(&["add_c"]);
        let seen = set(&["drop_c"]);
        // Seen before, but the last good deployment lacked it: still held.
        assert_eq!(
            held_back(&deferred, Some(&applied), &seen, Some(&set(&["add_c"]))),
            vec!["drop_c".to_owned()]
        );
        // Previous deployment contained it and it was seen before: not held.
        assert!(
            held_back(
                &deferred,
                Some(&applied),
                &seen,
                Some(&set(&["add_c", "drop_c"]))
            )
            .is_empty()
        );
    }

    #[test]
    fn failed_run_forgets_the_hold() {
        let seen = set(&["drop_c", "keep_me"]);
        assert_eq!(forget(&seen, &["drop_c".to_owned()]), set(&["keep_me"]));
    }

    #[test]
    fn concurrently_detection_ignores_comments() {
        assert!(builds_index_concurrently(
            "CREATE INDEX CONCURRENTLY i ON t (c);"
        ));
        assert!(builds_index_concurrently(
            "create index concurrently i on t (c);"
        ));
        assert!(!builds_index_concurrently(
            "-- CONCURRENTLY\nCREATE INDEX i ON t (c);"
        ));
        assert!(!builds_index_concurrently(
            "/* CONCURRENTLY */ CREATE INDEX i ON t (c);"
        ));
        assert!(!builds_index_concurrently(
            "CREATE INDEX i ON t (concurrently_c);"
        ));
        let applied = set(&["done_idx"]);
        assert!(!pending_builds_index_concurrently(
            [("done_idx", "CREATE INDEX CONCURRENTLY i ON t (c);")],
            &applied
        ));
        assert!(pending_builds_index_concurrently(
            [("new_idx", "CREATE INDEX CONCURRENTLY i ON t (c);")],
            &applied
        ));
    }

    #[test]
    fn lock_conflict_retry_matrix() {
        let plain = "ALTER TABLE t ADD COLUMN c INT;";
        assert!(lock_conflict_retryable("ERROR: 55P03 lock timeout", plain));
        assert!(lock_conflict_retryable(
            "ERROR: 40P01 deadlock detected",
            plain
        ));
        assert!(!lock_conflict_retryable(
            "ERROR: 42703 no such column",
            plain
        ));
        assert!(!lock_conflict_retryable(
            "55P03",
            "CREATE INDEX CONCURRENTLY i ON t (c);"
        ));
        assert!(!lock_conflict_retryable(
            "55P03",
            "ALTER TABLE t ADD c INT; COMMIT;"
        ));
        assert!(!is_lock_conflict("code 155P03x"));
    }

    #[test]
    fn lock_timeout_appended_to_options() {
        assert_eq!(
            with_lock_timeout("postgres://owner@db.invalid/app", 5_000),
            "postgres://owner@db.invalid/app?options=-c+lock_timeout%3D5000"
        );
        assert_eq!(
            with_lock_timeout("postgres://owner@db.invalid/app?sslmode=require", 5_000),
            "postgres://owner@db.invalid/app?sslmode=require&options=-c+lock_timeout%3D5000"
        );
        assert_eq!(
            with_lock_timeout(
                "postgres://owner@db.invalid/app?options=-c%20statement_timeout%3D1000",
                250
            ),
            "postgres://owner@db.invalid/app?options=-c%20statement_timeout%3D1000+-c+lock_timeout%3D250"
        );
    }

    #[test]
    fn deferred_migration_names_reads_directory() {
        let dir = std::env::temp_dir().join(format!("rakazo-deferred-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("000_add")).unwrap();
        std::fs::write(
            dir.join("000_add/migration.sql"),
            "ALTER TABLE t ADD COLUMN c INT;",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("001_drop")).unwrap();
        std::fs::write(
            dir.join("001_drop/migration.sql"),
            "-- deferred\nALTER TABLE t DROP COLUMN c;",
        )
        .unwrap();
        std::fs::write(dir.join("stray.txt"), "x").unwrap();
        assert_eq!(
            deferred_migration_names(&dir).unwrap(),
            vec!["001_drop".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
