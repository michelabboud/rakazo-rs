//! TS source: `packages/adapters/src/routines/routine-mcp-watch.ts`
//! (the outcome computation; polling an MCP server is MEM-28's
//! client behind the worker's port). The cursor and recent event
//! IDs commit with the run, so replay after an interrupted check
//! is safe.

use serde_json::Value;
use sha2::{Digest, Sha256};

use rakazo_contracts::routines::{
    RoutineEventFilter, RoutineWatchOutcome, RoutineWatchState, StoredRoutineWatchState,
};

use crate::routine_events::{event_passes_filter, json_event_field};

/// What a check records when events came but none the condition asks for.
pub const NO_MATCHING_EVENT: &str = "No new event matched the condition.";

/// One event an MCP poll returned.
#[derive(Clone, Debug)]
pub struct McpPollEvent {
    pub event_id: String,
    pub data: String,
    pub timestamp: String,
}

/// One poll of an MCP event server.
#[derive(Clone, Debug)]
pub struct McpPoll {
    pub revision: i64,
    pub cursor: Option<String>,
    pub truncated: bool,
    pub next_poll_ms: u64,
    pub events: Vec<McpPollEvent>,
}

/// The events a changed outcome carries into the run's note.
#[derive(Clone, Debug)]
pub struct McpBatch {
    pub events: Vec<McpPollEvent>,
    pub gap: bool,
}

/// An event's payload as a condition reads it: its fields when it
/// is a JSON object (TS `mcpRoutineEvent`).
fn mcp_routine_event_passes(filter: &RoutineEventFilter, data: &str) -> bool {
    match serde_json::from_str::<Value>(data) {
        Ok(value) => event_passes_filter(Some(filter), data, &|name| {
            json_event_field(&value, name)
        }),
        Err(_) => event_passes_filter(Some(filter), data, &|_| None),
    }
}

/// SHA-256 as base64url without padding (TS `digest("base64url")`).
fn event_id_hash(event_id: &str) -> String {
    let digest = Sha256::digest(event_id.as_bytes());
    base64url_no_pad(&digest)
}

fn base64url_no_pad(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let mut value = 0u32;
        for &byte in chunk {
            value = (value << 8) | u32::from(byte);
        }
        value <<= 8 * (3 - chunk.len());
        let groups = match chunk.len() {
            3 => 4,
            2 => 3,
            _ => 2,
        };
        for index in 0..groups {
            let shift = 18 - 6 * index;
            out.push(ALPHABET[((value >> shift) & 0x3f) as usize] as char);
        }
    }
    out
}

/// What a check records for one poll (TS `mcpWatchOutcome`): seen
/// ids from the same server revision are dropped, a gap (truncation
/// or a revision change) starts a run only without a condition.
pub fn mcp_watch_outcome(
    poll: McpPoll,
    previous: Option<&StoredRoutineWatchState>,
    now_iso: &str,
    filter: Option<&RoutineEventFilter>,
) -> (bool, StoredRoutineWatchState, McpBatch, u64) {
    let same_revision = previous
        .and_then(|state| state.mcp.as_ref())
        .is_some_and(|mcp| mcp.revision == poll.revision);
    let mut seen: Vec<String> = if same_revision {
        previous
            .and_then(|state| state.mcp.as_ref())
            .map(|mcp| mcp.seen.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut events: Vec<McpPollEvent> = Vec::new();
    let mut skipped = 0usize;
    for event in &poll.events {
        let id = event_id_hash(&event.event_id);
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        if filter.is_none_or(|filter| mcp_routine_event_passes(filter, &event.data)) {
            events.push(event.clone());
        } else {
            skipped += 1;
        }
    }
    let gap = poll.truncated
        || previous
            .and_then(|state| state.mcp.as_ref())
            .is_some_and(|_| !same_revision);
    let changed = !events.is_empty() || (filter.is_none() && gap);
    let detail = if gap {
        Some("Some MCP events may have been missed.".to_owned())
    } else if skipped > 0 && !changed {
        Some(NO_MATCHING_EVENT.to_owned())
    } else {
        None
    };
    let outcome = if changed {
        RoutineWatchOutcome::Changed
    } else if same_revision || gap || skipped > 0 {
        RoutineWatchOutcome::Unchanged
    } else {
        RoutineWatchOutcome::Baseline
    };
    let recent: Vec<String> = seen
        .into_iter()
        .rev()
        .take(256)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let state = StoredRoutineWatchState {
        base: RoutineWatchState {
            checked_at: now_iso.to_owned(),
            outcome,
            retrying: None,
            fingerprint: None,
            entries: None,
            detail,
            restock: None,
        },
        mcp: Some(rakazo_contracts::routines::RoutineWatchMcpState {
            revision: poll.revision,
            cursor: poll.cursor.clone(),
            seen: recent,
        }),
    };
    let batch = McpBatch {
        events: events.clone(),
        gap,
    };
    (changed, state, batch, poll.next_poll_ms)
}
