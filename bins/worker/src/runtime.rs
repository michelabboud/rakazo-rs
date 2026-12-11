//! TS source: ~/projects/rakazo/apps/worker/src/index.ts
//! (`process.env.AGENT_RUNTIME === "scripted" ? new ScriptedAgentRuntime()
//! : new PiAgentRuntime(...)`)
//! TS source: ~/projects/rakazo/packages/adapters/src/runtime/pi/pi-runtime-models.ts
//! (`resolveRuntimeModel` key/base-url rules, via crates/adapters
//! `PiRuntimeConfig::resolve`)
//!
//! Agent-runtime selection for the worker. `AGENT_RUNTIME=scripted`
//! selects [`ScriptedAgentRuntime`]; anything else (the TS default,
//! including unset and `pi`) selects [`PiAgentRuntime`] — but only when
//! a model key resolves from the environment. When no key resolves, the
//! worker falls back to the scripted runtime WITH a warning naming the
//! failure, mirroring TS behavior-first posture: a Pi deployment with no
//! key would fail every run at resolve time anyway, so boot says so
//! loudly and runs scripted instead of dying on the first job. The boot
//! probe resolves a deployment-level model (provider/model id from
//! `MODEL_PROVIDER`/`MODEL_ID`, defaulting to OpenRouter) through the
//! same [`PiRuntimeConfig::resolve`] the runtime uses per run; per-run
//! models still resolve inside `PiAgentRuntime` itself.

use std::collections::HashMap;

use rakazo_adapters::types::BoxFuture;
use rakazo_adapters::{AdapterDescriptor, PartialAdapterContext};
use rakazo_adapters::{AgentEventStream, AgentRunRequest, AgentRuntimeCapabilities};
use rakazo_adapters::{
    AgentRunModel, AgentRuntime, PiAgentRuntime, PiRuntimeConfig, ScriptedAgentRuntime,
};

/// Env vars consulted for provider keys at boot (the names
/// `PiRuntimeConfig::resolve` reads for its named providers, plus the
/// local-models pair). Kept explicit so the probe never snapshots the
/// whole process environment into a long-lived runtime.
const PROBE_ENV_KEYS: [&str; 8] = [
    "OPENROUTER_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENAI_API_KEY",
    "RAKAZO_LOCAL_MODELS_API_KEY",
    "RAKAZO_LOCAL_MODELS_URL",
    "MODEL_PROVIDER",
    "MODEL_ID",
];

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

/// Outcome of boot-time selection: the runtime plus an optional
/// warning the caller must log (fallback is never silent).
pub struct RuntimeSelection {
    pub runtime: WorkerRuntime,
    pub warning: Option<String>,
}

/// Select the worker runtime from an env getter (the TS rule above).
/// `get` returns `Some(value)` for set variables; tests pass a map.
pub fn select_worker_runtime(get: &dyn Fn(&str) -> Option<String>) -> RuntimeSelection {
    let requested = get("AGENT_RUNTIME");
    if requested.as_deref() == Some("scripted") {
        return RuntimeSelection {
            runtime: WorkerRuntime::scripted(),
            warning: None,
        };
    }

    // Pi path (TS default): probe key resolution exactly as a run
    // would, through `PiRuntimeConfig::resolve`.
    let mut env: HashMap<String, String> = HashMap::new();
    for key in PROBE_ENV_KEYS {
        if let Some(value) = get(key) {
            env.insert(key.to_string(), value);
        }
    }
    let probe = AgentRunModel {
        provider: env
            .get("MODEL_PROVIDER")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "openrouter".to_string()),
        id: env
            .get("MODEL_ID")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "openrouter/auto".to_string()),
        ..AgentRunModel::default()
    };
    match PiRuntimeConfig::resolve(&probe, &env) {
        Ok(_) => RuntimeSelection {
            runtime: WorkerRuntime::pi(),
            warning: None,
        },
        Err(error) => {
            let asked = requested.as_deref().unwrap_or("<unset>");
            RuntimeSelection {
                runtime: WorkerRuntime::scripted(),
                warning: Some(format!(
                    "AGENT_RUNTIME={asked} selects PiAgentRuntime but no model key \
                     resolved ({error}); falling back to ScriptedAgentRuntime \
                     (TS apps/worker/src/index.ts selects Pi unconditionally; \
                     a keyless Pi deployment would fail every run)"
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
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
        let sel = select_worker_runtime(&env(&[
            ("AGENT_RUNTIME", "scripted"),
            ("OPENROUTER_API_KEY", "sk-test"),
        ]));
        assert!(sel.runtime.is_scripted());
        assert!(sel.warning.is_none());
    }

    #[test]
    fn pi_without_model_key_falls_back_to_scripted_with_warning() {
        // The pi-config fallback: `AGENT_RUNTIME=pi` (and the unset
        // default) with no key env must not select Pi, and must say so.
        for pairs in [
            vec![("AGENT_RUNTIME", "pi")],
            vec![],
            vec![("AGENT_RUNTIME", "anything-else")],
        ] {
            let sel = select_worker_runtime(&env(&pairs));
            assert!(sel.runtime.is_scripted(), "{pairs:?}");
            let warning = sel.warning.expect("fallback is loud, never silent");
            assert!(warning.contains("falling back"), "{warning}");
            assert!(warning.contains("OPENROUTER_API_KEY"), "{warning}");
        }
    }

    #[test]
    fn pi_with_model_key_selects_pi_without_warning() {
        let sel = select_worker_runtime(&env(&[
            ("AGENT_RUNTIME", "pi"),
            ("OPENROUTER_API_KEY", "sk-test"),
        ]));
        assert_eq!(sel.runtime.kind_id(), "pi");
        assert!(sel.warning.is_none());

        // Unset AGENT_RUNTIME is the TS Pi default as well.
        let sel = select_worker_runtime(&env(&[("OPENROUTER_API_KEY", "sk-test")]));
        assert_eq!(sel.runtime.kind_id(), "pi");
    }

    #[test]
    fn pi_with_named_provider_key_selects_pi() {
        let sel = select_worker_runtime(&env(&[
            ("AGENT_RUNTIME", "pi"),
            ("MODEL_PROVIDER", "anthropic"),
            ("ANTHROPIC_API_KEY", "sk-ant-test"),
        ]));
        assert_eq!(sel.runtime.kind_id(), "pi", "{:?}", sel.warning);
    }
}
