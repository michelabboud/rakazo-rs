//! TOOL-41 acceptance 4-12 over PostgreSQL, plus the TS
//! postgres records cases (`home-object-store.postgres.test.ts`)
//! and the store cases of `home-object-store.test.ts` that
//! need no mock hook. The hook-driven TS races (a save
//! refused mid-upload by a failing records store, a lease
//! expiring inside the pack) are not ported, as in TOOL-40.
//! Every test runs against its own database copy: all
//! `#[ignore]`d, run with `TEST_DATABASE_URL` set and
//! `--ignored --test-threads=1`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use chrono::{DateTime, Duration, Utc};
use futures_util::StreamExt;
use sqlx::PgPool;

use rakazo_adapters::object_storage::{
    BoxFuture, BoxStream, ByteStream, Bytes, ObjectStorage, StorageError, StoredObject,
};
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
use rakazo_computers::HomeError;
use rakazo_computers::home::archive::DEFAULT_HOME_ARCHIVE_LIMITS;
use rakazo_computers::home::local::LocalHomeStore;
use rakazo_computers::home::object::ObjectHomeStore;
use rakazo_computers::home::records::{PgHomeRecords, RecordsError};
use rakazo_computers::home::versions::HomeVersionError;
use rakazo_computers::home::{HomeStore, Staging};

#[path = "../../../bins/api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

struct TempDir(PathBuf);

static COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rakazo-object-home-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type ObjectMap = HashMap<String, (Vec<u8>, DateTime<Utc>)>;
type GatePair = (Arc<tokio::sync::Barrier>, Arc<tokio::sync::Barrier>);

/// In-memory object storage with a two-barrier put gate
/// for the interleaved-save case.
#[derive(Clone, Default)]
struct FakeStorage {
    objects: Arc<StdMutex<ObjectMap>>,
    gate: Arc<StdMutex<Option<GatePair>>>,
}

impl FakeStorage {
    fn new() -> Self {
        Self::default()
    }

    fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.objects.lock().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    fn put_raw(&self, key: &str, bytes: Vec<u8>, modified: DateTime<Utc>) {
        self.objects
            .lock()
            .unwrap()
            .insert(key.to_owned(), (bytes, modified));
    }

    fn get_raw(&self, key: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .unwrap()
            .get(key)
            .map(|(b, _)| b.clone())
    }

    /// Arms the next `put` to stop until the test lets it
    /// through: `entered` fires when the put arrives,
    /// `release` lets it finish.
    fn arm_put_gate(&self) -> (Arc<tokio::sync::Barrier>, Arc<tokio::sync::Barrier>) {
        let pair = (
            Arc::new(tokio::sync::Barrier::new(2)),
            Arc::new(tokio::sync::Barrier::new(2)),
        );
        *self.gate.lock().unwrap() = Some(pair.clone());
        pair
    }
}

impl ObjectStorage for FakeStorage {
    fn put(&self, key: &str, mut body: ByteStream) -> BoxFuture<'_, Result<(), StorageError>> {
        let gate = self.gate.lock().unwrap().take();
        let objects = self.objects.clone();
        let key = key.to_owned();
        Box::pin(async move {
            if let Some((entered, release)) = gate {
                entered.wait().await;
                release.wait().await;
            }
            let mut bytes = Vec::new();
            while let Some(item) = body.next().await {
                match item {
                    Ok(chunk) => bytes.extend_from_slice(&chunk),
                    Err(error) => return Err(error),
                }
            }
            objects
                .lock()
                .unwrap()
                .insert(key.to_owned(), (bytes, Utc::now()));
            Ok(())
        })
    }

    fn get(&self, key: &str) -> BoxFuture<'_, Result<ByteStream, StorageError>> {
        let found = self
            .objects
            .lock()
            .unwrap()
            .get(key)
            .map(|(b, _)| b.clone());
        Box::pin(async move {
            let Some(bytes) = found else {
                return Err(StorageError::NotFound);
            };
            let chunks: Vec<Result<Bytes, StorageError>> = bytes
                .chunks(64 * 1024)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect();
            Ok(Box::pin(futures_util::stream::iter(chunks)) as ByteStream)
        })
    }

    fn list<'a>(&'a self, prefix: &'a str) -> BoxStream<'a, Result<StoredObject, StorageError>> {
        let mut items: Vec<StoredObject> = self
            .objects
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, (_, modified))| StoredObject {
                key: key.clone(),
                last_modified: *modified,
            })
            .collect();
        items.sort_by(|a, b| a.key.cmp(&b.key));
        Box::pin(futures_util::stream::iter(items.into_iter().map(Ok)))
    }

    fn delete(&self, keys: &[String]) -> BoxFuture<'_, Result<(), StorageError>> {
        let objects = self.objects.clone();
        let keys = keys.to_vec();
        Box::pin(async move {
            let mut objects = objects.lock().unwrap();
            for key in &keys {
                objects.remove(key);
            }
            Ok(())
        })
    }
}

