//! Pure-Rust `.zip` archive reader and writer.
//!
//! [`ZipReader`] and [`ZipWriter`] operate on byte slices and [`Vec<u8>`] in `#![no_std]` +
//! `alloc` environments. When the `std` feature is also enabled, [`ZipStreamReader`] and
//! [`ZipStreamWriter`] read and write archives over [`std::io::Read`] + [`std::io::Seek`] and
//! [`std::io::Write`] streams as well as filesystem paths.
//!
//! ```
//! use miniz_nrp::Level;
//! use miniz_nrp::zip::{ZipReader, ZipWriter};
//!
//! let mut writer = ZipWriter::new();
//! writer.add_directory("docs").unwrap();
//! writer.add_file("docs/hello.txt", b"Hello from miniz_nrp!", Level::DEFAULT).unwrap();
//! let archive = writer.finish().unwrap();
//!
//! let reader = ZipReader::new(&archive).unwrap();
//! assert_eq!(reader.len(), 2);
//! let content = reader.extract_by_name("docs/hello.txt", 1024).unwrap();
//! assert_eq!(content, b"Hello from miniz_nrp!");
//! ```

#![cfg_attr(docsrs, doc(cfg(feature = "zip")))]

#[cfg(feature = "std")]
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
#[cfg(feature = "std")]
use std::fs::File;
#[cfg(feature = "std")]
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
#[cfg(feature = "std")]
use std::path::Path;

#[cfg(feature = "std")]
use crate::Decompressor;
#[cfg(feature = "std")]
use crate::crc32_update;
use crate::{Compressor, DecompressError, Flush, Format, Level, Options, Strategy, crc32};

const LFH_SIGNATURE: u32 = 0x0403_4B50;
const CDFH_SIGNATURE: u32 = 0x0201_4B50;
const EOCD_SIGNATURE: u32 = 0x0605_4B50;
const ZIP64_EOCD_SIGNATURE: u32 = 0x0606_4B50;
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4B50;

const LFH_FIXED_LEN: usize = 30;
const CDFH_FIXED_LEN: usize = 46;
const EOCD_FIXED_LEN: usize = 22;
const ZIP64_LOCATOR_LEN: usize = 20;
const ZIP64_EOCD_MIN_LEN: usize = 56;
const MAX_EOCD_SEARCH: u64 = EOCD_FIXED_LEN as u64 + u16::MAX as u64;

const FLAG_ENCRYPTED: u16 = 0x0001;
const FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
const FLAG_STRONG_ENCRYPTED: u16 = 0x0040;
const FLAG_UTF8: u16 = 0x0800;

const ZIP64_EXTRA_TAG: u16 = 0x0001;
const DEFAULT_DOS_DATE: u16 = 0x0021; // 1980-01-01
const DOS_ATTR_DIRECTORY: u32 = 0x10;

#[cfg(feature = "std")]
const STREAM_BUF_LEN: usize = 8 * 1024;

/// How an entry's payload is stored inside a `.zip` archive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CompressionMethod {
    /// Method `0`: stored uncompressed as raw bytes.
    Stored,
    /// Method `8`: compressed as a raw DEFLATE stream (RFC 1951).
    #[default]
    Deflate,
}

impl CompressionMethod {
    /// The 16-bit PKWARE compression method code (`0` for [`Stored`](Self::Stored), `8` for
    /// [`Deflate`](Self::Deflate)).
    #[must_use]
    pub const fn to_u16(self) -> u16 {
        match self {
            CompressionMethod::Stored => 0,
            CompressionMethod::Deflate => 8,
        }
    }

    /// Decodes a 16-bit PKWARE compression method code, if supported.
    #[must_use]
    pub const fn from_u16(code: u16) -> Option<Self> {
        match code {
            0 => Some(CompressionMethod::Stored),
            8 => Some(CompressionMethod::Deflate),
            _ => None,
        }
    }
}

/// Why reading or writing a `.zip` archive failed.
#[derive(Debug)]
pub enum ZipError {
    /// Missing signature, truncated header, invalid UTF-8 string, or out-of-bounds offset.
    InvalidArchive,
    /// A `.zip` feature not supported by this implementation (such as encryption, multi-disk
    /// spanning, or compression methods other than `Stored` and `Deflate`).
    UnsupportedFeature,
    /// Extracted payload CRC-32 did not match the archive header.
    CrcMismatch,
    /// Compressed or uncompressed size did not match the archive header or exceeded `.zip`
    /// field limits.
    SizeMismatch,
    /// No entry with the requested index or name exists in the archive.
    EntryNotFound,
    /// Uncompressed entry size exceeds the caller's `max_output_len` limit (or `usize::MAX`).
    OutputTooLarge,
    /// Decompressing a DEFLATE entry failed.
    Decompress(DecompressError),
    /// An underlying [`std::io::Error`] occurred while reading, seeking, or writing.
    #[cfg(feature = "std")]
    #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
    Io(io::Error),
}

impl fmt::Display for ZipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ZipError::InvalidArchive => f.write_str("invalid or truncated .zip archive"),
            ZipError::UnsupportedFeature => f.write_str("unsupported .zip archive feature"),
            ZipError::CrcMismatch => f.write_str(".zip entry CRC-32 checksum mismatch"),
            ZipError::SizeMismatch => f.write_str(".zip entry size mismatch"),
            ZipError::EntryNotFound => f.write_str(".zip entry not found"),
            ZipError::OutputTooLarge => f.write_str(".zip entry exceeds maximum output size"),
            ZipError::Decompress(err) => write!(f, ".zip DEFLATE error: {err}"),
            #[cfg(feature = "std")]
            ZipError::Io(err) => write!(f, ".zip I/O error: {err}"),
        }
    }
}

impl core::error::Error for ZipError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            ZipError::Decompress(err) => Some(err),
            #[cfg(feature = "std")]
            ZipError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<DecompressError> for ZipError {
    fn from(err: DecompressError) -> Self {
        match err {
            DecompressError::OutputTooLarge => ZipError::OutputTooLarge,
            other => ZipError::Decompress(other),
        }
    }
}

#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl From<io::Error> for ZipError {
    fn from(err: io::Error) -> Self {
        ZipError::Io(err)
    }
}

/// Metadata for a single file or directory in a `.zip` Central Directory.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ZipEntry {
    /// Raw archive path as stored in the Central Directory.
    ///
    /// Always call [`ZipEntry::sanitized_name`] before joining an untrusted entry name onto a
    /// host filesystem path.
    pub name: String,
    /// How the entry's payload is stored.
    pub method: CompressionMethod,
    /// Uncompressed CRC-32 checksum recorded in the archive.
    pub crc32: u32,
    /// Compressed payload byte length.
    pub compressed_size: u64,
    /// Uncompressed payload byte length.
    pub uncompressed_size: u64,
    /// Raw MS-DOS modification time.
    pub dos_time: u16,
    /// Raw MS-DOS modification date.
    pub dos_date: u16,
    /// External file attributes (low byte holds MS-DOS attributes; upper 16 bits often hold
    /// Unix permissions).
    pub external_attr: u32,
    /// Optional entry comment from the Central Directory.
    pub comment: String,
}

impl ZipEntry {
    /// Whether this entry represents a directory (its name ends with `'/'` or `'\\'`).
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.name.ends_with('/') || self.name.ends_with('\\')
    }

    /// Returns `Some(&self.name)` only if the entry path is a safe relative path free of
    /// Zip-Slip traversal vectors, or `None` if it is empty or contains:
    ///
    /// - NUL bytes (`'\0'`),
    /// - a leading `'/'` or `'\\'` (absolute or UNC path),
    /// - `':'` (Windows drive letters such as `C:` or NTFS alternate data streams), or
    /// - any `"."` or `".."` path segment (split on both `'/'` and `'\\'`).
    #[must_use]
    pub fn sanitized_name(&self) -> Option<&str> {
        let name = self.name.as_str();
        if name.is_empty()
            || name.contains('\0')
            || name.contains(':')
            || name.starts_with('/')
            || name.starts_with('\\')
        {
            return None;
        }
        let mut has_component = false;
        for segment in name.split(['/', '\\']) {
            if segment == "." || segment == ".." {
                return None;
            }
            if !segment.is_empty() {
                has_component = true;
            }
        }
        if has_component { Some(name) } else { None }
    }
}

