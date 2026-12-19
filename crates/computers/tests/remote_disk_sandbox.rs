//! TOOL-42 acceptance for the provider wrapper: a scripted
//! inner provider answers mount probes by script content, a
//! fake disk provider keeps files in memory, and fake records
//! hold the disk/token state. Named cases mirror the TS
//! `remote-disk-sandbox.test.ts` behaviors: fresh mount,
//! preflight fallback only where allowed, workspace-files
//! skip, already-mounted reuse, stop remount on refusal,
//! forced destroy still destroying after a failed unmount.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use rakazo_adapters::computers::*;
use rakazo_adapters::remote_disk::{
    DiskExportOptions, DiskExportOutcome, OwnedDisk, RemoteDiskMount, RemoteDiskProvider,
};
use rakazo_adapters::types::{AbortSignal, AdapterContext, BoxFuture};

use rakazo_computers::home::local::LocalHomeStore;
use rakazo_computers::home::remote::RemoteDiskHomeStore;
use rakazo_computers::home::remote_records::{RemoteDiskHomeRecord, RemoteDiskHomeRecords};
use rakazo_computers::home::{BoxFuture as HomeBoxFuture, HomeError};
use rakazo_computers::remote_disk_sandbox::RemoteDiskSandbox;

fn temp_root(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "rakazo-remote-disk-sandbox-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[derive(Default)]
struct FakeProvider {
    disks: StdMutex<HashMap<String, HashMap<String, Vec<u8>>>>,
    created: StdMutex<Vec<String>>,
    issued: StdMutex<Vec<String>>,
    revoked: StdMutex<Vec<(String, String)>>,
    deleted: StdMutex<Vec<String>>,
    next_token: StdMutex<u32>,
}

impl FakeProvider {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn seed(&self, disk_id: &str, path: &str, content: &[u8]) {
        self.disks
            .lock()
            .unwrap()
            .entry(disk_id.to_owned())
            .or_default()
            .insert(path.to_owned(), content.to_vec());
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
            let disk_id = format!("disk-{}", self.created.lock().unwrap().len() + 1);
            self.created.lock().unwrap().push(disk_id.clone());
            self.disks
                .lock()
                .unwrap()
                .insert(disk_id.clone(), HashMap::new());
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
            let mut n = self.next_token.lock().unwrap();
            *n += 1;
            let token_id = format!("tok-{n}");
            self.issued.lock().unwrap().push(token_id.clone());
            Ok(RemoteDiskMount {
                disk_id: disk_id.to_owned(),
                token_id,
                env_token: "mount-token".to_owned(),
                mount_script: "mount archil_bin\" mount now".to_owned(),
                unmount_script: "unmount \"$target\"".to_owned(),
            })
        })
    }

    fn preflight_script(&self) -> &str {
        "preflight /dev/fuse check"
    }

    fn check_mounted_script(&self) -> &str {
        "check awk -v p= probe"
    }

    fn unmount_script(&self) -> &str {
        "unmount \"$target\""
    }

    fn revoke_mount<'a>(
        &'a self,
        disk_id: &'a str,
        token_id: &'a str,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            self.revoked
                .lock()
                .unwrap()
                .push((disk_id.to_owned(), token_id.to_owned()));
            Ok(())
        })
    }

    fn delete_disk<'a>(
        &'a self,
        disk_id: &'a str,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            self.deleted.lock().unwrap().push(disk_id.to_owned());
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
            let mut dirs: HashSet<String> = HashSet::new();
            for (path, content) in &files {
                if relative(path, &prefix).is_none() {
                    continue;
                }
                let rest = relative(path, &prefix).unwrap();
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
            out.sort_by(|a, b| a.path.cmp(&b.path));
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
                .disks
                .lock()
                .unwrap()
                .keys()
                .cloned()
                .map(|disk_id| OwnedDisk {
                    disk_id,
                    created_at_ms: Some(0),
                })
                .collect())
        })
    }
}

fn relative<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path.strip_prefix(prefix)
}

#[derive(Default)]
struct FakeRecords {
    rows: StdMutex<HashMap<String, RemoteDiskHomeRecord>>,
}

