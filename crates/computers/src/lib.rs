//! Stored homes of computers (TOOL-40): the local-disk
//! store with the TypeScript folder layout, the save
//! policy, and the `HomeStore` trait later stores
//! (object storage TOOL-41, remote disk TOOL-42) share.
//!
//! TS source: `packages/adapters/src/storage/home.ts` and
//! `workspace-save-policy.ts` under
//! `/home/michel/projects/rakazo`.

pub mod claims;
pub mod control;
pub mod desktop_guard;
pub mod fail;
pub mod home;
pub mod host_aware;
pub mod layout;
pub mod leases;
pub mod locale;
pub mod provider_core;
pub mod remote_disk_sandbox;
pub mod remote_disk_scripts;
pub mod replace;
pub mod router;
pub mod router_settings;
pub mod save;
pub mod services;
pub mod start;
pub mod stop;
#[cfg(feature = "test-support")]
pub mod stub_provider;
pub mod wait;

pub use desktop_guard::{
    desktop_guard_applies, desktop_guard_refusal_message, protected_computer_lifecycle_refusal,
};

pub use home::{
    ExportOptions, HomeError, HomeStore, HomeStoreDescription, LocalHomeStore, PortableFile,
    Staging, WorkspaceExportLimits, new_revision, remove_agent_home_at,
    remove_agent_home_folders_at, should_skip_portable_workspace_file, workspace_save_limits,
    workspace_save_limits_from_value,
};

pub use host_aware::HostAwareSandbox;
pub use provider_core::ProviderCore;
pub use router::{ConfiguredOptions, ConfiguredSandbox, RoutedProvider};
pub use router_settings::{
    ComputerProviderSelection, StoredSettings, load_owner_settings, load_provider_selection,
    parse_stored_settings,
};
pub use services::{SandboxEnv, build_base_provider, create_run_sandbox, machine_cleanup_job_key};
