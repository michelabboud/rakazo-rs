//! The workspace tar stream (TS `exec-computer.ts` tar section):
//! ustar entries with PAX path records for long or non-ASCII names,
//! and an incremental reader for regular files that copies each
//! archive byte once. Only regular files are yielded; other entry
//! kinds are skipped by size.

use bytes::Bytes;

use crate::computers::{PortableFile, SandboxError};

use super::workspace_shell::normalize_workspace_path;

const TAR_BLOCK: usize = 512;
/// Exec transports frame each stdin chunk; a whole large file can
/// close the connection, so bodies are cut at this size.
pub const TAR_BODY_CHUNK_BYTES: usize = 256 * 1024;
/// The two zero blocks that end an archive.
pub const TAR_END: [u8; TAR_BLOCK * 2] = [0; TAR_BLOCK * 2];

fn write_field(header: &mut [u8; TAR_BLOCK], start: usize, bytes: &[u8]) {
    header[start..start + bytes.len()].copy_from_slice(bytes);
}

fn tar_header(name: &str, kind: u8, size: usize, mode: u32) -> [u8; TAR_BLOCK] {
    let mut header = [0u8; TAR_BLOCK];
    let name_bytes = name.as_bytes();
    let take = name_bytes.len().min(100);
    header[..take].copy_from_slice(&name_bytes[..take]);
    write_field(&mut header, 100, format!("{:07o}\0", mode).as_bytes());
    write_field(&mut header, 108, b"0000000\0");
    write_field(&mut header, 116, b"0000000\0");
    write_field(&mut header, 124, format!("{:011o}\0", size).as_bytes());
    write_field(&mut header, 136, b"00000000000\0");
    header[148..156].fill(0x20);
    header[156] = kind;
    write_field(&mut header, 257, b"ustar\0");
    write_field(&mut header, 263, b"00");
    let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
    write_field(&mut header, 148, format!("{:06o}\0 ", sum).as_bytes());
    header
}

fn tar_body_chunks(content: &[u8]) -> Vec<Bytes> {
    let mut chunks = Vec::new();
    for offset in (0..content.len()).step_by(TAR_BODY_CHUNK_BYTES) {
        let end = (offset + TAR_BODY_CHUNK_BYTES).min(content.len());
        chunks.push(Bytes::copy_from_slice(&content[offset..end]));
    }
    let padding = (TAR_BLOCK - (content.len() % TAR_BLOCK)) % TAR_BLOCK;
    if padding > 0 {
        chunks.push(Bytes::from(vec![0u8; padding]));
    }
    chunks
}

fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let rest = format!(" {key}={value}\n");
    let mut length = rest.len() + 1;
    while length.to_string().len() + rest.len() != length {
        length = length.to_string().len() + rest.len();
    }
    format!("{length}{rest}").into_bytes()
}

/// One regular file as ustar blocks, with a PAX path record when
/// the name does not fit or is not printable ASCII.
pub fn encode_tar_entry(name: &str, content: &[u8], executable: bool) -> Vec<Bytes> {
    let mut chunks = Vec::new();
    if name.len() > 100 || !name.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        let body = pax_record("path", name);
        chunks.push(Bytes::from(
            tar_header("PaxHeader", b'x', body.len(), 0o644).to_vec(),
        ));
        chunks.extend(tar_body_chunks(&body));
    }
    let mode = if executable { 0o700 } else { 0o600 };
    chunks.push(Bytes::from(
        tar_header(name, b'0', content.len(), mode).to_vec(),
    ));
    chunks.extend(tar_body_chunks(content));
    chunks
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    File,
    Pax,
    Skip,
}

struct Pending {
    name: String,
    mode: u32,
    size: usize,
    kind: PendingKind,
}

/// Incremental reader for the regular files in a ustar/PAX stream.
pub struct TarReader {
    chunks: Vec<Bytes>,
    buffered: usize,
    chunk_index: usize,
    chunk_offset: usize,
    pending: Option<Pending>,
    pax_path: Option<String>,
    ended: bool,
    max_file_bytes: u64,
}

impl TarReader {
    pub fn new(max_file_bytes: u64) -> Self {
        Self {
            chunks: Vec::new(),
            buffered: 0,
            chunk_index: 0,
            chunk_offset: 0,
            pending: None,
            pax_path: None,
            ended: false,
            max_file_bytes,
        }
    }