impl FakeRecords {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn seed_disk(&self, home_key: &str, disk_id: &str, token: Option<&str>) {
        self.rows.lock().unwrap().insert(
            home_key.to_owned(),
            RemoteDiskHomeRecord {
                provider: "fake".to_owned(),
                disk_id: disk_id.to_owned(),
                mount_token_id: token.map(str::to_owned),
                home_revision: None,
            },
        );
    }
}

impl RemoteDiskHomeRecords for FakeRecords {
    fn load<'a>(
        &'a self,
        home_key: &'a str,
    ) -> HomeBoxFuture<'a, Result<Option<RemoteDiskHomeRecord>, HomeError>> {
        Box::pin(async move { Ok(self.rows.lock().unwrap().get(home_key).cloned()) })
    }

    fn attach<'a>(
        &'a self,
        home_key: &'a str,
        provider: &'a str,
        disk_id: &'a str,
    ) -> HomeBoxFuture<'a, Result<bool, HomeError>> {
        Box::pin(async move {
            let mut rows = self.rows.lock().unwrap();
            if rows.contains_key(home_key) {
                return Ok(false);
            }
            rows.insert(
                home_key.to_owned(),
                RemoteDiskHomeRecord {
                    provider: provider.to_owned(),
                    disk_id: disk_id.to_owned(),
                    mount_token_id: None,
                    home_revision: None,
                },
            );
            Ok(true)
        })
    }

    fn set_mount_token<'a>(
        &'a self,
        home_key: &'a str,
        disk_id: &'a str,
        expected: Option<&'a str>,
        token_id: Option<&'a str>,
    ) -> HomeBoxFuture<'a, Result<bool, HomeError>> {
        Box::pin(async move {
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(home_key) else {
                return Ok(false);
            };
            if row.disk_id != disk_id || row.mount_token_id.as_deref() != expected {
                return Ok(false);
            }
            row.mount_token_id = token_id.map(str::to_owned);
            Ok(true)
        })
    }

    fn clear_mount_token<'a>(
        &'a self,
        home_key: &'a str,
        token_id: &'a str,
    ) -> HomeBoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async move {
            let mut rows = self.rows.lock().unwrap();
            if let Some(row) = rows.get_mut(home_key)
                && row.mount_token_id.as_deref() == Some(token_id)
            {
                row.mount_token_id = None;
            }
            Ok(())
        })
    }

    fn owned_disk_ids<'a>(
        &'a self,
        disk_ids: &'a [String],
    ) -> HomeBoxFuture<'a, Result<HashSet<String>, HomeError>> {
        Box::pin(async move {
            let rows = self.rows.lock().unwrap();
            Ok(disk_ids
                .iter()
                .filter(|id| rows.values().any(|r| &r.disk_id == *id))
                .cloned()
                .collect())
        })
    }

    fn stale_mount_tokens<'a>(
        &'a self,
        _provider: &'a str,
        _older_than_ms: i64,
    ) -> HomeBoxFuture<'a, Result<Vec<(String, String, String)>, HomeError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }
}

/// The scripted inner provider: answers `execute` by matching
/// markers in the joined argv, records lifecycle calls.
#[derive(Default)]
struct FakeSandbox {
    calls: StdMutex<Vec<String>>,
    executions: StdMutex<Vec<(String, HashMap<String, String>)>>,
    preflight_exit: StdMutex<i32>,
    check_exit: StdMutex<i32>,
    mount_exit: StdMutex<i32>,
    unmount_exit: StdMutex<i32>,
    has_files_exit: StdMutex<i32>,
    stop_error: StdMutex<Option<String>>,
    destroy_error: StdMutex<Option<String>>,
}

impl FakeSandbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            preflight_exit: StdMutex::new(0),
            check_exit: StdMutex::new(1),
            mount_exit: StdMutex::new(0),
            unmount_exit: StdMutex::new(0),
            has_files_exit: StdMutex::new(1),
            ..Default::default()
        })
    }
    fn count(&self, name: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == name)
            .count()
    }
    fn executions_with(&self, marker: &str) -> Vec<HashMap<String, String>> {
        self.executions
            .lock()
            .unwrap()
            .iter()
            .filter(|(joined, _)| joined.contains(marker))
            .map(|(_, env)| env.clone())
            .collect()
    }
}

