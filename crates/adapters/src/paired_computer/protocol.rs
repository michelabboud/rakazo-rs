//! The paired-computer wire protocol (ACC-14): the requests a
//! server sends to a person's computer, the frames the computer
//! answers with, and the two envelope messages. Field limits and
//! string rules mirror the TS zod schemas exactly (unknown fields
//! are dropped, as zod objects do).
//! TS sources: packages/adapters/src/computers/host/
//! host-computer-protocol.ts, user-device-protocol.ts,
//! computers/screens/host-screen.ts, contracts browser-egress.ts,
//! core/node/sandbox-command.ts (deadlines).

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// `HOST_COMPUTER_MAX_BYTES`: one request may carry this much.
pub const MAX_BYTES: usize = 12 * 1024 * 1024;
/// `HOST_COMPUTER_MAX_FILE_BYTES`: one file read/write payload.
pub const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
/// `HOST_COMPUTER_TRANSFER_MAX_FILE_BYTES`.
pub const TRANSFER_MAX_FILE_BYTES: usize = if MAX_FILE_BYTES < MAX_BYTES / 4 * 3 {
    MAX_FILE_BYTES
} else {
    MAX_BYTES / 4 * 3
};
/// `MAX_MESSAGE_BYTES` (desktop-forwarding): the largest socket
/// message, request envelope included.
pub const MAX_MESSAGE_BYTES: usize = MAX_BYTES + 64 * 1024;
/// The revoke reason word (`USER_DEVICE_REVOKED_HEADER` carries it
/// on a refused connection, which has no message to put it in).
pub const REVOKED_HEADER: &str = "x-rakazo-device-revoked";

/// Why a connection closed on purpose; only the ended sign-in word
/// exists today.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RevokeReason {
    #[serde(rename = "session-ended")]
    SessionEnded,
}

impl RevokeReason {
    pub fn wire(self) -> &'static str {
        match self {
            Self::SessionEnded => "session-ended",
        }
    }

    pub fn from_wire(word: &str) -> Option<Self> {
        match word {
            "session-ended" => Some(Self::SessionEnded),
            _ => None,
        }
    }
}

/// Server to computer messages (`userDeviceServerMessage`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerMessage {
    Request {
        #[serde(deserialize_with = "de_id")]
        id: String,
        request: HostComputerRequest,
    },
    Cancel {
        #[serde(deserialize_with = "de_id")]
        id: String,
    },
    Revoked {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<RevokeReason>,
    },
}

/// One computer-to-server frame message (`userDeviceClientMessage`):
/// `{type:"frame", id, frame}` — anything else is ignored.
pub fn client_frame(message: &Value) -> Option<(String, Value)> {
    let object = message.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("frame") {
        return None;
    }
    let id = object.get("id").and_then(Value::as_str)?;
    if id.is_empty() || id.chars().count() > 64 {
        return None;
    }
    let frame = object.get("frame")?.clone();
    Some((id.to_string(), frame))
}

/// How one raw frame reads (`hostFrame`): error text first, then
/// heartbeat, then done, then a value; anything else is unreadable.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FrameKind<'a> {
    Error(&'a str),
    Heartbeat,
    Done,
    Value(&'a Value),
    Invalid,
}

pub fn classify_frame(frame: &Value) -> FrameKind<'_> {
    let Some(object) = frame.as_object() else {
        return FrameKind::Invalid;
    };
    if let Some(error) = object.get("error").and_then(Value::as_str) {
        return FrameKind::Error(error);
    }
    if object.get("heartbeat") == Some(&Value::Bool(true)) {
        return FrameKind::Heartbeat;
    }
    if object.get("done") == Some(&Value::Bool(true)) {
        return FrameKind::Done;
    }
    match object.get("value") {
        Some(value) => FrameKind::Value(value),
        None => FrameKind::Invalid,
    }
}