    pub fn push(&mut self, chunk: Bytes) -> Result<Vec<PortableFile>, SandboxError> {
        if self.ended {
            return Ok(Vec::new());
        }
        if !chunk.is_empty() {
            self.buffered += chunk.len();
            self.chunks.push(chunk);
        }
        let mut files = Vec::new();
        while !self.ended {
            if self.pending.is_none() {
                if self.buffered < TAR_BLOCK {
                    break;
                }
                let header = self.read(TAR_BLOCK);
                if header.iter().all(|byte| *byte == 0) {
                    self.ended = true;
                    self.chunks.clear();
                    self.buffered = 0;
                    break;
                }
                self.pending = Some(self.parse_header(&header)?);
            }
            let pending = self.pending.as_ref().unwrap();
            let size = pending.size;
            let padded = size.div_ceil(TAR_BLOCK) * TAR_BLOCK;
            if self.buffered < padded {
                break;
            }
            let body = self.read(size);
            if padded > size {
                self.read(padded - size);
            }
            let pending = self.pending.take().unwrap();
            match pending.kind {
                PendingKind::Pax => {
                    if let Some(path) = parse_pax_path(&body) {
                        self.pax_path = Some(path);
                    }
                }
                PendingKind::File => {
                    let executable = pending.mode & 0o111 != 0;
                    files.push(PortableFile {
                        path: normalize_workspace_path(&pending.name)?,
                        content: body,
                        executable,
                    });
                }
                PendingKind::Skip => {}
            }
        }
        Ok(files)
    }

    /// The archive must not end inside a file's body.
    pub fn finish(&self) -> Result<(), SandboxError> {
        if self.pending.is_some() {
            return Err(SandboxError::Other(
                "workspace archive ended inside a file".to_owned(),
            ));
        }
        Ok(())
    }

    fn read(&mut self, size: usize) -> Vec<u8> {
        let mut out = vec![0u8; size];
        let mut written = 0;
        while written < size {
            let chunk = &self.chunks[self.chunk_index];
            let count = (size - written).min(chunk.len() - self.chunk_offset);
            out[written..written + count]
                .copy_from_slice(&chunk[self.chunk_offset..self.chunk_offset + count]);
            written += count;
            self.chunk_offset += count;
            if self.chunk_offset == chunk.len() {
                self.chunk_index += 1;
                self.chunk_offset = 0;
            }
        }
        self.buffered -= size;
        if self.chunk_index > 0 {
            self.chunks.drain(..self.chunk_index);
            self.chunk_index = 0;
        }
        out
    }

    fn parse_header(&mut self, header: &[u8]) -> Result<Pending, SandboxError> {
        let field = |start: usize, length: usize| -> String {
            let raw = &header[start..start + length];
            let end = raw.iter().position(|byte| *byte == 0).unwrap_or(raw.len());
            String::from_utf8_lossy(&raw[..end]).into_owned()
        };
        let invalid = || SandboxError::Other("invalid workspace archive".to_owned());
        let size_text = field(124, 12);
        let size = if size_text.trim().is_empty() {
            0
        } else {
            parse_octal(size_text.trim())?
        };
        if size > usize::MAX as u64 {
            return Err(invalid());
        }
        let mode = parse_octal(&field(100, 8)).unwrap_or(0);
        let kind_byte = field(156, 1);
        let kind = if kind_byte.is_empty() {
            '0'
        } else {
            kind_byte.chars().next().unwrap()
        };
        let prefix = field(345, 155);
        let base = field(0, 100);
        let name = match &self.pax_path {
            Some(path) => path.clone(),
            None if !prefix.is_empty() => format!("{prefix}/{base}"),
            None => base,
        };
        if kind == 'x' {
            return Ok(Pending {
                name,
                mode: mode as u32,
                size: size as usize,
                kind: PendingKind::Pax,
            });
        }
        if kind != '0' {
            return Ok(Pending {
                name,
                mode: mode as u32,
                size: size as usize,
                kind: PendingKind::Skip,
            });
        }
        self.pax_path = None;
        if size > self.max_file_bytes {
            return Err(SandboxError::FileTooLarge {
                max_bytes: self.max_file_bytes,
            });
        }
        Ok(Pending {
            name,
            mode: mode as u32,
            size: size as usize,
            kind: PendingKind::File,
        })
    }
}

/// TS `Number.parseInt(text, 8)`: leading octal digits, invalid
/// when there are none.
fn parse_octal(text: &str) -> Result<u64, SandboxError> {
    let digits: String = text
        .chars()
        .take_while(|ch| ('0'..='7').contains(ch))
        .collect();
    if digits.is_empty() {
        return Err(SandboxError::Other("invalid workspace archive".to_owned()));
    }
    u64::from_str_radix(&digits, 8)
        .map_err(|_| SandboxError::Other("invalid workspace archive".to_owned()))
}

fn parse_pax_path(body: &[u8]) -> Option<String> {
    let mut offset = 0;
    while offset < body.len() {
        let space = body[offset..].iter().position(|byte| *byte == b' ')? + offset;
        let length: usize = std::str::from_utf8(&body[offset..space])
            .ok()?
            .parse()
            .ok()?;
        if length == 0 || offset + length > body.len() + 1 {
            return None;
        }
        let end = (offset + length - 1).min(body.len());
        let record = std::str::from_utf8(&body[space + 1..end]).ok()?;
        if let Some(path) = record.strip_prefix("path=") {
            return Some(path.to_owned());
        }
        offset += length;
    }
    None
}
