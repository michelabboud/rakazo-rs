//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/supervisor-logic.ts
//! (screen registry helpers, container action steps, observation parsing,
//! control-attempt classification, page-browser reply checks)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/computer-spec.ts
//! (resolveScreenPublishTarget, publishedLoopbackControlHostPort,
//! resolveComputerControlEndpoint, containerNetworkName, xdotoolCommand,
//! screenUrlFor, screenUrlWithToken)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/exec.ts
//! (observeContainer capture script, applyContainerActions python script)
//!
//! Pure helpers behind the Docker screen/browser paths. The stateful
//! registry and lock live in docker.rs; these functions mirror the TS
//! logic over a plain slot map so they stay unit-testable without Docker.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use bollard::models::PortBinding;
use serde_json::{Value, json};

use crate::backend::{
    ActiveWindow, BackendError, ComputerAction, CursorPosition, Observation, PointerActionType,
    PointerButton, SandboxInput, ScrollDirection, can_release_screen_lease, can_take_screen_lease,
    normalize_workspace_relative, workspace_target,
};
use crate::desktop::{
    BROWSER_APPLICATIONS, DEFAULT_DESKTOP_ENV, ScreenLayout, stop_browser_command,
    stop_extra_screen_command, stop_screen_transports_command,
};
use crate::spec::ScreenNetworkMode;

/// TS `SCREEN_REUSE_MS`: how long a page-browser request trusts the last setup.
pub const SCREEN_REUSE_MS: u64 = 30_000;
/// TS `SCREEN_IDLE_MS`: idle screen lifetime before close.
pub const SCREEN_IDLE_MS: u64 = 30 * 60_000;
/// TS `AIMED_SCROLL_CONTROL_LABEL`.
pub const AIMED_SCROLL_CONTROL_LABEL: &str = "rakazo.control.aimedScroll";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// TS `ScreenAssignment` (supervisor-logic.ts).
#[derive(Clone, Debug, Default)]
pub struct ScreenSlot {
    pub index: i64,
    pub lease_id: Option<String>,
    pub view_token: Option<String>,
    pub releasing: bool,
    pub controlled: bool,
    pub control_token: Option<String>,
    pub idle_at: Option<u64>,
    pub ensured_at: Option<u64>,
}

fn refuse_older_screen_lease(
    slot: &ScreenSlot,
    lease_id: Option<&str>,
) -> Result<(), BackendError> {
    if let Some(lease) = lease_id.filter(|lease| !lease.is_empty())
        && !can_take_screen_lease(slot.lease_id.as_deref(), Some(lease))
    {
        return Err(BackendError::LeaseConflict(
            "This Team Computer screen is owned by a newer execution.".to_string(),
        ));
    }
    Ok(())
}

/// TS `nextScreenIndex`.
pub fn next_screen_index(
    assigned: &mut HashMap<String, ScreenSlot>,
    screen_id: &str,
    lease_id: Option<&str>,
    limit: i64,
) -> Result<i64, BackendError> {
    let lease = lease_id.filter(|lease| !lease.is_empty());
    if let Some(existing) = assigned.get_mut(screen_id) {
        if existing.releasing {
            return Err(BackendError::LeaseConflict(
                "This Team Computer screen is still being released.".to_string(),
            ));
        }
        if let Some(lease) = lease {
            refuse_older_screen_lease(existing, Some(lease))?;
            if existing.lease_id.as_deref() != Some(lease)
                && can_take_screen_lease(existing.lease_id.as_deref(), Some(lease))
            {
                existing.lease_id = Some(lease.to_string());
                existing.idle_at = None;
            }
        }
        return Ok(existing.index);
    }
    let used: Vec<i64> = assigned.values().map(|slot| slot.index).collect();
    for index in 0..limit {
        if !used.contains(&index) {
            assigned.insert(
                screen_id.to_string(),
                ScreenSlot {
                    index,
                    lease_id: lease.map(str::to_string),
                    idle_at: lease.is_none().then(now_ms),
                    ..Default::default()
                },
            );
            return Ok(index);
        }
    }
    Err(BackendError::Other(format!(
        "This Team Computer cannot allocate another screen (limit {limit})."
    )))
}

/// TS `releaseAssignedScreen`.
pub fn release_assigned_screen(
    assigned: &mut HashMap<String, ScreenSlot>,
    screen_id: &str,
    lease_id: Option<&str>,
) -> Option<i64> {
    let lease = lease_id.filter(|lease| !lease.is_empty());
    let slot = assigned.get_mut(screen_id)?;
    if let Some(lease) = lease
        && !can_release_screen_lease(slot.lease_id.as_deref(), Some(lease))
    {
        return None;
    }
    if slot.releasing {
        return Some(slot.index);
    }
    slot.releasing = true;
    slot.ensured_at = None;
    Some(slot.index)
}

