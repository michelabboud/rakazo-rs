//! Provider-neutral remote-disk homes (TOOL-42; TS
//! `RemoteDiskProvider` in adapter-kit, Archil in
//! `providers/remote-disk/archil/`): one POSIX disk per
//! computer home, mounted in-guest by FUSE-capable sandboxes
//! and read/written through the disk's object interface
//! otherwise. The store that owns disks lives in the computers
//! crate (`home::remote`); this module is the disk service.

pub mod archil;
pub mod archil_config;
pub mod archil_s3;
pub mod archil_scripts;

use crate::computers::{ComputerFileEntry, PortableFile, SandboxError};
use crate::types::{AbortSignal, BoxFuture};

/// A minted mount (TS `RemoteDiskMount`): the credential rides
/// in the environment, never in a script or log line.
#[derive(Clone, Debug)]
pub struct RemoteDiskMount {
    pub disk_id: String,
    pub token_id: String,
    pub env_token: String,
    pub mount_script: String,
    pub unmount_script: String,
}

/// One disk the account owns (TS `listOwnedDiskIds` yield).
#[derive(Clone, Debug)]
pub struct OwnedDisk {
    pub disk_id: String,
    pub created_at_ms: Option<i64>,
}

/// The result of one disk export (TS yields files and reports
/// oversized sizes through `onOversizedFile`): the caller
/// invokes its own callback for each oversized size.
#[derive(Clone, Debug, Default)]
pub struct DiskExportOutcome {
    pub files: Vec<PortableFile>,
    pub oversized: Vec<u64>,
}

/// Export bounds for one disk export (TS `HomeExportOptions`).
#[derive(Clone, Default)]
pub struct DiskExportOptions {
    pub directory: String,
    pub skip_hidden: bool,
    pub max_file_bytes: Option<u64>,
}

/// What a home store needs from a disk service. Boxed futures
/// keep it object-safe (the home trait's own shape).
pub trait RemoteDiskProvider: Send + Sync {
    fn provider_id(&self) -> &str;

    fn create_disk<'a>(
        &'a self,
        home_key: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<String, SandboxError>>;

    fn issue_mount<'a>(
        &'a self,
        disk_id: &'a str,
        session_id: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<RemoteDiskMount, SandboxError>>;

    fn preflight_script(&self) -> &str;
    fn check_mounted_script(&self) -> &str;
    fn unmount_script(&self) -> &str;

    fn revoke_mount<'a>(
        &'a self,
        disk_id: &'a str,
        token_id: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>>;

    fn delete_disk<'a>(
        &'a self,
        disk_id: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>>;

    fn list_files<'a>(
        &'a self,
        disk_id: &'a str,
        directory: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<ComputerFileEntry>, SandboxError>>;

    fn list_all_file_paths<'a>(
        &'a self,
        disk_id: &'a str,
        prefix: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<String>, SandboxError>>;

    fn read_file<'a>(
        &'a self,
        disk_id: &'a str,
        path: &'a str,
        max_bytes: Option<u64>,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<u8>, SandboxError>>;

    fn write_file<'a>(
        &'a self,
        disk_id: &'a str,
        file: &'a PortableFile,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>>;

    fn delete_files<'a>(
        &'a self,
        disk_id: &'a str,
        paths: &'a [String],
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>>;

    fn export_files<'a>(
        &'a self,
        disk_id: &'a str,
        opts: &'a DiskExportOptions,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<DiskExportOutcome, SandboxError>>;

    fn list_owned_disk_ids<'a>(
        &'a self,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<OwnedDisk>, SandboxError>>;
}
