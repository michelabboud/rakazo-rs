//! Routine change watches: the stored settings (schema), the
//! pure comparison of two readings (reading), the run notes
//! (notes), and the MCP event outcome (mcp). TS sources in each
//! module. Kinds that read computers and connected tools live in
//! the worker (`bins/worker/src/watches/`); this module is the
//! shared core both servers' stored state must agree with.

pub mod mcp;
pub mod notes;
pub mod paths;
pub mod reading;
pub mod schema;

pub use mcp::{McpBatch, McpPoll, McpPollEvent, mcp_watch_outcome};
pub use paths::{
    WATCH_PATH_REFUSAL, WatchComputerMode, parse_watch_computer_mode, resolve_watch_path,
    watch_folder, watch_paths_refusal,
};
pub use notes::{
    ROUTINE_APP_DATA_NOTE, ROUTINE_MCP_EVENT_NOTE_START, ROUTINE_RESTOCK_NOTE_START,
    ROUTINE_WATCH_NOTE_START, describe_routine_watch, routine_mcp_event_note, routine_restock_note,
    routine_task_instructions, routine_watch_note,
};
pub use reading::{
    MAX_TRACKED_ENTRIES, NO_MATCHING_ITEM, Reading, TrackedRecord, compare_reading,
    describe_entry_changes, js_number_string, read_items, read_json_items, sha256,
    stable_stringify, tool_result_text, utf16_cmp, utf16_slice,
};
pub use schema::{
    CorruptWatchState, ROUTINE_WATCH_DEFAULT_MINUTES, ROUTINE_WATCH_MIN_MINUTES,
    is_routine_watch_https_url, parse_routine_watch, parse_routine_watch_state,
    parse_stored_watch_state, validate_watch,
};
