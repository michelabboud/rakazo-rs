#![cfg(unix)]
//! TOOL-59 direct form: write containment and command
//! execution ports of `desktop-sandbox-write-containment.test.ts`
//! and `desktop-sandbox-command.test.ts`, plus the native
//! child-removal cases. The TS race-injection cases (swaps
//! between lstat and open) have no hook to port to; the static
//! link shapes are covered, and the Rust walk binds held
//! descriptors with real `O_NOFOLLOW` opens throughout.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rakazo_adapters::computer_providers::{CreatedProvider, SandboxProviderOptions};
use rakazo_adapters::computers::{
    CommandRequest, ComputerRef, PortableFile, ProcessEvent, ProvisionRequest, SandboxError,
    SandboxProvider,
};
use rakazo_adapters::sandbox::abandoned::Machine;
use rakazo_adapters::sandbox::desktop::DesktopSandboxProvider;
use rakazo_adapters::sandbox::desktop_files::remove_owned_workspace_children;
use rakazo_adapters::sandbox::desktop_process::run_local_command;
use rakazo_adapters::sandbox::{
    AbandonedMachines, Clock, OnUnsafeStop, ProviderServices, ReferenceInUse, make,
};
use rakazo_adapters::types::{AbortSignal, AdapterContext};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_root() -> TempRoot {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!("rakazo-desktop-test-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    TempRoot(std::fs::canonicalize(&root).unwrap())
}

fn context() -> AdapterContext {
    AdapterContext::new("op-1", "space-1", "user-1")
}

async fn fixture(root: &Path, bot_id: &str) -> (DesktopSandboxProvider, ComputerRef) {
    let provider = DesktopSandboxProvider::new(Some(root.to_path_buf()), Vec::new());
    let computer = provider
        .provision(
            ProvisionRequest {
                bot_id: bot_id.to_owned(),
                home_path: "/unused".to_owned(),
                provider_ref: None,
                provider_kind: None,
                saved_at: None,
                size: None,
                trial: None,
                timezone: None,
                language: None,
            },
            &context(),
        )
        .await
        .unwrap();
    (provider, computer)
}

fn home(computer: &ComputerRef) -> PathBuf {
    PathBuf::from(&computer.provider_ref)
}

fn collect(events: &[ProcessEvent]) -> (String, String, i32) {
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut code = -1;
    for event in events {
        match event {
            ProcessEvent::Stdout { data } => stdout.push_str(data),
            ProcessEvent::Stderr { data } => stderr.push_str(data),
            ProcessEvent::Exit { code: found } => code = *found,
        }
    }
    (stdout, stderr, code)
}

fn file(path: &str, content: &str) -> PortableFile {
    PortableFile {
        path: path.to_owned(),
        content: content.as_bytes().to_vec(),
        executable: false,
    }
}

#[tokio::test]
async fn ordinary_files_round_trip() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "ordinary").await;
    provider
        .write_file(&computer, file("notes/result.txt", "first"), &context())
        .await
        .unwrap();
    provider
        .write_file(&computer, file("notes/result.txt", "second"), &context())
        .await
        .unwrap();
    let back = provider
        .read_file(&computer, "notes/result.txt", &context(), None)
        .await
        .unwrap();
    assert_eq!(back, b"second");
}

#[tokio::test]
async fn final_symlink_outside_is_refused() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "static-link").await;
    let outside = root.0.join("outside.txt");
    std::fs::write(&outside, "before").unwrap();
    std::os::unix::fs::symlink(&outside, home(&computer).join("escape.txt")).unwrap();
    let result = provider
        .write_file(&computer, file("escape.txt", "after"), &context())
        .await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "before");
}

#[tokio::test]
async fn final_symlink_to_sibling_inside_is_refused() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "sibling-link").await;
    std::fs::write(home(&computer).join("real.txt"), "before").unwrap();
    std::os::unix::fs::symlink(
        home(&computer).join("real.txt"),
        home(&computer).join("link.txt"),
    )
    .unwrap();
    let result = provider
        .write_file(&computer, file("link.txt", "after"), &context())
        .await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(
        std::fs::read_to_string(home(&computer).join("real.txt")).unwrap(),
        "before"
    );
}

#[tokio::test]
async fn parent_symlink_outside_is_refused() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "parent-link").await;
    let outside = root.0.join("outside-directory");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, home(&computer).join("escape-directory")).unwrap();

    let flat = provider
        .write_file(
            &computer,
            file("escape-directory/outside.txt", "after"),
            &context(),
        )
        .await;
    assert!(flat.is_err(), "{flat:?}");
    assert!(!outside.join("outside.txt").exists());

    let nested = provider
        .write_file(
            &computer,
            file("escape-directory/nested/outside.txt", "after"),
            &context(),
        )
        .await;
    assert!(nested.is_err(), "{nested:?}");
    assert!(!outside.join("nested").exists());
}