/// TS `completeReleasedScreen`.
pub fn complete_released_screen(
    assigned: &mut HashMap<String, ScreenSlot>,
    screen_id: &str,
    index: i64,
) {
    let done = assigned
        .get(screen_id)
        .is_some_and(|slot| slot.releasing && slot.index == index);
    if done {
        assigned.remove(screen_id);
    }
}

/// TS `completeWarmReleasedScreen`.
pub fn complete_warm_released_screen(
    assigned: &mut HashMap<String, ScreenSlot>,
    screen_id: &str,
    index: i64,
    idle_at: u64,
) {
    if let Some(slot) = assigned.get_mut(screen_id)
        && slot.releasing
        && slot.index == index
    {
        slot.releasing = false;
        slot.controlled = false;
        slot.control_token = None;
        slot.idle_at = Some(idle_at);
    }
}

/// TS `screenIsIdle`.
pub fn screen_is_idle(slot: Option<&ScreenSlot>) -> bool {
    slot.is_some_and(|slot| !slot.releasing && !slot.controlled && slot.idle_at.is_some())
}

/// TS `oldestIdleScreen`.
pub fn oldest_idle_screen(assigned: &HashMap<String, ScreenSlot>, limit: i64) -> Option<String> {
    let mut candidates: Vec<(&String, &ScreenSlot)> = assigned
        .iter()
        .filter(|(_, slot)| screen_is_idle(Some(slot)) && slot.index < limit)
        .collect();
    candidates.sort_by(|(key_a, a), (key_b, b)| {
        (a.idle_at.unwrap_or(0), a.index, *key_a).cmp(&(b.idle_at.unwrap_or(0), b.index, *key_b))
    });
    candidates.first().map(|(key, _)| (*key).clone())
}

/// TS `screenRecentlyEnsured`.
pub fn screen_recently_ensured(slot: Option<&ScreenSlot>, now: u64) -> bool {
    slot.is_some_and(|slot| {
        slot.ensured_at.is_some()
            && !slot.releasing
            && !slot.controlled
            && slot.control_token.is_none()
            && now.saturating_sub(slot.ensured_at.unwrap_or(0)) < SCREEN_REUSE_MS
    })
}

/// TS `screenReleaseStopCommand` (core default env, as re-exported).
pub fn screen_release_stop_command(
    index: Option<i64>,
    has_registry: bool,
    cancel_run_work: bool,
    screen_id: &str,
) -> Result<String, String> {
    if let Some(index) = index {
        if cancel_run_work {
            return stop_extra_screen_command(index, screen_id, &DEFAULT_DESKTOP_ENV);
        }
        return stop_screen_transports_command(index, &DEFAULT_DESKTOP_ENV);
    }
    if !has_registry && cancel_run_work {
        return Ok(stop_browser_command(screen_id, &DEFAULT_DESKTOP_ENV));
    }
    Ok(String::new())
}

/// TS `mapKey` in computer-spec.ts.
fn map_key(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    match lower.as_str() {
        "enter" | "return" => "Return".into(),
        "esc" | "escape" => "Escape".into(),
        "space" => "space".into(),
        "tab" => "Tab".into(),
        "backspace" => "BackSpace".into(),
        "ctrl" | "control" => "ctrl".into(),
        "alt" => "alt".into(),
        "shift" => "shift".into(),
        "meta" | "cmd" | "super" => "super".into(),
        "pagedown" | "page_down" | "pgdn" => "Page_Down".into(),
        "pageup" | "page_up" | "pgup" => "Page_Up".into(),
        "arrowup" | "up" => "Up".into(),
        "arrowdown" | "down" => "Down".into(),
        "arrowleft" | "left" => "Left".into(),
        "arrowright" | "right" => "Right".into(),
        "delete" | "del" => "Delete".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "insert" | "ins" => "Insert".into(),
        _ => key.to_string(),
    }
}

