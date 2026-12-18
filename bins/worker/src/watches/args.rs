//! `{{today}}` substitution in a tool watch's saved arguments
//! (MEM-26 A1). TS source:
//! `packages/adapters/src/routines/routine-watch-args.ts`.

use serde_json::{Map, Value};

const DAY_MS: i64 = 86_400_000;
/// Tool arguments are a few levels deep; anything nested further is sent as saved.
const MAX_DEPTH: usize = 8;

/// A change trigger's tool arguments are saved once, so a date written into them goes stale. A
/// string argument that is exactly `{{today}}`, `{{today+2d}}` or `{{today-7d}}` is sent as that
/// calendar day (YYYY-MM-DD) in the routine's timezone, worked out again at every check. Anything
/// else, including text that only contains such a marker, is sent as saved.
pub fn resolve_watch_args(args: &Map<String, Value>, now_ms: i64, timezone: Option<&str>) -> Map<String, Value> {
    let today = today_midnight_utc_ms(now_ms, timezone);
    fn resolve(value: &Value, today: i64, depth: usize) -> Value {
        match value {
            Value::String(text) => match relative_day(text) {
                Some(days) => Value::String(iso_date(today + days * DAY_MS)),
                None => value.clone(),
            },
            Value::Array(items) if depth < MAX_DEPTH => Value::Array(
                items.iter().map(|item| resolve(item, today, depth + 1)).collect(),
            ),
            Value::Object(record) if depth < MAX_DEPTH => Value::Object(
                record
                    .iter()
                    .map(|(key, item)| (key.clone(), resolve(item, today, depth + 1)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    match resolve(&Value::Object(args.clone()), today, 0) {
        Value::Object(map) => map,
        _ => unreachable!("object resolves to object"),
    }
}

/// The `{{today}}` / `{{today±Nd}}` marker (1–3 digits), as a day offset.
fn relative_day(text: &str) -> Option<i64> {
    let inner = text.strip_prefix("{{today")?.strip_suffix("}}")?;
    if inner.is_empty() {
        return Some(0);
    }
    let (sign, digits) = inner.split_at(1);
    let sign = match sign {
        "+" => 1,
        "-" => -1,
        _ => return None,
    };
    let digits = digits.strip_suffix('d')?;
    if digits.is_empty() || digits.len() > 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let days: i64 = digits.parse().ok()?;
    Some(days * sign)
}

/// The UTC midnight (epoch ms) of the calendar day containing
/// `now_ms` in `timezone` (UTC when absent or unreadable).
fn today_midnight_utc_ms(now_ms: i64, timezone: Option<&str>) -> i64 {
    use rakazo_core::primitives::time::{DAY_MS, days_from_civil, valid_timezone_or_utc};
    let zone_name = valid_timezone_or_utc(timezone.unwrap_or("UTC"));
    let zone = jiff::tz::TimeZone::get(zone_name).unwrap_or(jiff::tz::TimeZone::UTC);
    let timestamp =
        jiff::Timestamp::from_millisecond(now_ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let date = timestamp.to_zoned_datetime(zone).date();
    days_from_civil(i64::from(date.year()), u32::try_from(date.month()).unwrap_or(1), u32::try_from(date.day()).unwrap_or(1)) * DAY_MS
}

fn iso_date(ms: i64) -> String {
    use rakazo_core::primitives::time::{DAY_MS, civil_from_days};
    let (year, month, day) = civil_from_days(ms.div_euclid(DAY_MS));
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_relative_days_recursively() {
        // 2026-01-01T12:00:00Z in UTC.
        let now_ms = 1_767_268_800_000;
        let args: Map<String, Value> = serde_json::from_value(json!({
            "today": "{{today}}",
            "plus": "{{today+2d}}",
            "minus": ["{{today-7d}}", "prefix {{today}} suffix", "{{tomorrow}}"],
            "nested": { "when": "{{today+1d}}" },
        }))
        .unwrap();
        let resolved = resolve_watch_args(&args, now_ms, None);
        assert_eq!(resolved["today"], "2026-01-01");
        assert_eq!(resolved["plus"], "2026-01-03");
        assert_eq!(resolved["minus"][0], "2025-12-25");
        assert_eq!(resolved["minus"][1], "prefix {{today}} suffix");
        assert_eq!(resolved["minus"][2], "{{tomorrow}}");
        assert_eq!(resolved["nested"]["when"], "2026-01-02");
    }

    #[test]
    fn timezone_moves_the_day() {
        // 2026-01-01T02:00:00Z is still 2025-12-31 in New York.
        let now_ms = 1_767_232_800_000;
        let args: Map<String, Value> =
            serde_json::from_value(json!({ "d": "{{today}}" })).unwrap();
        let resolved = resolve_watch_args(&args, now_ms, Some("America/New_York"));
        assert_eq!(resolved["d"], "2025-12-31");
    }
}
