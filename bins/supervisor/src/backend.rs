//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/routes.ts
//! (the computer lifecycle the HTTP handlers drive)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/identity.ts
//! (managed-container identity checks)
//!
//! The computer operations behind one trait. The Docker
//! backend (docker.rs) talks to the daemon via bollard; the fake backend
//! keeps computers in memory and runs exec commands on the host, which is
//! the dev/test twin the assignment calls for (TS tests use a fake sandbox
//! provider the same way). Screen/observe/browser/file operations from
//! routes.ts stay deferred behind 501 stubs in routes.rs.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::spec::ComputerSpecConfig;

/// Boxed future for dyn trait-object methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Who a request acts for (TS `identityHeaders` in routes.ts).
#[derive(Clone, Debug, Default)]
pub struct ComputerIdentity {
    pub bot_id: Option<String>,
    pub space_id: Option<String>,
    pub screen_id: Option<String>,
    pub screen_lease_id: Option<String>,
}

/// TS `POST /computers` body plus resolved locale.
#[derive(Clone, Debug)]
pub struct CreateComputerRequest {
    pub bot_id: String,
    pub home_path: String,
    pub space_id: String,
    pub timezone: Option<String>,
    pub language: Option<String>,
}

/// One managed computer (TS Docker container labels + State.Running).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerRecord {
    pub id: String,
    pub bot_id: String,
    pub space_id: String,
    pub image: String,
    pub running: bool,
}

/// TS `POST /computers` reply: `{id, image, resumed}` (+ `started` on resume).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateComputerOutcome {
    pub id: String,
    pub image: String,
    pub resumed: bool,
    pub started: Option<bool>,
}

/// One command to run on a computer (TS `POST /computers/:id/exec` body).
#[derive(Clone, Debug)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    pub timeout_ms: Option<u64>,
}

/// Captured command result (TS `runContainerCommand`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecOutcome {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// Backend failures the routes map to TS-shaped HTTP errors.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum BackendError {
    #[error("computer not found")]
    NotFound,
    #[error("computer identity mismatch")]
    IdentityMismatch,
    #[error("missing computer identity")]
    MissingIdentity,
    #[error("computer is not running")]
    NotRunning,
    #[error("{0}")]
    Other(String),
}

impl BackendError {
    /// The `stderr` text the exec route returns (with code 1) for a failed
    /// managed-container lookup, mirroring routes.ts.
    pub fn message(&self) -> String {
        self.to_string()
    }
}

/// Computer operations the supervisor HTTP surface needs. Every
/// reference parameter shares the returned future's lifetime `'a`.
pub trait ComputerBackend: Send + Sync {
    fn create<'a>(
        &'a self,
        spec: &'a ComputerSpecConfig,
        request: CreateComputerRequest,
    ) -> BoxFuture<'a, Result<CreateComputerOutcome, BackendError>>;
    fn get<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<ComputerRecord, BackendError>>;
    fn list<'a>(&'a self, identity: &'a ComputerIdentity) -> BoxFuture<'a, Vec<ComputerRecord>>;
    fn count_for_space<'a>(&'a self, space_id: &'a str) -> BoxFuture<'a, usize>;
    fn stop<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>>;
    fn delete<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>>;
    fn exec<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutcome, BackendError>>;
}

/// Shared identity gate (TS `managedContainer` in identity.ts): the bot and
/// space headers must be present and match the computer's labels.
fn check_identity(
    record_bot: &str,
    record_space: &str,
    identity: &ComputerIdentity,
) -> Result<(), BackendError> {
    let (Some(bot_id), Some(space_id)) = (&identity.bot_id, &identity.space_id) else {
        return Err(BackendError::MissingIdentity);
    };
    if bot_id != record_bot || space_id != record_space {
        return Err(BackendError::IdentityMismatch);
    }
    Ok(())
}

struct FakeComputer {
    record: ComputerRecord,
}

/// In-memory backend for tests and Docker-less development.
#[derive(Default)]
pub struct FakeBackend {
    computers: Mutex<HashMap<String, FakeComputer>>,
    next_id: AtomicU64,
}

impl FakeBackend {
    pub fn new() -> Self {
        Self::default()
    }

    fn find_by_bot(&self, bot_id: &str) -> Option<ComputerRecord> {
        self.computers
            .lock()
            .unwrap()
            .values()
            .find(|c| c.record.bot_id == bot_id)
            .map(|c| c.record.clone())
    }
}

