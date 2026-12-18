//! Home traversal (TS `walkFiles`, `copyDir`, and the
//! containment-checked readers and removers): walks in
//! name order, follows only links that stay inside the
//! captured root, and checks the opened descriptor
//! against that root before reading a byte.

use std::collections::HashSet;
use std::fs::DirEntry;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::HomeError;
use super::paths::{
    assert_contained, file_handle_path, is_contained, is_hidden_top_entry, is_missing,
    is_loop, open_dir_no_follow, open_read_no_follow,
};
use super::policy::{is_tagged_cache_directory, should_skip_portable_workspace_file};
use super::{ExportOptions, PortableFile};

/// Resolves `candidate` and asserts it stays below the
/// captured `root` (TS `traversalTarget`).
pub(crate) fn traversal_target(root: &Path, candidate: &Path) -> Result<PathBuf, HomeError> {
    let resolved = candidate.canonicalize()?;
    assert_contained(root, &resolved)?;
    Ok(resolved)
}

/// Entries of `dir` in name order; names that are not
/// UTF-8 are skipped and logged.
pub(crate) fn sorted_entries(dir: &Path) -> Result<Vec<(String, DirEntry)>, HomeError> {
    let mut entries: Vec<(String, DirEntry)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        match entry.file_name().into_string() {
            Ok(name) => entries.push((name, entry)),
            Err(name) => {
                tracing::warn!(name = ?name, "skipping non-UTF-8 home entry name");
            }
        }
    }
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    Ok(entries)
}

/// The path of `path` below `root` with `/` separators.
fn relative_posix(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) => relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

enum TraversalRead {
    File { content: Vec<u8>, mode: u32 },
    Exceeded(u64),
}

/// Reads one file with the traversal checks (TS
/// `readTraversalFile`): no-follow open, descriptor
/// containment against the captured root, hidden check,
/// and the inclusive byte limit.
fn read_traversal_file(
    root: &Path,
    full: &Path,
    opts: &ExportOptions<'_>,
) -> Result<TraversalRead, HomeError> {
    let mut handle = open_read_no_follow(full, true)?;
    let info = handle.metadata()?;
    if !info.is_file() {
        return Err(HomeError::NotRegularFile);
    }
    // O_NOFOLLOW only protects the final component. A
    // parent can be swapped during open and restored
    // before any pathname recheck; check the actual
    // opened object against the root captured once for
    // the entire traversal.
    let opened = file_handle_path(&handle)?;
    assert_contained(root, &opened)?;
    if opts.skip_hidden && is_hidden_top_entry(root, &opened) {
        return Err(HomeError::HiddenEntry);
    }
    let mode = info.permissions().mode();
    let Some(max) = opts.max_file_bytes else {
        let mut content = Vec::new();
        handle.read_to_end(&mut content)?;
        return Ok(TraversalRead::File { content, mode });
    };
    if info.len() > max {
        return Ok(TraversalRead::Exceeded(info.len()));
    }
    // The end offset is inclusive: read at most one byte
    // beyond the limit to detect growth.
    let mut content = Vec::new();
    handle.take(max + 1).read_to_end(&mut content)?;
    if content.len() as u64 > max {
        return Ok(TraversalRead::Exceeded(content.len() as u64));
    }
    Ok(TraversalRead::File { content, mode })
}

/// Copies one file in bounded chunks with the same
/// containment checks (TS `copyTraversalFile`), keeping
/// the source mode's permission bits.
fn copy_traversal_file(root: &Path, full: &Path, to: &Path) -> Result<(), HomeError> {
    let mut handle = open_read_no_follow(full, true)?;
    let info = handle.metadata()?;
    if !info.is_file() {
        return Err(HomeError::NotRegularFile);
    }
    assert_contained(root, &file_handle_path(&handle)?)?;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(info.permissions().mode() & 0o777)
        .open(to)?;
    std::io::copy(&mut handle, &mut out)?;
    out.flush()?;
    Ok(())
}

/// Copies a tree below `src` into `dest`, skipping what
/// the save policy excludes (TS `copyDir`).
pub(crate) fn copy_dir(src: &Path, dest: &Path) -> Result<(), HomeError> {
    let root = src.canonicalize()?;
    let mut visited = HashSet::new();
    copy_dir_inner(src, dest, &root, &mut visited)
}

fn copy_dir_inner(
    src: &Path,
    dest: &Path,
    root: &Path,
    visited: &mut HashSet<PathBuf>,
) -> Result<(), HomeError> {
    // A source that vanished or escapes the captured
    // root copies nothing.
    let Ok(current) = traversal_target(root, src) else {
        return Ok(());
    };
    if !visited.insert(current.clone()) {
        return Ok(());
    }
    std::fs::create_dir_all(dest)?;
    let entries = match sorted_entries(&current) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for (name, _entry) in entries {
        let from = match traversal_target(root, &current.join(&name)) {
            Ok(from) => from,
            Err(_) => continue,
        };
        let to = dest.join(&name);
        let info = std::fs::metadata(&from)?;
        let is_dir = info.is_dir();
        let relative = relative_posix(root, &current.join(&name));
        if should_skip_portable_workspace_file(&relative, is_dir)
            || (is_dir && is_tagged_cache_directory(&from))
        {
            continue;
        }
        if is_dir {
            copy_dir_inner(&from, &to, root, visited)?;
        } else if info.is_file() {
            copy_traversal_file(root, &from, &to)?;
        }
    }
    Ok(())
}

