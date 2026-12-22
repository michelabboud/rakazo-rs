//! TS source: ~/projects/rakazo/packages/db/src/index.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/client.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/database-access.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/wakeup.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/in-memory-job-queue.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/row-security.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/deferred-migrations.ts
//! TS source: ~/projects/rakazo/scripts/dev-branch-databases.ts (branch_db)
//! TS source: ~/projects/rakazo/packages/db/prisma/schema.prisma
//!
//! Data layer: three sqlx pools (app / migration owner / realtime) and the
//! Postgres lease job queue with its in-memory twin. Postgres is the only
//! datastore; queue and realtime stay on it, exactly as in TypeScript.

pub mod agent_messages;
pub mod account_deletion;
pub mod account_export;
pub mod account_import;
pub mod account_preferences;
pub mod account_timezone;
pub mod adopt;
pub mod ai_consent;
pub mod api_keys;
pub mod approval_settings;
pub mod artifact_files;
pub mod audit_events;
pub mod audit_log;
pub mod billing;
pub mod bot_lifecycle;
pub mod bot_mail;
pub mod bot_mail_rows;
pub mod bot_mail_send;
pub mod bot_messages;
pub mod bot_outcomes;
pub mod bot_sections;
pub mod branch_db;
pub mod browser_egress;
pub mod change_signals;
pub mod chat_blocks;
pub mod work_activity;
pub mod work_activity_state;
pub mod chat_notices;
pub mod cloud_agents;
pub mod computer_control;
pub mod computer_leases;
pub mod computer_rows;
pub mod computer_runs;
pub mod connections;
pub mod content_migration;
pub mod content_read;
mod conversation_scope;
pub mod deferred;
pub mod departures;
pub mod device_connections;
pub mod device_invocations;
pub mod effect_receipts;
pub mod external_conversations;
pub mod error;
pub mod external_effects;
pub mod feedback_reports;
pub mod group_rows;
pub mod groups;
pub mod home_rows;
pub mod inbound_mail;
pub mod inbound_mail_files;
pub mod push_registrations;
pub mod inbound_routines;
pub mod integration_provider_configs;
pub mod invitation_limits;
pub mod leases;
pub mod lifecycle_mail;
pub mod mcp_oauth_clients;
pub mod media_jobs;
pub mod member_computers;
pub mod memory_queue;
pub mod messaging_accounts;
pub mod messaging_account_procedures;
pub mod messaging_commands;
pub mod messaging_connections_agents;
pub mod messaging_connections;
pub mod messaging_delivery_status;
pub mod messaging_group_turn;
pub mod messaging_groups;
pub mod messaging_installations;
pub mod messaging_outbound;
pub mod messaging_outbound_ops;
pub mod messaging_turns;
pub mod team_chat;
pub mod team_chat_agent;
pub mod team_chat_ambient;
pub mod team_chat_posts;
pub mod team_chat_sweep;
pub mod migrate;
pub mod model_connections;
pub mod onboarding_chat;
pub mod onboarding_connected;
pub mod onboarding_progress;
pub mod organization_invitations;
pub mod organization_members;
pub mod organizations;
pub mod other_space;
pub mod own_migrations;
pub mod own_space;
pub mod pages;
pub mod paired_devices;
pub mod pg_row;
pub mod pg_timestamp;
pub mod phone_call_cards;
pub mod phone_call_service;
pub mod phone_call_service_ops;
pub mod phone_calls;
pub mod pool;
pub mod product_emails;
pub mod provider_gate;
pub mod public_tasks;
pub mod payment_wallets;
pub mod purchases;
pub mod queue;
pub mod realtime;
pub mod queue_order;
pub mod queue_pg;
pub mod reactions;
pub mod routines;
pub mod row_cascade;
pub mod row_security;
pub mod run_artifacts;
pub mod run_cancellation;
pub mod run_history;
pub mod run_input;
pub mod run_retry;
pub mod run_start;
pub mod run_teardown;
pub mod run_turns;
pub mod runtime_role;
pub mod schema_compare;
pub mod schema_export;
pub mod secrets;
pub mod security_events;
pub mod settings_scope;
pub mod space_changes;
pub mod space_deletion;
pub mod space_invites;
pub mod space_keys;
pub mod space_members;
pub mod space_navigation;
pub mod space_overrides;
pub mod space_policy;
pub mod space_hold;
pub mod space_search;
pub mod spaces;
pub mod steering;
pub mod system_tx;
pub mod tenant;
pub(crate) mod text_limits;
pub mod thread_snapshot;
pub mod thread_stop;
pub mod vault;
pub mod voice_credentials;