fn js_number(value: f64) -> String {
    // JS String(number) for the magnitudes xdotool coordinates take.
    if value == value.trunc() && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// TS `xdotoolCommand` in computer-spec.ts.
pub fn xdotool_command(input: &SandboxInput) -> Vec<String> {
    match input {
        SandboxInput::Key { key, modifiers } => {
            let mut parts: Vec<String> = modifiers
                .as_ref()
                .map(|mods| mods.iter().map(|m| map_key(m)).collect())
                .unwrap_or_default();
            parts.push(map_key(key));
            vec![
                "xdotool".into(),
                "key".into(),
                "--clearmodifiers".into(),
                parts.join("+"),
            ]
        }
        SandboxInput::Pointer {
            x,
            y,
            button,
            action_type,
        } => {
            let btn = if *button == Some(PointerButton::Right) {
                "3"
            } else {
                "1"
            };
            match action_type {
                PointerActionType::Move => vec![
                    "xdotool".into(),
                    "mousemove".into(),
                    "--".into(),
                    js_number(*x),
                    js_number(*y),
                ],
                PointerActionType::Down => vec![
                    "xdotool".into(),
                    "mousemove".into(),
                    "--".into(),
                    js_number(*x),
                    js_number(*y),
                    "mousedown".into(),
                    btn.into(),
                ],
                PointerActionType::Up => vec!["xdotool".into(), "mouseup".into(), btn.into()],
                PointerActionType::Click => vec![
                    "xdotool".into(),
                    "mousemove".into(),
                    "--".into(),
                    js_number(*x),
                    js_number(*y),
                    "click".into(),
                    btn.into(),
                ],
            }
        }
        SandboxInput::Clipboard { text } => vec![
            "xdotool".into(),
            "type".into(),
            "--clearmodifiers".into(),
            "--".into(),
            text.clone(),
        ],
    }
}

/// TS `containerActionStep` for the input kinds, via `toSandboxInput`.
fn sandbox_input_from_action(action: &ComputerAction) -> Option<SandboxInput> {
    match action {
        ComputerAction::Key { key, modifiers } => Some(SandboxInput::Key {
            key: key.clone(),
            modifiers: modifiers.clone(),
        }),
        ComputerAction::Pointer {
            x,
            y,
            button,
            action_type,
        } => Some(SandboxInput::Pointer {
            x: *x,
            y: *y,
            button: *button,
            action_type: *action_type,
        }),
        ComputerAction::Clipboard { text } => Some(SandboxInput::Clipboard { text: text.clone() }),
        _ => None,
    }
}

fn wheel_button(direction: &ScrollDirection) -> &'static str {
    match direction {
        ScrollDirection::Up => "4",
        ScrollDirection::Down => "5",
        ScrollDirection::Left => "6",
        ScrollDirection::Right => "7",
    }
}