fn ring() -> Arc<ContentKeyRing> {
    Arc::new(ContentKeyRing::new(vec![MasterKey {
        id: "k1".into(),
        key: vec![7u8; 32],
    }]))
}

fn make_store(
    root: PathBuf,
    pool: PgPool,
    ring: Arc<ContentKeyRing>,
    storage: Arc<FakeStorage>,
) -> ObjectHomeStore {
    ObjectHomeStore::new(
        LocalHomeStore::new(root),
        storage,
        PgHomeRecords::new(pool, ring),
        DEFAULT_HOME_ARCHIVE_LIMITS,
    )
}

async fn staged(store: &ObjectHomeStore, files: &[(&str, &str)]) -> Staging {
    let staging = store.create_staging().await.unwrap();
    for (relative, content) in files {
        let path = staging.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
    }
    staging
}

struct Fixture {
    computer: String,
    home_key: String,
}

async fn seed(pool: &PgPool, tag: &str, kind: &str, state: &str) -> Fixture {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    let user = format!("user_{tag}_{run}");
    let space = format!("space_{tag}_{run}");
    let computer = format!("computer_{tag}_{run}");
    let home_key = format!("home_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#,
    )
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
           "homeRevision", "updatedAt", "createdAt")
           VALUES ($1, $2, $3, 'dedicated', $4, $4, $5, $6, 'empty', now(), now())"#,
    )
    .bind(&computer)
    .bind(&space)
    .bind(&user)
    .bind(&home_key)
    .bind(kind)
    .bind(state)
    .execute(pool)
    .await
    .unwrap();
    Fixture { computer, home_key }
}

/// Acceptance 4: save, delete the disk copy, read. Also:
/// one opaque encrypted object per revision, and a stale
/// cache is replaced by a newer save from another host.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn save_delete_cache_read() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "save", "fake", "running").await;
        let storage = Arc::new(FakeStorage::new());
        let ring = ring();
        let root1 = TempDir::new("save-a");
        let store1 = make_store(
            root1.path().to_path_buf(),
            pool.clone(),
            ring.clone(),
            storage.clone(),
        );
        let rev = store1
            .commit(
                &fx.home_key,
                staged(
                    &store1,
                    &[("a.txt", "file-one-content"), ("dir/b.txt", "two")],
                )
                .await,
            )
            .await
            .unwrap();
        assert!(rev.starts_with("rev-"), "{rev}");
        let keys = storage.keys();
        assert_eq!(keys.len(), 1);
        assert!(keys[0].starts_with("homes/"), "{}", keys[0]);
        assert!(
            !keys[0].contains(&fx.home_key),
            "key names the home: {}",
            keys[0]
        );
        let bytes = storage.get_raw(&keys[0]).unwrap();
        assert!(
            !bytes.windows(16).any(|w| w == b"file-one-content"),
            "revision stored unsealed"
        );

        // A second host with an empty cache downloads it.
        let root2 = TempDir::new("save-b");
        let store2 = make_store(
            root2.path().to_path_buf(),
            pool.clone(),
            ring.clone(),
            storage.clone(),
        );
        assert_eq!(
            store2.read_file(&fx.home_key, "a.txt", None).await.unwrap(),
            b"file-one-content".to_vec()
        );
        assert_eq!(
            store2
                .read_file(&fx.home_key, "dir/b.txt", None)
                .await
                .unwrap(),
            b"two".to_vec()
        );

        // The first host's cache is stale once the second
        // saves; its next read downloads the newer revision.
        let rev2 = store2
            .commit(&fx.home_key, staged(&store2, &[("a.txt", "second")]).await)
            .await
            .unwrap();
        assert_ne!(rev2, rev);
        assert_eq!(
            store1.read_file(&fx.home_key, "a.txt", None).await.unwrap(),
            b"second".to_vec()
        );
        assert!(
            store1
                .read_file(&fx.home_key, "dir/b.txt", None)
                .await
                .is_err()
        );
    })
    .await;
}

