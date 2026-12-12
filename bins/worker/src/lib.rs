//! Library surface of the `rakazo-worker` binary crate.
//!
//! The binary (`main.rs`) declares the same modules privately; this
//! facade re-compiles them as the library so integration tests under
//! `tests/` can drive the real dispatch path (queue, registry, run
//! store, runtime selection) from outside the binary, and so library
//! consumers never depend on binary-only entry points. `main.rs`
//! remains the source of truth for boot wiring.

#![allow(dead_code)]

pub mod cleanup;
pub mod config;
pub mod dispatch;
pub mod drain;
pub mod health;
pub mod queue;
pub mod routines;
pub mod run_store;
pub mod runtime;
pub mod telemetry;
