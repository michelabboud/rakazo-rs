//! Random-access ZIP reading for account imports (ACC-19,
//! A2): the central directory locates every entry, local
//! headers and descriptors must agree with it, and entries
//! inflate incrementally with CRC and size verification —
//! never wholly in memory. TS sources:
//! `apps/api/src/account/account-zip-reader.ts`,
//! `apps/api/src/account/account-zip-format.ts`.

use std::io::{self, Read, Seek, SeekFrom};

use flate2::read::DeflateDecoder;

use crate::zip_write::{MAX_ARCHIVE_ENTRIES, MAX_CENTRAL_DIRECTORY_BYTES};

const LOCAL_HEADER: u32 = 0x0403_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const DATA_DESCRIPTOR: u32 = 0x0807_4b50;
const END_OF_CENTRAL: u32 = 0x0605_4b50;
const ZIP64_END: u32 = 0x0606_4b50;
const ZIP64_LOCATOR: u32 = 0x0706_4b50;
const ZIP64_EXTRA_TAG: u16 = 0x0001;
const MAX32: u32 = 0xFFFF_FFFF;
/// TS `u64` guard: values past the JS safe integer refuse.
const MAX_SAFE_U64: u64 = (1 << 53) - 1;
const READ_SLICE_BYTES: usize = 16 * 1024;
const FLAG_ENCRYPTED: u16 = 0x0001;
const FLAG_DESCRIPTOR: u16 = 0x0008;
const FLAG_UTF8: u16 = 0x0800;

/// An entry failed to parse or to verify; the importer
/// reports it as unreadable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZipFormatError;

impl std::fmt::Display for ZipFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "The file is not a readable Rakazo export.")
    }
}

impl std::error::Error for ZipFormatError {}

type ZipResult<T> = Result<T, ZipFormatError>;

/// One entry, located by the central directory and its
/// local header.
#[derive(Clone, Debug, PartialEq)]
pub struct ZipEntry {
    pub name: String,
    pub method: u16,
    pub flags: u16,
    pub crc: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
    pub data_offset: u64,
    /// Flag bit 3: sizes live in the data descriptor.
    pub data_descriptor: bool,
    /// The sizes came from a ZIP64 extra field.
    pub zip64_sizes: bool,
}

/// Why an inflation stopped: the archive is corrupt, or
/// the caller's sink refused (a limit breach) — the
/// caller's refusal reaches it unchanged.
#[derive(Debug)]
pub enum InflateFailure<E> {
    Format,
    Callback(E),
}

impl<E> From<ZipFormatError> for InflateFailure<E> {
    fn from(_: ZipFormatError) -> Self {
        Self::Format
    }
}

fn u16le(bytes: &[u8], at: usize) -> ZipResult<u16> {
    let slice = bytes.get(at..at + 2).ok_or(ZipFormatError)?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn u32le(bytes: &[u8], at: usize) -> ZipResult<u32> {
    let slice = bytes.get(at..at + 4).ok_or(ZipFormatError)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn u64le(bytes: &[u8], at: usize) -> ZipResult<u64> {
    let slice = bytes.get(at..at + 8).ok_or(ZipFormatError)?;
    let value = u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]);
    if value > MAX_SAFE_U64 {
        return Err(ZipFormatError);
    }
    Ok(value)
}

fn read_at<R: Read + Seek>(reader: &mut R, offset: u64, out: &mut [u8]) -> ZipResult<()> {
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|_| ZipFormatError)?;
    reader.read_exact(out).map_err(|_| ZipFormatError)
}

/// Windows-1252 high table (0x80..=0x9F) per the WHATWG
/// encoding TS `TextDecoder` uses: undefined slots map to
/// the C1 controls of the same codepoint.
const WIN1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
    '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}',
    '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
    '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
    '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

fn decode_name(bytes: &[u8], utf8: bool) -> String {
    if utf8 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    bytes
        .iter()
        .map(|&byte| {
            if (0x80..=0x9F).contains(&byte) {
                WIN1252_HIGH[(byte - 0x80) as usize]
            } else {
                byte as char
            }
        })
        .collect()
}