/// Acceptance 5: two saves from one base: one conflict,
/// its object deleted.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn two_saves_from_one_base_conflict() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "race", "fake", "running").await;
        let storage = Arc::new(FakeStorage::new());
        let ring = ring();
        let records = PgHomeRecords::new(pool.clone(), ring.clone());
        let stored = records.create(&fx.home_key).await.unwrap().unwrap();
        let storage_id = stored.storage_id.clone();

        let root_a = TempDir::new("race-a");
        let store_a = make_store(
            root_a.path().to_path_buf(),
            pool.clone(),
            ring.clone(),
            storage.clone(),
        );
        let root_b = TempDir::new("race-b");
        let store_b = make_store(
            root_b.path().to_path_buf(),
            pool.clone(),
            ring.clone(),
            storage.clone(),
        );

        let (entered, release) = storage.arm_put_gate();
        let home_key = fx.home_key.clone();
        let staged_a = staged(&store_a, &[("a.txt", "first")]).await;
        let task = tokio::spawn(async move { store_a.commit(&home_key, staged_a).await });
        entered.wait().await;
        let rev_b = store_b
            .commit(&fx.home_key, staged(&store_b, &[("a.txt", "newer")]).await)
            .await
            .unwrap();
        release.wait().await;

        let outcome = task.await.unwrap();
        assert!(
            matches!(outcome, Err(HomeError::SaveConflict)),
            "losing save must conflict, got {outcome:?}"
        );
        assert_eq!(
            storage.keys(),
            vec![format!("homes/{storage_id}/{rev_b}")],
            "the loser's object is deleted"
        );
        let loaded = records.load(&fx.home_key).await.unwrap().unwrap();
        assert_eq!(loaded.revision, Some(rev_b));
    })
    .await;
}

/// Acceptance 11 (TS postgres case 1 verbatim at the
/// records level): a save records the revision without
/// moving the stamp a lifecycle claim fenced on.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn save_keeps_the_claimed_updated_at() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "claim", "fake", "running").await;
        let current: chrono::NaiveDateTime =
            sqlx::query_scalar(r#"SELECT "updatedAt" FROM computers WHERE id = $1"#)
                .bind(&fx.computer)
                .fetch_one(&pool)
                .await
                .unwrap();
        let claimed_at = current + Duration::seconds(1);
        sqlx::query(r#"UPDATE computers SET state = 'suspending', "updatedAt" = $1 WHERE id = $2"#)
            .bind(claimed_at)
            .bind(&fx.computer)
            .execute(&pool)
            .await
            .unwrap();

        let records = PgHomeRecords::new(pool.clone(), ring());
        let stored = records.create(&fx.home_key).await.unwrap().unwrap();
        assert_eq!(stored.revision, None);
        assert!(
            records
                .advance(&fx.home_key, &stored.storage_id, None, "rev-1", None)
                .await
                .unwrap()
        );
        assert!(
            !records
                .advance(&fx.home_key, &stored.storage_id, None, "rev-2", None)
                .await
                .unwrap()
        );

        let finished = sqlx::query(
            r#"UPDATE computers SET state = 'suspended'
               WHERE id = $1 AND state = 'suspending' AND "updatedAt" = $2"#,
        )
        .bind(&fx.computer)
        .bind(claimed_at)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(finished.rows_affected(), 1);
        assert_eq!(
            records.load(&fx.home_key).await.unwrap().unwrap().revision,
            Some("rev-1".to_owned())
        );
    })
    .await;
}

fn write_cache(store: &ObjectHomeStore, home_key: &str, files: &[(&str, &str)]) {
    let dir = store.path_for(home_key).unwrap();
    for (relative, content) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
    }
}

fn marker_text(root: &Path, home_key: &str) -> String {
    std::fs::read_to_string(root.join("home-revisions").join(format!("{home_key}.txt")))
        .unwrap_or_default()
}