/// Per-entry compression and metadata options for [`ZipWriter::add_file_with_options`] and
/// [`ZipStreamWriter::add_file_with_options`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ZipFileOptions {
    /// Compression method (`Stored` or `Deflate`).
    pub method: CompressionMethod,
    /// Compression level used when `method` is [`CompressionMethod::Deflate`].
    pub level: Level,
    /// Compression strategy used when `method` is [`CompressionMethod::Deflate`].
    pub strategy: Strategy,
    /// When `true`, falls back to [`CompressionMethod::Stored`] automatically if the DEFLATE
    /// output is at least as large as the uncompressed input.
    pub store_if_incompressible: bool,
    /// Raw MS-DOS modification time (`0` = `00:00:00` by default).
    pub dos_time: u16,
    /// Raw MS-DOS modification date (`0x0021` = `1980-01-01` by default).
    pub dos_date: u16,
    /// External file attributes (`0` by default).
    pub external_attr: u32,
    /// Optional entry comment written to the Central Directory.
    pub comment: String,
}

impl Default for ZipFileOptions {
    fn default() -> Self {
        ZipFileOptions::new()
    }
}

impl ZipFileOptions {
    /// Default options: [`CompressionMethod::Deflate`] at [`Level::DEFAULT`] with
    /// [`Strategy::Default`], deterministic `1980-01-01 00:00:00` MS-DOS timestamp, and no
    /// comment.
    #[must_use]
    pub const fn new() -> Self {
        ZipFileOptions {
            method: CompressionMethod::Deflate,
            level: Level::DEFAULT,
            strategy: Strategy::Default,
            store_if_incompressible: false,
            dos_time: 0,
            dos_date: DEFAULT_DOS_DATE,
            external_attr: 0,
            comment: String::new(),
        }
    }

    /// Options derived from `level`, selecting [`CompressionMethod::Stored`] when
    /// `level == Level::NONE` and [`CompressionMethod::Deflate`] otherwise.
    #[must_use]
    pub const fn from_level(level: Level) -> Self {
        let method = if matches!(level.get(), Some(0)) {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflate
        };
        ZipFileOptions {
            method,
            level,
            strategy: Strategy::Default,
            store_if_incompressible: false,
            dos_time: 0,
            dos_date: DEFAULT_DOS_DATE,
            external_attr: 0,
            comment: String::new(),
        }
    }

    /// Sets the [`CompressionMethod`].
    #[must_use]
    pub const fn method(mut self, method: CompressionMethod) -> Self {
        self.method = method;
        self
    }

    /// Sets the [`Level`] (and switches `method` to [`CompressionMethod::Stored`] if `level`
    /// is [`Level::NONE`]).
    #[must_use]
    pub const fn level(mut self, level: Level) -> Self {
        self.level = level;
        if matches!(level.get(), Some(0)) {
            self.method = CompressionMethod::Stored;
        }
        self
    }

    /// Sets the DEFLATE [`Strategy`].
    #[must_use]
    pub const fn strategy(mut self, strategy: Strategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Configures whether incompressible [`CompressionMethod::Deflate`] payloads automatically
    /// fall back to [`CompressionMethod::Stored`].
    #[must_use]
    pub const fn store_if_incompressible(mut self, enabled: bool) -> Self {
        self.store_if_incompressible = enabled;
        self
    }

    /// Sets the raw MS-DOS modification `dos_date` and `dos_time`.
    #[must_use]
    pub const fn last_modified_dos(mut self, dos_date: u16, dos_time: u16) -> Self {
        self.dos_date = dos_date;
        self.dos_time = dos_time;
        self
    }

    /// Sets the 32-bit external file attributes.
    #[must_use]
    pub const fn external_attr(mut self, external_attr: u32) -> Self {
        self.external_attr = external_attr;
        self
    }

    /// Sets the Central Directory entry comment.
    #[must_use]
    pub fn comment(mut self, comment: impl Into<String>) -> Self {
        self.comment = comment.into();
        self
    }
}

#[inline]
fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

#[inline]
fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

#[inline]
fn read_u64_le(buf: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
        buf[offset + 4],
        buf[offset + 5],
        buf[offset + 6],
        buf[offset + 7],
    ])
}

struct RawEocd {
    eocd_offset: u64,
    disk_num: u16,
    cd_disk: u16,
    disk_entries: u16,
    total_entries: u16,
    cd_size: u32,
    cd_offset: u32,
    comment: String,
    zip64_eocd_offset: Option<u64>,
}

struct ParsedEocd {
    total_entries: u64,
    cd_size: u64,
    cd_offset: u64,
    upper_bound: u64,
    comment: String,
}

fn find_raw_eocd(tail: &[u8], tail_start: u64, archive_len: u64) -> Result<RawEocd, ZipError> {
    if tail.len() < EOCD_FIXED_LEN {
        return Err(ZipError::InvalidArchive);
    }
    let mut pos = tail.len() - EOCD_FIXED_LEN;
    loop {
        if read_u32_le(tail, pos) == EOCD_SIGNATURE {
            let comment_len = usize::from(read_u16_le(tail, pos + 20));
            let expected_end = pos
                .checked_add(EOCD_FIXED_LEN)
                .and_then(|n| n.checked_add(comment_len));
            if expected_end == Some(tail.len()) {
                let eocd_offset = tail_start
                    .checked_add(pos as u64)
                    .ok_or(ZipError::InvalidArchive)?;
                if eocd_offset.checked_add(EOCD_FIXED_LEN as u64 + comment_len as u64)
                    != Some(archive_len)
                {
                    return Err(ZipError::InvalidArchive);
                }
                let comment_bytes = &tail[pos + EOCD_FIXED_LEN..pos + EOCD_FIXED_LEN + comment_len];
                let comment =
                    core::str::from_utf8(comment_bytes).map_err(|_| ZipError::InvalidArchive)?;

                let zip64_eocd_offset = if pos >= ZIP64_LOCATOR_LEN
                    && read_u32_le(tail, pos - ZIP64_LOCATOR_LEN) == ZIP64_LOCATOR_SIGNATURE
                {
                    let loc = pos - ZIP64_LOCATOR_LEN;
                    let z64_disk = read_u32_le(tail, loc + 4);
                    let z64_off = read_u64_le(tail, loc + 8);
                    let total_disks = read_u32_le(tail, loc + 16);
                    if z64_disk != 0 || total_disks > 1 {
                        return Err(ZipError::UnsupportedFeature);
                    }
                    Some(z64_off)
                } else {
                    None
                };

                return Ok(RawEocd {
                    eocd_offset,
                    disk_num: read_u16_le(tail, pos + 4),
                    cd_disk: read_u16_le(tail, pos + 6),
                    disk_entries: read_u16_le(tail, pos + 8),
                    total_entries: read_u16_le(tail, pos + 10),
                    cd_size: read_u32_le(tail, pos + 12),
                    cd_offset: read_u32_le(tail, pos + 16),
                    comment: String::from(comment),
                    zip64_eocd_offset,
                });
            }
        }
        if pos == 0 {
            break;
        }
        pos -= 1;
    }
    Err(ZipError::InvalidArchive)
}

