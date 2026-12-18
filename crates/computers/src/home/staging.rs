//! Private staging directories (TS `createStagingDirectory`):
//! a directory on the data volume, touched every 30 s
//! while in use so the stale sweep can tell a live save
//! from a killed process's leftovers.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use tokio::task::{AbortHandle, JoinHandle};

use super::HomeError;
use super::random_hex;

pub const STAGING_PREFIX: &str = "rakazo-workspace-";
/// Staging directories in use are touched this often, so
/// other processes can tell them apart.
pub const STAGING_HEARTBEAT_MS: u64 = 30_000;
/// A staging directory untouched this long belongs to a
/// process that died.
pub const STALE_STAGING_MS: u64 = 5 * 60_000;

/// A private directory under the store's `staging/`
/// folder. Dropping it stops the heartbeat and removes
/// the tree; `into_path` hands the folder over instead
/// (a commit on the same volume moves it into place).
pub struct Staging {
    path: Option<PathBuf>,
    heartbeat: Option<AbortHandle>,
}

impl Staging {
    pub fn path(&self) -> &Path {
        self.path.as_deref().expect("staging path taken only on consume")
    }

    /// Stops the heartbeat and removes the tree.
    pub async fn remove(mut self) {
        self.stop_heartbeat();
        if let Some(path) = self.path.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(path);
            })
            .await;
        }
    }

    /// Hands the folder to the caller: the heartbeat
    /// stops and dropping no longer removes anything.
    pub fn into_path(mut self) -> PathBuf {
        self.stop_heartbeat();
        self.path.take().expect("staging path present until consumed")
    }

    fn stop_heartbeat(&mut self) {
        if let Some(handle) = self.heartbeat.take() {
            handle.abort();
        }
    }

}

impl Drop for Staging {
    fn drop(&mut self) {
        self.stop_heartbeat();
        if let Some(path) = self.path.take() {
            // Best-effort synchronous removal: a leaked
            // staging tree is the sweep's to collect.
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// A private directory under `parent` that stays fresh
/// until removed (TS `createStagingDirectory`).
pub async fn create_staging_directory(parent: &Path) -> Result<Staging, HomeError> {
    create_parent(parent)?;
    for _ in 0..32 {
        let candidate = parent.join(format!("{STAGING_PREFIX}{}", random_hex(8)));
        match std::fs::create_dir(&candidate) {
            Ok(()) => {
                return Ok(Staging {
                    heartbeat: Some(keep_fresh(candidate.clone())),
                    path: Some(candidate),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(HomeError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique staging directory",
    )))
}

fn create_parent(parent: &Path) -> Result<(), HomeError> {
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            parent,
            std::fs::Permissions::from_mode(0o700),
        );
    }
    Ok(())
}

/// Touches `directory` every heartbeat interval until the
/// returned handle aborts (TS `keepFresh`).
pub(crate) fn keep_fresh(directory: PathBuf) -> AbortHandle {
    let handle: JoinHandle<()> = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(STAGING_HEARTBEAT_MS));
        loop {
            ticker.tick().await;
            touch(&directory);
        }
    });
    handle.abort_handle()
}

fn touch(directory: &Path) {
    if let Ok(file) = std::fs::File::open(directory) {
        let now = SystemTime::now();
        let times = std::fs::FileTimes::new()
            .set_accessed(now)
            .set_modified(now);
        let _ = file.set_times(times);
    }
}

pub(crate) fn is_staging_name(name: &str) -> bool {
    name.starts_with(STAGING_PREFIX)
}

/// When this process started, for the temp-dir sweep
/// bound (TS `performance.timeOrigin`).
pub(crate) fn process_start_ms() -> u128 {
    static START: OnceLock<SystemTime> = OnceLock::new();
    let start = START.get_or_init(SystemTime::now);
    millis_since_epoch(*start)
}

pub(crate) fn millis_since_epoch(time: SystemTime) -> u128 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Entries under `parent` matching `matches` whose mtime
/// is before `before_ms` (TS `staleEntries`).
pub(crate) fn stale_entries(
    parent: &Path,
    matches: &dyn Fn(&str) -> bool,
    before_ms: u128,
) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut doomed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !matches(&name) {
            continue;
        }
        let Ok(info) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !info.file_type().is_dir() {
            continue;
        }
        let modified = info.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if millis_since_epoch(modified) < before_ms {
            doomed.push(entry.path());
        }
    }
    doomed
}
