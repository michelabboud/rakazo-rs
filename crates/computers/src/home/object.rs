//! Homes whose source of truth is object storage, with
//! the data folder as a local cache (TS
//! `ObjectAgentHomeStore`). Each save packs the home into
//! one archive, seals it with the home's data key (bound
//! to the storage id and revision), and uploads it as
//! `homes/<storage id>/<revision>`; the database then
//! moves the home to that revision. A few earlier
//! revisions stay restorable; the rest are deleted.
//! Reads first bring the cache up to the stored revision.
//!
//! The cached copy is the local store by composition: a
//! computer that mounts its home keeps working in it, and
//! its checkpoints upload it; other saves upload straight
//! from a staged tree, and the cached copy is removed
//! once idle.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use rakazo_adapters::computer_providers::{ServerHomeMount, sandbox_kind_capabilities};
use rakazo_adapters::object_storage::{ObjectStorage, StorageError};
use rakazo_contracts::computers::ComputerFileEntry;

use super::archive::{HomeArchiveLimits, unpack_home};
use super::local::LocalHomeStore;
use super::object_transfer::ChannelSource;
use super::records::{HomePublication, MountedCheckpoint, PgHomeRecords, RecordsError, StoredHome};
use super::versions::{HomeVersion, HomeVersionError};
use super::{
    BoxFuture, ExportOptions, HomeError, HomeStore, HomeStoreDescription, HomeVersions,
    PortableFile, Staging,
};

const HOMES_PREFIX: &str = "homes/";
/// A remote computer's cached copy nothing has read for
/// this long is removed.
const IDLE_CACHE_MS: i64 = 60 * 60_000;
/// An export in progress marks its copy as used this often.
const READER_HEARTBEAT_MS: u64 = 5 * 60_000;
/// Revisions left by a crashed save are removed once they
/// are clearly not in progress.
const STALE_REVISION_MS: i64 = 24 * 60 * 60_000;
/// Folder removal starts over this many times when
/// another process saves the home meanwhile.
const REMOVE_FOLDERS_ATTEMPTS: usize = 3;

pub(crate) fn object_key(storage_id: &str, revision: &str) -> String {
    format!("{HOMES_PREFIX}{storage_id}/{revision}")
}

/// Bound into every sealed segment, so an object moved to
/// another home or revision fails.
pub(crate) fn sealed_id(storage_id: &str, revision: &str) -> String {
    format!("home/{storage_id}/{revision}")
}

fn home_error(error: RecordsError) -> HomeError {
    match error {
        RecordsError::Db(error) => HomeError::Message(error.to_string()),
        RecordsError::Content(message) => HomeError::Message(message),
        RecordsError::Versions(error) => HomeError::Message(error.to_string()),
        RecordsError::LeaseLost(key) => HomeError::Message(format!("Lost the lease on {key}")),
        RecordsError::Message(message) => HomeError::Message(message),
    }
}

pub(crate) fn storage_error(error: StorageError) -> HomeError {
    HomeError::Message(error.to_string())
}

pub(crate) fn lease_lost_home_error(key: &str) -> HomeError {
    HomeError::Message(format!("Lost the lease on {key}"))
}

pub(crate) fn join_failed(error: tokio::task::JoinError) -> HomeError {
    HomeError::Io(std::io::Error::other(format!("home work failed: {error}")))
}

/// Counts a read of the cached copy, which eviction waits
/// out. A long read also keeps the copy marked as used, so
/// other processes' idle eviction leaves it alone.
struct ReaderGuard {
    readers: Arc<StdMutex<HashMap<String, usize>>>,
    home_key: String,
    heartbeat: Option<tokio::task::AbortHandle>,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
        }
        let mut readers = self.readers.lock().expect("home readers poisoned");
        let left = readers.get(&self.home_key).copied().unwrap_or(1) - 1;
        if left == 0 {
            readers.remove(&self.home_key);
        } else {
            readers.insert(self.home_key.clone(), left);
        }
    }
}

