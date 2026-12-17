//! Provider-usage span shaping for dispatch (extracted
//! from `dispatch.rs` for the file-size ratchet).

use rakazo_adapters::{AgentUsage, UsageOperationKind};

use crate::telemetry::{SPAN_NAME_PI_AI_REQUEST, SpanAttr, SpanRecord};

/// `pi.ai.request` span for one provider usage event (TS pi-usage.ts
/// allowlisted attributes; content attributes are never set here).
pub(super) fn usage_request_span(
    run_id: &str,
    provider: &str,
    model: &str,
    operation_kind: &Option<UsageOperationKind>,
    usage: &AgentUsage,
) -> SpanRecord {
    let mut attributes = vec![
        (
            "rakazo.run.id".to_string(),
            SpanAttr::Str(run_id.to_string()),
        ),
        (
            "pi.ai.provider".to_string(),
            SpanAttr::Str(provider.to_string()),
        ),
        ("pi.ai.model".to_string(), SpanAttr::Str(model.to_string())),
    ];
    if let Some(kind) = operation_kind {
        attributes.push((
            "pi.ai.operation".to_string(),
            SpanAttr::Str(format!("{kind:?}").to_lowercase()),
        ));
    }
    let mut push_tokens = |key: &str, value: Option<u64>| {
        if let Some(v) = value {
            attributes.push((
                key.to_string(),
                SpanAttr::I64(i64::try_from(v).unwrap_or(i64::MAX)),
            ));
        }
    };
    push_tokens("pi.ai.usage.input_tokens", usage.input_tokens);
    push_tokens("pi.ai.usage.output_tokens", usage.output_tokens);
    push_tokens("pi.ai.usage.cache_read_tokens", usage.cache_read_tokens);
    push_tokens("pi.ai.usage.cache_write_tokens", usage.cache_write_tokens);
    push_tokens("pi.ai.usage.reasoning_tokens", usage.reasoning_tokens);
    push_tokens("pi.ai.usage.total_tokens", usage.total_tokens);
    if let Some(cost) = usage.cost_usd {
        attributes.push(("pi.ai.usage.cost".to_string(), SpanAttr::F64(cost)));
    }
    SpanRecord::new(SPAN_NAME_PI_AI_REQUEST, attributes)
}