/// Resolves for export: missing and looping paths yield
/// nothing, other failures propagate (TS `resolveExportPath`).
pub(crate) fn resolve_export_path(candidate: &Path) -> Result<Option<PathBuf>, HomeError> {
    match candidate.canonicalize() {
        Ok(resolved) => Ok(Some(resolved)),
        Err(error) if is_missing(&error) || is_loop(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn export_target(
    root: &Path,
    candidate: &Path,
    skip_hidden: bool,
) -> Result<Option<PathBuf>, HomeError> {
    let Some(resolved) = resolve_export_path(candidate)? else {
        return Ok(None);
    };
    if !is_contained(root, &resolved) {
        return Ok(None);
    }
    if skip_hidden && is_hidden_top_entry(root, &resolved) {
        return Ok(None);
    }
    Ok(Some(resolved))
}

/// Walks the export tree (TS `walkFiles`): name order,
/// each directory once, policy exclusions applied.
pub(crate) fn walk_files(
    root: &Path,
    opts: &ExportOptions<'_>,
) -> Result<Vec<PortableFile>, HomeError> {
    let mut visited = HashSet::new();
    let mut out = Vec::new();
    walk_into(root, root, opts, "", &mut visited, &mut out)?;
    Ok(out)
}

fn walk_into(
    root: &Path,
    current: &Path,
    opts: &ExportOptions<'_>,
    output_path: &str,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<PortableFile>,
) -> Result<(), HomeError> {
    let Some(resolved) = export_target(root, current, opts.skip_hidden)? else {
        return Ok(());
    };
    if !visited.insert(resolved.clone()) {
        return Ok(());
    }
    for (name, _entry) in sorted_entries(&resolved)? {
        let portable = if output_path.is_empty() {
            name.clone()
        } else {
            format!("{output_path}/{name}")
        };
        if opts.skip_hidden && portable.starts_with('.') {
            continue;
        }
        let Some(full) = export_target(root, &resolved.join(&name), opts.skip_hidden)? else {
            continue;
        };
        let info = std::fs::metadata(&full)?;
        if should_skip_portable_workspace_file(&portable, info.is_dir()) {
            continue;
        }
        if info.is_dir() {
            if is_tagged_cache_directory(&full) {
                continue;
            }
            walk_into(root, &full, opts, &portable, visited, out)?;
        } else if info.is_file() {
            match read_traversal_file(root, &full, opts)? {
                TraversalRead::Exceeded(size) => {
                    if let Some(callback) = opts.on_oversized {
                        callback(size);
                    }
                }
                TraversalRead::File { content, mode } => {
                    out.push(PortableFile {
                        path: portable,
                        content,
                        executable: mode & 0o100 != 0,
                    });
                }
            }
        }
    }
    Ok(())
}

/// Deletes a directory tree, including read-only
/// directories whose owner can change them (TS
/// `removeTree`): on a permission failure the tree is
/// made writable first and the removal retried.
pub(crate) fn remove_tree(target: &Path) -> Result<(), HomeError> {
    let info = match std::fs::symlink_metadata(target) {
        Ok(info) => info,
        Err(error) if is_missing(&error) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !info.is_dir() || info.file_type().is_symlink() {
        match std::fs::remove_file(target) {
            Ok(()) => return Ok(()),
            Err(error) if is_missing(&error) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
    match std::fs::remove_dir_all(target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            make_writable(target)?;
            match std::fs::remove_dir_all(target) {
                Ok(()) => Ok(()),
                Err(error) if is_missing(&error) => Ok(()),
                Err(error) => Err(error.into()),
            }
        }
        Err(error) if is_missing(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Gives owner-write to read-only directories in the
/// tree (TS `makeWritable`). Only directories whose
/// opened handle is still inside the tree are changed;
/// a parent swapped for a link during the walk stops it.
fn make_writable(directory: &Path) -> Result<(), HomeError> {
    let mut tree: Option<PathBuf> = None;
    make_writable_inner(directory, &mut tree)
}

fn make_writable_inner(
    directory: &Path,
    tree: &mut Option<PathBuf>,
) -> Result<(), HomeError> {
    let handle = open_dir_no_follow(directory)?;
    let opened = file_handle_path(&handle)?;
    let root = tree.get_or_insert_with(|| opened.clone());
    assert_contained(root, &opened)?;
    let mode = handle.metadata()?.permissions().mode();
    if mode & 0o200 == 0 {
        let widened = std::fs::Permissions::from_mode((mode & 0o7777) | 0o700);
        handle.set_permissions(widened)?;
    }
    drop(handle);
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            make_writable_inner(&entry.path(), tree)?;
        }
    }
    Ok(())
}

/// Prunes policy-excluded entries from a staged tree
/// being moved into place (TS `removeExcludedStagedEntries`).
/// Only private save staging is pruned; mounted homes
/// are never cleaned by a save.
pub(crate) fn remove_excluded_staged_entries(root: &Path) -> Result<(), HomeError> {
    remove_excluded_inner(root, root)
}

fn remove_excluded_inner(root: &Path, directory: &Path) -> Result<(), HomeError> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let _name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(name) => {
                tracing::warn!(name = ?name, "skipping non-UTF-8 staged entry name");
                continue;
            }
        };
        let full = entry.path();
        let relative = relative_posix(root, &full);
        let file_type = entry.file_type()?;
        let is_dir = file_type.is_dir();
        if should_skip_portable_workspace_file(&relative, is_dir)
            || (is_dir && is_tagged_cache_directory(&full))
        {
            if is_dir && !file_type.is_symlink() {
                std::fs::remove_dir_all(&full)?;
            } else {
                std::fs::remove_file(&full)?;
            }
        } else if is_dir {
            remove_excluded_inner(root, &full)?;
        }
    }
    Ok(())
}
