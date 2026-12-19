//! Choosing a provider by environment and reading every
//! provider's settings from it (TS `sandbox-provider-env.ts`).

use std::collections::HashMap;

use crate::computer_providers::{
    ComputerProviderError, SandboxProviderOptions, assign, computer_providers, descriptor,
    is_known_kind, is_unavailable, optional_trimmed, parse_binding,
};

/// Empty or remote provider without a key becomes none so services
/// can boot for signup. An unknown word stays as-is (the factory
/// refuses it by name).
pub fn resolve_sandbox_provider(source: &HashMap<String, String>) -> String {
    let configured = source.get("SANDBOX_PROVIDER");
    if configured.is_some_and(|value| value.trim().is_empty()) {
        return "none".to_owned();
    }
    let requested = configured
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .unwrap_or("docker");
    if !is_known_kind(requested) {
        return requested.to_owned();
    }
    let definition = descriptor(requested).expect("known kind has a descriptor");
    let missing = definition
        .env
        .iter()
        .any(|binding| binding.required && optional_trimmed(source.get(binding.name)).is_none());
    if missing || is_unavailable(requested, source) {
        "none".to_owned()
    } else {
        requested.to_owned()
    }
}

/// Every provider's settings read from the environment through its
/// descriptor bindings, plus the shared host computer settings.
pub fn sandbox_provider_options_from_env(
    source: &HashMap<String, String>,
) -> Result<SandboxProviderOptions, ComputerProviderError> {
    let mut options = SandboxProviderOptions {
        host_computer_url: source.get("SANDBOX_HOST_URL").cloned(),
        host_computer_token: source.get("SANDBOX_HOST_TOKEN").cloned(),
        ..SandboxProviderOptions::default()
    };
    for definition in computer_providers() {
        for binding in &definition.env {
            let parsed = parse_binding(binding, source)?;
            assign(&mut options, binding.option, parsed);
        }
    }
    Ok(options)
}
