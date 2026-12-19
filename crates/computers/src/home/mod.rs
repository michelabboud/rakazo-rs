//! The stored-home contract (TOOL-40): one trait, the
//! local-disk store, and the path, policy, staging, and
//! walk pieces it is built from. TS `home.ts` splits the
//! same way across `home.ts` and `workspace-save-policy.ts`.

pub mod archive;
pub mod local;
pub mod object;
pub(crate) mod object_transfer;
pub mod paths;
pub mod remote;
pub mod remote_records;

pub use remote::RemoteDiskHomeStore;
pub mod policy;
pub mod records;
pub mod staging;
pub mod versions;
pub mod walk;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use rakazo_contracts::computers::ComputerFileEntry;

pub use local::LocalHomeStore;
pub use policy::{
    WorkspaceExportLimits, should_skip_portable_workspace_file, workspace_save_limits,
    workspace_save_limits_from_value,
};
pub use staging::Staging;

/// Boxed futures, as `rakazo-db` and `rakazo-adapters` do:
/// the workspace has no `async-trait` dependency.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a home contains when it is not stored locally
/// (TOOL-41 object storage, TOOL-42 remote disk). The
/// local store has no versions, exactly as TS reports.
pub trait HomeVersions: Send + Sync {}

/// Why a home operation failed. Messages match the
/// TypeScript errors where TS names them.
#[derive(Debug, thiserror::Error)]
pub enum HomeError {
    #[error("Invalid bot id")]
    InvalidKey,
    #[error("Path escapes the bot home")]
    Escapes,
    #[error("folder escapes the team home")]
    FolderEscapes,
    #[error("Path component is not a directory")]
    NotDirectory,
    #[error("Home entry is not a regular file")]
    NotRegularFile,
    #[error("Home entry is hidden")]
    HiddenEntry,
    #[error("file exceeds the {0}-byte read limit")]
    FileTooLarge(u64),
    #[error("{0}")]
    InvalidLimit(String),
    #[error("The computer's files are too large to save")]
    TooLargeBytes,
    #[error("The computer has too many files to save")]
    TooLargeFiles,
    /// A malformed home archive (TS `HomeArchiveError`); the
    /// message is TS's own.
    #[error("{0}")]
    Archive(String),
    /// The cached copy is older than the stored revision
    /// (TS `StaleHomeCacheError`).
    #[error("The cached home is older than its stored revision")]
    StaleCache,
    /// Another save landed first (TS `HomeSaveConflictError`).
    #[error("Agent home was saved elsewhere at the same time")]
    SaveConflict,
    /// A plain failure with TS's message (the lease checkpoint
    /// being lost among them).
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// One file of an exported home (TS `PortableFile`).
#[derive(Clone, Debug, PartialEq)]
pub struct PortableFile {
    pub path: String,
    pub content: Vec<u8>,
    pub executable: bool,
}

/// Export bounds (TS `HomeExportOptions`). The oversized
/// callback is borrowed for the export call's duration,
/// matching the futures the trait returns.
#[derive(Clone, Default)]
pub struct ExportOptions<'cb> {
    pub skip_hidden: bool,
    pub max_file_bytes: Option<u64>,
    pub on_oversized: Option<&'cb (dyn Fn(u64) + Send + Sync)>,
}

/// The store's self-description (TS `describe()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeStoreDescription {
    pub id: &'static str,
    pub contract_version: &'static str,
    pub adapter_version: &'static str,
    pub revisions: bool,
}

/// The stored-home contract. The caller names a home key
/// read from a `computers` row, never from a request.
pub trait HomeStore: Send + Sync {
    fn path_for(&self, home_key: &str) -> Result<PathBuf, HomeError>;

    /// A new directory on the data volume, touched while
    /// in use and removed when the `Staging` drops.
    fn create_staging<'a>(&'a self) -> BoxFuture<'a, Result<Staging, HomeError>>;

    /// Saves a staged tree as the home; answers the new
    /// revision text.
    fn commit<'a>(
        &'a self,
        home_key: &'a str,
        staged: Staging,
    ) -> BoxFuture<'a, Result<String, HomeError>>;

    /// Records a fresh revision without changing files.
    fn revise<'a>(&'a self, home_key: &'a str) -> BoxFuture<'a, Result<String, HomeError>>;

    /// The files below `directory`, in name order.
    fn export<'a>(
        &'a self,
        home_key: &'a str,
        directory: &'a str,
        opts: ExportOptions<'a>,
    ) -> BoxFuture<'a, Result<Vec<PortableFile>, HomeError>>;

    fn read_file<'a>(
        &'a self,
        home_key: &'a str,
        path: &'a str,
        max_bytes: Option<u64>,
    ) -> BoxFuture<'a, Result<Vec<u8>, HomeError>>;

    fn write_file<'a>(
        &'a self,
        home_key: &'a str,
        path: &'a str,
        content: &'a [u8],
    ) -> BoxFuture<'a, Result<(), HomeError>>;

    fn list<'a>(
        &'a self,
        home_key: &'a str,
        dir: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ComputerFileEntry>, HomeError>>;

    /// Deletes folders directly under `parent`; answers
    /// whether any were there.
    fn remove_folders<'a>(
        &'a self,
        home_key: &'a str,
        parent: &'a str,
        names: &'a [String],
    ) -> BoxFuture<'a, Result<bool, HomeError>>;

    /// Deletes this host's copy of the home, an
    /// interrupted save's previous copy, and its markers.
    fn remove<'a>(&'a self, home_key: &'a str) -> BoxFuture<'a, Result<(), HomeError>>;

    /// Brings the home onto this host. Local homes are
    /// already here.
    fn hydrate<'a>(
        &'a self,
        _home_key: &'a str,
        _keep_live: bool,
    ) -> BoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async { Ok(()) })
    }

    fn versions(&self) -> Option<&dyn HomeVersions> {
        None
    }

    /// Whether this store keeps homes on the local disk
    /// (TS `instanceof LocalAgentHomeStore`).
    fn is_local(&self) -> bool {
        false
    }

    /// The save limits this store copies under (TS
    /// `saveLimits`); the shared defaults unless set.
    fn save_limits(&self) -> rakazo_adapters::computers::WorkspaceExportLimits {
        let limits = self::policy::WORKSPACE_SAVE_LIMITS;
        rakazo_adapters::computers::WorkspaceExportLimits {
            max_bytes: limits.max_bytes,
            max_files: limits.max_files,
        }
    }
}

