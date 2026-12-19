//! Commands, files and workspace transfer for a computer that only
//! offers one raw "execute" call (TS `exec-computer.ts`): the
//! [`RawExecChannel`] every transport feeds (timeout and abort stop
//! messages, stdout backpressure), and [`ExecComputer`] over any
//! [`RawExec`] transport.

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};

use crate::computers::{
    CommandRequest, ComputerFileEntry, ComputerRef, PortableFile, ProcessEvent, SandboxError,
};
use crate::types::AbortSignal;

use super::{ByteStream, RawEvent, RawExec, RawStream, Utf8StreamDecoder};

use super::workspace_shell::{
    FIND_ENTRY_FORMAT, WORKSPACE, normalize_workspace_path, parse_find_entries, shell_quote,
    should_skip_portable_workspace_file, workspace_cwd, workspace_path, workspace_relative_path,
    workspace_save_find_command,
};

/// The published computer image's workspace (TS `WORKSPACE`).
pub const COMPUTER_IMAGE_WORKSPACE: &str = WORKSPACE;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// How long the `timeout` wrapper waits after SIGTERM before it
/// kills the command's process group.
pub const COMMAND_KILL_AFTER_MS: u64 = 5_000;
const BULK_TRANSFER_TIMEOUT_MS: u64 = 30 * 60_000;
const PREPARE_COMPUTER_IMAGE_DESKTOP: &str = "missing=\"\"\n\
for command in python3 flock Xvfb xdpyinfo x11vnc fluxbox xdotool wmctrl xterm websockify; do command -v \"$command\" >/dev/null 2>&1 || missing=\"$missing $command\"; done\n\
if ! command -v scrot >/dev/null 2>&1 && ! command -v import >/dev/null 2>&1; then missing=\"$missing scrot-or-import\"; fi\n\
if [ ! -d /usr/share/novnc ] && [ ! -d /opt/noVNC ]; then missing=\"$missing novnc\"; fi\n\
if [ -n \"$missing\" ]; then echo \"computer image is missing required desktop tools:$missing\" >&2; exit 1; fi";

/// What a finished command with collected output carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectedOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// What [`ExecComputer::run`] carries: output decoded as UTF-8.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

enum CollectError {
    TooLarge { stdout_bytes: usize },
    Sandbox(SandboxError),
}

/// Commands, files and workspace transfer for a computer started
/// from the published computer image, over any exec transport.
/// Providers supply the transport and the machine lifecycle.
pub struct ExecComputer<E: RawExec> {
    exec: E,
    label: String,
}

impl<E: RawExec> ExecComputer<E> {
    pub fn new(exec: E, label: &str) -> Self {
        Self {
            exec,
            label: label.to_owned(),
        }
    }

    pub async fn prepare(
        &self,
        computer: &ComputerRef,
        signal: &AbortSignal,
    ) -> Result<(), SandboxError> {
        let command = [
            "set -eu".to_owned(),
            format!(
                "mkdir -p -- {} {}",
                shell_quote(WORKSPACE),
                shell_quote(&format!("{WORKSPACE}/.browser-profiles"))
            ),
            PREPARE_COMPUTER_IMAGE_DESKTOP.to_owned(),
        ]
        .join("\n");
        let result = self
            .run(
                computer,
                vec!["bash".to_owned(), "-c".to_owned(), command],
                signal,
                Some(Duration::from_millis(300_000)),
            )
            .await?;
        if result.code != 0 {
            let message = if result.stderr.is_empty() {
                format!("could not prepare {} computer", self.label)
            } else {
                result.stderr
            };
            return Err(SandboxError::Other(message));
        }
        Ok(())
    }

