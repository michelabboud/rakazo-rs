//! Contained workspace access for the direct desktop provider
//! (TS `desktop-sandbox.ts` 504-888): every step of a path is
//! opened relative to the folder opened before it, without
//! following links, and checked again after opening; a file is
//! written without cutting it first, then checked, then cut.
//! None of `std::fs`'s path functions may touch a workspace
//! path here except through these walks: they follow links.
//!
//! On non-Unix systems the direct form is not available (the
//! bridge serves them); the functions below answer the
//! workspace error there rather than follow a path.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use crate::computers::{PortableFile, SandboxError};
use crate::types::AbortSignal;

use super::workspace_shell::{normalize_workspace_path, should_skip_portable_workspace_file};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd};

/// The workspace refusal every containment failure answers
/// with (TS `WorkspacePathError`).
fn escapes() -> SandboxError {
    SandboxError::WorkspacePath
}

pub(crate) fn io_error(error: std::io::Error) -> SandboxError {
    if error.kind() == std::io::ErrorKind::NotFound {
        SandboxError::FileNotFound
    } else {
        SandboxError::Other(error.to_string())
    }
}

/// Lexically absolutize a path (TS `path.resolve`): relative
/// paths join the working directory, `.` drops, `..` pops.
pub fn absolute_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    out
}

/// Whether `target` resolves inside one of `roots` (TS
/// `isAllowedDesktopPath`).
pub fn is_allowed_desktop_path<P: AsRef<Path>>(target: &Path, roots: &[P]) -> bool {
    let resolved = absolute_path(target);
    roots.iter().any(|root| {
        let root = absolute_path(root.as_ref());
        resolved == root || resolved.starts_with(&root)
    })
}

#[cfg(unix)]
fn dev_ino(metadata: &std::fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

#[cfg(unix)]
fn c_name(name: &str) -> Result<std::ffi::CString, SandboxError> {
    std::ffi::CString::new(name).map_err(|_| escapes())
}

/// Open a directory by pathname without following its final
/// link (the walk's starting folder and pathname re-checks).
#[cfg(unix)]
fn open_directory(path: &Path) -> Result<File, SandboxError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options.open(path).map_err(io_error)
}

/// Open one directory entry relative to a held parent folder,
/// refusing to follow a link (the `openat` walk).
#[cfg(unix)]
fn open_dir_at(parent: &File, name: &str) -> Result<File, SandboxError> {
    let c_name = c_name(name)?;
    // SAFETY: parent is a live directory fd; c_name is NUL-free.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io_error(std::io::Error::last_os_error()));
    }
    // SAFETY: fd is a fresh owned descriptor from openat.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Create one directory entry inside a held parent folder.