#[tokio::test]
async fn hard_link_outside_is_refused() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "hard-link").await;
    let outside = root.0.join("outside.txt");
    std::fs::write(&outside, "outside-before").unwrap();
    std::fs::hard_link(&outside, home(&computer).join("escape.txt")).unwrap();
    let result = provider
        .write_file(&computer, file("escape.txt", "after"), &context())
        .await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside-before");
}

#[tokio::test]
async fn directory_target_is_refused() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "dir-target").await;
    std::fs::create_dir_all(home(&computer).join("notes")).unwrap();
    let result = provider
        .write_file(&computer, file("notes", "after"), &context())
        .await;
    assert!(result.is_err(), "{result:?}");
    assert!(home(&computer).join("notes").is_dir());
}

#[tokio::test]
async fn read_through_escaping_symlink_is_refused() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "read-link").await;
    let outside = root.0.join("outside.txt");
    std::fs::write(&outside, "secret").unwrap();
    std::os::unix::fs::symlink(&outside, home(&computer).join("escape.txt")).unwrap();
    let result = provider
        .read_file(&computer, "escape.txt", &context(), None)
        .await;
    assert!(
        matches!(result, Err(SandboxError::WorkspacePath)),
        "{result:?}"
    );
}

#[tokio::test]
async fn export_skips_links_leaving_home() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "export-links").await;
    let outside = root.0.join("outside.txt");
    std::fs::write(&outside, "outside").unwrap();
    std::os::unix::fs::symlink(&outside, home(&computer).join("escape.txt")).unwrap();
    std::os::unix::fs::symlink(
        home(&computer).join("nowhere.txt"),
        home(&computer).join("dangling.txt"),
    )
    .unwrap();
    provider
        .write_file(&computer, file("inside.txt", "inside"), &context())
        .await
        .unwrap();
    let exported = provider
        .export_workspace(&computer, &context(), None)
        .await
        .unwrap();
    let paths: Vec<&str> = exported.iter().map(|entry| entry.path.as_str()).collect();
    assert!(paths.contains(&"inside.txt"), "{paths:?}");
    assert!(!paths.contains(&"escape.txt"), "{paths:?}");
    assert!(!paths.contains(&"dangling.txt"), "{paths:?}");
}

#[tokio::test]
async fn import_skips_save_skip_paths_and_succeeds() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "import-skip").await;
    provider
        .import_workspace(
            &computer,
            vec![file(".cache/junk.txt", "pwned"), file("notes.txt", "ok")],
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(home(&computer).join("notes.txt")).unwrap(),
        "ok"
    );
    assert!(!home(&computer).join(".cache/junk.txt").exists());
    // A path that escapes without a save rule is refused, not
    // written outside (TS writeFile through the contained walk).
    let escaped = provider
        .import_workspace(&computer, vec![file("../escape.txt", "pwned")], &context())
        .await;
    assert!(
        matches!(escaped, Err(SandboxError::WorkspacePath)),
        "{escaped:?}"
    );
    assert!(!root.0.join("desktop-computers/escape.txt").exists());
}

#[tokio::test]
async fn cleanup_removes_nested_without_following_links() {
    let root = temp_root();
    let parent = root.0.join("bots");
    let outside = root.0.join("outside");
    std::fs::create_dir_all(parent.join("deleted-bot/nested")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "keep").unwrap();
    std::fs::write(parent.join("deleted-bot/nested/file.txt"), "remove").unwrap();
    std::os::unix::fs::symlink(&outside, parent.join("deleted-bot/linked")).unwrap();
    use std::os::unix::fs::MetadataExt;
    let info = std::fs::symlink_metadata(&parent).unwrap();
    remove_owned_workspace_children(
        &parent,
        &["deleted-bot".to_owned()],
        (info.dev(), info.ino()),
        &AbortSignal::new(),
        Instant::now() + Duration::from_secs(20),
    )
    .unwrap();
    assert!(!parent.join("deleted-bot").exists());
    assert_eq!(
        std::fs::read_to_string(outside.join("keep.txt")).unwrap(),
        "keep"
    );
}