/// The object-storage home store.
pub struct ObjectHomeStore {
    pub(crate) local: Arc<LocalHomeStore>,
    pub(crate) storage: Arc<dyn ObjectStorage>,
    pub(crate) records: PgHomeRecords,
    pub(crate) limits: HomeArchiveLimits,
    pub(crate) readers: Arc<StdMutex<HashMap<String, usize>>>,
}

impl ObjectHomeStore {
    pub fn new(
        local: LocalHomeStore,
        storage: Arc<dyn ObjectStorage>,
        records: PgHomeRecords,
        limits: HomeArchiveLimits,
    ) -> Self {
        Self {
            local: Arc::new(local),
            storage,
            records,
            limits,
            readers: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    /// TS `describe()`: the object store reports no
    /// revisions capability, exactly as TS does.
    pub fn describe(&self) -> HomeStoreDescription {
        HomeStoreDescription {
            id: "object-storage",
            contract_version: "1",
            adapter_version: "0.1.0",
            revisions: false,
        }
    }

    fn start_reading(&self, home_key: &str) -> ReaderGuard {
        let mut readers = self.readers.lock().expect("home readers poisoned");
        *readers.entry(home_key.to_owned()).or_insert(0) += 1;
        drop(readers);
        let local = self.local.clone();
        let key = home_key.to_owned();
        let heartbeat = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(READER_HEARTBEAT_MS)).await;
                local.touch_revision(&key);
            }
        });
        ReaderGuard {
            readers: self.readers.clone(),
            home_key: home_key.to_owned(),
            heartbeat: Some(heartbeat.abort_handle()),
        }
    }

    /// Hydrates, then reads the cached copy with eviction
    /// held off until the read ends.
    async fn reading<Fut, T>(&self, home_key: &str, read: Fut) -> Result<T, HomeError>
    where
        Fut: Future<Output = Result<T, HomeError>>,
    {
        let _guard = self.start_reading(home_key);
        self.hydrate_inner(home_key, false).await?;
        read.await
    }
}

impl ObjectHomeStore {
    /// Packs, seals and uploads the cached copy, or
    /// `source` when given, then moves the home to it.
    /// `base` is the stored revision the copy was checked
    /// against (the stored revision now when not given);
    /// the move fails if the home has moved past it. Only
    /// a confirmed refusal discards the upload: an error
    /// may hide a committed move, so that object is left
    /// for the sweep, which keeps whatever revision the
    /// home points at.
    async fn upload(
        &self,
        home_key: &str,
        base: Option<Option<String>>,
        verify: bool,
        source: Option<PathBuf>,
        checkpoint: Option<MountedCheckpoint>,
    ) -> Result<String, HomeError> {
        let Some(stored) = self.records.create(home_key).await.map_err(home_error)? else {
            return Err(HomeError::Message("Agent home has no computer".into()));
        };
        let base = base.unwrap_or_else(|| stored.revision.clone());
        let revision = super::new_revision();
        let key = object_key(&stored.storage_id, &revision);
        let home = match &source {
            Some(source) => source.clone(),
            None => self.local.path_for(home_key)?,
        };
        tokio::fs::create_dir_all(&home).await?;
        let discard = |storage: Arc<dyn ObjectStorage>, key: String| async move {
            let _ = storage.delete(&[key]).await;
        };
        let digest = self
            .upload_object(&stored, &revision, &home, checkpoint.as_ref())
            .await?;
        if verify && let Err(error) = self.verify(&stored, &revision, &digest).await {
            discard(self.storage.clone(), key).await;
            return Err(error);
        }
        let proposal = serde_json::json!({
            "version": 1,
            "storageId": stored.storage_id,
            "base": base,
            "revision": revision,
        })
        .to_string();
        let local = self.local.clone();
        let proposal_key = home_key.to_owned();
        let mut write_proposal = move || -> Result<(), HomeError> {
            local.write_revision_sync(&proposal_key, Some(proposal.clone()))?;
            Ok(())
        };
        let publication = source.is_none().then(|| HomePublication {
            write_proposal: &mut write_proposal,
            checkpoint: checkpoint.clone(),
        });
        let advanced = match self
            .records
            .advance(
                home_key,
                &stored.storage_id,
                base.as_deref(),
                &revision,
                publication,
            )
            .await
        {
            Ok(advanced) => advanced,
            Err(RecordsError::LeaseLost(lease_key)) => {
                discard(self.storage.clone(), key).await;
                return Err(lease_lost_home_error(&lease_key));
            }
            Err(error) => {
                let current = self.records.load(home_key).await;
                match current {
                    Ok(Some(current))
                        if current.storage_id == stored.storage_id
                            && current.revision.as_deref() == Some(revision.as_str()) =>
                    {
                        true
                    }
                    _ => return Err(home_error(error)),
                }
            }
        };
        if !advanced {
            discard(self.storage.clone(), key).await;
            return Err(HomeError::SaveConflict);
        }
        if let Err(error) = self.prune_versions(home_key, &stored.storage_id).await {
            tracing::warn!(error = %error, "home version pruning failed");
        }
        Ok(revision)
    }