fn parse_zip64_eocd(
    record: &[u8],
    z64_offset: u64,
    eocd_offset: u64,
    comment: String,
) -> Result<ParsedEocd, ZipError> {
    if record.len() < ZIP64_EOCD_MIN_LEN || read_u32_le(record, 0) != ZIP64_EOCD_SIGNATURE {
        return Err(ZipError::InvalidArchive);
    }
    let disk_num = read_u32_le(record, 16);
    let cd_disk = read_u32_le(record, 20);
    let disk_entries = read_u64_le(record, 24);
    let total_entries = read_u64_le(record, 32);
    let cd_size = read_u64_le(record, 40);
    let cd_offset = read_u64_le(record, 48);
    if disk_num != 0 || cd_disk != 0 || disk_entries != total_entries {
        return Err(ZipError::UnsupportedFeature);
    }
    if z64_offset > eocd_offset.saturating_sub(ZIP64_LOCATOR_LEN as u64) {
        return Err(ZipError::InvalidArchive);
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or(ZipError::InvalidArchive)?;
    if cd_end > z64_offset {
        return Err(ZipError::InvalidArchive);
    }
    Ok(ParsedEocd {
        total_entries,
        cd_size,
        cd_offset,
        upper_bound: z64_offset,
        comment,
    })
}

fn finalize_standard_eocd(raw: RawEocd) -> Result<ParsedEocd, ZipError> {
    if raw.disk_num != 0 || raw.cd_disk != 0 || raw.disk_entries != raw.total_entries {
        return Err(ZipError::UnsupportedFeature);
    }
    let cd_offset = u64::from(raw.cd_offset);
    let cd_size = u64::from(raw.cd_size);
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or(ZipError::InvalidArchive)?;
    if cd_end > raw.eocd_offset {
        return Err(ZipError::InvalidArchive);
    }
    Ok(ParsedEocd {
        total_entries: u64::from(raw.total_entries),
        cd_size,
        cd_offset,
        upper_bound: raw.eocd_offset,
        comment: raw.comment,
    })
}

fn parse_zip64_extra(
    extra: &[u8],
    uncomp: &mut u64,
    comp: &mut u64,
    local_offset: &mut u64,
    disk_start: &mut u32,
) -> Result<(), ZipError> {
    let need_uncomp = *uncomp == u64::from(u32::MAX);
    let need_comp = *comp == u64::from(u32::MAX);
    let need_offset = *local_offset == u64::from(u32::MAX);
    let need_disk = *disk_start == u32::from(u16::MAX);

    let mut pos = 0usize;
    while let Some(header_end) = pos.checked_add(4) {
        if header_end > extra.len() {
            break;
        }
        let tag = read_u16_le(extra, pos);
        let block_len = usize::from(read_u16_le(extra, pos + 2));
        let block_end = header_end
            .checked_add(block_len)
            .ok_or(ZipError::InvalidArchive)?;
        if block_end > extra.len() {
            return Err(ZipError::InvalidArchive);
        }
        if tag == ZIP64_EXTRA_TAG {
            let block = &extra[header_end..block_end];
            let mut cursor = 0usize;
            if need_uncomp {
                let next = cursor.checked_add(8).ok_or(ZipError::InvalidArchive)?;
                if next > block.len() {
                    return Err(ZipError::InvalidArchive);
                }
                *uncomp = read_u64_le(block, cursor);
                cursor = next;
            }
            if need_comp {
                let next = cursor.checked_add(8).ok_or(ZipError::InvalidArchive)?;
                if next > block.len() {
                    return Err(ZipError::InvalidArchive);
                }
                *comp = read_u64_le(block, cursor);
                cursor = next;
            }
            if need_offset {
                let next = cursor.checked_add(8).ok_or(ZipError::InvalidArchive)?;
                if next > block.len() {
                    return Err(ZipError::InvalidArchive);
                }
                *local_offset = read_u64_le(block, cursor);
                cursor = next;
            }
            if need_disk {
                let next = cursor.checked_add(4).ok_or(ZipError::InvalidArchive)?;
                if next > block.len() {
                    return Err(ZipError::InvalidArchive);
                }
                *disk_start = read_u32_le(block, cursor);
            }
            return Ok(());
        }
        pos = block_end;
    }
    Err(ZipError::InvalidArchive)
}

fn parse_central_directory(
    cd_bytes: &[u8],
    eocd: &ParsedEocd,
) -> Result<(Vec<ZipEntry>, Vec<u64>), ZipError> {
    let max_possible = cd_bytes.len() / CDFH_FIXED_LEN;
    let count = usize::try_from(eocd.total_entries).map_err(|_| ZipError::InvalidArchive)?;
    if count > max_possible {
        return Err(ZipError::InvalidArchive);
    }

    let mut entries = Vec::with_capacity(count);
    let mut local_offsets = Vec::with_capacity(count);
    let mut pos = 0usize;

    for _ in 0..count {
        let fixed_end = pos
            .checked_add(CDFH_FIXED_LEN)
            .ok_or(ZipError::InvalidArchive)?;
        if fixed_end > cd_bytes.len() || read_u32_le(cd_bytes, pos) != CDFH_SIGNATURE {
            return Err(ZipError::InvalidArchive);
        }

        let flags = read_u16_le(cd_bytes, pos + 8);
        if (flags & (FLAG_ENCRYPTED | FLAG_STRONG_ENCRYPTED)) != 0 {
            return Err(ZipError::UnsupportedFeature);
        }
        let method_code = read_u16_le(cd_bytes, pos + 10);
        let method =
            CompressionMethod::from_u16(method_code).ok_or(ZipError::UnsupportedFeature)?;

        let dos_time = read_u16_le(cd_bytes, pos + 12);
        let dos_date = read_u16_le(cd_bytes, pos + 14);
        let entry_crc = read_u32_le(cd_bytes, pos + 16);
        let mut compressed_size = u64::from(read_u32_le(cd_bytes, pos + 20));
        let mut uncompressed_size = u64::from(read_u32_le(cd_bytes, pos + 24));
        let name_len = usize::from(read_u16_le(cd_bytes, pos + 28));
        let extra_len = usize::from(read_u16_le(cd_bytes, pos + 30));
        let comment_len = usize::from(read_u16_le(cd_bytes, pos + 32));
        let mut disk_start = u32::from(read_u16_le(cd_bytes, pos + 34));
        let external_attr = read_u32_le(cd_bytes, pos + 38);
        let mut local_offset = u64::from(read_u32_le(cd_bytes, pos + 42));

        let name_end = fixed_end
            .checked_add(name_len)
            .ok_or(ZipError::InvalidArchive)?;
        let extra_end = name_end
            .checked_add(extra_len)
            .ok_or(ZipError::InvalidArchive)?;
        let entry_end = extra_end
            .checked_add(comment_len)
            .ok_or(ZipError::InvalidArchive)?;
        if entry_end > cd_bytes.len() {
            return Err(ZipError::InvalidArchive);
        }

        let name = core::str::from_utf8(&cd_bytes[fixed_end..name_end])
            .map_err(|_| ZipError::InvalidArchive)?;
        let extra = &cd_bytes[name_end..extra_end];
        let comment = core::str::from_utf8(&cd_bytes[extra_end..entry_end])
            .map_err(|_| ZipError::InvalidArchive)?;

        if uncompressed_size == u64::from(u32::MAX)
            || compressed_size == u64::from(u32::MAX)
            || local_offset == u64::from(u32::MAX)
            || disk_start == u32::from(u16::MAX)
        {
            parse_zip64_extra(
                extra,
                &mut uncompressed_size,
                &mut compressed_size,
                &mut local_offset,
                &mut disk_start,
            )?;
        }

        if disk_start != 0 {
            return Err(ZipError::UnsupportedFeature);
        }
        if local_offset >= eocd.cd_offset || eocd.cd_offset > eocd.upper_bound {
            return Err(ZipError::InvalidArchive);
        }

        entries.push(ZipEntry {
            name: String::from(name),
            method,
            crc32: entry_crc,
            compressed_size,
            uncompressed_size,
            dos_time,
            dos_date,
            external_attr,
            comment: String::from(comment),
        });
        local_offsets.push(local_offset);
        pos = entry_end;
    }

    if pos != cd_bytes.len() {
        return Err(ZipError::InvalidArchive);
    }

    Ok((entries, local_offsets))
}

fn validate_local_header(
    lfh: &[u8; LFH_FIXED_LEN],
    entry: &ZipEntry,
    local_offset: u64,
    cd_offset: u64,
) -> Result<u64, ZipError> {
    if read_u32_le(lfh, 0) != LFH_SIGNATURE {
        return Err(ZipError::InvalidArchive);
    }
    let flags = read_u16_le(lfh, 6);
    if (flags & (FLAG_ENCRYPTED | FLAG_STRONG_ENCRYPTED)) != 0 {
        return Err(ZipError::UnsupportedFeature);
    }
    let method_code = read_u16_le(lfh, 8);
    let Some(local_method) = CompressionMethod::from_u16(method_code) else {
        return Err(ZipError::UnsupportedFeature);
    };
    if local_method != entry.method {
        return Err(ZipError::InvalidArchive);
    }

    if (flags & FLAG_DATA_DESCRIPTOR) == 0 {
        let local_crc = read_u32_le(lfh, 14);
        let local_comp = read_u32_le(lfh, 18);
        let local_uncomp = read_u32_le(lfh, 22);
        if local_crc != entry.crc32 {
            return Err(ZipError::CrcMismatch);
        }
        if local_comp != u32::MAX && u64::from(local_comp) != entry.compressed_size {
            return Err(ZipError::SizeMismatch);
        }
        if local_uncomp != u32::MAX && u64::from(local_uncomp) != entry.uncompressed_size {
            return Err(ZipError::SizeMismatch);
        }
    }

    let local_name_len = u64::from(read_u16_le(lfh, 26));
    let local_extra_len = u64::from(read_u16_le(lfh, 28));
    let data_offset = local_offset
        .checked_add(LFH_FIXED_LEN as u64)
        .and_then(|n| n.checked_add(local_name_len))
        .and_then(|n| n.checked_add(local_extra_len))
        .ok_or(ZipError::InvalidArchive)?;
    let data_end = data_offset
        .checked_add(entry.compressed_size)
        .ok_or(ZipError::InvalidArchive)?;
    if data_end > cd_offset {
        return Err(ZipError::InvalidArchive);
    }
    Ok(data_offset)
}

/// Zero-copy `.zip` archive reader over an in-memory byte slice (`#![no_std]` + `alloc`).
#[derive(Clone, Debug)]
pub struct ZipReader<'a> {
    data: &'a [u8],
    cd_offset: u64,
    entries: Vec<ZipEntry>,
    local_offsets: Vec<u64>,
    comment: String,
}

