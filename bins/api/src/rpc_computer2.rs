//! Wave 9 batch 1 — computer procedures: `computer.*`,
//! `cloudComputers/size.*`, `computerProvider.*` (incl. account sign-in).
//! TS sources: apps/api/src/routes/computer.ts, routes/computer-provider.ts,
//! routes/account.ts (`cloudComputers.size`), computers/computer-control.ts
//! (takeover/release/heartbeat/status), computers/computer-status.ts
//! (status mapping), computers/computer-provider-config.ts (provider
//! settings + sign-in), billing/computer-usage.ts (size setting), against
//! packages/contracts/src/computers/{computers-rpc,computer,
//! computer-command,terminal}.ts. Seeded procedures are the Wave-7 gap
//! list (`docs/wave7-contract-gaps.md` computer/cloudComputers/
//! computerProvider); the remaining contract procedures over the same
//! seeded store (`stop`, `update`, `files`, `readFile`, `downloadFile`,
//! `uploadFile`, `terminalUrl`, `commands`, `computerProvider.get/
//! update/account.*`) ride along so the group is complete offline.
//!
//! Wire shapes are the `rakazo-contracts` structs; every supervisor HTTP
//! call (boot/stop/screen/terminal/observe/input, provider verification
//! and sign-in exchange) sits behind the [`ComputerSupervisor`] trait
//! seam — [`FakeSupervisor`] is the offline test double. TODO(wave-8+):
//! swap the in-memory [`ComputerStore`] for Postgres and the fake for
//! the HTTP supervisor; the trait shapes stay.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    computers::{
        BotIdInput, ComputerCommand, ComputerCommandKind, ComputerCommandStatus,
        ComputerCommandWithCreatedAt, ComputerControlHolder, ComputerFileEntry, ComputerFileKind,
        ComputerFilesInput, ComputerHomeVersion, ComputerMode, ComputerPointerInput,
        ComputerPointerKind, ComputerProviderCapabilities, ComputerProviderDescriptor,
        ComputerProviderSettings, ComputerProviderUpdate, ComputerScreen, ComputerSignInComplete,
        ComputerSize, ComputerSizeSetting, ComputerState, ComputerStatus, ComputerStatusState,
        ComputerUpdate, ComputerUpdateAction, ComputerUpdateStage, ComputerUpdateStatus,
        DownloadFileOutput, ExistingLease, HeartbeatInput, IdOnlyInput, OkOutput, PreviewInput,
        PreviewOutput, ReadFileOutput, ReleaseComputerInput, ReleaseInterruptedInput,
        RepairTargetInput, RestoreHomeVersionInput, ScreenUrlInput, SetComputerSizeInput,
        SignInBeginInput, TakeoverInput, TakeoverOutput, TerminalUrlOutput, UploadFileInput,
        UrlOutput, fold_computer_commands,
    },
    ids::{Id, SandboxKind},
    models::ProviderSettingsField,
    spaces::SettingsScope,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::rpc::{ClientErrorKind, RpcError, client_error_status};

/// Seeded actor for control checks (the auth guard resolves the real
/// actor at the integrator seam, F6 in the gaps doc).
pub const SEEDED_USER_ID: &str = "user_fixture";
const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
/// TS `DISK_WARNING_PERCENT` (adapters computer-disk.ts).
const DISK_WARNING_PERCENT: i64 = 90;
/// TS readFile preview cap: 2 MiB of text.
const MAX_TEXT_FILE_BYTES: usize = 2 * 1024 * 1024;
/// Offline transfer cap standing in for TS `attachmentMaxBytes(env)`
/// lowered by sandbox kind capabilities.
const MAX_TRANSFER_BYTES: usize = 25 * 1024 * 1024;
/// `computerProviderProblems` (contracts computer.ts) — the only
/// provider messages safe to show a client.
const UNKNOWN_PROVIDER: &str = "Unknown computer provider";
const VERIFICATION_FAILED: &str = "Could not verify computer settings";
const SIGN_IN_UNAVAILABLE: &str = "This provider cannot be connected by signing in";

fn now_string() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn lease_expires_at() -> String {
    (chrono::Utc::now() + chrono::Duration::minutes(15))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn id(value: &str) -> Id {
    Id::new(value.to_owned()).expect("seed id is non-empty without NUL")
}

fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

fn err(code: &'static str, kind: ClientErrorKind, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
        status: client_error_status(kind),
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    err("CONFLICT", ClientErrorKind::Conflict, message)
}

fn forbidden(message: impl Into<String>) -> RpcError {
    err("FORBIDDEN", ClientErrorKind::Forbidden, message)
}

fn entity_not_found(procedure: &str, kind: &str, entity_id: &str) -> RpcError {
    err(
        "NOT_FOUND",
        ClientErrorKind::NotFound,
        format!("{procedure}: {kind} {entity_id} not found"),
    )
}

fn ok() -> Value {
    to_value(&OkOutput { ok: true })
}

/// Failure of a supervisor (sandbox host) call, mapped to the typed
/// codes the TS handlers raise: busy -> CONFLICT, gone machine ->
/// NOT_FOUND, anything else -> BAD_REQUEST at the settings seam and
/// INTERNAL_SERVER_ERROR for machine calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SupervisorError {
    Busy(String),
    Gone(String),
    Unavailable(String),
}

fn machine_error(error: &SupervisorError) -> RpcError {
    match error {
        SupervisorError::Busy(message) => conflict(message.clone()),
        SupervisorError::Gone(message) => err(
            "NOT_FOUND",
            ClientErrorKind::NotFound,
            format!("Computer no longer exists: {message}"),
        ),
        SupervisorError::Unavailable(message) => RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: format!("computer supervisor unavailable: {message}"),
            status: 500,
        },
    }
}

/// Screen session answered by the supervisor; `single_use_screen` is
/// the driver's screen name for a one-use sign-in URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenSession {
    pub url: String,
    pub single_use_screen: Option<String>,
}

/// One still image from the supervisor's observe call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewImage {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// The sandbox-host seam (TS: `SandboxProvider` + provider connection
/// verification + sign-in clients). Production swaps in the HTTP
/// supervisor; tests drive [`FakeSupervisor`].
pub trait ComputerSupervisor: Send + Sync {
    fn boot(&self, bot_id: &str, computer_id: &str) -> Result<(), SupervisorError>;
    fn stop(&self, bot_id: &str, computer_id: &str) -> Result<(), SupervisorError>;
    fn connect_screen(
        &self,
        bot_id: &str,
        computer_id: &str,
        interactive: bool,
    ) -> Result<ScreenSession, SupervisorError>;
    fn connect_terminal(
        &self,
        bot_id: &str,
        computer_id: &str,
    ) -> Result<Option<String>, SupervisorError>;
    fn observe(
        &self,
        bot_id: &str,
        computer_id: &str,
    ) -> Result<Option<PreviewImage>, SupervisorError>;
    fn apply_input(&self, bot_id: &str, mapped: &Value) -> Result<(), SupervisorError>;
    fn verify_provider(
        &self,
        provider: &str,
        values: &BTreeMap<String, String>,
    ) -> Result<(), SupervisorError>;
    fn sign_in_url(&self, provider: &str, user_id: &str) -> Result<String, SupervisorError>;
    fn exchange_sign_in(&self, provider: &str, code: &str) -> Result<(), SupervisorError>;
    /// Whether the deployment registered a sign-in app for this
    /// provider (TS `signInClient` lookup in the settings view).
    fn sign_in_available(&self, _provider: &str) -> bool {
        false
    }
}

/// Offline supervisor double: canned screen/terminal/preview answers
/// and a call log tests can assert on.
#[derive(Default)]
pub struct FakeSupervisor {
    log: Mutex<Vec<String>>,
}

impl FakeSupervisor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn calls(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn record(&self, line: String) {
        self.log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(line);
    }
}

impl ComputerSupervisor for FakeSupervisor {
    fn boot(&self, bot_id: &str, computer_id: &str) -> Result<(), SupervisorError> {
        self.record(format!("boot:{bot_id}:{computer_id}"));
        Ok(())
    }

    fn stop(&self, bot_id: &str, computer_id: &str) -> Result<(), SupervisorError> {
        self.record(format!("stop:{bot_id}:{computer_id}"));
        Ok(())
    }

    fn connect_screen(
        &self,
        bot_id: &str,
        computer_id: &str,
        interactive: bool,
    ) -> Result<ScreenSession, SupervisorError> {
        self.record(format!("screen:{bot_id}:{computer_id}:{interactive}"));
        Ok(ScreenSession {
            url: format!("https://screen.example.com/{computer_id}?session=fake"),
            single_use_screen: None,
        })
    }

    fn connect_terminal(
        &self,
        bot_id: &str,
        computer_id: &str,
    ) -> Result<Option<String>, SupervisorError> {
        self.record(format!("terminal:{bot_id}:{computer_id}"));
        Ok(Some(format!("https://terminal.example.com/{computer_id}")))
    }

    fn observe(
        &self,
        bot_id: &str,
        computer_id: &str,
    ) -> Result<Option<PreviewImage>, SupervisorError> {
        self.record(format!("observe:{bot_id}:{computer_id}"));
        Ok(Some(PreviewImage {
            mime_type: "image/png".to_owned(),
            bytes: b"fake-screen".to_vec(),
        }))
    }

    fn apply_input(&self, bot_id: &str, mapped: &Value) -> Result<(), SupervisorError> {
        self.record(format!("input:{bot_id}:{mapped}"));
        Ok(())
    }

    fn verify_provider(
        &self,
        provider: &str,
        _values: &BTreeMap<String, String>,
    ) -> Result<(), SupervisorError> {
        self.record(format!("verify:{provider}"));
        Ok(())
    }

    fn sign_in_url(&self, provider: &str, user_id: &str) -> Result<String, SupervisorError> {
        self.record(format!("sign-in-url:{provider}:{user_id}"));
        // Offline stand-in for the signed state token: the provider and
        // user ride along so `complete` can resolve them, exactly the
        // claims the real signed state carries.
        Ok(format!(
            "https://sign-in.example.com/authorize?provider={provider}&state=fake-state:{provider}:{user_id}"
        ))
    }

    fn sign_in_available(&self, provider: &str) -> bool {
        provider == "desktop"
    }

