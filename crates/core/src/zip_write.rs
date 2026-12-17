//! Stored-entry ZIP writer (ACC-17, Z1/Z2): no compression,
//! UTF-8 names, data descriptors for streamed files, ZIP64 only
//! where sizes or the entry count need it. One sink, called in
//! order; a closed sink aborts the archive.
//! TS source: apps/api/src/account/account-export.ts (writer),
//! apps/api/src/account/account-zip-format.ts (ZIP64 end records).

/// The importer holds one object and a copy of its name and
/// extra fields per entry (TS `MAX_ARCHIVE_ENTRIES`).
pub const MAX_ARCHIVE_ENTRIES: usize = 100_000;
/// Importer-side central directory budget (TS).
pub const MAX_CENTRAL_DIRECTORY_BYTES: usize = 16 * 1024 * 1024;

const LOCAL_HEADER: u32 = 0x0403_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const DATA_DESCRIPTOR: u32 = 0x0807_4b50;
const END_OF_CENTRAL: u32 = 0x0605_4b50;
const ZIP64_END: u32 = 0x0606_4b50;
const ZIP64_LOCATOR: u32 = 0x0706_4b50;
const MAX32: u64 = 0xFFFF_FFFF;
const FLAG_UTF8: u16 = 0x0800;
const FLAG_DESCRIPTOR: u16 = 0x0008;

/// Writer limits (Z2): sizes are errors, never truncations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ZipLimits {
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
}

impl ZipLimits {
    /// The export's limits (TS zipStream): one file below
    /// 4 GiB-1, the whole archive below 2^32 - 64 MiB.
    pub const EXPORT: Self = Self {
        max_file_bytes: 0xFFFF_FFFE,
        max_total_bytes: (1u64 << 32) - 64 * 1024 * 1024,
    };
}

/// Why a write stopped.
#[derive(Clone, Debug, PartialEq)]
pub enum ZipError {
    /// Path does not fit the u16 name length.
    PathTooLong { path: String },
    /// One file passed the per-file limit.
    FileTooLarge { path: String, limit: u64 },
    /// The archive passed the total limit.
    TotalTooLarge { limit: u64 },
    /// The sink is gone (the client stopped reading).
    Aborted,
    /// A second finish.
    AlreadyFinished,
    /// Entry count or directory size passed the archive budget.
    TooManyEntries,
    /// The archive broke mid-stream (source failed).
    Broken,
}

impl std::fmt::Display for ZipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PathTooLong { path } => {
                write!(f, "zip path too long: {path}")
            }
            Self::FileTooLarge { path, limit } => {
                write!(f, "zip file too large: {path} (limit {limit})")
            }
            Self::TotalTooLarge { limit } => {
                write!(f, "zip archive too large (limit {limit})")
            }
            Self::Aborted => write!(f, "zip sink closed"),
            Self::AlreadyFinished => write!(f, "zip archive already finished"),
            Self::Broken => write!(f, "zip archive broke mid-stream"),
            Self::TooManyEntries => {
                write!(
                    f,
                    "Account export has too many files or file names that are too long"
                )
            }
        }
    }
}

impl std::error::Error for ZipError {}

/// Where the archive bytes go, in order. Emission is async so
/// a slow consumer applies backpressure instead of buffering the
/// whole archive; `ZipError::Aborted` means stop.
pub trait ZipSink: Send {
    fn emit<'a>(
        &'a mut self,
        bytes: &'a [u8],
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), ZipError>> + Send + 'a>>;
}

impl ZipSink for Vec<u8> {
    fn emit<'a>(
        &'a mut self,
        bytes: &'a [u8],
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), ZipError>> + Send + 'a>> {
        Box::pin(async move {
            self.extend_from_slice(bytes);
            Ok(())
        })
    }
}

fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    for &byte in data {
        c = TABLE[((c ^ u32::from(byte)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// IEEE CRC-32 table, generated at compile time.
const TABLE: [u32; 256] = {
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

/// A DOS timestamp (2-second resolution, clamped to range).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DosTime {
    pub date: u16,
    pub time: u16,
}

impl DosTime {
    pub fn from_ymdhms(
        year: i64,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Self {
        let year = year.clamp(1980, 2107);
        let date = (((year - 1980) as u16) << 9) | ((month as u16) << 5) | (day as u16);
        let time = ((hour as u16) << 11) | ((minute as u16) << 5) | ((second / 2) as u16);
        Self { date, time }
    }
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

struct Central {
    name: Vec<u8>,
    flags: u16,
    crc: u32,
    size: u64,
    offset: u64,
    time: u16,
    date: u16,
    zip64: bool,
}

/// The stored-entry writer (Z1).
pub struct ZipWriter {
    limits: ZipLimits,
    entries: Vec<Central>,
    offset: u64,
    total: u64,
    finished: bool,
    directory_bytes: u64,
}

impl ZipWriter {
    pub fn new(limits: ZipLimits) -> Self {
        Self {
            limits,
            entries: Vec::new(),
            offset: 0,
            total: 0,
            finished: false,
            directory_bytes: 0,
        }
    }

    /// Entries written so far.
    pub fn entries(&self) -> usize {
        self.entries.len()
    }

    /// Raw bytes written so far (before the directory).
    pub fn bytes_written(&self) -> u64 {
        self.offset
    }

    /// Writes one stored file from its chunks. An empty file
    /// carries its zero crc and sizes in the local header; a
    /// streamed file uses a data descriptor (Z1).
    pub async fn file(
        &mut self,
        sink: &mut dyn ZipSink,
        path: &str,
        mtime: DosTime,
        chunks: &[Vec<u8>],
    ) -> Result<(), ZipError> {
        if self.finished {
            return Err(ZipError::AlreadyFinished);
        }
        let name = path.as_bytes();
        if name.len() > u16::MAX as usize {
            return Err(ZipError::PathTooLong {
                path: path.to_string(),
            });
        }
        let size: u64 = chunks.iter().map(|c| c.len() as u64).sum();
        if size > self.limits.max_file_bytes {
            return Err(ZipError::FileTooLarge {
                path: path.to_string(),
                limit: self.limits.max_file_bytes,
            });
        }
        if self.total + size > self.limits.max_total_bytes {
            return Err(ZipError::TotalTooLarge {
                limit: self.limits.max_total_bytes,
            });
        }
        if self.entries.len() + 1 > MAX_ARCHIVE_ENTRIES
            || self.directory_bytes + 46 + name.len() as u64 > MAX_CENTRAL_DIRECTORY_BYTES as u64
        {
            return Err(ZipError::TooManyEntries);
        }
        self.directory_bytes += 46 + name.len() as u64;
        let streamed = size > 0;
        let zip64_sizes = size >= MAX32;
        let zip64 = zip64_sizes;
        let version_needed: u16 = if zip64 { 45 } else { 20 };
        let flags = FLAG_UTF8 | if streamed { FLAG_DESCRIPTOR } else { 0 };
        let (time, date) = (mtime.time, mtime.date);
        let offset = self.offset;

        let mut header = Vec::with_capacity(30 + name.len() + 24);
        put_u32(&mut header, LOCAL_HEADER);
        put_u16(&mut header, version_needed);
        put_u16(&mut header, flags);
        put_u16(&mut header, 0);
        put_u16(&mut header, time);
        put_u16(&mut header, date);
        put_u32(&mut header, 0);
        if zip64_sizes {
            put_u32(&mut header, 0xFFFF_FFFF);
            put_u32(&mut header, 0xFFFF_FFFF);
        } else if streamed {
            put_u32(&mut header, 0);
            put_u32(&mut header, 0);
        } else {
            put_u32(&mut header, size as u32);
            put_u32(&mut header, size as u32);
        }
        put_u16(&mut header, name.len() as u16);
        let extra_len: u16 = if zip64_sizes { 16 } else { 0 };
        put_u16(&mut header, extra_len);
        header.extend_from_slice(name);
        if zip64_sizes {
            put_u16(&mut header, 0x0001);
            put_u16(&mut header, 16);
            put_u64(&mut header, 0);
            put_u64(&mut header, 0);
        }
        sink.emit(&header).await?;
        self.offset += header.len() as u64;

        let mut crc: u32 = 0;
        for chunk in chunks {
            crc = crc32_update(crc, chunk);
            sink.emit(chunk).await?;
            self.offset += chunk.len() as u64;
        }
        if streamed {
            let mut descriptor = Vec::with_capacity(if zip64_sizes { 24 } else { 16 });
            put_u32(&mut descriptor, DATA_DESCRIPTOR);
            put_u32(&mut descriptor, crc);
            if zip64_sizes {
                put_u64(&mut descriptor, size);
                put_u64(&mut descriptor, size);
            } else {
                put_u32(&mut descriptor, size as u32);
                put_u32(&mut descriptor, size as u32);
            }
            sink.emit(&descriptor).await?;
            self.offset += descriptor.len() as u64;
        }

        self.total += size;
        self.entries.push(Central {
            name: name.to_vec(),
            flags,
            crc,
            size,
            offset,
            time,
            date,
            zip64,
        });
        Ok(())
    }

    /// Writes the central directory and end records (Z2).
    pub async fn finish(&mut self, sink: &mut dyn ZipSink) -> Result<(), ZipError> {
        if self.finished {
            return Err(ZipError::AlreadyFinished);
        }
        self.finished = true;
        let directory_offset = self.offset;
        let count = self.entries.len() as u64;
        let mut directory = Vec::new();
        for entry in &self.entries {
            let version_needed: u16 = if entry.zip64 { 45 } else { 20 };
            let version_made_by: u16 = if entry.zip64 { 0x032D } else { 0x0314 };
            put_u32(&mut directory, CENTRAL_HEADER);
            put_u16(&mut directory, version_made_by);
            put_u16(&mut directory, version_needed);
            put_u16(&mut directory, entry.flags);
            put_u16(&mut directory, 0);
            put_u16(&mut directory, entry.time);
            put_u16(&mut directory, entry.date);
            put_u32(&mut directory, entry.crc);
            let zip64_sizes = entry.size >= MAX32;
            let zip64_offset = entry.offset >= MAX32;
            if zip64_sizes {
                put_u32(&mut directory, 0xFFFF_FFFF);
                put_u32(&mut directory, 0xFFFF_FFFF);
            } else {
                put_u32(&mut directory, entry.size as u32);
                put_u32(&mut directory, entry.size as u32);
            }
            put_u16(&mut directory, entry.name.len() as u16);
            let extra_len: u16 = match (zip64_sizes, zip64_offset) {
                (true, true) => 24,
                (true, false) | (false, true) => 16,
                (false, false) => 0,
            };
            put_u16(&mut directory, extra_len);
            put_u16(&mut directory, 0);
            put_u16(&mut directory, 0);
            put_u16(&mut directory, 0);
            put_u32(&mut directory, 0);
            if zip64_offset {
                put_u32(&mut directory, 0xFFFF_FFFF);
            } else {
                put_u32(&mut directory, entry.offset as u32);
            }
            directory.extend_from_slice(&entry.name);
            if extra_len > 0 {
                put_u16(&mut directory, 0x0001);
                put_u16(&mut directory, extra_len - 4);
                if zip64_sizes {
                    put_u64(&mut directory, entry.size);
                    put_u64(&mut directory, entry.size);
                }
                if zip64_offset {
                    put_u64(&mut directory, entry.offset);
                }
            }
        }
        let directory_size = directory.len() as u64;
        sink.emit(&directory).await?;
        self.offset += directory_size;

        let saturate = |value: u64| -> u32 {
            if value >= MAX32 {
                0xFFFF_FFFF
            } else {
                value as u32
            }
        };
        let need64 = count >= 0xFFFF || directory_size >= MAX32 || directory_offset >= MAX32;
        let mut tail = Vec::with_capacity(56 + 20 + 22);
        if need64 {
            put_u32(&mut tail, ZIP64_END);
            put_u64(&mut tail, 44);
            put_u16(&mut tail, 0x032D);
            put_u16(&mut tail, 45);
            put_u32(&mut tail, 0);
            put_u32(&mut tail, 0);
            put_u64(&mut tail, count);
            put_u64(&mut tail, count);
            put_u64(&mut tail, directory_size);
            put_u64(&mut tail, directory_offset);
            put_u32(&mut tail, ZIP64_LOCATOR);
            put_u32(&mut tail, 0);
            put_u64(&mut tail, directory_offset + directory_size);
            put_u32(&mut tail, 1);
        }
        put_u32(&mut tail, END_OF_CENTRAL);
        put_u16(&mut tail, 0);
        put_u16(&mut tail, 0);
        put_u16(
            &mut tail,
            if count >= 0xFFFF {
                0xFFFF
            } else {
                count as u16
            },
        );
        put_u16(
            &mut tail,
            if count >= 0xFFFF {
                0xFFFF
            } else {
                count as u16
            },
        );
        put_u32(&mut tail, saturate(directory_size));
        put_u32(&mut tail, saturate(directory_offset));
        put_u16(&mut tail, 0);
        sink.emit(&tail).await?;
        self.offset += tail.len() as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> DosTime {
        DosTime::from_ymdhms(2026, 12, 2, 15, 4, 5)
    }

    #[test]
    fn crc_matches_known_values() {
        assert_eq!(crc32_update(0, b""), 0);
        assert_eq!(crc32_update(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(
            crc32_update(crc32_update(0, b"1234"), b"56789"),
            0xCBF4_3926
        );
    }

    #[tokio::test]
    async fn two_files_round_trip_shape() {
        let mut sink: Vec<u8> = Vec::new();
        let mut zip = ZipWriter::new(ZipLimits::EXPORT);
        zip.file(&mut sink, "a.txt", at(), &[b"hello".to_vec()])
            .await
            .unwrap();
        zip.file(&mut sink, "empty.txt", at(), &[]).await.unwrap();
        zip.finish(&mut sink).await.unwrap();
        // Local headers.
        assert_eq!(&sink[0..4], &LOCAL_HEADER.to_le_bytes());
        // End record signature present at the tail.
        let tail = &sink[sink.len() - 22..];
        assert_eq!(&tail[0..4], &END_OF_CENTRAL.to_le_bytes());
        let count = u16::from_le_bytes([tail[10], tail[11]]);
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn limits_are_errors() {
        let mut sink: Vec<u8> = Vec::new();
        let mut zip = ZipWriter::new(ZipLimits {
            max_file_bytes: 2,
            max_total_bytes: 10,
        });
        let err = zip
            .file(&mut sink, "big", at(), &[b"123".to_vec()])
            .await
            .unwrap_err();
        assert!(matches!(err, ZipError::FileTooLarge { .. }));
        let err = zip
            .file(&mut sink, "ok", at(), &[b"12".to_vec(), b"34".to_vec()])
            .await
            .unwrap_err();
        assert!(matches!(err, ZipError::FileTooLarge { .. }));
    }
}