/// Acceptance 6: a committed cached save whose database
/// reply was lost is recognized as done: the marker's
/// proposal and the stored revision agree, so hydration
/// uploads nothing and keeps the copy.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn recovers_a_committed_cached_save() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lost", "docker", "running").await;
        let storage = Arc::new(FakeStorage::new());
        let root = TempDir::new("lost");
        let store = make_store(
            root.path().to_path_buf(),
            pool.clone(),
            ring(),
            storage.clone(),
        );
        write_cache(&store, &fx.home_key, &[("a.txt", "booted")]);
        let rev1 = store.revise(&fx.home_key).await.unwrap();
        assert!(marker_text(root.path(), &fx.home_key).starts_with('{'));
        let keys_before = storage.keys();

        // A fresh store instance on the same cache: the
        // proposal settled, so reading must not re-upload.
        let store2 = make_store(
            root.path().to_path_buf(),
            pool.clone(),
            ring(),
            storage.clone(),
        );
        assert_eq!(
            store2.read_file(&fx.home_key, "a.txt", None).await.unwrap(),
            b"booted".to_vec()
        );
        assert_eq!(storage.keys(), keys_before);
        let records = PgHomeRecords::new(pool.clone(), ring());
        assert_eq!(
            records.load(&fx.home_key).await.unwrap().unwrap().revision,
            Some(rev1)
        );
    })
    .await;
}

/// Acceptance 7b: the marker proposes a revision the
/// database never landed (still at the base): the next
/// save uploads the latest local bytes under a NEW
/// revision, never the old upload.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn marker_base_not_landed_resaves_new() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "base", "docker", "running").await;
        let storage = Arc::new(FakeStorage::new());
        let root = TempDir::new("base");
        let store = make_store(
            root.path().to_path_buf(),
            pool.clone(),
            ring(),
            storage.clone(),
        );
        write_cache(&store, &fx.home_key, &[("a.txt", "booted")]);
        let rev1 = store.revise(&fx.home_key).await.unwrap();
        sqlx::query(r#"UPDATE computers SET "homeStorageRevision" = NULL WHERE "homeKey" = $1"#)
            .bind(&fx.home_key)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(
            store.read_file(&fx.home_key, "a.txt", None).await.unwrap(),
            b"booted".to_vec()
        );
        let records = PgHomeRecords::new(pool.clone(), ring());
        let loaded = records.load(&fx.home_key).await.unwrap().unwrap();
        let rev2 = loaded.revision.expect("re-saved revision");
        assert_ne!(rev2, rev1, "the old upload is never republished");
        assert!(
            storage
                .keys()
                .contains(&format!("homes/{}/{rev2}", loaded.storage_id))
        );
    })
    .await;
}

/// Acceptance 7c (live cache): the stored revision is
/// neither the proposal nor its base, and the copy is a
/// mounted computer's: hydration refuses rather than
/// destroy either writer's work.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn marker_unrelated_revision_conflicts_for_mounted() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "unrel", "docker", "running").await;
        let storage = Arc::new(FakeStorage::new());
        let root = TempDir::new("unrel");
        let store = make_store(
            root.path().to_path_buf(),
            pool.clone(),
            ring(),
            storage.clone(),
        );
        write_cache(&store, &fx.home_key, &[("a.txt", "booted")]);
        store.revise(&fx.home_key).await.unwrap();
        sqlx::query(
            r#"UPDATE computers SET "homeStorageRevision" = 'rev-other' WHERE "homeKey" = $1"#,
        )
        .bind(&fx.home_key)
        .execute(&pool)
        .await
        .unwrap();

        let outcome = store.read_file(&fx.home_key, "a.txt", None).await;
        assert!(
            matches!(outcome, Err(HomeError::SaveConflict)),
            "got {outcome:?}"
        );
    })
    .await;
}

/// Acceptance 7c (remote cache): the stored revision is
/// neither the proposal nor its base, and the copy is a
/// remote computer's: hydration downloads the stored one.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn marker_unrelated_revision_downloads_for_remote() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "unrelr", "fake", "running").await;
        let storage = Arc::new(FakeStorage::new());
        let ring = ring();
        let root1 = TempDir::new("unrelr-a");
        let store1 = make_store(
            root1.path().to_path_buf(),
            pool.clone(),
            ring.clone(),
            storage.clone(),
        );
        write_cache(&store1, &fx.home_key, &[("a.txt", "booted")]);
        store1.revise(&fx.home_key).await.unwrap();

        let root2 = TempDir::new("unrelr-b");
        let store2 = make_store(
            root2.path().to_path_buf(),
            pool.clone(),
            ring.clone(),
            storage.clone(),
        );
        store2
            .commit(&fx.home_key, staged(&store2, &[("a.txt", "newer")]).await)
            .await
            .unwrap();

        assert_eq!(
            store1.read_file(&fx.home_key, "a.txt", None).await.unwrap(),
            b"newer".to_vec()
        );
    })
    .await;
}