    /// The sweep removes any object whose deletion fails
    /// here, since no version row keeps it.
    async fn prune_versions(&self, home_key: &str, storage_id: &str) -> Result<(), HomeError> {
        let dropped = self
            .records
            .prune(home_key, storage_id, Utc::now())
            .await
            .map_err(home_error)?;
        if !dropped.is_empty() {
            let keys: Vec<String> = dropped
                .iter()
                .map(|revision| object_key(storage_id, revision))
                .collect();
            self.storage.delete(&keys).await.map_err(storage_error)?;
        }
        Ok(())
    }

    async fn is_live_cache(&self, home_key: &str) -> Result<bool, HomeError> {
        let kinds = self
            .records
            .kinds(&[home_key.to_owned()])
            .await
            .map_err(home_error)?;
        Ok(match kinds.get(home_key) {
            None => true,
            Some(kind) => {
                sandbox_kind_capabilities(kind).server_home_mount == ServerHomeMount::Always
            }
        })
    }
}

struct CacheRevision {
    stored: Option<StoredHome>,
    local: Option<String>,
    from_storage: bool,
}

impl ObjectHomeStore {
    /// Cached saves retain their proposed revision and
    /// base in the marker. Unlike a plain downloaded
    /// revision, this is a live copy: an unresolved or
    /// competing save must never cause hydration to
    /// replace it.
    async fn load_cache_revision(
        &self,
        home_key: &str,
        checkpoint: Option<MountedCheckpoint>,
    ) -> Result<CacheRevision, HomeError> {
        // Read in this order: a newly stored revision must
        // see the proposal published before its move, even
        // when another process saves while the database
        // read is in flight.
        let stored = self.records.load(home_key).await.map_err(home_error)?;
        let local = self.local.local_revision(home_key)?;
        let from_storage = |local: &LocalHomeStore| local.is_downloaded(home_key);
        let Some(local_text) = &local else {
            return Ok(CacheRevision {
                stored,
                local: None,
                from_storage: from_storage(&self.local),
            });
        };
        if !local_text.starts_with('{') {
            return Ok(CacheRevision {
                stored,
                local,
                from_storage: from_storage(&self.local),
            });
        }
        let pending: serde_json::Value =
            serde_json::from_str(local_text).map_err(|_| HomeError::SaveConflict)?;
        let p_storage = pending.get("storageId").and_then(|v| v.as_str());
        let p_revision = pending.get("revision").and_then(|v| v.as_str());
        let p_base = pending.get("base");
        let valid = pending.get("version").and_then(|v| v.as_i64()) == Some(1)
            && p_storage.is_some()
            && p_revision.is_some()
            && p_base.is_some_and(|base| base.is_null() || base.as_str().is_some());
        if !valid {
            return Err(HomeError::SaveConflict);
        }
        let pending_storage = p_storage.expect("validated").to_owned();
        let pending_revision = p_revision.expect("validated").to_owned();
        let pending_base: Option<String> = p_base.and_then(|base| base.as_str()).map(str::to_owned);
        // A published proposal means the copy is, or was,
        // stored.
        let from_storage = true;
        if !self.local.has_cache(home_key)? {
            return Ok(CacheRevision {
                stored,
                local: None,
                from_storage,
            });
        }
        let settled = stored.as_ref().is_some_and(|stored| {
            stored.storage_id == pending_storage
                && (stored.revision.as_deref() == Some(pending_revision.as_str())
                    || stored.revision == pending_base)
        });
        if !settled {
            // Only a Docker computer works in the cached
            // copy. Any other computer saves from its own
            // files, so a revision stored since the proposal
            // supersedes this copy.
            if !self.is_live_cache(home_key).await? {
                return Ok(CacheRevision {
                    stored,
                    local: None,
                    from_storage,
                });
            }
            // An unrelated revision cannot prove whether
            // this save committed. Replacing the cache or
            // uploading over that revision could destroy
            // either writer's work.
            return Err(HomeError::SaveConflict);
        }
        let stored = stored.expect("settled implies stored");
        if stored.revision.as_deref() == Some(pending_revision.as_str()) {
            return Ok(CacheRevision {
                stored: Some(stored),
                local: Some(pending_revision),
                from_storage,
            });
        }
        // Still at the base: save the latest local bytes
        // with the usual compare-and-swap. Never republish
        // the old upload: it may have been swept during
        // the outage.
        let revision = self
            .upload(
                home_key,
                Some(stored.revision.clone()),
                false,
                None,
                checkpoint,
            )
            .await?;
        let mut stored = stored;
        stored.revision = Some(revision.clone());
        Ok(CacheRevision {
            stored: Some(stored),
            local: Some(revision),
            from_storage,
        })
    }

