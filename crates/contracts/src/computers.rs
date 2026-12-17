//! TS source: packages/contracts/src/computers/computer.ts, computers-rpc.ts,
//! computer-command.ts, terminal.ts, browser-egress.ts.
//! `ProviderSettingsField` is models/provider-settings.ts (see models.rs).

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::ids::{Id, IsoDate, SandboxKind};
use crate::models::ProviderSettingsField;
use crate::spaces::SettingsScope;

/// Distinguishes explicit JSON `null` from an omitted field for `Option<Option<T>>`.
pub(crate) fn de_opt_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let value = Option::<T>::deserialize(deserializer)?;
    Ok(Some(value))
}

/// computers/computer.ts ComputerProviderFieldSchema = ProviderSettingsFieldSchema.
pub type ComputerProviderField = ProviderSettingsField;

pub const COMPUTER_RUNNING_ERROR: &str = "COMPUTER_RUNNING";
pub const COMPUTER_BUSY_ERROR: &str = "COMPUTER_BUSY";
pub const COMPUTER_CONTROL_ALREADY_HELD: &str = "COMPUTER_CONTROL_ALREADY_HELD";
pub const COMPUTER_SIGN_IN_CALLBACK_PATH: &str = "/computers/sign-in/callback";
pub const SAME_AS_ACCOUNT_SIZE: &str = "account";
pub const COMPUTER_COMMAND_OUTPUT_MAX_CHARS: usize = 16_000;
pub const TERMINAL_INPUT: u8 = 0;
pub const TERMINAL_RESIZE: u8 = 1;

/// Canonical `ComputerMode` (TS computers/computer.ts) lives in `crate::ids`.
pub use crate::ids::ComputerMode;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComputerSize {
    Standard,
    Large,
    Xlarge,
}

pub fn computer_size_index(size: ComputerSize) -> usize {
    match size {
        ComputerSize::Standard => 0,
        ComputerSize::Large => 1,
        ComputerSize::Xlarge => 2,
    }
}

/// Hourly price in micros by size (TS
/// `SANDBOX_SIZE_HOURLY_COST_MICROS`; the flat rate is
/// the xlarge price).
pub fn sandbox_size_hourly_cost_micros(size: ComputerSize) -> i64 {
    match size {
        ComputerSize::Standard => 50_000,
        ComputerSize::Large => 100_000,
        ComputerSize::Xlarge => crate::billing::SANDBOX_HOURLY_COST_MICROS,
    }
}

/// Sizes up to `max`, smallest first (TS `computerSizesUpTo`).
pub fn computer_sizes_up_to(max: ComputerSize) -> Vec<ComputerSize> {
    [ComputerSize::Standard, ComputerSize::Large, ComputerSize::Xlarge]
        .into_iter()
        .take(computer_size_index(max) + 1)
        .collect()
}

/// Parse a stored size word; unknown text is `None`
/// (the TS `ComputerSizeSchema` catch/safeParse pair).
pub fn parse_computer_size(text: &str) -> Option<ComputerSize> {
    match text {
        "standard" => Some(ComputerSize::Standard),
        "large" => Some(ComputerSize::Large),
        "xlarge" => Some(ComputerSize::Xlarge),
        _ => None,
    }
}

/// The stored size word for a size.
pub fn computer_size_text(size: ComputerSize) -> &'static str {
    match size {
        ComputerSize::Standard => "standard",
        ComputerSize::Large => "large",
        ComputerSize::Xlarge => "xlarge",
    }
}

/// vCPUs each size provides (COMPUTER_SIZE_SPECS).
pub fn computer_size_vcpus(size: ComputerSize) -> i64 {
    match size {
        ComputerSize::Standard => 4,
        ComputerSize::Large => 8,
        ComputerSize::Xlarge => 16,
    }
}

/// Memory GB each size provides.
pub fn computer_size_memory_gb(size: ComputerSize) -> i64 {
    match size {
        ComputerSize::Standard => 8,
        ComputerSize::Large => 16,
        ComputerSize::Xlarge => 32,
    }
}

/// Every state a stored computer row can be in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerState {
    Stopped,
    Booting,
    Running,
    Suspending,
    Suspended,
    Quarantined,
    Error,
}

