//! The local-disk home store (TS `LocalAgentHomeStore`):
//! `homes/<key>` with TS revision markers, staged swaps,
//! per-home write locks, and the contained operations.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;

use rakazo_contracts::computers::{ComputerFileEntry, ComputerFileKind};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::paths::{
    assert_contained, contained_existing_path, contained_target, contained_write_path,
    ensure_contained_directory, file_handle_path, is_missing, open_read_no_follow,
    open_write_no_follow, path_exists, remove_contained_directory, safe_join, validate_home_key,
};
use super::policy::WorkspaceExportLimits;
use super::staging;
use super::walk;
use super::{
    BoxFuture, ExportOptions, HomeError, HomeStore, HomeStoreDescription, PortableFile, Staging,
    new_revision, random_hex,
};

/// The store on the local disk, rooted at the data
/// folder. Both servers must read each other's folders:
/// the layout is TS's exactly.
pub struct LocalHomeStore {
    root: PathBuf,
    save_limits: WorkspaceExportLimits,
    locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl LocalHomeStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            save_limits: super::policy::WORKSPACE_SAVE_LIMITS,
            locks: StdMutex::new(HashMap::new()),
        }
    }

    pub fn with_limits(root: PathBuf, save_limits: WorkspaceExportLimits) -> Self {
        Self {
            root,
            save_limits,
            locks: StdMutex::new(HashMap::new()),
        }
    }

    /// The deployment store: save limits from
    /// `WORKSPACE_SAVE_MAX_GB`, an invalid value an error
    /// at start.
    pub fn from_env(root: PathBuf) -> Result<Self, HomeError> {
        Ok(Self::with_limits(root, super::workspace_save_limits()?))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn save_limits(&self) -> WorkspaceExportLimits {
        self.save_limits
    }

    /// TS `describe()`: the local store keeps no versions.
    pub fn describe(&self) -> HomeStoreDescription {
        HomeStoreDescription {
            id: "local-fs",
            contract_version: "1",
            adapter_version: "0.1.0",
            revisions: false,
        }
    }

    fn bot_dir(&self, home_key: &str) -> Result<PathBuf, HomeError> {
        validate_home_key(home_key)?;
        Ok(self.root.join("homes").join(home_key))
    }

    fn previous_path(dest: &Path) -> PathBuf {
        let mut name = dest.as_os_str().to_owned();
        name.push(".previous");
        PathBuf::from(name)
    }

    fn revision_file(&self, home_key: &str) -> PathBuf {
        self.root
            .join("home-revisions")
            .join(format!("{home_key}.txt"))
    }

    fn downloaded_file(&self, home_key: &str) -> PathBuf {
        self.root.join("home-downloads").join(home_key)
    }

    /// The write lock for one home (TS `withBotWrite`):
    /// writes run one after the other in arrival order.
    pub(crate) async fn write_lock(&self, home_key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().expect("home locks poisoned");
            locks
                .entry(home_key.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    /// Waits for the home's running write, then lets go
    /// (TS `waitForBotWrite`).
    async fn wait_for_write(&self, home_key: &str) {
        drop(self.write_lock(home_key).await);
    }

    /// An interrupted commit is repaired at the next
    /// access: no home but a `.previous` → rename it back.
    pub(crate) fn recover_sync(&self, home_key: &str) -> Result<(), HomeError> {
        let dest = self.bot_dir(home_key)?;
        let previous = Self::previous_path(&dest);
        if !path_exists(&dest) && path_exists(&previous) {
            std::fs::rename(&previous, &dest)?;
        }
        Ok(())
    }

    /// Writes the revision marker and answers the revision
    /// text (TS `writeRevision`): a temp file beside the
    /// marker, renamed into place.
    pub(crate) fn write_revision_sync(
        &self,
        home_key: &str,
        revision: Option<String>,
    ) -> Result<String, HomeError> {
        let revision = revision.unwrap_or_else(new_revision);
        let directory = self.root.join("home-revisions");
        std::fs::create_dir_all(&directory)?;
        let file = self.revision_file(home_key);
        let temporary = PathBuf::from(format!("{}.{}.tmp", file.display(), random_hex(8)));
        let outcome = (|| -> Result<(), HomeError> {
            std::fs::write(&temporary, &revision)?;
            std::fs::rename(&temporary, &file)?;
            Ok(())
        })();
        let _ = std::fs::remove_file(&temporary);
        outcome?;
        Ok(revision)
    }

    /// Deletes this host's copy: the previous copy first
    /// (a read in between would restore it as the home),
    /// then the home, then both markers (TS `removeCopy`).
    pub(crate) fn remove_copy_sync(&self, home_key: &str) -> Result<(), HomeError> {
        let dest = self.bot_dir(home_key)?;
        walk::remove_tree(&Self::previous_path(&dest))?;
        walk::remove_tree(&dest)?;
        remove_file_if_present(&self.revision_file(home_key))?;
        remove_file_if_present(&self.downloaded_file(home_key))?;
        Ok(())
    }

    /// `remove` for callers holding no lock, by data root
    /// (TS `removeAgentHome` on the local store).
    pub fn remove_home_at(root: &Path, home_key: &str) -> Result<(), HomeError> {
        validate_home_key(home_key)?;
        let dest = root.join("homes").join(home_key);
        walk::remove_tree(&Self::previous_path(&dest))?;
        walk::remove_tree(&dest)?;
        remove_file_if_present(&root.join("home-revisions").join(format!("{home_key}.txt")))?;
        remove_file_if_present(&root.join("home-downloads").join(home_key))?;
        Ok(())
    }

    /// Records that this host's copy came from object
    /// storage (TS `markDownloaded`, TOOL-41).
    pub fn mark_downloaded(&self, home_key: &str) -> Result<(), HomeError> {
        validate_home_key(home_key)?;
        std::fs::create_dir_all(self.root.join("home-downloads"))?;
        std::fs::write(self.downloaded_file(home_key), b"")?;
        Ok(())
    }

    pub fn is_downloaded(&self, home_key: &str) -> bool {
        path_exists(&self.downloaded_file(home_key))
    }

    pub fn touch_revision(&self, home_key: &str) {
        if let Ok(file) = std::fs::File::open(self.revision_file(home_key)) {
            let now = SystemTime::now();
            let times = std::fs::FileTimes::new()
                .set_accessed(now)
                .set_modified(now);
            let _ = file.set_times(times);
        }
    }

    /// When the local copy was last saved, downloaded or
    /// used, if it has a revision.
    pub fn revision_used_at(&self, home_key: &str) -> Option<SystemTime> {
        std::fs::metadata(self.revision_file(home_key))
            .ok()
            .and_then(|info| info.modified().ok())
    }

    pub fn local_revision(&self, home_key: &str) -> Result<Option<String>, HomeError> {
        match std::fs::read_to_string(self.revision_file(home_key)) {
            Ok(text) => Ok(Some(text)),
            Err(error) if is_missing(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether this host has the home's directory (TS
    /// `hasCache`): an interrupted commit is repaired first,
    /// so a folder recreated later is not taken for the copy.
    pub(crate) fn has_cache(&self, home_key: &str) -> Result<bool, HomeError> {
        self.recover_sync(home_key)?;
        Ok(self.bot_dir(home_key)?.is_dir())
    }

    /// Removes staging directories a killed process left
    /// behind (TS `removeStaleStaging`), and answers how
    /// many went.
    pub fn remove_stale_staging(&self, now: SystemTime) -> Result<usize, HomeError> {
        let stale =
            staging::millis_since_epoch(now).saturating_sub(u128::from(staging::STALE_STAGING_MS));
        let mut doomed =
            staging::stale_entries(&self.root.join("staging"), &staging::is_staging_name, stale);
        doomed.extend(staging::stale_entries(
            &self.root.join("homes"),
            &|name: &str| name.starts_with('.') && name.contains(".staging-"),
            stale,
        ));
        let temp_bound = stale.min(staging::process_start_ms());
        doomed.extend(staging::stale_entries(
            &std::env::temp_dir(),
            &staging::is_staging_name,
            temp_bound,
        ));
        let count = doomed.len();
        for entry in &doomed {
            walk::remove_tree(entry)?;
        }
        Ok(count)
    }
}

fn remove_file_if_present(path: &Path) -> Result<(), HomeError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if is_missing(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn join_failed(error: tokio::task::JoinError) -> HomeError {
    HomeError::Io(std::io::Error::other(format!("home work failed: {error}")))
}

impl LocalHomeStore {
    /// Copies the home into `dest` (TS `checkout`): the
    /// same contained walk a save uses, so excluded cache
    /// and links out never land. Answers `"working"`.
    pub async fn checkout(&self, home_key: &str, dest: &Path) -> Result<String, HomeError> {
        let src = self.bot_dir(home_key)?;
        self.wait_for_write(home_key).await;
        let store = LocalHomeStore::new(self.root.clone());
        let dest = dest.to_path_buf();
        let key = home_key.to_owned();
        tokio::task::spawn_blocking(move || -> Result<String, HomeError> {
            store.recover_sync(&key)?;
            std::fs::create_dir_all(&dest)?;
            std::fs::create_dir_all(&src)?;
            walk::copy_dir(&src, &dest)?;
            Ok("working".to_owned())
        })
        .await
        .map_err(join_failed)?
    }

    /// Saves the tree at `src` as the home (TS `commit`):
    /// a folder staged on this volume by `create_staging`
    /// is moved into place, not copied, so a save never
    /// needs room for two copies. Answers the revision.
    pub async fn commit_path(&self, home_key: &str, src: &Path) -> Result<String, HomeError> {
        self.bot_dir(home_key)?;
        // Files staged on this volume by `create_staging`
        // are moved into place, not copied.
        let staged = src
            .parent()
            .map(|parent| {
                super::paths::lexical_absolute(parent)
                    == super::paths::lexical_absolute(&self.root.join("staging"))
            })
            .unwrap_or(false);
        let _guard = self.write_lock(home_key).await;
        self.swap_in(home_key, src, staged, None).await
    }

    /// Swaps a staged tree in as the home, naming the
    /// marker `revision` (TS `replaceHome`, used by the
    /// object store's hydrate with the stored revision).
    /// The caller holds the home's write lock, as TS's
    /// `replaceHome` callers do.
    pub(crate) async fn replace_home(
        &self,
        home_key: &str,
        src: &Path,
        revision: &str,
    ) -> Result<(), HomeError> {
        self.bot_dir(home_key)?;
        self.swap_in(home_key, src, true, Some(revision.to_owned()))
            .await?;
        Ok(())
    }

    /// The swap under the write lock: `commit_path` takes
    /// the lock itself; `replace_home`'s caller holds it.
    async fn swap_in(
        &self,
        home_key: &str,
        src: &Path,
        staged: bool,
        revision: Option<String>,
    ) -> Result<String, HomeError> {
        let dest = self.bot_dir(home_key)?;
        let parent = dest.parent().expect("home dir has a parent").to_path_buf();
        std::fs::create_dir_all(&parent)?;
        let inner = parent.join(format!(".{home_key}.staging-{}", random_hex(8)));
        std::fs::create_dir_all(&inner)?;
        let heartbeat = staging::keep_fresh(inner.clone());
        let root = self.root.clone();
        let key = home_key.to_owned();
        let src = src.to_path_buf();
        let inner_for_swap = inner.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            swap_home_blocking(&root, &key, &src, staged, &inner_for_swap, revision)
        })
        .await
        .map_err(join_failed);
        heartbeat.abort();
        let _ = std::fs::remove_dir_all(&inner);
        outcome?
    }

    fn export_sync(
        &self,
        home_key: &str,
        directory: &str,
        opts: &ExportOptions<'_>,
    ) -> Result<Vec<PortableFile>, HomeError> {
        self.recover_sync(home_key)?;
        let dir = self.bot_dir(home_key)?;
        // Resolve the configured store first so a linked
        // home cannot redefine containment.
        let Some(store_root) = walk::resolve_export_path(&self.root)? else {
            return Ok(Vec::new());
        };
        let Some(home) = walk::resolve_export_path(&dir)? else {
            return Ok(Vec::new());
        };
        if home != safe_join(&store_root, &format!("homes/{home_key}"))? {
            return Ok(Vec::new());
        }
        let expected = safe_join(&home, directory)?;
        let Some(root) = walk::resolve_export_path(&expected)? else {
            return Ok(Vec::new());
        };
        if root != expected {
            return Ok(Vec::new());
        }
        walk::walk_files(&root, opts)
    }

    fn read_file_sync(
        &self,
        home_key: &str,
        path: &str,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, HomeError> {
        self.recover_sync(home_key)?;
        let root = self.bot_dir(home_key)?;
        let (resolved_root, full) = contained_existing_path(&root, path)?;
        let mut handle = open_read_no_follow(&full, false)?;
        assert_contained(&resolved_root, &file_handle_path(&handle)?)?;
        if let Some(max) = max_bytes
            && handle.metadata()?.len() > max
        {
            return Err(HomeError::FileTooLarge(max));
        }
        let mut content = Vec::new();
        handle.read_to_end(&mut content)?;
        Ok(content)
    }

    fn write_file_sync(&self, home_key: &str, path: &str, content: &[u8]) -> Result<(), HomeError> {
        self.recover_sync(home_key)?;
        let root = self.bot_dir(home_key)?;
        let full = contained_write_path(&root, path)?;
        let mut handle = open_write_no_follow(&full)?;
        handle.write_all(content)?;
        Ok(())
    }

    fn list_sync(&self, home_key: &str, dir: &str) -> Result<Vec<ComputerFileEntry>, HomeError> {
        self.recover_sync(home_key)?;
        let root = self.bot_dir(home_key)?;
        let candidate = safe_join(&root, dir)?;
        let full = ensure_contained_directory(&root, &candidate)?;
        let mut listed = Vec::new();
        for (name, _entry) in walk::sorted_entries(&full)? {
            let Ok(child) = contained_target(&root, &full.join(&name)) else {
                continue;
            };
            let info = std::fs::metadata(&child)?;
            let listed_dir = dir.replace('\\', "/");
            let path = if listed_dir.is_empty() {
                name.clone()
            } else {
                format!("{}/{name}", listed_dir.trim_end_matches('/'))
            };
            listed.push(ComputerFileEntry {
                path,
                kind: if info.is_dir() {
                    ComputerFileKind::Dir
                } else {
                    ComputerFileKind::File
                },
                size: info.len() as f64,
            });
        }
        Ok(listed)
    }

    /// Deletes folders directly under `parent` (TS
    /// `removeFolders` core, without the write lock).
    pub fn remove_folders_sync(
        &self,
        home_key: &str,
        parent: &str,
        names: &[String],
    ) -> Result<bool, HomeError> {
        self.recover_sync(home_key)?;
        let root = self.bot_dir(home_key)?;
        let mut removed = false;
        for name in names {
            if remove_contained_directory(&root, parent, name)? {
                removed = true;
            }
        }
        Ok(removed)
    }
}

/// Fills a staging folder beside the home, then swaps it
/// in (TS `replaceHome`): remove `.previous`, rename the
/// home to `.previous`, rename staging to the home,
/// remove `.previous`; a failed second rename puts the
/// old home back. Callers hold the home's write lock.
fn swap_home_blocking(
    root: &Path,
    home_key: &str,
    src: &Path,
    staged: bool,
    staging: &Path,
    revision: Option<String>,
) -> Result<String, HomeError> {
    let store = LocalHomeStore::new(root.to_path_buf());
    store.recover_sync(home_key)?;
    let dest = store.bot_dir(home_key)?;
    let previous = LocalHomeStore::previous_path(&dest);
    if staged {
        walk::remove_excluded_staged_entries(src)?;
        walk::remove_tree(staging)?;
        std::fs::rename(src, staging)?;
    } else {
        walk::copy_dir(src, staging)?;
    }
    walk::remove_tree(&previous)?;
    if path_exists(&dest) {
        std::fs::rename(&dest, &previous)?;
    }
    if let Err(error) = std::fs::rename(staging, &dest) {
        if !path_exists(&dest) && path_exists(&previous) {
            let _ = std::fs::rename(&previous, &dest);
        }
        return Err(error.into());
    }
    walk::remove_tree(&previous)?;
    store.write_revision_sync(home_key, revision)
}

impl HomeStore for LocalHomeStore {
    fn is_local(&self) -> bool {
        true
    }

    fn save_limits(&self) -> rakazo_adapters::computers::WorkspaceExportLimits {
        rakazo_adapters::computers::WorkspaceExportLimits {
            max_bytes: self.save_limits.max_bytes,
            max_files: self.save_limits.max_files,
        }
    }

    fn path_for(&self, home_key: &str) -> Result<PathBuf, HomeError> {
        Ok(super::paths::lexical_absolute(&self.bot_dir(home_key)?))
    }

    fn create_staging<'a>(&'a self) -> BoxFuture<'a, Result<Staging, HomeError>> {
        let parent = self.root.join("staging");
        Box::pin(async move { staging::create_staging_directory(&parent).await })
    }

    fn commit<'a>(
        &'a self,
        home_key: &'a str,
        staged: Staging,
    ) -> BoxFuture<'a, Result<String, HomeError>> {
        let src = staged.into_path();
        Box::pin(async move { self.commit_path(home_key, &src).await })
    }

    fn revise<'a>(&'a self, home_key: &'a str) -> BoxFuture<'a, Result<String, HomeError>> {
        Box::pin(async move {
            self.bot_dir(home_key)?;
            let _guard = self.write_lock(home_key).await;
            let store = LocalHomeStore::new(self.root.clone());
            let key = home_key.to_owned();
            tokio::task::spawn_blocking(move || store.write_revision_sync(&key, None))
                .await
                .map_err(join_failed)?
        })
    }

    fn export<'a>(
        &'a self,
        home_key: &'a str,
        directory: &'a str,
        opts: ExportOptions<'a>,
    ) -> BoxFuture<'a, Result<Vec<PortableFile>, HomeError>> {
        Box::pin(async move {
            self.bot_dir(home_key)?;
            self.wait_for_write(home_key).await;
            let store = LocalHomeStore::new(self.root.clone());
            let key = home_key.to_owned();
            let directory = directory.to_owned();
            let ExportOptions {
                skip_hidden,
                max_file_bytes,
                on_oversized,
            } = opts;
            // The blocking walk cannot borrow the caller's
            // callback, so it records sizes through an owned
            // sink; the callback then replays them in order.
            let sizes = Arc::new(StdMutex::new(Vec::new()));
            let recorded = sizes.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let record = |size: u64| recorded.lock().expect("sizes poisoned").push(size);
                let walk_opts = ExportOptions {
                    skip_hidden,
                    max_file_bytes,
                    on_oversized: Some(&record),
                };
                store.export_sync(&key, &directory, &walk_opts)
            })
            .await
            .map_err(join_failed)?;
            if let Some(callback) = on_oversized {
                for size in sizes.lock().expect("sizes poisoned").iter().copied() {
                    callback(size);
                }
            }
            outcome
        })
    }

    fn read_file<'a>(
        &'a self,
        home_key: &'a str,
        path: &'a str,
        max_bytes: Option<u64>,
    ) -> BoxFuture<'a, Result<Vec<u8>, HomeError>> {
        Box::pin(async move {
            self.bot_dir(home_key)?;
            self.wait_for_write(home_key).await;
            let store = LocalHomeStore::new(self.root.clone());
            let key = home_key.to_owned();
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || store.read_file_sync(&key, &path, max_bytes))
                .await
                .map_err(join_failed)?
        })
    }

    fn write_file<'a>(
        &'a self,
        home_key: &'a str,
        path: &'a str,
        content: &'a [u8],
    ) -> BoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async move {
            self.bot_dir(home_key)?;
            let _guard = self.write_lock(home_key).await;
            let store = LocalHomeStore::new(self.root.clone());
            let key = home_key.to_owned();
            let path = path.to_owned();
            let content = content.to_vec();
            tokio::task::spawn_blocking(move || store.write_file_sync(&key, &path, &content))
                .await
                .map_err(join_failed)?
        })
    }

    fn list<'a>(
        &'a self,
        home_key: &'a str,
        dir: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ComputerFileEntry>, HomeError>> {
        Box::pin(async move {
            self.bot_dir(home_key)?;
            self.wait_for_write(home_key).await;
            let store = LocalHomeStore::new(self.root.clone());
            let key = home_key.to_owned();
            let dir = dir.to_owned();
            tokio::task::spawn_blocking(move || store.list_sync(&key, &dir))
                .await
                .map_err(join_failed)?
        })
    }

    fn remove_folders<'a>(
        &'a self,
        home_key: &'a str,
        parent: &'a str,
        names: &'a [String],
    ) -> BoxFuture<'a, Result<bool, HomeError>> {
        Box::pin(async move {
            self.bot_dir(home_key)?;
            let _guard = self.write_lock(home_key).await;
            let store = LocalHomeStore::new(self.root.clone());
            let key = home_key.to_owned();
            let parent = parent.to_owned();
            let names = names.to_vec();
            tokio::task::spawn_blocking(move || store.remove_folders_sync(&key, &parent, &names))
                .await
                .map_err(join_failed)?
        })
    }

    fn remove<'a>(&'a self, home_key: &'a str) -> BoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async move {
            self.bot_dir(home_key)?;
            let _guard = self.write_lock(home_key).await;
            let store = LocalHomeStore::new(self.root.clone());
            let key = home_key.to_owned();
            tokio::task::spawn_blocking(move || store.remove_copy_sync(&key))
                .await
                .map_err(join_failed)?
        })
    }
}