/// `isTerminal`: an error, a done, or an unreadable frame ends a
/// request on the hub side.
pub fn frame_is_terminal(frame: &Value) -> bool {
    matches!(
        classify_frame(frame),
        FrameKind::Error(_) | FrameKind::Done | FrameKind::Invalid
    )
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn bounded(value: String, max: usize) -> Result<String, String> {
    if utf16_len(&value) > max {
        return Err(format!("string over {max} units"));
    }
    Ok(value)
}

fn trimmed_bounded(value: String, max: usize) -> Result<String, String> {
    bounded(value.trim().to_string(), max)
}

macro_rules! de_bounded {
    ($name:ident, $max:expr) => {
        fn $name<'de, D>(deserializer: D) -> Result<String, D::Error>
        where
            D: Deserializer<'de>,
        {
            let value = String::deserialize(deserializer)?;
            bounded(value, $max).map_err(serde::de::Error::custom)
        }
    };
}

de_bounded!(de_path, 4096);
de_bounded!(de_content, MAX_BYTES);
de_bounded!(de_id, 64);
de_bounded!(de_text10000, 10_000);

fn de_nonempty_bounded<const MAX: usize>(value: String) -> Result<String, String> {
    if value.is_empty() {
        return Err("empty string".to_string());
    }
    bounded(value, MAX)
}

fn de_bot_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    de_nonempty_bounded::<256>(value).map_err(serde::de::Error::custom)
}

fn de_app<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    let value = trimmed_bounded(value, 200).map_err(serde::de::Error::custom)?;
    if value.is_empty() {
        return Err(serde::de::Error::custom("empty string"));
    }
    Ok(value)
}

fn valid_int(value: i64, min: i64, max: i64) -> Result<i64, String> {
    if (min..=max).contains(&value) {
        Ok(value)
    } else {
        Err(format!("integer {value} outside {min}..={max}"))
    }
}

/// A public DNS hostname (`BrowserEgressHost`): trimmed and
/// lowercased, DNS labels only, never an IP literal, an internal
/// name, or a cloud-metadata name.
pub fn egress_host(raw: &str) -> Result<String, String> {
    let name = raw.trim().to_lowercase();
    if name.is_empty() || name.len() > 253 {
        return Err("hostname length".to_string());
    }
    let labels: Vec<&str> = name.split('.').collect();
    if labels.len() < 2 {
        return Err("hostname needs a dot".to_string());
    }
    for label in &labels {
        let mut chars = label.chars();
        let valid = match (chars.next(), chars.next_back()) {
            (Some(first), Some(last)) => {
                label.len() <= 63
                    && first.is_ascii_alphanumeric()
                    && last.is_ascii_alphanumeric()
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }
            _ => false,
        };
        if !valid {
            return Err("bad dns label".to_string());
        }
    }
    // The URL round-trip in TS rejects names whose last label reads
    // as a number (they would parse as IPv4), leftovers included.
    let last = labels[labels.len() - 1];
    if !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("numeric hostname".to_string());
    }
    if parse_ipv4(&name).is_some() {
        return Err("ip literal".to_string());
    }
    if name == "localhost"
        || name.ends_with(".localhost")
        || name.ends_with(".local")
        || name.ends_with(".internal")
        || name == "metadata.goog"
    {
        return Err("internal hostname".to_string());
    }
    Ok(name)
}

fn parse_ipv4(value: &str) -> Option<u32> {
    let mut result: u32 = 0;
    let mut parts = value.split('.');
    for _ in 0..4 {
        let octet = parts.next()?;
        if octet.is_empty() || octet.len() > 3 || (octet.len() > 1 && octet.starts_with('0')) {
            return None;
        }
        let number: u32 = octet.parse().ok()?;
        if number > 255 {
            return None;
        }
        result = result * 256 + number;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(result)
}

fn de_egress_host<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    egress_host(&value).map_err(serde::de::Error::custom)
}

fn de_egress_hosts<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    if values.len() > 20 {
        return Err(serde::de::Error::custom("too many hosts"));
    }
    values
        .iter()
        .map(|value| egress_host(value))
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)
}

fn valid_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    let hex = |byte: u8| byte.is_ascii_hexdigit();
    // zod uuid: version nibble 1-8, variant 8/9/a/b.
    bytes.iter().enumerate().all(|(index, &byte)| match index {
        8 | 13 | 18 | 23 => byte == b'-',
        14 => (b'1'..=b'8').contains(&byte),
        19 => matches!(byte, b'8' | b'9' | b'a' | b'b' | b'A' | b'B'),
        _ => hex(byte),
    })
}

fn de_uuid<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if valid_uuid(&value) {
        Ok(value)
    } else {
        Err(serde::de::Error::custom("bad uuid"))
    }
}

fn de_expected_revision<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value {
        Some(text) if valid_uuid(&text) => Ok(Some(text)),
        Some(_) => Err(serde::de::Error::custom("bad uuid")),
        None => Ok(None),
    }
}

/// `BrowserEgressConsentProof`: a nullable expected revision and a
/// fresh nonce; both keys are required (the revision may be null).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConsentProof {
    #[serde(rename = "expectedRevision", deserialize_with = "de_expected_revision")]
    pub expected_revision: Option<String>,
    #[serde(deserialize_with = "de_uuid")]
    pub nonce: String,
}

