//! Device action shapes (ACC-16, D4): the one action
//! (`app_usage.today`, version 1, android), its strict input
//! and result types, the claim contents, and the exact texts a
//! run sees for each outcome.
//! TS sources: packages/contracts/src/devices/device-actions.ts,
//! packages/adapters/src/devices/execution/device-results.prompt.ts.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::devices::DeviceActionId;

/// `DEVICE_INVOCATION_WINDOW_MS`: how long a phone has to claim
/// and answer (already in devices.rs, re-exported here for the
/// invocation layer).
pub use crate::devices::{APP_USAGE_TODAY, DEVICE_INVOCATION_WINDOW_MS, MAX_APP_USAGE_APPS};

/// `EXPIRY_MARGIN_MS`: the backup job fires this long after the
/// deadline, so the waiting run settles first.
pub const EXPIRY_MARGIN_MS: i64 = 30_000;

/// `MAX_CLAIMED` (W1).
pub const MAX_CLAIMED: usize = 8;

/// The current version of an action (D4: app_usage.today is 1).
pub fn action_version(action: DeviceActionId) -> i64 {
    match action {
        DeviceActionId::AppUsageToday => 1,
    }
}

/// The platforms an action may be granted on (D3).
pub fn action_platforms(action: DeviceActionId) -> &'static [&'static str] {
    match action {
        DeviceActionId::AppUsageToday => &["android"],
    }
}

/// Reads a stored or claimed action word strictly.
pub fn action_of(word: &str) -> Option<DeviceActionId> {
    match word {
        APP_USAGE_TODAY => Some(DeviceActionId::AppUsageToday),
        _ => None,
    }
}

/// The action word on the wire.
pub fn action_word(action: DeviceActionId) -> &'static str {
    match action {
        DeviceActionId::AppUsageToday => APP_USAGE_TODAY,
    }
}

// ---------------------------------------------------------------------------
// Texts for the run (M1 / device-results.prompt.ts).

/// `PHONE_UNAVAILABLE`: no invocation could be started.
pub fn phone_unavailable() -> Value {
    json!({ "error": "That phone is not paired, or the user turned this off on it. Tell the user." })
}

/// `NOT_STARTED`: the deadline passed with the work unclaimed.
pub fn not_started() -> Value {
    json!({ "error": "The phone did not pick up the request in time. Rakazo must be open on it; ask the user to open it and try again." })
}

/// `NO_ANSWER`: claimed but never answered.
pub fn no_answer() -> Value {
    json!({ "error": "The phone started but did not answer in time. Try again." })
}

// ---------------------------------------------------------------------------
// Input (D4): strict object, `app` optional, trimmed, 1..100.

/// Parses and normalizes an action input (trimmed `app` kept).
/// Returns None when the input does not fit D4.
pub fn parse_input(action: DeviceActionId, value: &Value) -> Option<Value> {
    match action {
        DeviceActionId::AppUsageToday => {
            let object = value.as_object()?;
            if object.keys().any(|key| key != "app") {
                return None;
            }
            match object.get("app") {
                None => Some(json!({})),
                Some(app) => {
                    let app = app.as_str()?.trim();
                    if app.is_empty() || app.chars().count() > 100 {
                        return None;
                    }
                    Some(json!({ "app": app }))
                }
            }
        }
    }
}

/// The typed view of a validated `app_usage.today` input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppUsageTodayInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

// ---------------------------------------------------------------------------
// Result (D4): strict discriminated union on `status`.

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AppUsageApp {
    pub name: String,
    pub package_name: String,
    pub foreground_ms: i64,
}

/// `z.iso.datetime({ offset: true })` as the phone emits it:
/// `YYYY-MM-DDTHH:MM:SS[.fff](Z|±HH:MM)` with sane field ranges.
pub fn valid_instant(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    let pair = |at: usize| -> Option<u32> {
        if digit(at) && digit(at + 1) {
            Some(u32::from(bytes[at] - b'0') * 10 + u32::from(bytes[at + 1] - b'0'))
        } else {
            None
        }
    };
    // Date at fixed offsets: 0..4 year, 4 '-', 5..7 month, 7 '-',
    // 8..10 day, 10 'T', 11..13 hour, 13 ':', 14..16 minute,
    // 16 ':', 17..19 second, then optional fraction and offset.
    if bytes.len() < 20
        || bytes.get(10) != Some(&b'T')
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
        || !(0..4).all(digit)
        || bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
    {
        return false;
    }
    let Some(month) = pair(5) else { return false };
    let Some(day) = pair(8) else { return false };
    let Some(hour) = pair(11) else { return false };
    let Some(minute) = pair(14) else { return false };
    let Some(second) = pair(17) else { return false };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return false;
    }
    let mut at = 19;
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        let start = at;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        if at == start {
            return false;
        }
    }
    match bytes.get(at) {
        Some(b'Z') => at + 1 == bytes.len(),
        Some(b'+' | b'-') => {
            at + 6 == bytes.len()
                && bytes.get(at + 3) == Some(&b':')
                && pair(at + 1).is_some_and(|hh| hh <= 23)
                && pair(at + 4).is_some_and(|mm| mm <= 59)
        }
        _ => false,
    }
}

/// The strict `app_usage.today` result (D4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AppUsageTodayResult {
    #[serde(rename_all = "camelCase")]
    Ok {
        from: String,
        to: String,
        #[serde(rename = "timeZone")]
        time_zone: String,
        apps: Vec<AppUsageApp>,
    },
    PermissionRequired,
    Unavailable,
}

