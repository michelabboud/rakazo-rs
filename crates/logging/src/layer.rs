//! Port of the redaction wiring in
//! `~/projects/rakazo/packages/logging/src/redaction.ts` (applied to every
//! emitted event, as `redactBindings` is applied by the TS logger).
//!
//! [`RedactionLayer`] is a `tracing-subscriber` layer that collects each
//! event's fields, redacts string values with
//! [`redact_sensitive_text`](crate::redact_sensitive_text), replaces values
//! of sensitive keys with `[Redacted]` (numeric token-budget counters keep
//! their value, mirroring TS), and writes one JSON line per event.
//!
//! Format note: the line shape is this layer's own
//! (`level`, `target`, then flattened fields). Span fields are not merged
//! in; full `fmt` layer parity is a later wave.

use std::sync::Arc;

use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::__tracing_subscriber_SubscriberExt as _;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::redaction::{REDACTED, key_is_sensitive, redact_sensitive_text};

#[derive(Debug, Clone)]
enum FieldValue {
    Str(String),
    I64(i64),
    U64(u64),
    F64(f64),
    Bool(bool),
    Debug(String),
}

struct Collector(Vec<(String, FieldValue)>);

impl tracing::field::Visit for Collector {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push((
            field.name().to_string(),
            FieldValue::Debug(format!("{value:?}")),
        ));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0
            .push((field.name().to_string(), FieldValue::Str(value.to_string())));
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.0
            .push((field.name().to_string(), FieldValue::I64(value)));
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.0
            .push((field.name().to_string(), FieldValue::U64(value)));
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.0
            .push((field.name().to_string(), FieldValue::F64(value)));
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.0
            .push((field.name().to_string(), FieldValue::Bool(value)));
    }
}

fn budget_number_kept(name: &str, value: &FieldValue) -> bool {
    if !crate::redaction::is_token_budget_key(name) {
        return false;
    }
    let safe =
        |v: f64| v.is_finite() && v.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&v);
    match value {
        FieldValue::U64(u) => *u < (1u64 << 53),
        FieldValue::I64(i) => *i >= 0 && *i < (1i64 << 53),
        FieldValue::F64(f) => safe(*f),
        _ => false,
    }
}

fn field_to_json_value(value: &FieldValue) -> serde_json::Value {
    match value {
        FieldValue::Str(s) | FieldValue::Debug(s) => {
            serde_json::Value::String(redact_sensitive_text(s))
        }
        FieldValue::I64(i) => serde_json::Value::Number((*i).into()),
        FieldValue::U64(u) => serde_json::Value::Number((*u).into()),
        FieldValue::F64(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        FieldValue::Bool(b) => serde_json::Value::Bool(*b),
    }
}

fn field_to_json(name: &str, value: &FieldValue) -> serde_json::Value {
    // The event message is free text, not a binding: TS runs it through
    // `redactSensitiveText` rather than the structured-key rule.
    if name == "message" {
        return match value {
            FieldValue::Str(s) | FieldValue::Debug(s) => {
                serde_json::Value::String(redact_sensitive_text(s))
            }
            other => field_to_json_value(other),
        };
    }
    if key_is_sensitive(name) && !budget_number_kept(name, value) {
        return serde_json::Value::String(REDACTED.to_string());
    }
    field_to_json_value(value)
}

/// A tracing layer that redacts every event before writing it as one JSON
/// line through the configured sink. The default sink prints to stdout.
#[derive(Clone)]
pub struct RedactionLayer {
    sink: Arc<dyn Fn(&str) + Send + Sync>,
}

impl RedactionLayer {
    pub fn new() -> Self {
        Self {
            sink: Arc::new(|line| println!("{line}")),
        }
    }

    /// Write each redacted JSON line to `sink` instead of stdout.
    pub fn with_sink<F>(sink: F) -> Self
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        Self {
            sink: Arc::new(sink),
        }
    }
}

impl Default for RedactionLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> Layer<S> for RedactionLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut collector = Collector(Vec::new());
        event.record(&mut collector);
        let meta = event.metadata();
        let mut obj = serde_json::Map::new();
        obj.insert(
            "level".to_string(),
            serde_json::Value::String(meta.level().to_string()),
        );
        obj.insert(
            "target".to_string(),
            serde_json::Value::String(meta.target().to_string()),
        );
        for (name, value) in &collector.0 {
            obj.insert(name.clone(), field_to_json(name, value));
        }
        if let Ok(line) = serde_json::to_string(&serde_json::Value::Object(obj)) {
            (self.sink)(&line);
        }
    }
}

/// The default stdout redaction layer.
pub fn redaction_layer() -> RedactionLayer {
    RedactionLayer::new()
}

/// Install the redaction layer as the global subscriber (best effort:
/// a previously installed subscriber is left in place).
pub fn init_redaction() {
    let _ = tracing_subscriber::registry()
        .with(RedactionLayer::new())
        .try_init();
}
