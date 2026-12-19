//! A home as one byte stream (TS `home-archive.ts`), so a
//! revision is a single stored object however many files it
//! holds. The format has only two entry kinds, directories
//! and regular files, so links, devices and other special
//! files cannot be expressed, let alone restored:
//!
//! ```text
//! magic "RKZH\x01"
//! entry*: kind u8 (1 dir, 2 file) | path length u16 | UTF-8 path
//!         files add: mode u16 (permission bits) | size u64 | bytes
//! end:    kind u8 0
//! ```
//!
//! Paths are relative, use `/`, and have no empty, `.` or
//! `..` segments. Unpacking checks all of this again, plus
//! duplicate entries, sizes and counts, because file names
//! and contents are written by bots. Packing runs
//! synchronously into a sink (callers bridge it onto a
//! stream); unpacking pulls chunks from a source.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::HomeError;
use super::paths::{file_handle_path, is_contained};
use super::policy::{
    WorkspaceExportLimits, is_tagged_cache_directory, should_skip_portable_workspace_file,
};

const MAGIC: &[u8; 5] = b"RKZH\x01";
const END: u8 = 0;
const DIRECTORY: u8 = 1;
const FILE: u8 = 2;
const READ_CHUNK: usize = 1024 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const MAX_SEGMENT_BYTES: usize = 255;

/// Read bounds for an archive (TS `HomeArchiveLimits`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HomeArchiveLimits {
    /// Total file bytes in one home.
    pub max_bytes: u64,
    /// Files and directories in one home.
    pub max_entries: u64,
}

/// Read bounds retain compatibility with homes saved before
/// the save limit was lowered.
pub const DEFAULT_HOME_ARCHIVE_LIMITS: HomeArchiveLimits = HomeArchiveLimits {
    max_bytes: 100 * 1024 * 1024 * 1024,
    max_entries: 2_000_000,
};

/// What a checked archive held (TS `checkHomeArchive`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveCounts {
    pub entries: u64,
    pub bytes: u64,
}

/// A pull source of archive chunks for unpacking and
/// checking: `Ok(None)` at the end.
pub trait ArchiveSource {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, HomeError>;
}

/// A relative path made only of ordinary segments. Windows
/// also separates on `\` and drops trailing dots and spaces
/// from a name, so there a segment made only of those reads
/// as `.` or `..`. `windows` is a parameter so both rules
/// are testable on any host.
pub fn is_archive_path_on(relative: &str, windows: bool) -> bool {
    if relative.is_empty() || relative.len() > MAX_PATH_BYTES || relative.contains('\0') {
        return false;
    }
    let mut segments: Box<dyn Iterator<Item = &str>> = if windows {
        Box::new(relative.split(['/', '\\']))
    } else {
        Box::new(relative.split('/'))
    };
    segments.all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && !(windows && segment.bytes().all(|b| b == b'.' || b == b' '))
            && segment.len() <= MAX_SEGMENT_BYTES
    })
}

/// [`is_archive_path_on`] for this host's separator.
pub fn is_archive_path(relative: &str) -> bool {
    is_archive_path_on(relative, false)
}

#[derive(Default)]
struct Counts {
    bytes: u128,
    entries: u64,
    files: u64,
}

fn count_entry(
    counts: &mut Counts,
    bytes: u64,
    limits: HomeArchiveLimits,
) -> Result<(), HomeError> {
    counts.entries += 1;
    counts.bytes += u128::from(bytes);
    if counts.entries > limits.max_entries {
        return Err(HomeError::TooLargeFiles);
    }
    if counts.bytes > u128::from(limits.max_bytes) {
        return Err(HomeError::TooLargeBytes);
    }
    Ok(())
}

/// Whether an IO error means the entry vanished (or turned
/// into a loop or socket) between listing and reading:
/// ENOENT, ENOTDIR, ELOOP, ENXIO (TS `skipVanished`).
fn vanished(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(2 | 20 | 40 | 6))
}

fn entry_header(kind: u8, relative: &str) -> Vec<u8> {
    let name = relative.as_bytes();
    let mut header = Vec::with_capacity(3 + name.len());
    header.push(kind);
    header.extend_from_slice(&(name.len() as u16).to_be_bytes());
    header.extend_from_slice(name);
    header
}

