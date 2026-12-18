//! TS source: ~/projects/rakazo/packages/core/src/index.ts
//! Wave 1 skeleton — port pending (see docs/04-ember-execution-plan.md).

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/core/src/index.ts";

pub mod app_connect;
pub mod routine_events;
pub mod search_text;
pub mod zip_write;
pub mod zip_read;
pub mod account_archive;
pub mod bot_export;
pub mod bot_intro;
pub mod bot_messages;
pub mod primitives;
pub mod provider_transport;
pub mod routines;
pub mod threads;

pub mod approvals;
pub mod approval_policy;
pub mod effect_uncertain;
pub mod approval_rules;
pub mod approval_effect_key;
pub mod instruction_diff;
pub mod review_predicates;
pub mod secret_values;
pub mod sites;
pub mod messages;
pub mod messaging_commands;
pub mod run_origin;
pub mod computers;
pub mod runs;
pub mod phone_numbers;
pub mod telephony;
pub mod realtime_voice;
pub mod call_agent;

#[cfg(test)]
mod tests {
    #[test]
    fn ts_source_recorded() {
        assert!(!super::TS_SOURCE.is_empty());
    }
}