impl<'a> ZipReader<'a> {
    /// Parses the End of Central Directory and Central Directory of `data`.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::InvalidArchive`] if `data` is not a valid `.zip` archive or has
    /// truncated headers, or [`ZipError::UnsupportedFeature`] if it uses encryption,
    /// multi-disk spanning, or an unsupported compression method.
    pub fn new(data: &'a [u8]) -> Result<Self, ZipError> {
        if data.len() < EOCD_FIXED_LEN {
            return Err(ZipError::InvalidArchive);
        }
        let archive_len = data.len() as u64;
        let tail_start = archive_len.saturating_sub(MAX_EOCD_SEARCH);
        let tail_pos = usize::try_from(tail_start).map_err(|_| ZipError::InvalidArchive)?;
        let raw = find_raw_eocd(&data[tail_pos..], tail_start, archive_len)?;

        let eocd = if let Some(z64_off) = raw.zip64_eocd_offset {
            let z64_pos = usize::try_from(z64_off).map_err(|_| ZipError::InvalidArchive)?;
            let z64_end = z64_pos
                .checked_add(ZIP64_EOCD_MIN_LEN)
                .ok_or(ZipError::InvalidArchive)?;
            if z64_end > data.len() {
                return Err(ZipError::InvalidArchive);
            }
            parse_zip64_eocd(
                &data[z64_pos..z64_end],
                z64_off,
                raw.eocd_offset,
                raw.comment,
            )?
        } else {
            finalize_standard_eocd(raw)?
        };

        let cd_start = usize::try_from(eocd.cd_offset).map_err(|_| ZipError::InvalidArchive)?;
        let cd_len = usize::try_from(eocd.cd_size).map_err(|_| ZipError::InvalidArchive)?;
        let cd_end = cd_start
            .checked_add(cd_len)
            .ok_or(ZipError::InvalidArchive)?;
        if cd_end > data.len() {
            return Err(ZipError::InvalidArchive);
        }

        let (entries, local_offsets) = parse_central_directory(&data[cd_start..cd_end], &eocd)?;
        Ok(ZipReader {
            data,
            cd_offset: eocd.cd_offset,
            entries,
            local_offsets,
            comment: eocd.comment,
        })
    }

    /// Number of entries in the archive.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the archive contains zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Archive-level `.zip` comment from the End of Central Directory record.
    #[must_use]
    pub fn comment(&self) -> &str {
        &self.comment
    }

    /// All Central Directory entries in archive order.
    #[must_use]
    pub fn entries(&self) -> &[ZipEntry] {
        &self.entries
    }

    /// Returns the entry at `index`, if present.
    #[must_use]
    pub fn entry(&self, index: usize) -> Option<&ZipEntry> {
        self.entries.get(index)
    }

    /// Finds the first entry whose `name` equals `name`, returning `(index, entry)`.
    #[must_use]
    pub fn entry_by_name(&self, name: &str) -> Option<(usize, &ZipEntry)> {
        self.entries
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.name == name)
    }

    /// Validates and extracts the entry at `index` (up to `max_output_len` uncompressed
    /// bytes), verifying both uncompressed byte count and CRC-32.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::EntryNotFound`] if `index >= self.len()`,
    /// [`ZipError::OutputTooLarge`] if the entry exceeds `max_output_len`,
    /// [`ZipError::InvalidArchive`] if the Local File Header is invalid or truncated,
    /// [`ZipError::SizeMismatch`] if the decompressed length disagrees with the header,
    /// [`ZipError::CrcMismatch`] if the CRC-32 fails, or [`ZipError::Decompress`] if the
    /// DEFLATE stream is corrupt.
    pub fn extract(&self, index: usize, max_output_len: usize) -> Result<Vec<u8>, ZipError> {
        let mut out = Vec::new();
        self.extract_into(index, max_output_len, &mut out)?;
        Ok(out)
    }

    /// Validates and extracts the first entry named `name` (up to `max_output_len`
    /// uncompressed bytes), verifying both uncompressed byte count and CRC-32.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::EntryNotFound`] if no entry has `name`, or any extraction error
    /// returned by [`ZipReader::extract`].
    pub fn extract_by_name(&self, name: &str, max_output_len: usize) -> Result<Vec<u8>, ZipError> {
        let (index, _) = self.entry_by_name(name).ok_or(ZipError::EntryNotFound)?;
        self.extract(index, max_output_len)
    }

    /// Clears `out` and extracts the entry at `index` into it (up to `max_output_len` bytes),
    /// reusing `out`'s allocation and verifying both uncompressed length and CRC-32.
    ///
    /// Returns the number of uncompressed bytes written to `out`. If extraction fails, `out`
    /// is left empty.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError`] for the same conditions as [`ZipReader::extract`].
    pub fn extract_into(
        &self,
        index: usize,
        max_output_len: usize,
        out: &mut Vec<u8>,
    ) -> Result<usize, ZipError> {
        out.clear();
        let entry = self.entries.get(index).ok_or(ZipError::EntryNotFound)?;
        let local_offset = self.local_offsets[index];

        let expected_len =
            usize::try_from(entry.uncompressed_size).map_err(|_| ZipError::OutputTooLarge)?;
        if expected_len > max_output_len {
            return Err(ZipError::OutputTooLarge);
        }

        let lfh_pos = usize::try_from(local_offset).map_err(|_| ZipError::InvalidArchive)?;
        let cd_pos = usize::try_from(self.cd_offset).map_err(|_| ZipError::InvalidArchive)?;
        let lfh_end = lfh_pos
            .checked_add(LFH_FIXED_LEN)
            .ok_or(ZipError::InvalidArchive)?;
        if lfh_end > cd_pos || cd_pos > self.data.len() {
            return Err(ZipError::InvalidArchive);
        }
        let lfh: &[u8; LFH_FIXED_LEN] = self.data[lfh_pos..lfh_end]
            .try_into()
            .map_err(|_| ZipError::InvalidArchive)?;
        let data_offset = validate_local_header(lfh, entry, local_offset, self.cd_offset)?;

        let start = usize::try_from(data_offset).map_err(|_| ZipError::InvalidArchive)?;
        let comp_len =
            usize::try_from(entry.compressed_size).map_err(|_| ZipError::InvalidArchive)?;
        let end = start
            .checked_add(comp_len)
            .ok_or(ZipError::InvalidArchive)?;
        if end > cd_pos {
            return Err(ZipError::InvalidArchive);
        }
        let payload = &self.data[start..end];

        match entry.method {
            CompressionMethod::Stored => {
                if comp_len != expected_len {
                    return Err(ZipError::SizeMismatch);
                }
                if crc32(payload) != entry.crc32 {
                    return Err(ZipError::CrcMismatch);
                }
                out.extend_from_slice(payload);
                Ok(expected_len)
            }
            CompressionMethod::Deflate => {
                let inflate_limit = expected_len.saturating_add(1).min(max_output_len);
                let bytes_read = match crate::inflate::inflate_into(
                    payload,
                    Format::Raw,
                    inflate_limit,
                    None,
                    out,
                ) {
                    Ok(n) => n,
                    Err(DecompressError::OutputTooLarge) => {
                        out.clear();
                        return Err(if expected_len < max_output_len {
                            ZipError::SizeMismatch
                        } else {
                            ZipError::OutputTooLarge
                        });
                    }
                    Err(err) => {
                        out.clear();
                        return Err(ZipError::Decompress(err));
                    }
                };
                if out.len() != expected_len || bytes_read != payload.len() {
                    out.clear();
                    return Err(ZipError::SizeMismatch);
                }
                if crc32(out) != entry.crc32 {
                    out.clear();
                    return Err(ZipError::CrcMismatch);
                }
                Ok(expected_len)
            }
        }
    }
}

