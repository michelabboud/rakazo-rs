//! The workspace archive a hosted machine sends home (TS
//! `archiveRemoteWorkspaceCommand` in `remote-desktop-sandbox.ts`
//! and `readWorkspaceArchive` in `storage/workspace-archive.ts`):
//! the machine writes its saved files as a gzipped pax tar split
//! into 32 MiB parts outside the workspace, and the reader here
//! joins and checks them. The archive comes from a computer the
//! user controls, so nothing in it is trusted: headers must
//! checksum, every path stays relative to the workspace, links
//! and other special entries are refused, and nothing
//! decompresses past the export limits. One divergence from TS:
//! a file over 5 MiB arrives here materialized in its
//! `PortableFile` instead of streamed, because the Rust provider
//! trait returns whole files.

use std::io::Read;

use flate2::read::GzDecoder;

use std::sync::Arc;

use crate::computers::{ComputerRef, PortableFile, SandboxError, WorkspaceExportLimits};
use crate::types::AdapterContext;

use super::remote_core::{RemoteCore, random_uuid};
use super::remote_desktop::REMOTE_WORKSPACE;
use super::remote_desktop::{RemoteDesktop, RunOptions};
use super::workspace_shell::{
    ARCHIVE_TOLERATED_ERRORS, VANISHED_ENTRY_ERROR, grep_line_endings, normalize_workspace_path,
    shell_quote, should_skip_portable_workspace_file, workspace_save_find_command,
};

/// Each part is one read, held in memory until the archive reader
/// has consumed it (TS `REMOTE_ARCHIVE_PART_BYTES`).
const REMOTE_ARCHIVE_PART_BYTES: usize = 32 * 1024 * 1024;
/// The `/tmp` prefix every export archive uses; stale ones are
/// swept by age in the archive command itself.
pub const REMOTE_ARCHIVE_PREFIX: &str = "/tmp/rakazo-workspace-export-";

const BLOCK: usize = 512;
/// Extended headers carry a path and a size; anything near this
/// size is not one tar wrote.
const MAX_PAX_HEADER_BYTES: usize = 1024 * 1024;
/// tar pads its end to a whole record; more after it is not padding.
const MAX_TRAILING_BYTES: usize = 1024 * 1024;
/// Header bytes allowed per file on top of its contents: its
/// header and a long-path header.
const HEADER_BYTES_PER_FILE: u64 = 16 * 1024;
/// The largest integer the TS reader accepts (`Number.isSafeInteger`).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Writes the files a save keeps as a gzipped pax tar split into
/// numbered parts beside `archive`, and prints how many parts
/// there are. tar stores hard links as files and never selects a
/// symbolic link. A file or folder that vanished mid-walk or
/// mid-archive is left out; any other error fails it.
pub fn archive_remote_workspace_command(archive: &str) -> String {
    archive_remote_workspace_command_in(archive, REMOTE_WORKSPACE)
}

/// [`archive_remote_workspace_command`] for a named workspace.
pub fn archive_remote_workspace_command_in(archive: &str, workspace: &str) -> String {
    let tolerated = grep_line_endings(&ARCHIVE_TOLERATED_ERRORS);
    [
        format!("archive={archive}"),
        // Archives an interrupted export left behind.
        format!(
            "find /tmp -maxdepth 1 -name '{}*' -mmin +60 -delete 2>/dev/null",
            REMOTE_ARCHIVE_PREFIX.trim_end_matches('/')
        ),
        format!("cd {} || exit 2", shell_quote(workspace)),
        // An entry that vanishes mid-walk, as a bot's own command
        // can remove one, is left out.
        format!(
            "{} -print0 > \"$archive.list\" 2> \"$archive.find-errors\" || {{ [ $? -eq 1 ] && ! grep -qv {} \"$archive.find-errors\"; }} || exit 2",
            workspace_save_find_command(),
            grep_line_endings(&[VANISHED_ENTRY_ERROR]),
        ),
        "set -o pipefail".to_owned(),
        // tar's own status tells a vanished file (1, or 2 with only
        // tolerated errors) from a failure.
        format!(
            "{{ tar --create --format=pax --null --no-recursion --hard-dereference --files-from=\"$archive.list\" --file=- 2> \"$archive.errors\"; echo $? > \"$archive.status\"; }} | gzip -1 | split -b {REMOTE_ARCHIVE_PART_BYTES} -d -a 4 - \"$archive.part.\" || exit 1"
        ),
        "tar_status=$(cat \"$archive.status\")".to_owned(),
        format!(
            "if [ \"$tar_status\" -eq 2 ] && ! grep -qv {tolerated} \"$archive.errors\"; then tar_status=0; fi"
        ),
        "if [ \"$tar_status\" -gt 1 ]; then exit 1; fi".to_owned(),
        "ls -1 \"$archive\".part.* | wc -l".to_owned(),
    ]
    .join("\n")
}

