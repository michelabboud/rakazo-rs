//! TS source: ~/projects/rakazo/apps/worker/src/index.ts
//! (`process.env.AGENT_RUNTIME === "scripted" ? new ScriptedAgentRuntime()
//! : new PiAgentRuntime(...)`)
//! TS source: ~/projects/rakazo/packages/adapters/src/runtime/pi/pi-runtime-models.ts
//! (`resolveRuntimeModel` key/base-url rules, via crates/adapters
//! `PiRuntimeConfig::resolve`)
//!
//! Agent-runtime selection for the worker (review H5). Only
//! `AGENT_RUNTIME=scripted` selects [`ScriptedAgentRuntime`]; unset or
//! `pi` selects [`PiAgentRuntime`] unconditionally, exactly as TS does.
//! There is no boot probe and no scripted substitution: a missing
//! deployment-level key must not disable valid bot-specific models —
//! per-run model resolution happens inside `PiAgentRuntime`, where a
//! missing provider fails that run with a typed, sanitized error.
//! Unknown `AGENT_RUNTIME` values are a startup refusal.

use rakazo_adapters::types::BoxFuture;
use rakazo_adapters::{AdapterDescriptor, PartialAdapterContext};
use rakazo_adapters::{AgentEventStream, AgentRunRequest, AgentRuntimeCapabilities};
use rakazo_adapters::{AgentRuntime, PiAgentRuntime, ScriptedAgentRuntime};

/// The runtime the dispatch loop drives: one enum over the two
/// adapter runtimes, delegating the [`AgentRuntime`] surface. Cloning
/// is cheap (both inner runtimes share their running-run maps).
#[derive(Clone)]
pub enum WorkerRuntime {
    Scripted(ScriptedAgentRuntime),
    Pi(PiAgentRuntime),
}

impl WorkerRuntime {
    pub fn scripted() -> Self {
        Self::Scripted(ScriptedAgentRuntime::new())
    }

    pub fn pi() -> Self {
        Self::Pi(PiAgentRuntime::new())
    }

    /// TS `describe().id` of the selected runtime (`scripted` / `pi`).
    pub fn kind_id(&self) -> &'static str {
        match self {
            Self::Scripted(_) => "scripted",
            Self::Pi(_) => "pi",
        }
    }

    pub fn is_scripted(&self) -> bool {
        matches!(self, Self::Scripted(_))
    }
}

impl AgentRuntime for WorkerRuntime {
    fn describe(&self) -> AdapterDescriptor<AgentRuntimeCapabilities> {
        match self {
            Self::Scripted(runtime) => runtime.describe(),
            Self::Pi(runtime) => runtime.describe(),
        }
    }

    fn run<'a>(
        &'a self,
        request: AgentRunRequest,
        context: Option<PartialAdapterContext>,
    ) -> AgentEventStream<'a> {
        match self {
            Self::Scripted(runtime) => runtime.run(request, context),
            Self::Pi(runtime) => runtime.run(request, context),
        }
    }

    fn abort<'a>(&'a self, run_id: &'a str) -> BoxFuture<'a, ()> {
        match self {
            Self::Scripted(runtime) => runtime.abort(run_id),
            Self::Pi(runtime) => runtime.abort(run_id),
        }
    }
}

/// Select the worker runtime from an env getter (the TS rule above).
/// `Err` is a startup refusal for unknown `AGENT_RUNTIME` values.
/// `get` returns `Some(value)` for set variables; tests pass a map.
pub fn select_worker_runtime(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<WorkerRuntime, String> {
    match get("AGENT_RUNTIME").as_deref() {
        Some("scripted") => Ok(WorkerRuntime::scripted()),
        Some("pi") | None => Ok(WorkerRuntime::pi()),
        Some(other) => Err(format!(
            "Unknown AGENT_RUNTIME={other:?}; expected \"scripted\" or \"pi\" (unset selects Pi)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| m.get(k).cloned()
    }

    #[test]
    fn scripted_value_selects_scripted_even_with_key() {
        let runtime = select_worker_runtime(&env(&[
            ("AGENT_RUNTIME", "scripted"),
            ("OPENROUTER_API_KEY", "sk-test"),
        ]))
        .unwrap();
        assert!(runtime.is_scripted());
    }

    #[test]
    fn pi_and_unset_select_pi_even_without_any_model_key() {
        // Review H5: no boot probe, no scripted substitution. A missing
        // deployment-level key must not disable bot-specific models;
        // per-run resolution fails only the affected run.
        for pairs in [vec![("AGENT_RUNTIME", "pi")], vec![]] {
            let runtime = select_worker_runtime(&env(&pairs)).unwrap();
            assert_eq!(runtime.kind_id(), "pi", "{pairs:?}");
        }
        let runtime = select_worker_runtime(&env(&[
            ("AGENT_RUNTIME", "pi"),
            ("MODEL_PROVIDER", "anthropic"),
        ]))
        .unwrap();
        assert_eq!(runtime.kind_id(), "pi");
    }

    #[test]
    fn unknown_agent_runtime_is_a_startup_refusal() {
        for value in ["anything-else", "Pi", "SCRIPTED", "", "mock"] {
            match select_worker_runtime(&env(&[("AGENT_RUNTIME", value)])) {
                Err(err) => {
                    assert!(err.contains("Unknown AGENT_RUNTIME"), "{value}: {err}")
                }
                Ok(runtime) => panic!("{value:?} must refuse, selected {}", runtime.kind_id()),
            }
        }
    }
}
