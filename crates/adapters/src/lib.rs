//! TS source: ~/projects/rakazo/packages/adapters/src/index.ts
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/index.ts
//!
//! Adapter-kit core contracts (agent runtime, sandbox provider, registry) and
//! their emulator twins: `ScriptedAgentRuntime` (`AGENT_RUNTIME=scripted`) and
//! `FakeSandboxProvider` (`SANDBOX_PROVIDER=fake`). Live providers land per
//! provider kind in later waves; no network is touched here.

pub mod inbound_email;
pub mod agent_runtime;
pub mod apns_activity;
pub mod ai_recipient;
pub mod apps;
pub mod billing;
pub mod cloud_agents;
pub mod computer_providers;
pub mod computers;
pub mod connectors;
pub mod context;
pub mod email;
pub mod experiments;
pub mod expo_push;
pub mod fake_sandbox;
pub mod mailer;
pub mod media;
pub mod memory_providers;
pub mod messaging_receive;
pub mod messaging_format;
pub mod messaging_registry;
pub mod messaging_send;
pub mod messaging_settings;
pub mod messaging_rest;
pub mod messaging_twa;
pub mod models;
pub mod object_storage;
pub mod page_browser;
pub mod payment_wallet;
pub mod plan_limits;
pub mod page_browser_live;
pub mod paired_computer;
mod pi_history;
pub mod pi_loop;
pub mod pi_runtime;
pub mod pi_sse;
pub mod plugin_marketplace;
pub mod plugin_preview;
pub mod product_events;
pub mod provider_transport;
pub mod registry;
pub mod remote_disk;
pub mod safe_http;
pub mod sandbox;
pub mod scripted_runtime;
pub mod slack_install;
pub mod telephony;
pub mod telephony_core;
pub mod tools_executor;
pub mod types;
pub mod voice;
pub mod voice_providers;

pub use agent_runtime::*;
pub use computer_providers::{
    ComputerProviderDefinition, ComputerProviderError, CreatedProvider, DockerSupervisorHttp,
    EnvBinding, KNOWN_KINDS, NoneSandboxProvider, SandboxKindCapabilities, SandboxProviderOptions,
    SettingsBlock, SettingsField, SettingsFieldKind, SignInDefinition, computer_providers, create,
    create_from_env, descriptor, is_known_kind, is_unavailable, resolve_options, validate_settings,
};
pub use computers::*;
pub use connectors::{
    ComposioSettings, ConnectorCapabilities, ConnectorDescriptor, ConnectorRegistry,
    ConnectorRoute, DEFAULT_CONNECTOR_ID, DEFAULT_MCP_DISCOVERY_TIMEOUT_MS,
    DEFAULT_MCP_STDIO_IDLE_MS, DEFAULT_MCP_STDIO_INSTALL_TIMEOUT_MS,
    DEFAULT_MCP_STDIO_STARTUP_TIMEOUT_MS, DISCOVERY_BACKOFF_MAX_MS, DISCOVERY_BACKOFF_MS, EnvMap,
    FakeConnector, MAX_PAGES, MAX_PIPEDREAM_RESPONSE_BYTES, MAX_TOOLS, MCP_TIMEOUT_MS,
    MCP_TOOL_TIMEOUT_MS, McpLimits, McpSettings, McpStdioDescriptor, McpStdioPolicy,
    McpStdioTimings, PIPEDREAM_API_BASE, PIPEDREAM_MCP_ENDPOINT, PipedreamEnvironment,
    PipedreamSettings, RECONNECT_BACKOFF_MS, UNAVAILABLE_TOOL, build_find_tool_by_ids,
    build_find_tool_request, cap_tools, cap_tools_default, connector_actor_id, emulator_tools,
    is_allowed_stdio_command, is_npx_command, is_package_runner_command, mcp_stdio_available,
    mcp_stdio_refusal, mcp_tool_name, process_env as connectors_process_env, search_tools,
    unavailable_tool,
};
pub use context::{
    CacheWarmth, CompactedHistoryMessage, CompactedHistorySelection, ContextBudget,
    ContextBudgetOverflow, ContextMessage, ContextOverflowReason, ContextPolicySettings,
    ContextSelection, ContextSelectionError, ContextSelectionOptions, ContextStrategy,
    EarlierHistory, EstimationKind, ImageTokens, ModelImageLimitError, RecalledMemory,
    ShortenOptions, Size, StrategyResolution, VerbatimMcpServers, rebuild_pays_off, select_context,
    should_enqueue_compaction,
};
pub use fake_sandbox::{FakeBox, FakeSandboxProvider, StoredFile};
pub use mailer::{
    ConsoleEmailProvider, EmailError, EmailProvider, EmailProviderConfig, EmailProviderDescriptor,
    EmailResult, EmulatorEmail, Mailer, RESEND_API_URL, RESEND_DEFAULT_RETRY_DELAYS_MS,
    RESEND_DEFAULT_TIMEOUT_MS, RESEND_MAX_RESPONSE_BYTES, ResendEmailConfig, ResendEmailProvider,
    ResendErrorDetail, ResendHttpRequest, SMTP_CONNECTION_TIMEOUT_MS, SMTP_GREETING_TIMEOUT_MS,
    SMTP_SOCKET_TIMEOUT_MS, SharedMailer, SmtpEmailConfig, SmtpEmailProvider, SmtpSettings,
    TransactionalEmail, TransactionalEmailCapabilities, configured_bot_email_provider,
    configured_email_provider, email_emulator_from_env, generate_idempotency_key,
    is_localhost_or_loopback_ip, parse_retry_after, parse_retry_after_at, parse_smtp_settings,
    resend_error_detail, resend_http_request,
};
pub use memory_providers::{
    CreatedMemoryProvider, FakeSemanticMemoryProvider, HttpRequestShape, MemoryProviderDefinition,
    MemoryProviderDescriptorView, MemorySettings, MemorySettingsField, SemanticMemoryProvider,
    create_emulator_memory_provider, create_memory_provider, known_memory_provider,
    memory_provider_definitions, prepare_memory_connection,
};
pub use messaging_twa::{
    EmulatorTelegramSurface, EmulatorWhatsAppSurface, MessagingError, MessagingSurface,
    TelegramSurface, WhatsAppSurface,
};
pub use pi_runtime::{PiAgentRuntime, PiConfigError, PiFailure, PiRunErrorKind, PiRuntimeConfig};
pub use registry::{AdapterRegistry, RegistryError, slots};
pub use scripted_runtime::ScriptedAgentRuntime;
pub use tools_executor::{
    AdvanceOutcome, AllowAllGate, ApprovalDecision, ApprovalGate, CoreApprovalGate,
    LoopGuardStopKind, LoopGuardStreak, MAX_ACTIONS_PER_CALL, MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS,
    MAX_CONSECUTIVE_OVER_LIMIT_ACTION_CALLS, MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS, Segment, ToolCall,
    ToolDefinition, ToolHandler, ToolLoopState, ToolOutcome, ToolRegistry, ToolsExecutor,
    advance_over_limit_action_calls, advance_tool_call_loop_guard, computer_action_count,
    echo_handler, failing_handler, handler_fn, humanize_tool_name, is_failed_tool_result,
    is_loop_guard_stop_text, loop_guard_stop, loop_guard_stop_text, over_limit_stop_text,
    plan_segments, stable_json_value, tool_call_streak_length, tool_result_error,
    tool_result_fingerprint, track_tool_call_streak,
};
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