/// Reads ZIP64 values out of an extra field (TS
/// `zip64Values`): only the sentinel fields are present,
/// in uncompressed, compressed, offset order.
fn zip64_values(
    extra: &[u8],
    want_uncompressed: bool,
    want_compressed: bool,
    want_offset: bool,
) -> ZipResult<(Option<u64>, Option<u64>, Option<u64>)> {
    let mut at = 0usize;
    while at + 4 <= extra.len() {
        let tag = u16le(extra, at)?;
        let size = u16le(extra, at + 2)? as usize;
        if tag == ZIP64_EXTRA_TAG {
            if at + 4 + size > extra.len() {
                return Err(ZipFormatError);
            }
            let field_end = at + 4 + size;
            let mut cursor = at + 4;
            let take = |want: bool, cursor: &mut usize| -> ZipResult<Option<u64>> {
                if !want {
                    return Ok(None);
                }
                if *cursor + 8 > field_end || *cursor + 8 > extra.len() {
                    return Err(ZipFormatError);
                }
                let value = u64le(extra, *cursor)?;
                *cursor += 8;
                Ok(Some(value))
            };
            let uncompressed = take(want_uncompressed, &mut cursor)?;
            let compressed = take(want_compressed, &mut cursor)?;
            let offset = take(want_offset, &mut cursor)?;
            return Ok((uncompressed, compressed, offset));
        }
        at += 4 + size;
    }
    Err(ZipFormatError)
}

struct CentralDirectory {
    entries: u64,
    size: u64,
    offset: u64,
}

/// Locates the end-of-central-directory record and
/// returns its directory (TS `readCentralDirectory`).
fn read_central_directory<R: Read + Seek>(
    reader: &mut R,
    file_size: u64,
) -> ZipResult<CentralDirectory> {
    if file_size < 22 {
        return Err(ZipFormatError);
    }
    // The comment can be up to 64 KiB, and the ZIP64
    // locator + record sit directly before this record.
    let tail_size = file_size.min(65_535 + 22 + 20 + 56);
    let mut tail = vec![0u8; tail_size as usize];
    read_at(reader, file_size - tail_size, &mut tail)?;
    let mut end: Option<usize> = None;
    let mut at = tail_size as usize - 22;
    loop {
        if u32le(&tail, at)? == END_OF_CENTRAL {
            // Only the real record's comment ends at the file end.
            if at + 22 + u16le(&tail, at + 20)? as usize == tail.len() {
                end = Some(at);
                break;
            }
        }
        if at == 0 {
            break;
        }
        at -= 1;
    }
    let end = end.ok_or(ZipFormatError)?;
    let end_offset = file_size - tail_size + end as u64;
    if u16le(&tail, end + 4)? != 0 || u16le(&tail, end + 6)? != 0 {
        return Err(ZipFormatError);
    }
    let mut entries = u64::from(u16le(&tail, end + 10)?);
    let mut size = u64::from(u32le(&tail, end + 12)?);
    let mut offset = u64::from(u32le(&tail, end + 16)?);
    let zip64 = entries == 0xFFFF
        || u16le(&tail, end + 8)? == 0xFFFF
        || size == u64::from(MAX32)
        || offset == u64::from(MAX32);
    if zip64 {
        if end_offset < 20 {
            return Err(ZipFormatError);
        }
        let mut locator = [0u8; 20];
        read_at(reader, end_offset - 20, &mut locator)?;
        if u32le(&locator, 0)? != ZIP64_LOCATOR {
            return Err(ZipFormatError);
        }
        let record_offset = u64le(&locator, 8)?;
        let mut record = [0u8; 56];
        read_at(reader, record_offset, &mut record)?;
        if u32le(&record, 0)? != ZIP64_END {
            return Err(ZipFormatError);
        }
        entries = u64le(&record, 32)?;
        size = u64le(&record, 40)?;
        offset = u64le(&record, 48)?;
    }
    // The metadata budget refuses before any record is read.
    if entries > MAX_ARCHIVE_ENTRIES as u64 || size > MAX_CENTRAL_DIRECTORY_BYTES as u64 {
        return Err(ZipFormatError);
    }
    if offset.checked_add(size).is_none_or(|total| total > file_size) {
        return Err(ZipFormatError);
    }
    Ok(CentralDirectory {
        entries,
        size,
        offset,
    })
}