#[tokio::test]
async fn cleanup_refuses_swapped_parent() {
    let root = temp_root();
    let parent = root.0.join("bots");
    let outside = root.0.join("outside");
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::create_dir_all(outside.join("deleted-bot")).unwrap();
    let marker = outside.join("deleted-bot/keep.txt");
    std::fs::write(&marker, "keep").unwrap();
    use std::os::unix::fs::MetadataExt;
    let info = std::fs::symlink_metadata(&parent).unwrap();
    let identity = (info.dev(), info.ino());
    std::fs::rename(&parent, root.0.join("original-bots")).unwrap();
    std::os::unix::fs::symlink(&outside, &parent).unwrap();
    let result = remove_owned_workspace_children(
        &parent,
        &["deleted-bot".to_owned()],
        identity,
        &AbortSignal::new(),
        Instant::now() + Duration::from_secs(20),
    );
    assert!(result.is_err(), "{result:?}");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "keep");
}

#[tokio::test]
async fn cleanup_removes_read_only_module_cache() {
    let root = temp_root();
    let parent = root.0.join("bots");
    let module = parent.join("deleted-bot/go/pkg/mod/example.com/m@v1.0.0");
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(module.join("go.mod"), "module example.com/m\n").unwrap();
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let info = std::fs::symlink_metadata(&parent).unwrap();
    std::fs::set_permissions(
        module.join("go.mod"),
        std::fs::Permissions::from_mode(0o444),
    )
    .unwrap();
    std::fs::set_permissions(&module, std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::set_permissions(
        module.parent().unwrap(),
        std::fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    remove_owned_workspace_children(
        &parent,
        &["deleted-bot".to_owned()],
        (info.dev(), info.ino()),
        &AbortSignal::new(),
        Instant::now() + Duration::from_secs(20),
    )
    .unwrap();
    assert!(!parent.join("deleted-bot").exists());
}

fn request(argv: &[&str]) -> CommandRequest {
    CommandRequest {
        argv: argv.iter().map(|arg| arg.to_string()).collect(),
        ..Default::default()
    }
}

#[tokio::test]
async fn exit_codes_and_signals_report() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "close").await;
    let (stdout, stderr, code) = collect(
        &provider
            .execute(&computer, request(&["/bin/sh", "-c", "exit 7"]), &context())
            .await
            .unwrap(),
    );
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("", "", 7));

    let (stdout, stderr, code) = collect(
        &provider
            .execute(
                &computer,
                request(&["/bin/sh", "-c", "kill -TERM $$"]),
                &context(),
            )
            .await
            .unwrap(),
    );
    assert_eq!(code, 1);
    assert_eq!(
        stderr, "command terminated by SIGTERM\n",
        "stdout: {stdout}"
    );
}

#[tokio::test]
async fn missing_program_reports_enoent() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "missing").await;
    let (_, stderr, code) = collect(
        &provider
            .execute(
                &computer,
                request(&["/nonexistent-rakazo-cmd-xyz"]),
                &context(),
            )
            .await
            .unwrap(),
    );
    assert_eq!(code, 1);
    assert!(stderr.contains("ENOENT"), "{stderr}");
}

#[tokio::test]
async fn empty_argv_runs_echo_ready() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "default-echo").await;
    let (stdout, _, code) = collect(
        &provider
            .execute(&computer, request(&[]), &context())
            .await
            .unwrap(),
    );
    assert_eq!(code, 0);
    assert_eq!(stdout, "ready\n");
}

#[tokio::test]
async fn already_cancelled_never_starts() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "cancelled").await;
    let marker = home(&computer).join("pwned");
    let mut ctx = context();
    let signal = AbortSignal::new();
    signal.abort();
    ctx.signal = signal;
    let (_, stderr, code) = collect(
        &provider
            .execute(&computer, request(&["/bin/sh", "-c", "touch pwned"]), &ctx)
            .await
            .unwrap(),
    );
    assert_eq!(code, 130);
    assert_eq!(stderr, "command aborted\n");
    assert!(!marker.exists());
}

