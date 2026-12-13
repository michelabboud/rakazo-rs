//! F6 (docs/qa-comparison.md): backup/restore drill seam.
//!
//! The Rust repo carries the operator drill as shell scripts
//! (scripts/backup.sh, scripts/restore.sh; RUNBOOK.md "Backup and
//! restore"). The guard tests always run: a malformed snapshot stamp
//! is refused before anything is written, and restore refuses a
//! snapshot without SHA256SUMS. The full drill (pg_dump -> mutate ->
//! pg_restore -> verify) runs only when RAKAZO_BACKUP_DRILL_URL
//! points at a disposable Postgres, mirroring the gated
//! `*_postgres.rs` pattern. Nightly scheduling, age-encrypted
//! offsite copies, and PITR have no Rust-side automation here.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root resolves")
}

fn nonce_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    std::env::temp_dir().join(format!("rakazo-{tag}-{}-{nanos}", std::process::id()))
}

fn run_script(script: &str, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new("bash");
    command
        .arg(repo_root().join("scripts").join(script))
        .args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("spawn backup/restore script")
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn backup_refuses_malformed_stamp() {
    let root = nonce_dir("backup-stamp");
    let output = run_script(
        "backup.sh",
        &["not-a-stamp"],
        &[("RAKAZO_BACKUP_ROOT", root.to_str().unwrap())],
    );
    assert!(!output.status.success(), "exit {:?}", output.status);
    assert!(
        stderr_of(&output).contains("backup stamp must look like"),
        "{}",
        stderr_of(&output)
    );
    assert!(!root.exists(), "no snapshot root may be created");
}

#[test]
fn restore_refuses_unverified_snapshot() {
    let snapshot = nonce_dir("restore-unverified");
    std::fs::create_dir_all(&snapshot).unwrap();
    let restore = run_script(
        "restore.sh",
        &[snapshot.to_str().unwrap()],
        &[(
            "DATABASE_URL",
            "postgres://unused:unused@127.0.0.1:1/unused",
        )],
    );
    assert!(!restore.status.success(), "exit {:?}", restore.status);
    assert!(
        stderr_of(&restore).contains("refusing unverified snapshot"),
        "{}",
        stderr_of(&restore)
    );
    let _ = std::fs::remove_dir_all(&snapshot);
}

/// Full drill against a disposable Postgres (host mode, plaintext
/// opt-in): seed a row + data file, back up, mutate both, restore,
/// and prove the pre-backup state is back in the database and the
/// data tree (extra file gone, previous tree preserved beside it).
#[tokio::test]
#[ignore = "requires RAKAZO_BACKUP_DRILL_URL"]
async fn backup_restore_drill_round_trips_database_and_data() {
    let url = std::env::var("RAKAZO_BACKUP_DRILL_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("RAKAZO_BACKUP_DRILL_URL must be set and non-empty to run this test");
    let pool = sqlx::PgPool::connect(&url)
        .await
        .expect("connect drill database");
    sqlx::query("DROP TABLE IF EXISTS rakazo_f6_drill")
        .execute(&pool)
        .await
        .expect("drop drill table");
    sqlx::query("CREATE TABLE rakazo_f6_drill(v text)")
        .execute(&pool)
        .await
        .expect("create drill table");
    sqlx::query("INSERT INTO rakazo_f6_drill VALUES ('before')")
        .execute(&pool)
        .await
        .expect("seed drill row");

    let root = nonce_dir("backup-drill");
    let data_dir = root.join("data");
    let backup_root = root.join("backups");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(data_dir.join("marker.txt"), "before").unwrap();
    let envs: Vec<(&str, &str)> = vec![
        ("DATABASE_URL", &url),
        ("DATA_DIR", data_dir.to_str().unwrap()),
        ("RAKAZO_BACKUP_ROOT", backup_root.to_str().unwrap()),
        ("RAKAZO_BACKUP_ALLOW_PLAINTEXT", "1"),
    ];

    let backup = run_script("backup.sh", &["20261211T120000Z"], &envs);
    assert!(
        backup.status.success(),
        "backup failed: {}",
        stderr_of(&backup)
    );
    let snapshot = backup_root.join("20261211T120000Z");
    assert!(
        snapshot.join("SHA256SUMS").exists(),
        "snapshot verified marker"
    );

    sqlx::query("UPDATE rakazo_f6_drill SET v = 'after'")
        .execute(&pool)
        .await
        .expect("mutate drill row");
    std::fs::write(data_dir.join("marker.txt"), "after").unwrap();
    std::fs::write(data_dir.join("extra.txt"), "new").unwrap();

    let restore = run_script("restore.sh", &[snapshot.to_str().unwrap()], &envs);
    assert!(
        restore.status.success(),
        "restore failed: {}",
        stderr_of(&restore)
    );

    let restored: String = sqlx::query_scalar("SELECT v FROM rakazo_f6_drill")
        .fetch_one(&pool)
        .await
        .expect("read restored row");
    assert_eq!(restored, "before");
    assert_eq!(
        std::fs::read_to_string(data_dir.join("marker.txt")).unwrap(),
        "before"
    );
    assert!(
        !data_dir.join("extra.txt").exists(),
        "files absent from the snapshot must not remain"
    );
    let _ = std::fs::remove_dir_all(&root);
}
