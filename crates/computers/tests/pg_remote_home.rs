//! TOOL-42 acceptance over PostgreSQL: the remote-disk
//! records (attach race, claim stamp preserved, stale mount
//! tokens) and the store's commit/export/hydrate round trip
//! against an in-memory fake disk provider. All `#[ignore]`d,
//! run with `TEST_DATABASE_URL` set and `--ignored`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use rakazo_adapters::computers::{ComputerFileEntry, PortableFile, SandboxError};
use rakazo_adapters::remote_disk::{
    DiskExportOptions, DiskExportOutcome, OwnedDisk, RemoteDiskMount, RemoteDiskProvider,
};
use rakazo_adapters::types::{AbortSignal, BoxFuture};

use rakazo_computers::home::local::LocalHomeStore;
use rakazo_computers::home::remote::RemoteDiskHomeStore;
use rakazo_computers::home::remote_records::{PgRemoteDiskRecords, RemoteDiskHomeRecords};
use rakazo_computers::home::{ExportOptions, HomeStore};

#[path = "../../../bins/api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn unique(tag: &str) -> String {
    format!(
        "{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

fn temp_root(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("rakazo-remote-home-{tag}-{}", unique(tag)));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[derive(Default)]
struct FakeProvider {
    disks: StdMutex<HashMap<String, HashMap<String, Vec<u8>>>>,
    created_at: StdMutex<HashMap<String, i64>>,
    deleted: StdMutex<Vec<String>>,
}

impl FakeProvider {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn seed_owned(&self, disk_id: &str, created_at_ms: i64) {
        self.created_at
            .lock()
            .unwrap()
            .insert(disk_id.to_owned(), created_at_ms);
        self.disks
            .lock()
            .unwrap()
            .entry(disk_id.to_owned())
            .or_default();
    }
}

impl RemoteDiskProvider for FakeProvider {
    fn provider_id(&self) -> &str {
        "fake"
    }

    fn create_disk<'a>(
        &'a self,
        _home_key: &'a str,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<String, SandboxError>> {
        Box::pin(async move {
            let n = self.disks.lock().unwrap().len() + 1;
            let disk_id = format!("disk-{n}");
            self.disks
                .lock()
                .unwrap()
                .insert(disk_id.clone(), HashMap::new());
            self.created_at
                .lock()
                .unwrap()
                .insert(disk_id.clone(), chrono::Utc::now().timestamp_millis());
            Ok(disk_id)
        })
    }

    fn issue_mount<'a>(
        &'a self,
        disk_id: &'a str,
        _session_id: &'a str,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<RemoteDiskMount, SandboxError>> {
        Box::pin(async move {
            Ok(RemoteDiskMount {
                disk_id: disk_id.to_owned(),
                token_id: "tok-1".to_owned(),
                env_token: "mount-token".to_owned(),
                mount_script: "mount".to_owned(),
                unmount_script: "unmount".to_owned(),
            })
        })
    }

    fn preflight_script(&self) -> &str {
        "preflight"
    }

    fn check_mounted_script(&self) -> &str {
        "check"
    }

    fn unmount_script(&self) -> &str {
        "unmount"
    }

    fn revoke_mount<'a>(
        &'a self,
        _disk_id: &'a str,
        _token_id: &'a str,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move { Ok(()) })
    }

    fn delete_disk<'a>(
        &'a self,
        disk_id: &'a str,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            self.deleted.lock().unwrap().push(disk_id.to_owned());
            self.disks.lock().unwrap().remove(disk_id);
            Ok(())
        })
    }

    fn list_files<'a>(
        &'a self,
        disk_id: &'a str,
        directory: &'a str,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<ComputerFileEntry>, SandboxError>> {
        Box::pin(async move {
            let disks = self.disks.lock().unwrap();
            let files = disks.get(disk_id).cloned().unwrap_or_default();
            let prefix = if directory.is_empty() {
                String::new()
            } else {
                format!("{directory}/")
            };
            let mut out: Vec<ComputerFileEntry> = Vec::new();
            let mut dirs = std::collections::HashSet::new();
            for (path, content) in &files {
                let Some(rest) = path.strip_prefix(&prefix) else {
                    continue;
                };
                if let Some(slash) = rest.find('/') {
                    dirs.insert(format!("{}{}", prefix, &rest[..slash]));
                } else {
                    out.push(ComputerFileEntry {
                        path: path.clone(),
                        kind: "file".to_owned(),
                        size: content.len() as u64,
                        executable: false,
                    });
                }
            }
            for dir in dirs {
                out.push(ComputerFileEntry {
                    path: dir,
                    kind: "dir".to_owned(),
                    size: 0,
                    executable: false,
                });
            }
            Ok(out)
        })
    }

    fn list_all_file_paths<'a>(
        &'a self,
        disk_id: &'a str,
        prefix: &'a str,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<String>, SandboxError>> {
        Box::pin(async move {
            let disks = self.disks.lock().unwrap();
            let files = disks.get(disk_id).cloned().unwrap_or_default();
            let prefix = if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            };
            Ok(files
                .keys()
                .filter(|k| k.starts_with(&prefix))
                .cloned()
                .collect())
        })
    }

    fn read_file<'a>(
        &'a self,
        disk_id: &'a str,
        path: &'a str,
        max_bytes: Option<u64>,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<u8>, SandboxError>> {
        Box::pin(async move {
            let disks = self.disks.lock().unwrap();
            let Some(content) = disks.get(disk_id).and_then(|f| f.get(path)) else {
                return Err(SandboxError::FileNotFound);
            };
            if let Some(max) = max_bytes
                && content.len() as u64 > max
            {
                return Err(SandboxError::FileTooLarge { max_bytes: max });
            }
            Ok(content.clone())
        })
    }

    fn write_file<'a>(
        &'a self,
        disk_id: &'a str,
        file: &'a PortableFile,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            self.disks
                .lock()
                .unwrap()
                .entry(disk_id.to_owned())
                .or_default()
                .insert(file.path.clone(), file.content.clone());
            Ok(())
        })
    }

    fn delete_files<'a>(
        &'a self,
        disk_id: &'a str,
        paths: &'a [String],
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            let mut disks = self.disks.lock().unwrap();
            if let Some(files) = disks.get_mut(disk_id) {
                for path in paths {
                    files.remove(path);
                }
            }
            Ok(())
        })
    }

    fn export_files<'a>(
        &'a self,
        disk_id: &'a str,
        opts: &'a DiskExportOptions,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<DiskExportOutcome, SandboxError>> {
        Box::pin(async move {
            let disks = self.disks.lock().unwrap();
            let files = disks.get(disk_id).cloned().unwrap_or_default();
            let prefix = if opts.directory.is_empty() {
                String::new()
            } else {
                format!("{}/", opts.directory.trim_end_matches('/'))
            };
            let mut out = Vec::new();
            for (path, content) in files {
                if let Some(rest) = path.strip_prefix(&prefix) {
                    out.push(PortableFile {
                        path: rest.to_owned(),
                        content,
                        executable: false,
                    });
                }
            }
            Ok(DiskExportOutcome {
                files: out,
                oversized: Vec::new(),
            })
        })
    }

    fn list_owned_disk_ids<'a>(
        &'a self,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<OwnedDisk>, SandboxError>> {
        Box::pin(async move {
            Ok(self
                .created_at
                .lock()
                .unwrap()
                .iter()
                .map(|(disk_id, created)| OwnedDisk {
                    disk_id: disk_id.clone(),
                    created_at_ms: Some(*created),
                })
                .collect())
        })
    }
}

