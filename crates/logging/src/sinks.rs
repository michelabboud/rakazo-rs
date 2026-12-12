//! Wave-8 hardening sinks, ported from the TS logging package:
//! Axiom (`axiom.ts` + `axiom-sink.ts` + `bounded-event.ts`) and Sentry
//! (`sentry.ts` + `monitoring.ts` + `pseudonym.ts`, plus the
//! `errorSummary` half of `serialize-error.ts`).
//!
//! Everything here is a pure builder over `serde_json` event maps
//! (the TS `LogEvent` object shape) plus a transport trait, so tests
//! run fully offline: the reqwest-backed transports sit behind traits
//! and are compiled only with the `axiom-reqwest` feature / in the API
//! binary's tunnel forwarder. Env names are unchanged from TS.

mod axiom;
mod sentry;

#[cfg(feature = "axiom-reqwest")]
pub use axiom::ReqwestAxiomTransport;
pub use axiom::{
    AXIOM_TOKEN_ENV, AxiomConfig, AxiomIngestRequest, AxiomSink, AxiomTransport,
    MAX_LOG_EVENT_CHARS, MAX_LOG_STRING_CHARS, NoopAxiomTransport, RecordingAxiomTransport,
    axiom_config_from_env, bound_log_event, build_axiom_batch_body, build_ingest_request,
};
pub use sentry::{
    CORRELATION_TAG_KEYS, DsnTarget, SentryConfig, build_sentry_envelope, error_summary,
    is_monitoring_user_id, is_valid_dsn, monitoring_pseudonym_secret, monitoring_user_id,
    parse_dsn, scrub_monitoring_text, sentry_config_from_env, strip_monitoring_url,
};