/// The name of one archive part (TS `remoteArchivePart`).
pub fn remote_archive_part(archive: &str, part: usize) -> String {
    format!("{archive}.part.{part:04}")
}

/// The most a workspace within `limits` can decompress to, so
/// nothing in the archive, not even entries the reader skips, can
/// make it decompress more than the save allows.
fn decompressed_budget(limits: WorkspaceExportLimits) -> u64 {
    limits
        .max_bytes
        .saturating_add(
            limits
                .max_files
                .saturating_add(1)
                .saturating_mul(HEADER_BYTES_PER_FILE),
        )
        .saturating_add(MAX_TRAILING_BYTES as u64)
}

fn corrupt() -> SandboxError {
    SandboxError::Other("Workspace archive header is corrupt".to_owned())
}

fn ended_early() -> SandboxError {
    SandboxError::Other("Workspace archive ended early".to_owned())
}

/// Reads the regular files of a gzipped POSIX (pax or ustar) tar
/// stream, with their executable bit. An archive that ends
/// before its end marker or whose gzip stream is cut short fails
/// instead of yielding a partial workspace.
pub fn read_workspace_archive(
    gzipped: &[u8],
    limits: Option<WorkspaceExportLimits>,
) -> Result<Vec<PortableFile>, SandboxError> {
    let mut decoder = GzDecoder::new(gzipped);
    let mut data = Vec::new();
    match limits {
        Some(limits) => {
            let budget = decompressed_budget(limits);
            decoder
                .take(budget + 1)
                .read_to_end(&mut data)
                .map_err(|error| SandboxError::Other(error.to_string()))?;
            if data.len() as u64 > budget {
                // TS `WorkspaceTooLargeError("bytes")`; the Rust
                // error enum has no such variant, so its message
                // stands in.
                return Err(SandboxError::Other(
                    "The computer's files are too large to save".to_owned(),
                ));
            }
        }
        None => {
            decoder
                .read_to_end(&mut data)
                .map_err(|error| SandboxError::Other(error.to_string()))?;
        }
    }
    read_tar(&data)
}

#[derive(Default)]
struct Extended {
    path: Option<String>,
    size: Option<u64>,
}

struct Header {
    name: String,
    mode: u64,
    size: u64,
    entry_type: char,
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn read(&mut self, size: usize) -> Result<&[u8], SandboxError> {
        if size > self.remaining() {
            return Err(ended_early());
        }
        let out = &self.data[self.pos..self.pos + size];
        self.pos += size;
        Ok(out)
    }

    fn skip(&mut self, size: usize) -> Result<(), SandboxError> {
        if size > self.remaining() {
            return Err(ended_early());
        }
        self.pos += size;
        Ok(())
    }
}

