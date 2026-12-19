//! TOOL-44 acceptance: `parseFindEntries`, the tar stream, the
//! raw exec channel's backpressure, `ExecComputer` over a scripted
//! transport and over real local commands in a temporary folder,
//! abandoned-machine cleanup on a faked clock, provider choosing
//! and factory rules, and the base snapshot cache. Cases ported
//! from the TS tests beside the sources.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use rakazo_adapters::computer_providers::{
    KNOWN_KINDS, SandboxProviderOptions, create, descriptor,
};
use rakazo_adapters::computers::{
    CommandRequest, ComputerRef, PortableFile, ProcessEvent, SandboxError, SandboxProvider,
};
use rakazo_adapters::sandbox::{
    AbandonedMachines, ByteStream, Clock, ExecComputer, OnUnsafeStop, ProviderServices, RawEvent,
    RawExec, RawExecChannel, RawStream, ReferenceInUse,
    abandoned::{self, Machine, START_MS},
    base_snapshot::{BaseSnapshotCache, BaseSnapshotStatus, computer_snapshot_name},
    exec_computer::COMPUTER_CACHE_ENV,
    make,
    provider_env::{resolve_sandbox_provider, sandbox_provider_options_from_env},
    tar_stream::{TarReader, encode_tar_entry},
    workspace_shell::{
        FIND_ENTRY_FORMAT, parse_find_entries, should_skip_portable_workspace_file,
        workspace_save_find_command,
    },
};
use rakazo_adapters::types::{AbortController, AbortSignal, BoxFuture};
use sha2::{Digest, Sha256};

fn computer() -> ComputerRef {
    ComputerRef {
        id: "computer-1".to_owned(),
        bot_id: "bot-1".to_owned(),
        kind: "fake".to_owned(),
        provider_ref: "ref-1".to_owned(),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

fn signal() -> AbortSignal {
    AbortSignal::new()
}

// --- parseFindEntries (workspace-shell.test.ts) ---

fn record(fields: &[&str]) -> String {
    format!("{}\0", fields.join("\0"))
}

#[test]
fn find_entries_read_names_with_spaces_and_empty_listing() {
    assert_eq!(parse_find_entries("").unwrap(), vec![]);
    let entries = parse_find_entries(&record(&["my notes.txt", "f", "12", "755"])).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "my notes.txt");
    assert_eq!(entries[0].kind, 'f');
    assert_eq!(entries[0].size, 12);
    assert_eq!(entries[0].mode, 0o755);
    assert_eq!(FIND_ENTRY_FORMAT, "%P\\0%y\\0%s\\0%m\\0");
}

#[test]
fn find_entries_refuse_malformed_records() {
    for output in [
        record(&["a", "f", "", "644"]),
        record(&["a", "f", "1e3", "644"]),
        record(&["a", "f", "1", "689"]),
        record(&["a", "f", "1", ""]),
        record(&["a", "x", "1", "644"]),
        record(&["", "f", "1", "644"]),
        "a\0f\0 1\0".to_owned(),
        record(&["a", "f", "12", "644"]) + "trailing",
    ] {
        let error = parse_find_entries(&output).unwrap_err();
        assert_eq!(error.to_string(), "malformed file listing", "{output:?}");
    }
}

// --- TarReader / encodeTarEntry (exec-computer.test.ts) ---

fn archive_of(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, content, executable) in entries {
        for chunk in encode_tar_entry(name, content, *executable) {
            out.extend_from_slice(&chunk);
        }
    }
    out.extend_from_slice(&[0u8; 1024]);
    out
}

#[test]
fn tar_roundtrips_sizes_at_block_boundaries() {
    for size in [0usize, 1, 511, 512, 513, 1024, 4097] {
        let content: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let archive = archive_of(&[("f.bin", &content, false)]);
        let mut reader = TarReader::new(1_000_000);
        let mut files = Vec::new();
        for chunk in archive.chunks(100) {
            files.extend(reader.push(Bytes::copy_from_slice(chunk)).unwrap());
        }
        reader.finish().unwrap();
        assert_eq!(files.len(), 1, "size {size}");
        assert_eq!(files[0].content, content, "size {size}");
        assert!(!files[0].executable);
    }
}

#[test]
fn tar_handles_split_headers_long_paths_empty_and_padding() {
    let name = format!("{}file.txt", "directory/".repeat(15));
    let archive = archive_of(&[
        ("empty", b"", false),
        (&name, b"abc", false),
        ("with newline\nname", b"nl", true),
        ("caf\u{e9}.txt", "utf8".as_bytes(), false),
    ]);
    let mut reader = TarReader::new(10);
    let mut files = Vec::new();
    for byte in &archive {
        files.extend(reader.push(Bytes::copy_from_slice(&[*byte])).unwrap());
    }
    reader.finish().unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "empty",
            name.as_str(),
            "with newline\nname",
            "caf\u{e9}.txt"
        ]
    );
    assert_eq!(files[0].content.len(), 0);
    assert_eq!(files[1].content, b"abc");
    assert_eq!(files[2].content, b"nl");
    assert!(files[2].executable);
}

#[test]
fn tar_reads_a_large_file_fed_in_small_packets() {
    let content = vec![173u8; 8 * 1024 * 1024];
    let mut archive = archive_of(&[("large.bin", &content, false), ("next.txt", b"next", true)]);
    archive.truncate(archive.len());
    let mut reader = TarReader::new(content.len() as u64);
    let mut files = Vec::new();
    for chunk in archive.chunks(16_381) {
        files.extend(reader.push(Bytes::copy_from_slice(chunk)).unwrap());
    }
    reader.finish().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].content, content);
    assert_eq!(files[1].content, b"next");
    assert!(files[1].executable);
}

#[test]
fn tar_rejects_truncated_bodies_and_oversized_files() {
    let archive = archive_of(&[("file", b"abc", false)]);
    let mut reader = TarReader::new(3);
    reader
        .push(Bytes::copy_from_slice(&archive[..513]))
        .unwrap();
    let error = reader.finish().unwrap_err();
    assert!(error.to_string().contains("ended inside a file"), "{error}");
    let error = TarReader::new(2)
        .push(Bytes::copy_from_slice(&archive))
        .unwrap_err();
    assert!(
        matches!(error, SandboxError::FileTooLarge { max_bytes: 2 }),
        "{error:?}"
    );
}

