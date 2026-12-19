//! The sandbox base for providers whose machine is the computer
//! image driven by one raw "execute" call (TS
//! `computers/sandbox/`): choosing a provider by environment, the
//! exec computer itself, its tar stream, the record of machines
//! without an owner, and the shared base snapshot. No provider yet
//! in this module; the exec-based providers land in TOOL-45.
//!
//! The raw exec channel lives here rather than in
//! `exec_computer.rs` because that file would pass the 1000-line
//! ratchet cap (the same split PAG-4 made for `content_crypto`).

pub mod abandoned;
pub mod base_snapshot;
pub mod desktop;
pub mod desktop_actions;
pub mod desktop_files;
pub mod desktop_process;
pub mod host_bridge;
pub mod desktop_ensure;
pub mod desktop_scripts;
pub mod desktop_slot;
pub mod e2b;
pub mod envd;
pub mod exec_computer;
pub mod image_computer;
pub mod linux_desktop;
pub mod novita;
pub mod provider_env;
pub mod remote_archive;
pub mod remote_core;
pub mod remote_desktop;
pub mod remote_page;
pub mod tar_stream;
pub mod workspace_shell;

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::Stream;
use tokio::sync::Notify;

use crate::computer_providers::{
    CreatedProvider, KNOWN_KINDS, NoneSandboxProvider, SandboxProviderOptions, descriptor,
    is_known_kind, option_is_set,
};
use crate::computers::{ComputerRef, SandboxError};
use crate::types::AbortSignal;

pub use abandoned::AbandonedMachines;

pub use exec_computer::{CollectedOutput, ExecComputer, RunOutput};
pub use tar_stream::{TarReader, encode_tar_entry};

/// One raw transport event (TS `RawExecEvent`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawEvent {
    Stdout(Bytes),
    Stderr(Bytes),
    Exit(i32),
}

/// A caller's byte stream into a command's stdin.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, SandboxError>> + Send>>;

/// One raw exec's events, in transport order.
pub type RawStream = Pin<Box<dyn Stream<Item = Result<RawEvent, SandboxError>> + Send>>;

/// Runs an argv in the computer as its image user and streams raw
/// output. A provider's transport finishes with exit 130 after
/// cancellation and 124 when `timeout` (plus a grace) passes.
#[allow(async_fn_in_trait)]
pub trait RawExec: Send + Sync {
    fn exec<'a>(
        &'a self,
        computer: &'a ComputerRef,
        argv: Vec<String>,
        stdin: Option<ByteStream>,
        timeout: Duration,
        pty: bool,
        signal: &'a AbortSignal,
    ) -> crate::types::BoxFuture<'a, Result<RawStream, SandboxError>>;
}

/// How long past its own timeout a command's transport waits
/// before giving up on it.
const RAW_EXEC_TIMEOUT_GRACE_MS: u64 = 10_000;
const STDOUT_HIGH_WATER_BYTES: usize = 8 * 1024 * 1024;
const STDOUT_LOW_WATER_BYTES: usize = STDOUT_HIGH_WATER_BYTES / 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChannelStateKind {
    Open,
    Ended,
    Closed,
}

#[derive(Default)]
struct ChannelState {
    queue: VecDeque<RawEvent>,
    stdout_bytes: usize,
    pressure_paused: bool,
    suppress_stdout: bool,
    kind: Option<ChannelStateKind>,
    failure: Option<SandboxError>,
    settled: bool,
}

/// The events of one raw exec, in the order its transport produced
/// them. Cancellation ends it with exit 130 and the timeout with
/// 124, each after a line on stderr; `on_stop` tears the transport
/// down first. Queued stdout pauses the transport at 8 MiB
/// (`on_pressure(true)`) and resumes it once the reader has taken
/// the queue down to 4 MiB. Stderr, exit and the stop messages are
/// never refused. `stop` and `close` drop whatever stdout is still
/// queued and resume a paused transport.
pub struct RawExecChannel {
    state: Arc<Mutex<ChannelState>>,
    notify: Arc<Notify>,
    signal: AbortSignal,
    on_stop: Arc<dyn Fn() + Send + Sync>,
    on_pressure: Arc<dyn Fn(bool) + Send + Sync>,
}

