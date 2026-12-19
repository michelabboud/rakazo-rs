//! TOOL-49 hosted desktop base over an in-memory machine that
//! behaves like the TypeScript test support: an absolute end
//! time, pause at the end, files in a map. The five acceptance
//! cases from the plan, plus the archive script round-trip
//! ported from `remote-desktop-archive.test.ts`.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;

use rakazo_adapters::computers::{
    CommandRequest, ComputerRef, ComputerSize, ProcessEvent, ProvisionRequest, SandboxError,
    SandboxProvider,
};
use rakazo_adapters::sandbox::OnUnsafeStop;
use rakazo_adapters::sandbox::remote_archive::{
    archive_remote_workspace_command_in, read_workspace_archive,
};
use rakazo_adapters::sandbox::remote_desktop::{
    CommandResult, CreateOptions, REMOTE_WORKSPACE, RemoteDesktop, RemoteDesktopConfig,
    RemoteDesktopSandbox, RemoteDesktopSdk, RunOptions,
};
use rakazo_adapters::types::{AbortSignal, AdapterContext};

const NOT_RUNNING: &str = "sandbox probably not running anymore";

#[derive(Default)]
struct MachineState {
    files: Mutex<HashMap<String, (Vec<u8>, u32)>>,
    dirs: Mutex<HashSet<String>>,
    paused: Mutex<bool>,
    gone: Mutex<bool>,
    commands: Mutex<Vec<String>>,
    set_timeouts: Mutex<Vec<u64>>,
    fail_second_part: Mutex<bool>,
    unsafe_after_abort: Mutex<bool>,
}

impl MachineState {
    fn check_running(&self) -> Result<(), SandboxError> {
        if *self.gone.lock().unwrap() {
            return Err(SandboxError::ComputerNotFound);
        }
        if *self.paused.lock().unwrap() {
            return Err(SandboxError::Other(NOT_RUNNING.to_owned()));
        }
        Ok(())
    }
}

struct FakeMachine {
    id: String,
    state: Arc<MachineState>,
}