#[test]
fn tar_skips_non_file_entries_and_reads_ustar_prefix() {
    // A directory entry (type 5) with a body is skipped by size;
    // the next regular file still reads.
    let mut archive = Vec::new();
    let mut dir_header = [0u8; 512];
    dir_header[..4].copy_from_slice(b"dir/");
    dir_header[156] = b'5';
    dir_header[257..263].copy_from_slice(b"ustar\0");
    archive.extend_from_slice(&dir_header);
    archive.extend_from_slice(&archive_of(&[("f.txt", b"data", false)]));
    let mut reader = TarReader::new(100);
    let files = reader.push(Bytes::copy_from_slice(&archive)).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "f.txt");
    assert_eq!(files[0].content, b"data");
}

// --- RawExecChannel backpressure (exec-computer.test.ts) ---

const STDOUT_BOUND: usize = 8 * 1024 * 1024;

fn chunk(fill: u8) -> Bytes {
    Bytes::from(vec![fill; 1024 * 1024])
}

async fn drain_channel(channel: &RawExecChannel) -> Vec<RawEvent> {
    let mut events = Vec::new();
    while let Some(event) = channel.next_event().await {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn channel_pauses_at_8_mib_and_still_delivers_stderr_and_exit() {
    let pressure: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = pressure.clone();
    let channel = RawExecChannel::new(
        signal(),
        Duration::from_secs(60),
        Arc::new(|| {}),
        Arc::new(move |paused| seen.lock().unwrap().push(paused)),
    );
    for index in 0..8 {
        channel.push(RawEvent::Stdout(chunk(index)));
    }
    assert_eq!(channel.queued_stdout_bytes(), STDOUT_BOUND);
    assert!(channel.stdout_paused());
    assert_eq!(*pressure.lock().unwrap(), vec![true]);
    channel.push(RawEvent::Stdout(chunk(8)));
    assert_eq!(channel.queued_stdout_bytes(), STDOUT_BOUND + 1024 * 1024);
    assert_eq!(*pressure.lock().unwrap(), vec![true]);
    channel.push(RawEvent::Stderr(Bytes::from_static(b"warn")));
    channel.finish(9);
    let events = drain_channel(&channel).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, RawEvent::Stdout(_)))
            .count(),
        9
    );
    assert_eq!(
        events[events.len() - 2],
        RawEvent::Stderr(Bytes::from_static(b"warn"))
    );
    assert_eq!(events[events.len() - 1], RawEvent::Exit(9));
    assert_eq!(channel.queued_stdout_bytes(), 0);
    assert!(!channel.stdout_paused());
    assert_eq!(*pressure.lock().unwrap(), vec![true, false]);
    channel.close();
}

#[tokio::test]
async fn channel_releases_queued_stdout_when_closed() {
    let channel = RawExecChannel::new(
        signal(),
        Duration::from_secs(60),
        Arc::new(|| {}),
        Arc::new(|_| {}),
    );
    channel.push(RawEvent::Stdout(chunk(1)));
    channel.push(RawEvent::Stdout(chunk(2)));
    let first = channel.next_event().await.unwrap();
    assert!(matches!(first, RawEvent::Stdout(_)));
    assert_eq!(channel.queued_stdout_bytes(), 1024 * 1024);
    channel.close();
    assert_eq!(channel.queued_stdout_bytes(), 0);
    assert_eq!(drain_channel(&channel).await, vec![]);
}

#[tokio::test]
async fn channel_aborts_while_paused_and_drops_queued_bytes() {
    let controller = AbortController::new();
    let torn_down = Arc::new(AtomicBool::new(false));
    let pressure: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let (stop_flag, seen) = (torn_down.clone(), pressure.clone());
    let channel = RawExecChannel::new(
        controller.signal(),
        Duration::from_secs(60),
        Arc::new(move || stop_flag.store(true, Ordering::SeqCst)),
        Arc::new(move |paused| seen.lock().unwrap().push(paused)),
    );
    for index in 0..8 {
        channel.push(RawEvent::Stdout(chunk(index)));
    }
    assert!(channel.stdout_paused());
    controller.abort();
    let events = drain_channel(&channel).await;
    assert!(torn_down.load(Ordering::SeqCst));
    assert_eq!(channel.queued_stdout_bytes(), 0);
    assert!(!channel.stdout_paused());
    assert_eq!(
        events,
        vec![
            RawEvent::Stderr(Bytes::from_static(b"command aborted\n")),
            RawEvent::Exit(130),
        ]
    );
    assert_eq!(*pressure.lock().unwrap(), vec![true, false]);
}

#[tokio::test]
async fn channel_times_out_while_paused() {
    let torn_down = Arc::new(AtomicBool::new(false));
    let flag = torn_down.clone();
    let channel = RawExecChannel::with_grace_for_test(
        Duration::from_millis(30),
        signal(),
        Duration::from_millis(20),
        Arc::new(move || flag.store(true, Ordering::SeqCst)),
        Arc::new(|_| {}),
    );
    for index in 0..8 {
        channel.push(RawEvent::Stdout(chunk(index)));
    }
    assert!(channel.stdout_paused());
    while !channel.done() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let events = drain_channel(&channel).await;
    assert!(torn_down.load(Ordering::SeqCst));
    assert_eq!(
        events,
        vec![
            RawEvent::Stderr(Bytes::from_static(b"command timed out after 20 ms\n")),
            RawEvent::Exit(124),
        ]
    );
}

#[tokio::test]
async fn channel_never_calls_on_stop_after_finish_or_twice() {
    let stops = Arc::new(AtomicU64::new(0));
    let counter = stops.clone();
    let controller = AbortController::new();
    let channel = RawExecChannel::new(
        controller.signal(),
        Duration::from_secs(5),
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(|_| {}),
    );
    channel.finish(0);
    controller.abort();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(stops.load(Ordering::SeqCst), 0);
    channel.close();

    let counter = stops.clone();
    let controller2 = AbortController::new();
    let channel2 = RawExecChannel::new(
        controller2.signal(),
        Duration::from_secs(5),
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(|_| {}),
    );
    channel2.stop(124, "timed out\n");
    controller2.abort();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(stops.load(Ordering::SeqCst), 1);
    channel2.close();
}

// --- ExecComputer over a scripted transport ---

struct ScriptedExec {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    respond: Arc<Responder>,
}

type Responder = dyn Fn(&[String]) -> (Vec<RawEvent>, i32) + Send + Sync;

impl RawExec for ScriptedExec {
    fn exec<'a>(
        &'a self,
        _computer: &'a ComputerRef,
        argv: Vec<String>,
        _stdin: Option<ByteStream>,
        _timeout: Duration,
        _pty: bool,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<RawStream, SandboxError>> {
        let calls = self.calls.clone();
        let respond = self.respond.clone();
        Box::pin(async move {
            let (events, _code) = respond(&argv);
            calls.lock().unwrap().push(argv);
            let stream: RawStream =
                Box::pin(futures_util::stream::iter(events.into_iter().map(Ok)));
            Ok(stream)
        })
    }
}

