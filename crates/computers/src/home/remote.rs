//! Computer homes on a remote disk (TOOL-42; TS
//! `RemoteDiskAgentHomeStore`): one provider disk per home,
//! mounted in-guest where the sandbox can, otherwise read and
//! written through the disk's object interface. The local
//! store is the host cache and an optional migration source
//! hydrates a fresh disk once (T42-8); deleting a home never
//! deletes the disk — the sweep does, once unowned (T42-10).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rakazo_adapters::computers::SandboxError;
use rakazo_adapters::remote_disk::{DiskExportOptions, RemoteDiskMount, RemoteDiskProvider};
use rakazo_adapters::types::AbortSignal;

use super::local::LocalHomeStore;
use super::paths::is_contained;
use super::policy::{
    CACHE_DIRECTORY_SIGNATURE, MAX_CACHE_DIRECTORY_TAG_BYTES, WORKSPACE_SAVE_LIMITS,
    is_inside_directory_set, should_skip_portable_workspace_file,
};
use super::remote_records::{RemoteDiskHomeRecord, RemoteDiskHomeRecords};
use super::{
    BoxFuture, ExportOptions, HomeError, HomeStore, HomeStoreDescription, PortableFile, Staging,
    new_revision,
};

/// Orphaned disks older than this are swept (24 h).
pub const STALE_REMOTE_DISK_MS: i64 = 24 * 60 * 60_000;
/// Stale mount tokens are retried only past 5 minutes.
pub const STALE_MOUNT_TOKEN_GRACE_MS: i64 = 5 * 60_000;
const HYDRATE_DISK_RESERVE_BYTES: i64 = 256 * 1024 * 1024;
const FREE_DISK_CHECK_BYTES: u64 = 16 * 1024 * 1024;
const FILE_DISK_OVERHEAD_BYTES: u64 = 4096;
const UPLOAD_CONCURRENCY: usize = 8;

fn background_signal() -> AbortSignal {
    AbortSignal::new()
}

fn missing_file(path: &str) -> HomeError {
    HomeError::Message(format!("ENOENT: no such file: {path}"))
}

fn is_missing_file(error: &SandboxError) -> bool {
    matches!(error, SandboxError::FileNotFound) || error.to_string().starts_with("ENOENT:")
}

fn contracts_entry(
    entry: rakazo_adapters::computers::ComputerFileEntry,
) -> rakazo_contracts::computers::ComputerFileEntry {
    rakazo_contracts::computers::ComputerFileEntry {
        path: entry.path,
        kind: if entry.kind == "dir" {
            rakazo_contracts::computers::ComputerFileKind::Dir
        } else {
            rakazo_contracts::computers::ComputerFileKind::File
        },
        size: entry.size as f64,
    }
}

fn sandbox_to_home(error: SandboxError) -> HomeError {
    match error {
        SandboxError::FileTooLarge { max_bytes } => HomeError::FileTooLarge(max_bytes),
        SandboxError::FileNotFound => HomeError::Message("ENOENT: no such file".to_owned()),
        SandboxError::WorkspacePath => HomeError::Escapes,
        other => HomeError::Message(other.to_string()),
    }
}