/// One parsed central record, keeping its extra field for
/// the local-header validation pass.
struct CentralParsed {
    entry: ZipEntry,
    length: usize,
}

fn parse_central_record(bytes: &[u8], at: usize) -> ZipResult<CentralParsed> {
    if u32le(bytes, at)? != CENTRAL_HEADER {
        return Err(ZipFormatError);
    }
    let flags = u16le(bytes, at + 8)?;
    let method = u16le(bytes, at + 10)?;
    let crc = u32le(bytes, at + 16)?;
    let mut compressed_size = u64::from(u32le(bytes, at + 20)?);
    let mut uncompressed_size = u64::from(u32le(bytes, at + 24)?);
    let name_length = u16le(bytes, at + 28)? as usize;
    let extra_length = u16le(bytes, at + 30)? as usize;
    let comment_length = u16le(bytes, at + 32)? as usize;
    let disk = u16le(bytes, at + 34)?;
    let mut local_header_offset = u64::from(u32le(bytes, at + 42)?);
    let length = 46 + name_length + extra_length + comment_length;
    let record = bytes.get(at..at + length).ok_or(ZipFormatError)?;
    let name = decode_name(&record[46..46 + name_length], flags & FLAG_UTF8 != 0);
    let extra = record[46 + name_length..46 + name_length + extra_length].to_vec();
    // Only the size sentinels matter for the descriptor width.
    let zip64_sizes = compressed_size == u64::from(MAX32) || uncompressed_size == u64::from(MAX32);
    if zip64_sizes || local_header_offset == u64::from(MAX32) {
        let (uncompressed, compressed, offset) = zip64_values(
            &extra,
            uncompressed_size == u64::from(MAX32),
            compressed_size == u64::from(MAX32),
            local_header_offset == u64::from(MAX32),
        )?;
        if let Some(value) = uncompressed {
            uncompressed_size = value;
        }
        if let Some(value) = compressed {
            compressed_size = value;
        }
        if let Some(value) = offset {
            local_header_offset = value;
        }
    }
    if disk != 0 || flags & FLAG_ENCRYPTED != 0 || (method != 0 && method != 8) {
        return Err(ZipFormatError);
    }
    Ok(CentralParsed {
        entry: ZipEntry {
            name,
            method,
            flags,
            crc,
            compressed_size,
            uncompressed_size,
            local_header_offset,
            data_offset: 0,
            data_descriptor: false,
            zip64_sizes,
        },
        length,
    })
}

/// Reads and validates the central directory, returning
/// entries in local-header order — the order the bytes
/// actually appear in the file, which is what "manifest
/// first" means. The directory itself may list them in
/// any order (TS `parseZipArchive`).
pub fn parse_archive<R: Read + Seek>(reader: &mut R) -> ZipResult<Vec<ZipEntry>> {
    let file_size = reader
        .seek(SeekFrom::End(0))
        .map_err(|_| ZipFormatError)?;
    let directory = read_central_directory(reader, file_size)?;
    // The directory is capped at MAX_CENTRAL_DIRECTORY_BYTES,
    // so it is read whole; entry data never is.
    let mut bytes = vec![0u8; directory.size as usize];
    read_at(reader, directory.offset, &mut bytes)?;
    let mut parsed: Vec<CentralParsed> = Vec::with_capacity(directory.entries as usize);
    let mut position = 0usize;
    while position < bytes.len() {
        if parsed.len() as u64 >= directory.entries {
            return Err(ZipFormatError);
        }
        let record = parse_central_record(&bytes, position)?;
        position += record.length;
        parsed.push(record);
    }
    if parsed.len() as u64 != directory.entries {
        return Err(ZipFormatError);
    }
    parsed.sort_by_key(|record| record.entry.local_header_offset);
    let mut entries: Vec<ZipEntry> = Vec::with_capacity(parsed.len());
    for (index, mut record) in parsed.into_iter().enumerate() {
        if index > 0
            && record.entry.local_header_offset <= entries[index - 1].local_header_offset
        {
            return Err(ZipFormatError);
        }
        validate_local_header(reader, file_size, &mut record.entry, directory.offset)?;
        entries.push(record.entry);
    }
    // No entry's data may reach past the next entry (or
    // the directory, for the last).
    for index in 0..entries.len() {
        let next_offset = entries
            .get(index + 1)
            .map_or(directory.offset, |entry| entry.local_header_offset);
        let data_end = entries[index]
            .data_offset
            .checked_add(entries[index].compressed_size)
            .ok_or(ZipFormatError)?;
        if data_end > next_offset {
            return Err(ZipFormatError);
        }
    }
    Ok(entries)
}

