//! TS sources: `packages/contracts/src/routines/routine-watch.ts`
//! (the schema and its limits) and `routine-watch.ts`'s
//! `parseRoutineWatch` / `parseRoutineWatchState`: a stored watch
//! or state that cannot be read is `None`, never an error the
//! caller has to handle — except the stored MCP state, whose
//! caller distinguishes corrupt from absent.

use serde_json::Value;

use rakazo_contracts::routines::{
    RoutineWatch, RoutineWatchKind, RoutineWatchState, StoredRoutineWatchState,
};

/// `ROUTINE_WATCH_MIN_MINUTES`
pub const ROUTINE_WATCH_MIN_MINUTES: i64 = 5;
/// `ROUTINE_WATCH_DEFAULT_MINUTES`
pub const ROUTINE_WATCH_DEFAULT_MINUTES: i64 = 15;
/// `RESTOCK_VARIANT_MAX`
pub const RESTOCK_VARIANT_MAX: usize = 200;

const MAX_MCP_ARGUMENT_BYTES: usize = 16 * 1024;
const MAX_MCP_ARGUMENT_DEPTH: usize = 32;

/// Length in UTF-16 code units, as JS string `.length` counts.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn trimmed_len(text: &str) -> usize {
    utf16_len(text.trim())
}

/// An address an HTTPS or restock watch may check: HTTPS, with no
/// credentials, port or fragment (TS `isRoutineWatchHttpsUrl`).
pub fn is_routine_watch_https_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.fragment().is_none_or(|fragment| fragment.is_empty())
}

/// Bound the work before recursive JSON validation or
/// serialization (TS `mcpArgumentsWithinBudget`).
fn mcp_arguments_within_budget(value: &Value) -> bool {
    fn visit(value: &Value, depth: usize, budget: &mut i64) -> bool {
        *budget -= match value {
            Value::String(text) => utf16_len(text) as i64 + 1,
            _ => 1,
        };
        if *budget < 0 || depth > MAX_MCP_ARGUMENT_DEPTH {
            return false;
        }
        match value {
            Value::Array(items) => items.iter().all(|item| visit(item, depth + 1, budget)),
            Value::Object(record) => {
                for (key, child) in record {
                    *budget -= utf16_len(key) as i64;
                    if *budget < 0 || !visit(child, depth + 1, budget) {
                        return false;
                    }
                }
                true
            }
            _ => true,
        }
    }
    let mut budget = MAX_MCP_ARGUMENT_BYTES as i64;
    visit(value, 0, &mut budget)
}

fn mcp_arguments_valid(arguments: &serde_json::Map<String, Value>) -> bool {
    let value = Value::Object(arguments.clone());
    mcp_arguments_within_budget(&value)
        && serde_json::to_string(&value).is_ok_and(|text| text.len() <= MAX_MCP_ARGUMENT_BYTES)
}

fn trim_watch(watch: &mut RoutineWatch) {
    if let Some(paths) = &mut watch.paths {
        for path in paths {
            *path = path.trim().to_owned();
        }
    }
    fn trim_field(field: &mut Option<String>) {
        if let Some(text) = field {
            *text = text.trim().to_owned();
        }
    }
    trim_field(&mut watch.command);
    trim_field(&mut watch.tool);
    trim_field(&mut watch.url);
    trim_field(&mut watch.variant);
    if let Some(track) = &mut watch.track {
        for field in track {
            *field = field.trim().to_owned();
        }
    }
}