/// The fields every method shares (`base`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BaseFields {
    #[serde(rename = "botId", deserialize_with = "de_bot_id")]
    pub bot_id: String,
    #[serde(
        rename = "runId",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_bot_id"
    )]
    pub run_id: Option<String>,
}

fn de_opt_bot_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value {
        Some(text) => de_nonempty_bounded::<256>(text)
            .map(Some)
            .map_err(serde::de::Error::custom),
        None => Ok(None),
    }
}

/// The `execute` command payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Command {
    #[serde(deserialize_with = "de_argv")]
    pub argv: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_path"
    )]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<std::collections::BTreeMap<String, String>>,
    #[serde(rename = "unsetEnv", default, skip_serializing_if = "Option::is_none")]
    pub unset_env: Option<Vec<String>>,
    #[serde(
        rename = "timeoutMs",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_timeout"
    )]
    pub timeout_ms: Option<i64>,
}

fn de_argv<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    if values.is_empty() || values.len() > 1024 {
        return Err(serde::de::Error::custom("argv count"));
    }
    values
        .into_iter()
        .map(|value| bounded(value, 1024 * 1024))
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)
}

fn de_opt_path<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    value
        .map(|text| bounded(text, 4096))
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn de_opt_timeout<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<i64>::deserialize(deserializer)?;
    value
        .map(|number| valid_int(number, 1, i64::MAX))
        .transpose()
        .map_err(serde::de::Error::custom)
}

/// The `workspaceDirectories` payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum Directories {
    Ensure {
        #[serde(deserialize_with = "de_paths")]
        paths: Vec<String>,
    },
    List,
    Remove {
        parent: DirectoryParent,
        #[serde(deserialize_with = "de_names")]
        names: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DirectoryParent {
    #[serde(rename = "bots")]
    Bots,
    #[serde(rename = ".browser-profiles")]
    BrowserProfiles,
}

fn de_paths<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    if values.len() > 256 {
        return Err(serde::de::Error::custom("too many paths"));
    }
    values
        .into_iter()
        .map(|value| bounded(value, 4096))
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)
}

fn de_names<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    if values.len() > 256 {
        return Err(serde::de::Error::custom("too many names"));
    }
    values
        .into_iter()
        .map(|value| bounded(value, 256))
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)
}

/// The `writeFile` payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileBody {
    #[serde(deserialize_with = "de_path")]
    pub path: String,
    #[serde(deserialize_with = "de_content")]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
}

fn de_element<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    valid_int(value, 0, 100_000).map_err(serde::de::Error::custom)
}

fn de_opt_element<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<i64>::deserialize(deserializer)?;
    value
        .map(|number| valid_int(number, 0, 100_000))
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn de_opt_coordinate<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<f64>::deserialize(deserializer)?;
    value
        .map(|number| {
            if number.is_finite() && (0.0..=20_000.0).contains(&number) {
                Ok(number)
            } else {
                Err("coordinate range".to_string())
            }
        })
        .transpose()
        .map_err(serde::de::Error::custom)
}

/// One `screenAct` action (`hostScreenAction`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ScreenAction {
    Click {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_element"
        )]
        element: Option<i64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_coordinate"
        )]
        x: Option<f64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_coordinate"
        )]
        y: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<ScreenButton>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        double: Option<bool>,
    },
    Type {
        #[serde(deserialize_with = "de_text10000")]
        text: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_element"
        )]
        element: Option<i64>,
    },
    Set {
        #[serde(deserialize_with = "de_element")]
        element: i64,
        #[serde(deserialize_with = "de_text10000")]
        value: String,
    },
    Key {
        #[serde(deserialize_with = "de_key")]
        key: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_modifiers"
        )]
        modifiers: Option<Vec<ScreenModifier>>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_element"
        )]
        element: Option<i64>,
    },
    Scroll {
        direction: ScrollDirection,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_amount"
        )]
        amount: Option<i64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_element"
        )]
        element: Option<i64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_coordinate"
        )]
        x: Option<f64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_coordinate"
        )]
        y: Option<f64>,
    },
    Menu {
        #[serde(deserialize_with = "de_menu_path")]
        path: Vec<String>,
    },
    Wait {
        #[serde(deserialize_with = "de_wait_ms")]
        ms: i64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScreenButton {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScreenModifier {
    Cmd,
    Shift,
    Option,
    Ctrl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

fn de_key<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    de_nonempty_bounded::<32>(value).map_err(serde::de::Error::custom)
}

fn de_modifiers<'de, D>(deserializer: D) -> Result<Option<Vec<ScreenModifier>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Vec<ScreenModifier>>::deserialize(deserializer)?;
    match value {
        Some(list) if list.len() <= 4 => Ok(Some(list)),
        Some(_) => Err(serde::de::Error::custom("too many modifiers")),
        None => Ok(None),
    }
}

fn de_opt_amount<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<i64>::deserialize(deserializer)?;
    value
        .map(|number| valid_int(number, 1, 20))
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn de_menu_path<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    if values.is_empty() || values.len() > 8 {
        return Err(serde::de::Error::custom("menu path length"));
    }
    values
        .into_iter()
        .map(|value| {
            let trimmed = trimmed_bounded(value, 200)?;
            if trimmed.is_empty() {
                Err("empty menu step".to_string())
            } else {
                Ok(trimmed)
            }
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)
}

fn de_wait_ms<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    valid_int(value, 0, 5_000).map_err(serde::de::Error::custom)
}

