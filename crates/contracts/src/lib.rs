//! TS source: ~/projects/rakazo/packages/contracts/src/index.ts
//! Wave 1 skeleton — port pending (see docs/04-ember-execution-plan.md).

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/contracts/src/index.ts";

pub mod approval_rule_value;
pub mod bots;
pub mod bots_avatar;
pub mod bots_builtin;
pub mod bots_credentials;
pub mod bots_email;
pub mod bots_login_labels;
pub mod bots_memory;
pub mod bots_rpc;
pub mod bots_secrets;
pub mod bots_template;
pub mod browser_egress;
pub mod markdown_plain;
pub(crate) mod markdown_plain_scan;
pub mod runs;
pub mod survey_text;
pub mod threads;
pub mod work_activity;
pub mod threads_attachments;
pub mod threads_events;
pub mod threads_external;
pub mod threads_history;
pub mod threads_message_blocks;
pub mod threads_rpc;
pub mod threads_search;

pub mod account;
pub mod artifacts;
pub mod billing;
pub mod computers;
pub mod device_actions;
pub mod devices;
pub mod events;
pub mod ids;
pub mod integrations;
pub mod meetings;
pub mod model_secret;
pub mod model_secret_validation;
pub mod models;
pub mod network_host;
pub mod routines;
pub mod skills;
pub mod spaces;

#[cfg(test)]
mod tests {
    #[test]
    fn ts_source_recorded() {
        assert!(!super::TS_SOURCE.is_empty());
    }
}