#[cfg(feature = "std")]
fn read_exact_or_invalid<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> Result<(), ZipError> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => return Err(ZipError::InvalidArchive),
            Ok(n) => buf = &mut buf[n..],
            Err(ref e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(ZipError::Io(e)),
        }
    }
    Ok(())
}

#[cfg(feature = "std")]
fn read_some<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize, ZipError> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(ref e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(ZipError::Io(e)),
        }
    }
}

/// Streaming `.zip` archive reader over any [`Read`] + [`Seek`] source.
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
#[derive(Debug)]
pub struct ZipStreamReader<R> {
    inner: R,
    cd_offset: u64,
    entries: Vec<ZipEntry>,
    local_offsets: Vec<u64>,
    comment: String,
    decompressor: Option<Decompressor>,
    io_buf: Box<[u8; STREAM_BUF_LEN]>,
}

#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl ZipStreamReader<File> {
    /// Opens the `.zip` file at `path` and parses its Central Directory.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::Io`] if the file cannot be opened or read, or any archive parsing
    /// error returned by [`ZipStreamReader::new`].
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, ZipError> {
        let file = File::open(path)?;
        ZipStreamReader::new(file)
    }
}

#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl<R: Read + Seek> ZipStreamReader<R> {
    /// Seeks to the End of Central Directory of `reader` and parses its Central Directory.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::Io`] on I/O failure, [`ZipError::InvalidArchive`] if the archive
    /// structure is invalid or truncated, or [`ZipError::UnsupportedFeature`] for unsupported
    /// `.zip` features.
    pub fn new(mut reader: R) -> Result<Self, ZipError> {
        let archive_len = reader.seek(SeekFrom::End(0))?;
        if archive_len < EOCD_FIXED_LEN as u64 {
            return Err(ZipError::InvalidArchive);
        }
        let tail_start = archive_len.saturating_sub(MAX_EOCD_SEARCH);
        let tail_len =
            usize::try_from(archive_len - tail_start).map_err(|_| ZipError::InvalidArchive)?;
        let mut tail = alloc::vec![0u8; tail_len];
        reader.seek(SeekFrom::Start(tail_start))?;
        read_exact_or_invalid(&mut reader, &mut tail)?;

        let raw = find_raw_eocd(&tail, tail_start, archive_len)?;
        let eocd = if let Some(z64_off) = raw.zip64_eocd_offset {
            if z64_off
                .checked_add(ZIP64_EOCD_MIN_LEN as u64)
                .is_none_or(|end| end > archive_len)
            {
                return Err(ZipError::InvalidArchive);
            }
            let mut z64_buf = [0u8; ZIP64_EOCD_MIN_LEN];
            reader.seek(SeekFrom::Start(z64_off))?;
            read_exact_or_invalid(&mut reader, &mut z64_buf)?;
            parse_zip64_eocd(&z64_buf, z64_off, raw.eocd_offset, raw.comment)?
        } else {
            finalize_standard_eocd(raw)?
        };

        let cd_len = usize::try_from(eocd.cd_size).map_err(|_| ZipError::InvalidArchive)?;
        let mut cd_bytes = alloc::vec![0u8; cd_len];
        reader.seek(SeekFrom::Start(eocd.cd_offset))?;
        read_exact_or_invalid(&mut reader, &mut cd_bytes)?;

        let (entries, local_offsets) = parse_central_directory(&cd_bytes, &eocd)?;
        Ok(ZipStreamReader {
            inner: reader,
            cd_offset: eocd.cd_offset,
            entries,
            local_offsets,
            comment: eocd.comment,
            decompressor: None,
            io_buf: Box::new([0u8; STREAM_BUF_LEN]),
        })
    }

    /// Number of entries in the archive.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the archive contains zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Archive-level `.zip` comment from the End of Central Directory record.
    #[must_use]
    pub fn comment(&self) -> &str {
        &self.comment
    }

    /// All Central Directory entries in archive order.
    #[must_use]
    pub fn entries(&self) -> &[ZipEntry] {
        &self.entries
    }

    /// Returns the entry at `index`, if present.
    #[must_use]
    pub fn entry(&self, index: usize) -> Option<&ZipEntry> {
        self.entries.get(index)
    }

    /// Finds the first entry whose `name` equals `name`, returning `(index, entry)`.
    #[must_use]
    pub fn entry_by_name(&self, name: &str) -> Option<(usize, &ZipEntry)> {
        self.entries
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.name == name)
    }

    /// Shared reference to the underlying reader.
    #[must_use]
    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    /// Mutable reference to the underlying reader.
    pub fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    /// Consumes this archive reader and returns the underlying reader.
    #[must_use]
    pub fn into_inner(self) -> R {
        self.inner
    }

    /// Seeks to and extracts the entry at `index` (up to `max_output_len` uncompressed bytes),
    /// verifying both uncompressed byte count and CRC-32.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError`] for the same conditions as [`ZipReader::extract`], or
    /// [`ZipError::Io`] on underlying reader failure.
    pub fn extract(&mut self, index: usize, max_output_len: usize) -> Result<Vec<u8>, ZipError> {
        let mut out = Vec::new();
        self.extract_into(index, max_output_len, &mut out)?;
        Ok(out)
    }

    /// Seeks to and extracts the first entry named `name` (up to `max_output_len` uncompressed
    /// bytes), verifying both uncompressed byte count and CRC-32.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::EntryNotFound`] if no entry has `name`, or any extraction error
    /// returned by [`ZipStreamReader::extract`].
    pub fn extract_by_name(
        &mut self,
        name: &str,
        max_output_len: usize,
    ) -> Result<Vec<u8>, ZipError> {
        let (index, _) = self.entry_by_name(name).ok_or(ZipError::EntryNotFound)?;
        self.extract(index, max_output_len)
    }

    /// Clears `out` and streams the entry at `index` into it (up to `max_output_len` bytes),
    /// reusing `out` and internal decompression buffers while verifying uncompressed length
    /// and CRC-32.
    ///
    /// Returns the number of uncompressed bytes written to `out`. If extraction fails, `out`
    /// is left empty.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError`] for the same conditions as [`ZipStreamReader::extract`].
    pub fn extract_into(
        &mut self,
        index: usize,
        max_output_len: usize,
        out: &mut Vec<u8>,
    ) -> Result<usize, ZipError> {
        out.clear();
        let entry = self.entries.get(index).ok_or(ZipError::EntryNotFound)?;
        let method = entry.method;
        let expected_crc = entry.crc32;
        let compressed_size = entry.compressed_size;
        let uncompressed_size = entry.uncompressed_size;
        let local_offset = self.local_offsets[index];
        let cd_offset = self.cd_offset;

        let expected_len =
            usize::try_from(uncompressed_size).map_err(|_| ZipError::OutputTooLarge)?;
        if expected_len > max_output_len {
            return Err(ZipError::OutputTooLarge);
        }
        if local_offset
            .checked_add(LFH_FIXED_LEN as u64)
            .is_none_or(|end| end > cd_offset)
        {
            return Err(ZipError::InvalidArchive);
        }

        let mut lfh = [0u8; LFH_FIXED_LEN];
        self.inner.seek(SeekFrom::Start(local_offset))?;
        read_exact_or_invalid(&mut self.inner, &mut lfh)?;
        let data_offset = validate_local_header(&lfh, entry, local_offset, cd_offset)?;
        self.inner.seek(SeekFrom::Start(data_offset))?;

        match method {
            CompressionMethod::Stored => {
                if compressed_size != uncompressed_size {
                    return Err(ZipError::SizeMismatch);
                }
                self.extract_stored_stream(expected_len, expected_crc, out)
            }
            CompressionMethod::Deflate => self.extract_deflate_stream(
                compressed_size,
                expected_len,
                max_output_len,
                expected_crc,
                out,
            ),
        }
    }

    fn extract_stored_stream(
        &mut self,
        expected_len: usize,
        expected_crc: u32,
        out: &mut Vec<u8>,
    ) -> Result<usize, ZipError> {
        let mut remaining = expected_len;
        let mut running_crc = 0u32;
        while remaining > 0 {
            let want = remaining.min(STREAM_BUF_LEN);
            let n = read_some(&mut self.inner, &mut self.io_buf[..want])?;
            if n == 0 {
                out.clear();
                return Err(ZipError::InvalidArchive);
            }
            let chunk = &self.io_buf[..n];
            running_crc = crc32_update(running_crc, chunk);
            out.extend_from_slice(chunk);
            remaining -= n;
        }
        if running_crc != expected_crc {
            out.clear();
            return Err(ZipError::CrcMismatch);
        }
        Ok(expected_len)
    }

    fn extract_deflate_stream(
        &mut self,
        compressed_size: u64,
        expected_len: usize,
        max_output_len: usize,
        expected_crc: u32,
        out: &mut Vec<u8>,
    ) -> Result<usize, ZipError> {
        let dec = match &mut self.decompressor {
            Some(d) => {
                d.reset(Format::Raw);
                d
            }
            None => self.decompressor.insert(Decompressor::new(Format::Raw)),
        };

        let inflate_limit = expected_len.saturating_add(1).min(max_output_len);
        let mut remaining_in = compressed_size;
        let mut in_pos = 0usize;
        let mut in_cap = 0usize;
        let mut running_crc = 0u32;
        let mut scratch = [0u8; 4096];

        while !dec.is_finished() {
            if in_pos == in_cap && remaining_in > 0 {
                let want = usize::try_from(remaining_in.min(STREAM_BUF_LEN as u64))
                    .unwrap_or(STREAM_BUF_LEN);
                let n = match read_some(&mut self.inner, &mut self.io_buf[..want]) {
                    Ok(n) => n,
                    Err(err) => {
                        out.clear();
                        return Err(err);
                    }
                };
                if n == 0 {
                    remaining_in = 0;
                } else {
                    in_pos = 0;
                    in_cap = n;
                    remaining_in -= n as u64;
                }
            }

            let eof = remaining_in == 0;
            let room = inflate_limit
                .saturating_sub(out.len())
                .max(1)
                .min(scratch.len());
            let step = match dec.decompress(&self.io_buf[in_pos..in_cap], &mut scratch[..room], eof)
            {
                Ok(step) => step,
                Err(err) => {
                    out.clear();
                    return Err(ZipError::Decompress(err));
                }
            };
            in_pos += step.bytes_read;

            if step.bytes_written > 0 {
                let new_len = out.len().saturating_add(step.bytes_written);
                if new_len > inflate_limit {
                    out.clear();
                    return Err(if expected_len < max_output_len {
                        ZipError::SizeMismatch
                    } else {
                        ZipError::OutputTooLarge
                    });
                }
                let chunk = &scratch[..step.bytes_written];
                running_crc = crc32_update(running_crc, chunk);
                out.extend_from_slice(chunk);
            }
        }

        let leftover_in = (in_cap - in_pos) as u64 + remaining_in;
        if out.len() != expected_len || leftover_in != 0 {
            out.clear();
            return Err(ZipError::SizeMismatch);
        }
        if running_crc != expected_crc {
            out.clear();
            return Err(ZipError::CrcMismatch);
        }
        Ok(expected_len)
    }
}