fn scripted(
    respond: impl Fn(&[String]) -> (Vec<RawEvent>, i32) + Send + Sync + 'static,
) -> (ScriptedExec, Arc<Mutex<Vec<Vec<String>>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    (
        ScriptedExec {
            calls: calls.clone(),
            respond: Arc::new(respond),
        },
        calls,
    )
}

#[tokio::test]
async fn read_file_refuses_a_file_that_grew_past_the_limit_by_type() {
    let (exec, _calls) = scripted(|argv| {
        if argv.iter().any(|a| a == "stat") {
            (
                vec![
                    RawEvent::Stdout(Bytes::from_static(b"4\n")),
                    RawEvent::Exit(0),
                ],
                0,
            )
        } else {
            (
                vec![
                    RawEvent::Stdout(Bytes::from(vec![b'x'; 64])),
                    RawEvent::Exit(0),
                ],
                0,
            )
        }
    });
    let computer = ExecComputer::new(exec, "test");
    let error = computer
        .read_file(&computer_ref(), "notes.txt", &signal(), Some(8))
        .await
        .unwrap_err();
    assert!(
        matches!(error, SandboxError::FileTooLarge { max_bytes: 8 }),
        "{error:?}"
    );
}

#[tokio::test]
async fn read_file_reports_diagnostics_only_as_failed_read_not_oversized() {
    let (exec, _calls) = scripted(|argv| {
        if argv.iter().any(|a| a == "stat") {
            (
                vec![
                    RawEvent::Stdout(Bytes::from_static(b"4\n")),
                    RawEvent::Exit(0),
                ],
                0,
            )
        } else {
            (
                vec![
                    RawEvent::Stderr(Bytes::from(vec![b'x'; 256])),
                    RawEvent::Exit(1),
                ],
                1,
            )
        }
    });
    let computer = ExecComputer::new(exec, "test");
    let error = computer
        .read_file(&computer_ref(), "notes.txt", &signal(), Some(8))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "test command output is too large");
}

fn computer_ref() -> ComputerRef {
    computer()
}

#[tokio::test]
async fn prepare_sends_the_desktop_tools_check_and_surfaces_stderr() {
    let (exec, calls) = scripted(|argv| {
        assert!(argv.iter().any(|a| a.contains("mkdir -p")), "{argv:?}");
        assert!(
            argv.iter()
                .any(|a| a.contains("missing required desktop tools")),
            "{argv:?}"
        );
        assert!(
            argv.iter().any(|a| a.contains(".browser-profiles")),
            "{argv:?}"
        );
        (vec![RawEvent::Exit(0)], 0)
    });
    let computer = ExecComputer::new(exec, "test");
    computer.prepare(&computer_ref(), &signal()).await.unwrap();
    assert!(calls.lock().unwrap()[0].iter().any(|a| a == "bash"));

    let (exec, _calls) = scripted(|_| {
        (
            vec![
                RawEvent::Stderr(Bytes::from_static(
                    b"computer image is missing required desktop tools: scrot-or-import\n",
                )),
                RawEvent::Exit(1),
            ],
            1,
        )
    });
    let computer = ExecComputer::new(exec, "test");
    let error = computer
        .prepare(&computer_ref(), &signal())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("missing required desktop tools"),
        "{error}"
    );
}

#[tokio::test]
async fn execute_stream_yields_aborted_events_without_sending_when_pre_aborted() {
    let (exec, calls) = scripted(|_| (vec![RawEvent::Exit(0)], 0));
    let computer = ExecComputer::new(exec, "test");
    let controller = AbortController::new();
    controller.abort();
    let request = CommandRequest {
        argv: vec!["echo".to_owned(), "hi".to_owned()],
        ..CommandRequest::default()
    };
    let events: Vec<ProcessEvent> = computer
        .execute_stream(&computer_ref(), &request, &controller.signal())
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|item| item.unwrap())
        .collect();
    assert_eq!(
        events,
        vec![
            ProcessEvent::Stderr {
                data: "command aborted\n".to_owned()
            },
            ProcessEvent::Exit { code: 130 },
        ]
    );
    assert!(calls.lock().unwrap().is_empty(), "nothing was sent");
}

#[tokio::test]
async fn execute_stream_refuses_invalid_environment_names() {
    let (exec, _calls) = scripted(|_| (vec![RawEvent::Exit(0)], 0));
    let computer = ExecComputer::new(exec, "test");
    let mut env = std::collections::HashMap::new();
    env.insert("1BAD".to_owned(), "x".to_owned());
    let request = CommandRequest {
        argv: vec!["echo".to_owned()],
        env,
        ..CommandRequest::default()
    };
    let items: Vec<Result<ProcessEvent, SandboxError>> = computer
        .execute_stream(&computer_ref(), &request, &signal())
        .collect()
        .await;
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].as_ref().unwrap_err().to_string(),
        "invalid environment name 1BAD"
    );
}

#[tokio::test]
async fn execute_stream_decodes_utf8_across_pieces_and_flushes_before_exit() {
    // "caf\u{e9} \u{1f600}" split inside both multibyte sequences.
    let full = "caf\u{e9} \u{1f600}ok".as_bytes();
    let split1 = 4; // inside \u{e9} (2 bytes at 3..5)
    let split2 = 7; // inside the emoji (4 bytes at 6..10)
    let pieces = [
        Bytes::copy_from_slice(&full[..split1]),
        Bytes::copy_from_slice(&full[split1..split2]),
        Bytes::copy_from_slice(&full[split2..]),
    ];
    let (exec, calls) = scripted(move |argv| {
        assert!(argv.iter().any(|a| a == "rakazo-exec"), "{argv:?}");
        assert!(
            argv.iter()
                .any(|a| a.starts_with("XDG_CACHE_HOME=/tmp/rakazo-cache/xdg")),
            "{argv:?}"
        );
        assert!(argv.iter().any(|a| a == "timeout"), "{argv:?}");
        let mut events: Vec<RawEvent> = pieces.iter().cloned().map(RawEvent::Stdout).collect();
        events.push(RawEvent::Exit(3));
        (events, 3)
    });
    let computer = ExecComputer::new(exec, "test");
    let request = CommandRequest {
        argv: vec!["echo".to_owned()],
        ..CommandRequest::default()
    };
    let events: Vec<ProcessEvent> = computer
        .execute_stream(&computer_ref(), &request, &signal())
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|item| item.unwrap())
        .collect();
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            ProcessEvent::Stdout { data } => Some(data.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "caf\u{e9} \u{1f600}ok");
    assert_eq!(events.last(), Some(&ProcessEvent::Exit { code: 3 }));
    assert_eq!(COMPUTER_CACHE_ENV.len(), 6);
    let _ = calls;
}