#[cfg(unix)]
fn mkdir_at(parent: &File, name: &str) -> std::io::Result<()> {
    let c_name = std::ffi::CString::new(name)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid name"))?;
    // SAFETY: parent is a live directory fd; c_name is NUL-free.
    let rc = unsafe { libc::mkdirat(parent.as_raw_fd(), c_name.as_ptr(), 0o777) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Remove one directory entry inside a held parent folder.
#[cfg(unix)]
fn rmdir_at(parent: &File, name: &str) -> Result<(), SandboxError> {
    let c_name = c_name(name)?;
    // SAFETY: parent is a live directory fd; c_name is NUL-free.
    let rc = unsafe { libc::unlinkat(parent.as_raw_fd(), c_name.as_ptr(), libc::AT_REMOVEDIR) };
    if rc != 0 {
        return Err(io_error(std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Unlink one entry inside a held parent folder, link or not.
#[cfg(unix)]
fn unlink_at(parent: &File, name: &str) -> Result<(), SandboxError> {
    let c_name = c_name(name)?;
    // SAFETY: parent is a live directory fd; c_name is NUL-free.
    let rc = unsafe { libc::unlinkat(parent.as_raw_fd(), c_name.as_ptr(), 0) };
    if rc != 0 {
        return Err(io_error(std::io::Error::last_os_error()));
    }
    Ok(())
}

/// The path a held descriptor names, where the platform can
/// say (Linux `/proc/self/fd`, macOS `F_GETPATH`).
#[cfg(unix)]
fn realpath_from_fd(file: &File) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let link = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
        let text = link.to_string_lossy();
        let text = text.strip_suffix(" (deleted)").unwrap_or(&text);
        Some(PathBuf::from(text))
    }
    #[cfg(target_os = "macos")]
    {
        let mut buffer = vec![0u8; 4096];
        // SAFETY: buffer is writable and large enough for a path.
        let rc = unsafe {
            libc::fcntl(
                file.as_raw_fd(),
                libc::F_GETPATH,
                buffer.as_mut_ptr() as *mut libc::c_char,
            )
        };
        if rc != 0 {
            return None;
        }
        let end = buffer.iter().position(|byte| *byte == 0)?;
        return Some(PathBuf::from(
            String::from_utf8_lossy(&buffer[..end]).into_owned(),
        ));
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = file;
        None
    }
}

/// Bind a held directory handle to a still-contained path: the
/// handle must be the directory the pathname names, inside the
/// home (TS `assertContainedDirectoryHandle`).
#[cfg(unix)]
fn assert_contained_directory(
    handle: &File,
    path_to_recheck: &Path,
    resolved_home: &Path,
    expected: Option<(u64, u64)>,
) -> Result<PathBuf, SandboxError> {
    let after = handle.metadata().map_err(io_error)?;
    if !after.is_dir() {
        return Err(escapes());
    }
    if let Some(expected) = expected
        && dev_ino(&after) != expected
    {
        return Err(escapes());
    }
    if let Some(resolved) = realpath_from_fd(handle) {
        if let Ok(named) = std::fs::symlink_metadata(&resolved)
            && named.file_type().is_symlink()
        {
            return Err(escapes());
        }
        if !is_allowed_desktop_path(&resolved, &[resolved_home.to_path_buf()]) {
            return Err(escapes());
        }
        let fully = std::fs::canonicalize(&resolved).map_err(|_| escapes())?;
        if !is_allowed_desktop_path(&fully, &[resolved_home.to_path_buf()]) {
            return Err(escapes());
        }
        return Ok(fully);
    }
    // Pathname platforms: re-resolve and require the same inode.
    let by_path = std::fs::canonicalize(path_to_recheck).map_err(io_error)?;
    if !is_allowed_desktop_path(&by_path, &[resolved_home.to_path_buf()]) {
        return Err(escapes());
    }
    let verify = open_directory(&by_path)?;
    let verified = verify.metadata().map_err(io_error)?;
    if !verified.is_dir() || dev_ino(&verified) != dev_ino(&after) {
        return Err(escapes());
    }
    Ok(by_path)
}

/// Remove the directory this walk created, only while the name
/// still denotes the inode that was created.
#[cfg(unix)]
fn remove_created_dir(parent: &File, name: &str, identity: (u64, u64)) {
    if let Ok(present) = open_dir_at(parent, name)
        && let Ok(meta) = present.metadata()
        && dev_ino(&meta) == identity
    {
        drop(present);
        let _ = rmdir_at(parent, name);
    }
}

/// Resolve a workspace path inside `home` (TS
/// `localWorkspaceTarget`). With `must_exist` the target must
/// already be there and resolves to its real path; otherwise
/// the parent folders are created inside the walk and the
/// final path is returned uncreated.
pub fn local_workspace_target(
    home: &Path,
    relative: &str,
    must_exist: bool,
) -> Result<PathBuf, SandboxError> {
    #[cfg(not(unix))]
    {
        let _ = (home, relative, must_exist);
        Err(escapes())
    }
    #[cfg(unix)]
    local_workspace_target_unix(home, relative, must_exist)
}

#[cfg(unix)]
fn local_workspace_target_unix(
    home: &Path,
    relative: &str,
    must_exist: bool,
) -> Result<PathBuf, SandboxError> {
    let normalized = normalize_workspace_path(relative)?;
    let candidate = absolute_path(&home.join(&normalized));
    if !is_allowed_desktop_path(&candidate, &[home.to_path_buf()]) {
        return Err(escapes());
    }
    let resolved_home = std::fs::canonicalize(home).map_err(io_error)?;
    if must_exist {
        let resolved = std::fs::canonicalize(&candidate).map_err(io_error)?;
        if !is_allowed_desktop_path(&resolved, &[resolved_home]) {
            return Err(escapes());
        }
        return Ok(resolved);
    }
    // Walk/create parents from a held directory fd so a swap of
    // an ancestor pathname cannot redirect a create outside
    // the workspace between validation and creation.
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let mut current = resolved_home.clone();
    let mut parent_handle = open_directory(&current)?;
    if segments.is_empty() {
        return Ok(current);
    }
    for segment in &segments[..segments.len() - 1] {
        // Re-bind the held parent immediately before creating,
        // so a swap cannot redirect the mkdir either.
        current = assert_contained_directory(&parent_handle, &current, &resolved_home, None)?;
        let mut created: Option<(u64, u64)> = None;
        match mkdir_at(&parent_handle, segment) {
            Ok(()) => {
                if let Ok(meta) = std::fs::symlink_metadata(current.join(segment))
                    && meta.is_dir()
                {
                    created = Some(dev_ino(&meta));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(error)),
        }
        let attempt = (|| -> Result<(PathBuf, File), SandboxError> {
            let next_path = current.join(segment);
            let resolved = std::fs::canonicalize(&next_path).map_err(io_error)?;
            let before = std::fs::metadata(&resolved).map_err(io_error)?;
            if !is_allowed_desktop_path(&resolved, std::slice::from_ref(&resolved_home))
                || !before.is_dir()
            {
                return Err(escapes());
            }
            let next_handle = open_directory(&resolved)?;
            // Re-resolve after open so a swap cannot leave us
            // trusting an outside directory under an inside path.
            let bound = assert_contained_directory(
                &next_handle,
                &next_path,
                &resolved_home,
                Some(dev_ino(&before)),
            )?;
            Ok((bound, next_handle))
        })();
        match attempt {
            Ok((resolved, next_handle)) => {
                current = resolved;
                parent_handle = next_handle;
            }
            Err(error) => {
                if let Some(identity) = created {
                    remove_created_dir(&parent_handle, segment, identity);
                }
                return Err(error);
            }
        }
    }
    Ok(current.join(segments[segments.len() - 1]))
}

#[cfg(unix)]
fn assert_contained_file(
    handle: &File,
    resolved_home: &Path,
    parent_handle: &File,
    parent_path: &Path,
    child_name: &str,
) -> Result<(), SandboxError> {
    let opened = handle.metadata().map_err(io_error)?;
    if !opened.is_file() || opened.nlink() != 1 {
        return Err(escapes());
    }
    if let Some(resolved) = realpath_from_fd(handle) {
        let named = std::fs::symlink_metadata(&resolved).map_err(io_error)?;
        if named.file_type().is_symlink()
            || !named.is_file()
            || dev_ino(&named) != dev_ino(&opened)
            || named.nlink() != 1
            || !is_allowed_desktop_path(&resolved, &[resolved_home.to_path_buf()])
        {
            return Err(escapes());
        }
        let fully = std::fs::canonicalize(&resolved).map_err(io_error)?;
        if !is_allowed_desktop_path(&fully, &[resolved_home.to_path_buf()]) {
            return Err(escapes());
        }
        return Ok(());
    }
    // Pathname platforms: the parent path must still name the
    // held parent inode, and re-opening the child through it
    // must yield the same file.
    let parent_opened = parent_handle.metadata().map_err(io_error)?;
    let parent_now = std::fs::metadata(parent_path).map_err(io_error)?;
    if !parent_now.is_dir() || dev_ino(&parent_now) != dev_ino(&parent_opened) {
        return Err(escapes());
    }
    let parent_real = std::fs::canonicalize(parent_path).map_err(io_error)?;
    if !is_allowed_desktop_path(&parent_real, &[resolved_home.to_path_buf()]) {
        return Err(escapes());
    }
    let verify_path = parent_real.join(child_name);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let verify = options.open(&verify_path).map_err(io_error)?;
    let verified = verify.metadata().map_err(io_error)?;
    let named = std::fs::symlink_metadata(&verify_path).map_err(io_error)?;
    // Re-stat the write handle last, so a hard link planted
    // during verify cannot pose as the contained file.
    let again = handle.metadata().map_err(io_error)?;
    if !verified.is_file()
        || !named.is_file()
        || named.file_type().is_symlink()
        || dev_ino(&verified) != dev_ino(&opened)
        || dev_ino(&named) != dev_ino(&opened)
        || verified.nlink() != 1
        || named.nlink() != 1
        || dev_ino(&again) != dev_ino(&opened)
        || again.nlink() != 1
    {
        return Err(escapes());
    }
    Ok(())
}

/// Open (or exclusively create) one workspace file under a
/// held parent handle, verified against its pathname, without
/// truncating it (TS `openContainedWorkspaceFile`). The caller
/// cuts and writes only once this returns.
#[cfg(unix)]
fn open_contained_workspace_file(
    home: &Path,
    target: &Path,
    mode: u32,
) -> Result<File, SandboxError> {
    let resolved_home = std::fs::canonicalize(home).map_err(io_error)?;
    let parent_path = target.parent().ok_or_else(escapes)?;
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(escapes)?;
    if name.is_empty() || name == "." || name == ".." {
        return Err(escapes());
    }
    let parent_real = std::fs::canonicalize(parent_path).map_err(io_error)?;
    if !is_allowed_desktop_path(&parent_real, std::slice::from_ref(&resolved_home)) {
        return Err(escapes());
    }
    let parent_before = std::fs::metadata(&parent_real).map_err(io_error)?;
    let parent_handle = open_directory(&parent_real)?;
    // Bind the parent handle to a still-contained realpath.
    let contained_parent = assert_contained_directory(
        &parent_handle,
        &parent_real,
        &resolved_home,
        Some(dev_ino(&parent_before)),
    )?;
    let opened_path = contained_parent.join(name);
    // Opening without O_TRUNC makes following a final link
    // non-destructive; the checks below refuse it anyway.
    let mut options = OpenOptions::new();
    options
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut created = false;
    let handle = match options.open(&opened_path) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut create = OpenOptions::new();
            create
                .write(true)
                .create_new(true)
                .mode(mode)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            created = true;
            create.open(&opened_path).map_err(io_error)?
        }
        Err(error) => return Err(io_error(error)),
    };
    let checked = (|| -> Result<(), SandboxError> {
        let opened = handle.metadata().map_err(io_error)?;
        let named = std::fs::symlink_metadata(&opened_path).map_err(io_error)?;
        if !opened.is_file()
            || !named.is_file()
            || named.file_type().is_symlink()
            || dev_ino(&opened) != dev_ino(&named)
            || opened.nlink() != 1
            || named.nlink() != 1
        {
            return Err(escapes());
        }
        assert_contained_file(
            &handle,
            &resolved_home,
            &parent_handle,
            &contained_parent,
            name,
        )
    })();
    if let Err(error) = checked {
        if created {
            // Only unlink if the path still names the inode
            // this call created.
            let created_meta = handle.metadata().ok();
            drop(handle);
            if let Some(created_meta) = created_meta
                && let Ok(present) = std::fs::symlink_metadata(&opened_path)
                && dev_ino(&present) == dev_ino(&created_meta)
            {
                let _ = std::fs::remove_file(&opened_path);
            }
        }
        return Err(error);
    }
    Ok(handle)
}

/// Write one workspace file inside the home (TS `writeFile`):
/// opened and checked contained first, cut second, filled
/// third; executables end mode 700.
pub fn write_workspace_file(
    home: &Path,
    target: &Path,
    content: &[u8],
    executable: bool,
) -> Result<(), SandboxError> {
    #[cfg(not(unix))]
    {
        let _ = (home, target, content, executable);
        Err(escapes())
    }
    #[cfg(unix)]
    {
        let mut handle =
            open_contained_workspace_file(home, target, if executable { 0o700 } else { 0o600 })?;
        handle.set_len(0).map_err(io_error)?;
        handle.seek(SeekFrom::Start(0)).map_err(io_error)?;
        handle.write_all(content).map_err(io_error)?;
        if executable {
            handle
                .set_permissions(std::fs::Permissions::from_mode(0o700))
                .map_err(io_error)?;
        }
        Ok(())
    }
}

/// Read one workspace file, refusing over `max_bytes` by size
/// before its bytes are read.
pub fn read_workspace_file(target: &Path, max_bytes: Option<u64>) -> Result<Vec<u8>, SandboxError> {
    let info = std::fs::metadata(target).map_err(io_error)?;
    if let Some(max) = max_bytes
        && info.len() > max
    {
        return Err(SandboxError::FileTooLarge { max_bytes: max });
    }
    std::fs::read(target).map_err(io_error)
}

const CACHE_DIRECTORY_TAG: &str = "CACHEDIR.TAG";
const CACHE_DIRECTORY_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
const MAX_CACHE_DIRECTORY_TAG_BYTES: u64 = 1024;

/// True when `directory` holds a cache directory tag (TS
/// `isTaggedCacheDirectory`): a symlinked tag is not followed,
/// and a pipe named like one cannot block the read.
#[cfg(unix)]
pub fn is_tagged_cache_directory(directory: &Path) -> bool {
    let tag = directory.join(CACHE_DIRECTORY_TAG);
    let Ok(info) = std::fs::symlink_metadata(&tag) else {
        return false;
    };
    if !info.file_type().is_file() || info.len() >= MAX_CACHE_DIRECTORY_TAG_BYTES {
        return false;
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let Ok(mut handle) = options.open(&tag) else {
        return false;
    };
    let expected = CACHE_DIRECTORY_SIGNATURE.as_bytes();
    let mut buffer = vec![0u8; expected.len()];
    handle.read_exact(&mut buffer).is_ok() && buffer == expected
}

#[cfg(not(unix))]
pub fn is_tagged_cache_directory(_directory: &Path) -> bool {
    false
}

/// Every kept file of the workspace, in walk order (TS
/// `walkDesktopWorkspace`): links that dangle or leave the
/// workspace are left out, skipped names never descend, and a
/// cache-tagged folder is left whole.
pub fn walk_desktop_workspace(
    home: &Path,
    directory: &str,
    max_file_bytes: Option<u64>,
) -> Result<Vec<PortableFile>, SandboxError> {
    let mut out = Vec::new();
    walk_into(home, directory, max_file_bytes, &mut out)?;
    Ok(out)
}

fn walk_into(
    home: &Path,
    directory: &str,
    max_file_bytes: Option<u64>,
    out: &mut Vec<PortableFile>,
) -> Result<(), SandboxError> {
    let target = local_workspace_target(home, directory, true)?;
    let entries = std::fs::read_dir(&target).map_err(io_error)?;
    for entry in entries {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let joined = if directory.is_empty() {
            name.clone()
        } else {
            format!("{directory}/{name}")
        };
        let relative = normalize_workspace_path(&joined)?;
        // A link that dangles or leaves the workspace is out.
        let Ok(child) = local_workspace_target(home, &relative, true) else {
            continue;
        };
        let info = std::fs::metadata(&child).map_err(io_error)?;
        if should_skip_portable_workspace_file(&relative, info.is_dir()) {
            continue;
        }
        if info.is_dir() {
            if !is_tagged_cache_directory(&child) {
                walk_into(home, &relative, max_file_bytes, out)?;
            }
        } else if info.is_file() {
            if let Some(max) = max_file_bytes
                && info.len() > max
            {
                return Err(SandboxError::FileTooLarge { max_bytes: max });
            }
            #[cfg(unix)]
            let executable = info.mode() & 0o100 != 0;
            #[cfg(not(unix))]
            let executable = false;
            out.push(PortableFile {
                path: relative,
                content: std::fs::read(&child).map_err(io_error)?,
                executable,
            });
        }
    }
    Ok(())
}

/// Remove named children of a workspace folder (TS
/// `desktop-workspace-cleanup.ts`, native): the held parent is
/// verified by device and inode before anything is touched,
/// each descent re-verifies, links are unlinked not followed,
/// and a folder on another device stops the removal. The
/// caller matched `identity` from its own listing. Removal
/// stops at `deadline` or when the caller's signal fires.
#[cfg(unix)]
pub fn remove_owned_workspace_children(
    parent: &Path,
    names: &[String],
    identity: (u64, u64),
    signal: &AbortSignal,
    deadline: std::time::Instant,
) -> Result<(), SandboxError> {
    let handle = open_directory(parent)?;
    let opened = handle.metadata().map_err(io_error)?;
    if dev_ino(&opened) != identity {
        return Err(SandboxError::Other("directory changed".to_owned()));
    }
    for name in names {
        check_cleanup(signal, deadline)?;
        remove_child(&handle, parent, name, dev_ino(&opened), signal, deadline)?;
    }
    Ok(())
}

#[cfg(unix)]
fn check_cleanup(signal: &AbortSignal, deadline: std::time::Instant) -> Result<(), SandboxError> {
    if signal.is_aborted() {
        return Err(SandboxError::Other("aborted".to_owned()));
    }
    if std::time::Instant::now() > deadline {
        return Err(SandboxError::Other("cleanup timed out".to_owned()));
    }
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn remove_child(
    parent: &File,
    parent_path: &Path,
    name: &str,
    parent_identity: (u64, u64),
    signal: &AbortSignal,
    deadline: std::time::Instant,
) -> Result<(), SandboxError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(SandboxError::Other("invalid child".to_owned()));
    }
    let child_path = parent_path.join(name);
    let child_meta = match std::fs::symlink_metadata(&child_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(error)),
    };
    if child_meta.file_type().is_symlink() || !child_meta.is_dir() {
        return match unlink_at(parent, name) {
            Ok(()) => Ok(()),
            Err(SandboxError::FileNotFound) => Ok(()),
            Err(error) => Err(error),
        };
    }
    if child_meta.dev() != parent_identity.0 {
        return Err(SandboxError::Other("workspace mount boundary".to_owned()));
    }
    let child = open_dir_at(parent, name)?;
    let held = child.metadata().map_err(io_error)?;
    if dev_ino(&held) != dev_ino(&child_meta) {
        return Err(SandboxError::Other("directory changed".to_owned()));
    }
    if held.permissions().mode() & 0o200 == 0 {
        let _ = child.set_permissions(std::fs::Permissions::from_mode(
            (held.permissions().mode() & 0o7777) | 0o700,
        ));
    }
    let entries: Vec<String> = std::fs::read_dir(&child_path)
        .map_err(io_error)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()
        .map_err(io_error)?;
    for entry_name in &entries {
        check_cleanup(signal, deadline)?;
        remove_child(
            &child,
            &child_path,
            entry_name,
            dev_ino(&held),
            signal,
            deadline,
        )?;
    }
    let parent_now = parent.metadata().map_err(io_error)?;
    if dev_ino(&parent_now) != parent_identity {
        return Err(SandboxError::Other("directory changed".to_owned()));
    }
    let current = std::fs::symlink_metadata(&child_path).map_err(io_error)?;
    if dev_ino(&current) != dev_ino(&child_meta) || current.file_type().is_symlink() {
        return Err(SandboxError::Other("directory changed".to_owned()));
    }
    rmdir_at(parent, name)
}

#[cfg(not(unix))]
pub fn remove_owned_workspace_children(
    _parent: &Path,
    _names: &[String],
    _identity: (u64, u64),
    _signal: &AbortSignal,
    _deadline: std::time::Instant,
) -> Result<(), SandboxError> {
    Err(escapes())
}