    /// Runs a command, decoding each stream as UTF-8 across pieces;
    /// the decoder's rest comes before the exit event. A signal
    /// already fired yields the aborted command's events and sends
    /// nothing.
    pub fn execute_stream<'a>(
        &'a self,
        computer: &ComputerRef,
        request: &CommandRequest,
        signal: &AbortSignal,
    ) -> Pin<Box<dyn Stream<Item = Result<ProcessEvent, SandboxError>> + Send + 'a>> {
        let aborted = signal.is_aborted();
        let state = ExecState {
            phase: if aborted { Phase::Done } else { Phase::Start },
            computer: computer.clone(),
            request: request.clone(),
            signal: signal.clone(),
            exec: &self.exec,
            raw: None,
            stdout_decoder: Utf8StreamDecoder::default(),
            stderr_decoder: Utf8StreamDecoder::default(),
            pending: if aborted {
                aborted_events().into_iter().collect()
            } else {
                VecDeque::new()
            },
        };
        let stream =
            futures_util::stream::unfold(state, |mut state: ExecState<'_, E>| async move {
                loop {
                    if let Some(event) = state.pending.pop_front() {
                        return Some((Ok(event), state));
                    }
                    match state.phase {
                        Phase::Start => {
                            state.phase = Phase::Running;
                            let timeout_ms =
                                crate::paired_computer::protocol::bounded_command_timeout_ms(
                                    state.request.timeout_ms.map(|v| v as i64),
                                );
                            let argv = match command_request_argv(&state.request, timeout_ms) {
                                Ok(argv) => argv,
                                Err(error) => {
                                    state.phase = Phase::Done;
                                    return Some((Err(error), state));
                                }
                            };
                            let timeout = Duration::from_millis(timeout_ms);
                            let pty = state.request.pty;
                            match state
                                .exec
                                .exec(&state.computer, argv, None, timeout, pty, &state.signal)
                                .await
                            {
                                Ok(raw) => state.raw = Some(raw),
                                Err(error) => {
                                    state.phase = Phase::Done;
                                    return Some((Err(error), state));
                                }
                            }
                        }
                        Phase::Running => {
                            let raw = state.raw.as_mut().expect("running has a stream");
                            match raw.next().await {
                                Some(Ok(RawEvent::Stdout(data))) => {
                                    let text = state.stdout_decoder.push(&data, false);
                                    if !text.is_empty() {
                                        return Some((
                                            Ok(ProcessEvent::Stdout { data: text }),
                                            state,
                                        ));
                                    }
                                }
                                Some(Ok(RawEvent::Stderr(data))) => {
                                    let text = state.stderr_decoder.push(&data, false);
                                    if !text.is_empty() {
                                        return Some((
                                            Ok(ProcessEvent::Stderr { data: text }),
                                            state,
                                        ));
                                    }
                                }
                                Some(Ok(RawEvent::Exit(code))) => {
                                    let stdout_tail = state.stdout_decoder.finish();
                                    let stderr_tail = state.stderr_decoder.finish();
                                    if !stdout_tail.is_empty() {
                                        state
                                            .pending
                                            .push_back(ProcessEvent::Stdout { data: stdout_tail });
                                    }
                                    if !stderr_tail.is_empty() {
                                        state
                                            .pending
                                            .push_back(ProcessEvent::Stderr { data: stderr_tail });
                                    }
                                    state.pending.push_back(ProcessEvent::Exit { code });
                                    state.phase = Phase::Done;
                                }
                                Some(Err(error)) => {
                                    state.phase = Phase::Done;
                                    return Some((Err(error), state));
                                }
                                None => return None,
                            }
                        }
                        Phase::Done => return None,
                    }
                }
            });
        Box::pin(stream)
    }

    pub async fn list_files(
        &self,
        computer: &ComputerRef,
        directory: &str,
        signal: &AbortSignal,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        let relative = workspace_relative_path(WORKSPACE, directory)?;
        let target = workspace_path(WORKSPACE, &relative)?;
        let result = self
            .run(
                computer,
                vec![
                    "find".to_owned(),
                    target,
                    "-mindepth".to_owned(),
                    "1".to_owned(),
                    "-maxdepth".to_owned(),
                    "1".to_owned(),
                    "-printf".to_owned(),
                    FIND_ENTRY_FORMAT.to_owned(),
                ],
                signal,
                None,
            )
            .await?;
        if result.code != 0 {
            let message = if result.stderr.is_empty() {
                "could not list computer files".to_owned()
            } else {
                result.stderr
            };
            return Err(SandboxError::Other(message));
        }
        let mut entries = Vec::new();
        for entry in parse_find_entries(&result.stdout)? {
            if entry.kind != 'd' && entry.kind != 'f' {
                continue;
            }
            let joined = if relative.is_empty() {
                entry.path.clone()
            } else {
                format!("{relative}/{}", entry.path)
            };
            entries.push(ComputerFileEntry {
                path: normalize_workspace_path(&joined)?,
                kind: if entry.kind == 'd' { "dir" } else { "file" }.to_owned(),
                size: entry.size,
                executable: entry.kind == 'f' && entry.mode & 0o111 != 0,
            });
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(entries)
    }

    pub async fn read_file(
        &self,
        computer: &ComputerRef,
        file_path: &str,
        signal: &AbortSignal,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        let target = workspace_path(WORKSPACE, file_path)?;
        let max_bytes = max_bytes.unwrap_or(MAX_FILE_BYTES);
        let size = self
            .run(
                computer,
                vec![
                    "stat".to_owned(),
                    "-c".to_owned(),
                    "%s".to_owned(),
                    "--".to_owned(),
                    target.clone(),
                ],
                signal,
                None,
            )
            .await?;
        if size.code != 0 {
            let message = if size.stderr.is_empty() {
                "could not inspect computer file".to_owned()
            } else {
                size.stderr
            };
            return Err(SandboxError::Other(message));
        }
        let declared: u64 = size.stdout.trim().parse().unwrap_or(0);
        if declared > max_bytes {
            return Err(SandboxError::FileTooLarge { max_bytes });
        }
        let result = self
            .collect_capped(
                computer,
                vec!["cat".to_owned(), "--".to_owned(), target],
                signal,
                max_bytes + 1,
                None,
                None,
            )
            .await
            .map_err(|error| match error {
                // The file grew after its size was checked.
                // Diagnostics alone are a failed read.
                CollectError::TooLarge { stdout_bytes } if stdout_bytes > max_bytes as usize => {
                    SandboxError::FileTooLarge { max_bytes }
                }
                CollectError::TooLarge { .. } => {
                    SandboxError::Other(format!("{} command output is too large", self.label))
                }
                CollectError::Sandbox(error) => error,
            })?;
        if result.code != 0 {
            let message = String::from_utf8_lossy(&result.stderr).into_owned();
            return Err(SandboxError::Other(if message.is_empty() {
                "could not read computer file".to_owned()
            } else {
                message
            }));
        }
        if result.stdout.len() as u64 > max_bytes {
            return Err(SandboxError::FileTooLarge { max_bytes });
        }
        Ok(result.stdout)
    }

    pub async fn write_file(
        &self,
        computer: &ComputerRef,
        file: &PortableFile,
        signal: &AbortSignal,
    ) -> Result<(), SandboxError> {
        let target = workspace_path(WORKSPACE, &file.path)?;
        let command = vec![
            "bash".to_owned(),
            "-c".to_owned(),
            [
                "set -eu",
                "target=\"$1\"",
                "mode=\"$2\"",
                "directory=$(dirname -- \"$target\")",
                "mkdir -p -- \"$directory\"",
                "temporary=$(mktemp \"$directory/.rakazo-write.XXXXXX\")",
                "trap 'rm -f -- \"$temporary\"' EXIT",
                "cat >\"$temporary\"",
                "chmod \"$mode\" -- \"$temporary\"",
                "mv -f -- \"$temporary\" \"$target\"",
                "trap - EXIT",
            ]
            .join("\n"),
            "rakazo-write".to_owned(),
            target,
            if file.executable { "700" } else { "600" }.to_owned(),
        ];
        let content = Bytes::copy_from_slice(&file.content);
        let stdin: ByteStream = Box::pin(futures_util::stream::once(async move { Ok(content) }));
        let result = self
            .collect_capped(computer, command, signal, 1024 * 1024, Some(stdin), None)
            .await
            .map_err(|error| self.collect_public_error(error))?;
        if result.code != 0 {
            let message = String::from_utf8_lossy(&result.stderr).into_owned();
            return Err(SandboxError::Other(if message.is_empty() {
                "could not write computer file".to_owned()
            } else {
                message
            }));
        }
        Ok(())
    }

    /// Streams the whole home as portable files from one tar exec.
    /// The caller quiesces the desktop browsers first so profile
    /// databases are consistent.
    pub fn export_stream<'a>(
        &'a self,
        computer: &ComputerRef,
        signal: &AbortSignal,
    ) -> Pin<Box<dyn Stream<Item = Result<PortableFile, SandboxError>> + Send + 'a>> {
        let state = ExportState {
            phase: ExportPhase::Listing,
            computer: computer.clone(),
            signal: signal.clone(),
            exec_computer: self,
            names: Vec::new(),
            list_path: String::new(),
            reader: super::tar_stream::TarReader::new(MAX_FILE_BYTES),
            raw: None,
            code: 1,
            stderr: String::new(),
            failed: None,
            pending: VecDeque::new(),
        };
        Box::pin(futures_util::stream::unfold(
            state,
            |mut state| async move {
                loop {
                    if let Some(file) = state.pending.pop_front() {
                        return Some((Ok(file), state));
                    }
                    match state.phase {
                        ExportPhase::Listing => {
                            state.phase = ExportPhase::Staging;
                            let listing_argv = vec![
                                "bash".to_owned(),
                                "-c".to_owned(),
                                format!(
                                    "cd {} && {} -printf '%P\\0'",
                                    shell_quote(WORKSPACE),
                                    workspace_save_find_command()
                                ),
                            ];
                            match state
                                .exec_computer
                                .run(&state.computer, listing_argv, &state.signal, None)
                                .await
                            {
                                Ok(listing) if listing.code == 0 => {
                                    state.names = listing
                                        .stdout
                                        .split('\0')
                                        .filter(|name| {
                                            !name.is_empty()
                                                && !should_skip_portable_workspace_file(name, false)
                                        })
                                        .map(str::to_owned)
                                        .collect();
                                    if state.names.is_empty() {
                                        return None;
                                    }
                                }
                                Ok(listing) => {
                                    let message = if listing.stderr.is_empty() {
                                        "could not list computer workspace".to_owned()
                                    } else {
                                        listing.stderr
                                    };
                                    state.phase = ExportPhase::Done;
                                    return Some((Err(SandboxError::Other(message)), state));
                                }
                                Err(error) => {
                                    state.phase = ExportPhase::Done;
                                    return Some((Err(error), state));
                                }
                            }
                        }
                        ExportPhase::Staging => {
                            state.phase = ExportPhase::Tarring;
                            state.list_path = format!("/tmp/rakazo-workspace-{}", random_id());
                            let list = Bytes::copy_from_slice(
                                state
                                    .names
                                    .iter()
                                    .map(|name| format!("{name}\0"))
                                    .collect::<String>()
                                    .as_bytes(),
                            );
                            let stdin: ByteStream =
                                Box::pin(futures_util::stream::once(async move { Ok(list) }));
                            let staged = state
                                .exec_computer
                                .collect_capped(
                                    &state.computer,
                                    vec![
                                        "bash".to_owned(),
                                        "-c".to_owned(),
                                        "umask 077; cat > \"$1\"".to_owned(),
                                        "rakazo-export-list".to_owned(),
                                        state.list_path.clone(),
                                    ],
                                    &state.signal,
                                    1024 * 1024,
                                    Some(stdin),
                                    Some(Duration::from_millis(BULK_TRANSFER_TIMEOUT_MS)),
                                )
                                .await;
                            match staged {
                                Ok(done) if done.code == 0 => {
                                    let tar_argv = with_timeout(
                                        vec![
                                            "tar".to_owned(),
                                            "--format=pax".to_owned(),
                                            "--hard-dereference".to_owned(),
                                            "-c".to_owned(),
                                            "-C".to_owned(),
                                            WORKSPACE.to_owned(),
                                            "--null".to_owned(),
                                            "--no-recursion".to_owned(),
                                            "-T".to_owned(),
                                            state.list_path.clone(),
                                            "-f".to_owned(),
                                            "-".to_owned(),
                                        ],
                                        BULK_TRANSFER_TIMEOUT_MS,
                                    );
                                    match state
                                        .exec_computer
                                        .exec
                                        .exec(
                                            &state.computer,
                                            tar_argv,
                                            None,
                                            Duration::from_millis(BULK_TRANSFER_TIMEOUT_MS),
                                            false,
                                            &state.signal,
                                        )
                                        .await
                                    {
                                        Ok(raw) => state.raw = Some(raw),
                                        Err(error) => {
                                            state.phase = ExportPhase::Cleanup;
                                            state.failed = Some(error);
                                        }
                                    }
                                }
                                Ok(done) => {
                                    let message =
                                        String::from_utf8_lossy(&done.stderr).into_owned();
                                    state.phase = ExportPhase::Cleanup;
                                    state.failed =
                                        Some(SandboxError::Other(if message.is_empty() {
                                            "could not stage workspace file list".to_owned()
                                        } else {
                                            message
                                        }));
                                }
                                Err(error) => {
                                    state.phase = ExportPhase::Cleanup;
                                    state.failed =
                                        Some(state.exec_computer.collect_public_error(error));
                                }
                            }
                        }
                        ExportPhase::Tarring => {
                            match state.raw.as_mut().expect("tarring").next().await {
                                Some(Ok(RawEvent::Exit(code))) => {
                                    state.code = code;
                                    state.phase = ExportPhase::Cleanup;
                                }
                                Some(Ok(RawEvent::Stderr(data))) => {
                                    state.stderr.push_str(&String::from_utf8_lossy(&data));
                                }
                                Some(Ok(RawEvent::Stdout(data))) => match state.reader.push(data) {
                                    Ok(files) => {
                                        if state.signal.is_aborted() {
                                            state.phase = ExportPhase::Cleanup;
                                            return Some((
                                                Err(SandboxError::Other(
                                                    "command aborted".to_owned(),
                                                )),
                                                state,
                                            ));
                                        }
                                        state.pending.extend(files);
                                    }
                                    Err(error) => {
                                        state.phase = ExportPhase::Cleanup;
                                        return Some((Err(error), state));
                                    }
                                },
                                Some(Err(error)) => {
                                    state.phase = ExportPhase::Cleanup;
                                    return Some((Err(error), state));
                                }
                                None => {
                                    state.phase = ExportPhase::Cleanup;
                                }
                            }
                        }
                        ExportPhase::Cleanup => {
                            state.phase = ExportPhase::Done;
                            let controller = crate::types::AbortController::new();
                            let cleanup_signal = controller.signal();
                            let aborter = controller.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_secs(10)).await;
                                aborter.abort();
                            });
                            let _ = state
                                .exec_computer
                                .run(
                                    &state.computer,
                                    vec![
                                        "rm".to_owned(),
                                        "-f".to_owned(),
                                        "--".to_owned(),
                                        state.list_path.clone(),
                                    ],
                                    &cleanup_signal,
                                    Some(Duration::from_secs(10)),
                                )
                                .await;
                            if let Some(error) = state.failed.take() {
                                return Some((Err(error), state));
                            }
                            if state.code != 0 {
                                let message = if state.stderr.is_empty() {
                                    "could not export computer workspace".to_owned()
                                } else {
                                    std::mem::take(&mut state.stderr)
                                };
                                return Some((Err(SandboxError::Other(message)), state));
                            }
                            match state.reader.finish() {
                                Ok(()) => return None,
                                Err(error) => return Some((Err(error), state)),
                            }
                        }
                        ExportPhase::Done => return None,
                    }
                }
            },
        ))
    }

    /// Extracts one tar stream into the workspace. Left-out paths
    /// are skipped; each kept path is checked to stay inside the
    /// workspace before its bytes are fed.
    pub async fn import_stream<S>(
        &self,
        computer: &ComputerRef,
        files: S,
        signal: &AbortSignal,
    ) -> Result<(), SandboxError>
    where
        S: Stream<Item = Result<PortableFile, SandboxError>> + Send + Unpin + 'static,
    {
        let archive = futures_util::stream::unfold(
            ImportState {
                files: Box::pin(files),
                signal: signal.clone(),
                chunks: VecDeque::new(),
                ended: false,
            },
            |mut state: ImportState<S>| async move {
                loop {
                    if let Some(chunk) = state.chunks.pop_front() {
                        return Some((Ok(chunk), state));
                    }
                    if state.ended {
                        return None;
                    }
                    match state.files.next().await {
                        Some(Err(error)) => {
                            state.ended = true;
                            return Some((Err(error), state));
                        }
                        Some(Ok(file)) => {
                            if should_skip_portable_workspace_file(&file.path, false) {
                                continue;
                            }
                            if state.signal.is_aborted() {
                                state.ended = true;
                                return Some((
                                    Err(SandboxError::Other("command aborted".to_owned())),
                                    state,
                                ));
                            }
                            if let Err(error) = workspace_path(WORKSPACE, &file.path) {
                                state.ended = true;
                                return Some((Err(error), state));
                            }
                            match normalize_workspace_path(&file.path) {
                                Ok(name) => {
                                    state.chunks.extend(super::tar_stream::encode_tar_entry(
                                        &name,
                                        &file.content,
                                        file.executable,
                                    ));
                                }
                                Err(error) => {
                                    state.ended = true;
                                    return Some((Err(error), state));
                                }
                            }
                        }
                        None => {
                            state.ended = true;
                            state
                                .chunks
                                .push_back(Bytes::copy_from_slice(&super::tar_stream::TAR_END));
                        }
                    }
                }
            },
        );
        let stdin: ByteStream = Box::pin(archive);
        let result = self
            .collect_capped(
                computer,
                vec![
                    "tar".to_owned(),
                    "-x".to_owned(),
                    "-C".to_owned(),
                    WORKSPACE.to_owned(),
                    "--no-same-owner".to_owned(),
                    "-f".to_owned(),
                    "-".to_owned(),
                ],
                signal,
                1024 * 1024,
                Some(stdin),
                Some(Duration::from_millis(BULK_TRANSFER_TIMEOUT_MS)),
            )
            .await
            .map_err(|error| self.collect_public_error(error))?;
        if result.code != 0 {
            let message = String::from_utf8_lossy(&result.stderr).into_owned();
            return Err(SandboxError::Other(if message.is_empty() {
                "could not import computer workspace".to_owned()
            } else {
                message
            }));
        }
        Ok(())
    }

    pub async fn run(
        &self,
        computer: &ComputerRef,
        command: Vec<String>,
        signal: &AbortSignal,
        timeout: Option<Duration>,
    ) -> Result<RunOutput, SandboxError> {
        let result = self
            .collect_capped(computer, command, signal, MAX_FILE_BYTES, None, timeout)
            .await
            .map_err(|error| self.collect_public_error(error))?;
        Ok(RunOutput {
            code: result.code,
            stdout: String::from_utf8_lossy(&result.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&result.stderr).into_owned(),
        })
    }

    pub async fn collect(
        &self,
        computer: &ComputerRef,
        command: Vec<String>,
        signal: &AbortSignal,
        max_output_bytes: u64,
        stdin: Option<ByteStream>,
        timeout: Option<Duration>,
    ) -> Result<CollectedOutput, SandboxError> {
        self.collect_capped(computer, command, signal, max_output_bytes, stdin, timeout)
            .await
            .map_err(|error| self.collect_public_error(error))
    }

    async fn collect_capped(
        &self,
        computer: &ComputerRef,
        command: Vec<String>,
        signal: &AbortSignal,
        max_output_bytes: u64,
        stdin: Option<ByteStream>,
        timeout: Option<Duration>,
    ) -> Result<CollectedOutput, CollectError> {
        let timeout_ms = timeout
            .map(|value| value.as_millis() as u64)
            .unwrap_or_else(|| crate::paired_computer::protocol::bounded_command_timeout_ms(None));
        let argv = with_timeout(command, timeout_ms);
        let mut raw = self
            .exec
            .exec(
                computer,
                argv,
                stdin,
                Duration::from_millis(timeout_ms),
                false,
                signal,
            )
            .await
            .map_err(CollectError::Sandbox)?;
        let mut stdout: Vec<u8> = Vec::new();
        let mut stderr: Vec<u8> = Vec::new();
        let mut stdout_bytes = 0usize;
        let mut output_bytes = 0usize;
        let mut code = 1;
        while let Some(event) = raw.next().await {
            let event = event.map_err(CollectError::Sandbox)?;
            match event {
                RawEvent::Exit(exit_code) => {
                    code = exit_code;
                }
                RawEvent::Stdout(data) => {
                    output_bytes += data.len();
                    stdout_bytes += data.len();
                    stdout.extend_from_slice(&data);
                }
                RawEvent::Stderr(data) => {
                    output_bytes += data.len();
                    stderr.extend_from_slice(&data);
                }
            }
            if output_bytes as u64 > max_output_bytes {
                return Err(CollectError::TooLarge { stdout_bytes });
            }
        }
        Ok(CollectedOutput {
            code,
            stdout,
            stderr,
        })
    }

    fn collect_public_error(&self, error: CollectError) -> SandboxError {
        match error {
            CollectError::TooLarge { .. } => {
                SandboxError::Other(format!("{} command output is too large", self.label))
            }
            CollectError::Sandbox(error) => error,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    Running,
    Done,
}

struct ExecState<'a, E: RawExec> {
    phase: Phase,
    computer: ComputerRef,
    request: CommandRequest,
    signal: AbortSignal,
    exec: &'a E,
    raw: Option<RawStream>,
    stdout_decoder: Utf8StreamDecoder,
    stderr_decoder: Utf8StreamDecoder,
    pending: VecDeque<ProcessEvent>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportPhase {
    Listing,
    Staging,
    Tarring,
    Cleanup,
    Done,
}

struct ExportState<'a, E: RawExec> {
    phase: ExportPhase,
    computer: ComputerRef,
    signal: AbortSignal,
    exec_computer: &'a ExecComputer<E>,
    names: Vec<String>,
    list_path: String,
    reader: super::tar_stream::TarReader,
    raw: Option<RawStream>,
    code: i32,
    stderr: String,
    failed: Option<SandboxError>,
    pending: VecDeque<PortableFile>,
}