// --- ExecComputer over real local commands ---

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let mut bytes = [0u8; 6];
        getrandom::fill(&mut bytes).expect("getrandom");
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let root = std::env::temp_dir().join(format!(
            "rakazo-exec44-{tag}-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn write(&self, relative: &str, content: &[u8]) {
        let target = self.path(relative);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, content).unwrap();
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A RawExec that runs the argv as a local process in the
/// temporary workspace: `/home/rakazo` in argv strings becomes the
/// temp root, exactly as the image's home would mount there.
struct LocalExec {
    root: PathBuf,
    killed: Arc<AtomicBool>,
}

struct ChannelStreamState {
    channel: Arc<RawExecChannel>,
    failed: bool,
}

impl Drop for ChannelStreamState {
    fn drop(&mut self) {
        self.channel.close();
    }
}

impl RawExec for LocalExec {
    fn exec<'a>(
        &'a self,
        _computer: &'a ComputerRef,
        argv: Vec<String>,
        stdin: Option<ByteStream>,
        timeout: Duration,
        _pty: bool,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<RawStream, SandboxError>> {
        let root = self.root.clone();
        let killed = self.killed.clone();
        let signal = signal.clone();
        Box::pin(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let root_str = root.to_string_lossy().into_owned();
            let argv: Vec<String> = argv
                .iter()
                .map(|arg| arg.replace("/home/rakazo", &root_str))
                .collect();
            let mut command = tokio::process::Command::new(&argv[0]);
            command
                .args(&argv[1..])
                .stdin(if stdin.is_some() {
                    std::process::Stdio::piped()
                } else {
                    std::process::Stdio::null()
                })
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            let mut child = command.spawn().map_err(|error| {
                SandboxError::Other(format!("could not run local command: {error}"))
            })?;
            let mut child_stdin = child.stdin.take();
            let mut child_stdout = child.stdout.take().expect("piped stdout");
            let mut child_stderr = child.stderr.take().expect("piped stderr");
            let child = Arc::new(tokio::sync::Mutex::new(child));
            let stop_child = child.clone();
            let channel = Arc::new(RawExecChannel::new(
                signal,
                timeout,
                Arc::new(move || {
                    killed.store(true, Ordering::SeqCst);
                    if let Ok(mut guard) = stop_child.try_lock() {
                        let _ = guard.start_kill();
                    }
                }),
                Arc::new(|_| {}),
            ));
            if let Some(mut input) = stdin {
                let pump_channel = channel.clone();
                tokio::spawn(async move {
                    while let Some(item) = input.next().await {
                        match item {
                            Ok(bytes) => {
                                let Some(dest) = child_stdin.as_mut() else {
                                    break;
                                };
                                if dest.write_all(&bytes).await.is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                // The caller's stream failed: surface
                                // that failure as the exec's, like a
                                // transport whose input generator threw.
                                pump_channel.fail(error);
                                return;
                            }
                        }
                    }
                });
            }
            let stdout_channel = channel.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 64 * 1024];
                loop {
                    if stdout_channel.done() {
                        return;
                    }
                    if stdout_channel.stdout_paused() {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        continue;
                    }
                    match child_stdout.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            stdout_channel
                                .push(RawEvent::Stdout(Bytes::copy_from_slice(&buffer[..n])));
                        }
                    }
                }
            });
            let stderr_channel = channel.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 64 * 1024];
                loop {
                    if stderr_channel.done() {
                        return;
                    }
                    match child_stderr.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            stderr_channel
                                .push(RawEvent::Stderr(Bytes::copy_from_slice(&buffer[..n])));
                        }
                    }
                }
            });
            let waiter_channel = channel.clone();
            tokio::spawn(async move {
                let code = {
                    let mut guard = child.lock().await;
                    match guard.wait().await {
                        Ok(status) => status.code().unwrap_or_else(|| {
                            use std::os::unix::process::ExitStatusExt;
                            128 + status.signal().unwrap_or(0)
                        }),
                        Err(_) => 1,
                    }
                };
                waiter_channel.finish(code);
            });
            let state = ChannelStreamState {
                channel,
                failed: false,
            };
            let stream: RawStream = Box::pin(futures_util::stream::unfold(
                state,
                |mut state| async move {
                    match state.channel.next_event().await {
                        Some(event) => Some((Ok(event), state)),
                        None => {
                            if !state.failed
                                && let Some(error) = state.channel.failure()
                            {
                                state.failed = true;
                                return Some((Err(error), state));
                            }
                            None
                        }
                    }
                },
            ));
            Ok(stream)
        })
    }
}

fn local_computer(root: &Path) -> (ExecComputer<LocalExec>, Arc<AtomicBool>) {
    let killed = Arc::new(AtomicBool::new(false));
    (
        ExecComputer::new(
            LocalExec {
                root: root.to_path_buf(),
                killed: killed.clone(),
            },
            "local",
        ),
        killed,
    )
}

async fn collect_events<E: RawExec>(
    computer: &ExecComputer<E>,
    request: &CommandRequest,
    sig: &AbortSignal,
) -> Vec<ProcessEvent> {
    computer
        .execute_stream(&computer_ref(), request, sig)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|item| item.unwrap())
        .collect()
}