/// Free bytes beyond the hydrate reserve (TS
/// `availableDiskBytes`); `None` where unknown (treated as
/// unlimited, as TS's infinity there).
fn available_disk_bytes(directory: &Path) -> Option<i64> {
    let c_path = std::ffi::CString::new(directory.as_os_str().as_encoded_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    let free = (stat.f_bavail as i64).saturating_mul(stat.f_bsize as i64);
    Some(free.saturating_sub(HYDRATE_DISK_RESERVE_BYTES))
}

/// Collects a staged tree's files (TS `collectStagedFilePaths`):
/// policy-skipped and symlinked entries are left out.
fn collect_staged_file_paths(root: &Path, current: &Path) -> Result<Vec<StagedRef>, HomeError> {
    let mut out = Vec::new();
    collect_into(root, current, &mut out)?;
    Ok(out)
}

struct StagedRef {
    rel: String,
    full: PathBuf,
    executable: bool,
}

fn collect_into(root: &Path, current: &Path, out: &mut Vec<StagedRef>) -> Result<(), HomeError> {
    let entries = match std::fs::read_dir(current) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut names: Vec<_> = entries.collect::<Result<_, _>>()?;
    names.sort_by_key(|e| e.file_name());
    for entry in names {
        let full = entry.path();
        let rel = full
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if rel.is_empty() {
            continue;
        }
        let metadata = std::fs::symlink_metadata(&full)?;
        let is_dir = metadata.is_dir();
        if should_skip_portable_workspace_file(&rel, is_dir) {
            continue;
        }
        if metadata.file_type().is_symlink() {
            continue;
        }
        if is_dir {
            collect_into(root, &full, out)?;
        } else if metadata.is_file() {
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            out.push(StagedRef {
                rel,
                full,
                executable,
            });
        }
    }
    Ok(())
}

/// The remote-disk home store (TS `RemoteDiskAgentHomeStore`).
/// The migration source, when set, is the store this deployment
/// would have used without remote disks (local or object).
pub struct RemoteDiskHomeStore {
    local: LocalHomeStore,
    provider: Arc<dyn RemoteDiskProvider>,
    records: Arc<dyn RemoteDiskHomeRecords>,
    migration_source: Option<Arc<dyn HomeStore>>,
    description_id: &'static str,
}

impl RemoteDiskHomeStore {
    pub fn new(
        local: LocalHomeStore,
        provider: Arc<dyn RemoteDiskProvider>,
        records: Arc<dyn RemoteDiskHomeRecords>,
        migration_source: Option<Arc<dyn HomeStore>>,
    ) -> Self {
        let description_id: &'static str =
            Box::leak(format!("remote-disk:{}", provider.provider_id()).into_boxed_str());
        Self {
            local,
            provider,
            records,
            migration_source,
            description_id,
        }
    }

    pub fn describe(&self) -> HomeStoreDescription {
        HomeStoreDescription {
            id: self.description_id,
            contract_version: "1",
            adapter_version: "0.1.0",
            revisions: false,
        }
    }

    pub fn disk_provider(&self) -> &Arc<dyn RemoteDiskProvider> {
        &self.provider
    }

    pub fn local(&self) -> &LocalHomeStore {
        &self.local
    }

    /// The computer's disk record for this provider (TS
    /// `loadDisk`).
    pub async fn load_disk(
        &self,
        home_key: &str,
    ) -> Result<Option<RemoteDiskHomeRecord>, HomeError> {
        let record = self.records.load(home_key).await?;
        Ok(record.filter(|r| r.provider == self.provider.provider_id()))
    }

    /// Ensures a disk exists for the home, migrating an
    /// existing saved home into a fresh disk once (T42-7/T42-8).
    pub async fn ensure_disk(&self, home_key: &str) -> Result<String, HomeError> {
        if let Some(record) = self.load_disk(home_key).await? {
            return Ok(record.disk_id);
        }
        let signal = background_signal();
        let disk_id = self
            .provider
            .create_disk(home_key, &signal)
            .await
            .map_err(sandbox_to_home)?;
        if let Some(source) = &self.migration_source
            && let Err(error) = self
                .hydrate_from_migration(home_key, &disk_id, source)
                .await
        {
            let signal = background_signal();
            let _ = self.provider.delete_disk(&disk_id, &signal).await;
            return Err(error);
        }
        // Never delete the created disk when attach itself
        // fails: the write may have committed, and the sweep
        // cleans up genuinely unattached orphans later.
        let attached = self
            .records
            .attach(home_key, self.provider.provider_id(), &disk_id)
            .await?;
        if attached {
            return Ok(disk_id);
        }
        let signal = background_signal();
        let _ = self.provider.delete_disk(&disk_id, &signal).await;
        match self.load_disk(home_key).await? {
            Some(winner) => Ok(winner.disk_id),
            None => Err(HomeError::Message(
                "Computer does not exist to attach remote disk".to_owned(),
            )),
        }
    }

    async fn hydrate_from_migration(
        &self,
        home_key: &str,
        disk_id: &str,
        source: &Arc<dyn HomeStore>,
    ) -> Result<(), HomeError> {
        let files = source
            .export(home_key, "", ExportOptions::default())
            .await?;
        let signal = background_signal();
        for chunk in files.chunks(UPLOAD_CONCURRENCY) {
            for file in chunk {
                let portable = PortableFile {
                    path: file.path.clone(),
                    content: file.content.clone(),
                    executable: file.executable,
                };
                let provider_file = rakazo_adapters::computers::PortableFile {
                    path: portable.path.clone(),
                    content: portable.content.clone(),
                    executable: portable.executable,
                };
                self.provider
                    .write_file(disk_id, &provider_file, &signal)
                    .await
                    .map_err(sandbox_to_home)?;
            }
        }
        Ok(())
    }

    /// Mints a fresh per-session mount credential after
    /// revoking any prior session's token (T42-6).
    pub async fn issue_mount(
        &self,
        home_key: &str,
        disk_id: &str,
        session_id: &str,
        signal: &AbortSignal,
    ) -> Result<RemoteDiskMount, SandboxError> {
        if let Some(current) = self
            .load_disk(home_key)
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?
            && let Some(token_id) = current.mount_token_id.clone()
        {
            {
                // Fail closed when revoking the prior token fails.
                self.provider
                    .revoke_mount(&current.disk_id, &token_id, signal)
                    .await?;
                self.records
                    .clear_mount_token(home_key, &token_id)
                    .await
                    .map_err(|e| SandboxError::Other(e.to_string()))?;
            }
        }
        let mount = self
            .provider
            .issue_mount(disk_id, session_id, signal)
            .await?;
        let recorded = match self
            .records
            .set_mount_token(home_key, disk_id, None, Some(&mount.token_id))
            .await
        {
            Ok(recorded) => recorded,
            Err(error) => {
                let cleanup = background_signal();
                let _ = self
                    .provider
                    .revoke_mount(disk_id, &mount.token_id, &cleanup)
                    .await;
                return Err(SandboxError::Other(error.to_string()));
            }
        };
        if !recorded {
            let cleanup = background_signal();
            let _ = self
                .provider
                .revoke_mount(disk_id, &mount.token_id, &cleanup)
                .await;
            return Err(SandboxError::Other(
                "Computer remote disk mount state changed concurrently".to_owned(),
            ));
        }
        Ok(mount)
    }

    /// Revokes the computer's active mount token (or the given
    /// one) and clears its record.
    pub async fn revoke_active_mount_token(
        &self,
        home_key: &str,
        signal: &AbortSignal,
        token_id_override: Option<&str>,
    ) -> Result<(), SandboxError> {
        let Some(record) = self
            .load_disk(home_key)
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?
        else {
            return Ok(());
        };
        let Some(token_id) = token_id_override.or(record.mount_token_id.as_deref()) else {
            return Ok(());
        };
        self.provider
            .revoke_mount(&record.disk_id, token_id, signal)
            .await?;
        self.records
            .clear_mount_token(home_key, token_id)
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        Ok(())
    }

    /// Reads a stopped computer's file straight from its disk
    /// (TS `readStoppedFile`): `None` without a disk record or
    /// for a missing file.
    pub async fn read_stopped_file(
        &self,
        home_key: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, HomeError> {
        let Some(record) = self.load_disk(home_key).await? else {
            return Ok(None);
        };
        let signal = background_signal();
        match self
            .provider
            .read_file(&record.disk_id, path, Some(max_bytes), &signal)
            .await
        {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if matches!(error, SandboxError::FileTooLarge { .. }) => {
                Err(sandbox_to_home(error))
            }
            Err(error) if is_missing_file(&error) => Ok(None),
            Err(error) => Err(sandbox_to_home(error)),
        }
    }

    /// Lists a stopped computer's folder from its disk.
    pub async fn list_stopped_files(
        &self,
        home_key: &str,
        dir: &str,
    ) -> Result<Option<Vec<rakazo_contracts::computers::ComputerFileEntry>>, HomeError> {
        let Some(record) = self.load_disk(home_key).await? else {
            return Ok(None);
        };
        let signal = background_signal();
        let entries = self
            .provider
            .list_files(&record.disk_id, dir, &signal)
            .await
            .map_err(sandbox_to_home)?;
        Ok(Some(entries.into_iter().map(contracts_entry).collect()))
    }

    /// Evicts this host's local cache while a disk is attached
    /// (TS `evictLocalCache`): safe before retention commits.
    pub async fn evict_local_cache(&self, home_key: &str) -> Result<(), HomeError> {
        let _lock = self.local.write_lock(home_key).await;
        if self.load_disk(home_key).await?.is_none() {
            return Ok(());
        }
        self.local.remove_copy_sync(home_key)
    }

    /// Records that the local cache matches `revision` (TS
    /// `markHostCacheRevision`).
    pub async fn mark_host_cache_revision(
        &self,
        home_key: &str,
        revision: &str,
    ) -> Result<(), HomeError> {
        let _lock = self.local.write_lock(home_key).await;
        self.local
            .write_revision_sync(home_key, Some(revision.to_owned()))?;
        Ok(())
    }

    /// Retries stale mount tokens, then deletes unowned
    /// disks past the grace age (T42-10). Answers the count
    /// of disks deleted.
    pub async fn sweep(&self, now_ms: i64) -> Result<usize, HomeError> {
        let stale = self
            .records
            .stale_mount_tokens(
                self.provider.provider_id(),
                now_ms - STALE_MOUNT_TOKEN_GRACE_MS,
            )
            .await?;
        for (home_key, _disk_id, token_id) in &stale {
            let signal = background_signal();
            let _ = self
                .revoke_active_mount_token(home_key, &signal, Some(token_id))
                .await;
        }
        let signal = background_signal();
        let owned = self
            .provider
            .list_owned_disk_ids(&signal)
            .await
            .map_err(sandbox_to_home)?;
        let candidates: Vec<String> = owned
            .iter()
            .filter(|disk| match disk.created_at_ms {
                Some(created) => now_ms - created >= STALE_REMOTE_DISK_MS,
                None => false,
            })
            .map(|disk| disk.disk_id.clone())
            .collect();
        if candidates.is_empty() {
            return Ok(0);
        }
        let still_owned = self.records.owned_disk_ids(&candidates).await?;
        let mut removed = 0;
        for disk_id in &candidates {
            if still_owned.contains(disk_id) {
                continue;
            }
            let signal = background_signal();
            self.provider
                .delete_disk(disk_id, &signal)
                .await
                .map_err(sandbox_to_home)?;
            removed += 1;
        }
        Ok(removed)
    }
}

impl HomeStore for RemoteDiskHomeStore {
    fn path_for(&self, home_key: &str) -> Result<PathBuf, HomeError> {
        self.local.path_for(home_key)
    }

    fn create_staging<'a>(&'a self) -> BoxFuture<'a, Result<Staging, HomeError>> {
        self.local.create_staging()
    }

    fn commit<'a>(
        &'a self,
        home_key: &'a str,
        staged: Staging,
    ) -> BoxFuture<'a, Result<String, HomeError>> {
        Box::pin(async move {
            let _lock = self.local.write_lock(home_key).await;
            let src = staged.path().to_path_buf();
            let disk_id = self.ensure_disk(home_key).await?;
            let entries = collect_staged_file_paths(&src, &src)?;
            let desired: HashSet<String> = entries.iter().map(|e| e.rel.clone()).collect();
            let signal = background_signal();
            // Bounded uploads: stop starting new files after the
            // first failure, but let started ones land (TS
            // `mapConcurrent` with per-file catch).
            let mut first_error: Option<HomeError> = None;
            for chunk in entries.chunks(UPLOAD_CONCURRENCY) {
                if first_error.is_some() {
                    break;
                }
                let mut handles = Vec::new();
                for entry in chunk {
                    let provider = self.provider.clone();
                    let signal = signal.clone();
                    let disk_id = disk_id.clone();
                    let rel = entry.rel.clone();
                    let full = entry.full.clone();
                    let executable = entry.executable;
                    handles.push(tokio::spawn(async move {
                        let content = tokio::fs::read(&full).await.map_err(HomeError::from)?;
                        let file = rakazo_adapters::computers::PortableFile {
                            path: rel,
                            content,
                            executable,
                        };
                        provider
                            .write_file(&disk_id, &file, &signal)
                            .await
                            .map_err(sandbox_to_home)
                    }));
                }
                for handle in handles {
                    match handle.await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                        }
                        Err(join_error) => {
                            if first_error.is_none() {
                                first_error = Some(HomeError::Message(join_error.to_string()));
                            }
                        }
                    }
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }

            let existing = self
                .provider
                .list_all_file_paths(&disk_id, "", &signal)
                .await
                .map_err(sandbox_to_home)?;
            let mut desired_dirs: HashSet<String> = HashSet::new();
            for key in &desired {
                let mut slash = key.find('/');
                while let Some(at) = slash {
                    if at == 0 {
                        break;
                    }
                    desired_dirs.insert(key[..at].to_owned());
                    slash = key[at + 1..].find('/').map(|next| at + 1 + next);
                }
            }
            let mut cache_dirs: HashSet<String> = HashSet::new();
            for key in &existing {
                let Some(dir) = key.strip_suffix("/CACHEDIR.TAG") else {
                    continue;
                };
                let dir = dir.to_owned();
                if desired_dirs.contains(&dir) && !desired.contains(key) {
                    continue;
                }
                match self
                    .provider
                    .read_file(&disk_id, key, Some(MAX_CACHE_DIRECTORY_TAG_BYTES), &signal)
                    .await
                {
                    Ok(bytes) => {
                        if String::from_utf8_lossy(&bytes).starts_with(CACHE_DIRECTORY_SIGNATURE) {
                            cache_dirs.insert(dir);
                        }
                    }
                    Err(error)
                        if matches!(error, SandboxError::FileTooLarge { .. })
                            || is_missing_file(&error) => {}
                    Err(error) => return Err(sandbox_to_home(error)),
                }
            }
            let stale: Vec<String> = existing
                .iter()
                .filter(|key| {
                    !desired.contains(*key)
                        && !should_skip_portable_workspace_file(key, false)
                        && !is_inside_directory_set(key, &cache_dirs)
                })
                .cloned()
                .collect();
            if !stale.is_empty() {
                self.provider
                    .delete_files(&disk_id, &stale, &signal)
                    .await
                    .map_err(sandbox_to_home)?;
            }

            let revision = new_revision();
            // Only a commit from this host's own cache writes
            // the local marker (TS compares resolved paths).
            let local_home = self.local.path_for(home_key)?;
            if src == local_home {
                self.local
                    .write_revision_sync(home_key, Some(revision.clone()))?;
            }
            Ok(revision)
        })
    }

    fn revise<'a>(&'a self, _home_key: &'a str) -> BoxFuture<'a, Result<String, HomeError>> {
        Box::pin(async move { Ok(new_revision()) })
    }

    fn export<'a>(
        &'a self,
        home_key: &'a str,
        directory: &'a str,
        opts: ExportOptions<'a>,
    ) -> BoxFuture<'a, Result<Vec<PortableFile>, HomeError>> {
        Box::pin(async move {
            if let Some(record) = self.load_disk(home_key).await? {
                let signal = background_signal();
                let outcome = self
                    .provider
                    .export_files(
                        &record.disk_id,
                        &DiskExportOptions {
                            directory: directory.to_owned(),
                            skip_hidden: opts.skip_hidden,
                            max_file_bytes: opts.max_file_bytes,
                        },
                        &signal,
                    )
                    .await
                    .map_err(sandbox_to_home)?;
                if let Some(callback) = opts.on_oversized {
                    for size in &outcome.oversized {
                        callback(*size);
                    }
                }
                return Ok(outcome
                    .files
                    .into_iter()
                    .map(|f| PortableFile {
                        path: f.path,
                        content: f.content,
                        executable: f.executable,
                    })
                    .collect());
            }
            match &self.migration_source {
                Some(source) => source.export(home_key, directory, opts).await,
                None => Ok(Vec::new()),
            }
        })
    }

    fn read_file<'a>(
        &'a self,
        home_key: &'a str,
        path: &'a str,
        max_bytes: Option<u64>,
    ) -> BoxFuture<'a, Result<Vec<u8>, HomeError>> {
        Box::pin(async move {
            if let Some(record) = self.load_disk(home_key).await? {
                let signal = background_signal();
                return self
                    .provider
                    .read_file(&record.disk_id, path, max_bytes, &signal)
                    .await
                    .map_err(|error| match error {
                        SandboxError::FileNotFound => missing_file(path),
                        other => sandbox_to_home(other),
                    });
            }
            match &self.migration_source {
                Some(source) => source.read_file(home_key, path, max_bytes).await,
                None => Err(missing_file(path)),
            }
        })
    }

    fn write_file<'a>(
        &'a self,
        home_key: &'a str,
        path: &'a str,
        content: &'a [u8],
    ) -> BoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async move {
            let _lock = self.local.write_lock(home_key).await;
            let disk_id = self.ensure_disk(home_key).await?;
            let signal = background_signal();
            let file = rakazo_adapters::computers::PortableFile {
                path: path.to_owned(),
                content: content.to_vec(),
                executable: false,
            };
            self.provider
                .write_file(&disk_id, &file, &signal)
                .await
                .map_err(sandbox_to_home)
        })
    }

    fn list<'a>(
        &'a self,
        home_key: &'a str,
        dir: &'a str,
    ) -> BoxFuture<'a, Result<Vec<rakazo_contracts::computers::ComputerFileEntry>, HomeError>> {
        Box::pin(async move {
            if let Some(record) = self.load_disk(home_key).await? {
                let signal = background_signal();
                let entries = self
                    .provider
                    .list_files(&record.disk_id, dir, &signal)
                    .await
                    .map_err(sandbox_to_home)?;
                return Ok(entries.into_iter().map(contracts_entry).collect());
            }
            match &self.migration_source {
                Some(source) => source.list(home_key, dir).await,
                None => Ok(Vec::new()),
            }
        })
    }

    fn remove_folders<'a>(
        &'a self,
        home_key: &'a str,
        parent: &'a str,
        names: &'a [String],
    ) -> BoxFuture<'a, Result<bool, HomeError>> {
        Box::pin(async move {
            let _lock = self.local.write_lock(home_key).await;
            let Some(record) = self.load_disk_for_remove(home_key).await? else {
                return match &self.migration_source {
                    Some(source) => source.remove_folders(home_key, parent, names).await,
                    None => Ok(false),
                };
            };
            let signal = background_signal();
            let mut keys: Vec<String> = Vec::new();
            for name in names {
                let joined = if parent.is_empty() {
                    name.clone()
                } else {
                    format!("{parent}/{name}")
                };
                let normalized =
                    rakazo_adapters::sandbox::workspace_shell::normalize_workspace_path(&joined)
                        .map_err(|_| HomeError::Escapes)?;
                if normalized.is_empty() {
                    continue;
                }
                let found = self
                    .provider
                    .list_all_file_paths(&record.disk_id, &normalized, &signal)
                    .await
                    .map_err(sandbox_to_home)?;
                keys.extend(found);
            }
            if keys.is_empty() {
                return Ok(false);
            }
            self.provider
                .delete_files(&record.disk_id, &keys, &signal)
                .await
                .map_err(sandbox_to_home)?;
            Ok(true)
        })
    }

    fn remove<'a>(&'a self, home_key: &'a str) -> BoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async move {
            if let Some(source) = &self.migration_source {
                source.remove(home_key).await?;
            }
            self.local.remove(home_key).await
        })
    }

    fn hydrate<'a>(
        &'a self,
        home_key: &'a str,
        keep_live: bool,
    ) -> BoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async move {
            let _lock = self.local.write_lock(home_key).await;
            let has_cache = self.local.has_cache(home_key)?;
            if keep_live && has_cache {
                return Ok(());
            }
            let Some(record) = self.load_disk(home_key).await? else {
                if let Some(source) = &self.migration_source {
                    return source.hydrate(home_key, keep_live).await;
                }
                return Ok(());
            };
            if has_cache
                && let Some(revision) = &record.home_revision
                && revision != "empty"
                && self.local.local_revision(home_key)? == Some(revision.clone())
            {
                self.local.touch_revision(home_key);
                return Ok(());
            }
            let limits = WORKSPACE_SAVE_LIMITS;
            let signal = background_signal();
            let outcome = self
                .provider
                .export_files(&record.disk_id, &DiskExportOptions::default(), &signal)
                .await
                .map_err(sandbox_to_home)?;
            let staging = self.local.create_staging().await?;
            {
                let staging_path = staging.path().to_path_buf();
                let mut total_bytes: u64 = 0;
                let mut disk_bytes: i64 = 0;
                let mut total_files: u64 = 0;
                let mut unchecked: u64 = 0;
                let mut available = available_disk_bytes(&staging_path).unwrap_or(i64::MAX);
                for file in &outcome.files {
                    total_files += 1;
                    if total_files > limits.max_files {
                        return Err(HomeError::TooLargeFiles);
                    }
                    total_bytes += file.content.len() as u64;
                    let file_disk = file.content.len() as u64 + FILE_DISK_OVERHEAD_BYTES;
                    disk_bytes += file_disk as i64;
                    unchecked += file_disk;
                    if total_bytes > limits.max_bytes || disk_bytes > available {
                        return Err(HomeError::TooLargeBytes);
                    }
                    if unchecked >= FREE_DISK_CHECK_BYTES {
                        unchecked = 0;
                        available = available_disk_bytes(&staging_path).unwrap_or(i64::MAX);
                        if available < 0 {
                            return Err(HomeError::TooLargeBytes);
                        }
                    }
                    let target = staging_path.join(&file.path);
                    if !is_contained(&staging_path, &target) || target == staging_path {
                        continue;
                    }
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&target, &file.content)?;
                    #[cfg(unix)]
                    if file.executable {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            &target,
                            std::fs::Permissions::from_mode(0o755),
                        );
                    }
                }
            }
            let marker = self
                .local
                .local_revision(home_key)?
                .unwrap_or_else(|| "empty".to_owned());
            let staging_path = staging.path().to_path_buf();
            self.local
                .replace_home(home_key, &staging_path, &marker)
                .await?;
            drop(staging);
            if let Some(revision) = &record.home_revision
                && revision != "empty"
            {
                self.local
                    .write_revision_sync(home_key, Some(revision.clone()))?;
            }
            Ok(())
        })
    }

    fn versions(&self) -> Option<&dyn super::HomeVersions> {
        None
    }

    fn is_local(&self) -> bool {
        false
    }

    fn save_limits(&self) -> rakazo_adapters::computers::WorkspaceExportLimits {
        let limits = self.local.save_limits();
        rakazo_adapters::computers::WorkspaceExportLimits {
            max_bytes: limits.max_bytes,
            max_files: limits.max_files,
        }
    }
}

impl RemoteDiskHomeStore {
    async fn load_disk_for_remove(
        &self,
        home_key: &str,
    ) -> Result<Option<RemoteDiskHomeRecord>, HomeError> {
        self.load_disk(home_key).await
    }
}

impl From<SandboxError> for HomeError {
    fn from(error: SandboxError) -> Self {
        sandbox_to_home(error)
    }
}