trait ByteSink {
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), ZipError>;
}

impl ByteSink for Vec<u8> {
    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), ZipError> {
        self.extend_from_slice(bytes);
        Ok(())
    }
}

#[cfg(feature = "std")]
#[derive(Debug)]
struct IoSink<W>(W);

#[cfg(feature = "std")]
impl<W: Write> ByteSink for IoSink<W> {
    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), ZipError> {
        self.0.write_all(bytes).map_err(ZipError::Io)
    }
}

#[derive(Debug)]
struct WrittenEntry {
    name: String,
    method: CompressionMethod,
    flags: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    dos_time: u16,
    dos_date: u16,
    external_attr: u32,
    local_offset: u32,
    comment: String,
}

#[derive(Debug)]
struct WriterCore<S> {
    sink: S,
    written: u64,
    entries: Vec<WrittenEntry>,
    comment: String,
    compressor: Option<Compressor>,
}

impl<S: ByteSink> WriterCore<S> {
    fn new(sink: S) -> Self {
        WriterCore {
            sink,
            written: 0,
            entries: Vec::new(),
            comment: String::new(),
            compressor: None,
        }
    }

    fn emit(&mut self, bytes: &[u8]) -> Result<(), ZipError> {
        let next = self
            .written
            .checked_add(bytes.len() as u64)
            .ok_or(ZipError::SizeMismatch)?;
        self.sink.write_bytes(bytes)?;
        self.written = next;
        Ok(())
    }

    fn set_comment(&mut self, comment: String) -> Result<(), ZipError> {
        if comment.len() > usize::from(u16::MAX) {
            return Err(ZipError::InvalidArchive);
        }
        self.comment = comment;
        Ok(())
    }

    fn add_directory(&mut self, name: &str) -> Result<(), ZipError> {
        if name.is_empty() || name.contains('\0') {
            return Err(ZipError::InvalidArchive);
        }
        let mut dir_name = String::from(name);
        if !dir_name.ends_with('/') && !dir_name.ends_with('\\') {
            dir_name.push('/');
        }
        let options = ZipFileOptions {
            method: CompressionMethod::Stored,
            external_attr: DOS_ATTR_DIRECTORY,
            ..ZipFileOptions::new()
        };
        self.add_entry_raw(&dir_name, &[], &options)
    }

    fn add_file_with_options(
        &mut self,
        name: &str,
        data: &[u8],
        options: &ZipFileOptions,
    ) -> Result<(), ZipError> {
        if name.is_empty() || name.contains('\0') {
            return Err(ZipError::InvalidArchive);
        }
        self.add_entry_raw(name, data, options)
    }

