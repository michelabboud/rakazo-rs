//! TS sources: ~/projects/rakazo/apps/api/src/{index,app,router,env}.ts and
//! http/{health,rpc-route,sessionless-routes}.ts. Library half so integration
//! tests drive the same router the binary serves.

pub mod app;
pub mod artifact_storage;
pub mod artifacts_pg;
pub mod auth_guard;
mod auth_home_pg;
mod invitation_mail;
pub mod run_stop;
mod auth_rate_limit;
pub mod auth_routes;
pub mod auth_store_pg;
pub(crate) mod call_events;
pub mod client_ip;
mod conversation_scope;
pub mod env;
pub mod health;
pub mod meeting_answers;
pub mod monitoring;
pub mod lifecycle_mail;
pub mod product_mail;
pub mod referral_mail;
pub mod native_monitoring;
pub mod csp_report;
pub mod app_association;
pub mod dev_emails;
mod pg_timestamp;
pub mod plugin_preview_client;
pub mod postgres_startup;
pub mod public_api;
pub mod release_freshness;
mod routine_conversations;
pub(crate) mod http_body;
pub mod device_connect;
pub mod browser_egress_routes;
pub(crate) mod paired_devices;
pub(crate) mod session_end;
pub mod rpc;
pub mod rpc_account;
pub(crate) mod account_settings;
pub(crate) mod ai_recipients;
pub(crate) mod audit_export;
pub(crate) mod rpc_ai_consent_pg;
pub(crate) mod rpc_search_pg;
pub(crate) mod rpc_bot_sections_pg;
pub(crate) mod rpc_devices_pg;
pub mod account_export_routes;
pub mod bot_export_pg;
pub(crate) mod window_counter;
pub mod export_links;
pub(crate) mod rpc_account_pg;
pub(crate) mod rpc_audit_pg;
pub(crate) mod rpc_api_keys_pg;
pub(crate) mod rpc_approvals_pg;
pub(crate) mod rpc_me_pg;
pub(crate) mod rpc_onboarding_pg;
pub(crate) mod rpc_onboarding_progress_pg;
#[cfg(test)]
pub(crate) mod session_end_pg_tests;
#[cfg(test)]
pub(crate) mod rpc_onboarding_progress_pg_tests;
#[cfg(test)]
pub(crate) mod rpc_onboarding_pg_tests;
pub(crate) mod first_bot;
pub(crate) mod rpc_space_settings_pg;
pub mod rpc_artifacts2;
pub mod rpc_billing2;
pub mod rpc_bots2;
pub mod rpc_bts;
pub mod rpc_computer2;
mod rpc_effects;
pub mod rpc_mail2;
pub mod rpc_mcp2;
pub mod rpc_meetings2;
pub mod rpc_memory2;
pub mod rpc_messaging2;
pub mod rpc_misc2;
pub mod rpc_models2;
pub mod rpc_orgs;
pub mod rpc_orgs_pg;
mod names;
pub mod rpc_pages2;
pub mod rpc_registry_fill;
pub mod rpc_routines2;
pub mod rpc_rrsm;
pub mod rpc_skills2;
pub mod rpc_threads2;
pub mod rpc_vault2;
pub mod rpc_voice2;
pub mod skill_directory;
pub mod store;
pub mod store_pg;
pub mod threads_stream;
pub mod updater_client;

#[cfg(test)]
mod pg_test_schema;