impl RawExecChannel {
    pub fn new(
        signal: AbortSignal,
        timeout: Duration,
        on_stop: Arc<dyn Fn() + Send + Sync>,
        on_pressure: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> Self {
        Self::with_grace(
            Duration::from_millis(RAW_EXEC_TIMEOUT_GRACE_MS),
            signal,
            timeout,
            on_stop,
            on_pressure,
        )
    }

    #[doc(hidden)]
    pub fn with_grace_for_test(
        grace: Duration,
        signal: AbortSignal,
        timeout: Duration,
        on_stop: Arc<dyn Fn() + Send + Sync>,
        on_pressure: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> Self {
        Self::with_grace(grace, signal, timeout, on_stop, on_pressure)
    }

    pub(crate) fn with_grace(
        grace: Duration,
        signal: AbortSignal,
        timeout: Duration,
        on_stop: Arc<dyn Fn() + Send + Sync>,
        on_pressure: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> Self {
        let channel = Self {
            state: Arc::new(Mutex::new(ChannelState {
                kind: Some(ChannelStateKind::Open),
                ..ChannelState::default()
            })),
            notify: Arc::new(Notify::new()),
            signal: signal.clone(),
            on_stop,
            on_pressure,
        };
        if signal.is_aborted() {
            channel.stop(130, "command aborted\n");
            return channel;
        }
        let timer_channel = channel.clone_parts();
        let timer = channel.state.clone();
        let notify = channel.notify.clone();
        let message = format!("command timed out after {} ms\n", timeout.as_millis());
        tokio::spawn(async move {
            let deadline = timeout + grace;
            let start = tokio::time::Instant::now();
            loop {
                let remaining = deadline.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    break;
                }
                tokio::time::sleep(remaining.min(Duration::from_millis(50))).await;
                if timer.lock().unwrap().kind != Some(ChannelStateKind::Open) {
                    return;
                }
                let _ = &notify;
            }
            timer_channel.stop(124, &message);
        });
        let watcher_channel = channel.clone_parts();
        let watcher_state = channel.state.clone();
        tokio::spawn(async move {
            loop {
                if watcher_state.lock().unwrap().kind != Some(ChannelStateKind::Open) {
                    return;
                }
                if signal.is_aborted() {
                    watcher_channel.stop(130, "command aborted\n");
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        channel
    }

    fn clone_parts(&self) -> Self {
        Self {
            state: self.state.clone(),
            notify: self.notify.clone(),
            signal: self.signal.clone(),
            on_stop: self.on_stop.clone(),
            on_pressure: self.on_pressure.clone(),
        }
    }

    /// The caller's abort is only polled by the watcher task; a
    /// reader (or a push) that finds it fired stops the exec here
    /// first, so queued stdout is dropped before it can be read.
    fn stop_if_aborted(&self) {
        if self.signal.is_aborted()
            && self.state.lock().unwrap().kind == Some(ChannelStateKind::Open)
        {
            self.stop(130, "command aborted\n");
        }
    }

    pub fn done(&self) -> bool {
        self.state.lock().unwrap().kind != Some(ChannelStateKind::Open)
    }

    /// Stdout bytes sitting in this exec's queue. Zero after `stop`
    /// or `close`.
    pub fn queued_stdout_bytes(&self) -> usize {
        self.state.lock().unwrap().stdout_bytes
    }

    /// True while queued stdout is at or over 8 MiB and the
    /// transport has been asked to wait.
    pub fn stdout_paused(&self) -> bool {
        self.state.lock().unwrap().pressure_paused
    }

    /// Why the transport failed, once it has.
    pub fn failure(&self) -> Option<SandboxError> {
        self.state.lock().unwrap().failure.clone()
    }

    /// Resolves once the exec exits, fails or is stopped.
    pub async fn settled(&self) {
        loop {
            if self.state.lock().unwrap().settled {
                return;
            }
            self.notify.notified().await;
        }
    }

    pub fn push(&self, event: RawEvent) {
        self.stop_if_aborted();
        let pause_now = {
            let mut state = self.state.lock().unwrap();
            if state.kind != Some(ChannelStateKind::Open) {
                return;
            }
            if matches!(event, RawEvent::Stdout(_)) && state.suppress_stdout {
                return;
            }
            let is_stdout = matches!(event, RawEvent::Stdout(_));
            if let RawEvent::Stdout(data) = &event {
                state.stdout_bytes += data.len();
            }
            state.queue.push_back(event);
            let pause_now = is_stdout
                && !state.pressure_paused
                && state.stdout_bytes >= STDOUT_HIGH_WATER_BYTES;
            if pause_now {
                state.pressure_paused = true;
            }
            pause_now
        };
        if pause_now {
            (self.on_pressure)(true);
        }
        self.notify.notify_waiters();
    }

    pub fn finish(&self, code: i32) {
        let mut state = self.state.lock().unwrap();
        if state.kind != Some(ChannelStateKind::Open) {
            return;
        }
        state.queue.push_back(RawEvent::Exit(code));
        self.end_locked(&mut state);
    }

    pub fn fail(&self, error: SandboxError) {
        let mut state = self.state.lock().unwrap();
        if state.kind != Some(ChannelStateKind::Open) {
            return;
        }
        state.failure = Some(error);
        self.end_locked(&mut state);
    }

    /// Ends the exec with `code` after writing `message` to stderr.
    pub fn stop(&self, code: i32, message: &str) {
        let resume = {
            let mut state = self.state.lock().unwrap();
            if state.kind != Some(ChannelStateKind::Open) {
                return;
            }
            // Transition before dropQueue so a synchronous
            // onPressure(false) callback cannot re-enter finish()
            // or fail() and emit a duplicate exit event.
            state.kind = Some(ChannelStateKind::Ended);
            state.suppress_stdout = true;
            let was_paused = state.pressure_paused;
            state.queue.clear();
            state.stdout_bytes = 0;
            state.pressure_paused = false;
            state
                .queue
                .push_back(RawEvent::Stderr(Bytes::copy_from_slice(message.as_bytes())));
            state.queue.push_back(RawEvent::Exit(code));
            state.settled = true;
            was_paused
        };
        self.notify.notify_waiters();
        if resume {
            (self.on_pressure)(false);
        }
        (self.on_stop)();
    }

    /// Yields every event until the exec ends; check `failure`
    /// afterwards.
    pub async fn next_event(&self) -> Option<RawEvent> {
        loop {
            self.stop_if_aborted();
            let mut resume_pressure = false;
            let event = {
                let mut state = self.state.lock().unwrap();
                match state.queue.pop_front() {
                    Some(event) => {
                        if let RawEvent::Stdout(data) = &event {
                            state.stdout_bytes -= data.len();
                        }
                        if state.pressure_paused && state.stdout_bytes <= STDOUT_LOW_WATER_BYTES {
                            state.pressure_paused = false;
                            resume_pressure = true;
                        }
                        Some(event)
                    }
                    None => {
                        if state.kind != Some(ChannelStateKind::Open) {
                            return None;
                        }
                        None
                    }
                }
            };
            if resume_pressure {
                (self.on_pressure)(false);
            }
            match event {
                Some(event) => return Some(event),
                None => self.notify.notified().await,
            }
        }
    }

    /// Drops queued events and ends the exec without an exit event.
    /// The transport calls this when the exec is done with.
    pub fn close(&self) {
        let resume = {
            let mut state = self.state.lock().unwrap();
            if state.kind == Some(ChannelStateKind::Closed) {
                return;
            }
            state.kind = Some(ChannelStateKind::Closed);
            state.suppress_stdout = true;
            let was_paused = state.pressure_paused;
            state.queue.clear();
            state.stdout_bytes = 0;
            state.pressure_paused = false;
            state.settled = true;
            was_paused
        };
        self.notify.notify_waiters();
        if resume {
            (self.on_pressure)(false);
        }
    }

    fn end_locked(&self, state: &mut ChannelState) {
        state.kind = Some(ChannelStateKind::Ended);
        state.settled = true;
        let _ = state;
        self.notify.notify_waiters();
    }
}

/// Decodes UTF-8 across pieces, keeping an incomplete tail for the
/// next piece (TS `TextDecoder` with `stream: true`).
#[derive(Default)]
struct Utf8StreamDecoder {
    leftover: Vec<u8>,
}

impl Utf8StreamDecoder {
    fn push(&mut self, chunk: &[u8], flush: bool) -> String {
        self.leftover.extend_from_slice(chunk);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.leftover) {
                Ok(text) => {
                    out.push_str(text);
                    self.leftover.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(&self.leftover[..valid]));
                    match error.error_len() {
                        Some(len) => {
                            // Invalid sequence: replace it and keep going.
                            out.push('\u{FFFD}');
                            self.leftover.drain(..valid + len);
                            if self.leftover.is_empty() {
                                break;
                            }
                        }
                        None => {
                            // Incomplete at the end of the buffer.
                            self.leftover.drain(..valid);
                            if flush {
                                out.push('\u{FFFD}');
                                self.leftover.clear();
                            }
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    fn finish(&mut self) -> String {
        self.push(&[], true)
    }
}

/// Whether a stored computer still points at this machine (TS
/// `referenceInUse` option).
#[async_trait::async_trait]
pub trait ReferenceInUse: Send + Sync {
    async fn reference_in_use(&self, computer: &ComputerRef) -> bool;
}

/// Pauses a computer after an unsafe stop (TS `onUnsafeStop`
/// option).
#[async_trait::async_trait]
pub trait OnUnsafeStop: Send + Sync {
    async fn on_unsafe_stop(&self, provider_ref: &str);
}

/// Wall and monotonic clocks for the sandbox schedules (TS uses
/// `Date.now()` and `performance.now()` directly).
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
    fn monotonic_ms(&self) -> u64;
}

/// The process clocks.
pub struct SystemClock {
    start: std::time::Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    fn monotonic_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

/// What a provider built by [`make`] needs from its process (TS
/// `SandboxProviderOptions` callback fields). `access_token` is
/// the signed-in connection's token when there is one; it stands
/// in for the sign-in credential field of the missing check.
pub struct ProviderServices {
    pub reference_in_use: Arc<dyn ReferenceInUse>,
    pub on_unsafe_stop: Arc<dyn OnUnsafeStop>,
    pub abandoned: Arc<dyn AbandonedMachines>,
    pub clock: Arc<dyn Clock>,
    pub access_token: Option<String>,
}

/// The factory choice for `kind` (TS `sandbox-factory.ts`):
/// `None` when the existing `create()` arms own the kind (fake,
/// none, docker) or the kind is unknown (the caller answers with
/// its own unknown-kind error). A kind whose required settings are
/// missing boots as the none provider naming the first missing
/// variable; a kind with no Rust provider yet boots the same way
/// naming the kind, with one log line.
pub(crate) fn decide(
    kind: &str,
    options: &SandboxProviderOptions,
    access_token: Option<&str>,
) -> Option<Result<CreatedProvider, SandboxError>> {
    let definition = descriptor(kind)?;
    let signed_in = match access_token {
        Some(_) => definition
            .settings
            .as_ref()
            .and_then(|settings| settings.sign_in.as_ref())
            .map(|sign_in| sign_in.credential_option),
        None => None,
    };
    let missing = definition.env.iter().find(|binding| {
        binding.required
            && Some(binding.option) != signed_in
            && !option_is_set(options, binding.option)
    });
    if let Some(binding) = missing {
        return Some(Ok(CreatedProvider::None(
            NoneSandboxProvider::with_message(format!(
                "Computers unavailable: {} is required for SANDBOX_PROVIDER={kind}.",
                binding.name
            )),
        )));
    }
    if matches!(kind, "fake" | "none" | "docker") {
        return None;
    }
    warn_no_provider_once(kind);
    Some(Ok(CreatedProvider::None(
        NoneSandboxProvider::with_message(format!(
            "Computers unavailable: SANDBOX_PROVIDER={kind} has no provider in this build."
        )),
    )))
}

fn warn_no_provider_once(kind: &str) {
    use std::collections::HashSet;
    use std::sync::OnceLock;
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = warned.lock().unwrap();
    if guard.insert(kind.to_owned()) {
        tracing::warn!(
            provider = kind,
            "SANDBOX_PROVIDER has no Rust provider yet; computers unavailable"
        );
    }
}

/// Builds the provider for `kind` (TS `createSandboxProvider`).
/// `None` means the kind has no Rust provider yet and the caller's
/// existing `create()` arms own it.
pub fn make(
    kind: &str,
    options: &SandboxProviderOptions,
    services: &ProviderServices,
) -> Option<Result<CreatedProvider, SandboxError>> {
    if kind.is_empty() {
        return Some(Ok(CreatedProvider::None(NoneSandboxProvider::new())));
    }
    if !is_known_kind(kind) {
        return Some(Err(SandboxError::Other(format!(
            "Unknown SANDBOX_PROVIDER \"{kind}\". Use {}.",
            KNOWN_KINDS.join(" | ")
        ))));
    }
    if kind == "desktop" {
        // The bridge form when the desktop app publishes its
        // endpoint (TOOL-59); otherwise the direct form, which
        // the factory refuses outside development and tests.
        if let (Some(url), Some(token)) = (&options.host_computer_url, &options.host_computer_token)
            && option_is_set(options, "hostComputerUrl")
            && option_is_set(options, "hostComputerToken")
        {
            return Some(Ok(CreatedProvider::HostBridge(
                host_bridge::HostBridgeSandbox::new(url.clone(), token.clone()),
            )));
        }
        let mut host_env = std::collections::HashMap::new();
        for name in ["NODE_ENV", "ELECTRON_RUN_AS_NODE"] {
            if let Ok(value) = std::env::var(name) {
                host_env.insert(name.to_owned(), value);
            }
        }
        return Some(match desktop::assert_host_commands_allowed(&host_env) {
            Ok(()) => Ok(CreatedProvider::Desktop(desktop::DesktopSandboxProvider::new(
                options.data_dir.clone().map(std::path::PathBuf::from),
                vec![std::path::PathBuf::from(
                    std::env::var("HOME")
                        .or_else(|_| std::env::var("USERPROFILE"))
                        .unwrap_or_else(|_| "/".to_owned()),
                )],
            ))),
            Err(error) => Err(error),
        });
    }
    // The exec-based providers (TOOL-45) build here from
    // `services`; until then `decide` answers every kind it owns.
    decide(kind, options, services.access_token.as_deref())
}