#[tokio::test]
async fn shell_metacharacters_stay_literal() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "cmd").await;
    let marker = home(&computer).join("pwned");
    let payload = format!("$(touch {}); touch {}", marker.display(), marker.display());
    let (stdout, _, code) = collect(
        &provider
            .execute(&computer, request(&["/bin/echo", &payload]), &context())
            .await
            .unwrap(),
    );
    assert_eq!(code, 0);
    assert_eq!(stdout, format!("{payload}\n"));
    assert!(!marker.exists());

    let injected = format!("/bin/echo; touch {}", marker.display());
    let (_, stderr, code) = collect(
        &provider
            .execute(&computer, request(&[&injected]), &context())
            .await
            .unwrap(),
    );
    assert_eq!(code, 1);
    assert!(stderr.contains("ENOENT"), "{stderr}");
    assert!(!marker.exists());

    let nul = collect(
        &provider
            .execute(&computer, request(&["/bin/echo", "a\0b"]), &context())
            .await
            .unwrap(),
    );
    assert_eq!(nul.2, 1);
    assert_eq!(nul.1, "command rejected\n");

    let batch = collect(
        &provider
            .execute(&computer, request(&["tool.cmd", "/c", "x"]), &context())
            .await
            .unwrap(),
    );
    assert_eq!(batch.2, 1);
    assert_eq!(batch.1, "command rejected\n");
}

#[tokio::test]
async fn environment_is_filtered_to_shell_names() {
    // SAFETY: this test binary's other tests do not read these
    // variables concurrently beyond the filtered environment.
    unsafe {
        std::env::set_var("RAKAZO_TEST_SECRET", "must-not-leak");
    }
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "env").await;
    let mut req = request(&["/usr/bin/env"]);
    req.env
        .insert("BOT_TOKEN".to_owned(), "fake-bot-token".to_owned());
    req.env.insert("HOME".to_owned(), "/fake-home".to_owned());
    req.unset_env = vec!["PATH".to_owned()];
    let (stdout, _, code) = collect(&provider.execute(&computer, req, &context()).await.unwrap());
    unsafe {
        std::env::remove_var("RAKAZO_TEST_SECRET");
    }
    assert_eq!(code, 0);
    assert!(stdout.contains("BOT_TOKEN=fake-bot-token"), "{stdout}");
    assert!(stdout.contains("HOME=/fake-home"), "{stdout}");
    assert!(!stdout.contains("RAKAZO_TEST_SECRET"), "{stdout}");
    assert!(
        !stdout.lines().any(|line| line.starts_with("PATH=")),
        "{stdout}"
    );
}

#[tokio::test]
async fn timeout_reports_124() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "timeout").await;
    let mut req = request(&["sleep", "5"]);
    req.timeout_ms = Some(60);
    let (_, stderr, code) = collect(&provider.execute(&computer, req, &context()).await.unwrap());
    assert_eq!(code, 124);
    assert_eq!(stderr, "command timed out after 60 ms\n");
}

