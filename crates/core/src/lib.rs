//! TS source: ~/projects/rakazo/packages/core/src/index.ts
//! Wave 1 skeleton — port pending (see docs/04-ember-execution-plan.md).

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/core/src/index.ts";

pub mod account_archive;
pub mod app_connect;
pub mod bot_export;
pub mod bot_intro;
pub mod bot_mail;
pub mod billing;
pub mod payment_wallet;
pub mod purchase_gate;
pub mod bot_messages;
pub mod primitives;
pub mod provider_transport;
pub mod routine_events;
pub mod routines;
pub mod search_match;
pub mod search_text;
pub mod skill_expand;
pub mod threads;
pub mod zip_read;
pub mod zip_write;

pub mod approval_effect_key;
pub mod approval_policy;
pub mod approval_rules;
pub mod approvals;
pub mod attachments;
pub mod call_agent;
pub mod computers;
pub mod effect_uncertain;
pub mod inbound_email;
pub mod inbound_files;
pub mod team_chat;
pub mod team_chat_judge;
pub mod instruction_diff;
pub mod messages;
pub mod messaging_commands;
pub mod messaging_connections;
pub mod node;
pub mod phone_numbers;
pub mod realtime_voice;
pub mod review_predicates;
pub mod run_origin;
pub mod runs;
pub mod secret_values;
pub mod sites;
pub mod telephony;
pub mod computer_actions;
pub mod workspace_paths;

#[cfg(test)]
mod tests {
    #[test]
    fn ts_source_recorded() {
        assert!(!super::TS_SOURCE.is_empty());
    }
}