fn parse_app_usage_result(value: &Value) -> Option<AppUsageTodayResult> {
    let object = value.as_object()?;
    match object.get("status")?.as_str()? {
        "ok" => {
            if object.len() != 5
                || !object.contains_key("from")
                || !object.contains_key("to")
                || !object.contains_key("timeZone")
                || !object.contains_key("apps")
            {
                return None;
            }
            let from = object.get("from")?.as_str()?;
            let to = object.get("to")?.as_str()?;
            if !valid_instant(from) || !valid_instant(to) {
                return None;
            }
            let time_zone = object.get("timeZone")?.as_str()?;
            if time_zone.is_empty() || time_zone.chars().count() > 64 {
                return None;
            }
            let raw_apps = object.get("apps")?.as_array()?;
            if raw_apps.len() > MAX_APP_USAGE_APPS {
                return None;
            }
            let mut apps = Vec::with_capacity(raw_apps.len());
            for raw in raw_apps {
                let app = raw.as_object()?;
                if app.len() != 3 {
                    return None;
                }
                let name = app.get("name")?.as_str()?;
                let package_name = app.get("packageName")?.as_str()?;
                let foreground_ms = app.get("foregroundMs")?.as_i64()?;
                if name.chars().count() > 200
                    || package_name.is_empty()
                    || package_name.chars().count() > 255
                    || !(0..=90_000_000).contains(&foreground_ms)
                {
                    return None;
                }
                apps.push(AppUsageApp {
                    name: name.to_string(),
                    package_name: package_name.to_string(),
                    foreground_ms,
                });
            }
            Some(AppUsageTodayResult::Ok {
                from: from.to_string(),
                to: to.to_string(),
                time_zone: time_zone.to_string(),
                apps,
            })
        }
        "permission_required" if object.len() == 1 => Some(AppUsageTodayResult::PermissionRequired),
        "unavailable" if object.len() == 1 => Some(AppUsageTodayResult::Unavailable),
        _ => None,
    }
}

/// Parses a phone answer strictly (D4); None when it does not fit.
pub fn parse_result(action: DeviceActionId, value: &Value) -> Option<AppUsageTodayResult> {
    match action {
        DeviceActionId::AppUsageToday => parse_app_usage_result(value),
    }
}

/// `deviceToolResult` (M1): what the run sees for an answer;
/// the `ok` result itself passes through unchanged.
pub fn tool_result(result: &AppUsageTodayResult) -> Value {
    match result {
        AppUsageTodayResult::Ok { .. } => serde_json::to_value(result).unwrap_or(Value::Null),
        AppUsageTodayResult::PermissionRequired => json!({
            "error": "Usage access is off on that phone. Ask the user to allow it from Rakazo's settings on the phone."
        }),
        AppUsageTodayResult::Unavailable => json!({
            "error": "The phone could not read its app usage just now."
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_result() -> Value {
        json!({
            "status": "ok",
            "from": "2026-12-02T00:00:00+01:00",
            "to": "2026-12-02T15:00:00+01:00",
            "timeZone": "Europe/Paris",
            "apps": [{ "name": "Chat", "packageName": "com.example.chat", "foregroundMs": 1800000 }]
        })
    }

    #[test]
    fn result_ok_parses_and_passes_through() {
        let parsed = parse_result(DeviceActionId::AppUsageToday, &ok_result()).unwrap();
        assert_eq!(tool_result(&parsed), ok_result());
    }

    #[test]
    fn result_rejects_extra_keys_and_bad_values() {
        let mut extra = ok_result();
        extra["extra"] = json!(1);
        assert!(parse_result(DeviceActionId::AppUsageToday, &extra).is_none());
        let mut no_offset = ok_result();
        no_offset["from"] = json!("2026-12-02T00:00:00");
        assert!(parse_result(DeviceActionId::AppUsageToday, &no_offset).is_none());
        let mut too_many = ok_result();
        too_many["apps"] = json!(
            (0..21)
                .map(|_| json!({"name": "a", "packageName": "p", "foregroundMs": 1}))
                .collect::<Vec<_>>()
        );
        assert!(parse_result(DeviceActionId::AppUsageToday, &too_many).is_none());
        let mut too_long = ok_result();
        too_long["apps"][0]["foregroundMs"] = json!(90_000_001);
        assert!(parse_result(DeviceActionId::AppUsageToday, &too_long).is_none());
    }

    #[test]
    fn refusals_map_to_texts() {
        let perm = parse_result(
            DeviceActionId::AppUsageToday,
            &json!({ "status": "permission_required" }),
        )
        .unwrap();
        assert_eq!(
            tool_result(&perm)["error"],
            "Usage access is off on that phone. Ask the user to allow it from Rakazo's settings on the phone."
        );
        assert!(
            parse_result(
                DeviceActionId::AppUsageToday,
                &json!({ "status": "permission_required", "apps": [] })
            )
            .is_none()
        );
    }

    #[test]
    fn input_trims_and_bounds() {
        assert_eq!(
            parse_input(DeviceActionId::AppUsageToday, &json!({ "app": "  Chat " })),
            Some(json!({ "app": "Chat" }))
        );
        assert_eq!(
            parse_input(DeviceActionId::AppUsageToday, &json!({})),
            Some(json!({}))
        );
        assert!(parse_input(DeviceActionId::AppUsageToday, &json!({ "app": "   " })).is_none());
        assert!(parse_input(DeviceActionId::AppUsageToday, &json!({ "apps": 1 })).is_none());
    }
}
