//! Native crash-report events, rebuilt from an allow list
//! (ACC-20 N5-N7). TS sources:
//! `apps/api/src/telemetry/native-monitoring.ts`
//! (`sanitizeNativeEvent`, `safeFrame`) and
//! `packages/logging/src/monitoring.ts` (breadcrumbs, the
//! monitoring-event rules, correlation tag keys). Nothing of
//! the input survives except what is named here.

use serde_json::{Map, Value};

use crate::sinks::{is_monitoring_user_id, scrub_monitoring_text, strip_monitoring_url};

/// `CORRELATION_TAG_KEYS`: shared by log sinks and client
/// adapters; these names are also the collector tags.
pub const CORRELATION_TAG_KEYS: [&str; 11] = [
    "request.id",
    "trace.id",
    "job.id",
    "run.id",
    "space.id",
    "thread.id",
    "bot.id",
    "computer.id",
    "routine.id",
    "skill.id",
    "connector.id",
];

/// The native surface a report arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Mobile,
    Desktop,
}

impl Surface {
    pub fn as_str(&self) -> &'static str {
        match self {
            Surface::Mobile => "mobile",
            Surface::Desktop => "desktop",
        }
    }
}

fn object(value: &Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    }
}

/// Cut at a character border after at most `max_units` UTF-16
/// units (JS `slice(0, n)` counts units; lengths here are bytes
/// only where the envelope says so).
fn slice_utf16(text: &str, max_units: usize) -> String {
    let mut used = 0usize;
    let mut end = text.len();
    for (at, ch) in text.char_indices() {
        let units = ch.len_utf16();
        if used + units > max_units {
            end = at;
            break;
        }
        used += units;
    }
    text[..end].to_string()
}

fn scrubbed(input: &Map<String, Value>, key: &str) -> Option<String> {
    let text = input.get(key)?.as_str()?;
    Some(slice_utf16(&scrub_monitoring_text(text), 8192))
}

fn safe_frame(value: &Value) -> Value {
    let frame = object(value);
    let mut result = Map::new();
    for key in [
        "function",
        "module",
        "filename",
        "abs_path",
        "instruction_addr",
        "symbol_addr",
        "image_addr",
        "addr_mode",
        "package",
    ] {
        if let Some(text) = frame.get(key).and_then(Value::as_str) {
            result.insert(key.to_string(), Value::String(strip_monitoring_url(text)));
        }
    }
    for key in ["lineno", "colno", "in_app"] {
        if let Some(v @ (Value::Number(_) | Value::Bool(_))) = frame.get(key) {
            result.insert(key.to_string(), v.clone());
        }
    }
    Value::Object(result)
}

fn digits_only(text: &str, max_digits: usize) -> bool {
    !text.is_empty() && text.len() <= max_digits && text.bytes().all(|b| b.is_ascii_digit())
}

/// One desktop tag pattern (`/^[a-zA-Z0-9_. -]{1,100}$/`).
fn process_name_ok(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 100
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ' ' | '-'))
}

/// `renderer.route`: `/seg/seg…` in `[a-z:-]`, `<word>:`, or `unknown`.
fn renderer_route_ok(text: &str) -> bool {
    if text.len() > 100 {
        return false;
    }
    if text == "unknown" {
        return true;
    }
    if let Some(word) = text.strip_suffix(':')
        && !word.is_empty()
        && word.len() <= 20
        && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    {
        return true;
    }
    text.starts_with('/')
        && text.split('/').skip(1).all(|seg| {
            seg.len() <= 24
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || matches!(b, b':' | b'-'))
        })
}

/// `renderer.memory_mb`: comma-joined groups of 1-6 digits, at most 10.
fn memory_mb_ok(text: &str) -> bool {
    let groups: Vec<&str> = text.split(',').collect();
    groups.len() <= 10 && groups.iter().all(|g| digits_only(g, 6))
}