fn stdout_text(events: &[ProcessEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            ProcessEvent::Stdout { data } => Some(data.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn local_execute_runs_in_workspace_with_env_and_cwd() {
    let workspace = TempWorkspace::new("exec");
    std::fs::create_dir_all(workspace.path("sub")).unwrap();
    let (computer, _killed) = local_computer(&workspace.root);
    let mut env = std::collections::HashMap::new();
    env.insert("MYVAR".to_owned(), "hello-var".to_owned());
    let request = CommandRequest {
        argv: vec!["printenv".to_owned(), "MYVAR".to_owned()],
        env,
        ..CommandRequest::default()
    };
    let events = collect_events(&computer, &request, &signal()).await;
    assert_eq!(stdout_text(&events), "hello-var\n");
    assert_eq!(events.last(), Some(&ProcessEvent::Exit { code: 0 }));

    let request = CommandRequest {
        argv: vec!["pwd".to_owned()],
        cwd: Some("sub".to_owned()),
        ..CommandRequest::default()
    };
    let events = collect_events(&computer, &request, &signal()).await;
    assert!(stdout_text(&events).contains("/sub"), "{events:?}");
}

#[tokio::test]
async fn local_execute_kills_a_command_that_ignores_term_after_the_grace() {
    let workspace = TempWorkspace::new("term");
    let (computer, _killed) = local_computer(&workspace.root);
    let request = CommandRequest {
        argv: vec![
            "bash".to_owned(),
            "-c".to_owned(),
            "trap '' TERM; echo started; sleep 30".to_owned(),
        ],
        timeout_ms: Some(1_000),
        ..CommandRequest::default()
    };
    let started = std::time::Instant::now();
    let events = collect_events(&computer, &request, &signal()).await;
    let elapsed = started.elapsed();
    assert!(stdout_text(&events).contains("started"), "{events:?}");
    // `timeout` answers 124 when TERM suffices and 137 (128+SIGKILL)
    // when the kill-after had to fire; either way it was the timeout.
    assert!(
        matches!(events.last(), Some(ProcessEvent::Exit { code: 124 | 137 })),
        "{events:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(5_500),
        "kill-after grace: {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
}

#[tokio::test]
async fn local_files_write_list_and_read_roundtrip() {
    let workspace = TempWorkspace::new("files");
    let (computer, _killed) = local_computer(&workspace.root);
    let sig = signal();
    computer
        .write_file(
            &computer_ref(),
            &PortableFile {
                path: "notes.txt".to_owned(),
                content: b"hello notes".to_vec(),
                executable: false,
            },
            &sig,
        )
        .await
        .unwrap();
    computer
        .write_file(
            &computer_ref(),
            &PortableFile {
                path: "sub/run.sh".to_owned(),
                content: b"#!/bin/sh\n".to_vec(),
                executable: true,
            },
            &sig,
        )
        .await
        .unwrap();
    let entries = computer
        .list_files(&computer_ref(), "/", &sig)
        .await
        .unwrap();
    let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, ["notes.txt", "sub"]);
    assert_eq!(entries[0].kind, "file");
    assert_eq!(entries[0].size, 11);
    let sub = computer
        .list_files(&computer_ref(), "sub", &sig)
        .await
        .unwrap();
    assert_eq!(sub.len(), 1);
    assert!(sub[0].executable, "{sub:?}");
    let content = computer
        .read_file(&computer_ref(), "notes.txt", &sig, None)
        .await
        .unwrap();
    assert_eq!(content, b"hello notes");
    let error = computer
        .read_file(&computer_ref(), "notes.txt", &sig, Some(4))
        .await
        .unwrap_err();
    assert!(
        matches!(error, SandboxError::FileTooLarge { max_bytes: 4 }),
        "{error:?}"
    );
    let error = computer
        .read_file(&computer_ref(), "../escape", &sig, None)
        .await
        .unwrap_err();
    assert!(matches!(error, SandboxError::WorkspacePath), "{error:?}");
}

#[tokio::test]
async fn local_export_import_roundtrip_with_skips_and_odd_names() {
    let source = TempWorkspace::new("export-src");
    // 300 characters across segments (one component may not pass 255).
    let long_name = format!("{}0123456789", "ddddddddd/".repeat(29));
    source.write("keep.txt", b"keep me");
    source.write("with\nnewline.txt", b"line end name");
    source.write(&long_name, b"long name");
    source.write("tool.sh", b"#!/bin/sh\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            source.path("tool.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    source.write(".cache/junk.bin", b"junk");
    source.write("app.log", b"log");
    source.write(".browser-profiles/profile/Cache/cachefile", b"cache");
    source.write("sub/dir/data.bin", b"nested");

    let (computer, _killed) = local_computer(&source.root);
    let sig = signal();
    let exported: Vec<PortableFile> = computer
        .export_stream(&computer_ref(), &sig)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|item| item.unwrap())
        .collect();
    let paths: Vec<&str> = exported.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"keep.txt"), "{paths:?}");
    assert!(paths.contains(&"with\nnewline.txt"), "{paths:?}");
    assert!(paths.contains(&long_name.as_str()), "{paths:?}");
    assert!(paths.contains(&"sub/dir/data.bin"), "{paths:?}");
    assert!(!paths.iter().any(|p| p.contains(".cache")), "{paths:?}");
    assert!(!paths.iter().any(|p| p.ends_with(".log")), "{paths:?}");
    assert!(
        !paths.iter().any(|p| p.contains("browser-profiles")),
        "{paths:?}"
    );
    let tool = exported
        .iter()
        .find(|f| f.path == "tool.sh")
        .expect("tool.sh exported");
    assert!(tool.executable);

    let target = TempWorkspace::new("import-dst");
    let (importer, _killed2) = local_computer(&target.root);
    importer
        .import_stream(
            &computer_ref(),
            futures_util::stream::iter(exported.into_iter().map(Ok)),
            &sig,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(target.path("keep.txt")).unwrap(), b"keep me");
    assert_eq!(
        std::fs::read(target.path("with\nnewline.txt")).unwrap(),
        b"line end name"
    );
    assert_eq!(
        std::fs::read(target.path(&long_name)).unwrap(),
        b"long name"
    );
    assert_eq!(
        std::fs::read(target.path("sub/dir/data.bin")).unwrap(),
        b"nested"
    );
    assert!(!target.path(".cache").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(target.path("tool.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "imported executable mode");
    }
}

#[tokio::test]
async fn local_import_skips_left_out_paths_and_refuses_escapes() {
    let target = TempWorkspace::new("import-skip");
    let (computer, _killed) = local_computer(&target.root);
    let sig = signal();
    let files = vec![
        PortableFile {
            path: "ok.txt".to_owned(),
            content: b"ok".to_vec(),
            executable: false,
        },
        PortableFile {
            path: "x.log".to_owned(),
            content: b"log".to_vec(),
            executable: false,
        },
        PortableFile {
            path: "node_modules/pkg/index.js".to_owned(),
            content: b"js".to_vec(),
            executable: false,
        },
    ];
    computer
        .import_stream(
            &computer_ref(),
            futures_util::stream::iter(files.into_iter().map(Ok)),
            &sig,
        )
        .await
        .unwrap();
    assert!(target.path("ok.txt").exists());
    assert!(!target.path("x.log").exists());
    assert!(!target.path("node_modules").exists());

    let escape = vec![PortableFile {
        path: "../evil.txt".to_owned(),
        content: b"evil".to_vec(),
        executable: false,
    }];
    let error = computer
        .import_stream(
            &computer_ref(),
            futures_util::stream::iter(escape.into_iter().map(Ok)),
            &sig,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, SandboxError::WorkspacePath), "{error:?}");
    assert!(!target.path("../evil.txt").exists());
}

#[tokio::test]
async fn local_import_cancelled_midway_ends_the_machine_tar() {
    let target = TempWorkspace::new("import-cancel");
    let (computer, killed) = local_computer(&target.root);
    let controller = AbortController::new();
    let first = PortableFile {
        path: "big.bin".to_owned(),
        content: vec![7u8; 1024 * 1024],
        executable: false,
    };
    let files = futures_util::stream::once(async move { Ok(first) })
        .chain(futures_util::stream::pending())
        .boxed();
    let cref = computer_ref();
    let csig = controller.signal();
    let import = computer.import_stream(&cref, files, &csig);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        controller.abort();
    });
    let started = std::time::Instant::now();
    let result = import.await;
    assert!(result.is_err(), "{result:?}");
    assert!(killed.load(Ordering::SeqCst), "the tar process was stopped");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn local_export_of_a_max_size_file_hashes_equal() {
    let source = TempWorkspace::new("export-big");
    let size = 64 * 1024 * 1024usize;
    {
        let file = std::fs::File::create(source.path("big.bin")).unwrap();
        file.set_len(size as u64).unwrap();
    }
    let (computer, _killed) = local_computer(&source.root);
    let exported: Vec<PortableFile> = computer
        .export_stream(&computer_ref(), &signal())
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|item| item.unwrap())
        .collect();
    assert_eq!(exported.len(), 1);
    assert_eq!(exported[0].content.len(), size);
    let mut hasher = Sha256::new();
    let mut offset = 0;
    while offset < size {
        let n = (1024 * 1024).min(size - offset);
        hasher.update(vec![0u8; n]);
        offset += n;
    }
    assert_eq!(
        Sha256::digest(&exported[0].content).as_slice(),
        hasher.finalize().as_slice()
    );
}