    fn exchange_sign_in(&self, provider: &str, code: &str) -> Result<(), SupervisorError> {
        self.record(format!("exchange:{provider}:{code}"));
        if code == "bad-code" {
            return Err(SupervisorError::Unavailable(
                "token exchange refused".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
struct WaitingRun {
    run_id: Id,
    user_id: String,
}

#[derive(Clone)]
struct ComputerRecord {
    bot_id: Id,
    bot_name: String,
    computer_id: Id,
    mode: ComputerMode,
    kind: SandboxKind,
    state: ComputerState,
    provider_ref: Option<String>,
    control_holder: ComputerControlHolder,
    control_bot_id: Option<Id>,
    control_user_id: Option<String>,
    control_lease_id: Option<Id>,
    control_lease_expires_at: Option<String>,
    home_revision: Option<String>,
    busy_bot_name: Option<String>,
    takeover_requested: bool,
    waiting_run: Option<WaitingRun>,
    disk_percent: Option<i64>,
    disk_dismissed_percent: Option<i64>,
    shared: bool,
    repair_blocked: bool,
    files: BTreeMap<String, StoredFile>,
    home_versions: Vec<ComputerHomeVersion>,
    commands: Vec<ComputerCommandWithCreatedAt>,
}

#[derive(Clone)]
struct StoredFile {
    is_dir: bool,
    content: Vec<u8>,
}

#[derive(Clone)]
struct StoredSettings {
    provider: String,
    values: BTreeMap<String, String>,
    grant: bool,
}

#[derive(Default)]
struct Inner {
    computers: Vec<ComputerRecord>,
    updates: Vec<ComputerUpdate>,
    deployment: Option<StoredSettings>,
    account: Option<StoredSettings>,
    account_size: Option<ComputerSize>,
    space_size: Option<ComputerSize>,
    next_lease: u64,
    next_update: u64,
    next_computer: u64,
}

/// In-memory computer store. TODO(wave-8+): replace with the
/// Postgres-backed computer/billing/settings stores; the supervisor
/// seam above stays.
pub struct ComputerStore {
    inner: Mutex<Inner>,
    supervisor: Arc<dyn ComputerSupervisor>,
}

impl Default for ComputerStore {
    fn default() -> Self {
        Self::new_seeded()
    }
}

impl ComputerStore {
    pub fn new_seeded() -> Self {
        Self::with_supervisor(Arc::new(FakeSupervisor::new()))
    }

    pub fn with_supervisor(supervisor: Arc<dyn ComputerSupervisor>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                computers: seed_computers(),
                updates: seed_updates(),
                account_size: Some(ComputerSize::Standard),
                next_update: 2,
                ..Default::default()
            }),
            supervisor,
        }
    }

    pub fn supervisor(&self) -> Arc<dyn ComputerSupervisor> {
        Arc::clone(&self.supervisor)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Dispatch one procedure (`domain` may carry a segment for the
    /// 3- and 4-segment paths, as in rpc_rrsm static routes).
    pub fn dispatch(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("computer", "status") => self.with_bot(input, "computer.status", |s, r| {
                Ok(to_value(&s.status_of(r)))
            }),
            ("computer", "boot") => self.computer_boot(input),
            ("computer", "stop") => self.computer_stop(input),
            ("computer", "recover") => self.computer_repair(input, ComputerUpdateAction::Recover),
            ("computer", "reset") => self.computer_reset(input),
            ("computer", "update") => self.computer_repair(input, ComputerUpdateAction::Update),
            ("computer", "updates") => self.computer_updates(),
            ("computer", "releaseInterrupted") => self.computer_release_interrupted(input),
            ("computer", "dismissUpdate") => self.computer_dismiss_update(input),
            ("computer", "dismissDiskWarning") => self.computer_dismiss_disk(input),
            ("computer", "homeVersions") => {
                self.with_bot(input, "computer.homeVersions", |_, r| {
                    if r.kind.as_str() == "desktop" {
                        return Ok(to_value(&Vec::<ComputerHomeVersion>::new()));
                    }
                    Ok(to_value(&r.home_versions))
                })
            }
            ("computer", "restoreHomeVersion") => self.computer_restore_home(input),
            ("computer", "takeover") => self.computer_takeover(input),
            ("computer", "release") => self.computer_release(input),
            ("computer", "input") => self.computer_input(input),
            ("computer", "files") => self.computer_files(input),
            ("computer", "readFile") => self.computer_read_file(input),
            ("computer", "downloadFile") => self.computer_download_file(input),
            ("computer", "uploadFile") => self.computer_upload_file(input),
            ("computer", "terminalUrl") => self.computer_terminal_url(input),
            ("computer", "commands") => self.with_bot(input, "computer.commands", |_, r| {
                let events: Vec<ComputerCommand> =
                    r.commands.iter().map(|c| c.command.clone()).collect();
                let folded = fold_computer_commands(events);
                let created: HashMap<String, String> = r
                    .commands
                    .iter()
                    .map(|c| (c.command.execution_id.clone(), c.created_at.clone()))
                    .collect();
                let out: Vec<ComputerCommandWithCreatedAt> = folded
                    .into_iter()
                    .map(|command| {
                        let created_at = created
                            .get(&command.execution_id)
                            .cloned()
                            .unwrap_or_else(|| SEED_TIME.to_owned());
                        ComputerCommandWithCreatedAt {
                            command,
                            created_at,
                        }
                    })
                    .collect();
                Ok(to_value(&out))
            }),
            ("computer", "screenUrl") => self.computer_screen_url(input),
            ("computer", "preview") => self.computer_preview(input),
            ("computer", "heartbeat") => self.computer_heartbeat(input),
            ("cloudComputers/size", "get") => self.size_get(input),
            ("cloudComputers/size", "set") => self.size_set(input),
            ("computerProvider", "get") => self.provider_get(false),
            ("computerProvider", "update") => self.provider_update(input, false),
            ("computerProvider/account", "get") => self.provider_get(true),
            ("computerProvider/account", "update") => self.provider_update(input, true),
            ("computerProvider/account/signIn", "begin") => self.sign_in_begin(input),
            ("computerProvider/account/signIn", "complete") => self.sign_in_complete(input),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    fn with_bot<F>(&self, input: &Value, procedure: &str, f: F) -> Result<Value, RpcError>
    where
        F: FnOnce(&ComputerStore, &ComputerRecord) -> Result<Value, RpcError>,
    {
        let parsed: BotIdInput = parse(input, procedure)?;
        let inner = self.lock();
        let record = inner
            .computers
            .iter()
            .find(|r| r.bot_id == parsed.bot_id)
            .ok_or_else(|| entity_not_found(procedure, "bot", parsed.bot_id.as_str()))?;
        f(self, record)
    }

    /// TS `toComputerStatus` over one record (computer-status.ts).
    fn status_of(&self, record: &ComputerRecord) -> ComputerStatus {
        let caps = kind_capabilities(record.kind.as_str());
        let state = match record.state {
            ComputerState::Quarantined => ComputerStatusState::Error,
            ComputerState::Suspending => ComputerStatusState::Running,
            ComputerState::Stopped => ComputerStatusState::Stopped,
            ComputerState::Booting => ComputerStatusState::Booting,
            ComputerState::Running => ComputerStatusState::Running,
            ComputerState::Suspended => ComputerStatusState::Suspended,
            ComputerState::Error => ComputerStatusState::Error,
        };
        let screen_available = matches!(
            state,
            ComputerStatusState::Running | ComputerStatusState::Booting
        );
        let disk_full = record.disk_percent.filter(|percent| {
            *percent >= DISK_WARNING_PERCENT
                && *percent > record.disk_dismissed_percent.unwrap_or(0)
        });
        let controlled_by_other = record.control_holder == ComputerControlHolder::User
            && record.control_user_id.as_deref() != Some(SEEDED_USER_ID);
        let own_lease = if record.control_holder == ComputerControlHolder::User
            && record.control_user_id.as_deref() == Some(SEEDED_USER_ID)
        {
            record.control_lease_id.clone()
        } else {
            None
        };
        ComputerStatus {
            bot_id: record.bot_id.clone(),
            computer_id: Some(record.computer_id.clone()),
            mode: record.mode,
            kind: record.kind.clone(),
            state,
            control_holder: record.control_holder,
            control_bot_id: record.control_bot_id.clone(),
            takeover_requested: record.takeover_requested
                && record
                    .waiting_run
                    .as_ref()
                    .is_none_or(|w| w.user_id == SEEDED_USER_ID),
            screen_available,
            screen_width: caps.screen_width,
            screen_height: caps.screen_height,
            home_revision: record.home_revision.clone(),
            busy_bot_name: record.busy_bot_name.clone(),
            can_update: caps.in_place_update,
            terminal_available: caps.terminal,
            runs_on_user_machine: caps.runs_on_user_machine.then_some(true),
            disk_full_percent: disk_full,
            shared: record.shared.then_some(true),
            controlled_by_other: controlled_by_other.then_some(true),
            repair_blocked: (record.repair_blocked
                || record.busy_bot_name.is_some()
                || controlled_by_other)
                .then_some(true),
            control_lease_id: own_lease,
        }
    }
}

struct KindCapabilities {
    in_place_update: bool,
    terminal: bool,
    runs_on_user_machine: bool,
    screen_width: i64,
    screen_height: i64,
}

fn kind_capabilities(kind: &str) -> KindCapabilities {
    match kind {
        // The user's own machine: no remote screen, no in-place update.
        "desktop" => KindCapabilities {
            in_place_update: false,
            terminal: false,
            runs_on_user_machine: true,
            screen_width: 1280,
            screen_height: 720,
        },
        _ => KindCapabilities {
            in_place_update: true,
            terminal: true,
            runs_on_user_machine: false,
            screen_width: 1280,
            screen_height: 720,
        },
    }
}

fn holds_control(record: &ComputerRecord) -> bool {
    // A lapsed lease is being revoked, so it no longer holds (TS
    // renewComputerControl / hasActiveComputerControl).
    let live = match &record.control_lease_expires_at {
        Some(expires) => expires.as_str() > now_string().as_str(),
        None => record.control_lease_id.is_some(),
    };
    live && record.control_holder == ComputerControlHolder::User
        && record.control_bot_id.as_ref() == Some(&record.bot_id)
        && record.control_user_id.as_deref() == Some(SEEDED_USER_ID)
}

fn another_person_holds(record: &ComputerRecord) -> bool {
    record.control_holder == ComputerControlHolder::User
        && record.control_user_id.as_deref() != Some(SEEDED_USER_ID)
        && record
            .control_lease_expires_at
            .as_deref()
            .is_none_or(|expires| expires > now_string().as_str())
}

fn assert_not_another_persons_control(record: &ComputerRecord) -> Result<(), RpcError> {
    if another_person_holds(record) {
        return Err(conflict("Someone else is using this computer"));
    }
    Ok(())
}

fn assert_repair_target(record: &ComputerRecord, expected: Option<&Id>) -> Result<(), RpcError> {
    if let Some(expected) = expected
        && expected != &record.computer_id
    {
        return Err(conflict(
            "The computer changed. Check its status before trying again.",
        ));
    }
    Ok(())
}

fn clear_control(record: &mut ComputerRecord) {
    record.control_holder = ComputerControlHolder::Bot;
    record.control_bot_id = None;
    record.control_user_id = None;
    record.control_lease_id = None;
    record.control_lease_expires_at = None;
}

const COMPUTER_CONTROL_ALREADY_HELD: &str = "COMPUTER_CONTROL_ALREADY_HELD";

impl ComputerStore {
    fn find_snapshot(&self, procedure: &str, bot_id: &Id) -> Result<ComputerRecord, RpcError> {
        let inner = self.lock();
        inner
            .computers
            .iter()
            .find(|r| &r.bot_id == bot_id)
            .cloned()
            .ok_or_else(|| entity_not_found(procedure, "bot", bot_id.as_str()))
    }

    fn computer_boot(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: BotIdInput = parse(input, "computer.boot")?;
        let snapshot = self.find_snapshot("computer.boot", &parsed.bot_id)?;
        // Already running: ensure layout, then answer status (TS boot).
        self.supervisor
            .boot(snapshot.bot_id.as_str(), snapshot.computer_id.as_str())
            .map_err(|e| machine_error(&e))?;
        let mut inner = self.lock();
        let record = inner
            .computers
            .iter_mut()
            .find(|r| r.bot_id == parsed.bot_id)
            .expect("snapshot existed");
        if record.state != ComputerState::Running {
            record.state = ComputerState::Running;
        }
        Ok(to_value(&self.status_of(record)))
    }

    fn computer_stop(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: BotIdInput = parse(input, "computer.stop")?;
        let snapshot = self.find_snapshot("computer.stop", &parsed.bot_id)?;
        assert_not_another_persons_control(&snapshot)?;
        if matches!(
            snapshot.state,
            ComputerState::Booting | ComputerState::Suspending
        ) {
            return Err(conflict("Computer is busy"));
        }
        self.supervisor
            .stop(snapshot.bot_id.as_str(), snapshot.computer_id.as_str())
            .map_err(|e| machine_error(&e))?;
        let mut inner = self.lock();
        let record = inner
            .computers
            .iter_mut()
            .find(|r| r.bot_id == parsed.bot_id)
            .expect("snapshot existed");
        if record.state != ComputerState::Quarantined {
            record.state = ComputerState::Stopped;
            clear_control(record);
        }
        Ok(to_value(&self.status_of(record)))
    }

    fn computer_repair(
        &self,
        input: &Value,
        action: ComputerUpdateAction,
    ) -> Result<Value, RpcError> {
        let procedure = match action {
            ComputerUpdateAction::Recover => "computer.recover",
            ComputerUpdateAction::Update => "computer.update",
        };
        let parsed: RepairTargetInput = parse(input, procedure)?;
        let snapshot = self.find_snapshot(procedure, &parsed.bot_id)?;
        assert_repair_target(&snapshot, parsed.expected_computer_id.as_ref())?;
        assert_not_another_persons_control(&snapshot)?;
        if !kind_capabilities(snapshot.kind.as_str()).in_place_update {
            let what = match action {
                ComputerUpdateAction::Recover => "recovery",
                ComputerUpdateAction::Update => "update",
            };
            return Err(RpcError::bad_request(format!(
                "Computer {what} is not available on this device"
            )));
        }
        let mut inner = self.lock();
        inner.next_update += 1;
        let update = ComputerUpdate {
            can_release_reservation: None,
            action,
            id: id(&format!("update_fixture_{}", inner.next_update)),
            bot_id: snapshot.bot_id.clone(),
            name: snapshot.bot_name.clone(),
            mode: snapshot.mode,
            status: ComputerUpdateStatus::Queued,
            stage: ComputerUpdateStage::Preparing,
        };
        inner.updates.push(update.clone());
        Ok(to_value(&update))
    }

    fn computer_reset(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: RepairTargetInput = parse(input, "computer.reset")?;
        let snapshot = self.find_snapshot("computer.reset", &parsed.bot_id)?;
        assert_repair_target(&snapshot, parsed.expected_computer_id.as_ref())?;
        assert_not_another_persons_control(&snapshot)?;
        self.supervisor
            .stop(snapshot.bot_id.as_str(), snapshot.computer_id.as_str())
            .map_err(|e| machine_error(&e))?;
        self.supervisor
            .boot(snapshot.bot_id.as_str(), snapshot.computer_id.as_str())
            .map_err(|e| machine_error(&e))?;
        let mut inner = self.lock();
        inner.next_computer += 1;
        let new_computer_id = id(&format!("computer_replaced_{}", inner.next_computer));
        let record = inner
            .computers
            .iter_mut()
            .find(|r| r.bot_id == parsed.bot_id)
            .expect("snapshot existed");
        record.computer_id = new_computer_id;
        record.state = ComputerState::Running;
        record.home_revision = Some("empty".to_owned());
        clear_control(record);
        record.waiting_run = None;
        record.takeover_requested = false;
        Ok(to_value(&self.status_of(record)))
    }

    fn computer_updates(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        let visible: Vec<ComputerUpdate> = inner
            .updates
            .iter()
            .filter(|u| {
                matches!(
                    u.status,
                    ComputerUpdateStatus::Queued
                        | ComputerUpdateStatus::Running
                        | ComputerUpdateStatus::Interrupted
                        | ComputerUpdateStatus::Failed
                )
            })
            .cloned()
            .collect();
        Ok(to_value(&visible))
    }

    fn computer_release_interrupted(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ReleaseInterruptedInput = parse(input, "computer.releaseInterrupted")?;
        if !parsed.workers_stopped {
            return Err(RpcError::bad_request(
                "computer.releaseInterrupted: workersStopped must be true",
            ));
        }
        // Worker-only in TS: the route always refuses callers.
        Err(forbidden("computer.releaseInterrupted is worker-only"))
    }

    fn computer_dismiss_update(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: IdOnlyInput = parse(input, "computer.dismissUpdate")?;
        let mut inner = self.lock();
        if let Some(update) = inner
            .updates
            .iter_mut()
            .find(|u| u.id == parsed.id && u.status == ComputerUpdateStatus::Failed)
        {
            // TS moves failed -> dismissed; the status enum has no
            // dismissed wire value, so drop it from the visible list by
            // completing it (updates() only reads the active set).
            update.status = ComputerUpdateStatus::Completed;
        }
        Ok(ok())
    }

    fn computer_dismiss_disk(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: BotIdInput = parse(input, "computer.dismissDiskWarning")?;
        let mut inner = self.lock();
        let record = inner
            .computers
            .iter_mut()
            .find(|r| r.bot_id == parsed.bot_id)
            .ok_or_else(|| {
                entity_not_found("computer.dismissDiskWarning", "bot", parsed.bot_id.as_str())
            })?;
        record.disk_dismissed_percent = record.disk_percent;
        Ok(ok())
    }

    fn computer_restore_home(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: RestoreHomeVersionInput = parse(input, "computer.restoreHomeVersion")?;
        let snapshot = self.find_snapshot("computer.restoreHomeVersion", &parsed.bot_id)?;
        assert_not_another_persons_control(&snapshot)?;
        if snapshot.kind.as_str() == "desktop" {
            return Err(RpcError::bad_request(
                "Earlier versions are not kept for this computer",
            ));
        }
        if !snapshot
            .home_versions
            .iter()
            .any(|v| v.id == parsed.version_id)
        {
            return Err(entity_not_found(
                "computer.restoreHomeVersion",
                "home version",
                parsed.version_id.as_str(),
            ));
        }
        let mut inner = self.lock();
        let record = inner
            .computers
            .iter_mut()
            .find(|r| r.bot_id == parsed.bot_id)
            .expect("snapshot existed");
        record.home_revision = Some(parsed.version_id.as_str().to_owned());
        Ok(ok())
    }

    fn computer_takeover(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: TakeoverInput = parse(input, "computer.takeover")?;
        let snapshot = self.find_snapshot("computer.takeover", &parsed.bot_id)?;
        if snapshot.provider_ref.is_none() || snapshot.state != ComputerState::Running {
            return Err(RpcError::bad_request("computer must be running"));
        }
        assert_not_another_persons_control(&snapshot)?;
        let already = holds_control(&snapshot);
        if parsed.existing_lease == Some(ExistingLease::Reject) && already {
            return Err(RpcError {
                code: "CONFLICT",
                message: format!(
                    "You already control this computer. ({COMPUTER_CONTROL_ALREADY_HELD})"
                ),
                status: client_error_status(ClientErrorKind::Conflict),
            });
        }
        let mut inner = self.lock();
        if already && parsed.existing_lease != Some(ExistingLease::Replace) {
            let record = inner
                .computers
                .iter_mut()
                .find(|r| r.bot_id == parsed.bot_id)
                .expect("snapshot existed");
            let expires = lease_expires_at();
            let lease = record.control_lease_id.clone().expect("holder has a lease");
            record.control_lease_expires_at = Some(expires.clone());
            return Ok(to_value(&TakeoverOutput {
                lease_id: lease,
                expires_at: expires,
            }));
        }
        inner.next_lease += 1;
        let lease = id(&format!("lease_fixture_{}", inner.next_lease));
        let expires = lease_expires_at();
        let record = inner
            .computers
            .iter_mut()
            .find(|r| r.bot_id == parsed.bot_id)
            .expect("snapshot existed");
        record.control_holder = ComputerControlHolder::User;
        record.control_bot_id = Some(record.bot_id.clone());
        record.control_user_id = Some(SEEDED_USER_ID.to_owned());
        record.control_lease_id = Some(lease.clone());
        record.control_lease_expires_at = Some(expires.clone());
        Ok(to_value(&TakeoverOutput {
            lease_id: lease,
            expires_at: expires,
        }))
    }

    fn computer_release(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ReleaseComputerInput = parse(input, "computer.release")?;
        let snapshot = self.find_snapshot("computer.release", &parsed.bot_id)?;
        let hand_back = |store: &ComputerStore, parsed: &ReleaseComputerInput| {
            let mut inner = store.lock();
            if let Some(record) = inner
                .computers
                .iter_mut()
                .find(|r| r.bot_id == parsed.bot_id)
                && (parsed.lease_id.is_none() || parsed.lease_id == record.control_lease_id)
                && record.control_user_id.as_deref() == Some(SEEDED_USER_ID)
            {
                clear_control(record);
            }
        };
        if parsed.reason.is_none() && parsed.run_id.is_none() {
            hand_back(self, &parsed);
            return Ok(ok());
        }
        // Answer a waiting takeover request for this caller only.
        match &snapshot.waiting_run {
            Some(waiting)
                if parsed.run_id.is_none() || parsed.run_id.as_ref() == Some(&waiting.run_id) =>
            {
                if waiting.user_id != SEEDED_USER_ID {
                    return Err(conflict("The bot is waiting for someone else"));
                }
                hand_back(self, &parsed);
                let mut inner = self.lock();
                if let Some(record) = inner
                    .computers
                    .iter_mut()
                    .find(|r| r.bot_id == parsed.bot_id)
                {
                    record.waiting_run = None;
                    record.takeover_requested = false;
                }
                return Ok(ok());
            }
            _ => {}
        }
        if parsed.run_id.is_some() {
            return Err(conflict("The bot is no longer waiting"));
        }
        hand_back(self, &parsed);
        Ok(ok())
    }

    fn computer_heartbeat(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: HeartbeatInput = parse(input, "computer.heartbeat")?;
        let snapshot = self.find_snapshot("computer.heartbeat", &parsed.bot_id)?;
        if let Some(expected) = &parsed.control_lease_id
            && (!holds_control(&snapshot) || snapshot.control_lease_id.as_ref() != Some(expected))
        {
            return Err(conflict("Computer control ended."));
        }
        if holds_control(&snapshot) {
            let mut inner = self.lock();
            if let Some(record) = inner
                .computers
                .iter_mut()
                .find(|r| r.bot_id == parsed.bot_id)
            {
                record.control_lease_expires_at = Some(lease_expires_at());
            }
        }
        Ok(ok())
    }

    fn computer_input(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ComputerPointerInput = parse(input, "computer.input")?;
        let snapshot = self.find_snapshot("computer.input", &parsed.bot_id)?;
        if !holds_control(&snapshot) {
            return Err(forbidden("Take control first."));
        }
        if snapshot.provider_ref.is_none() {
            return Ok(ok());
        }
        let mapped = map_pointer_input(&parsed);
        self.supervisor
            .apply_input(parsed.bot_id.as_str(), &mapped)
            .map_err(|e| machine_error(&e))?;
        Ok(ok())
    }

    fn computer_screen_url(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ScreenUrlInput = parse(input, "computer.screenUrl")?;
        let snapshot = self.find_snapshot("computer.screenUrl", &parsed.bot_id)?;
        let holder = holds_control(&snapshot);
        if let Some(expected) = &parsed.control_lease_id
            && (!holder || snapshot.control_lease_id.as_ref() != Some(expected))
        {
            return Err(conflict("Computer control ended."));
        }
        if snapshot.provider_ref.is_none()
            || !matches!(
                snapshot.state,
                ComputerState::Running | ComputerState::Booting
            )
        {
            return Ok(to_value(&ComputerScreen {
                url: None,
                external_url: None,
                single_use_sign_in: None,
            }));
        }
        let interactive = holder && parsed.view_only != Some(true);
        let session = self
            .supervisor
            .connect_screen(
                parsed.bot_id.as_str(),
                snapshot.computer_id.as_str(),
                interactive,
            )
            .map_err(|e| match e {
                SupervisorError::Unavailable(message) if message.contains("screen unavailable") => {
                    conflict(message)
                }
                other => machine_error(&other),
            })?;
        let view_url = with_view_only(&session.url, !interactive);
        let single_use_sign_in = session.single_use_screen.map(|screen| {
            rakazo_contracts::computers::ComputerSingleUseSignIn {
                screen: format!("{screen}:{}", if interactive { "control" } else { "view" }),
            }
        });
        Ok(to_value(&ComputerScreen {
            url: Some(view_url),
            external_url: None,
            single_use_sign_in,
        }))
    }

    fn computer_preview(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: PreviewInput = parse(input, "computer.preview")?;
        let snapshot = self.find_snapshot("computer.preview", &parsed.bot_id)?;
        if snapshot.provider_ref.is_none() || snapshot.state != ComputerState::Running {
            return Ok(to_value(&PreviewOutput { image: None }));
        }
        if let Some(run_id) = &parsed.run_id {
            let still_waiting = snapshot
                .waiting_run
                .as_ref()
                .is_some_and(|w| &w.run_id == run_id);
            if !still_waiting {
                return Ok(to_value(&PreviewOutput { image: None }));
            }
        }
        let image = self
            .supervisor
            .observe(parsed.bot_id.as_str(), snapshot.computer_id.as_str())
            .ok()
            .flatten()
            .map(|shot| {
                format!(
                    "data:{};base64,{}",
                    shot.mime_type,
                    encode_base64(&shot.bytes)
                )
            });
        Ok(to_value(&PreviewOutput { image }))
    }

    fn computer_terminal_url(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: BotIdInput = parse(input, "computer.terminalUrl")?;
        let snapshot = self.find_snapshot("computer.terminalUrl", &parsed.bot_id)?;
        let caps = kind_capabilities(snapshot.kind.as_str());
        if snapshot.provider_ref.is_none()
            || snapshot.state != ComputerState::Running
            || !caps.terminal
        {
            return Ok(to_value(&TerminalUrlOutput { url: None }));
        }
        if !holds_control(&snapshot) || snapshot.control_lease_id.is_none() {
            return Err(forbidden("Take control first."));
        }
        let url = self
            .supervisor
            .connect_terminal(parsed.bot_id.as_str(), snapshot.computer_id.as_str())
            .map_err(|e| machine_error(&e))?;
        Ok(to_value(&TerminalUrlOutput {
            url: url.map(|u| with_view_only(&u, false)),
        }))
    }
}

/// TS `withViewOnly` (computer-control.ts).
fn with_view_only(url: &str, view_only: bool) -> String {
    let join = if url.contains('?') { '&' } else { '?' };
    format!(
        "{url}{join}view_only={}",
        if view_only { "true" } else { "false" }
    )
}

/// TS `computer.input` payload mapping (routes/computer.ts): untyped
/// payload fields coerce with TS defaults per kind.
fn map_pointer_input(parsed: &ComputerPointerInput) -> Value {
    let payload = &parsed.payload;
    let sensitive = payload.get("sensitive") == Some(&Value::Bool(true));
    let text = |key: &str| match payload.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    let number = |key: &str, default: f64| match payload.get(key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        _ => default,
    };
    let mut mapped = Map::new();
    match parsed.kind {
        ComputerPointerKind::Key => {
            mapped.insert("kind".into(), json!("key"));
            mapped.insert("key".into(), json!(text("key")));
        }
        ComputerPointerKind::Clipboard => {
            mapped.insert("kind".into(), json!("clipboard"));
            mapped.insert("text".into(), json!(text("text")));
        }
        ComputerPointerKind::Scroll => {
            mapped.insert("kind".into(), json!("scroll"));
            let direction = match payload.get("direction") {
                Some(Value::String(s)) if s == "left" || s == "right" || s == "up" => s.clone(),
                _ => "down".to_owned(),
            };
            mapped.insert("direction".into(), json!(direction));
            mapped.insert("amount".into(), json!(number("amount", 3.0)));
            if let Some(x) = payload.get("x") {
                mapped.insert("x".into(), x.clone());
            }
            if let Some(y) = payload.get("y") {
                mapped.insert("y".into(), y.clone());
            }
        }
        ComputerPointerKind::Pointer => {
            mapped.insert("kind".into(), json!("pointer"));
            mapped.insert("x".into(), json!(number("x", 0.0)));
            mapped.insert("y".into(), json!(number("y", 0.0)));
            let button = match payload.get("button") {
                Some(Value::String(s)) if s == "right" => "right",
                _ => "left",
            };
            mapped.insert("button".into(), json!(button));
            let ty = match payload.get("type") {
                Some(Value::String(s))
                    if matches!(s.as_str(), "move" | "down" | "up" | "click") =>
                {
                    s.clone()
                }
                _ => "click".to_owned(),
            };
            mapped.insert("type".into(), json!(ty));
        }
    }
    mapped.insert("sensitive".into(), json!(sensitive));
    if let Some(Value::String(skill)) = payload.get("skillId")
        && !skill.is_empty()
    {
        mapped.insert("skillId".into(), json!(skill));
    }
    Value::Object(mapped)
}

/// Caller-typed workspace path: normalize `.`/`..` and refuse escapes
/// (TS `resolveBotWorkspacePath` -> BAD_REQUEST).
fn normalize_workspace_path(raw: &str) -> Result<String, RpcError> {
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(RpcError::bad_request("path escapes the workspace"));
                }
            }
            other => parts.push(other),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SizeGetInput {
    scope: SettingsScope,
}

const SIZE_AVAILABLE: [ComputerSize; 2] = [ComputerSize::Standard, ComputerSize::Large];

impl ComputerStore {
    fn computer_files(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ComputerFilesInput = parse(input, "computer.files")?;
        let path = normalize_workspace_path(&parsed.path)?;
        let snapshot = self.find_snapshot("computer.files", &parsed.bot_id)?;
        let prefix = if path == "/" {
            "/".to_owned()
        } else {
            format!("{path}/")
        };
        let entries: Vec<ComputerFileEntry> = snapshot
            .files
            .iter()
            .filter(|(name, _)| name.starts_with(&prefix) && !name[prefix.len()..].contains('/'))
            .map(|(name, file)| ComputerFileEntry {
                path: name.clone(),
                kind: if file.is_dir {
                    ComputerFileKind::Dir
                } else {
                    ComputerFileKind::File
                },
                size: file.content.len() as f64,
            })
            .collect();
        Ok(to_value(&entries))
    }

    fn stored_file(
        snapshot: &ComputerRecord,
        procedure: &str,
        path: &str,
    ) -> Result<(String, StoredFile), RpcError> {
        let normalized = normalize_workspace_path(path)?;
        match snapshot.files.get(&normalized) {
            Some(file) => Ok((normalized, file.clone())),
            None => Err(entity_not_found(procedure, "file", &normalized)),
        }
    }

    fn computer_read_file(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: rakazo_contracts::computers::ComputerFilePathInput =
            parse(input, "computer.readFile")?;
        let snapshot = self.find_snapshot("computer.readFile", &parsed.bot_id)?;
        let (_, file) = Self::stored_file(&snapshot, "computer.readFile", &parsed.path)?;
        if file.is_dir {
            return Err(RpcError::bad_request("path is a directory"));
        }
        if file.content.len() > MAX_TEXT_FILE_BYTES {
            return Err(RpcError::bad_request("file is too large to preview"));
        }
        let content = String::from_utf8(file.content)
            .map_err(|_| RpcError::bad_request("file is not a text file"))?;
        Ok(to_value(&ReadFileOutput {
            path: parsed.path,
            content,
        }))
    }

    fn computer_download_file(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: rakazo_contracts::computers::ComputerFilePathInput =
            parse(input, "computer.downloadFile")?;
        if parsed.path.trim().is_empty() {
            return Err(RpcError::bad_request(
                "computer.downloadFile: path must not be empty",
            ));
        }
        let snapshot = self.find_snapshot("computer.downloadFile", &parsed.bot_id)?;
        if snapshot.provider_ref.is_none() || snapshot.state != ComputerState::Running {
            return Err(conflict("Start the computer first."));
        }
        let (_, file) = Self::stored_file(&snapshot, "computer.downloadFile", &parsed.path)?;
        if file.content.len() > MAX_TRANSFER_BYTES {
            return Err(RpcError::bad_request("File exceeds the download limit."));
        }
        Ok(to_value(&DownloadFileOutput {
            path: parsed.path,
            content_base64: encode_base64(&file.content),
        }))
    }

    fn computer_upload_file(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: UploadFileInput = parse(input, "computer.uploadFile")?;
        if parsed.path.trim().is_empty() {
            return Err(RpcError::bad_request(
                "computer.uploadFile: path must not be empty",
            ));
        }
        let snapshot = self.find_snapshot("computer.uploadFile", &parsed.bot_id)?;
        if snapshot.provider_ref.is_none() || snapshot.state != ComputerState::Running {
            return Err(conflict("Start the computer first."));
        }
        if !holds_control(&snapshot) {
            return Err(forbidden("Take control first."));
        }
        let content = decode_base64(&parsed.content_base64)
            .ok_or_else(|| RpcError::bad_request("File exceeds the upload limit."))?;
        if content.len() > MAX_TRANSFER_BYTES {
            return Err(RpcError::bad_request("File exceeds the upload limit."));
        }
        let path = normalize_workspace_path(&parsed.path)?;
        let mut inner = self.lock();
        let record = inner
            .computers
            .iter_mut()
            .find(|r| r.bot_id == parsed.bot_id)
            .expect("snapshot existed");
        record.files.insert(
            path,
            StoredFile {
                is_dir: false,
                content,
            },
        );
        Ok(ok())
    }

    fn size_get(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SizeGetInput = parse(input, "cloudComputers.size.get")?;
        let inner = self.lock();
        let available: Vec<ComputerSize> = SIZE_AVAILABLE.to_vec();
        let setting = match parsed.scope {
            SettingsScope::Account => ComputerSizeSetting {
                saved_size: inner.account_size,
                size: inner.account_size.filter(|s| available.contains(s)),
                available,
                can_manage: true,
            },
            SettingsScope::Space => ComputerSizeSetting {
                saved_size: inner.space_size,
                // A Space following its members shows only a size one
                // of its computers kept for itself, else null.
                size: inner.space_size.filter(|s| available.contains(s)),
                available,
                can_manage: true,
            },
        };
        Ok(to_value(&setting))
    }

    fn size_set(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SetComputerSizeInput = parse(input, "cloudComputers.size.set")?;
        // Contract refine: an account always has a size; null is only
        // the Space "same as yours" choice.
        if parsed.scope == SettingsScope::Account && parsed.size.is_none() {
            return Err(RpcError::bad_request("Choose a computer size"));
        }
        if let Some(size) = parsed.size
            && !SIZE_AVAILABLE.contains(&size)
        {
            return Err(RpcError::bad_request(
                "Your plan does not include this computer size",
            ));
        }
        let mut inner = self.lock();
        match parsed.scope {
            SettingsScope::Account => inner.account_size = parsed.size,
            SettingsScope::Space => inner.space_size = parsed.size,
        }
        Ok(ok())
    }

    fn provider_get(&self, account: bool) -> Result<Value, RpcError> {
        let inner = self.lock();
        let saved = if account {
            &inner.account
        } else {
            &inner.deployment
        };
        Ok(to_value(&provider_view(saved, account, &self.supervisor)))
    }

    fn provider_update(&self, input: &Value, account: bool) -> Result<Value, RpcError> {
        let parsed: ComputerProviderUpdate = parse(input, "computerProvider.update")?;
        let provider = parsed.provider.trim().to_owned();
        if provider.is_empty() || provider.chars().count() > 64 {
            return Err(RpcError::bad_request(
                "computerProvider.update: provider must hold 1..=64 characters",
            ));
        }
        for (key, value) in &parsed.values {
            if key.chars().count() > 64 || value.trim().chars().count() > 4096 {
                return Err(RpcError::bad_request(VERIFICATION_FAILED));
            }
        }
        if provider != "default" && provider_descriptor(&provider).is_none() {
            return Err(RpcError::bad_request(UNKNOWN_PROVIDER));
        }
        let mut inner = self.lock();
        let slot = if account {
            &mut inner.account
        } else {
            &mut inner.deployment
        };
        if provider == "default" {
            *slot = None;
            drop(inner);
            let saved = if account {
                self.lock().account.clone()
            } else {
                self.lock().deployment.clone()
            };
            return Ok(to_value(&provider_view(&saved, account, &self.supervisor)));
        }
        let stored = checked_provider_settings(&provider, &parsed.values, slot.as_ref(), account)
            .map_err(|_| RpcError::bad_request(VERIFICATION_FAILED))?;
        drop(inner);
        self.supervisor
            .verify_provider(&stored.provider, &stored.values)
            .map_err(|_| RpcError::bad_request(VERIFICATION_FAILED))?;
        let mut inner = self.lock();
        if account {
            inner.account = Some(stored);
        } else {
            inner.deployment = Some(stored);
        }
        let saved = if account {
            inner.account.clone()
        } else {
            inner.deployment.clone()
        };
        Ok(to_value(&provider_view(&saved, account, &self.supervisor)))
    }

    fn sign_in_begin(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SignInBeginInput = parse(input, "computerProvider.account.signIn.begin")?;
        let provider = parsed.provider.trim().to_owned();
        if provider.is_empty() || provider.chars().count() > 64 {
            return Err(RpcError::bad_request(
                "computerProvider.account.signIn.begin: provider must hold 1..=64 characters",
            ));
        }
        let descriptor = provider_descriptor(&provider)
            .filter(|d| d.capabilities.per_account && d.capabilities.sign_in);
        if descriptor.is_none() {
            return Err(RpcError::bad_request(SIGN_IN_UNAVAILABLE));
        }
        let url = self
            .supervisor
            .sign_in_url(&provider, SEEDED_USER_ID)
            .map_err(|_| RpcError::bad_request(SIGN_IN_UNAVAILABLE))?;
        Ok(to_value(&UrlOutput { url }))
    }

    fn sign_in_complete(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ComputerSignInComplete =
            parse(input, "computerProvider.account.signIn.complete")?;
        if parsed.state.trim().is_empty()
            || parsed.state.chars().count() > 1024
            || parsed.code.trim().is_empty()
            || parsed.code.chars().count() > 4096
        {
            return Err(RpcError::bad_request(
                "computerProvider.account.signIn.complete: state and code are required",
            ));
        }
        // Offline state stand-in: `fake-state:<provider>:<userId>`, the
        // claims the real signed state carries (see FakeSupervisor).
        let Some(provider) = parsed
            .state
            .strip_prefix("fake-state:")
            .and_then(|rest| rest.split(':').next())
            .filter(|p| {
                provider_descriptor(p)
                    .is_some_and(|d| d.capabilities.per_account && d.capabilities.sign_in)
            })
            .map(str::to_owned)
        else {
            return Err(RpcError::bad_request(SIGN_IN_UNAVAILABLE));
        };
        self.supervisor
            .exchange_sign_in(&provider, &parsed.code)
            .map_err(|_| RpcError::bad_request(SIGN_IN_UNAVAILABLE))?;
        let mut inner = self.lock();
        inner.account = Some(StoredSettings {
            provider,
            values: BTreeMap::new(),
            grant: true,
        });
        let saved = inner.account.clone();
        Ok(to_value(&provider_view(&saved, true, &self.supervisor)))
    }
}

fn field(
    key: &str,
    label: &str,
    kind: rakazo_contracts::models::ProviderSettingsFieldKind,
    required: bool,
) -> ProviderSettingsField {
    ProviderSettingsField {
        key: key.to_owned(),
        label: label.to_owned(),
        kind,
        required,
        options: None,
        validation: None,
        destination: None,
        default_value: None,
        placeholder: None,
        description: None,
        advanced: None,
        visible_when: None,
        min_length: None,
        max_length: None,
        checks: None,
        required_message: None,
        scopes_secrets: None,
    }
}

/// Seeded provider descriptors, mirroring the TS fake registry's
/// desktop form (adapters fake-computer-settings.test-support.ts)
/// plus one deployment-only cloud provider.
fn provider_descriptors() -> Vec<ComputerProviderDescriptor> {
    use rakazo_contracts::models::ProviderSettingsFieldKind as Kind;
    let mut mcp_url = field("mcpUrl", "Gateway URL", Kind::Url, true);
    mcp_url.validation = Some("public-https".to_owned());
    let mut mcp_token = field("mcpToken", "Gateway token", Kind::Secret, true);
    mcp_token.destination = Some("mcpUrl".to_owned());
    vec![
        ComputerProviderDescriptor {
            id: "desktop".to_owned(),
            display_name: "Test desktop".to_owned(),
            fields: vec![
                field("desktopId", "Desktop ID", Kind::Text, true),
                field("endUserId", "End user ID", Kind::Text, true),
                field("accessKeyId", "Access key ID", Kind::Secret, true),
                field("accessKeySecret", "Access key secret", Kind::Secret, true),
                mcp_url,
                mcp_token,
            ],
            capabilities: ComputerProviderCapabilities {
                per_account: true,
                sign_in: true,
            },
        },
        ComputerProviderDescriptor {
            id: "e2b".to_owned(),
            display_name: "E2B".to_owned(),
            fields: vec![field("apiKey", "API key", Kind::Secret, true)],
            capabilities: ComputerProviderCapabilities {
                per_account: false,
                sign_in: false,
            },
        },
    ]
}

fn provider_descriptor(id: &str) -> Option<ComputerProviderDescriptor> {
    provider_descriptors().into_iter().find(|d| d.id == id)
}

fn provider_view(
    saved: &Option<StoredSettings>,
    account: bool,
    supervisor: &Arc<dyn ComputerSupervisor>,
) -> ComputerProviderSettings {
    let provider = saved
        .as_ref()
        .map(|s| s.provider.clone())
        .unwrap_or_else(|| "default".to_owned());
    let mut values = BTreeMap::new();
    let mut saved_secrets = BTreeMap::new();
    let same = saved.as_ref().is_some_and(|s| s.provider == provider);
    if same {
        let stored = saved.as_ref().expect("same provider");
        if !stored.grant
            && let Some(descriptor) = provider_descriptor(&provider) {
                for f in &descriptor.fields {
                    let value = stored.values.get(&f.key).cloned().unwrap_or_default();
                    if f.kind == rakazo_contracts::models::ProviderSettingsFieldKind::Secret {
                        saved_secrets.insert(f.key.clone(), !value.is_empty());
                    } else {
                        values.insert(f.key.clone(), value);
                    }
                }
            }
    }
    let providers = provider_descriptors()
        .into_iter()
        .filter(|d| !account || d.capabilities.per_account)
        .map(|mut d| {
            if account && d.capabilities.per_account {
                d.capabilities.sign_in = supervisor.sign_in_available(&d.id);
            } else {
                d.capabilities.sign_in = false;
            }
            d
        })
        .collect();
    ComputerProviderSettings {
        provider: provider.clone(),
        default_provider: "docker".to_owned(),
        providers,
        values,
        saved_secrets,
        signed_in: match saved {
            Some(s) if s.provider == provider && s.grant => {
                Some(rakazo_contracts::computers::ComputerSignedIn::Active)
            }
            _ => None,
        },
    }
}

/// TS `checkedSettings` offline: unknown keys, missing required
/// (blank secrets keep saved ones), and non-public-https URLs fail;
/// the caller maps every failure to the safe verification message.
fn checked_provider_settings(
    provider: &str,
    values: &BTreeMap<String, String>,
    previous: Option<&StoredSettings>,
    account: bool,
) -> Result<StoredSettings, ()> {
    let descriptor = provider_descriptor(provider).ok_or(())?;
    if account && !descriptor.capabilities.per_account {
        return Err(());
    }
    let mut merged = values.clone();
    for key in merged.keys() {
        if !descriptor.fields.iter().any(|f| &f.key == key) {
            return Err(());
        }
    }
    let saved_same = previous.filter(|p| p.provider == provider);
    for f in &descriptor.fields {
        let current = merged.get(&f.key).map(|v| v.trim()).unwrap_or("");
        if current.is_empty()
            && f.kind == rakazo_contracts::models::ProviderSettingsFieldKind::Secret
            && let Some(saved) = saved_same
            && let Some(kept) = saved.values.get(&f.key)
        {
            merged.insert(f.key.clone(), kept.clone());
            continue;
        }
        if f.required && current.is_empty() {
            return Err(());
        }
        if f.kind == rakazo_contracts::models::ProviderSettingsFieldKind::Url
            && !current.is_empty()
            && !is_public_https(current)
        {
            return Err(());
        }
    }
    Ok(StoredSettings {
        provider: provider.to_owned(),
        values: merged,
        grant: false,
    })
}

fn is_public_https(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    if value.contains('@') || value.contains('#') {
        return false;
    }
    let host = rest.split('/').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("");
    !host.is_empty()
        && host != "localhost"
        && !host.ends_with(".local")
        && !host.ends_with(".internal")
        && host != "metadata.google.internal"
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::new();
    for chunk in clean.chunks(4) {
        let mut vals = [0u32; 4];
        let mut pad = 0;
        for (i, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                pad += 1;
                vals[i] = 0;
            } else {
                vals[i] = B64.iter().position(|&x| x == c)? as u32;
            }
        }
        let n = (vals[0] << 18) | (vals[1] << 12) | (vals[2] << 6) | vals[3];
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn seed_computers() -> Vec<ComputerRecord> {
    let mut chief_files: BTreeMap<String, StoredFile> = BTreeMap::new();
    chief_files.insert(
        "/notes.txt".into(),
        StoredFile {
            is_dir: false,
            content: b"hello computer".to_vec(),
        },
    );
    chief_files.insert(
        "/workspace".into(),
        StoredFile {
            is_dir: true,
            content: Vec::new(),
        },
    );
    chief_files.insert(
        "/workspace/todo.md".into(),
        StoredFile {
            is_dir: false,
            content: b"# Todo\n".to_vec(),
        },
    );
    let cmd = |execution_id: &str,
               kind: ComputerCommandKind,
               command: &str,
               status: ComputerCommandStatus,
               exit_code: Option<i64>,
               output: &str,
               created_at: &str|
     -> ComputerCommandWithCreatedAt {
        ComputerCommandWithCreatedAt {
            command: ComputerCommand {
                execution_id: execution_id.to_owned(),
                kind,
                command: command.to_owned(),
                cwd: "/workspace".to_owned(),
                status,
                exit_code,
                output: output.to_owned(),
                bytes: None,
            },
            created_at: created_at.to_owned(),
        }
    };
    vec![
        ComputerRecord {
            bot_id: id("bot_fixture_chief"),
            bot_name: "Chief".to_owned(),
            computer_id: id("computer_fixture_chief"),
            mode: ComputerMode::Team,
            kind: SandboxKind::new("docker").expect("kind"),
            state: ComputerState::Running,
            provider_ref: Some("docker-ref-chief".to_owned()),
            control_holder: ComputerControlHolder::Bot,
            control_bot_id: None,
            control_user_id: None,
            control_lease_id: None,
            control_lease_expires_at: None,
            home_revision: Some("rev-chief-1".to_owned()),
            busy_bot_name: None,
            takeover_requested: true,
            waiting_run: Some(WaitingRun {
                run_id: id("run_waiting_fixture"),
                user_id: SEEDED_USER_ID.to_owned(),
            }),
            disk_percent: Some(92),
            disk_dismissed_percent: None,
            shared: true,
            repair_blocked: false,
            files: chief_files,
            home_versions: vec![
                ComputerHomeVersion {
                    id: id("homever_chief_2"),
                    saved_at: iso_seed("2026-12-10T00:00:00.000Z"),
                },
                ComputerHomeVersion {
                    id: id("homever_chief_1"),
                    saved_at: iso_seed(SEED_TIME),
                },
            ],
            commands: vec![
                cmd(
                    "exec_1",
                    ComputerCommandKind::Shell,
                    "ls",
                    ComputerCommandStatus::Running,
                    None,
                    "",
                    "2026-12-11T00:00:01.000Z",
                ),
                cmd(
                    "exec_1",
                    ComputerCommandKind::Shell,
                    "ls",
                    ComputerCommandStatus::Done,
                    Some(0),
                    "notes.txt",
                    "2026-12-11T00:00:02.000Z",
                ),
                cmd(
                    "exec_2",
                    ComputerCommandKind::WriteFile,
                    "/workspace/todo.md",
                    ComputerCommandStatus::Done,
                    Some(0),
                    "",
                    "2026-12-11T00:00:03.000Z",
                ),
            ],
        },
        ComputerRecord {
            bot_id: id("bot_fixture_helper"),
            bot_name: "Helper".to_owned(),
            computer_id: id("computer_fixture_helper"),
            mode: ComputerMode::Team,
            kind: SandboxKind::new("docker").expect("kind"),
            state: ComputerState::Stopped,
            provider_ref: Some("docker-ref-helper".to_owned()),
            control_holder: ComputerControlHolder::Bot,
            control_bot_id: None,
            control_user_id: None,
            control_lease_id: None,
            control_lease_expires_at: None,
            home_revision: Some("rev-helper-1".to_owned()),
            busy_bot_name: None,
            takeover_requested: false,
            waiting_run: None,
            disk_percent: None,
            disk_dismissed_percent: None,
            shared: true,
            repair_blocked: false,
            files: BTreeMap::new(),
            home_versions: vec![ComputerHomeVersion {
                id: id("homever_helper_1"),
                saved_at: iso_seed(SEED_TIME),
            }],
            commands: Vec::new(),
        },
        ComputerRecord {
            bot_id: id("bot_fixture_local"),
            bot_name: "Local".to_owned(),
            computer_id: id("computer_fixture_local"),
            mode: ComputerMode::Dedicated,
            kind: SandboxKind::new("desktop").expect("kind"),
            state: ComputerState::Stopped,
            provider_ref: None,
            control_holder: ComputerControlHolder::Bot,
            control_bot_id: None,
            control_user_id: None,
            control_lease_id: None,
            control_lease_expires_at: None,
            home_revision: Some("empty".to_owned()),
            busy_bot_name: None,
            takeover_requested: false,
            waiting_run: None,
            disk_percent: None,
            disk_dismissed_percent: None,
            shared: false,
            repair_blocked: false,
            files: BTreeMap::new(),
            home_versions: Vec::new(),
            commands: Vec::new(),
        },
    ]
}

fn iso_seed(value: &str) -> rakazo_contracts::ids::IsoDate {
    rakazo_contracts::ids::IsoDate::new(value.to_owned()).expect("seed timestamp")
}

fn seed_updates() -> Vec<ComputerUpdate> {
    vec![
        ComputerUpdate {
            can_release_reservation: None,
            action: ComputerUpdateAction::Update,
            id: id("update_fixture_failed"),
            bot_id: id("bot_fixture_chief"),
            name: "Chief".to_owned(),
            mode: ComputerMode::Team,
            status: ComputerUpdateStatus::Failed,
            stage: ComputerUpdateStage::Reconnecting,
        },
        ComputerUpdate {
            can_release_reservation: None,
            action: ComputerUpdateAction::Recover,
            id: id("update_fixture_running"),
            bot_id: id("bot_fixture_helper"),
            name: "Helper".to_owned(),
            mode: ComputerMode::Team,
            status: ComputerUpdateStatus::Running,
            stage: ComputerUpdateStage::Saving,
        },
    ]
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` route in rpc.rs (matchit priority).
fn procedure_route(
    domain: &'static str,
    procedure: &'static str,
) -> MethodRouter<Arc<ComputerStore>> {
    post(
        move |State(store): State<Arc<ComputerStore>>, body: Bytes| async move {
            handle_envelope(&store, domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &Arc<ComputerStore>,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    match store.dispatch(domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// Router for the computer procedures with a freshly seeded store.
pub fn router() -> Router {
    router_with_store(Arc::new(ComputerStore::new_seeded()))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
pub fn router_with_store(store: Arc<ComputerStore>) -> Router {
    Router::new()
        .route(
            "/rpc/computer/status",
            procedure_route("computer", "status"),
        )
        .route("/rpc/computer/boot", procedure_route("computer", "boot"))
        .route("/rpc/computer/stop", procedure_route("computer", "stop"))
        .route(
            "/rpc/computer/recover",
            procedure_route("computer", "recover"),
        )
        .route("/rpc/computer/reset", procedure_route("computer", "reset"))
        .route(
            "/rpc/computer/update",
            procedure_route("computer", "update"),
        )
        .route(
            "/rpc/computer/updates",
            procedure_route("computer", "updates"),
        )
        .route(
            "/rpc/computer/releaseInterrupted",
            procedure_route("computer", "releaseInterrupted"),
        )
        .route(
            "/rpc/computer/dismissUpdate",
            procedure_route("computer", "dismissUpdate"),
        )
        .route(
            "/rpc/computer/dismissDiskWarning",
            procedure_route("computer", "dismissDiskWarning"),
        )
        .route(
            "/rpc/computer/homeVersions",
            procedure_route("computer", "homeVersions"),
        )
        .route(
            "/rpc/computer/restoreHomeVersion",
            procedure_route("computer", "restoreHomeVersion"),
        )
        .route(
            "/rpc/computer/takeover",
            procedure_route("computer", "takeover"),
        )
        .route(
            "/rpc/computer/release",
            procedure_route("computer", "release"),
        )
        .route("/rpc/computer/input", procedure_route("computer", "input"))
        .route("/rpc/computer/files", procedure_route("computer", "files"))
        .route(
            "/rpc/computer/readFile",
            procedure_route("computer", "readFile"),
        )
        .route(
            "/rpc/computer/downloadFile",
            procedure_route("computer", "downloadFile"),
        )
        .route(
            "/rpc/computer/uploadFile",
            procedure_route("computer", "uploadFile"),
        )
        .route(
            "/rpc/computer/terminalUrl",
            procedure_route("computer", "terminalUrl"),
        )
        .route(
            "/rpc/computer/commands",
            procedure_route("computer", "commands"),
        )
        .route(
            "/rpc/computer/screenUrl",
            procedure_route("computer", "screenUrl"),
        )
        .route(
            "/rpc/computer/preview",
            procedure_route("computer", "preview"),
        )
        .route(
            "/rpc/computer/heartbeat",
            procedure_route("computer", "heartbeat"),
        )
        .route(
            "/rpc/cloudComputers/size/get",
            procedure_route("cloudComputers/size", "get"),
        )
        .route(
            "/rpc/cloudComputers/size/set",
            procedure_route("cloudComputers/size", "set"),
        )
        .route(
            "/rpc/computerProvider/get",
            procedure_route("computerProvider", "get"),
        )
        .route(
            "/rpc/computerProvider/update",
            procedure_route("computerProvider", "update"),
        )
        .route(
            "/rpc/computerProvider/account/get",
            procedure_route("computerProvider/account", "get"),
        )
        .route(
            "/rpc/computerProvider/account/update",
            procedure_route("computerProvider/account", "update"),
        )
        .route(
            "/rpc/computerProvider/account/signIn/begin",
            procedure_route("computerProvider/account/signIn", "begin"),
        )
        .route(
            "/rpc/computerProvider/account/signIn/complete",
            procedure_route("computerProvider/account/signIn", "complete"),
        )
        .with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use rakazo_contracts::computers::{
        encode_terminal_frame, encode_terminal_input, encode_terminal_resize,
    };
    use tower::ServiceExt;

    fn store() -> ComputerStore {
        ComputerStore::new_seeded()
    }

    #[test]
    fn status_shapes_and_disk_warning_dismissal() {
        let store = store();
        let status = store
            .dispatch("computer", "status", &json!({"botId": "bot_fixture_chief"}))
            .unwrap();
        assert_eq!(status["botId"], "bot_fixture_chief");
        assert_eq!(status["computerId"], "computer_fixture_chief");
        assert_eq!(status["state"], "running");
        assert_eq!(status["mode"], "team");
        assert_eq!(status["kind"], "docker");
        assert_eq!(status["controlHolder"], "bot");
        assert_eq!(status["controlBotId"], Value::Null);
        assert_eq!(status["screenAvailable"], true);
        assert_eq!(status["screenWidth"], 1280);
        assert_eq!(status["canUpdate"], true);
        assert_eq!(status["terminalAvailable"], true);
        assert_eq!(status["diskFullPercent"], 92);
        assert_eq!(status["takeoverRequested"], true);
        assert!(status.get("runsOnUserMachine").is_none());

        let local = store
            .dispatch("computer", "status", &json!({"botId": "bot_fixture_local"}))
            .unwrap();
        assert_eq!(local["state"], "stopped");
        assert_eq!(local["mode"], "dedicated");
        assert_eq!(local["runsOnUserMachine"], true);
        assert_eq!(local["canUpdate"], false);

        let missing = store
            .dispatch("computer", "status", &json!({"botId": "bot_nope"}))
            .unwrap_err();
        assert_eq!((missing.code, missing.status), ("NOT_FOUND", 404));
        let invalid = store
            .dispatch("computer", "status", &json!({}))
            .unwrap_err();
        assert_eq!((invalid.code, invalid.status), ("BAD_REQUEST", 400));

        let dismissed = store
            .dispatch(
                "computer",
                "dismissDiskWarning",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        assert_eq!(dismissed, json!({"ok": true}));
        let after = store
            .dispatch("computer", "status", &json!({"botId": "bot_fixture_chief"}))
            .unwrap();
        assert!(after.get("diskFullPercent").is_none());
    }

    #[test]
    fn boot_stop_repair_and_reset_transitions() {
        let store = store();
        let booted = store
            .dispatch("computer", "boot", &json!({"botId": "bot_fixture_helper"}))
            .unwrap();
        assert_eq!(booted["state"], "running");

        // Expected-computer mismatch conflicts (assertComputerRepairTarget).
        let stale = store
            .dispatch(
                "computer",
                "recover",
                &json!({"botId": "bot_fixture_helper", "expectedComputerId": "computer_nope"}),
            )
            .unwrap_err();
        assert_eq!((stale.code, stale.status), ("CONFLICT", 409));

        let recovered = store
            .dispatch(
                "computer",
                "recover",
                &json!({"botId": "bot_fixture_helper", "expectedComputerId": "computer_fixture_helper"}),
            )
            .unwrap();
        assert_eq!(recovered["action"], "recover");
        assert_eq!(recovered["status"], "queued");
        assert_eq!(recovered["stage"], "preparing");
        assert_eq!(recovered["name"], "Helper");

        let updated = store
            .dispatch("computer", "update", &json!({"botId": "bot_fixture_chief"}))
            .unwrap();
        assert_eq!(updated["action"], "update");

        // Desktop kind has no in-place repair.
        let refused = store
            .dispatch("computer", "update", &json!({"botId": "bot_fixture_local"}))
            .unwrap_err();
        assert_eq!((refused.code, refused.status), ("BAD_REQUEST", 400));
        assert!(refused.message.contains("not available on this device"));

        let reset = store
            .dispatch("computer", "reset", &json!({"botId": "bot_fixture_local"}))
            .unwrap();
        assert_eq!(reset["state"], "running");
        assert_eq!(reset["computerId"], "computer_replaced_1");

        let stopped = store
            .dispatch("computer", "stop", &json!({"botId": "bot_fixture_helper"}))
            .unwrap();
        assert_eq!(stopped["state"], "stopped");
        assert_eq!(stopped["screenAvailable"], false);
    }

    #[test]
    fn updates_list_and_dismiss_failed_only() {
        let store = store();
        let updates = store.dispatch("computer", "updates", &Value::Null).unwrap();
        let rows = updates.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], "update_fixture_failed");
        assert_eq!(rows[0]["status"], "failed");

        let dismissed = store
            .dispatch(
                "computer",
                "dismissUpdate",
                &json!({"id": "update_fixture_failed"}),
            )
            .unwrap();
        assert_eq!(dismissed, json!({"ok": true}));
        // Dismissing a running or unknown update is a no-op ok (TS).
        let noop = store
            .dispatch(
                "computer",
                "dismissUpdate",
                &json!({"id": "update_fixture_running"}),
            )
            .unwrap();
        assert_eq!(noop, json!({"ok": true}));

        let after = store.dispatch("computer", "updates", &Value::Null).unwrap();
        let rows = after.as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "update_fixture_running");

        let forbidden = store
            .dispatch(
                "computer",
                "releaseInterrupted",
                &json!({"id": "update_fixture_running", "workersStopped": true}),
            )
            .unwrap_err();
        assert_eq!((forbidden.code, forbidden.status), ("FORBIDDEN", 403));
        let invalid = store
            .dispatch(
                "computer",
                "releaseInterrupted",
                &json!({"id": "update_fixture_running", "workersStopped": false}),
            )
            .unwrap_err();
        assert_eq!(invalid.status, 400);
    }

    #[test]
    fn home_versions_restore_and_desktop_refusal() {
        let store = store();
        let versions = store
            .dispatch(
                "computer",
                "homeVersions",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        assert_eq!(versions.as_array().unwrap().len(), 2);
        assert_eq!(versions[0]["id"], "homever_chief_2");

        let local = store
            .dispatch(
                "computer",
                "homeVersions",
                &json!({"botId": "bot_fixture_local"}),
            )
            .unwrap();
        assert!(local.as_array().unwrap().is_empty());

        let restored = store
            .dispatch(
                "computer",
                "restoreHomeVersion",
                &json!({"botId": "bot_fixture_chief", "versionId": "homever_chief_1"}),
            )
            .unwrap();
        assert_eq!(restored, json!({"ok": true}));
        let status = store
            .dispatch("computer", "status", &json!({"botId": "bot_fixture_chief"}))
            .unwrap();
        assert_eq!(status["homeRevision"], "homever_chief_1");

        let missing = store
            .dispatch(
                "computer",
                "restoreHomeVersion",
                &json!({"botId": "bot_fixture_chief", "versionId": "homever_nope"}),
            )
            .unwrap_err();
        assert_eq!(missing.status, 404);

        let refused = store
            .dispatch(
                "computer",
                "restoreHomeVersion",
                &json!({"botId": "bot_fixture_local", "versionId": "homever_chief_1"}),
            )
            .unwrap_err();
        assert_eq!((refused.code, refused.status), ("BAD_REQUEST", 400));
    }

    #[test]
    fn takeover_heartbeat_input_screen_preview_and_release() {
        let fake = Arc::new(FakeSupervisor::new());
        let store = ComputerStore::with_supervisor(fake.clone());

        // Stopped computer cannot be taken.
        let stopped = store
            .dispatch(
                "computer",
                "takeover",
                &json!({"botId": "bot_fixture_helper"}),
            )
            .unwrap_err();
        assert_eq!((stopped.code, stopped.status), ("BAD_REQUEST", 400));
        assert!(stopped.message.contains("computer must be running"));

        // Screen before takeover is view-only.
        let screen = store
            .dispatch(
                "computer",
                "screenUrl",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        assert_eq!(
            screen["url"],
            "https://screen.example.com/computer_fixture_chief?session=fake&view_only=true"
        );

        let taken = store
            .dispatch(
                "computer",
                "takeover",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        let lease = taken["leaseId"].as_str().unwrap().to_owned();
        assert!(!taken["expiresAt"].as_str().unwrap().is_empty());

        // Re-take renews the same lease; reject conflicts.
        let renewed = store
            .dispatch(
                "computer",
                "takeover",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        assert_eq!(renewed["leaseId"], lease);
        let rejected = store
            .dispatch(
                "computer",
                "takeover",
                &json!({"botId": "bot_fixture_chief", "existingLease": "reject"}),
            )
            .unwrap_err();
        assert_eq!((rejected.code, rejected.status), ("CONFLICT", 409));

        let heartbeat = store
            .dispatch(
                "computer",
                "heartbeat",
                &json!({"botId": "bot_fixture_chief", "controlLeaseId": lease}),
            )
            .unwrap();
        assert_eq!(heartbeat, json!({"ok": true}));
        let stale = store
            .dispatch(
                "computer",
                "heartbeat",
                &json!({"botId": "bot_fixture_chief", "controlLeaseId": "lease_nope"}),
            )
            .unwrap_err();
        assert_eq!((stale.code, stale.status), ("CONFLICT", 409));

        // Input reaches the supervisor only while holding control.
        let input = store
            .dispatch(
                "computer",
                "input",
                &json!({"botId": "bot_fixture_chief", "kind": "key", "payload": {"key": "Enter"}}),
            )
            .unwrap();
        assert_eq!(input, json!({"ok": true}));
        assert!(
            fake.calls().iter().any(|c| c.contains(r#""key":"Enter""#)),
            "{:?}",
            fake.calls()
        );

        let interactive = store
            .dispatch(
                "computer",
                "screenUrl",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        assert!(
            interactive["url"]
                .as_str()
                .unwrap()
                .ends_with("view_only=false")
        );
        let stale_screen = store
            .dispatch(
                "computer",
                "screenUrl",
                &json!({"botId": "bot_fixture_chief", "controlLeaseId": "lease_nope"}),
            )
            .unwrap_err();
        assert_eq!(stale_screen.status, 409);

        let preview = store
            .dispatch(
                "computer",
                "preview",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        assert_eq!(preview["image"], "data:image/png;base64,ZmFrZS1zY3JlZW4=");
        let wrong_run = store
            .dispatch(
                "computer",
                "preview",
                &json!({"botId": "bot_fixture_chief", "runId": "run_nope"}),
            )
            .unwrap();
        assert_eq!(wrong_run["image"], Value::Null);

        // Release answering the waiting run ends control and the wait.
        let released = store
            .dispatch(
                "computer",
                "release",
                &json!({"botId": "bot_fixture_chief", "reason": "done", "runId": "run_waiting_fixture"}),
            )
            .unwrap();
        assert_eq!(released, json!({"ok": true}));
        let refused = store
            .dispatch(
                "computer",
                "release",
                &json!({"botId": "bot_fixture_chief", "reason": "done", "runId": "run_waiting_fixture"}),
            )
            .unwrap_err();
        assert_eq!((refused.code, refused.status), ("CONFLICT", 409));
        assert!(refused.message.contains("no longer waiting"));

        // After release, input is forbidden again.
        let denied = store
            .dispatch(
                "computer",
                "input",
                &json!({"botId": "bot_fixture_chief", "kind": "key", "payload": {}}),
            )
            .unwrap_err();
        assert_eq!((denied.code, denied.status), ("FORBIDDEN", 403));
    }

    #[test]
    fn commands_fold_and_terminal_framing_shapes() {
        let store = store();
        let commands = store
            .dispatch(
                "computer",
                "commands",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        let rows = commands.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        // Running folds into done for the same execution, in start order.
        assert_eq!(rows[0]["executionId"], "exec_1");
        assert_eq!(rows[0]["status"], "done");
        assert_eq!(rows[0]["exitCode"], 0);
        assert!(rows[0]["createdAt"].as_str().unwrap().contains("T00:00:"));
        assert_eq!(rows[1]["kind"], "write_file");

        // terminal.ts framing: [kind:u8][length:u32be][payload].
        assert_eq!(encode_terminal_input("hi"), vec![0, 0, 0, 0, 2, b'h', b'i']);
        assert_eq!(
            encode_terminal_frame(1, b"ab"),
            vec![1, 0, 0, 0, 2, b'a', b'b']
        );
        let resize = encode_terminal_resize(80, 24);
        assert_eq!(resize, vec![1, 0, 0, 0, 4, 0, 80, 0, 24]);
        // Sizes clamp to 1..=1000.
        let clamped = encode_terminal_resize(0, 5000);
        assert_eq!(clamped[5..9], [0, 1, 3, 232]);
        // A run of a done event after done does not resurrect it.
        let folded = fold_computer_commands(vec![
            ComputerCommand {
                execution_id: "e1".into(),
                kind: ComputerCommandKind::Shell,
                command: "ls".into(),
                cwd: "/".into(),
                status: ComputerCommandStatus::Done,
                exit_code: Some(0),
                output: "ok".into(),
                bytes: None,
            },
            ComputerCommand {
                execution_id: "e1".into(),
                kind: ComputerCommandKind::Shell,
                command: "ls".into(),
                cwd: "/".into(),
                status: ComputerCommandStatus::Running,
                exit_code: None,
                output: String::new(),
                bytes: None,
            },
        ]);
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].status, ComputerCommandStatus::Done);
    }

    #[test]
    fn files_read_download_upload_and_guards() {
        let store = store();
        let root = store
            .dispatch("computer", "files", &json!({"botId": "bot_fixture_chief"}))
            .unwrap();
        let paths: Vec<&str> = root
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["/notes.txt", "/workspace"]);
        let workspace = store
            .dispatch(
                "computer",
                "files",
                &json!({"botId": "bot_fixture_chief", "path": "/workspace"}),
            )
            .unwrap();
        assert_eq!(workspace.as_array().unwrap().len(), 1);
        assert_eq!(workspace[0]["kind"], "file");

        let escape = store
            .dispatch(
                "computer",
                "files",
                &json!({"botId": "bot_fixture_chief", "path": "../etc"}),
            )
            .unwrap_err();
        assert_eq!(escape.status, 400);

        let read = store
            .dispatch(
                "computer",
                "readFile",
                &json!({"botId": "bot_fixture_chief", "path": "/notes.txt"}),
            )
            .unwrap();
        assert_eq!(read["content"], "hello computer");
        let missing = store
            .dispatch(
                "computer",
                "readFile",
                &json!({"botId": "bot_fixture_chief", "path": "/nope.txt"}),
            )
            .unwrap_err();
        assert_eq!(missing.status, 404);
        let dir = store
            .dispatch(
                "computer",
                "readFile",
                &json!({"botId": "bot_fixture_chief", "path": "/workspace"}),
            )
            .unwrap_err();
        assert_eq!(dir.status, 400);

        let download = store
            .dispatch(
                "computer",
                "downloadFile",
                &json!({"botId": "bot_fixture_chief", "path": "/notes.txt"}),
            )
            .unwrap();
        assert_eq!(
            decode_base64(download["contentBase64"].as_str().unwrap()).unwrap(),
            b"hello computer"
        );

        // Upload needs a running computer and held control.
        let denied = store
            .dispatch(
                "computer",
                "uploadFile",
                &json!({"botId": "bot_fixture_chief", "path": "/workspace/up.txt", "contentBase64": "aGk="}),
            )
            .unwrap_err();
        assert_eq!((denied.code, denied.status), ("FORBIDDEN", 403));
        store
            .dispatch(
                "computer",
                "takeover",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        let uploaded = store
            .dispatch(
                "computer",
                "uploadFile",
                &json!({"botId": "bot_fixture_chief", "path": "/workspace/up.txt", "contentBase64": "aGk="}),
            )
            .unwrap();
        assert_eq!(uploaded, json!({"ok": true}));
        let read_back = store
            .dispatch(
                "computer",
                "readFile",
                &json!({"botId": "bot_fixture_chief", "path": "/workspace/up.txt"}),
            )
            .unwrap();
        assert_eq!(read_back["content"], "hi");

        // Stopped computer refuses downloads with CONFLICT.
        let stopped = store
            .dispatch(
                "computer",
                "downloadFile",
                &json!({"botId": "bot_fixture_helper", "path": "/notes.txt"}),
            )
            .unwrap_err();
        assert_eq!((stopped.code, stopped.status), ("CONFLICT", 409));
    }

    #[test]
    fn terminal_url_requires_control_and_capability() {
        let store = store();
        let nodef = store
            .dispatch(
                "computer",
                "terminalUrl",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap_err();
        assert_eq!((nodef.code, nodef.status), ("FORBIDDEN", 403));
        store
            .dispatch(
                "computer",
                "takeover",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        let url = store
            .dispatch(
                "computer",
                "terminalUrl",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        assert_eq!(
            url["url"],
            "https://terminal.example.com/computer_fixture_chief?view_only=false"
        );
        // Desktop kind: no terminal capability, null even stopped.
        let local = store
            .dispatch(
                "computer",
                "terminalUrl",
                &json!({"botId": "bot_fixture_local"}),
            )
            .unwrap();
        assert_eq!(local["url"], Value::Null);
        let screen = store
            .dispatch(
                "computer",
                "screenUrl",
                &json!({"botId": "bot_fixture_local"}),
            )
            .unwrap();
        assert_eq!(screen["url"], Value::Null);
    }

    #[test]
    fn cloud_size_get_set_and_refine_validation() {
        let store = store();
        let account = store
            .dispatch("cloudComputers/size", "get", &json!({"scope": "account"}))
            .unwrap();
        assert_eq!(account["savedSize"], "standard");
        assert_eq!(account["size"], "standard");
        assert_eq!(account["available"], json!(["standard", "large"]));
        assert_eq!(account["canManage"], true);

        let space = store
            .dispatch("cloudComputers/size", "get", &json!({"scope": "space"}))
            .unwrap();
        assert_eq!(space["savedSize"], Value::Null);
        assert_eq!(space["size"], Value::Null);

        // Account + null violates the contract refine.
        let refused = store
            .dispatch(
                "cloudComputers/size",
                "set",
                &json!({"scope": "account", "size": null}),
            )
            .unwrap_err();
        assert_eq!((refused.code, refused.status), ("BAD_REQUEST", 400));
        // Size outside the plan refuses.
        let unplanned = store
            .dispatch(
                "cloudComputers/size",
                "set",
                &json!({"scope": "account", "size": "xlarge"}),
            )
            .unwrap_err();
        assert_eq!(unplanned.status, 400);
        assert!(unplanned.message.contains("plan does not include"));
        let bad_scope = store
            .dispatch("cloudComputers/size", "get", &json!({"scope": "bogus"}))
            .unwrap_err();
        assert_eq!(bad_scope.status, 400);

        let set = store
            .dispatch(
                "cloudComputers/size",
                "set",
                &json!({"scope": "account", "size": "large"}),
            )
            .unwrap();
        assert_eq!(set, json!({"ok": true}));
        let space_set = store
            .dispatch(
                "cloudComputers/size",
                "set",
                &json!({"scope": "space", "size": null}),
            )
            .unwrap();
        assert_eq!(space_set, json!({"ok": true}));
        let after = store
            .dispatch("cloudComputers/size", "get", &json!({"scope": "account"}))
            .unwrap();
        assert_eq!(after["savedSize"], "large");
        assert_eq!(after["size"], "large");
    }

    #[test]
    fn provider_settings_validation_and_secret_keeping() {
        let store = store();
        let initial = store
            .dispatch("computerProvider", "get", &Value::Null)
            .unwrap();
        assert_eq!(initial["provider"], "default");
        assert_eq!(initial["defaultProvider"], "docker");
        assert_eq!(initial["signedIn"], Value::Null);
        let ids: Vec<&str> = initial["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["desktop", "e2b"]);
        assert_eq!(initial["providers"][0]["capabilities"]["signIn"], false);

        // Unknown provider and missing required fields fail safe.
        let unknown = store
            .dispatch(
                "computerProvider",
                "update",
                &json!({"provider": "nope", "values": {}}),
            )
            .unwrap_err();
        assert_eq!((unknown.code, unknown.status), ("BAD_REQUEST", 400));
        assert_eq!(unknown.message, "Unknown computer provider");
        let incomplete = store
            .dispatch(
                "computerProvider",
                "update",
                &json!({"provider": "desktop", "values": {"desktopId": "d1"}}),
            )
            .unwrap_err();
        assert_eq!(incomplete.message, "Could not verify computer settings");
        let bad_url = store
            .dispatch(
                "computerProvider",
                "update",
                &json!({"provider": "desktop", "values": {
                    "desktopId": "d1", "endUserId": "u1",
                    "accessKeyId": "k", "accessKeySecret": "s",
                    "mcpUrl": "http://localhost:8080", "mcpToken": "t"
                }}),
            )
            .unwrap_err();
        assert_eq!(bad_url.status, 400);

        let saved = store
            .dispatch(
                "computerProvider",
                "update",
                &json!({"provider": "desktop", "values": {
                    "desktopId": "d1", "endUserId": "u1",
                    "accessKeyId": "k", "accessKeySecret": "s3cret",
                    "mcpUrl": "https://gateway.example.com", "mcpToken": "tok"
                }}),
            )
            .unwrap();
        assert_eq!(saved["provider"], "desktop");
        assert_eq!(saved["values"]["desktopId"], "d1");
        assert_eq!(saved["savedSecrets"]["accessKeySecret"], true);
        assert_eq!(saved["savedSecrets"]["mcpToken"], true);
        // Secrets never serialize back as values.
        assert!(saved["values"].get("accessKeySecret").is_none());

        // Blank secret keeps the saved one (TS checkedSettings merge).
        let kept = store
            .dispatch(
                "computerProvider",
                "update",
                &json!({"provider": "desktop", "values": {
                    "desktopId": "d2", "endUserId": "u1",
                    "accessKeyId": "k", "accessKeySecret": "",
                    "mcpUrl": "https://gateway.example.com", "mcpToken": "tok"
                }}),
            )
            .unwrap();
        assert_eq!(kept["values"]["desktopId"], "d2");
        assert_eq!(kept["savedSecrets"]["accessKeySecret"], true);

        // Back to default clears saved settings.
        let cleared = store
            .dispatch(
                "computerProvider",
                "update",
                &json!({"provider": "default", "values": {}}),
            )
            .unwrap();
        assert_eq!(cleared["provider"], "default");
        assert!(cleared["values"].as_object().unwrap().is_empty());
    }

    #[test]
    fn provider_account_sign_in_flow() {
        let store = store();
        let account = store
            .dispatch("computerProvider/account", "get", &Value::Null)
            .unwrap();
        // Account view filters to per-account providers and marks sign-in.
        let ids: Vec<&str> = account["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["desktop"]);
        assert_eq!(account["providers"][0]["capabilities"]["signIn"], true);

        // Deployment-only provider cannot be saved per account.
        let refused = store
            .dispatch(
                "computerProvider/account",
                "update",
                &json!({"provider": "e2b", "values": {"apiKey": "k"}}),
            )
            .unwrap_err();
        assert_eq!(refused.status, 400);

        let inline = store
            .dispatch(
                "computerProvider/account",
                "update",
                &json!({"provider": "desktop", "values": {
                    "desktopId": "d1", "endUserId": "u1",
                    "accessKeyId": "k", "accessKeySecret": "s",
                    "mcpUrl": "https://gateway.example.com", "mcpToken": "tok"
                }}),
            )
            .unwrap();
        assert_eq!(inline["provider"], "desktop");
        assert_eq!(inline["signedIn"], Value::Null);

        // Sign-in providers refuse begin; unknown providers too.
        let no_sign_in = store
            .dispatch(
                "computerProvider/account/signIn",
                "begin",
                &json!({"provider": "e2b"}),
            )
            .unwrap_err();
        assert_eq!(no_sign_in.status, 400);
        let begun = store
            .dispatch(
                "computerProvider/account/signIn",
                "begin",
                &json!({"provider": "desktop"}),
            )
            .unwrap();
        let url = begun["url"].as_str().unwrap().to_owned();
        assert!(
            url.starts_with("https://sign-in.example.com/authorize?"),
            "{url}"
        );
        let state = url.rsplit("state=").next().unwrap().to_owned();

        let empty_code = store
            .dispatch(
                "computerProvider/account/signIn",
                "complete",
                &json!({"state": state, "code": ""}),
            )
            .unwrap_err();
        assert_eq!(empty_code.status, 400);
        let bad_state = store
            .dispatch(
                "computerProvider/account/signIn",
                "complete",
                &json!({"state": "garbage", "code": "abc"}),
            )
            .unwrap_err();
        assert_eq!(bad_state.status, 400);

        let completed = store
            .dispatch(
                "computerProvider/account/signIn",
                "complete",
                &json!({"state": state, "code": "good-code"}),
            )
            .unwrap();
        assert_eq!(completed["provider"], "desktop");
        assert_eq!(completed["signedIn"], "active");
        assert!(completed["values"].as_object().unwrap().is_empty());
    }

    #[tokio::test]
    async fn router_envelope_and_typed_errors() {
        let app = router();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/computer/status")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"json": {"botId": "bot_fixture_chief"}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["json"]["state"], "running");

        // Three-segment cloud size path and four-segment sign-in path.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/cloudComputers/size/get")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"json": {"scope": "account"}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/computerProvider/account/signIn/begin")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"json": {"provider": "desktop"}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            body["json"]["url"]
                .as_str()
                .unwrap()
                .contains("state=fake-state:desktop")
        );

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/computer/status")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"json": {"botId": "bot_nope"}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn base64_round_trip_shapes() {
        assert_eq!(encode_base64(b"hello computer"), "aGVsbG8gY29tcHV0ZXI=");
        assert_eq!(decode_base64("aGk=").unwrap(), b"hi");
        assert_eq!(decode_base64("!!!not-base64!!!"), None);
        assert_eq!(encode_base64(&[]), "");
    }
}
