//! The Archil remote-disk provider (TOOL-42; TS
//! `archil-remote-disk.ts` over the `disk` 1.19.0 package,
//! read from its published tarball): control calls against
//! the regional control plane and object calls against the
//! S3-compatible endpoint, both bearer-authenticated with the
//! API key (the package sends no SigV4). Object paths are
//! path-style `/{diskId}/{key}`; POSIX ownership travels in
//! `x-archil-*` headers.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{Value, json};

use crate::computers::{ComputerFileEntry, PortableFile, SandboxError};

pub use super::archil_config::{ArchilConfig, remote_disk_provider_from_env};
use super::archil_config::{
    DEFAULT_ARCHIL_REGION, DEFAULT_DISK_PREFIX, assert_safe_disk_name, assert_safe_region,
    valid_disk_suffix,
};
use super::archil_s3::{S3Call, xml_escape};
use super::archil_scripts::{check_mounted_script, mount_script, preflight_script, unmount_script};
use crate::types::{AbortSignal, BoxFuture};

use super::{DiskExportOptions, DiskExportOutcome, OwnedDisk, RemoteDiskMount, RemoteDiskProvider};

const ARCHIL_REQUEST_TIMEOUT_SECONDS: u64 = 60;
/// Cap per-file in-memory buffering during direct exports when
/// the caller sets no lower limit (128 MiB).
const MAX_BUFFERED_EXPORT_FILE_BYTES: u64 = 128 * 1024 * 1024;
/// Cap single-directory listings (10,000 entries).
const MAX_LIST_FILES_ENTRIES: usize = 10_000;
/// Disk page size for owned-disk listing (the server's maximum).
const DISK_PAGE_LIMIT: u32 = 100;

/// The Archil provider (TS `ArchilRemoteDiskProvider`).
fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("system random source unavailable");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn check_aborted(signal: &AbortSignal) -> Result<(), SandboxError> {
    if signal.is_aborted() {
        return Err(SandboxError::Other("command aborted".to_owned()));
    }
    Ok(())
}

struct DiskInfo {
    name: String,
    region: String,
}

fn parse_disk(value: &Value) -> DiskInfo {
    DiskInfo {
        name: value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        region: value
            .get("region")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

pub struct ArchilRemoteDiskProvider {
    pub(crate) http: reqwest::Client,
    pub(crate) cfg: ArchilConfig,
}

impl ArchilRemoteDiskProvider {
    pub fn new(cfg: ArchilConfig) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(ARCHIL_REQUEST_TIMEOUT_SECONDS))
                .build()
                .unwrap_or_default(),
            cfg,
        }
    }

    /// Both endpoints at one local server (tests).
    pub fn with_urls(api_key: impl Into<String>, base: impl Into<String>) -> Self {
        let base = base.into().trim_end_matches('/').to_owned();
        Self::new(ArchilConfig {
            api_key: api_key.into(),
            region: DEFAULT_ARCHIL_REGION.to_owned(),
            prefix: DEFAULT_DISK_PREFIX.to_owned(),
            control_base: base.clone(),
            s3_base: base,
        })
    }

    fn control_url(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.control_base)
    }

    pub(crate) fn s3_url(&self, disk_id: &str, key: &str) -> String {
        let encoded = encode_key_path(key);
        if encoded.is_empty() {
            format!("{}/{disk_id}", self.cfg.s3_base)
        } else {
            format!("{}/{disk_id}/{encoded}", self.cfg.s3_base)
        }
    }

    async fn control(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), SandboxError> {
        let mut req = self
            .http
            .request(method, self.control_url(path))
            .header("Authorization", format!("Bearer {}", self.cfg.api_key))
            .header("User-Agent", "archil-js/1.19.0");
        if let Some(body) = &body {
            req = req.json(body);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok((status, value))
    }

    async fn get_disk(&self, disk_id: &str) -> Result<DiskInfo, SandboxError> {
        let (status, value) = self
            .control(reqwest::Method::GET, &format!("/api/disks/{disk_id}"), None)
            .await?;
        if status != 200 {
            return Err(control_error(status, &value));
        }
        Ok(parse_disk(&value))
    }

    async fn remove_token_user(&self, disk_id: &str, identifier: &str) -> Result<(), SandboxError> {
        let path = format!(
            "/api/disks/{disk_id}/users/token?identifier={}",
            percent_encode(identifier)
        );
        let (status, value) = self.control(reqwest::Method::DELETE, &path, None).await?;
        if status != 200 && status != 204 {
            return Err(control_error(status, &value));
        }
        Ok(())
    }
}