fn de_actions<'de, D>(deserializer: D) -> Result<Vec<ScreenAction>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<ScreenAction>::deserialize(deserializer)?;
    if values.is_empty() || values.len() > 24 {
        return Err(serde::de::Error::custom("actions count"));
    }
    Ok(values)
}

fn de_ticket<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    de_nonempty_bounded::<7500>(value).map_err(serde::de::Error::custom)
}

fn de_opt_max_bytes<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<i64>::deserialize(deserializer)?;
    value
        .map(|number| valid_int(number, 1, MAX_FILE_BYTES as i64))
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn de_opt_query<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    value
        .map(|text| {
            let trimmed = trimmed_bounded(text, 200)?;
            if trimmed.is_empty() {
                Err("empty query".to_string())
            } else {
                Ok(trimmed)
            }
        })
        .transpose()
        .map_err(serde::de::Error::custom)
}

/// One request to a person's computer (`hostComputerRequest`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "camelCase")]
pub enum HostComputerRequest {
    Provision {
        #[serde(flatten)]
        base: BaseFields,
    },
    Prepare {
        #[serde(flatten)]
        base: BaseFields,
    },
    IsRunning {
        #[serde(flatten)]
        base: BaseFields,
    },
    ExportWorkspace {
        #[serde(flatten)]
        base: BaseFields,
    },
    Snapshot {
        #[serde(flatten)]
        base: BaseFields,
    },
    Stop {
        #[serde(flatten)]
        base: BaseFields,
    },
    Destroy {
        #[serde(flatten)]
        base: BaseFields,
    },
    Environment {
        #[serde(flatten)]
        base: BaseFields,
    },
    Execute {
        #[serde(flatten)]
        base: BaseFields,
        command: Command,
    },
    WorkspaceDirectories {
        #[serde(flatten)]
        base: BaseFields,
        directories: Directories,
    },
    CancelRunWork {
        #[serde(flatten)]
        base: BaseFields,
        #[serde(rename = "targetRunId", deserialize_with = "de_bot_id")]
        target_run_id: String,
    },
    ListFiles {
        #[serde(flatten)]
        base: BaseFields,
        #[serde(deserialize_with = "de_path")]
        path: String,
    },
    ReadFile {
        #[serde(flatten)]
        base: BaseFields,
        #[serde(deserialize_with = "de_path")]
        path: String,
        #[serde(
            rename = "maxBytes",
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_max_bytes"
        )]
        max_bytes: Option<i64>,
    },
    WriteFile {
        #[serde(flatten)]
        base: BaseFields,
        file: FileBody,
    },
    ScreenObserve {
        #[serde(flatten)]
        base: BaseFields,
        #[serde(deserialize_with = "de_app")]
        app: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "de_opt_query"
        )]
        query: Option<String>,
    },
    ScreenAct {
        #[serde(flatten)]
        base: BaseFields,
        #[serde(deserialize_with = "de_app")]
        app: String,
        #[serde(deserialize_with = "de_actions")]
        actions: Vec<ScreenAction>,
    },
    BrowserEgress {
        #[serde(flatten)]
        base: BaseFields,
        #[serde(deserialize_with = "de_egress_host")]
        host: String,
        #[serde(rename = "approvedHosts", deserialize_with = "de_egress_hosts")]
        approved_hosts: Vec<String>,
        consent: ConsentProof,
        #[serde(deserialize_with = "de_ticket")]
        ticket: String,
    },
    BrowserEgressStatus {
        #[serde(flatten)]
        base: BaseFields,
        #[serde(rename = "approvedHosts", deserialize_with = "de_egress_hosts")]
        approved_hosts: Vec<String>,
        consent: ConsentProof,
    },
}

