//! TS source: ~/projects/rakazo/packages/adapters/src/index.ts
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/index.ts
//!
//! Adapter-kit core contracts (agent runtime, sandbox provider, registry) and
//! their emulator twins: `ScriptedAgentRuntime` (`AGENT_RUNTIME=scripted`) and
//! `FakeSandboxProvider` (`SANDBOX_PROVIDER=fake`). Live providers land per
//! provider kind in later waves; no network is touched here.

pub mod agent_runtime;
pub mod computers;
pub mod fake_sandbox;
pub mod registry;
pub mod scripted_runtime;
pub mod types;

pub use agent_runtime::*;
pub use computers::*;
pub use fake_sandbox::{FakeBox, FakeSandboxProvider, StoredFile};
pub use registry::{AdapterRegistry, RegistryError, slots};
pub use scripted_runtime::ScriptedAgentRuntime;
pub use types::{
    AbortController, AbortSignal, AdapterContext, AdapterDescriptor, ConnectedConnector,
    PartialAdapterContext, create_adapter_context,
};

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/adapters/src/index.ts";

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[test]
    fn ts_source_recorded() {
        assert!(!TS_SOURCE.is_empty());
    }

    #[tokio::test]
    async fn emulator_mode_scripted_run_and_fake_sandbox() {
        // Emulator-only path: scripted runtime + fake sandbox, zero network.
        let registry = AdapterRegistry::new();
        registry.register(slots::RUNTIME, ScriptedAgentRuntime::new());
        registry.register(slots::SANDBOX, FakeSandboxProvider::new());

        let runtime = registry
            .get_typed::<ScriptedAgentRuntime>(slots::RUNTIME)
            .unwrap();
        let sandbox = registry
            .get_typed::<FakeSandboxProvider>(slots::SANDBOX)
            .unwrap();

        let computer = sandbox
            .provision(
                ProvisionRequest {
                    bot_id: "bot-9".to_string(),
                    home_path: "/home/rakazo".to_string(),
                    ..ProvisionRequest::default()
                },
                &AdapterContext::new("op-9", "space-9", "user-9"),
            )
            .await
            .unwrap();
        assert_eq!(computer.kind, "fake");

        let request = AgentRunRequest {
            run_id: "run-9".to_string(),
            bot_id: "bot-9".to_string(),
            thread_id: "thread-9".to_string(),
            prompt: "can you check my gmail inbox?".to_string(),
            ..AgentRunRequest::default()
        };
        let events: Vec<_> = runtime.run(request, None).collect().await;
        let done = events.last().expect("done event");
        assert!(matches!(done, Ok(AgentRuntimeEvent::Done { .. })));
    }
}