/// Percent-encode a path into a file URL (TS pathToFileURL, posix).
fn path_to_file_url(path: &str) -> String {
    let mut out = String::from("file://");
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn argv_json(argv: &[String]) -> Value {
    json!({ "argv": argv.iter().map(|a| Value::String(a.clone())).collect::<Vec<_>>() })
}

/// TS `containerActionStep`: one desktop action as `{argv}` or `{waitMs}`.
pub fn container_action_step(
    action: &ComputerAction,
    display: &str,
    browser_profile: Option<&str>,
) -> Result<Value, String> {
    match action {
        ComputerAction::Wait { ms } => {
            let clamped = ms.clamp(0.0, 5_000.0);
            Ok(json!({ "waitMs": clamped }))
        }
        ComputerAction::Key { .. }
        | ComputerAction::Pointer { .. }
        | ComputerAction::Clipboard { .. } => {
            let input = sandbox_input_from_action(action).expect("input kinds checked above");
            let mut argv = vec!["env".to_string(), format!("DISPLAY={display}")];
            argv.extend(xdotool_command(&input));
            Ok(argv_json(&argv))
        }
        ComputerAction::Scroll {
            direction,
            amount,
            x,
            y,
        } => {
            let repeat = amount.unwrap_or(3.0).round().clamp(1.0, 20.0) as i64;
            let mut argv = vec![
                "env".to_string(),
                format!("DISPLAY={display}"),
                "xdotool".into(),
            ];
            if let (Some(x), Some(y)) = (x, y) {
                argv.extend([
                    "mousemove".to_string(),
                    "--".to_string(),
                    js_number(x.round()),
                    js_number(y.round()),
                ]);
            }
            argv.extend([
                "click".to_string(),
                "--repeat".to_string(),
                repeat.to_string(),
                wheel_button(direction).to_string(),
            ]);
            Ok(argv_json(&argv))
        }
        ComputerAction::Open { path } => {
            let lower_prefix: String = path
                .chars()
                .take(8)
                .collect::<String>()
                .to_ascii_lowercase();
            let is_http_url = lower_prefix.starts_with("http://")
                || path.len() >= 8 && lower_prefix == "https://";
            let target = if is_http_url {
                path.clone()
            } else {
                let relative = normalize_workspace_relative(path).map_err(|e| e.message())?;
                path_to_file_url(&workspace_target(&relative))
            };
            let mut argv = vec!["env".to_string(), format!("DISPLAY={display}")];
            if let Some(profile) = browser_profile {
                argv.push(format!("RAKAZO_BROWSER_PROFILE={profile}"));
            }
            argv.push(
                if is_http_url {
                    "xdg-open"
                } else {
                    "rakazo-browser"
                }
                .to_string(),
            );
            argv.push(target);
            Ok(argv_json(&argv))
        }
        ComputerAction::Launch { application, uri }
        | ComputerAction::Focus { application, uri } => {
            let is_focus = matches!(action, ComputerAction::Focus { .. });
            let browser = BROWSER_APPLICATIONS
                .iter()
                .any(|alias| *alias == application.to_ascii_lowercase());
            let mut argv = vec!["env".to_string(), format!("DISPLAY={display}")];
            if browser && let Some(profile) = browser_profile {
                argv.push(format!("RAKAZO_BROWSER_PROFILE={profile}"));
            }
            if is_focus {
                argv.push("rakazo-focus-or-launch".to_string());
            }
            argv.push(if browser {
                "rakazo-browser".to_string()
            } else {
                application.clone()
            });
            if let Some(uri) = uri {
                argv.push(uri.clone());
            }
            Ok(argv_json(&argv))
        }
    }
}

/// TS `containerActionSteps`.
pub fn container_action_steps(
    actions: &[ComputerAction],
    display: &str,
    browser_profile: Option<&str>,
) -> Result<Vec<Value>, String> {
    actions
        .iter()
        .map(|action| container_action_step(action, display, browser_profile))
        .collect()
}

/// TS `controlHandlesActions`.
pub fn control_handles_actions(
    labels: Option<&HashMap<String, String>>,
    actions: &[ComputerAction],
) -> bool {
    if labels.is_some_and(|l| l.get(AIMED_SCROLL_CONTROL_LABEL).map(String::as_str) == Some("1")) {
        return true;
    }
    !actions.iter().any(|action| {
        matches!(action, ComputerAction::Scroll { direction, x, y, .. }
            if (x.is_some() && y.is_some())
                || matches!(direction, ScrollDirection::Left | ScrollDirection::Right))
    })
}

const CONTROL_BASE_TIMEOUT_MS: f64 = 15_000.0;
const MAX_CONTROL_ACTIONS: f64 = 24.0;
const MAX_MAPPED_WAIT_MS: f64 = 5_000.0;
const FOCUS_ACTION_BUDGET_MS: f64 = 13_400.0;

/// TS `computerControlTimeoutMs`.
pub fn computer_control_timeout_ms(actions: &[ComputerAction], settle_ms: f64) -> u64 {
    let max_timeout =
        CONTROL_BASE_TIMEOUT_MS + MAX_CONTROL_ACTIONS * FOCUS_ACTION_BUDGET_MS + MAX_MAPPED_WAIT_MS;
    let mut waits = 0.0;
    let mut focus_steps = 0.0;
    for action in actions {
        match action {
            ComputerAction::Wait { ms } => waits += ms.clamp(0.0, MAX_MAPPED_WAIT_MS),
            ComputerAction::Focus { .. } => focus_steps += 1.0,
            _ => {}
        }
    }
    let total = CONTROL_BASE_TIMEOUT_MS
        + waits
        + focus_steps * FOCUS_ACTION_BUDGET_MS
        + settle_ms.clamp(0.0, MAX_MAPPED_WAIT_MS);
    total.min(max_timeout) as u64
}

/// TS `isComputerControlUnavailable` text classification (the connect-phase
/// substrings): true when the control service was never reached.
pub fn control_error_is_unavailable(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    text.contains("connect timeout")
        || text.contains("econnrefused")
        || text.contains("enotfound")
        || text.contains("ehostunreach")
        || text.contains("enetunreach")
        || text.contains("eai_again")
}

fn parse_int_after(line: &str, marker: &str) -> Option<i64> {
    let start = line.find(marker)? + marker.len();
    let digits: String = line[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

/// TS `parseObservation` in supervisor-logic.ts.
pub fn parse_observation(output: &str) -> Result<Observation, String> {
    let mut geometry: Option<(u64, u64)> = None;
    let mut cursor: Option<CursorPosition> = None;
    let mut window_id: Option<String> = None;
    let mut title: Option<String> = None;
    let mut image: Option<String> = None;
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("GEOM") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() == 2
                && let (Ok(w), Ok(h)) = (parts[0].parse::<u64>(), parts[1].parse::<u64>())
            {
                geometry = Some((w, h));
            }
        } else if let Some(rest) = line.strip_prefix("CURSOR") {
            if let (Some(x), Some(y)) = (parse_int_after(rest, "X="), parse_int_after(rest, "Y=")) {
                cursor = Some(CursorPosition { x, y });
            }
        } else if let Some(rest) = line.strip_prefix("WINDOW") {
            let value = rest.trim().to_string();
            if !value.is_empty() {
                window_id = Some(value);
            }
        } else if let Some(rest) = line.strip_prefix("TITLE") {
            let value = rest.trim().to_string();
            if !value.is_empty() {
                title = Some(value);
            }
        } else if let Some(rest) = line.strip_prefix("IMAGE")
            && image.is_none()
        {
            let rest = rest.trim();
            if !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
            {
                image = Some(rest.to_string());
            }
        }
    }
    let Some(image) = image else {
        return Err("screen capture returned no image".to_string());
    };
    let (width, height) = geometry.unwrap_or((1280, 800));
    Ok(Observation {
        image,
        mime_type: "image/png".to_string(),
        width,
        height,
        cursor,
        active_window: window_id.map(|id| ActiveWindow { id, title }),
    })
}

/// TS `pageBrowserNotReady`.
pub fn page_browser_not_ready(code: i32, stdout: &str) -> bool {
    if code != 0 {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(stdout) else {
        return false;
    };
    value.get("ok") == Some(&Value::Bool(false))
        && value.get("uncertain") != Some(&Value::Bool(true))
        && value
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.starts_with("CDP not ready"))
}

/// TS `refusedCommand`.
pub fn refused_command(stdout: &str) -> Option<Value> {
    let value = serde_json::from_str::<Value>(stdout).ok()?;
    if value.get("ok") == Some(&Value::Bool(false))
        && value.get("error").and_then(Value::as_str).is_some()
    {
        Some(value)
    } else {
        None
    }
}

/// TS `validHostPort` in computer-spec.ts.
pub fn valid_host_port(port: Option<&str>) -> bool {
    port.is_some_and(|port| {
        !port.is_empty()
            && port.len() <= 5
            && port.chars().all(|c| c.is_ascii_digit())
            && port.parse::<u64>().is_ok_and(|n| (1..=65535).contains(&n))
    })
}

/// TS `publishedLoopbackControlHostPort`.
pub fn published_loopback_control_host_port(bindings: Option<&Vec<PortBinding>>) -> Option<String> {
    let bindings = bindings?;
    if bindings.is_empty()
        || bindings
            .iter()
            .any(|binding| binding.host_ip.as_deref() != Some("127.0.0.1"))
    {
        return None;
    }
    bindings
        .iter()
        .find(|binding| valid_host_port(binding.host_port.as_deref()))
        .and_then(|binding| binding.host_port.clone())
}

/// TS `containerNetworkName`.
pub fn container_network_name(
    network_mode: Option<&str>,
    joined_networks: &[String],
) -> Option<String> {
    let mode = network_mode?;
    if mode != "bridge" || joined_networks.iter().any(|name| name == mode) {
        return Some(mode.to_string());
    }
    if joined_networks.len() == 1 {
        return Some(joined_networks[0].clone());
    }
    Some(mode.to_string())
}

/// TS `resolveScreenPublishTarget`.
pub fn resolve_screen_publish_target(
    screen_network: ScreenNetworkMode,
    network_mode: Option<&str>,
    networks: &HashMap<String, String>,
    host_port: Option<&str>,
    container_port: &str,
    screen_host: &str,
) -> Option<(String, String)> {
    if matches!(
        screen_network,
        ScreenNetworkMode::Internal | ScreenNetworkMode::Isolated
    ) {
        let address = network_mode.and_then(|mode| networks.get(mode));
        return address.map(|address| (address.clone(), container_port.to_string()));
    }
    host_port.map(|port| (screen_host.to_string(), port.to_string()))
}

/// TS `resolveComputerControlEndpoint`.
pub fn resolve_computer_control_endpoint(
    token: Option<&str>,
    network_mode: Option<&str>,
    networks: &HashMap<String, String>,
    published_host_port: Option<&str>,
    require_published_host_port: bool,
) -> Option<(String, String)> {
    let token = token.filter(|token| !token.is_empty())?;
    if valid_host_port(published_host_port) {
        return Some((
            format!(
                "http://127.0.0.1:{}/v1/desktop",
                published_host_port.unwrap_or_default()
            ),
            token.to_string(),
        ));
    }
    if require_published_host_port {
        return None;
    }
    let address = network_mode
        .and_then(|mode| networks.get(mode))
        .or_else(|| networks.values().find(|ip| !ip.is_empty()))?;
    if address.is_empty() {
        return None;
    }
    Some((
        format!("http://{address}:7070/v1/desktop"),
        token.to_string(),
    ))
}

/// TS `screenUrlFor`.
pub fn screen_url_for(host_port: &str, host: &str) -> String {
    format!("http://{host}:{host_port}/embed.html")
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// TS `screenUrlWithToken`: sets the `path` query parameter to
/// `websockify?token=<token>`. Reachable tokens are `[A-Za-z0-9_-]`, for
/// which this matches the URL/URLSearchParams serialization exactly.
pub fn screen_url_with_token(screen_url: &str, token: &str) -> String {
    let (main, fragment) = match screen_url.split_once('#') {
        Some((main, fragment)) => (main, Some(fragment)),
        None => (screen_url, None),
    };
    let base = main.split('?').next().unwrap_or(main);
    let mut url = format!(
        "{base}?path=websockify%3Ftoken%3D{}",
        encode_uri_component(token)
    );
    if let Some(fragment) = fragment {
        url.push('#');
        url.push_str(fragment);
    }
    url
}

/// TS `computerCommandEnv` in supervisor-logic.ts.
pub fn computer_command_env(layout: Option<&ScreenLayout>) -> Vec<String> {
    let mut env: Vec<String> = match layout {
        Some(layout) => vec![
            format!("DISPLAY={}", layout.display),
            format!("RAKAZO_CDP_PORT={}", layout.debug_port),
        ],
        None => vec!["DISPLAY=".to_string()],
    };
    env.extend([
        "HOME=/home/rakazo".to_string(),
        "PATH=/home/rakazo/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            .to_string(),
        "NPM_CONFIG_PREFIX=/home/rakazo/.local".to_string(),
        "PIP_USER=1".to_string(),
    ]);
    env
}

/// TS `observeContainer` capture command (exec.ts).
pub fn observe_command(display: &str) -> String {
    [
        "set -e".to_string(),
        format!("export DISPLAY={display}"),
        r#"printf "GEOM %s\n" "$(xdotool getdisplaygeometry 2>/dev/null || echo 1280 800)""#.to_string(),
        r#"printf "CURSOR %s\n" "$(xdotool getmouselocation --shell 2>/dev/null | tr "\n" " " || true)""#.to_string(),
        r#"wid="$(xdotool getactivewindow 2>/dev/null || true)""#.to_string(),
        r#"printf "WINDOW %s\n" "$wid""#.to_string(),
        r#"printf "TITLE %s\n" "$(test -n "$wid" && xdotool getwindowname "$wid" 2>/dev/null || true)""#.to_string(),
        r#"printf "IMAGE ""#.to_string(),
        "import -window root png:- 2>/dev/null | base64 -w0".to_string(),
        r#"printf "\n""#.to_string(),
    ]
    .join("; ")
}

/// TS `applyContainerActions` python script (exec.ts).
pub const APPLY_ACTIONS_SCRIPT: &str = "import json, subprocess, sys, time\nfor step in json.loads(sys.argv[1]):\n  if 'waitMs' in step: time.sleep(step['waitMs'] / 1000)\n  else:\n    result = subprocess.run(step['argv'])\n    if result.returncode: sys.exit(result.returncode)";

/// TS `applyContainerActions` argv (exec.ts).
pub fn apply_actions_argv(steps_json: &str) -> Vec<String> {
    vec![
        "python3".to_string(),
        "-c".to_string(),
        APPLY_ACTIONS_SCRIPT.to_string(),
        steps_json.to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{PointerActionType, PointerButton};

    fn slot(index: i64, idle_at: Option<u64>) -> ScreenSlot {
        ScreenSlot {
            index,
            idle_at,
            ..Default::default()
        }
    }

    #[test]
    fn registry_fences_and_allocation_match_ts() {
        let mut assigned: HashMap<String, ScreenSlot> = HashMap::new();
        assert_eq!(
            next_screen_index(&mut assigned, "a", Some("run:1"), 2).unwrap(),
            0
        );
        assert_eq!(next_screen_index(&mut assigned, "b", None, 2).unwrap(), 1);
        assert!(assigned["b"].idle_at.is_some());
        // Older fence refused, newer adopted.
        assert!(matches!(
            next_screen_index(&mut assigned, "a", Some("run:0"), 2),
            Err(BackendError::LeaseConflict(_))
        ));
        assert_eq!(
            next_screen_index(&mut assigned, "a", Some("run:2"), 2).unwrap(),
            0
        );
        assert_eq!(assigned["a"].lease_id.as_deref(), Some("run:2"));
        // Limit reached with no idle slot to evict: allocation error.
        let mut full: HashMap<String, ScreenSlot> = HashMap::new();
        full.insert("a".into(), slot(0, None));
        assert!(matches!(
            next_screen_index(&mut full, "b", None, 1),
            Err(BackendError::Other(ref m)) if m.contains("cannot allocate")));
        // Releasing slot refuses a fresh ensure.
        full.get_mut("a").unwrap().releasing = true;
        assert!(matches!(
            next_screen_index(&mut full, "a", None, 1),
            Err(BackendError::LeaseConflict(_))
        ));
    }

    #[test]
    fn release_and_warm_completion_match_ts() {
        let mut assigned: HashMap<String, ScreenSlot> = HashMap::new();
        assigned.insert(
            "a".into(),
            ScreenSlot {
                index: 3,
                lease_id: Some("run:2".into()),
                view_token: Some("view".into()),
                ensured_at: Some(10),
                ..Default::default()
            },
        );
        // A stale fence releases nothing.
        assert_eq!(
            release_assigned_screen(&mut assigned, "a", Some("run:1")),
            None
        );
        assert_eq!(
            release_assigned_screen(&mut assigned, "a", Some("run:2")),
            Some(3)
        );
        assert!(assigned["a"].releasing);
        assert!(assigned["a"].ensured_at.is_none());
        complete_warm_released_screen(&mut assigned, "a", 3, 99);
        assert!(!assigned["a"].releasing);
        assert_eq!(assigned["a"].idle_at, Some(99));
        assert_eq!(assigned["a"].view_token.as_deref(), Some("view"));
        assert_eq!(oldest_idle_screen(&assigned, 10).as_deref(), Some("a"));
        assert_eq!(release_assigned_screen(&mut assigned, "a", None), Some(3));
        complete_released_screen(&mut assigned, "a", 3);
        assert!(!assigned.contains_key("a"));
    }

    #[test]
    fn action_steps_match_ts_shapes() {
        let wait =
            container_action_step(&ComputerAction::Wait { ms: 99_000.0 }, ":1", None).unwrap();
        assert_eq!(wait["waitMs"], 5_000.0);
        let key = container_action_step(
            &ComputerAction::Key {
                key: "enter".into(),
                modifiers: Some(vec!["ctrl".into()]),
            },
            ":2",
            None,
        )
        .unwrap();
        assert_eq!(key["argv"][1], "DISPLAY=:2");
        assert_eq!(key["argv"][5], "ctrl+Return");
        let scroll = container_action_step(
            &ComputerAction::Scroll {
                direction: ScrollDirection::Left,
                amount: Some(99.0),
                x: Some(10.4),
                y: Some(20.6),
            },
            ":1",
            None,
        )
        .unwrap();
        let argv: Vec<&str> = scroll["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(argv.contains(&"mousemove"), "{argv:?}");
        assert_eq!(argv[argv.len() - 1], "6");
        assert_eq!(argv[argv.len() - 2], "20");
        let open_file = container_action_step(
            &ComputerAction::Open {
                path: "notes/a b.txt".into(),
            },
            ":1",
            Some("/profile"),
        )
        .unwrap();
        assert_eq!(open_file["argv"][2], "RAKAZO_BROWSER_PROFILE=/profile");
        assert_eq!(open_file["argv"][3], "rakazo-browser");
        assert_eq!(open_file["argv"][4], "file:///home/rakazo/notes/a%20b.txt");
        assert_eq!(
            container_action_step(
                &ComputerAction::Open {
                    path: "../escape".into()
                },
                ":1",
                None,
            )
            .unwrap_err(),
            "path escapes the computer workspace"
        );
        let open_url = container_action_step(
            &ComputerAction::Open {
                path: "HTTPS://example.test/x".into(),
            },
            ":1",
            None,
        )
        .unwrap();
        assert_eq!(open_url["argv"][2], "xdg-open");
        let focus = container_action_step(
            &ComputerAction::Focus {
                application: "chrome".into(),
                uri: Some("https://example.test".into()),
            },
            ":1",
            Some("/profile"),
        )
        .unwrap();
        assert_eq!(focus["argv"][2], "RAKAZO_BROWSER_PROFILE=/profile");
        assert_eq!(focus["argv"][3], "rakazo-focus-or-launch");
        assert_eq!(focus["argv"][4], "rakazo-browser");
        let pointer = container_action_step(
            &ComputerAction::Pointer {
                x: 5.0,
                y: 6.0,
                button: Some(PointerButton::Right),
                action_type: PointerActionType::Click,
            },
            ":1",
            None,
        )
        .unwrap();
        assert_eq!(pointer["argv"].as_array().unwrap().len(), 9);
        assert_eq!(pointer["argv"][8], "3");
    }

    #[test]
    fn control_gating_and_timeout_match_ts() {
        let aimed = vec![ComputerAction::Scroll {
            direction: ScrollDirection::Left,
            amount: None,
            x: Some(1.0),
            y: Some(2.0),
        }];
        assert!(!control_handles_actions(None, &aimed));
        let mut labels = HashMap::new();
        labels.insert("rakazo.control.aimedScroll".to_string(), "1".to_string());
        assert!(control_handles_actions(Some(&labels), &aimed));
        let plain = vec![ComputerAction::Scroll {
            direction: ScrollDirection::Down,
            amount: None,
            x: None,
            y: None,
        }];
        assert!(control_handles_actions(None, &plain));
        assert_eq!(computer_control_timeout_ms(&[], 0.0), 15_000);
        let waits = vec![
            ComputerAction::Wait { ms: 9_000.0 },
            ComputerAction::Focus {
                application: "x".into(),
                uri: None,
            },
        ];
        // 15000 base + 5000 clamped wait + 13400 focus + 1000 settle.
        assert_eq!(computer_control_timeout_ms(&waits, 1_000.0), 34_400);
        let many: Vec<ComputerAction> = (0..24)
            .map(|_| ComputerAction::Focus {
                application: "x".into(),
                uri: None,
            })
            .collect();
        assert_eq!(
            computer_control_timeout_ms(&many, 5_000.0),
            15_000 + 24 * 13_400 + 5_000
        );
        assert!(control_error_is_unavailable(
            "connect ECONNREFUSED 10.0.0.1:7070"
        ));
        assert!(!control_error_is_unavailable("computer control failed"));
    }

    #[test]
    fn observation_and_browser_reply_parsing_match_ts() {
        let parsed = parse_observation(
            "GEOM 1920 1080\nCURSOR X=10 Y=20 WINDOWX=1\nWINDOW 0x123\nTITLE Hello\nIMAGE aGVsbG8=\n",
        )
        .unwrap();
        assert_eq!((parsed.width, parsed.height), (1920, 1080));
        assert_eq!(parsed.cursor, Some(CursorPosition { x: 10, y: 20 }));
        assert_eq!(parsed.active_window.as_ref().unwrap().id, "0x123");
        assert_eq!(
            parsed.active_window.unwrap().title.as_deref(),
            Some("Hello")
        );
        let bare = parse_observation("IMAGE aGVsbG8=\n").unwrap();
        assert_eq!((bare.width, bare.height), (1280, 800));
        assert!(bare.cursor.is_none() && bare.active_window.is_none());
        assert_eq!(
            parse_observation("GEOM 1 2\n").unwrap_err(),
            "screen capture returned no image"
        );
        let not_ready = r#"{"ok":false,"error":"CDP not ready on 9222 (running=no)"}"#;
        assert!(page_browser_not_ready(0, not_ready));
        assert!(!page_browser_not_ready(
            0,
            r#"{"ok":false,"uncertain":true,"error":"CDP not ready"}"#
        ));
        assert!(!page_browser_not_ready(2, not_ready));
        let refused = refused_command(r#"{"ok":false,"error":"nope","extra":1}"#).unwrap();
        assert_eq!(refused["extra"], 1);
        assert!(refused_command(r#"{"ok":true}"#).is_none());
    }

    #[test]
    fn publish_and_control_endpoint_resolution_match_ts() {
        let mut networks = HashMap::new();
        networks.insert("rakazo-net".to_string(), "172.18.0.5".to_string());
        assert_eq!(
            resolve_screen_publish_target(
                ScreenNetworkMode::Published,
                Some("rakazo-net"),
                &networks,
                Some("49152"),
                "6080",
                "127.0.0.1",
            ),
            Some(("127.0.0.1".into(), "49152".into()))
        );
        assert_eq!(
            resolve_screen_publish_target(
                ScreenNetworkMode::Internal,
                Some("rakazo-net"),
                &networks,
                Some("49152"),
                "6080",
                "127.0.0.1",
            ),
            Some(("172.18.0.5".into(), "6080".into()))
        );
        assert!(
            resolve_screen_publish_target(
                ScreenNetworkMode::Published,
                Some("rakazo-net"),
                &networks,
                None,
                "6080",
                "127.0.0.1",
            )
            .is_none()
        );
        let bindings = vec![PortBinding {
            host_ip: Some("127.0.0.1".into()),
            host_port: Some("49160".into()),
        }];
        assert_eq!(
            published_loopback_control_host_port(Some(&bindings)).as_deref(),
            Some("49160")
        );
        let mut networks = networks.clone();
        networks.insert("other".into(), "10.0.0.9".into());
        assert_eq!(
            resolve_computer_control_endpoint(
                Some("tok"),
                Some("rakazo-net"),
                &networks,
                Some("49160"),
                true,
            ),
            Some(("http://127.0.0.1:49160/v1/desktop".into(), "tok".into()))
        );
        assert_eq!(
            resolve_computer_control_endpoint(
                Some("tok"),
                Some("rakazo-net"),
                &networks,
                None,
                false,
            ),
            Some(("http://172.18.0.5:7070/v1/desktop".into(), "tok".into()))
        );
        assert!(
            resolve_computer_control_endpoint(
                Some("tok"),
                Some("rakazo-net"),
                &networks,
                None,
                true
            )
            .is_none()
        );
        assert!(
            resolve_computer_control_endpoint(Some(""), Some("rakazo-net"), &networks, None, false)
                .is_none()
        );
        assert_eq!(
            screen_url_with_token("http://127.0.0.1:49152/embed.html", "tok-1"),
            "http://127.0.0.1:49152/embed.html?path=websockify%3Ftoken%3Dtok-1"
        );
        let env = computer_command_env(None);
        assert!(env.contains(&"DISPLAY=".to_string()));
        let layout = crate::desktop::screen_ports(1, &crate::desktop::DOCKER_DESKTOP_ENV).unwrap();
        let env = computer_command_env(Some(&layout));
        assert!(env.contains(&"DISPLAY=:2".to_string()));
        assert!(env.contains(&"RAKAZO_CDP_PORT=9223".to_string()));
    }
}