async fn set_saved_at(pool: &PgPool, storage_id: &str, revision: &str, at: DateTime<Utc>) {
    sqlx::query(
        r#"UPDATE "computer_home_versions" SET "savedAt" = $1
           WHERE "storageId" = $2 AND revision = $3"#,
    )
    .bind(at.naive_utc())
    .bind(storage_id)
    .bind(revision)
    .execute(pool)
    .await
    .unwrap();
}

/// TS postgres case 3: keeps versions across saves, prunes
/// them, restores one (acceptance 8 same-day half and 10).
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn keeps_prunes_and_restores_versions() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "versions", "fake", "running").await;
        sqlx::query(r#"UPDATE computers SET "providerRef" = 'machine-1' WHERE id = $1"#)
            .bind(&fx.computer)
            .execute(&pool)
            .await
            .unwrap();
        let records = PgHomeRecords::new(pool.clone(), ring());
        let stored = records.create(&fx.home_key).await.unwrap().unwrap();
        let storage_id = stored.storage_id.clone();
        let revisions = ["rev-1", "rev-2", "rev-3", "rev-4", "rev-5"];
        let mut from: Option<String> = None;
        for revision in revisions {
            assert!(
                records
                    .advance(&fx.home_key, &storage_id, from.as_deref(), revision, None)
                    .await
                    .unwrap()
            );
            from = Some(revision.to_owned());
        }
        let base = chrono::NaiveDate::from_ymd_opt(2026, 11, 19)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
            .and_utc();
        let saved_at = |revision: &str| {
            base + Duration::minutes(revisions.iter().position(|r| *r == revision).unwrap() as i64)
        };
        for revision in revisions {
            set_saved_at(&pool, &storage_id, revision, saved_at(revision)).await;
        }

        // The day's first save and the newest two stay.
        let mut dropped = records
            .prune(&fx.home_key, &storage_id, saved_at("rev-5"))
            .await
            .unwrap();
        dropped.sort();
        assert_eq!(dropped, ["rev-2", "rev-3"]);
        let kept: Vec<String> = records
            .versions(&fx.home_key)
            .await
            .unwrap()
            .unwrap()
            .versions
            .iter()
            .map(|v| v.revision.clone())
            .collect();
        assert_eq!(kept, ["rev-5", "rev-4", "rev-1"]);
        let revisions_map = records
            .revisions(std::slice::from_ref(&storage_id))
            .await
            .unwrap();
        let expected_set: std::collections::HashSet<String> = ["rev-1", "rev-4", "rev-5"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(revisions_map.get(&storage_id), Some(&expected_set));

        let running = match records
            .restore(&fx.home_key, &storage_id, "rev-1")
            .await
            .unwrap_err()
        {
            RecordsError::Versions(error) => error,
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(matches!(running, HomeVersionError::Running), "{running:?}");
        assert_eq!(running.code(), "CONFLICT");
        assert_eq!(running.error_code(), Some("COMPUTER_RUNNING"));
        sqlx::query(r#"UPDATE computers SET state = 'suspended' WHERE id = $1"#)
            .bind(&fx.computer)
            .execute(&pool)
            .await
            .unwrap();
        let gone = match records
            .restore(&fx.home_key, &storage_id, "rev-2")
            .await
            .unwrap_err()
        {
            RecordsError::Versions(error) => error,
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(matches!(gone, HomeVersionError::NotFound), "{gone:?}");
        records
            .restore(&fx.home_key, &storage_id, "rev-1")
            .await
            .unwrap();
        let row: (Option<String>, String, bool) = sqlx::query_as(
            r#"SELECT "homeStorageRevision", "homeRevision", "restorePending"
               FROM computers WHERE id = $1"#,
        )
        .bind(&fx.computer)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (Some("rev-1".into()), "rev-1".into(), true));
        // A prune right after never drops the restored
        // revision, however old it is.
        assert_eq!(
            records
                .prune(&fx.home_key, &storage_id, saved_at("rev-5"))
                .await
                .unwrap(),
            Vec::<String>::new()
        );

        sqlx::query(r#"DELETE FROM computers WHERE id = $1"#)
            .bind(&fx.computer)
            .execute(&pool)
            .await
            .unwrap();
        let remaining: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM "computer_home_versions" WHERE "storageId" = $1"#,
        )
        .bind(&storage_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);
    })
    .await;
}

/// Acceptance 8: versions over ten days: the current, the
/// newest two, and the first save of each of the last
/// seven UTC days stay; older ones are pruned.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn versions_over_ten_days() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "tendays", "fake", "suspended").await;
        let records = PgHomeRecords::new(pool.clone(), ring());
        let stored = records.create(&fx.home_key).await.unwrap().unwrap();
        let storage_id = stored.storage_id.clone();
        let first_day = chrono::NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let mut from: Option<String> = None;
        for day in 1..=10u32 {
            let revision = format!("rev-{day:02}");
            assert!(
                records
                    .advance(&fx.home_key, &storage_id, from.as_deref(), &revision, None)
                    .await
                    .unwrap()
            );
            from = Some(revision.clone());
            let at = (first_day + Duration::days(i64::from(day) - 1))
                .and_hms_opt(10, 0, 0)
                .unwrap()
                .and_utc();
            set_saved_at(&pool, &storage_id, &revision, at).await;
        }
        let now = (first_day + Duration::days(9))
            .and_hms_opt(10, 0, 0)
            .unwrap()
            .and_utc();
        let mut dropped = records.prune(&fx.home_key, &storage_id, now).await.unwrap();
        dropped.sort();
        assert_eq!(dropped, ["rev-01", "rev-02", "rev-03"]);
        let kept: Vec<String> = records
            .versions(&fx.home_key)
            .await
            .unwrap()
            .unwrap()
            .versions
            .iter()
            .map(|v| v.revision.clone())
            .collect();
        assert_eq!(
            kept,
            [
                "rev-10", "rev-09", "rev-08", "rev-07", "rev-06", "rev-05", "rev-04"
            ]
        );
    })
    .await;
}