// --- Abandoned machines (sandbox-cleanup.test.ts) ---

struct TestClock {
    start: tokio::time::Instant,
}

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.start.elapsed().as_millis() as i64
    }
    fn monotonic_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

#[derive(Default)]
struct MemoryRecords {
    recorded: Mutex<Vec<(Machine, i64)>>,
    forgotten: Mutex<Vec<Machine>>,
    fail_first_record: AtomicBool,
    record_calls: AtomicU64,
    broken: AtomicBool,
}

#[async_trait::async_trait]
impl AbandonedMachines for MemoryRecords {
    async fn record(&self, machine: &Machine, delete_at_ms: i64) -> Result<(), SandboxError> {
        self.record_calls.fetch_add(1, Ordering::SeqCst);
        if self.broken.load(Ordering::SeqCst) {
            return Err(SandboxError::Other("database unavailable".to_owned()));
        }
        if self.fail_first_record.swap(false, Ordering::SeqCst) {
            return Err(SandboxError::Other("database unavailable".to_owned()));
        }
        self.recorded
            .lock()
            .unwrap()
            .push((machine.clone(), delete_at_ms));
        Ok(())
    }

    async fn forget(&self, machine: &Machine) {
        self.forgotten.lock().unwrap().push(machine.clone());
    }
}

fn machine() -> Machine {
    Machine {
        provider: "fake".to_owned(),
        machine_id: "machine-1".to_owned(),
        home_key: None,
    }
}

async fn drive_until_done<Fut: std::future::Future>(fut: Fut) -> Fut::Output {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            output = &mut fut => break output,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                tokio::time::advance(Duration::from_secs(1)).await;
            }
        }
    }
}

#[tokio::test]
async fn cleanup_retries_a_failed_delete_and_records_nothing_on_success() {
    tokio::time::pause();
    let clock = TestClock {
        start: tokio::time::Instant::now(),
    };
    let concrete = Arc::new(MemoryRecords::default());
    let records: Arc<dyn AbandonedMachines> = concrete.clone();
    let calls = Arc::new(AtomicU64::new(0));
    let seen = calls.clone();
    let delete = move |_signal: AbortSignal, _timeout: Duration| {
        let seen = seen.clone();
        async move {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(SandboxError::Other("connection reset".to_owned()))
            } else {
                Ok(())
            }
        }
    };
    drive_until_done(abandoned::delete_unreferenced(
        Some(&records),
        &machine(),
        &clock,
        delete,
    ))
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(concrete.forgotten.lock().unwrap().len(), 1);
    assert!(concrete.recorded.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cleanup_gives_up_after_four_tries_and_hands_the_machine_back_due_now() {
    tokio::time::pause();
    let clock = TestClock {
        start: tokio::time::Instant::now(),
    };
    let concrete = Arc::new(MemoryRecords::default());
    let records: Arc<dyn AbandonedMachines> = concrete.clone();
    let calls = Arc::new(AtomicU64::new(0));
    let seen = calls.clone();
    let delete = move |_signal: AbortSignal, _timeout: Duration| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            Err(SandboxError::Other("connection reset".to_owned()))
        }
    };
    drive_until_done(abandoned::delete_unreferenced(
        Some(&records),
        &machine(),
        &clock,
        delete,
    ))
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let recorded = concrete.recorded.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, machine());
    // Due at once when the tries ended, not the creator's allowance.
    assert!(recorded[0].1 <= 20_000, "due at {} ms", recorded[0].1);
}

