//! The base snapshot shared by all computers of one account (TS
//! `computer-base-snapshot.ts`): a snapshot name that changes with
//! the setup it captures, and one process's view of building it.
//! Until it is ready, computers install the desktop tools
//! themselves while one build runs in the background.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::computers::SandboxError;
use crate::types::AbortSignal;

use super::Clock;

/// Bounds a base snapshot build: a fresh machine, the desktop
/// install, and the save.
pub const BASE_SNAPSHOT_BUILD_TIMEOUT_MS: u64 = 30 * 60_000;
/// How long a process waits before building again after a failed
/// build.
const BASE_SNAPSHOT_RETRY_MS: i64 = 15 * 60_000;
/// How long a process waits to look again after a failed lookup or
/// while another process saves it.
const BASE_SNAPSHOT_LOOKUP_RETRY_MS: i64 = 60_000;

/// A snapshot name that changes with the setup it captures, so
/// older computers keep theirs: `rakazo-computer-` plus the first
/// 12 hex digits of the setup's SHA-256.
pub fn computer_snapshot_name(setup: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(setup.join("\0"));
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("rakazo-computer-{}", &hex[..12])
}

/// Where a provider's saved base snapshot stands; `Saving` means
/// another process is saving it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseSnapshotStatus {
    Ready,
    Saving,
    Absent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapshotState {
    Ready,
    Missing,
}

#[derive(Default)]
struct Inner {
    state: Option<SnapshotState>,
    building: bool,
    retry_at_ms: i64,
}

pub type BuildFuture = Pin<Box<dyn Future<Output = Result<(), SandboxError>> + Send>>;
pub type BuildFn = dyn Fn() -> BuildFuture + Send + Sync;

/// One process's view of the snapshot new computers start from.
pub struct BaseSnapshotCache {
    inner: Arc<Mutex<Inner>>,
    clock: Arc<dyn Clock>,
    provider: String,
    name: String,
    build: Arc<BuildFn>,
    warn_missing_once: bool,
}

impl BaseSnapshotCache {
    pub fn new(
        provider: &str,
        name: &str,
        build: Arc<BuildFn>,
        warn_missing_once: bool,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            clock,
            provider: provider.to_owned(),
            name: name.to_owned(),
            build,
            warn_missing_once,
        }
    }

    /// The snapshot name once it is ready; `lookup` errors when the
    /// status is unknown. A start never waits for a build.
    pub async fn current<Fut>(
        &self,
        signal: &AbortSignal,
        lookup: impl Fn() -> Fut,
    ) -> Result<Option<String>, SandboxError>
    where
        Fut: Future<Output = Result<BaseSnapshotStatus, SandboxError>>,
    {
        {
            let inner = self.inner.lock().unwrap();
            if inner.state == Some(SnapshotState::Ready) {
                return Ok(Some(self.name.clone()));
            }
            if inner.building || self.clock.now_ms() < inner.retry_at_ms {
                return Ok(None);
            }
        }
        let status = match lookup().await {
            Ok(status) => status,
            Err(error) => {
                // A cancelled boot says nothing about the snapshot.
                if signal.is_aborted() {
                    return Err(error);
                }
                self.inner.lock().unwrap().retry_at_ms =
                    self.clock.now_ms() + BASE_SNAPSHOT_LOOKUP_RETRY_MS;
                return Ok(None);
            }
        };
        match status {
            BaseSnapshotStatus::Ready => {
                self.inner.lock().unwrap().state = Some(SnapshotState::Ready);
                Ok(Some(self.name.clone()))
            }
            BaseSnapshotStatus::Saving => {
                self.inner.lock().unwrap().retry_at_ms =
                    self.clock.now_ms() + BASE_SNAPSHOT_LOOKUP_RETRY_MS;
                Ok(None)
            }
            BaseSnapshotStatus::Absent => {
                self.missing();
                Ok(None)
            }
        }
    }

    /// The snapshot was removed since this process saw it: rebuild
    /// it.
    pub fn lost(&self) {
        self.inner.lock().unwrap().state = None;
        self.missing();
    }

    fn missing(&self) {
        let should_warn = {
            let mut inner = self.inner.lock().unwrap();
            if inner.building {
                return;
            }
            let warn = !self.warn_missing_once || inner.state != Some(SnapshotState::Missing);
            inner.state = Some(SnapshotState::Missing);
            inner.building = true;
            warn
        };
        if should_warn {
            tracing::warn!(
                provider = self.provider.as_str(),
                outcome = "missing",
                name = self.name.as_str(),
                "sandbox.base_image"
            );
        }
        let inner = self.inner.clone();
        let clock = self.clock.clone();
        let build = self.build.clone();
        let provider = self.provider.clone();
        let name = self.name.clone();
        tokio::spawn(async move {
            let started = clock.monotonic_ms();
            let outcome = build().await;
            let mut guard = inner.lock().unwrap();
            guard.building = false;
            match outcome {
                Ok(()) => {
                    guard.state = Some(SnapshotState::Ready);
                    drop(guard);
                    tracing::info!(
                        provider = provider.as_str(),
                        outcome = "built",
                        name = name.as_str(),
                        duration_ms = clock.monotonic_ms().saturating_sub(started),
                        "sandbox.base_image"
                    );
                }
                Err(error) => {
                    guard.retry_at_ms = clock.now_ms() + BASE_SNAPSHOT_RETRY_MS;
                    drop(guard);
                    tracing::warn!(
                        provider = provider.as_str(),
                        outcome = "build_failed",
                        name = name.as_str(),
                        "sandbox.base_image: {error}"
                    );
                }
            }
        });
    }
}