fn read_tar(data: &[u8]) -> Result<Vec<PortableFile>, SandboxError> {
    let mut reader = Cursor { data, pos: 0 };
    let mut extended = Extended::default();
    let mut files = Vec::new();
    loop {
        // An archive that ends before its end marker fails here,
        // whether the cursor sits at the end or mid-block.
        let block = reader.read(BLOCK)?.to_vec();
        if block.iter().all(|byte| *byte == 0) {
            // Only padding may remain after the end marker.
            if reader.remaining() > MAX_TRAILING_BYTES {
                return Err(SandboxError::Other(
                    "Workspace archive has data after its end".to_owned(),
                ));
            }
            return Ok(files);
        }
        let header = parse_header(&block)?;
        let size = if matches!(header.entry_type, 'x' | 'g') {
            header.size
        } else {
            extended.size.unwrap_or(header.size)
        };
        let size = usize::try_from(size).map_err(|_| ended_early())?;
        let padding = (BLOCK - (size % BLOCK)) % BLOCK;
        match header.entry_type {
            'x' => {
                if size > MAX_PAX_HEADER_BYTES {
                    return Err(SandboxError::Other(
                        "Workspace archive header is too large".to_owned(),
                    ));
                }
                let records = reader.read(size)?.to_vec();
                reader.skip(padding)?;
                extended = parse_pax_records(&records)?;
            }
            '0' | '7' => {
                let raw_path = extended.path.clone().unwrap_or_else(|| header.name.clone());
                // Legacy tar writers mark directories with type "0"
                // and a trailing slash.
                if raw_path.ends_with('/') {
                    reader.skip(size + padding)?;
                    extended = Extended::default();
                    continue;
                }
                let path = archive_path(&raw_path)?;
                let executable = header.mode & 0o111 != 0;
                extended = Extended::default();
                let content = reader.read(size)?.to_vec();
                reader.skip(padding)?;
                files.push(PortableFile {
                    path,
                    content,
                    executable,
                });
            }
            // tar is told to store hard links as files; a link
            // entry would drop that file's content.
            '1' => {
                return Err(SandboxError::Other(
                    "Workspace archive contains a hard link".to_owned(),
                ));
            }
            // GNU long names and sparse files only appear outside
            // the pax format the export asks for.
            'K' | 'L' | 'S' => {
                return Err(SandboxError::Other(
                    "Workspace archive uses an unsupported tar extension".to_owned(),
                ));
            }
            _ => {
                // Directories, symbolic links, devices and global
                // headers carry no workspace file.
                reader.skip(size + padding)?;
                if header.entry_type != 'g' {
                    extended = Extended::default();
                }
            }
        }
    }
}

fn parse_header(block: &[u8]) -> Result<Header, SandboxError> {
    let mut sum: u64 = 0;
    for (index, byte) in block.iter().enumerate() {
        sum += if (148..156).contains(&index) {
            0x20
        } else {
            u64::from(*byte)
        };
    }
    if parse_number(&block[148..156])? != sum {
        return Err(corrupt());
    }
    if &block[257..262] != b"ustar" {
        return Err(SandboxError::Other(
            "Workspace archive is not a POSIX tar archive".to_owned(),
        ));
    }
    let name = text(&block[0..100]);
    // Only POSIX ustar ("ustar\0") headers have a name prefix;
    // GNU's use that space for times.
    let prefix = if block[262] == 0 {
        text(&block[345..500])
    } else {
        String::new()
    };
    Ok(Header {
        name: if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        },
        mode: parse_number(&block[100..108])?,
        size: parse_number(&block[124..136])?,
        entry_type: if block[156] == 0 {
            '0'
        } else {
            block[156] as char
        },
    })
}

fn text(field: &[u8]) -> String {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// An octal field, or a base-256 one as GNU tar writes for large
/// values.
fn parse_number(field: &[u8]) -> Result<u64, SandboxError> {
    if field[0] & 0x80 != 0 {
        if field[0] & 0x40 != 0 {
            return Err(corrupt());
        }
        let mut value = u64::from(field[0] & 0x3f);
        for byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|value| value.checked_add(u64::from(*byte)))
                .ok_or_else(corrupt)?;
        }
        if value > MAX_SAFE_INTEGER {
            return Err(corrupt());
        }
        return Ok(value);
    }
    let digits: String = field.iter().map(|byte| *byte as char).collect();
    let digits = digits.trim_end_matches(['\0', ' ']).trim_start_matches(' ');
    if !digits.bytes().all(|byte| (b'0'..=b'7').contains(&byte)) {
        return Err(corrupt());
    }
    if digits.is_empty() {
        Ok(0)
    } else {
        u64::from_str_radix(digits, 8).map_err(|_| corrupt())
    }
}

