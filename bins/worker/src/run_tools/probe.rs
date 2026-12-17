//! Probe tools for the framework tests (TOOL-1 step 7):
//! one read-only and one effect tool whose calls are counted
//! in a process-wide log the tests read. Not registered by
//! `register_areas`; tests register them explicitly.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::context::ToolDeps;
use super::registry::ToolRegistrar;
use super::reply::ToolReply;

/// How many times the effect probe ran.
pub static EFFECT_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Call log of (tool, args) the probes received.
pub static PROBE_LOG: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());

pub fn reset() {
    EFFECT_CALLS.store(0, Ordering::SeqCst);
    if let Ok(mut log) = PROBE_LOG.lock() {
        log.clear();
    }
}

pub fn log() -> Vec<(String, Value)> {
    PROBE_LOG.lock().map(|log| log.clone()).unwrap_or_default()
}

fn record(name: &str, args: &Value) {
    if let Ok(mut log) = PROBE_LOG.lock() {
        log.push((name.to_owned(), args.clone()));
    }
}

/// Register the two probe tools.
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = super::registry::ToolSpec::read_only(
            "probe_read",
            "Probe read-only tool for framework tests.",
            Arc::new(|_ctx, call| {
                Box::pin(async move {
                    record(&call.name, &call.args);
                    Ok(ToolReply::new(json!({"echo": call.args})))
                })
            }),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "additionalProperties": false,
        });
        spec
    });
    registrar.tool({
        let mut spec = super::registry::ToolSpec::effect(
            "probe_effect",
            "Probe effect tool for framework tests.",
            Arc::new(|_ctx, call| {
                Box::pin(async move {
                    record(&call.name, &call.args);
                    let count = EFFECT_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(ToolReply::new(json!({"count": count})))
                })
            }),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "additionalProperties": false,
        });
        spec
    });
}