/// Buffers small writes to about a megabyte before handing
/// them to the sink (TS batches entry headers the same way).
struct Batcher<'a> {
    sink: &'a mut (dyn FnMut(&[u8]) -> Result<(), HomeError> + 'a),
    held: Vec<u8>,
}

impl Batcher<'_> {
    fn push(&mut self, bytes: &[u8]) -> Result<(), HomeError> {
        self.held.extend_from_slice(bytes);
        if self.held.len() >= READ_CHUNK {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), HomeError> {
        if !self.held.is_empty() {
            let held = std::mem::take(&mut self.held);
            (self.sink)(&held)?;
        }
        Ok(())
    }
}

/// Streams the directory at `root` as an archive into
/// `sink`. Links are followed only when they resolve inside
/// the home; anything else that is not a directory or a
/// regular file is left out. A file that shrinks while it
/// is read fails the whole archive. The save limits cap
/// what a save may hold; the read bounds never raise them.
pub fn pack_home(
    root: &Path,
    limits: HomeArchiveLimits,
    save_limits: WorkspaceExportLimits,
    sink: &mut (dyn FnMut(&[u8]) -> Result<(), HomeError> + '_),
) -> Result<(), HomeError> {
    let limits = HomeArchiveLimits {
        max_bytes: limits.max_bytes.min(save_limits.max_bytes),
        max_entries: limits.max_entries,
    };
    let resolved_root = std::fs::canonicalize(root)?;
    let mut counts = Counts::default();
    let mut batcher = Batcher {
        sink,
        held: Vec::new(),
    };
    batcher.push(MAGIC)?;
    let mut visited: Vec<PathBuf> = vec![resolved_root.clone()];
    pack_directory(
        &resolved_root,
        &resolved_root,
        "",
        &mut visited,
        &mut counts,
        limits,
        save_limits.max_files,
        &mut batcher,
    )?;
    batcher.push(&[END])?;
    batcher.flush()
}

#[allow(clippy::too_many_arguments)]
fn pack_directory(
    root: &Path,
    directory: &Path,
    prefix: &str,
    visited: &mut Vec<PathBuf>,
    counts: &mut Counts,
    limits: HomeArchiveLimits,
    max_files: u64,
    out: &mut Batcher<'_>,
) -> Result<(), HomeError> {
    let read = std::fs::read_dir(directory);
    let entries = match read {
        Ok(entries) => entries,
        Err(error) if vanished(&error) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    for name in names {
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if !is_archive_path(&relative) {
            continue;
        }
        let resolved = match std::fs::canonicalize(directory.join(&name)) {
            Ok(resolved) => resolved,
            Err(error) if vanished(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        if !is_contained(root, &resolved) || resolved == root {
            continue;
        }
        let info = match std::fs::symlink_metadata(&resolved) {
            Ok(info) => info,
            Err(error) if vanished(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        if should_skip_portable_workspace_file(&relative, info.is_dir()) {
            continue;
        }
        if info.is_dir() {
            if visited.contains(&resolved) || is_tagged_cache_directory(&resolved) {
                continue;
            }
            count_entry(counts, 0, limits)?;
            out.push(&entry_header(DIRECTORY, &relative))?;
            visited.push(resolved.clone());
            let outcome = pack_directory(
                root, &resolved, &relative, visited, counts, limits, max_files, out,
            );
            visited.pop();
            outcome?;
        } else if info.is_file() {
            pack_file(root, &resolved, &relative, counts, limits, max_files, out)?;
        }
    }
    Ok(())
}

fn pack_file(
    root: &Path,
    resolved: &Path,
    relative: &str,
    counts: &mut Counts,
    limits: HomeArchiveLimits,
    max_files: u64,
    out: &mut Batcher<'_>,
) -> Result<(), HomeError> {
    counts.files += 1;
    if counts.files > max_files {
        return Err(HomeError::TooLargeFiles);
    }
    let Some(mut handle) = open_contained(root, resolved)? else {
        return Ok(());
    };
    let opened = handle.metadata()?;
    count_entry(counts, opened.len(), limits)?;
    let mut header = entry_header(FILE, relative);
    header.extend_from_slice(&((opened.mode() & 0o777) as u16).to_be_bytes());
    header.extend_from_slice(&opened.len().to_be_bytes());
    out.push(&header)?;
    let mut remaining = opened.len();
    let mut buffer = vec![0u8; READ_CHUNK];
    while remaining > 0 {
        let want = (remaining.min(READ_CHUNK as u64)) as usize;
        let read = handle.read(&mut buffer[..want])?;
        if read == 0 {
            return Err(HomeError::Archive(
                "A home file shrank while it was saved".into(),
            ));
        }
        out.push(&buffer[..read])?;
        remaining -= read as u64;
    }
    Ok(())
}

/// Opens a regular file and checks the opened object, not
/// the name, is inside the home. Entries removed or
/// replaced by a link or socket between listing and
/// opening are left out; any other error (permissions,
/// out of file handles, IO) fails the save.
fn open_contained(root: &Path, file: &Path) -> Result<Option<std::fs::File>, HomeError> {
    let handle = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
    {
        Ok(handle) => handle,
        Err(error) if vanished(&error) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let inside = (|| -> Result<bool, HomeError> {
        if !handle.metadata()?.is_file() {
            return Ok(false);
        }
        Ok(is_contained(root, &file_handle_path(&handle)?))
    })()?;
    Ok(inside.then_some(handle))
}

/// Exact-length reads over a chunked source, without
/// holding more than one chunk (TS `ByteReader`).
struct ByteReader<'a> {
    source: &'a mut dyn ArchiveSource,
    pending: Vec<u8>,
    pos: usize,
    ended: bool,
}

impl<'a> ByteReader<'a> {
    fn new(source: &'a mut dyn ArchiveSource) -> Self {
        Self {
            source,
            pending: Vec::new(),
            pos: 0,
            ended: false,
        }
    }

    fn fill(&mut self) -> Result<bool, HomeError> {
        while self.pos >= self.pending.len() {
            if self.ended {
                return Ok(false);
            }
            match self.source.next_chunk()? {
                Some(chunk) if !chunk.is_empty() => {
                    self.pending = chunk;
                    self.pos = 0;
                }
                Some(_) => continue,
                None => {
                    self.ended = true;
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn read_exact(&mut self, len: usize) -> Result<Vec<u8>, HomeError> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            if !self.fill()? {
                return Err(HomeError::Archive("Home archive is truncated".into()));
            }
            let take = (len - out.len()).min(self.pending.len() - self.pos);
            out.extend_from_slice(&self.pending[self.pos..self.pos + take]);
            self.pos += take;
        }
        Ok(out)
    }

    fn stream_to(
        &mut self,
        mut remaining: u64,
        sink: &mut (dyn FnMut(&[u8]) -> Result<(), HomeError> + '_),
    ) -> Result<(), HomeError> {
        while remaining > 0 {
            if !self.fill()? {
                return Err(HomeError::Archive("Home archive is truncated".into()));
            }
            let take = (remaining as usize).min(self.pending.len() - self.pos);
            sink(&self.pending[self.pos..self.pos + take])?;
            self.pos += take;
            remaining -= take as u64;
        }
        Ok(())
    }

    fn at_end(&mut self) -> Result<bool, HomeError> {
        Ok(!self.fill()?)
    }
}

/// Where a checked archive goes (TS `readArchive`'s sink).
trait ArchiveSink {
    fn directory(&mut self, relative: &str) -> Result<(), HomeError>;
    fn file(
        &mut self,
        relative: &str,
        mode: u32,
        body: &mut ByteReader<'_>,
        size: u64,
    ) -> Result<(), HomeError>;
}

fn read_archive(
    source: &mut dyn ArchiveSource,
    limits: HomeArchiveLimits,
    sink: &mut dyn ArchiveSink,
) -> Result<ArchiveCounts, HomeError> {
    let mut reader = ByteReader::new(source);
    if reader.read_exact(MAGIC.len())? != MAGIC[..] {
        return Err(HomeError::Archive("Not a home archive".into()));
    }
    let mut counts = Counts::default();
    let mut seen: HashSet<String> = HashSet::new();
    loop {
        let kind = reader.read_exact(1)?[0];
        if kind == END {
            break;
        }
        if kind != DIRECTORY && kind != FILE {
            return Err(HomeError::Archive(
                "Home archive has an unsupported entry".into(),
            ));
        }
        let length = u16::from_be_bytes(reader.read_exact(2)?.try_into().expect("two bytes"));
        let path_bytes = reader.read_exact(length as usize)?;
        let relative = String::from_utf8(path_bytes)
            .map_err(|_| HomeError::Archive("Home archive has a path that is not UTF-8".into()))?;
        if !is_archive_path(&relative) {
            return Err(HomeError::Archive(
                "Home archive path is not allowed".into(),
            ));
        }
        if !seen.insert(relative.clone()) {
            return Err(HomeError::Archive("Home archive repeats an entry".into()));
        }
        if kind == DIRECTORY {
            count_entry(&mut counts, 0, limits)?;
            sink.directory(&relative)?;
            continue;
        }
        let meta = reader.read_exact(10)?;
        let mode = u16::from_be_bytes(meta[0..2].try_into().expect("mode bytes"));
        let size = u64::from_be_bytes(meta[2..10].try_into().expect("size bytes"));
        if size > limits.max_bytes {
            return Err(HomeError::TooLargeBytes);
        }
        count_entry(&mut counts, size, limits)?;
        sink.file(&relative, u32::from(mode) & 0o777, &mut reader, size)?;
    }
    if !reader.at_end()? {
        return Err(HomeError::Archive("Home archive has trailing data".into()));
    }
    Ok(ArchiveCounts {
        entries: counts.entries,
        bytes: counts.bytes.min(u128::from(u64::MAX)) as u64,
    })
}

fn create_dir_private(path: &Path) -> Result<(), HomeError> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}

/// Writes an archive into `dest`, an empty directory the
/// caller just created. Only directories and regular files
/// are created, files never replace anything (`O_EXCL`),
/// and nothing is written through a link because the
/// archive cannot create one. Throws on any malformed
/// entry. Entries the save policy excludes are skipped
/// (their bodies drained), as in older archives.
pub fn unpack_home(
    source: &mut dyn ArchiveSource,
    dest: &Path,
    limits: HomeArchiveLimits,
) -> Result<(), HomeError> {
    struct UnpackSink {
        dest: PathBuf,
    }
    impl ArchiveSink for UnpackSink {
        fn directory(&mut self, relative: &str) -> Result<(), HomeError> {
            if should_skip_portable_workspace_file(relative, true) {
                return Ok(());
            }
            create_dir_private(&self.dest.join(relative))
        }

        fn file(
            &mut self,
            relative: &str,
            mode: u32,
            body: &mut ByteReader<'_>,
            size: u64,
        ) -> Result<(), HomeError> {
            if should_skip_portable_workspace_file(relative, false) {
                return body.stream_to(size, &mut |_| Ok(()));
            }
            let target = self.dest.join(relative);
            if let Some(parent) = target.parent() {
                create_dir_private(parent)?;
            }
            let mut handle = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(&target)?;
            body.stream_to(size, &mut |chunk| {
                handle.write_all(chunk)?;
                Ok(())
            })?;
            handle.set_permissions(std::fs::Permissions::from_mode(mode | 0o600))?;
            Ok(())
        }
    }
    read_archive(
        source,
        limits,
        &mut UnpackSink {
            dest: dest.to_path_buf(),
        },
    )?;
    Ok(())
}

/// Reads and checks a whole archive without writing
/// anything, to verify an upload.
pub fn check_home_archive(
    source: &mut dyn ArchiveSource,
    limits: HomeArchiveLimits,
) -> Result<ArchiveCounts, HomeError> {
    struct CheckSink;
    impl ArchiveSink for CheckSink {
        fn directory(&mut self, _relative: &str) -> Result<(), HomeError> {
            Ok(())
        }

        fn file(
            &mut self,
            _relative: &str,
            _mode: u32,
            body: &mut ByteReader<'_>,
            size: u64,
        ) -> Result<(), HomeError> {
            body.stream_to(size, &mut |_| Ok(()))
        }
    }
    read_archive(source, limits, &mut CheckSink)
}
