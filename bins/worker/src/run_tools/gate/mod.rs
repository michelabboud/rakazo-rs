//! The approval gate (TOOL-5): trust facts first
//! (`trust.rs`), then call facts, the decision, the
//! card, the pause, the answer branch, replay, and
//! expiry. TS: `runs/tools/run-tool-gate.ts`,
//! `runs/assembly/run-trust.ts`.

pub mod card;
pub mod decide;
pub mod draft;
pub mod facts;
pub mod trust;