    fn add_entry_raw(
        &mut self,
        name: &str,
        data: &[u8],
        options: &ZipFileOptions,
    ) -> Result<(), ZipError> {
        if self.entries.len() >= usize::from(u16::MAX) {
            return Err(ZipError::SizeMismatch);
        }
        let name_len = u16::try_from(name.len()).map_err(|_| ZipError::InvalidArchive)?;
        let _comment_len =
            u16::try_from(options.comment.len()).map_err(|_| ZipError::InvalidArchive)?;
        let uncompressed_size = u32::try_from(data.len()).map_err(|_| ZipError::SizeMismatch)?;
        let local_offset = u32::try_from(self.written).map_err(|_| ZipError::SizeMismatch)?;

        let entry_crc = crc32(data);
        let requested_method = if matches!(options.level.get(), Some(0)) {
            CompressionMethod::Stored
        } else {
            options.method
        };

        let mut flags = 0u16;
        if !name.is_ascii() || !options.comment.is_ascii() {
            flags |= FLAG_UTF8;
        }

        let (actual_method, compressed_size) = match requested_method {
            CompressionMethod::Stored => {
                self.write_stored_entry(
                    flags,
                    options,
                    entry_crc,
                    uncompressed_size,
                    name_len,
                    name.as_bytes(),
                    data,
                )?;
                (CompressionMethod::Stored, uncompressed_size)
            }
            CompressionMethod::Deflate => self.write_deflate_entry(
                flags,
                options,
                entry_crc,
                uncompressed_size,
                name_len,
                name.as_bytes(),
                data,
            )?,
        };

        self.entries.push(WrittenEntry {
            name: String::from(name),
            method: actual_method,
            flags,
            crc32: entry_crc,
            compressed_size,
            uncompressed_size,
            dos_time: options.dos_time,
            dos_date: options.dos_date,
            external_attr: options.external_attr,
            local_offset,
            comment: options.comment.clone(),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_stored_entry(
        &mut self,
        flags: u16,
        options: &ZipFileOptions,
        entry_crc: u32,
        uncompressed_size: u32,
        name_len: u16,
        name_bytes: &[u8],
        data: &[u8],
    ) -> Result<(), ZipError> {
        self.write_local_header(
            flags,
            CompressionMethod::Stored,
            options.dos_time,
            options.dos_date,
            entry_crc,
            uncompressed_size,
            uncompressed_size,
            name_len,
            name_bytes,
        )?;
        self.emit(data)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_deflate_entry(
        &mut self,
        flags: u16,
        options: &ZipFileOptions,
        entry_crc: u32,
        uncompressed_size: u32,
        name_len: u16,
        name_bytes: &[u8],
        data: &[u8],
    ) -> Result<(CompressionMethod, u32), ZipError> {
        let comp_opts = Options::from_level(options.level, Format::Raw, options.strategy);
        let comp = match &mut self.compressor {
            Some(c) => {
                c.reset_with(&comp_opts);
                c
            }
            None => self.compressor.insert(Compressor::new(&comp_opts)),
        };
        comp.compress_unfinished(data, Flush::Finish);

        if options.store_if_incompressible && comp.output().len() >= data.len() {
            self.write_stored_entry(
                flags,
                options,
                entry_crc,
                uncompressed_size,
                name_len,
                name_bytes,
                data,
            )?;
            return Ok((CompressionMethod::Stored, uncompressed_size));
        }

        let comp_len = u32::try_from(comp.output().len()).map_err(|_| ZipError::SizeMismatch)?;
        let mut buf = comp.take_output();
        let header_res = self.write_local_header(
            flags,
            CompressionMethod::Deflate,
            options.dos_time,
            options.dos_date,
            entry_crc,
            comp_len,
            uncompressed_size,
            name_len,
            name_bytes,
        );
        let payload_res = if header_res.is_ok() {
            self.emit(&buf)
        } else {
            Ok(())
        };
        buf.clear();
        if let Some(c) = &mut self.compressor {
            c.swap_output(&mut buf);
        }
        header_res?;
        payload_res?;
        Ok((CompressionMethod::Deflate, comp_len))
    }

    #[allow(clippy::too_many_arguments)]
    fn write_local_header(
        &mut self,
        flags: u16,
        method: CompressionMethod,
        dos_time: u16,
        dos_date: u16,
        entry_crc: u32,
        compressed_size: u32,
        uncompressed_size: u32,
        name_len: u16,
        name_bytes: &[u8],
    ) -> Result<(), ZipError> {
        let version_needed: u16 = match method {
            CompressionMethod::Stored => 10,
            CompressionMethod::Deflate => 20,
        };
        let mut lfh = [0u8; LFH_FIXED_LEN];
        lfh[0..4].copy_from_slice(&LFH_SIGNATURE.to_le_bytes());
        lfh[4..6].copy_from_slice(&version_needed.to_le_bytes());
        lfh[6..8].copy_from_slice(&flags.to_le_bytes());
        lfh[8..10].copy_from_slice(&method.to_u16().to_le_bytes());
        lfh[10..12].copy_from_slice(&dos_time.to_le_bytes());
        lfh[12..14].copy_from_slice(&dos_date.to_le_bytes());
        lfh[14..18].copy_from_slice(&entry_crc.to_le_bytes());
        lfh[18..22].copy_from_slice(&compressed_size.to_le_bytes());
        lfh[22..26].copy_from_slice(&uncompressed_size.to_le_bytes());
        lfh[26..28].copy_from_slice(&name_len.to_le_bytes());
        lfh[28..30].copy_from_slice(&0u16.to_le_bytes());
        self.emit(&lfh)?;
        self.emit(name_bytes)
    }

    fn finish(mut self) -> Result<S, ZipError> {
        let cd_offset = u32::try_from(self.written).map_err(|_| ZipError::SizeMismatch)?;
        let entry_count = u16::try_from(self.entries.len()).map_err(|_| ZipError::SizeMismatch)?;
        let archive_comment_len =
            u16::try_from(self.comment.len()).map_err(|_| ZipError::InvalidArchive)?;

        let entries = core::mem::take(&mut self.entries);
        for entry in &entries {
            let version_needed: u16 = match entry.method {
                CompressionMethod::Stored => 10,
                CompressionMethod::Deflate => 20,
            };
            let name_len = u16::try_from(entry.name.len()).map_err(|_| ZipError::InvalidArchive)?;
            let comment_len =
                u16::try_from(entry.comment.len()).map_err(|_| ZipError::InvalidArchive)?;

            let mut cdfh = [0u8; CDFH_FIXED_LEN];
            cdfh[0..4].copy_from_slice(&CDFH_SIGNATURE.to_le_bytes());
            cdfh[4..6].copy_from_slice(&20u16.to_le_bytes()); // version made by: PKZIP 2.0
            cdfh[6..8].copy_from_slice(&version_needed.to_le_bytes());
            cdfh[8..10].copy_from_slice(&entry.flags.to_le_bytes());
            cdfh[10..12].copy_from_slice(&entry.method.to_u16().to_le_bytes());
            cdfh[12..14].copy_from_slice(&entry.dos_time.to_le_bytes());
            cdfh[14..16].copy_from_slice(&entry.dos_date.to_le_bytes());
            cdfh[16..20].copy_from_slice(&entry.crc32.to_le_bytes());
            cdfh[20..24].copy_from_slice(&entry.compressed_size.to_le_bytes());
            cdfh[24..28].copy_from_slice(&entry.uncompressed_size.to_le_bytes());
            cdfh[28..30].copy_from_slice(&name_len.to_le_bytes());
            cdfh[30..32].copy_from_slice(&0u16.to_le_bytes());
            cdfh[32..34].copy_from_slice(&comment_len.to_le_bytes());
            cdfh[34..36].copy_from_slice(&0u16.to_le_bytes());
            cdfh[36..38].copy_from_slice(&0u16.to_le_bytes());
            cdfh[38..42].copy_from_slice(&entry.external_attr.to_le_bytes());
            cdfh[42..46].copy_from_slice(&entry.local_offset.to_le_bytes());

            self.emit(&cdfh)?;
            self.emit(entry.name.as_bytes())?;
            if !entry.comment.is_empty() {
                self.emit(entry.comment.as_bytes())?;
            }
        }

        let cd_size_u64 = self.written - u64::from(cd_offset);
        let cd_size = u32::try_from(cd_size_u64).map_err(|_| ZipError::SizeMismatch)?;

        let mut eocd = [0u8; EOCD_FIXED_LEN];
        eocd[0..4].copy_from_slice(&EOCD_SIGNATURE.to_le_bytes());
        eocd[4..6].copy_from_slice(&0u16.to_le_bytes());
        eocd[6..8].copy_from_slice(&0u16.to_le_bytes());
        eocd[8..10].copy_from_slice(&entry_count.to_le_bytes());
        eocd[10..12].copy_from_slice(&entry_count.to_le_bytes());
        eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
        eocd[20..22].copy_from_slice(&archive_comment_len.to_le_bytes());

        self.emit(&eocd)?;
        if !self.comment.is_empty() {
            let comment = core::mem::take(&mut self.comment);
            self.emit(comment.as_bytes())?;
        }
        Ok(self.sink)
    }
}

/// In-memory `.zip` archive builder writing to a [`Vec<u8>`] (`#![no_std]` + `alloc`).
///
/// Reuses a single raw-DEFLATE [`Compressor`] across entries so multi-file archives avoid
/// repeated window and hash-table allocations.
#[derive(Debug)]
pub struct ZipWriter {
    core: WriterCore<Vec<u8>>,
}

impl Default for ZipWriter {
    fn default() -> Self {
        ZipWriter::new()
    }
}

impl ZipWriter {
    /// Creates an empty `.zip` archive writer.
    #[must_use]
    pub fn new() -> Self {
        ZipWriter {
            core: WriterCore::new(Vec::new()),
        }
    }

    /// Creates an empty `.zip` archive writer with pre-allocated output capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        ZipWriter {
            core: WriterCore::new(Vec::with_capacity(capacity)),
        }
    }

    /// Number of entries written so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.core.entries.len()
    }

    /// Whether zero entries have been written so far.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.core.entries.is_empty()
    }