impl HostComputerRequest {
    /// The wire method word.
    pub fn method(&self) -> &'static str {
        match self {
            Self::Provision { .. } => "provision",
            Self::Prepare { .. } => "prepare",
            Self::IsRunning { .. } => "isRunning",
            Self::ExportWorkspace { .. } => "exportWorkspace",
            Self::Snapshot { .. } => "snapshot",
            Self::Stop { .. } => "stop",
            Self::Destroy { .. } => "destroy",
            Self::Environment { .. } => "environment",
            Self::Execute { .. } => "execute",
            Self::WorkspaceDirectories { .. } => "workspaceDirectories",
            Self::CancelRunWork { .. } => "cancelRunWork",
            Self::ListFiles { .. } => "listFiles",
            Self::ReadFile { .. } => "readFile",
            Self::WriteFile { .. } => "writeFile",
            Self::ScreenObserve { .. } => "screenObserve",
            Self::ScreenAct { .. } => "screenAct",
            Self::BrowserEgress { .. } => "browserEgress",
            Self::BrowserEgressStatus { .. } => "browserEgressStatus",
        }
    }

    pub fn is_screen(&self) -> bool {
        self.method().starts_with("screen")
    }

    pub fn is_browser_egress(&self) -> bool {
        matches!(self, Self::BrowserEgress { .. })
    }

    /// `hostComputerRequestPool`: the egress methods run apart.
    pub fn pool(&self) -> &'static str {
        match self {
            Self::BrowserEgress { .. } | Self::BrowserEgressStatus { .. } => self.method(),
            _ => "command",
        }
    }
}

/// `DEFAULT_SANDBOX_COMMAND_TIMEOUT_MS` (5 minutes).
pub const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 5 * 60_000;
/// `MAX_SANDBOX_COMMAND_TIMEOUT_MS` (one hour).
pub const MAX_COMMAND_TIMEOUT_MS: u64 = 60 * 60_000;

fn valid_command_timeout(value: f64) -> Option<u64> {
    if value.is_finite()
        && value.fract() == 0.0
        && value > 0.0
        && value <= MAX_COMMAND_TIMEOUT_MS as f64
    {
        Some(value as u64)
    } else {
        None
    }
}

/// `sandboxCommandTimeoutMs()` over the process env.
pub fn sandbox_command_timeout_ms() -> u64 {
    sandbox_command_timeout_from(std::env::var("SANDBOX_COMMAND_TIMEOUT_MS").ok().as_deref())
}

fn sandbox_command_timeout_from(raw: Option<&str>) -> u64 {
    let configured = raw
        .map(|text| text.trim().parse::<f64>().unwrap_or(f64::NAN))
        .unwrap_or(f64::NAN);
    if configured.is_finite() && configured > MAX_COMMAND_TIMEOUT_MS as f64 {
        return MAX_COMMAND_TIMEOUT_MS;
    }
    valid_command_timeout(configured).unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS)
}

/// `boundedSandboxCommandTimeoutMs(requested)`.
pub fn bounded_command_timeout_ms(requested: Option<i64>) -> u64 {
    match requested {
        Some(value) if value > 0 && (value as u64) <= MAX_COMMAND_TIMEOUT_MS => value as u64,
        _ => sandbox_command_timeout_ms(),
    }
}

/// `hostComputerDeadlineMs`: time for the command timeout event and
/// final response to cross the bridge. `browserEgress` has none.
pub fn deadline(request: &HostComputerRequest) -> Option<Duration> {
    if request.is_browser_egress() {
        return None;
    }
    if let HostComputerRequest::Execute { command, .. } = request {
        let bound = bounded_command_timeout_ms(command.timeout_ms);
        return Some(Duration::from_millis(bound + 30_000));
    }
    if request.is_screen() {
        return Some(Duration::from_secs(120));
    }
    Some(Duration::from_secs(600))
}

/// The file-too-large error text the desktop app sends and reads.
pub fn file_too_large_message(max_bytes: i64) -> String {
    format!("computer file exceeds {max_bytes} bytes")
}

/// The limit inside a file-too-large error text, if any.
pub fn file_too_large_limit(message: &str) -> Option<i64> {
    let rest = message
        .strip_prefix("computer file exceeds ")?
        .strip_suffix(" bytes")?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

#[cfg(test)]
#[path = "protocol_test.rs"]
mod protocol_test;