fn events(exit: i32, stdout: &str, stderr: &str) -> Vec<ProcessEvent> {
    let mut out = Vec::new();
    if !stdout.is_empty() {
        out.push(ProcessEvent::Stdout {
            data: stdout.to_owned(),
        });
    }
    if !stderr.is_empty() {
        out.push(ProcessEvent::Stderr {
            data: stderr.to_owned(),
        });
    }
    out.push(ProcessEvent::Exit { code: exit });
    out
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for FakeSandbox {
    fn describe(&self) -> rakazo_adapters::types::AdapterDescriptor<SandboxCapabilities> {
        rakazo_adapters::types::AdapterDescriptor {
            id: "fake-sandbox".to_owned(),
            contract_version: "1".to_owned(),
            adapter_version: "0.1.0".to_owned(),
            capabilities: SandboxCapabilities {
                graphical: false,
                pty: false,
                snapshots: false,
                takeover: false,
                persistent_home: false,
                multi_screen: None,
            },
        }
    }

    async fn provision(
        &self,
        _request: ProvisionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        Err(SandboxError::Other("not used".to_owned()))
    }

    async fn prepare(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.calls.lock().unwrap().push("prepare".to_owned());
        Ok(())
    }

    async fn execute(
        &self,
        _computer: &ComputerRef,
        request: CommandRequest,
        _context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        let joined = request.argv.join("\n");
        self.executions
            .lock()
            .unwrap()
            .push((joined.clone(), request.env.clone()));
        if request.argv.get(3).map(String::as_str) == Some("pwd -P") {
            return Ok(events(0, "/home/user\n", ""));
        }
        if joined.contains("awk '{ sep") {
            return Ok(events(1, "", ""));
        }
        if joined.contains("archil_bin\" mount") {
            let exit = *self.mount_exit.lock().unwrap();
            return Ok(events(
                exit,
                "",
                if exit == 0 { "" } else { "mount failed" },
            ));
        }
        if joined.contains("unmount \"$target\"") {
            let exit = *self.unmount_exit.lock().unwrap();
            return Ok(events(
                exit,
                "",
                if exit == 0 { "" } else { "unmount failed" },
            ));
        }
        if joined.contains("/dev/fuse") {
            let exit = *self.preflight_exit.lock().unwrap();
            return Ok(events(
                exit,
                "",
                if exit == 0 { "" } else { "no /dev/fuse here" },
            ));
        }
        if joined.contains("awk -v p=") {
            let exit = *self.check_exit.lock().unwrap();
            return Ok(events(exit, "", ""));
        }
        if joined.contains("find \"$workspace\"") {
            let exit = *self.has_files_exit.lock().unwrap();
            return Ok(events(exit, "", ""));
        }
        Ok(events(0, "", ""))
    }

    async fn is_running(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        Some(Ok(true))
    }

    async fn connect_screen(
        &self,
        _computer: &ComputerRef,
        _request: ScreenRequest,
        _context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        Err(SandboxError::Other("not used".to_owned()))
    }

    async fn send_input(
        &self,
        _computer: &ComputerRef,
        _input: ComputerInput,
        _lease: &ControlLeaseRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        Err(SandboxError::Other("not used".to_owned()))
    }

    async fn observe(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        Err(SandboxError::Other("not used".to_owned()))
    }

    async fn act(
        &self,
        _computer: &ComputerRef,
        _request: ComputerActionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        Err(SandboxError::Other("not used".to_owned()))
    }

    async fn list_files(
        &self,
        _computer: &ComputerRef,
        _path: &str,
        _context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        Ok(Vec::new())
    }

    async fn read_stopped_file(
        &self,
        _computer: &ComputerRef,
        _path: &str,
        _context: &AdapterContext,
        _max_bytes: u64,
        _saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<u8>>, SandboxError>> {
        Some(Ok(Some(b"inner-bytes".to_vec())))
    }

    async fn read_file(
        &self,
        _computer: &ComputerRef,
        _path: &str,
        _context: &AdapterContext,
        _max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        Err(SandboxError::Other("not used".to_owned()))
    }

    async fn write_file(
        &self,
        _computer: &ComputerRef,
        _file: PortableFile,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        Err(SandboxError::Other("not used".to_owned()))
    }

    async fn export_workspace(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        Ok(Vec::new())
    }

    async fn import_workspace(
        &self,
        _computer: &ComputerRef,
        _files: Vec<PortableFile>,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        Err(SandboxError::Other("not used".to_owned()))
    }

    async fn snapshot(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        Err(SandboxError::Other("not used".to_owned()))
    }

    async fn stop(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.calls.lock().unwrap().push("stop".to_owned());
        match self.stop_error.lock().unwrap().clone() {
            Some(message) => Err(SandboxError::Other(message)),
            None => Ok(()),
        }
    }

    async fn destroy(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.calls.lock().unwrap().push("destroy".to_owned());
        match self.destroy_error.lock().unwrap().clone() {
            Some(message) => Err(SandboxError::Other(message)),
            None => Ok(()),
        }
    }
}

type Setup = (
    Arc<RemoteDiskHomeStore>,
    Arc<FakeProvider>,
    Arc<FakeRecords>,
    Arc<FakeSandbox>,
    RemoteDiskSandbox<FakeSandbox>,
);

fn setup() -> Setup {
    let provider = FakeProvider::new();
    let records = FakeRecords::new();
    let local = LocalHomeStore::new(temp_root("store"));
    let home = Arc::new(RemoteDiskHomeStore::new(
        local,
        provider.clone(),
        records.clone(),
        None,
    ));
    let sandbox = FakeSandbox::new();
    let wrapper: RemoteDiskSandbox<FakeSandbox> =
        RemoteDiskSandbox::new(sandbox.clone(), home.clone());
    (home, provider, records, sandbox, wrapper)
}

fn computer(fresh: Option<bool>) -> ComputerRef {
    ComputerRef {
        id: "comp-1".to_owned(),
        bot_id: "home_1".to_owned(),
        kind: "boat".to_owned(),
        provider_ref: "ref-1".to_owned(),
        fresh,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

fn context() -> AdapterContext {
    AdapterContext::new("op-1", "space_1", "user_1")
}

#[tokio::test]
async fn fresh_computer_mounts_and_prepares_twice() {
    let (_home, provider, records, sandbox, wrapper) = setup();
    wrapper
        .prepare(&computer(Some(true)), &context())
        .await
        .unwrap();
    assert_eq!(sandbox.count("prepare"), 2);
    assert_eq!(provider.created.lock().unwrap().len(), 1);
    let record = records
        .load("home_1")
        .await
        .unwrap()
        .expect("disk attached");
    assert_eq!(record.disk_id, "disk-1");
    assert_eq!(record.mount_token_id.as_deref(), Some("tok-1"));
    let mounts = sandbox.executions_with("archil_bin\" mount");
    assert_eq!(mounts.len(), 1);
    assert_eq!(
        mounts[0].get("ARCHIL_MOUNT_TOKEN").map(String::as_str),
        Some("mount-token")
    );
}

#[tokio::test]
async fn preflight_failure_falls_back_only_when_allowed() {
    let (_home, provider, _records, sandbox, wrapper) = setup();
    *sandbox.preflight_exit.lock().unwrap() = 1;
    // Fresh: falls back to the archive path, no disk created.
    wrapper
        .prepare(&computer(Some(true)), &context())
        .await
        .unwrap();
    assert_eq!(sandbox.count("prepare"), 1);
    assert!(provider.created.lock().unwrap().is_empty());

    // Resumed with an attached disk: the failure is an error.
    let (_home2, provider2, records2, sandbox2, wrapper2) = setup();
    *sandbox2.preflight_exit.lock().unwrap() = 1;
    *sandbox2.has_files_exit.lock().unwrap() = 1;
    records2.seed_disk("home_1", "disk-9", None);
    let error = wrapper2
        .prepare(&computer(None), &context())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no /dev/fuse here"), "{error}");
    assert!(provider2.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn prepare_skips_when_workspace_has_files() {
    let (_home, provider, _records, sandbox, wrapper) = setup();
    *sandbox.has_files_exit.lock().unwrap() = 0;
    wrapper.prepare(&computer(None), &context()).await.unwrap();
    assert_eq!(sandbox.count("prepare"), 1);
    assert!(provider.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn prepare_reuses_tracked_mount() {
    let (_home, _provider, records, sandbox, wrapper) = setup();
    records.seed_disk("home_1", "disk-1", Some("tok-1"));
    *sandbox.check_exit.lock().unwrap() = 0;
    wrapper.prepare(&computer(None), &context()).await.unwrap();
    assert_eq!(sandbox.count("prepare"), 1);
    assert!(sandbox.executions_with("archil_bin\" mount").is_empty());
}

#[tokio::test]
async fn stop_unmounts_then_revokes() {
    let (_home, provider, records, sandbox, wrapper) = setup();
    records.seed_disk("home_1", "disk-1", Some("tok-1"));
    *sandbox.check_exit.lock().unwrap() = 0;
    wrapper
        .stop(&computer(None), &context(), false)
        .await
        .unwrap();
    assert_eq!(sandbox.count("stop"), 1);
    assert_eq!(sandbox.executions_with("unmount \"$target\"").len(), 1);
    assert_eq!(
        provider.revoked.lock().unwrap().as_slice(),
        [("disk-1".to_owned(), "tok-1".to_owned())]
    );
    let record = records.load("home_1").await.unwrap().unwrap();
    assert!(record.mount_token_id.is_none());
}

#[tokio::test]
async fn stop_refused_remounts() {
    let (_home, provider, records, sandbox, wrapper) = setup();
    records.seed_disk("home_1", "disk-1", Some("tok-1"));
    *sandbox.check_exit.lock().unwrap() = 0;
    *sandbox.stop_error.lock().unwrap() = Some("refused".to_owned());
    let error = wrapper
        .stop(&computer(None), &context(), false)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "refused");
    // Unmounted, then remounted with a fresh token.
    assert_eq!(sandbox.executions_with("unmount \"$target\"").len(), 1);
    assert_eq!(sandbox.executions_with("archil_bin\" mount").len(), 1);
    // The remount's issue_mount revoked the prior token first.
    assert_eq!(
        provider.revoked.lock().unwrap().as_slice(),
        [("disk-1".to_owned(), "tok-1".to_owned())]
    );
    let record = records.load("home_1").await.unwrap().unwrap();
    // The fake provider's first minted token is tok-1 again.
    assert_eq!(record.mount_token_id.as_deref(), Some("tok-1"));
}

#[tokio::test]
async fn forced_destroy_survives_failed_unmount() {
    let (_home, provider, records, sandbox, wrapper) = setup();
    records.seed_disk("home_1", "disk-1", Some("tok-1"));
    *sandbox.check_exit.lock().unwrap() = 0;
    *sandbox.unmount_exit.lock().unwrap() = 1;
    wrapper
        .destroy(&computer(None), &context(), true)
        .await
        .unwrap();
    assert_eq!(sandbox.count("destroy"), 1);
    assert_eq!(
        provider.revoked.lock().unwrap().as_slice(),
        [("disk-1".to_owned(), "tok-1".to_owned())]
    );
}

#[tokio::test]
async fn stopped_reads_prefer_the_disk() {
    let (_home, provider, records, _sandbox, wrapper) = setup();
    provider.seed("disk-1", "notes.txt", b"disk-bytes");
    records.seed_disk("home_1", "disk-1", None);
    let bytes = wrapper
        .read_stopped_file(&computer(None), "notes.txt", &context(), 1024, None)
        .await
        .expect("some")
        .unwrap()
        .expect("bytes");
    assert_eq!(bytes, b"disk-bytes");

    let (_h2, _p2, _r2, _s2, wrapper2) = setup();
    let inner = wrapper2
        .read_stopped_file(&computer(None), "notes.txt", &context(), 1024, None)
        .await
        .expect("some")
        .unwrap()
        .expect("bytes");
    assert_eq!(inner, b"inner-bytes");
}
