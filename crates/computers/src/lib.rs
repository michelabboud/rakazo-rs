//! Stored homes of computers (TOOL-40): the local-disk
//! store with the TypeScript folder layout, the save
//! policy, and the `HomeStore` trait later stores
//! (object storage TOOL-41, remote disk TOOL-42) share.
//!
//! TS source: `packages/adapters/src/storage/home.ts` and
//! `workspace-save-policy.ts` under
//! `/home/michel/projects/rakazo`.

pub mod desktop_guard;
pub mod home;

pub use desktop_guard::{
    desktop_guard_applies, desktop_guard_refusal_message, protected_computer_lifecycle_refusal,
};

pub use home::{
    ExportOptions, HomeError, HomeStore, HomeStoreDescription, LocalHomeStore, PortableFile,
    Staging, WorkspaceExportLimits, new_revision, remove_agent_home_at,
    remove_agent_home_folders_at, should_skip_portable_workspace_file, workspace_save_limits,
    workspace_save_limits_from_value,
};