/// A fresh revision text (TS `newRevision`): `rev-<millis>-<8 hex>`.
pub fn new_revision() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("rev-{millis}-{}", random_hex(4))
}

/// Random lowercase hex of `bytes` bytes.
pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("system random source unavailable");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Deletes the home of a deleted computer from this host
/// (TS `removeAgentHome` for the local store): the
/// previous copy first, then the home, then both markers.
pub fn remove_agent_home_at(root: &std::path::Path, home_key: &str) -> Result<(), HomeError> {
    LocalHomeStore::remove_home_at(root, home_key)
}

/// Where homes live: `HOME_STORAGE=local` keeps them
/// under the data folder even when object storage is
/// configured for files; `object` (the default) stores
/// them in object storage when it is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HomeStorageMode {
    Local,
    Object,
}

/// TS `homeStorageMode`: another value is an error at
/// start.
pub fn home_storage_mode(
    env: &rakazo_adapters::object_storage::EnvMap,
) -> Result<HomeStorageMode, HomeError> {
    let mode = env
        .get("HOME_STORAGE")
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "object".to_owned());
    match mode.as_str() {
        "local" => Ok(HomeStorageMode::Local),
        "object" => Ok(HomeStorageMode::Object),
        _ => Err(HomeError::Message(
            "HOME_STORAGE must be \"local\" or \"object\"".into(),
        )),
    }
}

/// The home store for this deployment (TS
/// `createAgentHomeStore`): object storage when
/// `HOME_STORAGE` is not `local` and storage is
/// configured, otherwise homes stay on local disk under
/// the data folder; then the remote-disk wrap when
/// `REMOTE_DISK_PROVIDER=archil` (TOOL-42), with the store
/// just built as its migration source.
pub fn create_home_store(
    root: PathBuf,
    pool: sqlx::PgPool,
    ring: Option<std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    env: &rakazo_adapters::object_storage::EnvMap,
) -> Result<std::sync::Arc<dyn HomeStore>, HomeError> {
    Ok(create_home_store_with_remote(root, pool, ring, env)?.0)
}

/// [`create_home_store`] plus the remote-disk store itself
/// when wrapped, for the provider wiring that mounts disks
/// (TS `deps.home instanceof RemoteDiskAgentHomeStore`).
/// One home store plus its remote-disk wrap, when configured.
pub type HomeStoreWithRemote = (
    std::sync::Arc<dyn HomeStore>,
    Option<std::sync::Arc<remote::RemoteDiskHomeStore>>,
);

pub fn create_home_store_with_remote(
    root: PathBuf,
    pool: sqlx::PgPool,
    ring: Option<std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    env: &rakazo_adapters::object_storage::EnvMap,
) -> Result<HomeStoreWithRemote, HomeError> {
    let local_only = home_storage_mode(env)? == HomeStorageMode::Local;
    let storage = if local_only {
        None
    } else {
        rakazo_adapters::object_storage::create_object_storage(env)
            .map_err(|error| HomeError::Message(error.0))?
    };
    let base: std::sync::Arc<dyn HomeStore> = if let Some(storage) = storage {
        let Some(ring) = ring else {
            return Err(HomeError::Message(
                "Storing homes in object storage needs content encryption keys".into(),
            ));
        };
        let local = LocalHomeStore::from_env(root.clone())?;
        let records = records::PgHomeRecords::new(pool.clone(), ring);
        std::sync::Arc::new(object::ObjectHomeStore::new(
            local,
            storage,
            records,
            archive::DEFAULT_HOME_ARCHIVE_LIMITS,
        ))
    } else {
        std::sync::Arc::new(LocalHomeStore::from_env(root.clone())?)
    };
    if local_only {
        return Ok((base, None));
    }
    let provider = rakazo_adapters::remote_disk::archil::remote_disk_provider_from_env(env)
        .map_err(|error| HomeError::Message(error.to_string()))?;
    let Some(provider) = provider else {
        return Ok((base, None));
    };
    let local = LocalHomeStore::from_env(root)?;
    let remote = std::sync::Arc::new(remote::RemoteDiskHomeStore::new(
        local,
        provider,
        std::sync::Arc::new(remote_records::PgRemoteDiskRecords::new(pool)),
        Some(base),
    ));
    Ok((remote.clone(), Some(remote)))
}

/// Deletes folders under `parent` in a stored home
/// (TS `removeAgentHomeFolders` for the local store).
pub fn remove_agent_home_folders_at(
    root: &std::path::Path,
    home_key: &str,
    parent: &str,
    names: &[String],
) -> Result<bool, HomeError> {
    let store = LocalHomeStore::new(root.to_path_buf());
    store.remove_folders_sync(home_key, parent, names)
}