async fn seed_computer(
    pool: &sqlx::PgPool,
    tag: &str,
    state: &str,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> String {
    let run = unique(tag);
    let org = format!("org_{run}");
    let user = format!("user_{run}");
    let space = format!("space_{run}");
    let computer = format!("computer_{run}");
    let home_key = format!("home_{run}");
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&user)
        .bind(format!("{user}@example.test"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&space)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, state,
           "providerRef", "homeRevision", "updatedAt", "createdAt")
           VALUES ($1, $2, $3, 'dedicated', $4, $5, 'fake', $6, NULL, 'rev1', $7, now())"#,
    )
    .bind(&computer)
    .bind(&space)
    .bind(&user)
    .bind(&home_key)
    .bind(&home_key)
    .bind(state)
    .bind(updated_at.naive_utc())
    .execute(pool)
    .await
    .unwrap();
    home_key
}

async fn updated_at_of(pool: &sqlx::PgPool, home_key: &str) -> chrono::NaiveDateTime {
    sqlx::query_scalar(r#"SELECT "updatedAt" FROM computers WHERE "homeKey" = $1"#)
        .bind(home_key)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore]
async fn records_attach_race_and_claim_preserved() {
    pg_test_schema::with_schema(async |pool| {
        let home_key = seed_computer(
            &pool,
            "attach",
            "stopped",
            chrono::Utc::now() - chrono::Duration::minutes(30),
        )
        .await;
        let before = updated_at_of(&pool, &home_key).await;
        let records = PgRemoteDiskRecords::new(pool.clone());
        assert!(records.attach(&home_key, "fake", "disk-1").await.unwrap());
        assert!(!records.attach(&home_key, "fake", "disk-2").await.unwrap());
        assert_eq!(updated_at_of(&pool, &home_key).await, before);

        assert!(
            records
                .set_mount_token(&home_key, "disk-1", None, Some("tok-1"))
                .await
                .unwrap()
        );
        // A mismatched disk or expected token does not land.
        assert!(
            !records
                .set_mount_token(&home_key, "disk-2", Some("tok-1"), Some("tok-2"))
                .await
                .unwrap()
        );
        assert!(
            !records
                .set_mount_token(&home_key, "disk-1", None, Some("tok-2"))
                .await
                .unwrap()
        );
        assert_eq!(updated_at_of(&pool, &home_key).await, before);

        let record = records.load(&home_key).await.unwrap().unwrap();
        assert_eq!(record.disk_id, "disk-1");
        assert_eq!(record.mount_token_id.as_deref(), Some("tok-1"));

        records.clear_mount_token(&home_key, "tok-1").await.unwrap();
        let record = records.load(&home_key).await.unwrap().unwrap();
        assert!(record.mount_token_id.is_none());
        assert_eq!(updated_at_of(&pool, &home_key).await, before);

        let owned = records
            .owned_disk_ids(&["disk-1".to_owned(), "disk-x".to_owned()])
            .await
            .unwrap();
        assert!(owned.contains("disk-1") && !owned.contains("disk-x"));
    })
    .await;
}

#[tokio::test]
#[ignore]
async fn records_stale_tokens_only_for_stopped() {
    pg_test_schema::with_schema(async |pool| {
        let old = chrono::Utc::now() - chrono::Duration::hours(2);
        let stopped_key = seed_computer(&pool, "stale", "stopped", old).await;
        let running_key = seed_computer(&pool, "live", "running", old).await;
        let records = PgRemoteDiskRecords::new(pool.clone());
        for (key, disk) in [(&stopped_key, "disk-s"), (&running_key, "disk-r")] {
            assert!(records.attach(key, "fake", disk).await.unwrap());
            assert!(
                records
                    .set_mount_token(key, disk, None, Some("tok"))
                    .await
                    .unwrap()
            );
        }
        let stale = records
            .stale_mount_tokens("fake", chrono::Utc::now().timestamp_millis())
            .await
            .unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].0, stopped_key);
    })
    .await;
}

