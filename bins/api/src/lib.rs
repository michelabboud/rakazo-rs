//! TS sources: ~/projects/rakazo/apps/api/src/{index,app,router,env}.ts and
//! http/{health,rpc-route,sessionless-routes}.ts. Library half so integration
//! tests drive the same router the binary serves.

pub mod app;
pub mod artifact_storage;
pub mod artifacts_pg;
pub mod auth_guard;
mod auth_home_pg;
mod auth_rate_limit;
pub mod auth_routes;
pub mod auth_store_pg;
pub mod client_ip;
mod conversation_scope;
pub mod env;
pub mod health;
pub mod meeting_answers;
pub mod plugin_preview_client;
pub mod monitoring;
mod pg_timestamp;
pub mod public_api;
pub mod release_freshness;
mod routine_conversations;
pub mod rpc;
pub mod rpc_account;
pub mod rpc_artifacts2;
pub mod rpc_billing2;
pub mod rpc_bots2;
pub mod rpc_bts;
pub mod rpc_computer2;
pub mod rpc_mail2;
pub mod rpc_mcp2;
pub mod rpc_meetings2;
pub mod rpc_memory2;
pub mod rpc_messaging2;
pub mod rpc_misc2;
pub mod rpc_models2;
pub mod rpc_orgs;
pub mod rpc_pages2;
mod rpc_pg;
pub mod rpc_registry_fill;
pub mod rpc_routines2;
pub mod rpc_rrsm;
mod rpc_scratchpad_pg;
pub mod rpc_skills2;
pub mod rpc_threads2;
mod rpc_trusted_link_sites_pg;
pub mod rpc_vault2;
pub mod rpc_voice2;
pub mod skill_directory;
pub mod store;
pub mod store_pg;
pub mod threads_stream;
mod trusted_link_site;
pub mod updater_client;

#[cfg(test)]
mod pg_test_schema;