/// States exposed by ComputerStatusSchema (extract subset).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerStatusState {
    Stopped,
    Booting,
    Running,
    Suspended,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerUpdateStage {
    Preparing,
    Saving,
    Recreating,
    Restoring,
    Reconnecting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerUpdateAction {
    Update,
    Recover,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerUpdateStatus {
    Queued,
    Running,
    Interrupted,
    Completed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_release_reservation: Option<bool>,
    pub action: ComputerUpdateAction,
    pub id: Id,
    pub bot_id: Id,
    pub name: String,
    pub mode: ComputerMode,
    pub status: ComputerUpdateStatus,
    pub stage: ComputerUpdateStage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerHomeVersion {
    pub id: Id,
    pub saved_at: IsoDate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerControlHolder {
    Bot,
    User,
    None,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerStatus {
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_id: Option<Id>,
    pub mode: ComputerMode,
    pub kind: SandboxKind,
    pub state: ComputerStatusState,
    pub control_holder: ComputerControlHolder,
    pub control_bot_id: Option<Id>,
    pub takeover_requested: bool,
    pub screen_available: bool,
    pub screen_width: i64,
    pub screen_height: i64,
    pub home_revision: Option<String>,
    pub busy_bot_name: Option<String>,
    pub can_update: bool,
    pub terminal_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_on_user_machine: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_full_percent: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controlled_by_other: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_blocked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_lease_id: Option<Id>,
}

pub fn computer_repair_action(can_update: bool) -> &'static str {
    if can_update { "recover" } else { "reset" }
}

pub fn computer_repair_blocked(
    repair_blocked: Option<bool>,
    busy_bot_name: Option<&str>,
    controlled_by_other: Option<bool>,
) -> bool {
    repair_blocked.unwrap_or(false)
        || busy_bot_name.is_some()
        || controlled_by_other.unwrap_or(false)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerSingleUseSignIn {
    pub screen: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerScreen {
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_use_sign_in: Option<ComputerSingleUseSignIn>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerReleaseReason {
    Done,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerProviderCapabilities {
    pub per_account: bool,
    pub sign_in: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerProviderDescriptor {
    pub id: String,
    pub display_name: String,
    pub fields: Vec<ComputerProviderField>,
    pub capabilities: ComputerProviderCapabilities,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerSignedIn {
    Active,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerProviderSettings {
    pub provider: String,
    pub default_provider: String,
    pub providers: Vec<ComputerProviderDescriptor>,
    pub values: BTreeMap<String, String>,
    pub saved_secrets: BTreeMap<String, bool>,
    pub signed_in: Option<ComputerSignedIn>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerProviderUpdate {
    pub provider: String,
    #[serde(default)]
    pub values: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputerSignInComplete {
    pub state: String,
    pub code: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerSizeSetting {
    pub saved_size: Option<ComputerSize>,
    pub size: Option<ComputerSize>,
    pub available: Vec<ComputerSize>,
    pub can_manage: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerCommandKind {
    Shell,
    WriteFile,
    AttachFile,
    OpenPath,
    LaunchApp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerCommandStatus {
    Running,
    Done,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerCommand {
    pub execution_id: String,
    pub kind: ComputerCommandKind,
    pub command: String,
    pub cwd: String,
    pub status: ComputerCommandStatus,
    pub exit_code: Option<i64>,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerCommandWithCreatedAt {
    #[serde(flatten)]
    pub command: ComputerCommand,
    pub created_at: String,
}

/// terminal.ts framing: `[kind:u8][length:u32be][payload]`.
pub fn encode_terminal_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

pub fn encode_terminal_input(text: &str) -> Vec<u8> {
    encode_terminal_frame(TERMINAL_INPUT, text.as_bytes())
}

fn clamp_terminal_size(value: i64) -> u16 {
    let rounded = value;
    if rounded < 1 {
        1
    } else if rounded > 1000 {
        1000
    } else {
        rounded as u16
    }
}

pub fn encode_terminal_resize(cols: i64, rows: i64) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4);
    payload.extend_from_slice(&clamp_terminal_size(cols).to_be_bytes());
    payload.extend_from_slice(&clamp_terminal_size(rows).to_be_bytes());
    encode_terminal_frame(TERMINAL_RESIZE, &payload)
}

/// Collapse running/done events into one entry per command, in start order.
pub fn fold_computer_commands(events: Vec<ComputerCommand>) -> Vec<ComputerCommand> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: BTreeMap<String, ComputerCommand> = BTreeMap::new();
    // BTreeMap loses insertion order; rebuild in first-seen order below.
    let mut seen_done: std::collections::HashSet<String> = std::collections::HashSet::new();
    for event in events {
        if seen_done.contains(&event.execution_id) && event.status == ComputerCommandStatus::Running
        {
            continue;
        }
        if event.status == ComputerCommandStatus::Done {
            seen_done.insert(event.execution_id.clone());
        }
        if !by_id.contains_key(&event.execution_id) {
            order.push(event.execution_id.clone());
        }
        by_id.insert(event.execution_id.clone(), event);
    }
    order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserEgressSettings {
    pub device_id: Id,
    pub hosts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserEgressConsentProof {
    pub expected_revision: Option<String>,
    pub nonce: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserEgressApproval {
    #[serde(flatten)]
    pub settings: BrowserEgressSettings,
    pub revision: String,
    pub consent: BrowserEgressConsentProof,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserEgressConsent {
    pub name: String,
    pub revision: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub setting: Option<Option<BrowserEgressApproval>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserEgressActivation {
    #[serde(flatten)]
    pub consent: BrowserEgressConsentProof,
    pub hosts: Vec<String>,
}

/// computers-rpc.ts inputs/outputs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BotIdInput {
    #[serde(rename = "botId")]
    pub bot_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairTargetInput {
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_computer_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IdOnlyInput {
    pub id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseInterruptedInput {
    pub id: Id,
    pub workers_stopped: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreHomeVersionInput {
    pub bot_id: Id,
    pub version_id: Id,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExistingLease {
    Reject,
    Replace,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TakeoverInput {
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing_lease: Option<ExistingLease>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TakeoverOutput {
    pub lease_id: Id,
    pub expires_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseComputerInput {
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ComputerReleaseReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<Id>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerPointerKind {
    Key,
    Pointer,
    Clipboard,
    Scroll,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerPointerInput {
    pub bot_id: Id,
    pub kind: ComputerPointerKind,
    pub payload: Map<String, Value>,
}

fn default_root_path() -> String {
    "/".to_owned()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerFilesInput {
    pub bot_id: Id,
    #[serde(default = "default_root_path")]
    pub path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerFileKind {
    File,
    Dir,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputerFileEntry {
    pub path: String,
    pub kind: ComputerFileKind,
    pub size: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerFilePathInput {
    pub bot_id: Id,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadFileOutput {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadFileOutput {
    pub path: String,
    pub content_base64: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadFileInput {
    pub bot_id: Id,
    pub path: String,
    pub content_base64: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalUrlOutput {
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenUrlInput {
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_lease_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewInput {
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PreviewOutput {
    pub image: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatInput {
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_lease_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetComputerSizeInput {
    pub scope: SettingsScope,
    pub size: Option<ComputerSize>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SignInBeginInput {
    pub provider: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UrlOutput {
    pub url: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: T) -> String
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(&value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
        json
    }

    #[test]
    fn computer_status_and_terminal_round_trip() {
        let json = r#"{"botId":"b1","mode":"team","kind":"docker","state":"running","controlHolder":"bot","controlBotId":null,"takeoverRequested":false,"screenAvailable":true,"screenWidth":1280,"screenHeight":720,"homeRevision":null,"busyBotName":null,"canUpdate":true,"terminalAvailable":true}"#;
        let wire = round_trip(serde_json::from_str::<ComputerStatus>(json).unwrap());
        assert!(wire.contains(r#""controlHolder":"bot""#), "{wire}");
        let frame = encode_terminal_input("hi");
        assert_eq!(frame, vec![0, 0, 0, 0, 2, b'h', b'i']);
        let resize = encode_terminal_resize(80, 24);
        assert_eq!(resize[0], TERMINAL_RESIZE);
        assert!(computer_repair_blocked(None, Some("Busy"), None));
        assert_eq!(computer_repair_action(true), "recover");
    }

    #[test]
    fn commands_and_rpc_inputs_round_trip() {
        let json = r#"{"executionId":"e1","kind":"shell","command":"ls","cwd":"/","status":"done","exitCode":0,"output":"ok"}"#;
        round_trip(serde_json::from_str::<ComputerCommand>(json).unwrap());
        let input: ComputerFilesInput = serde_json::from_str(r#"{"botId":"b1"}"#).unwrap();
        assert_eq!(input.path, "/");
        round_trip(input);
        let settings: ComputerSizeSetting = serde_json::from_str(
            r#"{"savedSize":null,"size":"large","available":["standard","large"],"canManage":true}"#,
        )
        .unwrap();
        round_trip(settings);
    }
}
