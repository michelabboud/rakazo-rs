//! Current-release symlink store over the deploy directory.
//!
//! Layout under `RAKAZO_DEPLOY_DIR`:
//!
//! ```text
//! .env                 image-tag pins (authoritative, TS-compatible)
//! releases/<tag>/      one directory per deployed release tag
//! current -> releases/<tag>
//! ```
//!
//! The `.env` pins remain the source of truth for what Compose runs (exactly
//! as the TS updater writes them); the `current` symlink mirrors the pin so
//! operators and tests can observe the live release without parsing `.env`.
//! Flips are atomic: a temporary symlink is created beside `current` and
//! renamed over it, so readers never observe a missing link.
//!
//! Operator note: in a git-checkout deployment, `current` and `releases/`
//! are untracked paths — add both to `.gitignore` there, or the fork-build
//! dirty-checkout guard will refuse later builds.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::compose::is_valid_image_tag;
use crate::errors::UpdaterError;

pub struct ReleaseStore {
    deploy_dir: PathBuf,
}

static FLIP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl ReleaseStore {
    pub fn new(deploy_dir: PathBuf) -> Self {
        ReleaseStore { deploy_dir }
    }

    pub fn current_link(&self) -> PathBuf {
        self.deploy_dir.join("current")
    }

    pub fn releases_dir(&self) -> PathBuf {
        self.deploy_dir.join("releases")
    }

    pub fn release_dir(&self, tag: &str) -> PathBuf {
        self.releases_dir().join(tag)
    }

    /// The tag `current` points at, when the link exists and names a
    /// `releases/<tag>` directory.
    pub fn current_tag(&self) -> Option<String> {
        let target = std::fs::read_link(self.current_link()).ok()?;
        let name = target.file_name()?.to_string_lossy().into_owned();
        if is_valid_image_tag(&name) {
            Some(name)
        } else {
            None
        }
    }

    /// Creates `releases/<tag>` if needed and atomically points `current`
    /// at it.
    pub fn point_current(&self, tag: &str) -> Result<(), UpdaterError> {
        if !is_valid_image_tag(tag) {
            return Err(UpdaterError::refused(format!(
                "Refusing an unusable release tag: {tag}"
            )));
        }
        let release_dir = self.release_dir(tag);
        std::fs::create_dir_all(&release_dir).map_err(|error| {
            UpdaterError::internal(format!(
                "Could not create the release directory {}: {error}",
                release_dir.display()
            ))
        })?;
        self.flip_link(tag)
    }

    #[cfg(unix)]
    fn flip_link(&self, tag: &str) -> Result<(), UpdaterError> {
        let target = Path::new("releases").join(tag);
        let counter = FLIP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let temporary = self.deploy_dir.join(format!(
            "current.rakazo-update-{}-{counter}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&temporary);
        std::os::unix::fs::symlink(&target, &temporary).map_err(|error| {
            UpdaterError::internal(format!(
                "Could not stage the release symlink {}: {error}",
                temporary.display()
            ))
        })?;
        // rename(2) replaces the destination symlink atomically.
        match std::fs::rename(&temporary, self.current_link()) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                Err(UpdaterError::internal(format!(
                    "Could not flip the release symlink to {tag}: {error}"
                )))
            }
        }
    }

    #[cfg(not(unix))]
    fn flip_link(&self, _tag: &str) -> Result<(), UpdaterError> {
        Err(UpdaterError::internal(
            "The current-release symlink requires a Unix filesystem.",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn symlink_swaps_between_releases() {
        let dir = TempDir::new("symlink");
        let store = ReleaseStore::new(dir.path().to_path_buf());
        assert_eq!(store.current_tag(), None);

        store.point_current("v1.0.0").unwrap();
        assert_eq!(store.current_tag().as_deref(), Some("v1.0.0"));
        assert!(store.release_dir("v1.0.0").is_dir());
        assert!(store.current_link().is_symlink());

        store.point_current("sha-abc123").unwrap();
        assert_eq!(store.current_tag().as_deref(), Some("sha-abc123"));

        store.point_current("v1.0.0").unwrap();
        assert_eq!(store.current_tag().as_deref(), Some("v1.0.0"));
    }

    #[test]
    fn unsafe_tags_cannot_escape_the_releases_dir() {
        let dir = TempDir::new("symlink-bad");
        let store = ReleaseStore::new(dir.path().to_path_buf());
        for bad in ["../etc", "a/b", "", "-leading-dash"] {
            assert!(store.point_current(bad).is_err(), "{bad}");
        }
        assert_eq!(store.current_tag(), None);
    }
}