/// Acceptance 9: sweep with an empty database deletes
/// nothing; once the database knows a home, unknown and
/// stale unkept revisions go.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn sweep_skips_when_database_knows_nothing() {
    pg_test_schema::with_schema(async |pool| {
        let storage = Arc::new(FakeStorage::new());
        let now = Utc::now();
        storage.put_raw("homes/ghostsid/rev-old", vec![1], now - Duration::days(2));
        storage.put_raw(
            "homes/ghostsid/rev-fresh",
            vec![2],
            now - Duration::hours(1),
        );
        storage.put_raw(
            "homes/ghostsid/rev-x/extra",
            vec![3],
            now - Duration::days(2),
        );
        let root = TempDir::new("sweep");
        let store = make_store(
            root.path().to_path_buf(),
            pool.clone(),
            ring(),
            storage.clone(),
        );

        assert_eq!(store.sweep(now).await.unwrap(), 0);
        assert_eq!(storage.keys().len(), 3, "nothing deleted");

        // The database learns one home (one of the found
        // ids): the ghost's objects are all doomed,
        // malformed keys are left alone.
        let fx = seed(&pool, "sweep", "fake", "suspended").await;
        let records = PgHomeRecords::new(pool.clone(), ring());
        let stored = records.create(&fx.home_key).await.unwrap().unwrap();
        storage.put_raw(
            &format!("homes/{}/rev-cur", stored.storage_id),
            vec![9],
            now,
        );
        assert_eq!(store.sweep(now).await.unwrap(), 2);
        assert_eq!(
            storage.keys(),
            [
                format!("homes/{}/rev-cur", stored.storage_id),
                "homes/ghostsid/rev-x/extra".to_owned(),
            ]
        );

        // A stale unkept revision of the known home goes;
        // the current one stays.
        storage.put_raw(
            &format!("homes/{}/rev-stale", stored.storage_id),
            vec![4],
            now - Duration::days(2),
        );
        assert!(
            records
                .advance(&fx.home_key, &stored.storage_id, None, "rev-cur", None)
                .await
                .unwrap()
        );
        storage.put_raw(
            &format!("homes/{}/rev-cur", stored.storage_id),
            vec![5],
            now,
        );
        assert_eq!(store.sweep(now).await.unwrap(), 1);
        assert_eq!(
            storage.keys(),
            [
                format!("homes/{}/rev-cur", stored.storage_id),
                "homes/ghostsid/rev-x/extra".to_owned(),
            ]
        );
    })
    .await;
}

