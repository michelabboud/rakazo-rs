//! Writing into a conversation from a run (TOOL-2): the
//! one way tools append events, add bot messages and
//! replace blocks. Writers land with the next slice; the
//! pure split/redact/sanitize helpers are here first.

pub mod blocks;
pub mod sanitize;