pub use api_keys::ApiKeyRepository;
pub use branch_db::{
    BRANCH_DATABASE_COMMENT, CatalogDatabase, PrunePlan, branch_data_dir, branch_data_root,
    branch_database_comment, branch_database_name, branch_database_owner, branch_only_migrations,
    comment_owner_suffix, plan_prune,
};
pub use content_migration::{ContentMigrationMode, TableProgress, migrate_content};
pub use deferred::{
    CREATE_DEFERRED_MIGRATIONS_TABLE_SQL, DEFERRED_MIGRATION_MARKER, FORGET_DEFERRED_SQL,
    LOCK_RETRY_DELAYS_MS, LOCK_TIMEOUT_MS, RECORD_DEFERRED_SEEN_SQL, held_back,
};
pub use effect_receipts::{CREATE_EFFECT_RECEIPTS_TABLE_SQL, EffectReceiptRepository};
pub use error::{DbError, Result};
pub use memory_queue::MemoryJobQueue;
pub use migrate::{
    BASE_MIGRATION_NAME, CREATE_SCHEMA_MIGRATIONS_TABLE_SQL, LIST_APPLIED_SQL,
    LIST_DEFERRED_SEEN_SQL, MIGRATION_LOCK_KEY, Migration, MigrationPlan, MigrationReport,
    RECORD_MIGRATION_SQL, SCHEMA_MIGRATIONS_TABLE, base_migrations, checksum_of, migrate_all,
    migrate_with, plan_migrations,
};
pub use pool::{
    DEFAULT_DB_POOL_MAX, DEFAULT_POOL_MAX, DatabaseUrls, RUNTIME_ROLE, SINGLE_DATABASE_URL_WARNING,
    database_urls, db_pool_max, login_of, parse_positive_integer,
};
pub use queue::{
    ACK_JOB_SQL, CANCEL_JOB_SQL, CLAIM_JOB_SQL, CREATE_JOBS_TABLE_SQL, ClaimedJob,
    DEFAULT_MAX_ATTEMPTS, ENQUEUE_JOB_SQL, EXPIRE_LEASES_SQL, GRANT_JOB_QUEUE_SQL,
    JOB_QUEUE_POLICY, Job, LEASE_SECS, NACK_JOB_SQL, PgJobQueue,
};
pub use routines::{
    ClaimOutcome, DueFire, EndOutcome, FireOutcome, RoutineClaimOutcome, RoutinePatch,
    RoutineRecord, RoutineRepository, RoutineRunRecord, SkippedOccurrence, WatchComputerRow,
    WatchDue, WatchSlotLock, next_run_at_ms, test_run_nonce, timer_nonce, zone_offset_ms,
};
pub use row_security::{
    CURRENT_RLS_SETTINGS_SQL, ConnectionCredentials, DbContext, LOCAL_SETTINGS_SQL,
    RESTORE_RLS_SETTINGS_SQL, RLS_BYPASS_MESSAGE, ROW_SECURITY_MODELS, RowSecuritySettings,
    SET_SESSION_SQL, SYSTEM_IN_TRANSACTION_SQL, VAULT_ACCESS_VERSION,
    WRAPPED_OPERATION_MAX_WAIT_MS, WRAPPED_OPERATION_TIMEOUT_MS, connection_credentials,
    is_row_security_model, restore_rls_params, rls_bypass_key, settings_for,
};
pub use schema_compare::SchemaDescription;
pub use schema_export::{
    BASE_SCHEMA_SQL, BASE_TABLE_COUNT, BASE_TS_FINGERPRINT, BASE_TS_FOREIGN_KEY_COUNT,
    BASE_TS_FUNCTION_COUNT, BASE_TS_MIGRATION, BASE_TS_MIGRATION_COUNT, BASE_TS_MIGRATIONS,
    BASE_TS_POLICY_COUNT, BASE_TS_TABLE_COUNT, BASE_TS_TRIGGER_COUNT,
};
pub use space_keys::{SharedKeyRing, ensure_current_key, load_space_keys};

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/db/src/index.ts";

#[cfg(test)]
mod tests {
    #[test]
    fn ts_source_recorded() {
        assert!(!super::TS_SOURCE.is_empty());
    }
}