/// A control-plane error carrying its status (TS `ArchilApiError`).
fn control_error(status: u16, value: &Value) -> SandboxError {
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .unwrap_or_default();
    SandboxError::Other(format!("{status}: {message}"))
}

fn is_not_found(error: &SandboxError) -> bool {
    let text = error.to_string();
    text.starts_with("404:") || text.contains("NoSuchKey") || text.contains("\"code\":\"NotFound\"")
}

pub(crate) fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub(crate) fn encode_key_path(key: &str) -> String {
    // Each segment escapes like the package's encodeURIComponent;
    // a literal `/` stays a separator.
    key.trim_start_matches('/')
        .split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/")
}

/// Rejects `..` segments and drops empty/dot ones (TS
/// `normalizePosixObjectKey`); backslashes stay literal.
fn normalize_object_key(value: &str) -> Result<String, SandboxError> {
    let segments: Vec<&str> = value
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    if segments.contains(&"..") {
        return Err(SandboxError::WorkspacePath);
    }
    Ok(segments.join("/"))
}

fn normalize_file_key(path: &str) -> Result<String, SandboxError> {
    let normalized = normalize_object_key(path)?;
    if normalized.is_empty() {
        return Err(SandboxError::Other(format!(
            "Invalid workspace path: {path}"
        )));
    }
    Ok(normalized)
}

pub(crate) fn not_found_file(key: &str) -> SandboxError {
    SandboxError::Other(format!("ENOENT: no such file: {key}"))
}

/// An S3 error body read into the mapped error (TS `parseS3Error`).
pub(crate) fn s3_error(status: u16, body: &[u8]) -> SandboxError {
    let text = String::from_utf8_lossy(body).into_owned();
    if status == 404 {
        return SandboxError::Other(format!("404: {text}"));
    }
    SandboxError::Other(format!("{status}: {text}"))
}

const CACHE_DIRECTORY_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
const MAX_CACHE_DIRECTORY_TAG_BYTES: u64 = 1024;