fn validate_local_header<R: Read + Seek>(
    reader: &mut R,
    file_size: u64,
    entry: &mut ZipEntry,
    directory_offset: u64,
) -> ZipResult<()> {
    let mut header = [0u8; 30];
    read_at(reader, entry.local_header_offset, &mut header)?;
    if u32le(&header, 0)? != LOCAL_HEADER {
        return Err(ZipFormatError);
    }
    let flags = u16le(&header, 6)?;
    let method = u16le(&header, 8)?;
    if flags != entry.flags || method != entry.method {
        return Err(ZipFormatError);
    }
    let local_crc = u32le(&header, 14)?;
    let mut local_compressed = u64::from(u32le(&header, 18)?);
    let mut local_uncompressed = u64::from(u32le(&header, 22)?);
    let name_length = u16le(&header, 26)? as usize;
    let extra_length = u16le(&header, 28)? as usize;
    let mut name_bytes = vec![0u8; name_length];
    read_at(
        reader,
        entry.local_header_offset + 30,
        &mut name_bytes,
    )?;
    if decode_name(&name_bytes, flags & FLAG_UTF8 != 0) != entry.name {
        return Err(ZipFormatError);
    }
    entry.data_offset = entry.local_header_offset + 30 + name_length as u64 + extra_length as u64;
    if entry.data_offset > file_size {
        return Err(ZipFormatError);
    }
    entry.data_descriptor = flags & FLAG_DESCRIPTOR != 0;
    if !entry.data_descriptor {
        if local_compressed == u64::from(MAX32) || local_uncompressed == u64::from(MAX32) {
            let mut extra = vec![0u8; extra_length];
            read_at(
                reader,
                entry.local_header_offset + 30 + name_length as u64,
                &mut extra,
            )?;
            let (uncompressed, compressed, _) = zip64_values(
                &extra,
                local_uncompressed == u64::from(MAX32),
                local_compressed == u64::from(MAX32),
                false,
            )?;
            if let Some(value) = uncompressed {
                local_uncompressed = value;
            }
            if let Some(value) = compressed {
                local_compressed = value;
            }
        }
        if local_crc != entry.crc
            || local_compressed != entry.compressed_size
            || local_uncompressed != entry.uncompressed_size
        {
            return Err(ZipFormatError);
        }
    }
    let data_end = entry
        .data_offset
        .checked_add(entry.compressed_size)
        .ok_or(ZipFormatError)?;
    if data_end > file_size || data_end > directory_offset {
        return Err(ZipFormatError);
    }
    if entry.data_descriptor {
        validate_data_descriptor(reader, entry)?;
    }
    Ok(())
}

fn validate_data_descriptor<R: Read + Seek>(
    reader: &mut R,
    entry: &ZipEntry,
) -> ZipResult<()> {
    // 12 bytes (CRC + sizes), 16 with its signature; ZIP64
    // entries carry 8-byte sizes instead of 4-byte ones.
    let wide = entry.zip64_sizes;
    let data_end = entry.data_offset + entry.compressed_size;
    let mut probe = vec![0u8; if wide { 24 } else { 16 }];
    read_at(reader, data_end, &mut probe)?;
    let signed = u32le(&probe, 0)? == DATA_DESCRIPTOR;
    let at = if signed { 4 } else { 0 };
    let crc = u32le(&probe, at)?;
    let (compressed, uncompressed) = if wide {
        (u64le(&probe, at + 4)?, u64le(&probe, at + 12)?)
    } else {
        (
            u64::from(u32le(&probe, at + 4)?),
            u64::from(u32le(&probe, at + 8)?),
        )
    };
    if crc != entry.crc
        || compressed != entry.compressed_size
        || uncompressed != entry.uncompressed_size
    {
        return Err(ZipFormatError);
    }
    Ok(())
}

