//! TS source: ~/projects/rakazo/scripts/dev-branch-databases.ts
//! TS source: ~/projects/rakazo/scripts/dev.mjs (`branchDatabase`,
//! `pruneBranchDatabases`, `branchOnlyMigrations` — planning half only)
//!
//! Per-branch dev database naming and prune planning (workflow E2).
//! These are pure functions: they derive the database name for a branch,
//! read back which branch owns a catalogued database, and plan which
//! branch databases a prune would drop. Executing the plan (CREATE /
//! DROP DATABASE from a TEMPLATE, reflink-copying the data directory,
//! the advisory lock) stays in TS `dev.mjs`; nothing here connects to
//! Postgres. A dry-run caller feeds catalog rows plus each branch's
//! migrations into [`plan_prune`] and gets the drop list it would run.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Prefix of the `pg_database` comment that marks a branch database and
/// names its owning repository and branch. TS: `BRANCH_DATABASE_COMMENT`.
pub const BRANCH_DATABASE_COMMENT: &str = "rakazo dev branch: ";

/// Longest database name the TS derivation can produce (Postgres limit).
const MAX_NAME_LEN: usize = 63;
/// Hex characters of the identity hash appended to every name.
const HASH_LEN: usize = 8;

fn sha256_prefix8(identity: &str) -> String {
    let digest = Sha256::digest(identity.as_bytes());
    let mut out = String::with_capacity(HASH_LEN);
    for byte in digest.iter().take(HASH_LEN / 2) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// `sharedName` with every character outside `[A-Za-z0-9_-]` folded to `_`.
fn safe_shared_name(shared_name: &str) -> String {
    shared_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// The branch readable part: lowercased, runs of non-`[a-z0-9]` folded to
/// one `_`, leading and trailing `_` removed.
fn readable_branch(branch: &str) -> String {
    let mut out = String::with_capacity(branch.len());
    let mut last_was_separator = true; // suppresses leading separators
    for ch in branch.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            last_was_separator = false;
        } else if !last_was_separator {
            out.push('_');
            last_was_separator = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// TS `branchDatabaseName`: `safeShared_readable` truncated so the name,
/// `_`, and 8 hex hash chars fit in 63, with the hash taken over the
/// branch alone — or over the JSON pair `[sharedName, branch]` when the
/// shared name itself needed escaping, so distinct shared names whose
/// escaped forms collide still get distinct branch databases.
pub fn branch_database_name(shared_name: &str, branch: &str) -> String {
    let safe_shared = safe_shared_name(shared_name);
    let identity = if safe_shared == shared_name {
        branch.to_owned()
    } else {
        // JSON.stringify([sharedName, branch]) — compact, key order fixed.
        let pair = vec![shared_name, branch];
        serde_json::to_string(&pair).unwrap_or_default()
    };
    let hash = sha256_prefix8(&identity);
    let mut prefix = format!("{safe_shared}_{}", readable_branch(branch));
    prefix.truncate(MAX_NAME_LEN - HASH_LEN - 1);
    while prefix.ends_with('_') {
        prefix.pop();
    }
    format!("{prefix}_{hash}")
}

/// The comment recorded on a branch database:
/// `rakazo dev branch: {"repo":<repo>,"branch":<branch>}` with exactly
/// the key order and compact spacing `JSON.stringify` produces in TS.
pub fn branch_database_comment(repo: &str, branch: &str) -> String {
    let repo_json = serde_json::to_string(repo).unwrap_or_else(|_| "\"\"".to_owned());
    let branch_json = serde_json::to_string(branch).unwrap_or_else(|_| "\"\"".to_owned());
    format!("{BRANCH_DATABASE_COMMENT}{{\"repo\":{repo_json},\"branch\":{branch_json}}}")
}

/// The owner payload after [`BRANCH_DATABASE_COMMENT`], or `None` when
/// the description carries no branch-database comment. Mirrors the SQL
/// `substr(description, len+1)` the TS prune query selects.
pub fn comment_owner_suffix(description: &str) -> Option<&str> {
    description.strip_prefix(BRANCH_DATABASE_COMMENT)
}

/// TS `branchDatabaseOwner`: the branch that owns a catalogued database,
/// but only when the comment parses, names this repository, and the
/// database name is exactly the name that branch would derive. Anything
/// else returns `None` — unrecognized metadata never authorizes a drop.
pub fn branch_database_owner(
    owner_suffix: &str,
    database_name: &str,
    shared_name: &str,
    repo: &str,
) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(owner_suffix).ok()?;
    if parsed.get("repo")?.as_str()? != repo {
        return None;
    }
    let branch = parsed.get("branch")?.as_str()?;
    if database_name != branch_database_name(shared_name, branch) {
        return None;
    }
    Some(branch.to_owned())
}

/// One `pg_database` row as the prune query sees it: the name and the
/// comment suffix after [`BRANCH_DATABASE_COMMENT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogDatabase {
    pub name: String,
    pub owner_suffix: String,
}

/// One database a prune would drop, with the branch that owned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunePlan {
    pub name: String,
    pub branch: String,
}