/// The schema's per-kind requirements and field bounds (the
/// superRefine and the `.min/.max` limits), with the schema's own
/// refusal texts.
pub fn validate_watch(watch: &RoutineWatch) -> Result<(), String> {
    let err = |text: &str| Err(text.to_owned());
    if watch.kind == RoutineWatchKind::Mcp && watch.mcp_event.is_none() {
        return err("Pick an MCP event");
    }
    if watch.kind == RoutineWatchKind::Files {
        match &watch.paths {
            Some(paths) if !paths.is_empty() => {
                if paths.len() > 20
                    || paths
                        .iter()
                        .any(|path| !(1..=500).contains(&utf16_len(path)))
                {
                    return Err("paths too large".to_owned());
                }
            }
            _ => return err("Add a file or folder to watch"),
        }
    }
    if watch.kind == RoutineWatchKind::Command
        && !watch
            .command
            .as_deref()
            .is_some_and(|command| (1..=2000).contains(&trimmed_len(command)))
    {
        return err("Add a command to run");
    }
    if (watch.kind == RoutineWatchKind::Files || watch.kind == RoutineWatchKind::Restock)
        && watch.track.is_some()
    {
        return err("Tracked fields apply to a command, tool, or HTTP endpoint");
    }
    if watch.kind == RoutineWatchKind::Tool
        && !watch
            .tool
            .as_deref()
            .is_some_and(|tool| (1..=200).contains(&trimmed_len(tool)))
    {
        return err("Pick a tool to check");
    }
    if watch.kind != RoutineWatchKind::Restock && watch.variant.is_some() {
        return err("A variant applies to a product restock");
    }
    if (watch.kind == RoutineWatchKind::Http || watch.kind == RoutineWatchKind::Restock)
        && !is_routine_watch_https_url(watch.url.as_deref().unwrap_or(""))
    {
        return err("Enter an HTTPS URL");
    }
    // Field bounds the zod schema carries beside the superRefine.
    if !(ROUTINE_WATCH_MIN_MINUTES..=1440).contains(&watch.every_minutes) {
        return Err("everyMinutes out of range".to_owned());
    }
    if let Some(paths) = &watch.paths
        && (paths.len() > 20
            || paths
                .iter()
                .any(|path| !(1..=500).contains(&utf16_len(path.trim()))))
    {
        return Err("paths too large".to_owned());
    }
    if let Some(command) = &watch.command
        && !(1..=2000).contains(&trimmed_len(command))
    {
        return Err("command too large".to_owned());
    }
    if let Some(tool) = &watch.tool
        && !(1..=200).contains(&trimmed_len(tool))
    {
        return Err("tool too large".to_owned());
    }
    if let Some(url) = &watch.url
        && !(1..=2000).contains(&trimmed_len(url))
    {
        return Err("url too large".to_owned());
    }
    if let Some(track) = &watch.track
        && (track.is_empty()
            || track.len() > 5
            || track
                .iter()
                .any(|field| !(1..=100).contains(&utf16_len(field.trim()))))
    {
        return Err("track too large".to_owned());
    }
    if let Some(variant) = &watch.variant
        && !(1..=RESTOCK_VARIANT_MAX).contains(&trimmed_len(variant))
    {
        return Err("variant too large".to_owned());
    }
    if let Some(event) = &watch.mcp_event
        && (!(1..=256).contains(&utf16_len(&event.name)) || !mcp_arguments_valid(&event.arguments))
    {
        return Err("MCP event arguments are too large.".to_owned());
    }
    Ok(())
}

/// TS `parseRoutineWatch`: `None` for null or anything the schema
/// rejects, rather than throwing.
pub fn parse_routine_watch(value: &Value) -> Option<RoutineWatch> {
    if value.is_null() {
        return None;
    }
    let mut watch: RoutineWatch = serde_json::from_value(value.clone()).ok()?;
    trim_watch(&mut watch);
    validate_watch(&watch).ok()?;
    Some(watch)
}

fn restock_within_bounds(state: &RoutineWatchState) -> bool {
    let Some(restock) = &state.restock else {
        return true;
    };
    restock
        .unknown_checks
        .is_none_or(|checks| (0..=100).contains(&checks))
        && restock
            .product_name
            .as_deref()
            .is_none_or(|name| utf16_len(name) <= 200)
        && restock
            .variant
            .as_deref()
            .is_none_or(|variant| utf16_len(variant) <= RESTOCK_VARIANT_MAX)
        && restock
            .price
            .as_deref()
            .is_none_or(|price| utf16_len(price) <= 80)
        && restock
            .seller
            .as_deref()
            .is_none_or(|seller| utf16_len(seller) <= 120)
}

/// TS `parseRoutineWatchState`: `None` for null or unreadable.
pub fn parse_routine_watch_state(value: &Value) -> Option<RoutineWatchState> {
    if value.is_null() {
        return None;
    }
    let state: RoutineWatchState = serde_json::from_value(value.clone()).ok()?;
    restock_within_bounds(&state).then_some(state)
}

/// The stored state cannot be read (TS's rejecting reader throws
/// `JsonColumnMismatch`); the tick distinguishes it from absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CorruptWatchState;

/// The stored state, MCP cursor included. `Err` is the corrupt
/// column above: the tick distinguishes it from absent (MEM-20 T8).
pub fn parse_stored_watch_state(
    value: &Value,
) -> Result<Option<StoredRoutineWatchState>, CorruptWatchState> {
    if value.is_null() {
        return Ok(None);
    }
    let state: StoredRoutineWatchState =
        serde_json::from_value(value.clone()).map_err(|_| CorruptWatchState)?;
    if !restock_within_bounds(&state.base) {
        return Err(CorruptWatchState);
    }
    if let Some(mcp) = &state.mcp
        && (mcp.cursor.as_deref().is_some_and(|cursor| utf16_len(cursor) > 8192)
            || mcp.seen.len() > 256)
    {
        return Err(CorruptWatchState);
    }
    Ok(Some(state))
}
