//! TS source: ~/projects/rakazo/packages/logging/src/redaction.ts
//! (redaction port only in this wave; sinks/PM/Wave-1 skeleton pending
//! for the rest of `packages/logging`).
//!
//! Structured logging redaction as a plain function pair
//! ([`redact_sensitive_text`], [`redact_bindings`]) plus a
//! `tracing-subscriber` layer ([`RedactionLayer`]) that applies the same
//! rules to every emitted event.

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/logging/src/redaction.ts";

mod layer;
mod redaction;
pub mod sinks;
pub mod monitoring_event;

pub use layer::{RedactionLayer, init_redaction, redaction_layer};
pub use redaction::{
    CIRCULAR, REDACTED, USER, key_is_sensitive, redact_bindings, redact_sensitive_text,
    redact_value,
};

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::prelude::__tracing_subscriber_SubscriberExt as _;

    #[test]
    fn ts_source_recorded() {
        assert_eq!(super::TS_SOURCE, "packages/logging/src/redaction.ts");
    }

    #[test]
    fn layer_redacts_event_fields_and_message() {
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&lines);
        let layer = super::RedactionLayer::with_sink(move |line: &str| {
            captured.lock().unwrap().push(line.to_string());
        });
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                target: "rakazo.logging.test",
                token = "hunter2secret",
                requested_max_tokens = 2048u64,
                note = "Bearer supersecret person@example.com",
                "request failed with token=abc123"
            );
        });
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        assert!(line.contains("\"token\":\"[Redacted]\""), "{line}");
        assert!(line.contains("\"requested_max_tokens\":2048"), "{line}");
        assert!(!line.contains("hunter2secret"), "{line}");
        assert!(!line.contains("supersecret"), "{line}");
        assert!(!line.contains("person@example.com"), "{line}");
        assert!(!line.contains("abc123"), "{line}");
        assert!(line.contains("token=[Redacted]"), "{line}");
        assert!(line.contains("\"level\":\"INFO\""), "{line}");
    }

    #[test]
    fn default_layer_constructor_builds() {
        let _layer = super::redaction_layer();
        let _layer = super::RedactionLayer::default();
    }
}