    /// Sets the archive-level comment written to the End of Central Directory record.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::InvalidArchive`] if `comment` exceeds `65,535` bytes.
    pub fn set_comment(&mut self, comment: impl Into<String>) -> Result<(), ZipError> {
        self.core.set_comment(comment.into())
    }

    /// Appends a file entry named `name` compressed at `level` (using
    /// [`CompressionMethod::Stored`] when `level == Level::NONE`, and raw DEFLATE otherwise).
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::InvalidArchive`] if `name` is empty, contains `'\0'`, or exceeds
    /// `65,535` bytes, or [`ZipError::SizeMismatch`] if standard 32-bit `.zip` size/entry
    /// limits are exceeded.
    pub fn add_file(&mut self, name: &str, data: &[u8], level: Level) -> Result<(), ZipError> {
        let options = ZipFileOptions::from_level(level);
        self.core.add_file_with_options(name, data, &options)
    }

    /// Appends a file entry named `name` with full [`ZipFileOptions`] (custom method, level,
    /// strategy, `store_if_incompressible`, MS-DOS timestamp, external attributes, or comment).
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::InvalidArchive`] if `name` or `options.comment` is invalid, or
    /// [`ZipError::SizeMismatch`] if standard 32-bit `.zip` limits are exceeded.
    pub fn add_file_with_options(
        &mut self,
        name: &str,
        data: &[u8],
        options: &ZipFileOptions,
    ) -> Result<(), ZipError> {
        self.core.add_file_with_options(name, data, options)
    }

    /// Appends a directory entry named `name` (appending `'/'` if not already present).
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::InvalidArchive`] if `name` is empty, contains `'\0'`, or exceeds
    /// `65,535` bytes, or [`ZipError::SizeMismatch`] if entry limits are exceeded.
    pub fn add_directory(&mut self, name: &str) -> Result<(), ZipError> {
        self.core.add_directory(name)
    }

    /// Writes the Central Directory and End of Central Directory record and returns the
    /// finished `.zip` archive bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::SizeMismatch`] if the archive exceeds standard 32-bit `.zip`
    /// offset or size limits.
    pub fn finish(self) -> Result<Vec<u8>, ZipError> {
        self.core.finish()
    }
}

/// Streaming `.zip` archive builder writing directly to any [`Write`] sink.
///
/// Only requires [`Write`] (not [`Seek`]) because CRC-32 and compressed sizes are computed
/// ahead of each Local File Header using a reusable [`Compressor`].
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
#[derive(Debug)]
pub struct ZipStreamWriter<W: Write> {
    core: WriterCore<IoSink<W>>,
}

#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl ZipStreamWriter<File> {
    /// Creates (or truncates) a `.zip` file at `path` for writing.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::Io`] if the file cannot be created.
    pub fn create<P: AsRef<Path>>(path: P) -> Result<Self, ZipError> {
        let file = File::create(path)?;
        Ok(ZipStreamWriter::new(file))
    }
}

#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl<W: Write> ZipStreamWriter<W> {
    /// Wraps `writer` to write a `.zip` archive to it.
    #[must_use]
    pub fn new(writer: W) -> Self {
        ZipStreamWriter {
            core: WriterCore::new(IoSink(writer)),
        }
    }

    /// Number of entries written so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.core.entries.len()
    }

    /// Whether zero entries have been written so far.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.core.entries.is_empty()
    }

    /// Shared reference to the underlying writer.
    #[must_use]
    pub fn get_ref(&self) -> &W {
        &self.core.sink.0
    }

    /// Mutable reference to the underlying writer.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.core.sink.0
    }

    /// Sets the archive-level comment written to the End of Central Directory record.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::InvalidArchive`] if `comment` exceeds `65,535` bytes.
    pub fn set_comment(&mut self, comment: impl Into<String>) -> Result<(), ZipError> {
        self.core.set_comment(comment.into())
    }

    /// Appends a file entry named `name` compressed at `level` (using
    /// [`CompressionMethod::Stored`] when `level == Level::NONE`, and raw DEFLATE otherwise).
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::Io`] on write failure, [`ZipError::InvalidArchive`] if `name` is
    /// invalid, or [`ZipError::SizeMismatch`] if standard 32-bit `.zip` limits are exceeded.
    pub fn add_file(&mut self, name: &str, data: &[u8], level: Level) -> Result<(), ZipError> {
        let options = ZipFileOptions::from_level(level);
        self.core.add_file_with_options(name, data, &options)
    }

    /// Appends a file entry named `name` with full [`ZipFileOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::Io`] on write failure, [`ZipError::InvalidArchive`] if `name` or
    /// `options.comment` is invalid, or [`ZipError::SizeMismatch`] if standard 32-bit `.zip`
    /// limits are exceeded.
    pub fn add_file_with_options(
        &mut self,
        name: &str,
        data: &[u8],
        options: &ZipFileOptions,
    ) -> Result<(), ZipError> {
        self.core.add_file_with_options(name, data, options)
    }

    /// Appends a directory entry named `name` (appending `'/'` if not already present).
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::Io`] on write failure, [`ZipError::InvalidArchive`] if `name` is
    /// invalid, or [`ZipError::SizeMismatch`] if entry limits are exceeded.
    pub fn add_directory(&mut self, name: &str) -> Result<(), ZipError> {
        self.core.add_directory(name)
    }

    /// Writes the Central Directory and End of Central Directory record, flushes the
    /// underlying writer, and returns it.
    ///
    /// # Errors
    ///
    /// Returns [`ZipError::Io`] on write/flush failure, or [`ZipError::SizeMismatch`] if
    /// standard 32-bit `.zip` limits are exceeded.
    pub fn finish(self) -> Result<W, ZipError> {
        let mut sink = self.core.finish()?;
        sink.0.flush()?;
        Ok(sink.0)
    }
}