/// IEEE CRC-32 table, generated at compile time (as in
/// `zip_write`).
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    for &byte in data {
        c = CRC_TABLE[((c ^ u32::from(byte)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// A bounded reader over one entry's compressed bytes:
/// seeks per read and never hands out more than a slice.
struct SliceReader<'a, R: Read + Seek> {
    reader: &'a mut R,
    offset: u64,
    remaining: u64,
}

impl<R: Read + Seek> Read for SliceReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || out.is_empty() {
            return Ok(0);
        }
        let want = out
            .len()
            .min(READ_SLICE_BYTES)
            .min(self.remaining as usize);
        self.reader.seek(SeekFrom::Start(self.offset))?;
        let read = self.reader.read(&mut out[..want])?;
        self.offset += read as u64;
        self.remaining -= read as u64;
        Ok(read)
    }
}

/// Inflates one entry from the reader, handing each
/// output slice to `on_data` and verifying the recorded
/// CRC and uncompressed size at the end (TS
/// `inflateEntry`). A refusal from `on_data` stops the
/// inflation at once and reaches the caller unchanged.
pub fn inflate_entry<R: Read + Seek, F, E>(
    reader: &mut R,
    entry: &ZipEntry,
    on_data: &mut F,
) -> Result<(), InflateFailure<E>>
where
    F: FnMut(&[u8]) -> Result<(), E>,
{
    let mut crc = 0u32;
    let mut emitted = 0u64;
    if entry.method == 0 {
        let mut remaining = entry.compressed_size;
        let mut offset = entry.data_offset;
        if remaining == 0 {
            on_data(&[]).map_err(InflateFailure::Callback)?;
        } else {
            while remaining > 0 {
                let want = (remaining as usize).min(READ_SLICE_BYTES);
                let mut chunk = vec![0u8; want];
                read_at(reader, offset, &mut chunk)?;
                crc = crc32_update(crc, &chunk);
                emitted += want as u64;
                remaining -= want as u64;
                offset += want as u64;
                on_data(&chunk).map_err(InflateFailure::Callback)?;
            }
        }
    } else {
        let slice = SliceReader {
            reader,
            offset: entry.data_offset,
            remaining: entry.compressed_size,
        };
        let mut decoder = DeflateDecoder::new(slice);
        let mut buffer = [0u8; READ_SLICE_BYTES];
        loop {
            let read = decoder.read(&mut buffer).map_err(|_| InflateFailure::Format)?;
            if read == 0 {
                break;
            }
            crc = crc32_update(crc, &buffer[..read]);
            emitted += read as u64;
            on_data(&buffer[..read]).map_err(InflateFailure::Callback)?;
        }
    }
    // The recorded size is attacker-controlled but the
    // emitted bytes are not: a different total is corrupt
    // even when the checksum agrees with the record.
    if emitted != entry.uncompressed_size {
        return Err(InflateFailure::Format);
    }
    if crc != entry.crc {
        return Err(InflateFailure::Format);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write as _};

    #[derive(Clone)]
    struct FileSpec {
        name: &'static str,
        data: Vec<u8>,
        method: u16,
        descriptor: bool,
        zip64: bool,
        flags: u16,
        crc_override: Option<u32>,
        uncompressed_override: Option<u64>,
        compressed_delta: i64,
        local_name: Option<&'static str>,
        descriptor_crc_override: Option<u32>,
    }

    impl FileSpec {
        fn stored(name: &'static str, data: &[u8]) -> Self {
            Self {
                name,
                data: data.to_vec(),
                method: 0,
                descriptor: false,
                zip64: false,
                flags: 0,
                crc_override: None,
                uncompressed_override: None,
                compressed_delta: 0,
                local_name: None,
                descriptor_crc_override: None,
            }
        }
    }

    fn put16(out: &mut Vec<u8>, value: u16) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn put32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn put64(out: &mut Vec<u8>, value: u64) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    struct Built {
        bytes: Vec<u8>,
        offsets: Vec<u64>,
    }

    fn build(files: &[FileSpec], reverse_central: bool, zip64_entries: Option<u64>) -> Built {
        let mut out: Vec<u8> = Vec::new();
        let mut centrals: Vec<Vec<u8>> = Vec::new();
        let mut offsets = Vec::new();
        for file in files {
            let crc = file.crc_override.unwrap_or_else(|| crc32_update(0, &file.data));
            let payload = if file.method == 8 {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(&file.data).unwrap();
                encoder.finish().unwrap()
            } else {
                file.data.clone()
            };
            let compressed = payload.len() as u64;
            let recorded_compressed = (compressed as i64 + file.compressed_delta) as u64;
            let uncompressed = file.uncompressed_override.unwrap_or(file.data.len() as u64);
            let flags = FLAG_UTF8 | file.flags | if file.descriptor { FLAG_DESCRIPTOR } else { 0 };
            let offset = out.len() as u64;
            offsets.push(offset);
            let local_name = file.local_name.unwrap_or(file.name);
            put32(&mut out, LOCAL_HEADER);
            put16(&mut out, if file.zip64 { 45 } else { 20 });
            put16(&mut out, flags);
            put16(&mut out, file.method);
            put16(&mut out, 0);
            put16(&mut out, 0);
            if file.zip64 {
                put32(&mut out, crc);
                put32(&mut out, MAX32);
                put32(&mut out, MAX32);
            } else if file.descriptor {
                put32(&mut out, 0);
                put32(&mut out, 0);
                put32(&mut out, 0);
            } else {
                put32(&mut out, crc);
                put32(&mut out, recorded_compressed as u32);
                put32(&mut out, uncompressed as u32);
            }
            put16(&mut out, local_name.len() as u16);
            put16(&mut out, if file.zip64 { 20 } else { 0 });
            out.extend_from_slice(local_name.as_bytes());
            if file.zip64 {
                put16(&mut out, ZIP64_EXTRA_TAG);
                put16(&mut out, 16);
                put64(&mut out, uncompressed);
                put64(&mut out, recorded_compressed);
            }
            out.extend_from_slice(&payload);
            if file.descriptor {
                put32(&mut out, DATA_DESCRIPTOR);
                put32(&mut out, file.descriptor_crc_override.unwrap_or(crc));
                if file.zip64 {
                    put64(&mut out, recorded_compressed);
                    put64(&mut out, uncompressed);
                } else {
                    put32(&mut out, recorded_compressed as u32);
                    put32(&mut out, uncompressed as u32);
                }
            }
            let mut central = Vec::new();
            put32(&mut central, CENTRAL_HEADER);
            put16(&mut central, if file.zip64 { 0x032D } else { 0x0314 });
            put16(&mut central, if file.zip64 { 45 } else { 20 });
            put16(&mut central, flags);
            put16(&mut central, file.method);
            put16(&mut central, 0);
            put16(&mut central, 0);
            put32(&mut central, crc);
            if file.zip64 {
                put32(&mut central, MAX32);
                put32(&mut central, MAX32);
            } else {
                put32(&mut central, recorded_compressed as u32);
                put32(&mut central, uncompressed as u32);
            }
            put16(&mut central, file.name.len() as u16);
            put16(&mut central, if file.zip64 { 20 } else { 0 });
            put16(&mut central, 0);
            put16(&mut central, 0);
            put16(&mut central, 0);
            put32(&mut central, 0);
            put32(&mut central, offset as u32);
            central.extend_from_slice(file.name.as_bytes());
            if file.zip64 {
                put16(&mut central, ZIP64_EXTRA_TAG);
                put16(&mut central, 16);
                put64(&mut central, uncompressed);
                put64(&mut central, recorded_compressed);
            }
            centrals.push(central);
        }
        if reverse_central {
            centrals.reverse();
        }
        let directory_offset = out.len() as u64;
        let mut directory_size = 0u64;
        for central in &centrals {
            out.extend_from_slice(central);
            directory_size += central.len() as u64;
        }
        let count = files.len() as u64;
        if let Some(entries64) = zip64_entries {
            put32(&mut out, ZIP64_END);
            put64(&mut out, 44);
            put16(&mut out, 45);
            put16(&mut out, 45);
            put32(&mut out, 0);
            put32(&mut out, 0);
            put64(&mut out, entries64);
            put64(&mut out, entries64);
            put64(&mut out, directory_size);
            put64(&mut out, directory_offset);
            put32(&mut out, ZIP64_LOCATOR);
            put32(&mut out, 0);
            put64(&mut out, directory_offset + directory_size);
            put32(&mut out, 1);
            put32(&mut out, END_OF_CENTRAL);
            put16(&mut out, 0);
            put16(&mut out, 0);
            put16(&mut out, 0xFFFF);
            put16(&mut out, 0xFFFF);
            put32(&mut out, MAX32);
            put32(&mut out, MAX32);
            put16(&mut out, 0);
        } else {
            put32(&mut out, END_OF_CENTRAL);
            put16(&mut out, 0);
            put16(&mut out, 0);
            put16(&mut out, count as u16);
            put16(&mut out, count as u16);
            put32(&mut out, directory_size as u32);
            put32(&mut out, directory_offset as u32);
            put16(&mut out, 0);
        }
        Built { bytes: out, offsets }
    }

    fn parse(bytes: &[u8]) -> Result<Vec<ZipEntry>, ZipFormatError> {
        parse_archive(&mut Cursor::new(bytes.to_vec()))
    }

    fn inflate_all(bytes: &[u8], entry: &ZipEntry) -> Result<Vec<u8>, InflateFailure<String>> {
        let mut got = Vec::new();
        let mut cursor = Cursor::new(bytes.to_vec());
        inflate_entry(&mut cursor, entry, &mut |chunk: &[u8]| {
            got.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(got)
    }

    #[test]
    fn stored_round_trip_with_descriptor() {
        let mut second = FileSpec::stored("b.txt", b"second file");
        second.descriptor = true;
        let built = build(
            &[FileSpec::stored("a.txt", b"first"), second],
            false,
            None,
        );
        let entries = parse(&built.bytes).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a.txt");
        assert!(entries[1].data_descriptor);
        assert_eq!(inflate_all(&built.bytes, &entries[0]).unwrap(), b"first");
        assert_eq!(
            inflate_all(&built.bytes, &entries[1]).unwrap(),
            b"second file"
        );
    }

    #[test]
    fn deflated_round_trip() {
        let data: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let mut spec = FileSpec::stored("big.bin", &data);
        spec.method = 8;
        let built = build(&[spec], false, None);
        let entries = parse(&built.bytes).unwrap();
        assert_eq!(inflate_all(&built.bytes, &entries[0]).unwrap(), data);
    }

    #[test]
    fn central_order_is_local_order() {
        let built = build(
            &[
                FileSpec::stored("manifest.json", b"{}"),
                FileSpec::stored("spaces/s1/records.jsonl", b"[]"),
            ],
            true,
            None,
        );
        let entries = parse(&built.bytes).unwrap();
        assert_eq!(entries[0].name, "manifest.json");
        assert_eq!(entries[1].name, "spaces/s1/records.jsonl");
    }

    #[test]
    fn wrong_crc_fails_inflate() {
        let mut spec = FileSpec::stored("a.txt", b"hello world");
        spec.crc_override = Some(0xDEAD_BEEF);
        let built = build(&[spec], false, None);
        let entries = parse(&built.bytes).unwrap();
        assert!(matches!(
            inflate_all(&built.bytes, &entries[0]),
            Err(InflateFailure::Format)
        ));
    }

    #[test]
    fn wrong_uncompressed_size_fails_inflate() {
        let mut spec = FileSpec::stored("a.txt", b"hello");
        spec.uncompressed_override = Some(6);
        let built = build(&[spec], false, None);
        let entries = parse(&built.bytes).unwrap();
        assert!(matches!(
            inflate_all(&built.bytes, &entries[0]),
            Err(InflateFailure::Format)
        ));
    }

    #[test]
    fn corrupt_deflate_fails() {
        let mut spec = FileSpec::stored("a.txt", &[7u8; 5000]);
        spec.method = 8;
        let mut built = build(&[spec], false, None);
        // Flip a byte in the middle of the deflate payload.
        let at = built.offsets[0] as usize + 30 + "a.txt".len() + 4;
        built.bytes[at] ^= 0xFF;
        let entries = parse(&built.bytes).unwrap();
        assert!(matches!(
            inflate_all(&built.bytes, &entries[0]),
            Err(InflateFailure::Format)
        ));
    }

    #[test]
    fn encrypted_and_bad_method_refused() {
        let mut spec = FileSpec::stored("a.txt", b"x");
        spec.flags = FLAG_ENCRYPTED;
        assert!(parse(&build(&[spec], false, None).bytes).is_err());

        let mut spec = FileSpec::stored("a.txt", b"x");
        spec.method = 7;
        assert!(parse(&build(&[spec], false, None).bytes).is_err());
    }

    #[test]
    fn damaged_second_disk_refused() {
        let mut built = build(&[FileSpec::stored("a.txt", b"x")], false, None);
        let tail = built.bytes.len() - 22;
        built.bytes[tail + 4] = 1;
        assert!(parse(&built.bytes).is_err());
    }

    #[test]
    fn overlapping_entry_refused() {
        let mut first = FileSpec::stored("a.txt", b"short");
        first.compressed_delta = 100;
        let built = build(&[first, FileSpec::stored("b.txt", b"y")], false, None);
        assert!(parse(&built.bytes).is_err());
    }

    #[test]
    fn local_name_mismatch_refused() {
        let mut spec = FileSpec::stored("a.txt", b"x");
        spec.local_name = Some("b.txt");
        assert!(parse(&build(&[spec], false, None).bytes).is_err());
    }

    #[test]
    fn descriptor_crc_mismatch_refused() {
        let mut spec = FileSpec::stored("a.txt", b"hello");
        spec.descriptor = true;
        spec.descriptor_crc_override = Some(12345);
        assert!(parse(&build(&[spec], false, None).bytes).is_err());
    }

    #[test]
    fn too_many_entries_in_zip64_end_refused() {
        let built = build(
            &[FileSpec::stored("a.txt", b"x")],
            false,
            Some(100_001),
        );
        assert!(parse(&built.bytes).is_err());
    }

    #[test]
    fn zip64_sizes_entry_reads() {
        let mut spec = FileSpec::stored("a.txt", b"zip64 sized");
        spec.zip64 = true;
        let built = build(&[spec], false, None);
        let entries = parse(&built.bytes).unwrap();
        assert!(entries[0].zip64_sizes);
        assert_eq!(
            inflate_all(&built.bytes, &entries[0]).unwrap(),
            b"zip64 sized"
        );
    }

    #[test]
    fn callback_refusal_stops_inflation() {
        let data: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let mut spec = FileSpec::stored("big.bin", &data);
        spec.method = 8;
        let built = build(&[spec], false, None);
        let entries = parse(&built.bytes).unwrap();
        let mut emitted = 0usize;
        let mut cursor = Cursor::new(built.bytes.clone());
        let result = inflate_entry(&mut cursor, &entries[0], &mut |chunk: &[u8]| {
            emitted += chunk.len();
            if emitted > 100 {
                return Err("stop");
            }
            Ok(())
        });
        assert!(matches!(result, Err(InflateFailure::Callback("stop"))));
        assert!(emitted < data.len(), "stopped early at {emitted}");
    }

    #[test]
    fn garbage_is_unreadable() {
        assert!(parse(b"").is_err());
        assert!(parse(b"this is not a zip archive at all, nope").is_err());
    }
}