#[tokio::test]
async fn cleanup_stops_waiting_at_its_budget_for_a_delete_that_never_settles() {
    tokio::time::pause();
    let clock = TestClock {
        start: tokio::time::Instant::now(),
    };
    let calls = Arc::new(AtomicU64::new(0));
    let seen = calls.clone();
    let delete = move |_signal: AbortSignal, _timeout: Duration| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            futures_util::future::pending().await
        }
    };
    drive_until_done(abandoned::delete_unreferenced(
        None,
        &machine(),
        &clock,
        delete,
    ))
    .await;
    assert!(
        clock.now_ms() >= 20_000 && clock.now_ms() <= 21_000,
        "elapsed {} ms",
        clock.now_ms()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cleanup_records_due_times_with_the_margin_and_retries_writes() {
    tokio::time::pause();
    let clock = TestClock {
        start: tokio::time::Instant::now(),
    };
    let concrete = Arc::new(MemoryRecords::default());
    let records: Arc<dyn AbandonedMachines> = concrete.clone();
    concrete.fail_first_record.store(true, Ordering::SeqCst);
    abandoned::record_unreferenced_machine(Some(&records), &machine(), START_MS, &clock).await;
    assert_eq!(concrete.record_calls.load(Ordering::SeqCst), 2);
    let recorded = concrete.recorded.lock().unwrap();
    assert_eq!(recorded[0].1, START_MS + 60_000);
}

#[tokio::test]
async fn cleanup_never_fails_even_when_records_cannot_be_written() {
    tokio::time::pause();
    let clock = TestClock {
        start: tokio::time::Instant::now(),
    };
    let concrete = Arc::new(MemoryRecords {
        broken: AtomicBool::new(true),
        ..MemoryRecords::default()
    });
    let records: Arc<dyn AbandonedMachines> = concrete.clone();
    abandoned::record_unreferenced_machine(Some(&records), &machine(), START_MS, &clock).await;
    let fail = |_signal: AbortSignal, _timeout: Duration| async {
        Err(SandboxError::Other("connection reset".to_owned()))
    };
    drive_until_done(abandoned::delete_unreferenced(
        Some(&records),
        &machine(),
        &clock,
        fail,
    ))
    .await;
    let ok = |_signal: AbortSignal, _timeout: Duration| async { Ok(()) };
    drive_until_done(abandoned::delete_unreferenced(
        Some(&records),
        &machine(),
        &clock,
        ok,
    ))
    .await;
}

// --- Provider choosing and factory (sandbox-provider-env.test.ts, sandbox-factory.test.ts) ---

fn source(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn resolve_provider_defaults_and_fallbacks() {
    assert_eq!(resolve_sandbox_provider(&source(&[])), "docker");
    assert_eq!(
        resolve_sandbox_provider(&source(&[("SANDBOX_PROVIDER", "  ")])),
        "none"
    );
    assert_eq!(
        resolve_sandbox_provider(&source(&[("SANDBOX_PROVIDER", "none")])),
        "none"
    );
    assert_eq!(
        resolve_sandbox_provider(&source(&[("SANDBOX_PROVIDER", "bogus")])),
        "bogus"
    );
    // Missing required key falls back to none.
    assert_eq!(
        resolve_sandbox_provider(&source(&[("SANDBOX_PROVIDER", "e2b")])),
        "none"
    );
    assert_eq!(
        resolve_sandbox_provider(&source(&[
            ("SANDBOX_PROVIDER", "e2b"),
            ("E2B_API_KEY", "k"),
        ])),
        "e2b"
    );
    // Railway needs both credentials and an environment.
    assert_eq!(
        resolve_sandbox_provider(&source(&[
            ("SANDBOX_PROVIDER", "railway"),
            ("RAILWAY_SANDBOX_API_TOKEN", "t"),
        ])),
        "none"
    );
    // Kubernetes needs no provider key.
    assert_eq!(
        resolve_sandbox_provider(&source(&[("SANDBOX_PROVIDER", "kubernetes")])),
        "kubernetes"
    );
    // Incus needs address and client certificate.
    assert_eq!(
        resolve_sandbox_provider(&source(&[
            ("SANDBOX_PROVIDER", "incus"),
            ("INCUS_SANDBOX_URL", "https://x"),
        ])),
        "none"
    );
    // Production docker without a supervisor token falls back.
    assert_eq!(
        resolve_sandbox_provider(&source(&[
            ("SANDBOX_PROVIDER", "docker"),
            ("NODE_ENV", "production"),
        ])),
        "none"
    );
    assert_eq!(
        resolve_sandbox_provider(&source(&[
            ("SANDBOX_PROVIDER", "docker"),
            ("NODE_ENV", "production"),
            ("SANDBOX_SUPERVISOR_TOKEN", "tok"),
        ])),
        "docker"
    );
}

#[test]
fn provider_options_from_env_loads_host_and_kind_settings() {
    let options = sandbox_provider_options_from_env(&source(&[
        ("SANDBOX_HOST_URL", "https://host.example"),
        ("SANDBOX_HOST_TOKEN", "host-tok"),
        ("E2B_API_KEY", "e2b-key"),
        ("INCUS_SANDBOX_CLIENT_CERT", "cert\\nline"),
        ("KUBERNETES_SANDBOX_READY_TIMEOUT_MS", "45000"),
    ]))
    .unwrap();
    assert_eq!(
        options.host_computer_url.as_deref(),
        Some("https://host.example")
    );
    assert_eq!(options.host_computer_token.as_deref(), Some("host-tok"));
    assert_eq!(options.e2b_api_key.as_deref(), Some("e2b-key"));
    assert_eq!(options.incus_client_cert.as_deref(), Some("cert\nline"));
    assert_eq!(options.kubernetes_ready_timeout_ms, Some(45_000));
    let error = sandbox_provider_options_from_env(&source(&[(
        "KUBERNETES_SANDBOX_READY_TIMEOUT_MS",
        "soon",
    )]))
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("KUBERNETES_SANDBOX_READY_TIMEOUT_MS"),
        "{error}"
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

fn services(access_token: Option<String>) -> ProviderServices {
    ProviderServices {
        reference_in_use: Arc::new(NoopReferenceInUse),
        on_unsafe_stop: Arc::new(NoopOnUnsafeStop),
        abandoned: Arc::new(MemoryRecords::default()),
        clock: Arc::new(FakeClock::default()),
        access_token,
    }
}

#[tokio::test]
async fn factory_refuses_unknown_kinds_by_the_ts_text() {
    let svc = services(None);
    let error = make("bogus", &SandboxProviderOptions::default(), &svc)
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Unknown SANDBOX_PROVIDER \"bogus\". Use {}.",
            KNOWN_KINDS.join(" | ")
        )
    );
    let empty = make("", &SandboxProviderOptions::default(), &svc)
        .unwrap()
        .unwrap();
    assert_eq!(empty.kind(), "none");
}

#[tokio::test]
async fn factory_boots_none_naming_the_missing_variable() {
    let svc = services(None);
    let provider = make("e2b", &SandboxProviderOptions::default(), &svc)
        .unwrap()
        .unwrap();
    assert_eq!(provider.kind(), "none");
    let ctx = rakazo_adapters::types::AdapterContext::new("op-1", "space-1", "user-1");
    let error = provider
        .provision(
            rakazo_adapters::computers::ProvisionRequest {
                bot_id: "b".to_owned(),
                home_path: "/tmp".to_owned(),
                ..Default::default()
            },
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("E2B_API_KEY"), "{error}");
    assert!(
        error.to_string().contains("SANDBOX_PROVIDER=e2b"),
        "{error}"
    );

    // A signed-in token does not stand in for e2b's key.
    let signed = services(Some("fake-token".to_owned()));
    let provider = make("e2b", &SandboxProviderOptions::default(), &signed)
        .unwrap()
        .unwrap();
    assert_eq!(provider.kind(), "none");
}

#[test]
fn every_known_kind_resolves_through_create() {
    for kind in KNOWN_KINDS {
        assert!(
            create(kind, &SandboxProviderOptions::default()).is_ok(),
            "{kind}"
        );
    }
    assert!(descriptor("fake").is_some());
}

// --- Base snapshot (computer-base-snapshot.ts) ---

#[derive(Default)]
struct FakeClock {
    now: Mutex<i64>,
}

impl FakeClock {
    fn advance(&self, ms: i64) {
        *self.now.lock().unwrap() += ms;
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        *self.now.lock().unwrap()
    }
    fn monotonic_ms(&self) -> u64 {
        *self.now.lock().unwrap() as u64
    }
}

#[test]
fn snapshot_name_is_the_setup_hash_prefix() {
    let mut hasher = Sha256::new();
    hasher.update("setup-a\0setup-b");
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        computer_snapshot_name(&["setup-a".to_owned(), "setup-b".to_owned()]),
        format!("rakazo-computer-{}", &hex[..12])
    );
}