/// Correlation and operation tag values: at most 200 units of
/// `[a-zA-Z0-9_.:-]`.
fn correlation_value_ok(text: &str) -> bool {
    !text.is_empty()
        && text.encode_utf16().count() <= 200
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

const SYSTEM_BREADCRUMBS: [&str; 7] = [
    "navigation",
    "app.lifecycle",
    "ui.lifecycle",
    "device.event",
    "device.orientation",
    "network.event",
    "system",
];
const HTTP_BREADCRUMBS: [&str; 3] = ["http", "xhr", "fetch"];
const SYSTEM_DATA_KEYS: [&str; 11] = [
    "screen",
    "state",
    "action",
    "from",
    "to",
    "level",
    "charging",
    "plugged",
    "position",
    "orientation",
    "type",
];
const BREADCRUMB_LEVELS: [&str; 6] = ["fatal", "error", "warning", "info", "debug", "log"];

/// URL path with id-looking segments replaced (`breadcrumbUrl`).
fn breadcrumb_url(value: &str) -> String {
    let no_query = value.split(['?', '#']).next().unwrap_or("");
    let path: String = if let Some((_, rest)) = no_query.split_once("://") {
        match rest.find('/') {
            Some(at) => rest[at..].to_string(),
            None => "/".to_string(),
        }
    } else if let Some(rest) = no_query.strip_prefix("//") {
        match rest.find('/') {
            Some(at) => rest[at..].to_string(),
            None => "/".to_string(),
        }
    } else if no_query.starts_with('/') {
        no_query.to_string()
    } else {
        format!("/{no_query}")
    };
    let segments: Vec<&str> = path.split('/').collect();
    if segments.get(1) != Some(&"api") && segments.get(1) != Some(&"rpc") {
        return "[external]".to_string();
    }
    let mapped: Vec<String> = segments
        .iter()
        .map(|segment| {
            let keep = segment.is_empty() || segment_ok(segment) || {
                // v<1-2 digits>
                segment.strip_prefix('v').is_some_and(|rest| {
                    !rest.is_empty() && rest.len() <= 2 && rest.bytes().all(|b| b.is_ascii_digit())
                })
            };
            if keep {
                (*segment).to_string()
            } else {
                ":id".to_string()
            }
        })
        .collect();
    slice_utf16(&mapped.join("/"), 200)
}

/// `^[a-zA-Z][a-zA-Z_.-]{0,63}$`
fn segment_ok(segment: &str) -> bool {
    let mut chars = segment.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    segment.len() <= 64 && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// `^[\w.:-]{1,100}$`
fn identifier_ok(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 100
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

fn finite_number(value: &Value) -> Option<Value> {
    match value {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).map(|_| value.clone()),
        _ => None,
    }
}

/// One breadcrumb through the allow list
/// (`sanitizeMonitoringBreadcrumb`), or `None` when dropped.
pub fn sanitize_breadcrumb(value: &Value) -> Option<Value> {
    let source = value.as_object()?;
    let category = source.get("category")?.as_str()?;
    let http = HTTP_BREADCRUMBS.contains(&category);
    if !http && !SYSTEM_BREADCRUMBS.contains(&category) {
        return None;
    }
    let mut crumb = Map::new();
    crumb.insert("category".into(), Value::String(category.to_string()));
    if let Some(kind) = source.get("type").and_then(Value::as_str)
        && !kind.is_empty()
        && kind.len() <= 20
        && kind.bytes().all(|b| b.is_ascii_lowercase())
    {
        crumb.insert("type".into(), Value::String(kind.to_string()));
    }
    if let Some(level) = source.get("level").and_then(Value::as_str)
        && BREADCRUMB_LEVELS.contains(&level)
    {
        crumb.insert("level".into(), Value::String(level.to_string()));
    }
    let timestamp = match source.get("timestamp") {
        Some(Value::String(text)) => chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|at| at.timestamp_millis() as f64 / 1000.0),
        Some(other) => finite_number(other).and_then(|v| v.as_f64()),
        None => None,
    };
    if let Some(seconds) = timestamp {
        let number = if seconds.fract() == 0.0 && seconds.abs() < 9.0e15 {
            serde_json::json!(seconds as i64)
        } else {
            serde_json::Number::from_f64(seconds).map_or(Value::Null, Value::Number)
        };
        if !number.is_null() {
            crumb.insert("timestamp".into(), number);
        }
    }
    let empty = Map::new();
    let input = source
        .get("data")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut data = Map::new();
    if http {
        if let Some(method) = input.get("method").and_then(Value::as_str)
            && !method.is_empty()
            && method.len() <= 10
            && method.bytes().all(|b| b.is_ascii_uppercase())
        {
            data.insert("method".into(), Value::String(method.to_string()));
        }
        if let Some(status) = input.get("status_code") {
            let integer = match status {
                Value::Number(n) => n
                    .as_i64()
                    .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
                _ => None,
            };
            if let Some(status) = integer {
                data.insert("status_code".into(), serde_json::json!(status));
            }
        }
        if let Some(url) = input.get("url").and_then(Value::as_str) {
            data.insert("url".into(), Value::String(breadcrumb_url(url)));
        }
    } else {
        for key in SYSTEM_DATA_KEYS {
            let item = input.get(key);
            let kept = match item {
                Some(v @ (Value::Bool(_) | Value::Number(_))) => finite_number(v),
                Some(Value::String(text)) if identifier_ok(text) => {
                    Some(Value::String(text.clone()))
                }
                _ => None,
            };
            if let Some(item) = kept {
                data.insert(key.to_string(), item);
            }
        }
    }
    if !data.is_empty() {
        crumb.insert("data".into(), Value::Object(data));
    }
    Some(Value::Object(crumb))
}

fn sanitized_breadcrumbs(value: Option<&Value>) -> Vec<Value> {
    let list: Vec<Value> = match value {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::Object(map)) => match map.get("values") {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let skip = list.len().saturating_sub(100);
    list.into_iter()
        .skip(skip)
        .filter_map(|item| sanitize_breadcrumb(&item))
        .collect()
}

/// Rebuild one native event from the allow list (N5-N7): never
/// cut down from the input, always built new.
pub fn sanitize_native_event(value: &Value, surface: Surface) -> Value {
    let input = object(value);
    let mut event = Map::new();
    let level = if input.get("level").and_then(Value::as_str) == Some("fatal") {
        "fatal"
    } else {
        "error"
    };
    event.insert("level".into(), Value::String(level.to_string()));
    let mut tags = Map::new();
    tags.insert(
        "surface".into(),
        Value::String(surface.as_str().to_string()),
    );
    event.insert("tags".into(), Value::Object(Map::new()));
    for key in ["event_id", "platform", "release", "dist", "message"] {
        if let Some(text) = scrubbed(&input, key) {
            event.insert(key.to_string(), Value::String(text));
        }
    }
    if let Some(v @ (Value::Number(_) | Value::String(_))) = input.get("timestamp") {
        event.insert("timestamp".into(), v.clone());
    }
    let empty = Map::new();
    let exception_input = input
        .get("exception")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if let Some(values) = exception_input.get("values").and_then(Value::as_array) {
        let mut kept_values = Vec::new();
        for item in values.iter().take(10) {
            let source = object(item);
            let mut exception = Map::new();
            for key in ["type", "value", "module"] {
                if let Some(text) = scrubbed(&source, key) {
                    exception.insert(key.to_string(), Value::String(text));
                }
            }
            let empty_frames = Map::new();
            let stacktrace = source
                .get("stacktrace")
                .and_then(Value::as_object)
                .unwrap_or(&empty_frames);
            if let Some(frames) = stacktrace.get("frames").and_then(Value::as_array) {
                let skip = frames.len().saturating_sub(200);
                let kept: Vec<Value> = frames.iter().skip(skip).map(safe_frame).collect();
                let mut trace = Map::new();
                trace.insert("frames".into(), Value::Array(kept));
                exception.insert("stacktrace".into(), Value::Object(trace));
            }
            let empty_mech = Map::new();
            let mechanism = source
                .get("mechanism")
                .and_then(Value::as_object)
                .unwrap_or(&empty_mech);
            let mech_type = mechanism
                .get("type")
                .and_then(Value::as_str)
                .map(scrub_monitoring_text)
                .unwrap_or_else(|| "native".to_string());
            let handled = mechanism.get("handled") == Some(&Value::Bool(true));
            let mut mech = Map::new();
            mech.insert("type".into(), Value::String(mech_type));
            mech.insert("handled".into(), Value::Bool(handled));
            exception.insert("mechanism".into(), Value::Object(mech));
            kept_values.push(Value::Object(exception));
        }
        let mut exception = Map::new();
        exception.insert("values".into(), Value::Array(kept_values));
        event.insert("exception".into(), Value::Object(exception));
    }

    let input_tags = input
        .get("tags")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let tag_text = |key: &str| input_tags.get(key).and_then(Value::as_str);
    let previous_launch = tag_text("startup.previous_launch") == Some("true");
    if surface == Surface::Mobile {
        if let Some(platform) = tag_text("mobile.platform")
            && matches!(platform, "ios" | "android")
        {
            tags.insert(
                "mobile.platform".into(),
                Value::String(platform.to_string()),
            );
        }
        if previous_launch {
            tags.insert(
                "startup.previous_launch".into(),
                Value::String("true".to_string()),
            );
        }
        if !previous_launch
            && let Some(screen) = tag_text("screen")
            && (screen == "other" || is_analytics_screen(screen))
        {
            tags.insert("screen".into(), Value::String(screen.to_string()));
        }
    }
    if surface == Surface::Desktop {
        if let Some(name) = tag_text("process.name")
            && process_name_ok(name)
        {
            tags.insert("process.name".into(), Value::String(name.to_string()));
        }
        if let Some(code) = tag_text("process.exit_code")
            && exit_code_ok(code)
        {
            tags.insert("process.exit_code".into(), Value::String(code.to_string()));
        }
        if let Some(route) = tag_text("renderer.route")
            && renderer_route_ok(route)
        {
            tags.insert("renderer.route".into(), Value::String(route.to_string()));
        }
        if let Some(uptime) = tag_text("renderer.uptime_min")
            && digits_only(uptime, 7)
        {
            tags.insert(
                "renderer.uptime_min".into(),
                Value::String(uptime.to_string()),
            );
        }
        if let Some(memory) = tag_text("renderer.memory_mb")
            && memory_mb_ok(memory)
        {
            tags.insert(
                "renderer.memory_mb".into(),
                Value::String(memory.to_string()),
            );
        }
    }
    for key in CORRELATION_TAG_KEYS
        .iter()
        .chain(std::iter::once(&"operation"))
    {
        if let Some(value) = tag_text(key)
            && correlation_value_ok(value)
        {
            tags.insert((*key).to_string(), Value::String(value.to_string()));
        }
    }
    if let Some(images) = input
        .get("debug_meta")
        .and_then(|meta| meta.as_object())
        .and_then(|meta| meta.get("images"))
        .and_then(Value::as_array)
    {
        let mut kept = Vec::new();
        for image in images.iter().take(100) {
            let source = object(image);
            let mut safe = Map::new();
            for key in [
                "type",
                "code_file",
                "debug_file",
                "debug_id",
                "uuid",
                "code_id",
                "image_addr",
                "image_size",
                "arch",
            ] {
                match source.get(key) {
                    Some(Value::String(text)) => {
                        safe.insert(key.to_string(), Value::String(strip_monitoring_url(text)));
                    }
                    Some(v @ Value::Number(_)) => {
                        safe.insert(key.to_string(), v.clone());
                    }
                    _ => {}
                }
            }
            kept.push(Value::Object(safe));
        }
        let mut debug_meta = Map::new();
        debug_meta.insert("images".into(), Value::Array(kept));
        event.insert("debug_meta".into(), Value::Object(debug_meta));
    }
    event.insert("tags".into(), Value::Object(tags));

    let crumbs = sanitized_breadcrumbs(input.get("breadcrumbs"));
    if surface == Surface::Mobile && !crumbs.is_empty() {
        event.insert("breadcrumbs".into(), Value::Array(crumbs));
    }
    if !event.contains_key("message") && !event.contains_key("exception") {
        event.insert(
            "message".into(),
            Value::String(format!("{} native process crashed", surface.as_str())),
        );
    }
    // Never attribute a cached crash from an earlier native
    // session to the current signed-in user (N7).
    let empty_user = Map::new();
    let user = input
        .get("user")
        .and_then(Value::as_object)
        .unwrap_or(&empty_user);
    let user_id = user.get("id").and_then(Value::as_str);
    let attributed = !previous_launch
        && matches!(
            input.get("platform").and_then(Value::as_str),
            Some("javascript" | "node")
        )
        && user_id.is_some_and(is_monitoring_user_id);
    let user_value = match user_id.filter(|_| attributed) {
        Some(id) => serde_json::json!({ "id": id, "ip_address": null }),
        None => serde_json::json!({ "ip_address": null }),
    };
    event.insert("user".into(), user_value);
    Value::Object(event)
}

fn exit_code_ok(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    digits_only(digits, 10)
}

const ANALYTICS_SCREENS: [&str; 13] = [
    "home",
    "chat",
    "onboarding",
    "settings",
    "integrations",
    "artifacts",
    "board",
    "computer",
    "search",
    "bot_profile",
    "routine",
    "new_bot",
    "plans",
];

fn is_analytics_screen(text: &str) -> bool {
    ANALYTICS_SCREENS.contains(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keys_never_survive() {
        let input = serde_json::json!({
            "level": "fatal",
            "platform": "node",
            "message": "boom token=abc123456789",
            "environment": "prod",
            "extra": { "secret": "x" },
            "request": { "url": "https://ex.com/?t=1", "headers": { "cookie": "s=1" } },
            "server_name": "host1",
            "user": { "id": "u1", "email": "a@b.c" },
            "event_id": "evt1",
            "unknown": [1, 2, 3],
        });
        let out = sanitize_native_event(&input, Surface::Desktop);
        let keys: Vec<&str> = out
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["level", "tags", "event_id", "platform", "message", "user"]
        );
        assert_eq!(out["user"], serde_json::json!({ "ip_address": null }));
        assert!(!out["message"].as_str().unwrap().contains("abc123456789"));
    }

    #[test]
    fn crash_message_and_user_attribution() {
        let bare = sanitize_native_event(&serde_json::json!({}), Surface::Mobile);
        assert_eq!(bare["message"], "mobile native process crashed");
        let pseudo = "a".repeat(64);
        let current = serde_json::json!({
            "platform": "javascript",
            "message": "m",
            "user": { "id": pseudo },
        });
        let out = sanitize_native_event(&current, Surface::Mobile);
        assert_eq!(out["user"]["id"], pseudo);
        let cached = serde_json::json!({
            "platform": "javascript",
            "message": "m",
            "user": { "id": pseudo },
            "tags": { "startup.previous_launch": "true" },
        });
        let out = sanitize_native_event(&cached, Surface::Mobile);
        assert_eq!(out["user"], serde_json::json!({ "ip_address": null }));
        assert_eq!(out["tags"]["startup.previous_launch"], "true");
    }

    #[test]
    fn tags_follow_the_patterns() {
        let input = serde_json::json!({
            "message": "m",
            "tags": {
                "mobile.platform": "ios",
                "screen": "chat",
                "process.name": "bad/name",
                "process.exit_code": "-3",
                "renderer.route": "/chat/123",
                "renderer.uptime_min": "42",
                "renderer.memory_mb": "512,256",
                "run.id": "run-1:x",
                "evil": "x",
            },
        });
        let out = sanitize_native_event(&input, Surface::Mobile);
        let tags = &out["tags"];
        assert_eq!(tags["mobile.platform"], "ios");
        assert_eq!(tags["screen"], "chat");
        assert!(
            tags.get("process.name").is_none(),
            "desktop tags stay out on mobile"
        );
        let out = sanitize_native_event(&input, Surface::Desktop);
        let tags = &out["tags"];
        assert!(tags.get("mobile.platform").is_none());
        assert!(tags.get("process.name").is_none(), "slash rejected");
        assert_eq!(tags["process.exit_code"], "-3");
        assert!(tags.get("renderer.route").is_none(), "id segment rejected");
        assert_eq!(tags["renderer.uptime_min"], "42");
        assert_eq!(tags["renderer.memory_mb"], "512,256");
        assert_eq!(tags["run.id"], "run-1:x");
        assert!(tags.get("evil").is_none());
    }

    #[test]
    fn breadcrumbs_allowlist() {
        let input = serde_json::json!({
            "message": "m",
            "breadcrumbs": [
                { "category": "http", "type": "x".repeat(30), "level": "info",
                  "data": { "method": "GET", "status_code": 200, "url": "https://h.com/api/bots/123abc?token=1", "body": "no" } },
                { "category": "console", "message": "dropped" },
                { "category": "navigation", "data": { "screen": "home", "title": "Chat with Bob" } },
            ],
        });
        let out = sanitize_native_event(&input, Surface::Mobile);
        let crumbs = out["breadcrumbs"].as_array().unwrap();
        assert_eq!(crumbs.len(), 2);
        assert_eq!(crumbs[0]["data"]["url"], "/api/bots/:id");
        assert!(
            crumbs[0].get("type").is_none(),
            "type over 20 chars dropped"
        );
        assert_eq!(crumbs[1]["data"], serde_json::json!({ "screen": "home" }));
        let desktop = sanitize_native_event(&input, Surface::Desktop);
        assert!(desktop.get("breadcrumbs").is_none(), "desktop carries none");
    }
}