/// `<length> <key>=<value>\n` records, where the length counts
/// the whole record in bytes.
fn parse_pax_records(data: &[u8]) -> Result<Extended, SandboxError> {
    let mut records = Extended::default();
    let mut offset = 0;
    while offset < data.len() {
        let Some(space_relative) = data[offset..].iter().position(|byte| *byte == b' ') else {
            return Err(corrupt());
        };
        let space = offset + space_relative;
        let length_text: String = data[offset..space]
            .iter()
            .map(|byte| *byte as char)
            .collect();
        if length_text.is_empty() || !length_text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(corrupt());
        }
        let length: usize = length_text.parse().map_err(|_| corrupt())?;
        let Some(end) = offset.checked_add(length) else {
            return Err(corrupt());
        };
        if end > data.len() || end <= space + 1 || data[end - 1] != 0x0a {
            return Err(corrupt());
        }
        let record = String::from_utf8_lossy(&data[space + 1..end - 1]).into_owned();
        let Some(equals) = record.find('=') else {
            return Err(corrupt());
        };
        let (key, value) = record.split_at(equals);
        let value = &value[1..];
        match key {
            "path" => records.path = Some(value.to_owned()),
            "size" => {
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(corrupt());
                }
                let size: u64 = value.parse().map_err(|_| corrupt())?;
                if size > MAX_SAFE_INTEGER {
                    return Err(corrupt());
                }
                records.size = Some(size);
            }
            _ if key.starts_with("GNU.sparse.") => {
                return Err(SandboxError::Other(
                    "Workspace archive uses an unsupported tar extension".to_owned(),
                ));
            }
            _ => {}
        }
        offset = end;
    }
    Ok(records)
}

/// A workspace-relative path; tar stores the export's names as
/// `./name`.
fn archive_path(name: &str) -> Result<String, SandboxError> {
    let relative = normalize_workspace_path(name.trim_start_matches("./"))?;
    if relative.is_empty() {
        return Err(SandboxError::Other(
            "Workspace archive contains a file without a name".to_owned(),
        ));
    }
    Ok(relative)
}

/// Archives may take this long to write on the machine.
const REMOTE_ARCHIVE_TIMEOUT_MS: u64 = 30 * 60_000;

/// One archive, read in a few large parts: a request per file
/// pays the provider's round trip thousands of times for the
/// browser profiles, which held a Team computer for minutes.
/// The archive is removed in every case.
pub(crate) async fn read_remote_archive(
    core: &RemoteCore,
    computer: &ComputerRef,
    desktop: &Arc<dyn RemoteDesktop>,
    context: &AdapterContext,
    limits: Option<WorkspaceExportLimits>,
) -> Result<Vec<PortableFile>, SandboxError> {
    let archive = format!("{REMOTE_ARCHIVE_PREFIX}{}", random_uuid());
    let outcome = read_archive_parts(core, computer, desktop, context, limits, &archive).await;
    // Best effort: a failed removal must not hide the outcome.
    let _ = desktop
        .run(
            &format!("rm -f -- {archive}.*"),
            &RunOptions {
                timeout_ms: Some(10_000),
                ..Default::default()
            },
        )
        .await;
    outcome
}

/// The archive script's run and the parts read, apart from the
/// caller so the removal above always follows.
async fn read_archive_parts(
    core: &RemoteCore,
    computer: &ComputerRef,
    desktop: &Arc<dyn RemoteDesktop>,
    context: &AdapterContext,
    limits: Option<WorkspaceExportLimits>,
    archive: &str,
) -> Result<Vec<PortableFile>, SandboxError> {
    let result = core
        .run(
            computer,
            &format!(
                "bash -c {}",
                shell_quote(&archive_remote_workspace_command_in(
                    archive,
                    REMOTE_WORKSPACE
                ))
            ),
            &RunOptions {
                signal: Some(context.signal.clone()),
                timeout_ms: Some(REMOTE_ARCHIVE_TIMEOUT_MS),
                ..Default::default()
            },
        )
        .await?;
    if result.exit_code != 0 {
        return Err(SandboxError::Other(format!(
            "could not archive {} workspace (exit {})",
            core.config.label, result.exit_code
        )));
    }
    let parts: usize = result.stdout.trim().parse().unwrap_or(0);
    let mut gzipped = Vec::new();
    for part in 0..parts {
        gzipped.extend(
            desktop
                .read(&remote_archive_part(archive, part), Some(&context.signal))
                .await?,
        );
    }
    let files = read_workspace_archive(&gzipped, limits)?;
    Ok(files
        .into_iter()
        .filter(|file| !should_skip_portable_workspace_file(&file.path, false))
        .collect())
}
