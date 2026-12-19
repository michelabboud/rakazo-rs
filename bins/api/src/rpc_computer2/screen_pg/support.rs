//! Screen support helpers for `screen_pg` (TOOL-32): secret and
//! origin resolution, payload coercion, and workspace path rules.
//! Split out to keep the procedure module under the line cap.

use serde_json::Value;

use super::super::RpcError;
use crate::rpc_computer2::screen_pg::DEV_SCREEN_PROXY_SECRET_PLACEHOLDER;
use rakazo_adapters::computer_providers::descriptor;
use rakazo_contracts::network_host::secure_http_origin;

pub(super) fn dev_secrets_allowed() -> bool {
    std::env::var("RAKAZO_ALLOW_DEV_SECRETS")
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
        || matches!(
            std::env::var("NODE_ENV").ok().as_deref(),
            Some("development") | Some("test")
        )
}

/// TS `resolveScreenProxySecret` (dedicated-secret rules).
pub(crate) fn resolve_screen_proxy_secret() -> Result<String, String> {
    let value = std::env::var("SCREEN_PROXY_SECRET")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let Some(value) = value else {
        if dev_secrets_allowed() {
            return Ok(DEV_SCREEN_PROXY_SECRET_PLACEHOLDER.to_owned());
        }
        return Err(
            "Set SCREEN_PROXY_SECRET to a dedicated random screen proxy credential.".to_owned(),
        );
    };
    if !dev_secrets_allowed() && value == DEV_SCREEN_PROXY_SECRET_PLACEHOLDER {
        return Err(
            "Replace the SCREEN_PROXY_SECRET placeholder with a dedicated random credential."
                .to_owned(),
        );
    }
    for conflict in ["BETTER_AUTH_SECRET", "SANDBOX_SUPERVISOR_TOKEN"] {
        if std::env::var(conflict).ok().as_deref() == Some(value.as_str()) {
            return Err(
                "SCREEN_PROXY_SECRET must differ from BETTER_AUTH_SECRET and SANDBOX_SUPERVISOR_TOKEN."
                    .to_owned(),
            );
        }
    }
    if !dev_secrets_allowed() && value.chars().count() < 32 {
        return Err(
            "SCREEN_PROXY_SECRET must be at least 32 characters outside local tests.".to_owned(),
        );
    }
    Ok(value)
}

pub(super) fn resolve_web_origin() -> String {
    for source in ["WEB_ORIGIN", "BETTER_AUTH_URL"] {
        if let Ok(value) = std::env::var(source)
            && let Some(origin) = secure_http_origin(Some(&value))
        {
            return origin;
        }
    }
    "http://localhost:5173".to_owned()
}

pub(super) fn control_ended() -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: "Computer control ended.".to_owned(),
        status: 409,
    }
}

pub(super) fn payload_number(payload: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    match payload.get(key) {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

pub(super) fn payload_string(payload: &serde_json::Map<String, Value>, key: &str) -> String {
    match payload.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

pub(super) fn scroll_direction(value: Option<&Value>) -> String {
    match value.and_then(Value::as_str) {
        Some("up") => "up".to_owned(),
        Some("left") => "left".to_owned(),
        Some("right") => "right".to_owned(),
        _ => "down".to_owned(),
    }
}

pub(super) fn transfer_max_bytes(kind: &str) -> usize {
    let configured = rakazo_contracts::threads_attachments::attachment_max_bytes(None);
    let kind_max = descriptor(kind)
        .and_then(|definition| definition.capabilities.max_file_bytes)
        .map(|value| value as usize)
        .unwrap_or(usize::MAX);
    configured.min(kind_max)
}

pub(super) fn attachment_size_label(max_bytes: usize) -> String {
    rakazo_contracts::threads_attachments::attachment_size_label(max_bytes)
}

/// TS `parseComputerMode`: member computers are dedicated to
/// their person.
pub(super) fn parse_computer_mode(scope: &str) -> Result<&'static str, RpcError> {
    match scope {
        "team" => Ok("team"),
        "dedicated" | "member" => Ok("dedicated"),
        _ => Err(RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: format!("Unknown computer scope: {scope}"),
            status: 500,
        }),
    }
}

pub(super) fn normalize_workspace_path(value: &str) -> Result<String, RpcError> {
    let normalized = value.replace('\\', "/");
    let normalized = normalized.trim_start_matches('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(RpcError::bad_request("Path escapes the computer workspace"));
        }
        segments.push(segment);
    }
    Ok(segments.join("/"))
}

pub(super) fn expand_home_prefix(value: &str) -> String {
    let portable = value.replace('\\', "/");
    for prefix in ["~", "/home/rakazo"] {
        if portable == prefix {
            return "/".to_owned();
        }
        if let Some(rest) = portable.strip_prefix(&format!("{prefix}/")) {
            return format!("/{rest}");
        }
    }
    value.to_owned()
}

pub(super) fn strip_virtual_workspace_root(value: &str) -> Option<String> {
    let portable = value.replace('\\', "/");
    if portable == "/" {
        Some(String::new())
    } else {
        portable.strip_prefix('/').map(str::to_owned)
    }
}

pub(super) fn is_team_root_path(value: &str) -> bool {
    value == "shared"
        || value.starts_with("shared/")
        || value == "bots"
        || value.starts_with("bots/")
}

pub(super) fn resolve_bot_workspace_path(
    scope: &str,
    bot_id: &str,
    raw_path: &str,
) -> Result<String, RpcError> {
    let requested = expand_home_prefix(raw_path);
    if scope != "team" {
        return Ok(requested);
    }
    let explicit = strip_virtual_workspace_root(&requested);
    let normalized = normalize_workspace_path(explicit.as_deref().unwrap_or(&requested))?;
    if explicit.is_some() || is_team_root_path(&normalized) {
        return Ok(normalized);
    }
    Ok(format!(
        "bots/{}/{}",
        normalize_workspace_path(bot_id)?,
        normalized
    ))
}

/// Paths a user may write while controlling this bot: its home,
/// or shared/ (TS `resolveBotUploadPath`).
pub(super) fn resolve_bot_upload_path(scope: &str, bot_id: &str, requested: &str) -> Result<String, RpcError> {
    let mode = parse_computer_mode(scope)?;
    let stored = resolve_bot_workspace_path(mode, bot_id, requested)?;
    let normalized = normalize_workspace_path(&stored)?;
    if mode != "team" {
        return Ok(normalized);
    }
    let bot_directory = format!("bots/{}", normalize_workspace_path(bot_id)?);
    if normalized == bot_directory
        || normalized.starts_with(&format!("{bot_directory}/"))
        || normalized == "shared"
        || normalized.starts_with("shared/")
    {
        Ok(normalized)
    } else {
        Err(RpcError::bad_request("Path escapes the bot workspace"))
    }
}

pub(super) fn with_view_only(url: &str, view_only: bool) -> String {
    let wanted = if view_only { "true" } else { "false" };
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            let pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .filter(|(key, _)| key != "view_only")
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect();
            {
                let mut query = parsed.query_pairs_mut();
                query.clear();
                query.extend_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
                query.append_pair("view_only", wanted);
            }
            parsed.to_string()
        }
        Err(_) => {
            let join = if url.contains('?') { "&" } else { "?" };
            format!("{url}{join}view_only={wanted}")
        }
    }
}