#[tokio::test]
async fn cancel_run_kills_the_group() {
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "cancel-run").await;
    let provider = Arc::new(provider);
    let computer = computer.clone();
    let mut ctx = context();
    ctx.run_id = Some("run-1".to_owned());
    let running = {
        let provider = provider.clone();
        let spawned_computer = computer.clone();
        tokio::spawn(async move {
            provider
                .execute(&spawned_computer, request(&["sleep", "30"]), &ctx)
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    provider
        .cancel_run_work(&computer, &computer.id.clone(), "run-1", &context())
        .await
        .unwrap();
    let events = running.await.unwrap().unwrap();
    let (_, stderr, code) = collect(&events);
    assert_eq!(code, 1);
    assert_eq!(stderr, "command terminated by SIGKILL\n");
}

#[tokio::test]
async fn utf8_split_across_chunks_stays_intact() {
    let python = std::process::Command::new("python3")
        .arg("--version")
        .output();
    let Ok(out) = python else {
        eprintln!("skipping: python3 unavailable");
        return;
    };
    if !out.status.success() {
        eprintln!("skipping: python3 unavailable");
        return;
    }
    let script = "import sys,time; \\\n\
         data='é😀'.encode(); \\\n\
         sys.stdout.buffer.write(data[:1]); sys.stdout.buffer.flush(); \\\n\
         sys.stderr.buffer.write(data[2:4]); sys.stderr.buffer.flush(); \\\n\
         time.sleep(0.12); \\\n\
         sys.stdout.buffer.write(data[1:2]); sys.stdout.buffer.flush(); \\\n\
         sys.stderr.buffer.write(data[4:]); sys.stderr.buffer.flush()";
    let root = temp_root();
    let (provider, computer) = fixture(&root.0, "utf8").await;
    let (stdout, stderr, code) = collect(
        &provider
            .execute(&computer, request(&["python3", "-c", script]), &context())
            .await
            .unwrap(),
    );
    assert_eq!(code, 0);
    assert_eq!(stdout, "é");
    assert_eq!(stderr, "😀");
}

#[tokio::test]
async fn missing_echo_answers_its_arguments() {
    // A cwd that does not exist makes the spawn itself fail;
    // the echo fallback (Windows echo.exe quirk) answers.
    let events = run_local_command(
        &["echo".to_owned(), "hello".to_owned(), "world".to_owned()],
        Path::new("/nonexistent-rakazo-dir-xyz"),
        5_000,
        &AbortSignal::new(),
        &Default::default(),
        &[],
        &|_| {},
        &|| {},
    )
    .await;
    let (stdout, _, code) = collect(&events);
    assert_eq!(code, 0);
    assert_eq!(stdout, "hello world\n");
}

#[test]
fn host_gate_matches_ts_cases() {
    use rakazo_adapters::sandbox::desktop::assert_host_commands_allowed;
    let refused = "SANDBOX_PROVIDER=desktop runs bot commands directly on this host";
    let err = assert_host_commands_allowed(&std::collections::HashMap::from([(
        "NODE_ENV".to_owned(),
        "production".to_owned(),
    )]))
    .unwrap_err();
    assert!(err.to_string().contains(refused), "{err}");
    assert!(assert_host_commands_allowed(&Default::default()).is_err());
    assert!(
        assert_host_commands_allowed(&std::collections::HashMap::from([
            ("NODE_ENV".to_owned(), "production".to_owned(),),
            ("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned(),)
        ]))
        .is_ok()
    );
    assert!(
        assert_host_commands_allowed(&std::collections::HashMap::from([(
            "NODE_ENV".to_owned(),
            "development".to_owned(),
        )]))
        .is_ok()
    );
    assert!(
        assert_host_commands_allowed(&std::collections::HashMap::from([(
            "NODE_ENV".to_owned(),
            "test".to_owned(),
        )]))
        .is_ok()
    );
}

struct NoopReferenceInUse;
#[async_trait::async_trait]
impl ReferenceInUse for NoopReferenceInUse {
    async fn reference_in_use(&self, _computer: &ComputerRef) -> bool {
        false
    }
}

struct NoopOnUnsafeStop;
#[async_trait::async_trait]
impl OnUnsafeStop for NoopOnUnsafeStop {
    async fn on_unsafe_stop(&self, _provider_ref: &str) {}
}

#[derive(Default)]
struct MemoryRecords {
    recorded: Mutex<Vec<(Machine, i64)>>,
}

#[async_trait::async_trait]
impl AbandonedMachines for MemoryRecords {
    async fn record(&self, machine: &Machine, delete_at_ms: i64) -> Result<(), SandboxError> {
        self.recorded
            .lock()
            .unwrap()
            .push((machine.clone(), delete_at_ms));
        Ok(())
    }
    async fn forget(&self, _machine: &Machine) {}
}

#[derive(Default)]
struct FixedClock {
    now: Mutex<i64>,
}

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        *self.now.lock().unwrap()
    }
    fn monotonic_ms(&self) -> u64 {
        *self.now.lock().unwrap() as u64
    }
}

fn services() -> ProviderServices {
    ProviderServices {
        reference_in_use: Arc::new(NoopReferenceInUse),
        on_unsafe_stop: Arc::new(NoopOnUnsafeStop),
        abandoned: Arc::new(MemoryRecords::default()),
        clock: Arc::new(FixedClock::default()),
        access_token: None,
    }
}

#[test]
fn factory_selects_the_bridge_when_published_and_gates_the_direct_form() {
    let svc = services();
    let options = SandboxProviderOptions {
        host_computer_url: Some("http://127.0.0.1:9".to_owned()),
        host_computer_token: Some("token".to_owned()),
        ..Default::default()
    };
    let bridged = make("desktop", &options, &svc).unwrap().unwrap();
    assert!(
        matches!(bridged, CreatedProvider::HostBridge(_)),
        "{bridged:?}"
    );
    assert_eq!(bridged.kind(), "desktop");

    // Without the bridge the direct form is gated by the
    // process NODE_ENV (the pure-gate cases above pin its text).
    match make("desktop", &SandboxProviderOptions::default(), &svc) {
        Some(Ok(CreatedProvider::Desktop(_))) => {
            let node_env = std::env::var("NODE_ENV").unwrap_or_default();
            assert!(
                node_env == "development"
                    || node_env == "test"
                    || std::env::var("ELECTRON_RUN_AS_NODE").is_ok(),
                "direct form built without the gate allowing it"
            );
        }
        Some(Err(error)) => {
            assert!(
                error
                    .to_string()
                    .contains("SANDBOX_PROVIDER=desktop runs bot commands directly on this host"),
                "{error}"
            );
        }
        other => panic!("unexpected factory answer: {other:?}"),
    }
}