    /// Brings the cached copy up to the stored revision. A
    /// home never saved to object storage keeps its local
    /// copy. A remote computer's copy of a stored home
    /// whose stored copy was since deleted is removed, so
    /// the deleted files never reach a computer again.
    async fn hydrate_inner(&self, home_key: &str, keep_live_cache: bool) -> Result<(), HomeError> {
        let _guard = self.local.write_lock(home_key).await;
        // A running computer's mounted copy can be newer
        // than any save, so it is never replaced. A folder
        // whose revision was forgotten is not that copy,
        // even once something recreates it.
        if keep_live_cache
            && self.local.local_revision(home_key)?.is_some()
            && self.local.has_cache(home_key)?
        {
            return Ok(());
        }
        let loaded = self.load_cache_revision(home_key, None).await?;
        let Some(revision) = loaded
            .stored
            .as_ref()
            .and_then(|stored| stored.revision.clone())
        else {
            if loaded.from_storage && !self.is_live_cache(home_key).await? {
                self.local.remove_copy_sync(home_key)?;
            }
            return Ok(());
        };
        // A removed cache directory leaves its marker
        // behind; only a present copy counts.
        if loaded.local.as_deref() == Some(revision.as_str()) && self.local.has_cache(home_key)? {
            // Copies downloaded before downloads were
            // recorded are recognized by matching the
            // revision.
            if !loaded.from_storage {
                self.local.mark_downloaded(home_key)?;
            }
            self.local.touch_revision(home_key);
            return Ok(());
        }
        let stored = loaded.stored.expect("revision implies stored");
        let staging = self.local.create_staging().await?;
        let staging_path = staging.path().to_path_buf();
        let rx = self.download_chunks(&stored, &revision).await?;
        let limits = self.limits;
        let dest = staging_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut source = ChannelSource { rx };
            unpack_home(&mut source, &dest, limits)
        })
        .await
        .map_err(join_failed)??;
        self.local
            .replace_home(home_key, &staging_path, &revision)
            .await?;
        self.local.mark_downloaded(home_key)?;
        // The staged tree moved into place; dropping the
        // guard removes nothing that remains.
        drop(staging);
        Ok(())
    }

    /// Saves the cached copy, which a mounted computer
    /// has been changing in place. Refused when the cache
    /// is missing or older than the stored revision, so a
    /// stale or empty copy never replaces a newer one,
    /// even if another host saves while this one packs.
    pub async fn revise_checkpoint(
        &self,
        home_key: &str,
        checkpoint: Option<MountedCheckpoint>,
    ) -> Result<String, HomeError> {
        let _guard = self.local.write_lock(home_key).await;
        if let Some(checkpoint) = &checkpoint {
            checkpoint
                .lease
                .assert_live()
                .map_err(|error| match error {
                    rakazo_db::leases::LeaseError::Lost(key) => lease_lost_home_error(&key),
                    other => HomeError::Message(other.to_string()),
                })?;
        }
        let loaded = self
            .load_cache_revision(home_key, checkpoint.clone())
            .await?;
        let base = loaded
            .stored
            .as_ref()
            .and_then(|stored| stored.revision.clone());
        if let Some(base) = &base
            && (loaded.local.as_deref() != Some(base.as_str())
                || !self.local.has_cache(home_key)?)
        {
            return Err(HomeError::StaleCache);
        }
        self.upload(home_key, Some(base), false, None, checkpoint)
            .await
    }

    /// Stops trusting the revision of a cached copy that
    /// is gone, so a folder recreated later is downloaded
    /// into rather than taken for that copy. Only the
    /// marker is cleared, never files.
    pub async fn forget_missing_cache(&self, home_key: &str) -> Result<(), HomeError> {
        let _guard = self.local.write_lock(home_key).await;
        if !self.local.has_cache(home_key)? && self.local.local_revision(home_key)?.is_some() {
            self.local
                .write_revision_sync(home_key, Some(String::new()))?;
        }
        Ok(())
    }

    /// Removes the folders from the stored copy too, so
    /// no host or later boot gets them back. A remote
    /// computer can save between the download and this
    /// save; its files are then the stored copy, so
    /// removal starts over from them. A mounted computer's
    /// copy is never replaced, so that still fails.
    async fn remove_folders_inner(
        &self,
        home_key: &str,
        parent: &str,
        names: &[String],
    ) -> Result<bool, HomeError> {
        self.hydrate_inner(home_key, false).await?;
        let stored = self
            .records
            .load(home_key)
            .await
            .map_err(home_error)?
            .is_some_and(|stored| stored.revision.is_some());
        let before = self.local.local_revision(home_key)?;
        if !self.local.remove_folders(home_key, parent, names).await? {
            return Ok(false);
        }
        match self.revise_checkpoint(home_key, None).await {
            Ok(_) => Ok(true),
            Err(error) => {
                // Before publication, restore stored folders
                // so a retry can remove them again. After
                // publication, keep the live copy. A home
                // never stored keeps its only copy.
                if stored && self.local.local_revision(home_key)? == before {
                    self.local.remove(home_key).await?;
                }
                // The computer was deleted meanwhile, and
                // its stored home with it.
                let kinds = self
                    .records
                    .kinds(&[home_key.to_owned()])
                    .await
                    .map_err(home_error)?;
                if !kinds.contains_key(home_key) {
                    return Ok(true);
                }
                Err(error)
            }
        }
    }

    /// Removes this host's copy of a remote computer's
    /// home once the bucket holds it and no export here is
    /// reading it; it is downloaded again when next needed.
    /// Never call it for a mounted computer, which works
    /// directly in the copy.
    pub async fn evict_cache(
        &self,
        home_key: &str,
        idle_before: Option<SystemTime>,
    ) -> Result<bool, HomeError> {
        let _guard = self.local.write_lock(home_key).await;
        if self
            .readers
            .lock()
            .expect("home readers poisoned")
            .contains_key(home_key)
        {
            return Ok(false);
        }
        if let Some(idle_before) = idle_before {
            // Checked under the lock: a read that started
            // since the sweep looked keeps the copy.
            match self.local.revision_used_at(home_key) {
                None => return Ok(false),
                Some(used) if used > idle_before => return Ok(false),
                _ => {}
            }
        }
        let stored = self.records.load(home_key).await.map_err(home_error)?;
        let has_revision = stored.is_some_and(|stored| stored.revision.is_some());
        if !has_revision
            && !(self.local.is_downloaded(home_key) && !self.is_live_cache(home_key).await?)
        {
            return Ok(false);
        }
        self.local.remove_copy_sync(home_key)?;
        Ok(true)
    }

    /// Evicts cached copies of remote computers' homes
    /// that nothing read in the last hour.
    pub async fn evict_idle_caches(&self, now: SystemTime) -> Result<usize, HomeError> {
        let homes = self.local_homes()?;
        let kinds = self.records.kinds(&homes).await.map_err(home_error)?;
        let mut evicted = 0;
        for home_key in &homes {
            let Some(kind) = kinds.get(home_key) else {
                continue;
            };
            if sandbox_kind_capabilities(kind).server_home_mount == ServerHomeMount::Always {
                continue;
            }
            let idle_before = now - Duration::from_millis(IDLE_CACHE_MS as u64);
            if self.evict_cache(home_key, Some(idle_before)).await? {
                evicted += 1;
            }
        }
        Ok(evicted)
    }

    /// Home keys with a directory in the local cache, for
    /// migration.
    pub fn local_homes(&self) -> Result<Vec<String>, HomeError> {
        let homes_dir = self.local.root().join("homes");
        let mut homes = Vec::new();
        let entries = match std::fs::read_dir(&homes_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(homes);
            }
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type()?.is_dir() && !name.starts_with('.') && !name.ends_with(".previous")
            {
                homes.push(name);
            }
        }
        homes.sort();
        Ok(homes)
    }

    /// Deletes objects whose home no longer exists, and
    /// revisions neither current nor kept as a version
    /// (a crashed save's, or one whose pruning failed to
    /// delete it). Assumes the bucket prefix belongs to
    /// this deployment alone; deletes nothing when the
    /// database knows none of the stored homes.
    pub async fn sweep(&self, now: DateTime<Utc>) -> Result<usize, HomeError> {
        let mut found: HashMap<String, Vec<(String, String, DateTime<Utc>)>> = HashMap::new();
        let mut listing = self.storage.list(HOMES_PREFIX);
        while let Some(item) = listing.next().await {
            let object = item.map_err(storage_error)?;
            let rest = object
                .key
                .strip_prefix(HOMES_PREFIX)
                .expect("listed prefix")
                .to_owned();
            let parts: Vec<&str> = rest.split('/').collect();
            if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
                continue;
            }
            found.entry(parts[0].to_owned()).or_default().push((
                object.key,
                parts[1].to_owned(),
                object.last_modified,
            ));
        }
        let storage_ids: Vec<String> = found.keys().cloned().collect();
        let kept = self
            .records
            .revisions(&storage_ids)
            .await
            .map_err(home_error)?;
        // A database that knows none of the stored homes
        // is more likely the wrong database (or one this
        // process cannot read) than one whose every home
        // was deleted.
        if !found.is_empty() && kept.is_empty() {
            tracing::warn!(unknown_homes = found.len(), "home.storage.sweep_skipped");
            return Ok(0);
        }
        let mut doomed: Vec<String> = Vec::new();
        for (storage_id, objects) in &found {
            let kept_revisions = kept.get(storage_id);
            for (key, revision, last_modified) in objects {
                let stale = (now - *last_modified).num_milliseconds() > STALE_REVISION_MS;
                if kept_revisions.is_none()
                    || (kept_revisions.is_some_and(|kept| !kept.contains(revision)) && stale)
                {
                    doomed.push(key.clone());
                }
            }
        }
        let count = doomed.len();
        if !doomed.is_empty() {
            self.storage.delete(&doomed).await.map_err(storage_error)?;
        }
        Ok(count)
    }

    /// Uploads a local home and verifies the archive
    /// before recording the new revision. Homes already
    /// stored are skipped unless the deployment is
    /// switching from local mode, where the disk copy is
    /// authoritative.
    pub async fn migrate_local(
        &self,
        home_key: &str,
        dry_run: bool,
        replace_stored: bool,
    ) -> Result<&'static str, HomeError> {
        let _guard = self.local.write_lock(home_key).await;
        let base = self
            .records
            .load(home_key)
            .await
            .map_err(home_error)?
            .and_then(|stored| stored.revision);
        if base.is_some() && !replace_stored {
            return Ok("stored");
        }
        if dry_run {
            return Ok("would-upload");
        }
        if self
            .records
            .create(home_key)
            .await
            .map_err(home_error)?
            .is_none()
        {
            return Ok("no-computer");
        }
        self.upload(home_key, Some(base), true, None, None).await?;
        Ok("uploaded")
    }

    async fn stored_revisions(
        &self,
        storage_id: &str,
    ) -> Result<HashSet<String>, HomeVersionError> {
        let prefix = format!("{HOMES_PREFIX}{storage_id}/");
        let mut present = HashSet::new();
        let mut listing = self.storage.list(&prefix);
        while let Some(item) = listing.next().await {
            let object = item.map_err(|error| HomeVersionError::Internal(error.to_string()))?;
            present.insert(
                object
                    .key
                    .strip_prefix(&prefix)
                    .expect("listed prefix")
                    .to_owned(),
            );
        }
        Ok(present)
    }

    /// Earlier versions of the home that can be restored,
    /// newest first.
    pub async fn earlier_versions(
        &self,
        home_key: &str,
    ) -> Result<Vec<HomeVersion>, HomeVersionError> {
        let Some(listed) = self.records.versions(home_key).await? else {
            return Ok(Vec::new());
        };
        let present = self.stored_revisions(&listed.storage_id).await?;
        let current = listed.current;
        let mut versions: Vec<HomeVersion> = listed
            .versions
            .into_iter()
            .filter(|version| {
                Some(version.revision.as_str()) != current.as_deref()
                    && present.contains(&version.revision)
            })
            .collect();
        versions.sort_by_key(|version| std::cmp::Reverse(version.saved_at));
        Ok(versions)
    }

    /// Makes an earlier version current. Only a computer
    /// that is not running qualifies, and its next start
    /// restores it; a cached copy here is downloaded again
    /// when next read.
    pub async fn restore_version(
        &self,
        home_key: &str,
        revision: &str,
    ) -> Result<(), HomeVersionError> {
        let Some(listed) = self.records.versions(home_key).await? else {
            return Err(HomeVersionError::NotFound);
        };
        let present = self.stored_revisions(&listed.storage_id).await?;
        if !listed.versions.iter().any(|v| v.revision == revision) || !present.contains(revision) {
            return Err(HomeVersionError::NotFound);
        }
        self.records
            .restore(home_key, &listed.storage_id, revision)
            .await?;
        Ok(())
    }

    /// Copies the home into `dest` (TS `checkout`): the
    /// cache is brought up to the stored revision first.
    /// Answers `"working"`, as the local store does.
    pub async fn checkout(&self, home_key: &str, dest: &Path) -> Result<String, HomeError> {
        self.reading(home_key, self.local.checkout(home_key, dest))
            .await
    }
}