#[tokio::test]
#[ignore]
async fn store_commit_export_hydrate_round_trip() {
    pg_test_schema::with_schema(async |pool| {
        let home_key = seed_computer(
            &pool,
            "roundtrip",
            "stopped",
            chrono::Utc::now() - chrono::Duration::minutes(30),
        )
        .await;
        let provider = FakeProvider::new();
        let records = Arc::new(PgRemoteDiskRecords::new(pool.clone()));
        let root = temp_root("roundtrip");
        let store = RemoteDiskHomeStore::new(
            LocalHomeStore::new(root.clone()),
            provider.clone(),
            records.clone(),
            None,
        );
        // Stage a home and commit it to the disk.
        let staging = store.create_staging().await.unwrap();
        std::fs::write(staging.path().join("notes.txt"), b"hello disk").unwrap();
        std::fs::create_dir_all(staging.path().join("sub")).unwrap();
        std::fs::write(staging.path().join("sub").join("a.txt"), b"nested").unwrap();
        let revision = store.commit(&home_key, staging).await.unwrap();
        assert!(!revision.is_empty());

        let exported = store
            .export(&home_key, "", ExportOptions::default())
            .await
            .unwrap();
        assert_eq!(exported.len(), 2);
        let read = store.read_file(&home_key, "notes.txt", None).await.unwrap();
        assert_eq!(read, b"hello disk");
        let listed = store.list(&home_key, "").await.unwrap();
        assert!(listed.iter().any(|e| e.path == "notes.txt"));

        // Commit again without the nested file: it is deleted.
        let staging = store.create_staging().await.unwrap();
        std::fs::write(staging.path().join("notes.txt"), b"v2").unwrap();
        store.commit(&home_key, staging).await.unwrap();
        let read = store
            .read_file(&home_key, "sub/a.txt", None)
            .await
            .unwrap_err();
        assert!(read.to_string().contains("ENOENT"), "{read}");
        let read = store.read_file(&home_key, "notes.txt", None).await.unwrap();
        assert_eq!(read, b"v2");

        // Hydrate restores the disk's files into a fresh cache.
        let fresh_root = temp_root("hydrate");
        let fresh = RemoteDiskHomeStore::new(
            LocalHomeStore::new(fresh_root.clone()),
            provider.clone(),
            records.clone(),
            None,
        );
        fresh.hydrate(&home_key, false).await.unwrap();
        let home_path = fresh.path_for(&home_key).unwrap();
        let restored = std::fs::read(home_path.join("notes.txt")).unwrap();
        assert_eq!(restored, b"v2");
    })
    .await;
}

#[tokio::test]
#[ignore]
async fn sweep_deletes_only_unowned_old_disks() {
    pg_test_schema::with_schema(async |pool| {
        let home_key = seed_computer(
            &pool,
            "sweep",
            "stopped",
            chrono::Utc::now() - chrono::Duration::minutes(30),
        )
        .await;
        let provider = FakeProvider::new();
        let now = chrono::Utc::now().timestamp_millis();
        provider.seed_owned("disk-owned", now - 48 * 60 * 60_000);
        provider.seed_owned("disk-orphan", now - 48 * 60 * 60_000);
        provider.seed_owned("disk-fresh", now);
        let records = Arc::new(PgRemoteDiskRecords::new(pool.clone()));
        assert!(
            records
                .attach(&home_key, "fake", "disk-owned")
                .await
                .unwrap()
        );
        let store = RemoteDiskHomeStore::new(
            LocalHomeStore::new(temp_root("sweep")),
            provider.clone(),
            records,
            None,
        );
        let removed = store.sweep(now).await.unwrap();
        assert_eq!(removed, 1);
        assert_eq!(
            provider.deleted.lock().unwrap().as_slice(),
            ["disk-orphan".to_owned()]
        );
    })
    .await;
}