/// Acceptance 12: an archive of home A stored under the
/// id of home B does not open.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn foreign_archive_does_not_open() {
    pg_test_schema::with_schema(async |pool| {
        let fx_a = seed(&pool, "foreigna", "fake", "running").await;
        let fx_b = seed(&pool, "foreignb", "fake", "running").await;
        let storage = Arc::new(FakeStorage::new());
        let ring = ring();
        let root_a = TempDir::new("foreign-a");
        let store_a = make_store(
            root_a.path().to_path_buf(),
            pool.clone(),
            ring.clone(),
            storage.clone(),
        );
        let rev_a = store_a
            .commit(
                &fx_a.home_key,
                staged(&store_a, &[("secret.txt", "home-a")]).await,
            )
            .await
            .unwrap();
        let records = PgHomeRecords::new(pool.clone(), ring.clone());
        let sid_a = records
            .load(&fx_a.home_key)
            .await
            .unwrap()
            .unwrap()
            .storage_id;
        let bytes_a = storage.get_raw(&format!("homes/{sid_a}/{rev_a}")).unwrap();

        let stored_b = records.create(&fx_b.home_key).await.unwrap().unwrap();
        storage.put_raw(
            &format!("homes/{}/{rev_a}", stored_b.storage_id),
            bytes_a,
            Utc::now(),
        );
        sqlx::query(r#"UPDATE computers SET "homeStorageRevision" = $1 WHERE "homeKey" = $2"#)
            .bind(&rev_a)
            .bind(&fx_b.home_key)
            .execute(&pool)
            .await
            .unwrap();

        let root_b = TempDir::new("foreign-b");
        let store_b = make_store(root_b.path().to_path_buf(), pool.clone(), ring, storage);
        let outcome = store_b.read_file(&fx_b.home_key, "secret.txt", None).await;
        let error = outcome.expect_err("foreign archive must not open");
        assert!(
            error.to_string().contains("authentication")
                || error.to_string().contains("another home")
                || error.to_string().contains("malformed"),
            "unexpected error: {error}"
        );
    })
    .await;
}

/// Eviction removes a downloaded remote copy; a missing
/// cache's marker is forgotten without touching files.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn evict_and_forget_missing_cache() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "evict", "fake", "running").await;
        let storage = Arc::new(FakeStorage::new());
        let root = TempDir::new("evict");
        let store = make_store(root.path().to_path_buf(), pool.clone(), ring(), storage);
        store
            .commit(&fx.home_key, staged(&store, &[("a.txt", "stored")]).await)
            .await
            .unwrap();
        assert_eq!(
            store.read_file(&fx.home_key, "a.txt", None).await.unwrap(),
            b"stored".to_vec()
        );
        let dir = store.path_for(&fx.home_key).unwrap();
        assert!(dir.is_dir());
        assert!(store.evict_cache(&fx.home_key, None).await.unwrap());
        assert!(!dir.exists(), "evicted copy is gone");
        // Downloaded again when next read.
        assert_eq!(
            store.read_file(&fx.home_key, "a.txt", None).await.unwrap(),
            b"stored".to_vec()
        );

        // Cache dir gone, marker remains: forgetting stops
        // trusting the marker; the next read downloads again.
        std::fs::remove_dir_all(&dir).unwrap();
        store.forget_missing_cache(&fx.home_key).await.unwrap();
        assert_eq!(marker_text(root.path(), &fx.home_key), "");
        assert_eq!(
            store.read_file(&fx.home_key, "a.txt", None).await.unwrap(),
            b"stored".to_vec()
        );
    })
    .await;
}