/// TS `pruneBranchDatabases`, as a dry-run plan. A database is planned
/// for dropping when its owner resolves to this repository, it is not
/// the `keep` branch about to start, and every migration its branch has
/// is already on main — a deleted branch reports an empty migration set
/// and therefore prunes. `branch_migrations` is called once per owned,
/// non-kept database.
pub fn plan_prune(
    catalog: &[CatalogDatabase],
    shared_name: &str,
    repo: &str,
    keep: Option<&str>,
    on_main: &BTreeSet<String>,
    branch_migrations: &dyn Fn(&str) -> BTreeSet<String>,
) -> Vec<PrunePlan> {
    let mut plan = Vec::new();
    for row in catalog {
        let Some(branch) = branch_database_owner(&row.owner_suffix, &row.name, shared_name, repo)
        else {
            continue;
        };
        if keep == Some(branch.as_str()) {
            continue;
        }
        if branch_migrations(&branch)
            .iter()
            .any(|name| !on_main.contains(name))
        {
            continue;
        }
        plan.push(PrunePlan {
            name: row.name.clone(),
            branch,
        });
    }
    plan
}

/// Migrations present in a checkout but not on main, sorted. TS
/// `branchOnlyMigrations`; a non-empty result means the branch gets its
/// own database instead of the shared one.
pub fn branch_only_migrations(
    checkout: &BTreeSet<String>,
    on_main: &BTreeSet<String>,
) -> Vec<String> {
    checkout
        .iter()
        .filter(|name| !on_main.contains(*name))
        .cloned()
        .collect()
}

/// A branch database's data directory:
/// `<shared-data-dir>/../.rakazo-dev-branches/<name>/data`, kept apart so
/// dropping one branch never removes files the shared database uses.
pub fn branch_data_dir(shared_data_dir: &Path, database_name: &str) -> PathBuf {
    let parent = shared_data_dir.parent().unwrap_or(shared_data_dir);
    parent
        .join(".rakazo-dev-branches")
        .join(database_name)
        .join("data")
}