impl ComputerBackend for FakeBackend {
    fn create<'a>(
        &'a self,
        spec: &'a ComputerSpecConfig,
        request: CreateComputerRequest,
    ) -> BoxFuture<'a, Result<CreateComputerOutcome, BackendError>> {
        Box::pin(async move {
            if let Some(existing) = self.find_by_bot(&request.bot_id) {
                // Resume semantics (routes.ts): same bot + space reuses the
                // computer and starts it when stopped.
                let mut map = self.computers.lock().unwrap();
                let entry = map.get_mut(&existing.id).expect("found above");
                let started = !entry.record.running;
                entry.record.running = true;
                return Ok(CreateComputerOutcome {
                    id: existing.id.clone(),
                    image: spec.image.clone(),
                    resumed: true,
                    started: Some(started),
                });
            }
            let n = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("fake-{n:04}");
            let record = ComputerRecord {
                id: id.clone(),
                bot_id: request.bot_id,
                space_id: request.space_id,
                image: spec.image.clone(),
                running: true,
            };
            self.computers
                .lock()
                .unwrap()
                .insert(id.clone(), FakeComputer { record });
            Ok(CreateComputerOutcome {
                id,
                image: spec.image.clone(),
                resumed: false,
                started: None,
            })
        })
    }

    fn get<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<ComputerRecord, BackendError>> {
        Box::pin(async move {
            let map = self.computers.lock().unwrap();
            let entry = map.get(id).ok_or(BackendError::NotFound)?;
            check_identity(&entry.record.bot_id, &entry.record.space_id, identity)?;
            Ok(entry.record.clone())
        })
    }

    fn list<'a>(&'a self, identity: &'a ComputerIdentity) -> BoxFuture<'a, Vec<ComputerRecord>> {
        Box::pin(async move {
            let map = self.computers.lock().unwrap();
            let mut records: Vec<ComputerRecord> = map
                .values()
                .filter(|c| {
                    identity
                        .bot_id
                        .as_ref()
                        .is_none_or(|b| *b == c.record.bot_id)
                        && identity
                            .space_id
                            .as_ref()
                            .is_none_or(|s| *s == c.record.space_id)
                })
                .map(|c| c.record.clone())
                .collect();
            records.sort_by(|a, b| a.id.cmp(&b.id));
            records
        })
    }

    fn count_for_space<'a>(&'a self, space_id: &'a str) -> BoxFuture<'a, usize> {
        Box::pin(async move {
            self.computers
                .lock()
                .unwrap()
                .values()
                .filter(|c| c.record.space_id == space_id)
                .count()
        })
    }

    fn stop<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let mut map = self.computers.lock().unwrap();
            let entry = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&entry.record.bot_id, &entry.record.space_id, identity)?;
            entry.record.running = false;
            Ok(())
        })
    }

    fn delete<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let mut map = self.computers.lock().unwrap();
            let entry = map.get(id).ok_or(BackendError::NotFound)?;
            check_identity(&entry.record.bot_id, &entry.record.space_id, identity)?;
            map.remove(id);
            Ok(())
        })
    }

    fn exec<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutcome, BackendError>> {
        Box::pin(async move {
            {
                let map = self.computers.lock().unwrap();
                let entry = map.get(id).ok_or(BackendError::NotFound)?;
                check_identity(&entry.record.bot_id, &entry.record.space_id, identity)?;
                if !entry.record.running {
                    return Err(BackendError::NotRunning);
                }
            }
            // The fake runs the command on the supervisor host so local dev
            // and tests exercise real argv/cwd/env/timeout handling.
            let argv = if request.argv.is_empty() {
                vec!["/bin/echo".to_string(), "ready".to_string()]
            } else {
                request.argv.clone()
            };
            let (program, args) = argv.split_first().expect("non-empty argv");
            let mut command = tokio::process::Command::new(program);
            command.args(args);
            if let Some(cwd) = &request.cwd {
                command.current_dir(cwd);
            }
            for (key, value) in &request.env {
                command.env(key, value);
            }
            command.stdin(std::process::Stdio::null());
            let timeout = Duration::from_millis(request.timeout_ms.unwrap_or(300_000));
            match tokio::time::timeout(timeout, command.output()).await {
                Ok(Ok(output)) => Ok(ExecOutcome {
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                    code: output.status.code().unwrap_or(1),
                }),
                Ok(Err(e)) => Ok(ExecOutcome {
                    stdout: String::new(),
                    stderr: e.to_string(),
                    code: 1,
                }),
                Err(_) => Ok(ExecOutcome {
                    stdout: String::new(),
                    stderr: "command timed out".to_string(),
                    code: 1,
                }),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(bot: &str, space: &str) -> ComputerIdentity {
        ComputerIdentity {
            bot_id: Some(bot.to_string()),
            space_id: Some(space.to_string()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn fake_lifecycle_and_identity() {
        let backend = FakeBackend::new();
        let spec = ComputerSpecConfig::from_env(&|_| None, &[]).unwrap();
        let created = backend
            .create(
                &spec,
                CreateComputerRequest {
                    bot_id: "bot-1".into(),
                    home_path: "/data/homes/bot-1".into(),
                    space_id: "space-1".into(),
                    timezone: None,
                    language: None,
                },
            )
            .await
            .unwrap();
        assert!(!created.resumed);
        let id = created.id.clone();

        // Second create for the same bot resumes.
        let resumed = backend
            .create(
                &spec,
                CreateComputerRequest {
                    bot_id: "bot-1".into(),
                    home_path: "/data/homes/bot-1".into(),
                    space_id: "space-1".into(),
                    timezone: None,
                    language: None,
                },
            )
            .await
            .unwrap();
        assert!(resumed.resumed);
        assert_eq!(resumed.id, id);

        // Wrong space is an identity mismatch.
        assert_eq!(
            backend.get(&id, &identity("bot-1", "other")).await,
            Err(BackendError::IdentityMismatch)
        );
        // Missing headers are a missing identity.
        assert_eq!(
            backend.get(&id, &ComputerIdentity::default()).await,
            Err(BackendError::MissingIdentity)
        );

        backend
            .stop(&id, &identity("bot-1", "space-1"))
            .await
            .unwrap();
        assert!(
            !backend
                .get(&id, &identity("bot-1", "space-1"))
                .await
                .unwrap()
                .running
        );

        backend
            .delete(&id, &identity("bot-1", "space-1"))
            .await
            .unwrap();
        assert_eq!(
            backend.get(&id, &identity("bot-1", "space-1")).await,
            Err(BackendError::NotFound)
        );
    }
}