struct ImportState<S> {
    files: Pin<Box<S>>,
    signal: AbortSignal,
    chunks: VecDeque<Bytes>,
    ended: bool,
}

/// How a command its caller cancelled ends: the shell's status for
/// an interrupt.
fn aborted_events() -> Vec<ProcessEvent> {
    vec![
        ProcessEvent::Stderr {
            data: "command aborted\n".to_owned(),
        },
        ProcessEvent::Exit { code: 130 },
    ]
}

/// Cache directories every command on the computer image shares
/// (TS `COMPUTER_CACHE_ENV`).
pub const COMPUTER_CACHE_ENV: [(&str, &str); 6] = [
    ("XDG_CACHE_HOME", "/tmp/rakazo-cache/xdg"),
    ("npm_config_cache", "/tmp/rakazo-cache/npm"),
    ("PIP_CACHE_DIR", "/tmp/rakazo-cache/pip"),
    (
        "PLAYWRIGHT_BROWSERS_PATH",
        "/tmp/rakazo-cache/ms-playwright",
    ),
    ("UV_CACHE_DIR", "/tmp/rakazo-cache/uv"),
    ("GOMODCACHE", "/tmp/rakazo-cache/go-mod"),
];

fn command_request_argv(
    request: &CommandRequest,
    timeout_ms: u64,
) -> Result<Vec<String>, SandboxError> {
    let cwd = workspace_cwd(WORKSPACE, request.cwd.as_deref(), &[])?;
    let mut environment: Vec<(String, String)> = COMPUTER_CACHE_ENV
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    for (name, value) in &request.env {
        match environment
            .iter_mut()
            .find(|(existing, _)| existing == name)
        {
            Some(slot) => slot.1 = value.clone(),
            None => environment.push((name.clone(), value.clone())),
        }
    }
    environment.sort_by(|left, right| left.0.cmp(&right.0));
    let mut argv = vec![
        "bash".to_owned(),
        "-c".to_owned(),
        "cd -- \"$1\" && shift && exec env \"$@\"".to_owned(),
        "rakazo-exec".to_owned(),
        cwd,
    ];
    for (name, value) in environment {
        if !valid_env_name(&name) {
            return Err(SandboxError::Other(format!(
                "invalid environment name {name}"
            )));
        }
        argv.push(format!("{name}={value}"));
    }
    argv.extend(with_timeout(sandbox_command_argv(request), timeout_ms));
    Ok(argv)
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Unsets ride the argv as `env -u` pairs over the request's own
/// command (TS `sandboxCommandArgv`).
fn sandbox_command_argv(request: &CommandRequest) -> Vec<String> {
    if request.unset_env.is_empty() {
        return request.argv.clone();
    }
    let mut argv = vec!["env".to_owned()];
    for name in &request.unset_env {
        argv.push("-u".to_owned());
        argv.push(name.clone());
    }
    argv.push("--".to_owned());
    argv.extend(request.argv.iter().cloned());
    argv
}

fn with_timeout(command: Vec<String>, timeout_ms: u64) -> Vec<String> {
    let seconds = timeout_ms.div_ceil(1000).max(1);
    let mut argv = vec![
        "timeout".to_owned(),
        "--signal=TERM".to_owned(),
        format!("--kill-after={}s", COMMAND_KILL_AFTER_MS / 1000),
        format!("{seconds}s"),
    ];
    argv.extend(command);
    argv
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("getrandom");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