/// The directory a prune removes together with the database: the parent
/// of [`branch_data_dir`].
pub fn branch_data_root(shared_data_dir: &Path, database_name: &str) -> PathBuf {
    let parent = shared_data_dir.parent().unwrap_or(shared_data_dir);
    parent.join(".rakazo-dev-branches").join(database_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = "/home/michel/projects/rakazo";

    fn migrations(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn catalog_row(shared_name: &str, repo: &str, branch: &str) -> CatalogDatabase {
        CatalogDatabase {
            name: branch_database_name(shared_name, branch),
            owner_suffix: comment_owner_suffix(&branch_database_comment(repo, branch))
                .unwrap()
                .to_owned(),
        }
    }

    // Expected names below were produced by executing the TS functions in
    // scripts/dev-branch-databases.ts under node (same vectors listed in
    // this wave's evidence), not by this module.

    #[test]
    fn name_matches_ts_vectors() {
        assert_eq!(
            branch_database_name("rakazo", "feat/login"),
            "rakazo_feat_login_d668f008"
        );
        assert_eq!(
            branch_database_name("rakazo", "main"),
            "rakazo_main_0d6e4079"
        );
        assert_eq!(
            branch_database_name("my.db", "feat/login"),
            "my_db_feat_login_89dc5d87"
        );
        assert_eq!(
            branch_database_name("rakazo", "Fix/Big--Change!!"),
            "rakazo_fix_big_change_b52ef319"
        );
        assert_eq!(branch_database_name("rakazo", "!!!"), "rakazo_e84c538e");
    }

    #[test]
    fn name_truncates_to_63_chars_keeping_hash_suffix() {
        let long = branch_database_name("rakazo", &"a".repeat(80));
        assert_eq!(long.len(), 63);
        assert!(long.starts_with("rakazo_aaaa"));
        assert!(long.ends_with("_0f45e858"));

        let wordy = branch_database_name(
            "rakazo",
            "feature/very-long-branch-name-that-goes-on-and-on-and-on-and-on-forever",
        );
        assert_eq!(
            wordy,
            "rakazo_feature_very_long_branch_name_that_goes_on_and_11ded96d"
        );
        assert!(!wordy.contains("__"));
    }

    #[test]
    fn comment_matches_ts_json_stringify() {
        assert_eq!(
            branch_database_comment(REPO, "feat/login"),
            "rakazo dev branch: {\"repo\":\"/home/michel/projects/rakazo\",\
             \"branch\":\"feat/login\"}"
        );
        assert_eq!(comment_owner_suffix("rakazo"), None);
        assert_eq!(
            comment_owner_suffix("rakazo dev branch: {\"repo\":1}"),
            Some("{\"repo\":1}")
        );
    }

    #[test]
    fn owner_round_trips_and_refuses_mismatches() {
        let row = catalog_row("rakazo", REPO, "feat/login");
        assert_eq!(
            branch_database_owner(&row.owner_suffix, &row.name, "rakazo", REPO).as_deref(),
            Some("feat/login")
        );
        // Another repository's comment never names a database here.
        let foreign = catalog_row("rakazo", "/elsewhere/repo", "feat/login");
        assert_eq!(
            branch_database_owner(&foreign.owner_suffix, &foreign.name, "rakazo", REPO),
            None
        );
        // The comment claims a branch, but the database name disagrees.
        assert_eq!(
            branch_database_owner(&row.owner_suffix, "rakazo_main_0d6e4079", "rakazo", REPO),
            None
        );
        // Malformed JSON and missing fields refuse rather than guess.
        for bad in ["", "not json", "{\"repo\":1}", "{\"branch\":\"x\"}", "[]"] {
            assert_eq!(
                branch_database_owner(bad, &row.name, "rakazo", REPO),
                None,
                "{bad}"
            );
        }
    }

    #[test]
    fn prune_plan_drops_only_unneeded_owned_databases() {
        let on_main = migrations(&["0001_init", "0002_users"]);
        let catalog = vec![
            catalog_row("rakazo", REPO, "feat/merged"), // fully on main -> drop
            catalog_row("rakazo", REPO, "feat/deleted"), // no migrations -> drop
            catalog_row("rakazo", REPO, "feat/pending"), // unmerged -> keep
            catalog_row("rakazo", REPO, "feat/current"), // keep arg -> keep
            catalog_row("rakazo", "/other/repo", "feat/merged"), // foreign -> skip
        ];
        let calls = std::cell::RefCell::new(Vec::new());
        let branch_migrations = |branch: &str| -> BTreeSet<String> {
            calls.borrow_mut().push(branch.to_owned());
            match branch {
                "feat/merged" => migrations(&["0001_init"]),
                "feat/pending" => migrations(&["0003_pending"]),
                _ => BTreeSet::new(),
            }
        };
        let plan = plan_prune(
            &catalog,
            "rakazo",
            REPO,
            Some("feat/current"),
            &on_main,
            &branch_migrations,
        );
        assert_eq!(
            plan,
            vec![
                PrunePlan {
                    name: branch_database_name("rakazo", "feat/merged"),
                    branch: "feat/merged".to_owned(),
                },
                PrunePlan {
                    name: branch_database_name("rakazo", "feat/deleted"),
                    branch: "feat/deleted".to_owned(),
                },
            ]
        );
        // The kept branch is skipped before its migrations are consulted,
        // and so is the foreign row (its owner never resolves here).
        assert_eq!(
            calls.into_inner(),
            vec![
                "feat/merged".to_owned(),
                "feat/deleted".to_owned(),
                "feat/pending".to_owned()
            ]
        );
    }

    #[test]
    fn branch_only_migrations_is_sorted_set_difference() {
        let on_main = migrations(&["0001_init", "0002_users"]);
        let checkout = migrations(&["0002_users", "0004_new", "0003_newer"]);
        assert_eq!(
            branch_only_migrations(&checkout, &on_main),
            vec!["0003_newer".to_owned(), "0004_new".to_owned()]
        );
        assert!(branch_only_migrations(&on_main, &on_main).is_empty());
    }

    #[test]
    fn data_dirs_sit_beside_the_shared_dir() {
        let shared = Path::new("/work/rakazo/data");
        assert_eq!(
            branch_data_dir(shared, "rakazo_feat_login_d668f008"),
            Path::new("/work/rakazo/.rakazo-dev-branches/rakazo_feat_login_d668f008/data")
        );
        assert_eq!(
            branch_data_root(shared, "rakazo_feat_login_d668f008"),
            Path::new("/work/rakazo/.rakazo-dev-branches/rakazo_feat_login_d668f008")
        );
    }
}
