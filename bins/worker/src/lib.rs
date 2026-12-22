//! Library surface of the `rakazo-worker` binary crate.
//!
//! The binary (`main.rs`) consumes these modules through this facade
//! (single compilation; review L1 removed the previous duplicate
//! module declarations in the binary). Integration tests under
//! `tests/` drive the real dispatch path (queue, registry, run
//! store, runtime selection) from outside the binary. `main.rs`
//! remains the source of truth for boot wiring.

#![allow(dead_code)]

pub mod audit_log;
pub mod bot_message;
pub mod bot_outcomes;
pub mod cleanup;
pub mod cloud_agent_connections;
pub mod cloud_agent_grants;
pub mod cloud_agent_poll;
pub mod computer_control_expire;
pub mod config;
pub mod connection_cleanup;
pub mod device_expire;
pub mod dispatch;
pub mod drain;
pub mod health;
pub mod jobs;
pub mod lifecycle_mail;
pub mod media;
pub mod member_computer_cleanup;
pub mod messaging_credential_cleanup;
pub mod messaging_delivery;
pub mod messaging_settle;
pub mod team_chat;
pub mod team_chat_ambient;
pub mod page_app_unused;
pub mod phone_calls;
pub mod push_delivery;
pub mod queue;
pub mod routine_clock;
pub mod routines;
pub mod run_computer;
pub(crate) mod run_context;
pub mod run_failure;
pub mod run_store;
pub mod run_tools;
pub mod run_turn;
pub mod runtime;
pub mod secret_cleanup_pg;
pub mod telemetry;
pub mod watches;
pub mod work_activity;