fn is_inside_directory_set(key: &str, dirs: &HashSet<String>) -> bool {
    dirs.iter().any(|dir| {
        key == dir.as_str()
            || key
                .strip_prefix(dir.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

impl RemoteDiskProvider for ArchilRemoteDiskProvider {
    fn provider_id(&self) -> &str {
        "archil"
    }

    fn create_disk<'a>(
        &'a self,
        _home_key: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<String, SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let prefix = if self.cfg.prefix.is_empty() {
                DEFAULT_DISK_PREFIX
            } else {
                self.cfg.prefix.as_str()
            };
            let name = format!("{prefix}{}", random_hex(8));
            let body = json!({
                "name": name,
                "rootAttrs": { "uid": 1000, "gid": 1000, "mode": 0o755 },
            });
            let (status, value) = self
                .control(reqwest::Method::POST, "/api/disks", Some(body))
                .await?;
            if status != 200 {
                return Err(control_error(status, &value));
            }
            let disk_id = value
                .get("diskId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if disk_id.is_empty() {
                return Err(SandboxError::Other(
                    "API returned success but no diskId".to_owned(),
                ));
            }
            if signal.is_aborted() {
                let _ = self.delete_disk_inner(&disk_id).await;
                return Err(SandboxError::Other("command aborted".to_owned()));
            }
            // Do not keep the unused creation-time token active.
            let token_identifier = value
                .get("authorizedUsers")
                .and_then(Value::as_array)
                .and_then(|users| {
                    users
                        .iter()
                        .find(|u| u.get("token").and_then(Value::as_str).is_some())
                })
                .and_then(|u| u.get("identifier").and_then(Value::as_str))
                .map(str::to_owned);
            if let Some(identifier) = token_identifier {
                let _ = self.remove_token_user(&disk_id, &identifier).await;
            }
            Ok(disk_id)
        })
    }

    fn issue_mount<'a>(
        &'a self,
        disk_id: &'a str,
        session_id: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<RemoteDiskMount, SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let disk = self.get_disk(disk_id).await?;
            let disk_name = assert_safe_disk_name(&disk.name)?;
            let region = assert_safe_region(if disk.region.is_empty() {
                &self.cfg.region
            } else {
                &disk.region
            })?;
            // Reclaim orphaned delegations (best effort).
            if let Ok((200, value)) = self
                .control(
                    reqwest::Method::GET,
                    &format!("/api/disks/{disk_id}/delegations"),
                    None,
                )
                .await
                && let Some(list) = value.get("delegations").and_then(Value::as_array).cloned()
            {
                for delegation in &list {
                    if delegation.get("isOrphaned").and_then(Value::as_bool) == Some(true) {
                        let body = json!({
                            "clientId": delegation.get("clientId").cloned().unwrap_or(Value::Null),
                            "inodeId": delegation.get("inodeId").cloned().unwrap_or(Value::Null),
                        });
                        let _ = self
                            .control(
                                reqwest::Method::POST,
                                &format!("/api/disks/{disk_id}/revoke-delegation"),
                                Some(body),
                            )
                            .await;
                    }
                }
            }
            let slug: String = session_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .take(48)
                .collect();
            let slug = if slug.is_empty() { random_hex(6) } else { slug };
            let (status, value) = self
                .control(
                    reqwest::Method::POST,
                    &format!("/api/disks/{disk_id}/users"),
                    Some(json!({ "type": "token", "nickname": format!("rakazo-{slug}") })),
                )
                .await?;
            if status != 200 {
                return Err(control_error(status, &value));
            }
            let token = value
                .get("token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let identifier = value
                .get("identifier")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if token.is_empty() || identifier.is_empty() {
                return Err(SandboxError::Other(
                    "Server did not return a generated token".to_owned(),
                ));
            }
            if signal.is_aborted() {
                let _ = self.remove_token_user(disk_id, &identifier).await;
                return Err(SandboxError::Other("command aborted".to_owned()));
            }
            Ok(RemoteDiskMount {
                disk_id: disk_id.to_owned(),
                token_id: identifier,
                env_token: token,
                mount_script: mount_script(&disk_name, &region),
                unmount_script: unmount_script(),
            })
        })
    }

    fn preflight_script(&self) -> &str {
        // The script is assembled once per call in spirit but
        // stable; leak-free storage lives on the provider via
        // OnceLock-free recomputation helpers below. The trait
        // returns a reference, so the provider caches them.
        self.cached_preflight()
    }

    fn check_mounted_script(&self) -> &str {
        self.cached_check_mounted()
    }

    fn unmount_script(&self) -> &str {
        self.cached_unmount()
    }

    fn revoke_mount<'a>(
        &'a self,
        disk_id: &'a str,
        token_id: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let _disk = match self.get_disk(disk_id).await {
                Ok(disk) => disk,
                Err(error) if is_not_found(&error) => return Ok(()),
                Err(error) => return Err(error),
            };
            match self.remove_token_user(disk_id, token_id).await {
                Ok(()) => Ok(()),
                Err(error) if is_not_found(&error) => Ok(()),
                Err(error) => Err(error),
            }
        })
    }

    fn delete_disk<'a>(
        &'a self,
        disk_id: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            self.delete_disk_inner(disk_id).await
        })
    }

    fn list_files<'a>(
        &'a self,
        disk_id: &'a str,
        directory: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<ComputerFileEntry>, SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let rel = normalize_object_key(directory)?;
            let prefix = if rel.is_empty() {
                None
            } else {
                Some(format!("{rel}/"))
            };
            let _disk = self.get_disk(disk_id).await?;
            let pages = self
                .list_all_pages(disk_id, prefix.as_deref(), false)
                .await?;
            let mut entries: HashMap<String, ComputerFileEntry> = HashMap::new();
            for page in &pages {
                check_aborted(signal)?;
                for dir_prefix in &page.common_prefixes {
                    if entries.len() >= MAX_LIST_FILES_ENTRIES {
                        break;
                    }
                    let clean = dir_prefix.trim_end_matches('/');
                    if clean.is_empty() || clean == rel {
                        continue;
                    }
                    entries.insert(
                        clean.to_owned(),
                        ComputerFileEntry {
                            path: clean.to_owned(),
                            kind: "dir".to_owned(),
                            size: 0,
                            executable: false,
                        },
                    );
                }
                for (key, size) in &page.objects {
                    if entries.len() >= MAX_LIST_FILES_ENTRIES {
                        break;
                    }
                    if key.is_empty() || key.ends_with('/') {
                        continue;
                    }
                    let clean = normalize_object_key(key)?;
                    if clean.is_empty() || clean == rel {
                        continue;
                    }
                    entries.insert(
                        clean.clone(),
                        ComputerFileEntry {
                            path: clean,
                            kind: "file".to_owned(),
                            size: *size,
                            executable: false,
                        },
                    );
                }
                if entries.len() >= MAX_LIST_FILES_ENTRIES {
                    break;
                }
            }
            let mut out: Vec<ComputerFileEntry> = entries.into_values().collect();
            out.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(out)
        })
    }

    fn list_all_file_paths<'a>(
        &'a self,
        disk_id: &'a str,
        prefix: &'a str,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<String>, SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let rel = normalize_object_key(prefix)?;
            let list_prefix = if rel.is_empty() {
                None
            } else {
                Some(format!("{rel}/"))
            };
            let _disk = self.get_disk(disk_id).await?;
            let pages = self
                .list_all_pages(disk_id, list_prefix.as_deref(), true)
                .await?;
            let mut paths = Vec::new();
            for page in &pages {
                check_aborted(signal)?;
                for (key, _) in &page.objects {
                    if key.is_empty() || key.ends_with('/') {
                        continue;
                    }
                    if let Ok(normalized) = normalize_object_key(key)
                        && !normalized.is_empty()
                    {
                        paths.push(normalized);
                    }
                }
            }
            Ok(paths)
        })
    }

    fn read_file<'a>(
        &'a self,
        disk_id: &'a str,
        path: &'a str,
        max_bytes: Option<u64>,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<u8>, SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let key = normalize_file_key(path)?;
            let _disk = self.get_disk(disk_id).await?;
            if let Some(max) = max_bytes {
                match self.head_object_size(disk_id, &key).await? {
                    None => return Err(not_found_file(&key)),
                    Some(size) if size > max => {
                        return Err(SandboxError::FileTooLarge { max_bytes: max });
                    }
                    _ => {}
                }
            }
            let bytes = self.get_object(disk_id, &key).await?;
            if let Some(max) = max_bytes
                && bytes.len() as u64 > max
            {
                return Err(SandboxError::FileTooLarge { max_bytes: max });
            }
            Ok(bytes)
        })
    }

    fn write_file<'a>(
        &'a self,
        disk_id: &'a str,
        file: &'a PortableFile,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let key = normalize_file_key(&file.path)?;
            let _disk = self.get_disk(disk_id).await?;
            self.put_object(disk_id, &key, &file.content, file.executable)
                .await
        })
    }

    fn delete_files<'a>(
        &'a self,
        disk_id: &'a str,
        paths: &'a [String],
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let mut keys: Vec<String> = Vec::new();
            for entry in paths {
                if let Ok(normalized) = normalize_object_key(entry)
                    && !normalized.is_empty()
                {
                    keys.push(normalized);
                }
            }
            if keys.is_empty() {
                return Ok(());
            }
            let _disk = self.get_disk(disk_id).await?;
            for batch in keys.chunks(1000) {
                let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><Delete>");
                for key in batch {
                    xml.push_str(&format!("<Object><Key>{}</Key></Object>", xml_escape(key)));
                }
                xml.push_str("</Delete>");
                let (status, body, _) = self
                    .s3_request(
                        reqwest::Method::POST,
                        S3Call {
                            disk_id,
                            key: "",
                            query: "?delete",
                            body: Some(xml.into_bytes()),
                            content_type: Some("application/xml"),
                            headers: &[],
                        },
                    )
                    .await?;
                if status != 200 {
                    return Err(s3_error(status, &body));
                }
            }
            Ok(())
        })
    }

    fn export_files<'a>(
        &'a self,
        disk_id: &'a str,
        opts: &'a DiskExportOptions,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<DiskExportOutcome, SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let base_dir = normalize_object_key(&opts.directory)?;
            let prefix = if base_dir.is_empty() {
                None
            } else {
                Some(format!("{base_dir}/"))
            };
            let _disk = self.get_disk(disk_id).await?;
            let effective_max = opts
                .max_file_bytes
                .unwrap_or(MAX_BUFFERED_EXPORT_FILE_BYTES);
            let pages = self
                .list_all_pages(disk_id, prefix.as_deref(), true)
                .await?;
            // TS `WORKSPACE_SAVE_LIMITS.maxFiles` in the export count check.
            let max_files: u64 = 1_000_000;
            let mut listed: Vec<(String, String, u64)> = Vec::new();
            let mut cache_tag_keys: Vec<(String, String, u64)> = Vec::new();
            for page in &pages {
                check_aborted(signal)?;
                for (key, size) in &page.objects {
                    if key.is_empty() || key.ends_with('/') {
                        continue;
                    }
                    let normalized = match normalize_object_key(key) {
                        Ok(n) if !n.is_empty() => n,
                        _ => continue,
                    };
                    if crate::sandbox::workspace_shell::should_skip_portable_workspace_file(
                        &normalized,
                        false,
                    ) {
                        continue;
                    }
                    if let Some(dir) = normalized.strip_suffix("/CACHEDIR.TAG") {
                        cache_tag_keys.push((key.clone(), dir.to_owned(), *size));
                    }
                    listed.push((key.clone(), normalized, *size));
                    if listed.len() as u64 > max_files {
                        return Err(SandboxError::Other(
                            "The computer has too many files to save".to_owned(),
                        ));
                    }
                }
            }
            let mut cache_dirs: HashSet<String> = HashSet::new();
            for (raw_key, dir, size) in &cache_tag_keys {
                check_aborted(signal)?;
                if *size > MAX_CACHE_DIRECTORY_TAG_BYTES {
                    continue;
                }
                match self.get_object(disk_id, raw_key).await {
                    Ok(bytes) => {
                        if bytes.len() as u64 <= MAX_CACHE_DIRECTORY_TAG_BYTES
                            && String::from_utf8_lossy(&bytes)
                                .starts_with(CACHE_DIRECTORY_SIGNATURE)
                        {
                            cache_dirs.insert(dir.clone());
                        }
                    }
                    Err(error) => {
                        if is_not_found(&error) || error.to_string().starts_with("ENOENT:") {
                            continue;
                        }
                        return Err(error);
                    }
                }
            }
            let base_prefix = if base_dir.is_empty() {
                String::new()
            } else {
                format!("{base_dir}/")
            };
            let mut out: Vec<PortableFile> = Vec::new();
            let mut oversized: Vec<u64> = Vec::new();
            for (raw_key, normalized, size) in &listed {
                check_aborted(signal)?;
                if is_inside_directory_set(normalized, &cache_dirs) {
                    continue;
                }
                let relative = if base_dir.is_empty() {
                    normalized.clone()
                } else {
                    normalized
                        .strip_prefix(&base_prefix)
                        .unwrap_or_default()
                        .to_owned()
                };
                if relative.is_empty() {
                    continue;
                }
                if opts.skip_hidden
                    && relative
                        .split('/')
                        .next()
                        .is_some_and(|first| first.starts_with('.'))
                {
                    continue;
                }
                if *size > effective_max {
                    if opts.max_file_bytes.is_some() {
                        oversized.push(*size);
                        continue;
                    }
                    return Err(SandboxError::FileTooLarge {
                        max_bytes: effective_max,
                    });
                }
                match self.get_object(disk_id, raw_key).await {
                    Ok(content) => {
                        if content.len() as u64 > effective_max {
                            if opts.max_file_bytes.is_some() {
                                oversized.push(content.len() as u64);
                                continue;
                            }
                            return Err(SandboxError::FileTooLarge {
                                max_bytes: effective_max,
                            });
                        }
                        out.push(PortableFile {
                            path: relative,
                            content,
                            executable: false,
                        });
                    }
                    Err(error) => {
                        if is_not_found(&error) || error.to_string().starts_with("ENOENT:") {
                            continue;
                        }
                        return Err(error);
                    }
                }
            }
            Ok(DiskExportOutcome {
                files: out,
                oversized,
            })
        })
    }

    fn list_owned_disk_ids<'a>(
        &'a self,
        signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<Vec<OwnedDisk>, SandboxError>> {
        Box::pin(async move {
            check_aborted(signal)?;
            let prefix = if self.cfg.prefix.is_empty() {
                DEFAULT_DISK_PREFIX
            } else {
                self.cfg.prefix.as_str()
            };
            let mut out = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let mut path = format!("/api/disks?limit={DISK_PAGE_LIMIT}");
                if let Some(cursor) = &cursor {
                    path.push_str(&format!("&cursor={}", percent_encode(cursor)));
                }
                let (status, value) = self.control(reqwest::Method::GET, &path, None).await?;
                if status != 200 {
                    return Err(control_error(status, &value));
                }
                let disks = value
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for disk in &disks {
                    let name = disk.get("name").and_then(Value::as_str).unwrap_or_default();
                    let Some(suffix) = name.strip_prefix(prefix) else {
                        continue;
                    };
                    if !valid_disk_suffix(suffix) {
                        continue;
                    }
                    let created_at_ms = disk
                        .get("createdAt")
                        .and_then(Value::as_str)
                        .and_then(parse_rfc3339_ms);
                    out.push(OwnedDisk {
                        disk_id: disk
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        created_at_ms,
                    });
                }
                let next = value
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                match next {
                    Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
                    _ => return Ok(out),
                }
            }
        })
    }
}

impl ArchilRemoteDiskProvider {
    fn cached_preflight(&self) -> &str {
        use std::sync::OnceLock;
        static SCRIPT: OnceLock<String> = OnceLock::new();
        SCRIPT.get_or_init(preflight_script)
    }

    fn cached_check_mounted(&self) -> &str {
        use std::sync::OnceLock;
        static SCRIPT: OnceLock<String> = OnceLock::new();
        SCRIPT.get_or_init(check_mounted_script)
    }

    fn cached_unmount(&self) -> &str {
        use std::sync::OnceLock;
        static SCRIPT: OnceLock<String> = OnceLock::new();
        SCRIPT.get_or_init(unmount_script)
    }

    async fn delete_disk_inner(&self, disk_id: &str) -> Result<(), SandboxError> {
        let (status, value) = self
            .control(
                reqwest::Method::DELETE,
                &format!("/api/disks/{disk_id}"),
                None,
            )
            .await?;
        if status != 200 && status != 204 {
            if status == 404 {
                return Ok(());
            }
            return Err(control_error(status, &value));
        }
        Ok(())
    }
}

fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    let parsed = chrono::DateTime::parse_from_rfc3339(text).ok()?;
    Some(parsed.timestamp_millis())
}