/// The object store's versions capability (the trait grows
/// TOOL-31's methods; the store's own `earlier_versions`
/// and `restore_version` carry them today).
impl HomeVersions for ObjectHomeStore {}

impl HomeStore for ObjectHomeStore {
    fn path_for(&self, home_key: &str) -> Result<PathBuf, HomeError> {
        self.local.path_for(home_key)
    }

    fn create_staging<'a>(&'a self) -> BoxFuture<'a, Result<Staging, HomeError>> {
        self.local.create_staging()
    }

    /// Saves a remote computer's exported files from the
    /// staged tree without copying them into the cache. A
    /// cached copy this makes stale is downloaded again
    /// when next read, and removed once idle.
    fn commit<'a>(
        &'a self,
        home_key: &'a str,
        staged: Staging,
    ) -> BoxFuture<'a, Result<String, HomeError>> {
        Box::pin(async move {
            let source = staged.path().to_path_buf();
            let _guard = self.local.write_lock(home_key).await;
            self.upload(home_key, None, false, Some(source), None).await
        })
    }

    /// Saves the cached copy (TS `revise` without a
    /// checkpoint; mounted saves use `revise_checkpoint`).
    fn revise<'a>(&'a self, home_key: &'a str) -> BoxFuture<'a, Result<String, HomeError>> {
        Box::pin(async move { self.revise_checkpoint(home_key, None).await })
    }

    fn export<'a>(
        &'a self,
        home_key: &'a str,
        directory: &'a str,
        opts: ExportOptions<'a>,
    ) -> BoxFuture<'a, Result<Vec<PortableFile>, HomeError>> {
        Box::pin(async move {
            self.reading(home_key, self.local.export(home_key, directory, opts))
                .await
        })
    }

    fn read_file<'a>(
        &'a self,
        home_key: &'a str,
        path: &'a str,
        max_bytes: Option<u64>,
    ) -> BoxFuture<'a, Result<Vec<u8>, HomeError>> {
        Box::pin(async move {
            self.reading(home_key, self.local.read_file(home_key, path, max_bytes))
                .await
        })
    }

    fn write_file<'a>(
        &'a self,
        home_key: &'a str,
        path: &'a str,
        content: &'a [u8],
    ) -> BoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async move {
            self.hydrate_inner(home_key, false).await?;
            self.local.write_file(home_key, path, content).await?;
            self.revise_checkpoint(home_key, None).await?;
            Ok(())
        })
    }

    fn list<'a>(
        &'a self,
        home_key: &'a str,
        dir: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ComputerFileEntry>, HomeError>> {
        Box::pin(async move { self.reading(home_key, self.local.list(home_key, dir)).await })
    }

    fn remove_folders<'a>(
        &'a self,
        home_key: &'a str,
        parent: &'a str,
        names: &'a [String],
    ) -> BoxFuture<'a, Result<bool, HomeError>> {
        Box::pin(async move {
            let mut attempt = 0;
            loop {
                attempt += 1;
                match self.remove_folders_inner(home_key, parent, names).await {
                    Ok(removed) => return Ok(removed),
                    Err(error) => {
                        let retryable =
                            matches!(error, HomeError::StaleCache | HomeError::SaveConflict)
                                && !self.is_live_cache(home_key).await?;
                        if !retryable || attempt >= REMOVE_FOLDERS_ATTEMPTS {
                            return Err(error);
                        }
                    }
                }
            }
        })
    }

    fn remove<'a>(&'a self, home_key: &'a str) -> BoxFuture<'a, Result<(), HomeError>> {
        self.local.remove(home_key)
    }

    fn hydrate<'a>(
        &'a self,
        home_key: &'a str,
        keep_live: bool,
    ) -> BoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async move { self.hydrate_inner(home_key, keep_live).await })
    }

    fn versions(&self) -> Option<&dyn HomeVersions> {
        Some(self)
    }

    fn save_limits(&self) -> rakazo_adapters::computers::WorkspaceExportLimits {
        let limits = self.local.save_limits();
        rakazo_adapters::computers::WorkspaceExportLimits {
            max_bytes: limits.max_bytes,
            max_files: limits.max_files,
        }
    }
}
