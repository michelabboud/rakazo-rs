//! Path containment (TS `safeJoin` and friends): every
//! path a home operation touches is resolved and must
//! stay below the home after links are followed.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use super::HomeError;

/// A home key is one path part (TS `botDir`): not empty,
/// not `.` or `..`, no separator. Otherwise the TS error.
pub fn validate_home_key(home_key: &str) -> Result<(), HomeError> {
    if home_key.is_empty()
        || home_key == "."
        || home_key == ".."
        || home_key.contains('/')
        || home_key.contains('\\')
    {
        return Err(HomeError::InvalidKey);
    }
    Ok(())
}

pub(crate) fn is_missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

pub(crate) fn is_loop(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ELOOP)
}

pub(crate) fn path_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Lexical containment (TS `isContained`): the candidate
/// is the root or below it.
pub fn is_contained(root: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(root).is_ok()
}

pub(crate) fn assert_contained(root: &Path, candidate: &Path) -> Result<(), HomeError> {
    if is_contained(root, candidate) {
        Ok(())
    } else {
        Err(HomeError::Escapes)
    }
}

/// `path.resolve(base, rel)` without touching the disk:
/// `.` and empty segments drop, `..` pops lexically.
pub(crate) fn resolve_lexical(base: &Path, rel: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::CurDir => {}
            _ => out.push(comp.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    for segment in rel.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Joins `rel` below `root` and refuses escapes (TS
/// `safeJoin`). Leading slashes in `rel` are stripped.
pub(crate) fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, HomeError> {
    let lexical_root = lexical_absolute(root);
    let resolved = resolve_lexical(&lexical_root, rel.trim_start_matches('/'));
    assert_contained(&lexical_root, &resolved)?;
    Ok(resolved)
}

/// The lexical absolute form of `path` (no symlink or
/// `..` resolution beyond component normalisation).
pub(crate) fn lexical_absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_components(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_components(&cwd.join(path))
    }
}

fn normalize_components(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// The resolved (root, full) pair for an existing path
/// below `root` (TS `containedExistingPath`).
pub(crate) fn contained_existing_path(
    root: &Path,
    rel: &str,
) -> Result<(PathBuf, PathBuf), HomeError> {
    std::fs::create_dir_all(root)?;
    let resolved_root = root.canonicalize()?;
    let full = safe_join(&resolved_root, rel)?.canonicalize()?;
    assert_contained(&resolved_root, &full)?;
    Ok((resolved_root, full))
}

/// Resolves or creates each segment of `candidate` below
/// `root`, refusing links out (TS `ensureContainedDirectory`).
pub(crate) fn ensure_contained_directory(
    root: &Path,
    candidate: &Path,
) -> Result<PathBuf, HomeError> {
    std::fs::create_dir_all(root)?;
    let lexical_root = lexical_absolute(root);
    let lexical_candidate = lexical_absolute(candidate);
    assert_contained(&lexical_root, &lexical_candidate)?;
    let resolved_root = root.canonicalize()?;
    let relative = lexical_candidate
        .strip_prefix(&lexical_root)
        .expect("checked above")
        .to_path_buf();
    let mut current = resolved_root.clone();
    for segment in relative.components() {
        let Component::Normal(name) = segment else {
            continue;
        };
        let next = current.join(name);
        match next.canonicalize() {
            Ok(resolved) => current = resolved,
            Err(error) if is_missing(&error) => {
                // A concurrent request can make the folder first; a
                // dangling link still fails canonicalize.
                match std::fs::create_dir(&next) {
                    Ok(()) => {}
                    Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(failure) => return Err(failure.into()),
                }
                current = next.canonicalize()?;
            }
            Err(error) => return Err(error.into()),
        }
        assert_contained(&resolved_root, &current)?;
        if !current.is_dir() {
            return Err(HomeError::NotDirectory);
        }
    }
    Ok(current)
}

/// Both paths resolved, candidate still contained (TS
/// `containedTarget`).
pub(crate) fn contained_target(root: &Path, candidate: &Path) -> Result<PathBuf, HomeError> {
    let resolved_root = root.canonicalize()?;
    let resolved_target = candidate.canonicalize()?;
    assert_contained(&resolved_root, &resolved_target)?;
    Ok(resolved_target)
}

/// The write target for `rel` below `root` (TS
/// `containedWritePath`): parents are created contained;
/// a missing final file is allowed, an escaping link is not.
pub(crate) fn contained_write_path(root: &Path, rel: &str) -> Result<PathBuf, HomeError> {
    std::fs::create_dir_all(root)?;
    let candidate = safe_join(root, rel)?;
    let parent = candidate.parent().expect("joined path has a parent");
    let resolved_parent = ensure_contained_directory(root, parent)?;
    let name = candidate.file_name().expect("joined path has a name");
    let target = resolved_parent.join(name);
    match contained_target(root, &target) {
        Ok(resolved) => Ok(resolved),
        Err(HomeError::Io(error)) if is_missing(&error) => Ok(target),
        Err(other) => Err(other),
    }
}

/// Whether the candidate's first segment below `root` is
/// hidden (dot-prefixed) (TS `isHiddenTopEntry`).
pub(crate) fn is_hidden_top_entry(root: &Path, candidate: &Path) -> bool {
    match candidate.strip_prefix(root) {
        Ok(relative) => relative
            .components()
            .next()
            .is_some_and(|c| c.as_os_str().to_string_lossy().starts_with('.')),
        Err(_) => false,
    }
}

/// Resolves the opened object, never the pathname used to
/// open it (TS `fileHandlePath` on Linux): the kernel's
/// path for the descriptor, kept even if an ancestor has
/// since been replaced.
pub(crate) fn file_handle_path(file: &File) -> Result<PathBuf, HomeError> {
    use std::os::fd::AsRawFd;
    let link = format!("/proc/self/fd/{}", file.as_raw_fd());
    Ok(std::fs::read_link(&link)?)
}

/// Opens for reading without following a final link
/// (TS `O_RDONLY | O_NOFOLLOW`, plus `O_NONBLOCK` where
/// the traversal reader uses one).
pub(crate) fn open_read_no_follow(
    path: &Path,
    nonblocking: bool,
) -> Result<File, HomeError> {
    let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW;
    if nonblocking {
        flags |= libc::O_NONBLOCK;
    }
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?)
}

/// Opens for writing, creating or truncating, without
/// following a final link (TS `writeFile` flags, mode 666).
pub(crate) fn open_write_no_follow(path: &Path) -> Result<File, HomeError> {
    Ok(OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o666)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

/// Opens a directory for reading without following links
/// (TS `makeWritable`'s handle).
pub(crate) fn open_dir_no_follow(path: &Path) -> Result<File, HomeError> {
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?)
}

/// Deletes one folder in a home (TS
/// `removeContainedDirectory`): a symlinked parent is
/// refused, a final symlink is unlinked.
pub(crate) fn remove_contained_directory(
    root: &Path,
    parent: &str,
    name: &str,
) -> Result<bool, HomeError> {
    let target = root.join(parent).join(name);
    let info = match std::fs::symlink_metadata(&target) {
        Ok(info) => info,
        Err(error) if is_missing(&error) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let parent_path = target.parent().expect("joined path has a parent");
    let parent_info = match std::fs::symlink_metadata(parent_path) {
        Ok(info) => info,
        Err(error) if is_missing(&error) => return Err(HomeError::FolderEscapes),
        Err(error) => return Err(error.into()),
    };
    if parent_info.file_type().is_symlink() || !parent_info.is_dir() {
        return Err(HomeError::FolderEscapes);
    }
    if info.file_type().is_symlink() {
        std::fs::remove_file(&target)?;
        return Ok(true);
    }
    let resolved_root = root.canonicalize()?;
    let resolved_target = target.canonicalize()?;
    let escape = || HomeError::FolderEscapes;
    if resolved_target.parent() != Some(resolved_root.join(parent).as_path())
        || resolved_target.file_name().map(|n| n.to_string_lossy()) != Some(name.into())
    {
        return Err(escape());
    }
    let relative = resolved_target
        .strip_prefix(&resolved_root)
        .map_err(|_| escape())?;
    let relative_text = relative.to_string_lossy();
    if relative_text.is_empty() || relative_text.starts_with("..") {
        return Err(escape());
    }
    super::walk::remove_tree(&resolved_target)?;
    Ok(true)
}
