//! TS source: ~/projects/rakazo/packages/adapter-kit/src/registry.ts
//!
//! Rust twin of `AdapterRegistry` plus the 18 registry slots. TS `get<T>` is an
//! unchecked cast; here [`AdapterRegistry::get`] returns the untyped adapter and
//! [`AdapterRegistry::get_typed`] downcasts, failing on a type mismatch.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The 18 adapter slots (TS `slots` in registry.ts).
pub mod slots {
    pub const RUNTIME: &str = "runtime";
    pub const SANDBOX: &str = "sandbox";
    pub const MEMORY: &str = "memory";
    pub const HOME: &str = "home";
    pub const ARTIFACTS: &str = "artifacts";
    pub const SECRETS: &str = "secrets";
    pub const JOBS: &str = "jobs";
    pub const REALTIME: &str = "realtime";
    pub const NOTIFICATIONS: &str = "notifications";
    pub const MODELS: &str = "models";
    pub const CONNECTOR: &str = "connector";
    pub const AUTH: &str = "connection-auth";
    pub const RUNNER: &str = "runner";
    pub const VOICE: &str = "voice";
    pub const WEB: &str = "web";
    pub const BROWSER: &str = "browser";
    pub const CLOUD_AGENT: &str = "cloud-agent";
    pub const AUTO_REVIEW: &str = "auto-review";

    /// Every slot, in TS declaration order.
    pub const ALL: [&str; 18] = [
        RUNTIME,
        SANDBOX,
        MEMORY,
        HOME,
        ARTIFACTS,
        SECRETS,
        JOBS,
        REALTIME,
        NOTIFICATIONS,
        MODELS,
        CONNECTOR,
        AUTH,
        RUNNER,
        VOICE,
        WEB,
        BROWSER,
        CLOUD_AGENT,
        AUTO_REVIEW,
    ];
}

/// Registry lookup failures. `Missing` keeps the TS error wording
/// (`No adapter registered for <slot>`).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    #[error("No adapter registered for {0}")]
    Missing(String),
    #[error("Adapter registered for {slot} has an unexpected type")]
    TypeMismatch { slot: String },
}

/// TS `AdapterRegistry`: a slot -> adapter map. Adapters are stored type-erased;
/// register the concrete type you later fetch with `get_typed`.
#[derive(Default)]
pub struct AdapterRegistry {
    adapters: Mutex<HashMap<String, Arc<dyn Any + Send + Sync>>>,
}

impl AdapterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers (or replaces) the adapter for `slot`. TS `register<T>`.
    pub fn register<T: Any + Send + Sync>(&self, slot: &str, adapter: T) {
        self.adapters
            .lock()
            .expect("registry lock poisoned")
            .insert(slot.to_string(), Arc::new(adapter));
    }

    /// TS `get<T>`: throws when nothing is registered for the slot.
    pub fn get(&self, slot: &str) -> Result<Arc<dyn Any + Send + Sync>, RegistryError> {
        self.try_get(slot)
            .ok_or_else(|| RegistryError::Missing(slot.to_string()))
    }

    /// Typed retrieval: `Missing` when unregistered, `TypeMismatch` when the
    /// slot holds a different concrete type than `T`.
    pub fn get_typed<T: Any + Send + Sync>(&self, slot: &str) -> Result<Arc<T>, RegistryError> {
        let adapter = self.get(slot)?;
        adapter
            .downcast::<T>()
            .map_err(|_| RegistryError::TypeMismatch {
                slot: slot.to_string(),
            })
    }

    /// TS `tryGet<T>`: the adapter for `slot`, or `None`.
    pub fn try_get(&self, slot: &str) -> Option<Arc<dyn Any + Send + Sync>> {
        self.adapters
            .lock()
            .expect("registry lock poisoned")
            .get(slot)
            .cloned()
    }

    pub fn contains(&self, slot: &str) -> bool {
        self.try_get(slot).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_and_retrieves_adapters() {
        let registry = AdapterRegistry::new();
        registry.register(slots::RUNTIME, "scripted");
        registry.register(slots::BROWSER, "fake");
        assert_eq!(
            registry
                .get_typed::<&str>(slots::RUNTIME)
                .unwrap()
                .to_string(),
            "scripted"
        );
        assert_eq!(
            registry
                .get_typed::<&str>(slots::BROWSER)
                .unwrap()
                .to_string(),
            "fake"
        );
    }

    #[test]
    fn missing_slot_errors_like_ts() {
        let registry = AdapterRegistry::new();
        let error = registry.get("nope").unwrap_err();
        assert!(error.to_string().to_lowercase().contains("no adapter"));
        assert_eq!(error, RegistryError::Missing("nope".to_string()));
        assert!(registry.try_get("nope").is_none());
    }

    #[test]
    fn eighteen_slots_match_ts_names() {
        assert_eq!(slots::ALL.len(), 18);
        assert_eq!(slots::AUTH, "connection-auth");
        assert_eq!(slots::CLOUD_AGENT, "cloud-agent");
        assert_eq!(slots::AUTO_REVIEW, "auto-review");
    }
}