fn quoted_paths(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = command;
    while let Some(start) = rest.find('\'') {
        let after = &rest[start + 1..];
        match after.find('\'') {
            Some(end) => {
                out.push(after[..end].to_owned());
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    out
}

fn tar_entry(name: &str, content: &[u8], mode: u32) -> Vec<u8> {
    let mut block = vec![0u8; 512];
    block[..name.len()].copy_from_slice(name.as_bytes());
    let mode_text = format!("{mode:07o}\0");
    block[100..100 + mode_text.len()].copy_from_slice(mode_text.as_bytes());
    let size_text = format!("{:011o}\0", content.len());
    block[124..124 + size_text.len()].copy_from_slice(size_text.as_bytes());
    let mtime_text = format!("{:011o}\0", 1_700_000_000u64);
    block[136..136 + mtime_text.len()].copy_from_slice(mtime_text.as_bytes());
    block[156] = b'0';
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    for byte in &mut block[148..156] {
        *byte = b' ';
    }
    let sum: u32 = block.iter().map(|byte| u32::from(*byte)).sum();
    let sum_text = format!("{sum:06o}\0 ");
    block[148..148 + sum_text.len()].copy_from_slice(sum_text.as_bytes());
    let mut out = block;
    out.extend_from_slice(content);
    let padding = (512 - (content.len() % 512)) % 512;
    out.extend(std::iter::repeat_n(0, padding));
    out
}

fn workspace_tar(state: &MachineState) -> Vec<u8> {
    let files = state.files.lock().unwrap();
    let mut names: Vec<&String> = files
        .keys()
        .filter(|path| path.starts_with(&format!("{REMOTE_WORKSPACE}/")))
        .collect();
    names.sort();
    let mut tar = Vec::new();
    for name in names {
        let (content, mode) = &files[name];
        let relative = name.strip_prefix(&format!("{REMOTE_WORKSPACE}/")).unwrap();
        tar.extend(tar_entry(relative, content, *mode));
    }
    tar.extend(std::iter::repeat_n(0, 1024));
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(1));
    encoder.write_all(&tar).unwrap();
    encoder.finish().unwrap()
}

#[async_trait::async_trait]
impl RemoteDesktop for FakeMachine {
    fn id(&self) -> &str {
        &self.id
    }

    async fn set_timeout(&self, timeout_ms: u64) -> Result<(), SandboxError> {
        self.state.check_running()?;
        self.state.set_timeouts.lock().unwrap().push(timeout_ms);
        Ok(())
    }

    fn host(&self, port: i64) -> String {
        format!("{}-{}.example.invalid", self.id, port)
    }

    async fn run(
        &self,
        command: &str,
        options: &RunOptions,
    ) -> Result<CommandResult, SandboxError> {
        self.state.check_running()?;
        self.state.commands.lock().unwrap().push(command.to_owned());
        if command.contains("hang") && *self.state.unsafe_after_abort.lock().unwrap() {
            if let Some(signal) = &options.signal {
                while !signal.is_aborted() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            return Err(SandboxError::UnsafeStop(
                "command could not be stopped".to_owned(),
            ));
        }
        if command.contains("tar --create") {
            let archive = command
                .split("archive=")
                .nth(1)
                .map(|rest| {
                    rest.chars()
                        .take_while(|ch| ch.is_ascii_alphanumeric() || "/._-".contains(*ch))
                        .collect::<String>()
                })
                .unwrap_or_default();
            let gz = workspace_tar(&self.state);
            let split = *self.state.fail_second_part.lock().unwrap();
            let parts: Vec<&[u8]> = if split && gz.len() > 2 {
                vec![&gz[..gz.len() / 2], &gz[gz.len() / 2..]]
            } else {
                vec![&gz]
            };
            let count = parts.len();
            let mut files = self.state.files.lock().unwrap();
            for (index, part) in parts.iter().enumerate() {
                files.insert(format!("{archive}.part.{index:04}"), (part.to_vec(), 0o600));
            }
            return Ok(CommandResult {
                exit_code: 0,
                stdout: format!("{count}\n"),
                stderr: String::new(),
                error: None,
            });
        }
        if command.contains("rm -f") {
            let mut files = self.state.files.lock().unwrap();
            for path in quoted_paths(command) {
                if let Some(prefix) = path.strip_suffix(".*") {
                    let prefix = prefix.to_owned();
                    files.retain(|key, _| !key.starts_with(&prefix));
                } else {
                    files.remove(&path);
                }
            }
            if command.contains("workspace-export-") {
                let keys: Vec<String> = files
                    .keys()
                    .filter(|key| key.contains("workspace-export-"))
                    .cloned()
                    .collect();
                for key in keys {
                    files.remove(&key);
                }
            }
        }
        if command.contains("chmod 700") {
            let mut files = self.state.files.lock().unwrap();
            for path in quoted_paths(command) {
                if let Some(entry) = files.get_mut(&path) {
                    entry.1 = 0o700;
                }
            }
        }
        Ok(CommandResult {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            error: None,
        })
    }

    async fn make_dir(&self, path: &str) -> Result<bool, SandboxError> {
        self.state.check_running()?;
        self.state.dirs.lock().unwrap().insert(path.to_owned());
        Ok(true)
    }

    async fn list(
        &self,
        path: &str,
        _signal: Option<&AbortSignal>,
    ) -> Result<Vec<rakazo_adapters::sandbox::remote_desktop::RemoteEntry>, SandboxError> {
        self.state.check_running()?;
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let mut entries = Vec::new();
        let files = self.state.files.lock().unwrap();
        for (key, (content, mode)) in files.iter() {
            if let Some(rest) = key.strip_prefix(&prefix)
                && !rest.contains('/')
            {
                entries.push(rakazo_adapters::sandbox::remote_desktop::RemoteEntry {
                    name: rest.to_owned(),
                    entry_type: Some("file".to_owned()),
                    size: content.len() as u64,
                    mode: *mode,
                });
            }
        }
        for dir in self.state.dirs.lock().unwrap().iter() {
            if let Some(rest) = dir.strip_prefix(&prefix)
                && !rest.contains('/')
                && !rest.is_empty()
            {
                entries.push(rakazo_adapters::sandbox::remote_desktop::RemoteEntry {
                    name: rest.to_owned(),
                    entry_type: Some("dir".to_owned()),
                    size: 0,
                    mode: 0o755,
                });
            }
        }
        Ok(entries)
    }

    async fn info(
        &self,
        path: &str,
        _signal: Option<&AbortSignal>,
    ) -> Result<rakazo_adapters::sandbox::remote_desktop::RemoteEntry, SandboxError> {
        self.state.check_running()?;
        let files = self.state.files.lock().unwrap();
        match files.get(path) {
            Some((content, mode)) => Ok(rakazo_adapters::sandbox::remote_desktop::RemoteEntry {
                name: path.rsplit('/').next().unwrap_or(path).to_owned(),
                entry_type: Some("file".to_owned()),
                size: content.len() as u64,
                mode: *mode,
            }),
            None => Err(SandboxError::FileNotFound),
        }
    }

    async fn read(
        &self,
        path: &str,
        _signal: Option<&AbortSignal>,
    ) -> Result<Vec<u8>, SandboxError> {
        self.state.check_running()?;
        if path.ends_with(".part.0001") && *self.state.fail_second_part.lock().unwrap() {
            return Err(SandboxError::Other("read failed".to_owned()));
        }
        let files = self.state.files.lock().unwrap();
        files
            .get(path)
            .map(|(content, _)| content.clone())
            .ok_or(SandboxError::FileNotFound)
    }

    async fn write(
        &self,
        files: Vec<(String, Vec<u8>)>,
        _signal: Option<&AbortSignal>,
    ) -> Result<(), SandboxError> {
        self.state.check_running()?;
        let mut map = self.state.files.lock().unwrap();
        for (path, content) in files {
            let mode = map.get(&path).map(|(_, mode)| *mode).unwrap_or(0o644);
            map.insert(path, (content, mode));
        }
        Ok(())
    }
}

#[derive(Default)]
struct SdkState {
    machines: Mutex<HashMap<String, Arc<FakeMachine>>>,
    counter: AtomicUsize,
    connect_count: AtomicUsize,
    connect_running_count: AtomicUsize,
    pause_count: AtomicUsize,
    create_count: AtomicUsize,
    connect_delay_ms: Mutex<u64>,
    connect_running_supported: Mutex<bool>,
    resize_error: Mutex<Option<SandboxError>>,
    templates: Mutex<Vec<String>>,
}

struct FakeSdk {
    state: Arc<SdkState>,
}

impl FakeSdk {
    fn new() -> Self {
        Self {
            state: Arc::new(SdkState::default()),
        }
    }

    fn machine(&self, id: &str) -> Arc<FakeMachine> {
        self.state.machines.lock().unwrap()[id].clone()
    }
}

#[async_trait::async_trait]
impl RemoteDesktopSdk for FakeSdk {
    async fn create(
        &self,
        template: &str,
        _options: &CreateOptions,
        _size: Option<ComputerSize>,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        let n = self.state.counter.fetch_add(1, Ordering::SeqCst) + 1;
        self.state.create_count.fetch_add(1, Ordering::SeqCst);
        self.state
            .templates
            .lock()
            .unwrap()
            .push(template.to_owned());
        let machine = Arc::new(FakeMachine {
            id: format!("sbx-{n}"),
            state: Arc::new(MachineState::default()),
        });
        self.state
            .machines
            .lock()
            .unwrap()
            .insert(machine.id.clone(), machine.clone());
        Ok(machine as Arc<dyn RemoteDesktop>)
    }

    async fn resize(&self, _id: &str, _size: ComputerSize) -> Option<Result<(), SandboxError>> {
        let error = self.state.resize_error.lock().unwrap();
        error.as_ref().map(|error| Err(error.clone()))
    }

    async fn connect(
        &self,
        id: &str,
        _timeout_ms: u64,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        let delay = *self.state.connect_delay_ms.lock().unwrap();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        self.state.connect_count.fetch_add(1, Ordering::SeqCst);
        let machine = self
            .state
            .machines
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(SandboxError::ComputerNotFound)?;
        *machine.state.paused.lock().unwrap() = false;
        Ok(machine as Arc<dyn RemoteDesktop>)
    }

    fn has_connect_running(&self) -> bool {
        *self.state.connect_running_supported.lock().unwrap()
    }

    async fn connect_running(
        &self,
        id: &str,
        _timeout_ms: u64,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        self.state
            .connect_running_count
            .fetch_add(1, Ordering::SeqCst);
        let machine = self
            .state
            .machines
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(SandboxError::ComputerNotFound)?;
        if *machine.state.paused.lock().unwrap() {
            return Err(SandboxError::Other(NOT_RUNNING.to_owned()));
        }
        Ok(machine as Arc<dyn RemoteDesktop>)
    }

    async fn is_running(
        &self,
        id: &str,
        _signal: &AbortSignal,
    ) -> Option<Result<bool, SandboxError>> {
        let machines = self.state.machines.lock().unwrap();
        match machines.get(id) {
            None => Some(Ok(false)),
            Some(machine) => Some(Ok(!*machine.state.paused.lock().unwrap())),
        }
    }

    async fn pause(&self, id: &str) -> Result<(), SandboxError> {
        self.state.pause_count.fetch_add(1, Ordering::SeqCst);
        let machine = self
            .state
            .machines
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(SandboxError::ComputerNotFound)?;
        *machine.state.paused.lock().unwrap() = true;
        Ok(())
    }

    async fn kill(&self, id: &str) -> Result<bool, SandboxError> {
        Ok(self.state.machines.lock().unwrap().remove(id).is_some())
    }
}

struct RecordingHook {
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl OnUnsafeStop for RecordingHook {
    async fn on_unsafe_stop(&self, provider_ref: &str) {
        self.calls.lock().unwrap().push(provider_ref.to_owned());
    }
}

fn provider(sdk: Arc<dyn RemoteDesktopSdk>) -> RemoteDesktopSandbox {
    let mut config = RemoteDesktopConfig::new("fakehost", "Fake", "tpl-main");
    config.fallback_template = Some("tpl-stock".to_owned());
    RemoteDesktopSandbox::new(config, sdk)
}

fn context() -> AdapterContext {
    AdapterContext::new("op-1", "space-1", "user-1")
}

fn computer_ref(id: &str) -> ComputerRef {
    ComputerRef {
        id: id.to_owned(),
        bot_id: "bot-1".to_owned(),
        kind: "fakehost".to_owned(),
        provider_ref: id.to_owned(),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

fn provision_request(provider_ref: Option<String>, size: Option<ComputerSize>) -> ProvisionRequest {
    ProvisionRequest {
        bot_id: "bot-1".to_owned(),
        home_path: "/home/user/rakazo-home".to_owned(),
        provider_ref,
        provider_kind: Some("fakehost".to_owned()),
        saved_at: None,
        size,
        trial: None,
        timezone: None,
        language: None,
    }
}

async fn fresh_computer(provider: &RemoteDesktopSandbox) -> ComputerRef {
    provider
        .provision(provision_request(None, None), &context())
        .await
        .unwrap()
}

/// Acceptance 1: work on a paused machine is sent once — the
/// first attempt resumes it and reports, without the work
/// reaching the machine; the retry runs it exactly once.
#[tokio::test]
async fn paused_work_is_sent_once() {
    let sdk = Arc::new(FakeSdk::new());
    let provider = provider(sdk.clone() as Arc<dyn RemoteDesktopSdk>);
    let computer = fresh_computer(&provider).await;
    let machine = sdk.machine(&computer.id);
    // The provider pauses it behind the cached handle's back.
    sdk.pause(&computer.id).await.unwrap();

    let request = CommandRequest {
        argv: vec!["echo".to_owned(), "hi".to_owned()],
        ..Default::default()
    };
    let error = provider
        .execute(&computer, request.clone(), &context())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "computer was not running and has been resumed; try again"
    );
    let ran = machine
        .state
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|command| command.contains("echo"))
        .count();
    assert_eq!(ran, 0, "the resumed attempt must not repeat the work");

    let events = provider
        .execute(&computer, request, &context())
        .await
        .unwrap();
    assert!(matches!(
        events.last(),
        Some(ProcessEvent::Exit { code: 0 })
    ));
    let ran = machine
        .state
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|command| command.contains("echo"))
        .count();
    assert_eq!(ran, 1);
}

/// Acceptance 2: two starts at the same time make one
/// connection.
#[tokio::test]
async fn concurrent_starts_share_one_connection() {
    let sdk = Arc::new(FakeSdk::new());
    *sdk.state.connect_delay_ms.lock().unwrap() = 80;
    let created = sdk
        .create(
            "tpl-main",
            &CreateOptions {
                bot_id: "bot-1".to_owned(),
                timeout_ms: 600_000,
                metadata: HashMap::new(),
                resolution: (1280, 800),
                on_timeout_pause: true,
                auto_resume: false,
            },
            None,
        )
        .await
        .unwrap();
    let provider = provider(sdk.clone() as Arc<dyn RemoteDesktopSdk>);
    let computer = computer_ref(created.id());
    let request = CommandRequest {
        argv: vec!["true".to_owned()],
        ..Default::default()
    };
    let first_context = context();
    let second_context = context();
    let (first, second) = tokio::join!(
        provider.execute(&computer, request.clone(), &first_context),
        provider.execute(&computer, request, &second_context),
    );
    first.unwrap();
    second.unwrap();
    assert_eq!(sdk.state.connect_count.load(Ordering::SeqCst), 1);
}

/// Acceptance 3: resize refused surfaces the size error and
/// the machine stays usable.
#[tokio::test]
async fn resize_refused_keeps_machine_usable() {
    let sdk = Arc::new(FakeSdk::new());
    let created = sdk
        .create(
            "tpl-main",
            &CreateOptions {
                bot_id: "bot-1".to_owned(),
                timeout_ms: 600_000,
                metadata: HashMap::new(),
                resolution: (1280, 800),
                on_timeout_pause: true,
                auto_resume: false,
            },
            None,
        )
        .await
        .unwrap();
    let provider = provider(sdk.clone() as Arc<dyn RemoteDesktopSdk>);
    *sdk.state.resize_error.lock().unwrap() = Some(SandboxError::SizeUnavailable(
        "cannot start at large".to_owned(),
    ));
    let error = provider
        .provision(
            provision_request(Some(created.id().to_owned()), Some(ComputerSize::Large)),
            &context(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, SandboxError::SizeUnavailable(_)),
        "{error:?}"
    );

    *sdk.state.resize_error.lock().unwrap() = None;
    let computer = provider
        .provision(
            provision_request(Some(created.id().to_owned()), Some(ComputerSize::Large)),
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(computer.fresh, Some(false));
    let events = provider
        .execute(
            &computer,
            CommandRequest {
                argv: vec!["true".to_owned()],
                ..Default::default()
            },
            &context(),
        )
        .await
        .unwrap();
    assert!(matches!(
        events.last(),
        Some(ProcessEvent::Exit { code: 0 })
    ));
}

/// Acceptance 4: cancel during a command whose end is not
/// confirmed pauses the machine first and reports it.
#[tokio::test]
async fn cancel_unconfirmed_pauses_and_reports() {
    let sdk = Arc::new(FakeSdk::new());
    let hook_calls = Arc::new(Mutex::new(Vec::new()));
    let mut config = RemoteDesktopConfig::new("fakehost", "Fake", "tpl-main");
    config.on_unsafe_stop = Some(Arc::new(RecordingHook {
        calls: hook_calls.clone(),
    }));
    let provider = Arc::new(RemoteDesktopSandbox::new(
        config,
        sdk.clone() as Arc<dyn RemoteDesktopSdk>,
    ));
    let computer = fresh_computer(&provider).await;
    let machine = sdk.machine(&computer.id);
    *machine.state.unsafe_after_abort.lock().unwrap() = true;

    let signal = AbortSignal::new();
    let mut ctx = context();
    ctx.signal = signal.clone();
    let run = {
        let provider = provider.clone();
        let computer = computer.clone();
        tokio::spawn(async move {
            provider
                .execute(
                    &computer,
                    CommandRequest {
                        argv: vec!["hang".to_owned()],
                        ..Default::default()
                    },
                    &ctx,
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    signal.abort();
    let error = run.await.unwrap().unwrap_err();
    assert!(
        matches!(&error, SandboxError::UnsafeStop(message) if message.contains("was paused after command termination failed")),
        "{error:?}"
    );
    assert_eq!(sdk.state.pause_count.load(Ordering::SeqCst), 1);
    assert_eq!(hook_calls.lock().unwrap().len(), 1);
    assert!(*machine.state.paused.lock().unwrap());
}

/// Acceptance 5: the archive is removed after a failure in
/// the middle.
#[tokio::test]
async fn archive_removed_after_mid_failure() {
    let sdk = Arc::new(FakeSdk::new());
    let provider = provider(sdk.clone() as Arc<dyn RemoteDesktopSdk>);
    let computer = fresh_computer(&provider).await;
    let machine = sdk.machine(&computer.id);
    machine.state.files.lock().unwrap().insert(
        format!("{REMOTE_WORKSPACE}/notes.txt"),
        (b"notes".to_vec(), 0o644),
    );
    *machine.state.fail_second_part.lock().unwrap() = true;

    let error = provider
        .export_workspace(&computer, &context(), None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "read failed");
    let leftovers: Vec<String> = machine
        .state
        .files
        .lock()
        .unwrap()
        .keys()
        .filter(|key| key.contains("workspace-export-"))
        .cloned()
        .collect();
    assert!(
        leftovers.is_empty(),
        "archive parts left behind: {leftovers:?}"
    );
    assert!(
        machine
            .state
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| command.contains("rm -f"))
    );
}

fn gnu_tools() -> bool {
    let runs = |tool: &str| {
        std::process::Command::new(tool)
            .arg("--version")
            .output()
            .map(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).contains("GNU"))
            .unwrap_or(false)
    };
    runs("find") && runs("tar")
}

/// The archive script round-trip (ported from
/// `remote-desktop-archive.test.ts`): archives the saved files
/// into parts the reader joins, without caches or links.
#[test]
fn archive_script_round_trip() {
    if !gnu_tools() {
        eprintln!("skipping: GNU find/tar unavailable");
        return;
    }
    let unique = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let home = std::env::temp_dir().join(format!("rakazo-remote-archive-{unique}"));
    let archive = format!("/tmp/rakazo-workspace-export-{unique}");
    let put = |name: &str, content: &str, mode: u32| {
        let target = home.join(name);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    put("notes.txt", "notes", 0o644);
    put("bin/tool", "#!/bin/sh\n", 0o755);
    put("--checkpoint-action=exec=touch PWNED", "option", 0o644);
    put(".browser-profiles/chrome/Default/Cookies", "cookies", 0o644);
    put(
        ".browser-profiles/chrome/Default/Cache/data_0",
        "cache",
        0o644,
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/passwd", home.join("escape")).unwrap();

    let script = archive_remote_workspace_command_in(&archive, home.to_str().unwrap());
    let result = std::process::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let parts: usize = String::from_utf8_lossy(&result.stdout)
        .trim()
        .parse()
        .unwrap();
    assert_eq!(parts, 1);

    let mut gzipped = Vec::new();
    for part in 0..parts {
        gzipped.extend(std::fs::read(format!("{archive}.part.{part:04}")).unwrap());
    }
    let files = read_workspace_archive(&gzipped, None).unwrap();
    let mut seen: Vec<(String, String, bool)> = files
        .iter()
        .map(|file| {
            (
                file.path.clone(),
                String::from_utf8_lossy(&file.content).into_owned(),
                file.executable,
            )
        })
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            (
                "--checkpoint-action=exec=touch PWNED".to_owned(),
                "option".to_owned(),
                false
            ),
            (
                ".browser-profiles/chrome/Default/Cookies".to_owned(),
                "cookies".to_owned(),
                false
            ),
            ("bin/tool".to_owned(), "#!/bin/sh\n".to_owned(), true),
            ("notes.txt".to_owned(), "notes".to_owned(), false),
        ]
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!("rm -f -- {archive}.*"))
        .status();
}

/// The reader enforces its decompressed budget before any file
/// is trusted, and refuses a non-archive outright.
#[test]
fn reader_budget_and_garbage() {
    let limits = rakazo_adapters::computers::WorkspaceExportLimits {
        max_bytes: 10,
        max_files: 1,
    };
    let mut tar = Vec::new();
    tar.extend(tar_entry("big.txt", &vec![b'x'; 2 * 1024 * 1024], 0o644));
    tar.extend(std::iter::repeat_n(0, 1024));
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(1));
    encoder.write_all(&tar).unwrap();
    let gzipped = encoder.finish().unwrap();
    let error = read_workspace_archive(&gzipped, Some(limits)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "The computer's files are too large to save"
    );

    let error = read_workspace_archive(b"not an archive", None).unwrap_err();
    assert!(!error.to_string().is_empty());
}