/// Migration uploads a local home once, verifies it, and
/// skips homes already stored.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn migrate_local_home() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "migrate", "fake", "running").await;
        let storage = Arc::new(FakeStorage::new());
        let root = TempDir::new("migrate");
        let store = make_store(
            root.path().to_path_buf(),
            pool.clone(),
            ring(),
            storage.clone(),
        );
        write_cache(&store, &fx.home_key, &[("notes.txt", "local")]);
        assert_eq!(
            store
                .migrate_local(&fx.home_key, true, false)
                .await
                .unwrap(),
            "would-upload"
        );
        let records = PgHomeRecords::new(pool.clone(), ring());
        assert!(records.load(&fx.home_key).await.unwrap().is_none());
        assert_eq!(
            store
                .migrate_local(&fx.home_key, false, false)
                .await
                .unwrap(),
            "uploaded"
        );
        assert_eq!(
            store
                .migrate_local(&fx.home_key, false, false)
                .await
                .unwrap(),
            "stored"
        );
        assert_eq!(
            store
                .read_file(&fx.home_key, "notes.txt", None)
                .await
                .unwrap(),
            b"local".to_vec()
        );
        assert_eq!(storage.keys().len(), 1);
    })
    .await;
}

/// Store-level restore: an earlier version comes back,
/// keeping the one it replaces restorable.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn restores_an_earlier_version_through_the_store() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "restore", "fake", "stopped").await;
        let storage = Arc::new(FakeStorage::new());
        let root = TempDir::new("restore");
        let store = make_store(root.path().to_path_buf(), pool.clone(), ring(), storage);
        let rev1 = store
            .commit(&fx.home_key, staged(&store, &[("a.txt", "good")]).await)
            .await
            .unwrap();
        let rev2 = store
            .commit(&fx.home_key, staged(&store, &[("b.txt", "empty")]).await)
            .await
            .unwrap();
        let earlier = store.earlier_versions(&fx.home_key).await.unwrap();
        assert_eq!(earlier.len(), 1);
        assert_eq!(earlier[0].revision, rev1);

        store.restore_version(&fx.home_key, &rev1).await.unwrap();
        assert_eq!(
            store.read_file(&fx.home_key, "a.txt", None).await.unwrap(),
            b"good".to_vec()
        );
        assert!(store.read_file(&fx.home_key, "b.txt", None).await.is_err());

        // The replaced revision stays restorable.
        let earlier = store.earlier_versions(&fx.home_key).await.unwrap();
        assert_eq!(earlier.len(), 1);
        assert_eq!(earlier[0].revision, rev2);
    })
    .await;
}

/// A save deletes the objects of versions the policy
/// stops keeping.
#[ignore = "requires TEST_DATABASE_URL"]
#[tokio::test]
async fn prune_deletes_dropped_objects_on_save() {
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "pruneobj", "fake", "stopped").await;
        let storage = Arc::new(FakeStorage::new());
        let ring = ring();
        let root = TempDir::new("pruneobj");
        let store = make_store(
            root.path().to_path_buf(),
            pool.clone(),
            ring.clone(),
            storage.clone(),
        );
        let records = PgHomeRecords::new(pool.clone(), ring);
        let first_day = chrono::NaiveDate::from_ymd_opt(2026, 11, 19).unwrap();
        let mut revisions = Vec::new();
        for save in 1..=5u32 {
            let content = format!("save{save}");
            let rev = store
                .commit(&fx.home_key, staged(&store, &[("a.txt", &content)]).await)
                .await
                .unwrap();
            let sid = records
                .load(&fx.home_key)
                .await
                .unwrap()
                .unwrap()
                .storage_id;
            let at = (first_day.and_hms_opt(10, 0, 0).unwrap()
                + Duration::minutes(i64::from(save)))
            .and_utc();
            set_saved_at(&pool, &sid, &rev, at).await;
            revisions.push(rev);
        }
        let rev6 = store
            .commit(&fx.home_key, staged(&store, &[("a.txt", "save6")]).await)
            .await
            .unwrap();
        let sid = records
            .load(&fx.home_key)
            .await
            .unwrap()
            .unwrap()
            .storage_id;
        let keys = storage.keys();
        // The November saves are outside the retention
        // window by now: only the newest two (rev5, rev6)
        // remain as objects.
        assert!(keys.contains(&format!("homes/{sid}/{rev6}")), "{keys:?}");
        assert!(
            keys.contains(&format!("homes/{sid}/{}", revisions[4])),
            "{keys:?}"
        );
        for dropped in &revisions[..4] {
            assert!(
                !keys.contains(&format!("homes/{sid}/{dropped}")),
                "dropped {dropped} object remains: {keys:?}"
            );
        }
    })
    .await;
}