#[tokio::test]
async fn snapshot_builds_once_then_reports_ready_without_looking_again() {
    let clock = Arc::new(FakeClock::default());
    let builds = Arc::new(AtomicU64::new(0));
    let seen = builds.clone();
    let cache = BaseSnapshotCache::new(
        "fake",
        "rakazo-computer-test",
        Arc::new(move || {
            let seen = seen.clone();
            Box::pin(async move {
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }),
        true,
        clock.clone() as Arc<dyn Clock>,
    );
    let sig = signal();
    let lookups = Arc::new(AtomicU64::new(0));
    let seen = lookups.clone();
    let first = cache
        .current(&sig, move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(BaseSnapshotStatus::Absent)
            }
        })
        .await
        .unwrap();
    assert_eq!(first, None, "a start never waits for the build");
    // Let the spawned build land.
    for _ in 0..200 {
        if builds.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let ready = cache
            .current(&sig, || async {
                panic!("no lookup once ready");
                #[allow(unreachable_code)]
                Ok(BaseSnapshotStatus::Absent)
            })
            .await
            .unwrap();
        if ready.is_some() {
            assert_eq!(ready.as_deref(), Some("rakazo-computer-test"));
            break;
        }
    }
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn snapshot_saving_and_failed_lookup_wait_a_minute_before_looking_again() {
    let clock = Arc::new(FakeClock::default());
    let cache = BaseSnapshotCache::new(
        "fake",
        "rakazo-computer-test",
        Arc::new(|| Box::pin(async { Ok(()) })),
        true,
        clock.clone() as Arc<dyn Clock>,
    );
    let sig = signal();
    let lookups = Arc::new(AtomicU64::new(0));
    let seen = lookups.clone();
    let lookup = move || {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok::<BaseSnapshotStatus, SandboxError>(BaseSnapshotStatus::Saving)
        }
    };
    assert_eq!(cache.current(&sig, &lookup).await.unwrap(), None);
    assert_eq!(cache.current(&sig, &lookup).await.unwrap(), None);
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    clock.advance(61_000);
    assert_eq!(cache.current(&sig, &lookup).await.unwrap(), None);
    assert_eq!(lookups.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn snapshot_failed_build_waits_before_retrying_and_lost_rebuilds() {
    let clock = Arc::new(FakeClock::default());
    let builds = Arc::new(AtomicU64::new(0));
    let seen = builds.clone();
    let cache = BaseSnapshotCache::new(
        "fake",
        "rakazo-computer-test",
        Arc::new(move || {
            let seen = seen.clone();
            Box::pin(async move {
                seen.fetch_add(1, Ordering::SeqCst);
                Err(SandboxError::Other("build broke".to_owned()))
            })
        }),
        false,
        clock.clone() as Arc<dyn Clock>,
    );
    let sig = signal();
    let absent = || async { Ok(BaseSnapshotStatus::Absent) };
    assert_eq!(cache.current(&sig, absent).await.unwrap(), None);
    for _ in 0..200 {
        if builds.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
    // Within the retry wait, no new build starts.
    assert_eq!(cache.current(&sig, absent).await.unwrap(), None);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    clock.advance(16 * 60_000);
    assert_eq!(cache.current(&sig, absent).await.unwrap(), None);
    for _ in 0..200 {
        if builds.load(Ordering::SeqCst) > 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(builds.load(Ordering::SeqCst), 2, "retry after the wait");
    cache.lost();
}

#[tokio::test]
async fn snapshot_lookup_error_propagates_only_when_the_caller_aborted() {
    let clock = Arc::new(FakeClock::default());
    let cache = BaseSnapshotCache::new(
        "fake",
        "rakazo-computer-test",
        Arc::new(|| Box::pin(async { Ok(()) })),
        true,
        clock.clone() as Arc<dyn Clock>,
    );
    let failing = || async { Err(SandboxError::Other("lookup broke".to_owned())) };
    assert_eq!(cache.current(&signal(), failing).await.unwrap(), None);
    clock.advance(61_000);
    let controller = AbortController::new();
    controller.abort();
    let error = cache
        .current(&controller.signal(), failing)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "lookup broke");
}

// --- Save rules spot checks (workspace-save-policy.ts) ---

#[test]
fn save_rules_skip_caches_logs_and_browser_residue_only() {
    assert!(should_skip_portable_workspace_file(".cache/x", false));
    assert!(should_skip_portable_workspace_file(
        "a/node_modules/pkg/index.js",
        false
    ));
    assert!(should_skip_portable_workspace_file("app.log", false));
    assert!(!should_skip_portable_workspace_file("app.log", true));
    assert!(should_skip_portable_workspace_file("core.1234", false));
    assert!(!should_skip_portable_workspace_file("coreutils", false));
    assert!(should_skip_portable_workspace_file(
        ".browser-profiles/p/Cache",
        false
    ));
    assert!(should_skip_portable_workspace_file(
        ".browser-profiles/p/Cache/x",
        false
    ));
    assert!(should_skip_portable_workspace_file(
        ".browser-profiles/p/lock",
        false
    ));
    assert!(!should_skip_portable_workspace_file(
        ".browser-profiles/p/lock/x",
        false
    ));
    assert!(should_skip_portable_workspace_file(
        "go/pkg/mod/cache",
        false
    ));
    assert!(!should_skip_portable_workspace_file(
        "x/go/pkg/mod/cache",
        false
    ));
    assert!(!should_skip_portable_workspace_file("notes.txt", false));
    assert!(!should_skip_portable_workspace_file(
        ".config/browser/Settings",
        false
    ));
    let command = workspace_save_find_command();
    assert!(command.starts_with("sh -c '"), "{command}");
    assert!(command.contains("workspace-save"), "{command}");
    assert!(command.contains("CACHEDIR.TAG"), "{command}");
}
