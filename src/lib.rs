//! zlib, raw DEFLATE, and gzip compression in pure, safe Rust: a native port of the
//! compressor and decompressor of Rich Geldreich's
//! [miniz](https://github.com/richgel999/miniz) v3.1.0.
//!
//! The compressor produces the same streams as miniz, byte for byte, at every level and with
//! every option. The decompressor accepts and rejects exactly the streams miniz does.
//!
//! - [`compress`] and [`decompress`] are the short way to and from a zlib stream.
//!
//! - [`compress_with`] and [`compress_into`] compress with full [`Options`], built from a
//!   [`Level`], a [`Format`] and a [`Strategy`] or set field by field; [`decompress_with`],
//!   [`decompress_into`] and [`decompress_slice`] decompress zlib, raw DEFLATE, or gzip
//!   streams and report how much input and output they processed.
//!
//! - [`compress_with_dict`] and [`decompress_with_dict`] compress and decompress with a
//!   preset dictionary.
//!
//! - [`Compressor`] and [`Decompressor`] process input and output incrementally, and [`io`]
//!   (with the default `std` feature) provides [`std::io::Read`] and [`std::io::Write`]
//!   streaming adapters.
//!
//! - [`zip`] (with the default `zip` feature) reads and writes `.zip` archives on in-memory
//!   slices and `Vec<u8>` in `#![no_std]` + `alloc` environments, and over
//!   `std::io::{Read, Seek, Write}` streams and file paths when `std` is also enabled.
//!
//! - [`adler32`] and [`crc32`] compute the two checksums (including in `const` contexts), and
//!   their `_update` forms continue one.
//!
//! ```
//! use miniz_nrp::{Level, compress, decompress};
//!
//! let data = b"to be or not to be, that is the question; ".repeat(100);
//! let stream = compress(&data, Level::DEFAULT);
//! assert_eq!(decompress(&stream, data.len()).unwrap(), data);
//! ```

#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod deflate;
mod inflate;
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
pub mod io;
mod tables;
#[cfg(feature = "zip")]
pub mod zip;

use alloc::vec::Vec;
use core::fmt;

pub use deflate::{AlreadyFinished, Compressor, Flush};
pub use inflate::{DecompressStep, Decompressor};

/// A compression level, from 0 (none) through 1 (fastest) and 9 (best) to 10 (best at any
/// cost in time), or miniz's default.
///
/// Higher levels search further for repeated data. Levels 1 to 3 take the first match found
/// (greedy parsing); levels 4 and above look one byte ahead for a better one (lazy parsing).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Level(i8);

impl Level {
    /// Level 0: data stored without compression.
    pub const NONE: Level = Level(0);

    /// Level 1: the fastest compression.
    pub const FASTEST: Level = Level(1);

    /// miniz's default (`MZ_DEFAULT_COMPRESSION`), which `mz_compress` uses. It searches as
    /// thoroughly as level 6 but parses greedily, as levels 1 to 3 do, so it is not quite
    /// level 6: its streams are a little larger and quicker to make.
    pub const DEFAULT: Level = Level(-1);

    /// Level 9: the best compression at a reasonable speed.
    pub const BEST: Level = Level(9);

    /// Level 10: the best compression miniz offers, which can be much slower than level 9.
    pub const UBER: Level = Level(10);

    /// The level `level`, if it is 0 to 10.
    #[must_use]
    pub const fn new(level: u8) -> Option<Level> {
        if level <= 10 {
            Some(Level(level as i8))
        } else {
            None
        }
    }

    /// The level as a number, or `None` for [`Level::DEFAULT`].
    #[must_use]
    pub const fn get(self) -> Option<u8> {
        if self.0 < 0 { None } else { Some(self.0 as u8) }
    }
}

impl Default for Level {
    fn default() -> Self {
        Level::DEFAULT
    }
}

impl TryFrom<u8> for Level {
    type Error = UnsupportedLevel;

    fn try_from(level: u8) -> Result<Self, Self::Error> {
        Level::new(level).ok_or(UnsupportedLevel(level))
    }
}

/// The error for a compression level above 10.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UnsupportedLevel(pub u8);

impl fmt::Display for UnsupportedLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "compression level {} is not supported (use 0 to 10)",
            self.0
        )
    }
}

impl core::error::Error for UnsupportedLevel {}

/// The container around the compressed data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Format {
    /// A zlib stream (RFC 1950): a two-byte header (plus four-byte dictionary checksum when
    /// `FDICT` is set), the DEFLATE data, and the Adler-32 checksum of the uncompressed data.
    #[default]
    Zlib,
    /// Raw DEFLATE data (RFC 1951), with no header or checksum.
    Raw,
    /// A gzip member (RFC 1952): a 10-byte header (plus any optional header fields on
    /// decompression), the DEFLATE data, and the CRC-32 checksum and 32-bit length trailer.
    Gzip,
}

/// A tuning of the compressor for particular kinds of data, as zlib's strategies are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Strategy {
    /// General-purpose compression (`MZ_DEFAULT_STRATEGY`).
    #[default]
    Default,
    /// Matches of five bytes or fewer are not used, which suits data that is mostly small
    /// variations on its neighbours (`MZ_FILTERED`).
    Filtered,
    /// No matches at all: Huffman coding of the bytes only (`MZ_HUFFMAN_ONLY`).
    HuffmanOnly,
    /// Only matches of the preceding byte, that is, runs (`MZ_RLE`).
    Rle,
    /// Only DEFLATE's fixed Huffman codes, never codes built for the data (`MZ_FIXED`).
    Fixed,
}

/// Everything that decides how data is compressed: miniz's compression flags as named
/// fields.
///
/// [`Options::from_level`] gives the options miniz derives from a level, format and strategy;
/// the fields can then be adjusted, or set directly.
///
/// ```
/// use miniz_nrp::{Format, Level, Options, Strategy, compress_with};
///
/// let mut options = Options::from_level(Level::BEST, Format::Raw, Strategy::Default);
/// options.max_probes = 2000;
/// let stream = compress_with(b"some data, some data", &options);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
// (Independent switches, each one of miniz's flags; `Options::from_level` sets them.)
#[allow(clippy::struct_excessive_bools)]
pub struct Options {
    /// Container format: zlib, raw DEFLATE, or gzip.
    pub format: Format,
    /// The most candidates examined in each search for a repeat, from 0 (no searching:
    /// Huffman coding only) to 4,095; larger values are taken as 4,095. Searches that have
    /// already found a match of 32 bytes or more examine about a quarter as many.
    pub max_probes: u16,
    /// Take each match as it is found, without looking ahead for a better one
    /// (`TDEFL_GREEDY_PARSING_FLAG`).
    pub greedy_parsing: bool,
    /// Compute the Adler-32 checksum of the input even for raw DEFLATE or gzip, for
    /// [`Compressor::adler32`] (`TDEFL_COMPUTE_ADLER32`). zlib streams always compute it.
    pub compute_adler32: bool,
    /// Search only for runs of the preceding byte (`TDEFL_RLE_MATCHES`).
    pub rle_matches: bool,
    /// Discard matches of five bytes or fewer (`TDEFL_FILTER_MATCHES`).
    pub filter_matches: bool,
    /// Use only DEFLATE's fixed Huffman codes (`TDEFL_FORCE_ALL_STATIC_BLOCKS`).
    pub force_static_blocks: bool,
    /// Store the data without compression (`TDEFL_FORCE_ALL_RAW_BLOCKS`).
    pub force_raw_blocks: bool,
}

/// The candidates searched at each level from 0 to 10, as miniz has them.
const PROBES_BY_LEVEL: [u16; 11] = [0, 1, 6, 32, 16, 32, 128, 256, 512, 768, 1500];

impl Options {
    /// The options miniz derives from a level, format and strategy
    /// (`tdefl_create_comp_flags_from_zip_params`).
    ///
    /// Level 0 stores the data whatever the strategy.
    #[must_use]
    pub const fn from_level(level: Level, format: Format, strategy: Strategy) -> Options {
        let index = match level.get() {
            Some(n) => n as usize,
            None => 6,
        };
        let mut options = Options {
            format,
            max_probes: PROBES_BY_LEVEL[index],
            greedy_parsing: level.0 <= 3,
            compute_adler32: false,
            rle_matches: false,
            filter_matches: false,
            force_static_blocks: false,
            force_raw_blocks: false,
        };
        if level.0 == 0 {
            options.force_raw_blocks = true;
        } else {
            match strategy {
                Strategy::Default => {}
                Strategy::Filtered => options.filter_matches = true,
                Strategy::HuffmanOnly => options.max_probes = 0,
                Strategy::Rle => options.rle_matches = true,
                Strategy::Fixed => options.force_static_blocks = true,
            }
        }
        options
    }

    /// The level whose search depth these options have, as the zlib header records it.
    fn header_level(&self) -> u32 {
        match PROBES_BY_LEVEL
            .iter()
            .position(|&p| p == self.max_probes.min(0xFFF))
        {
            Some(0 | 1) => 0,
            Some(2..=5) => 1,
            Some(6) => 2,
            _ => 3,
        }
    }
}

impl Default for Options {
    /// The options for [`Level::DEFAULT`], [`Format::Zlib`] and [`Strategy::Default`].
    fn default() -> Self {
        Options::from_level(Level::DEFAULT, Format::Zlib, Strategy::Default)
    }
}

/// Upper bound on the compressed size of `len` bytes (`mz_compressBound`), for any [`Format`],
/// [`Level`] and [`Strategy`].
#[must_use]
pub const fn compress_bound(len: usize) -> usize {
    let a = 128usize.saturating_add(len).saturating_add(len / 10);
    let b = 128usize
        .saturating_add(len)
        .saturating_add((len / (31 * 1024) + 1).saturating_mul(5));
    if a > b { a } else { b }
}

/// Compresses `data` to a zlib stream at `level` (`mz_compress2`).
#[must_use]
pub fn compress(data: &[u8], level: Level) -> Vec<u8> {
    compress_with(
        data,
        &Options::from_level(level, Format::Zlib, Strategy::Default),
    )
}

/// Compresses `data` with `options` (`tdefl_compress_mem_to_heap`).
///
/// Data that does not compress can come out slightly larger than it went in.
#[must_use]
pub fn compress_with(data: &[u8], options: &Options) -> Vec<u8> {
    let mut compressor = Compressor::new(options);
    compressor.compress_unfinished(data, Flush::Finish);
    compressor.take_output()
}

/// Clears `out` and compresses `data` into it with `options`, reusing `out`'s allocation.
pub fn compress_into(data: &[u8], options: &Options, out: &mut Vec<u8>) {
    out.clear();
    let mut compressor = Compressor::new(options);
    compressor.swap_output(out);
    compressor.compress_unfinished(data, Flush::Finish);
    compressor.swap_output(out);
}

/// Compresses `data` with `options` using the preset dictionary `dict`.
///
/// At most the last 32 KiB of `dict` prime the sliding window. For [`Format::Zlib`], the
/// header sets `FDICT` and records the Adler-32 checksum of `dict`.
#[must_use]
pub fn compress_with_dict(data: &[u8], options: &Options, dict: &[u8]) -> Vec<u8> {
    let mut compressor = Compressor::new_with_dict(options, dict);
    compressor.compress_unfinished(data, Flush::Finish);
    compressor.take_output()
}

/// Decompresses a zlib stream that holds no more than `max_len` bytes (`mz_uncompress`).
///
/// Any input after the end of the stream is ignored.
///
/// # Errors
///
/// A [`DecompressError`] if the stream is cut short, is not a valid zlib stream, fails its
/// checksum, or holds more than `max_len` bytes.
pub fn decompress(stream: &[u8], max_len: usize) -> Result<Vec<u8>, DecompressError> {
    decompress_with(stream, Format::Zlib, max_len).map(|result| result.data)
}

/// Decompresses a zlib, raw DEFLATE, or gzip stream that holds no more than `max_len` bytes,
/// and reports how much input and output it processed (`tinfl_decompress`, given all its
/// input at once).
///
/// Any input after the end of the stream is ignored, so streams placed one after another can
/// be read in turn:
///
/// ```
/// use miniz_nrp::{Format, Level, Options, Strategy, compress_with, decompress_with};
///
/// let options = Options::from_level(Level::DEFAULT, Format::Raw, Strategy::Default);
/// let mut input = compress_with(b"first", &options);
/// input.extend(compress_with(b"second", &options));
///
/// let first = decompress_with(&input, Format::Raw, 16).unwrap();
/// assert_eq!(first.data, b"first");
/// let second = decompress_with(&input[first.bytes_read..], Format::Raw, 16).unwrap();
/// assert_eq!(second.data, b"second");
/// ```
///
/// # Errors
///
/// A [`DecompressError`] if the stream is cut short, is not valid, fails its checksum, or
/// holds more than `max_len` bytes.
pub fn decompress_with(
    stream: &[u8],
    format: Format,
    max_len: usize,
) -> Result<Decompressed, DecompressError> {
    let mut data = Vec::new();
    let bytes_read = inflate::inflate_into(stream, format, max_len, None, &mut data)?;
    let bytes_written = data.len();
    Ok(Decompressed {
        data,
        bytes_read,
        bytes_written,
    })
}

/// Decompresses a stream compressed with the preset dictionary `dict`, up to `max_len` bytes.
///
/// For [`Format::Zlib`], if the stream's `FDICT` flag is set, `dict`'s Adler-32 checksum is
/// verified against the header's dictionary identifier before priming the window; if `FDICT`
/// is clear, `dict` is unused. For [`Format::Raw`] and [`Format::Gzip`], `dict` always primes
/// the window.
///
/// # Errors
///
/// A [`DecompressError`] if the stream is cut short, is not valid, has a mismatched
/// dictionary or data checksum ([`DecompressError::ChecksumMismatch`]), or holds more than
/// `max_len` bytes.
pub fn decompress_with_dict(
    stream: &[u8],
    format: Format,
    max_len: usize,
    dict: &[u8],
) -> Result<Decompressed, DecompressError> {
    let mut data = Vec::new();
    let bytes_read = inflate::inflate_into(stream, format, max_len, Some(dict), &mut data)?;
    let bytes_written = data.len();
    Ok(Decompressed {
        data,
        bytes_read,
        bytes_written,
    })
}

/// Clears `out` and decompresses `stream` into it (up to `max_len` bytes), reusing `out`'s
/// allocation.
///
/// The returned [`Decompressed`] reports `bytes_read` and `bytes_written` (its `data` field
/// is empty because the bytes are placed in `out`). If decompression fails, `out` is left
/// empty.
///
/// # Errors
///
/// A [`DecompressError`] if the stream is cut short, is not valid, fails its checksum, or
/// holds more than `max_len` bytes.
pub fn decompress_into(
    stream: &[u8],
    format: Format,
    max_len: usize,
    out: &mut Vec<u8>,
) -> Result<Decompressed, DecompressError> {
    let bytes_read = inflate::inflate_into(stream, format, max_len, None, out)?;
    let bytes_written = out.len();
    Ok(Decompressed {
        data: Vec::new(),
        bytes_read,
        bytes_written,
    })
}

/// Decompresses `stream` directly into the fixed-size slice `out` without heap allocation.
///
/// The returned [`Decompressed`] reports `bytes_read` and `bytes_written` (the decompressed
/// output is `&out[..result.bytes_written]`, and `result.data` is empty).
///
/// # Errors
///
/// A [`DecompressError`] if the stream is cut short, is not valid, fails its checksum, or
/// decompresses to more than `out.len()` bytes ([`DecompressError::OutputTooLarge`]).
pub fn decompress_slice(
    stream: &[u8],
    format: Format,
    out: &mut [u8],
) -> Result<Decompressed, DecompressError> {
    let (bytes_read, bytes_written) = inflate::inflate_slice(stream, format, out)?;
    Ok(Decompressed {
        data: Vec::new(),
        bytes_read,
        bytes_written,
    })
}

/// The result of a successful decompression.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Decompressed {
    /// The decompressed bytes for [`decompress_with`] and [`decompress_with_dict`], or empty
    /// when decompressing into a caller-supplied buffer ([`decompress_into`],
    /// [`decompress_slice`]).
    pub data: Vec<u8>,
    /// The bytes of input the stream occupied. Any input after it was not read.
    pub bytes_read: usize,
    /// The number of decompressed bytes written.
    pub bytes_written: usize,
}

/// Why a stream could not be decompressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecompressError {
    /// The input ends before the stream does (`TINFL_STATUS_FAILED_CANNOT_MAKE_PROGRESS`).
    Truncated,
    /// The input is not a valid stream (`TINFL_STATUS_FAILED`).
    Invalid,
    /// The stream's checksum or trailer does not match (`TINFL_STATUS_ADLER32_MISMATCH`).
    ChecksumMismatch,
    /// The stream holds more bytes than the limit allows (`TINFL_STATUS_HAS_MORE_OUTPUT`).
    OutputTooLarge,
}

impl fmt::Display for DecompressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DecompressError::Truncated => "the compressed stream is truncated",
            DecompressError::Invalid => "invalid compressed data",
            DecompressError::ChecksumMismatch => "the stream's checksum does not match its data",
            DecompressError::OutputTooLarge => "the stream decompresses to more than the limit",
        })
    }
}

impl core::error::Error for DecompressError {}

/// The Adler-32 checksum of `data`, as zlib streams record it (`mz_adler32`).
#[must_use]
pub const fn adler32(data: &[u8]) -> u32 {
    adler32_update(1, data)
}

/// Continues the Adler-32 checksum `adler` over `data`: the checksum of everything given so
/// far.
#[must_use]
pub const fn adler32_update(adler: u32, data: &[u8]) -> u32 {
    // 5,552 bytes is the most the two sums can take before they must be reduced.
    const CHUNK: usize = 5552;
    let (mut s1, mut s2) = (adler & 0xFFFF, adler >> 16);
    let mut i = 0;
    while i < data.len() {
        let end = if data.len() - i < CHUNK {
            data.len()
        } else {
            i + CHUNK
        };
        while i < end {
            s1 += data[i] as u32;
            s2 += s1;
            i += 1;
        }
        s1 %= 65521;
        s2 %= 65521;
    }
    (s2 << 16) | s1
}

/// The CRC-32 checksum of `data`, as gzip and PNG use it (`mz_crc32`).
#[must_use]
pub const fn crc32(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// Continues the CRC-32 checksum `crc` over `data` using slice-by-8 lookup tables: the
/// checksum of everything given so far.
#[must_use]
pub const fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    let mut i = 0;
    while i + 8 <= data.len() {
        let lo = c ^ u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
        let hi = u32::from_le_bytes([data[i + 4], data[i + 5], data[i + 6], data[i + 7]]);
        c = tables::CRC_TABLES[7][(lo & 0xFF) as usize]
            ^ tables::CRC_TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ tables::CRC_TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ tables::CRC_TABLES[4][(lo >> 24) as usize]
            ^ tables::CRC_TABLES[3][(hi & 0xFF) as usize]
            ^ tables::CRC_TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ tables::CRC_TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ tables::CRC_TABLES[0][(hi >> 24) as usize];
        i += 8;
    }
    while i < data.len() {
        c = (c >> 8) ^ tables::CRC_TABLES[0][((c ^ data[i] as u32) & 0xFF) as usize];
        i += 1;
    }
    !c
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn the_checksums_are_the_known_ones_including_in_const() {
        const CONST_ADLER: u32 = adler32(b"Wikipedia");
        const CONST_CRC: u32 = crc32(b"123456789");
        const CONST_OPTS: Options =
            Options::from_level(Level::BEST, Format::Gzip, Strategy::Filtered);
        const CONST_BOUND: usize = compress_bound(1000);
        assert_eq!(CONST_ADLER, 0x11E6_0398);
        assert_eq!(CONST_CRC, 0xCBF4_3926);
        assert!(CONST_OPTS.filter_matches && CONST_OPTS.format == Format::Gzip);
        assert_eq!(CONST_BOUND, 1228);

        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        // In pieces as in one go, across unaligned lengths and Adler reduction boundaries.
        let data: Vec<u8> = (0..20_000u32)
            .map(|i| (i * 7 + i / 255) as u8 | 0x80)
            .collect();
        for split in [0, 1, 7, 8, 9, 15, 63, 5552, 5553, 19_999] {
            let (a, b) = data.split_at(split);
            assert_eq!(adler32_update(adler32(a), b), adler32(&data));
            assert_eq!(crc32_update(crc32(a), b), crc32(&data));
        }
    }

    #[test]
    fn zero_length_huffman_bomb_returns_output_too_large_without_allocating() {
        let bomb = [0x05u8, 0x00, 0x80, 0x00, 0xFE, 0x16, 0x00, 0x00];
        let mut out = Vec::new();
        assert_eq!(
            decompress_into(&bomb, Format::Raw, 1 << 30, &mut out),
            Err(DecompressError::OutputTooLarge)
        );
        assert_eq!(out.capacity(), 0);
        assert_eq!(
            decompress_with(&bomb, Format::Raw, 1 << 30),
            Err(DecompressError::OutputTooLarge)
        );
        let mut slice = [0u8; 64];
        assert_eq!(
            decompress_slice(&bomb, Format::Raw, &mut slice),
            Err(DecompressError::OutputTooLarge)
        );
    }

    #[test]
    fn levels_are_0_to_10_or_the_default() {
        assert_eq!(Level::new(10), Some(Level::UBER));
        assert_eq!(Level::new(11), None);
        assert_eq!(Level::try_from(12), Err(UnsupportedLevel(12)));
        assert_eq!(Level::DEFAULT.get(), None);
        assert_eq!(Level::BEST.get(), Some(9));
        // The default searches as level 6 does and parses as level 3 does.
        let default = Options::default();
        let six = Options::from_level(Level::new(6).unwrap(), Format::Zlib, Strategy::Default);
        assert_eq!(default.max_probes, six.max_probes);
        assert!(default.greedy_parsing && !six.greedy_parsing);
    }

    fn sample() -> Vec<u8> {
        let mut data = Vec::new();
        let mut state = 7u32;
        for i in 0..70_000u32 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            // Runs, repeats and noise.
            data.push(match (i / 3000) % 4 {
                0 => (i / 50) as u8,
                1 => b"the quick brown fox "[(i % 20) as usize],
                2 => (state >> 24) as u8,
                _ => (state >> 30) as u8,
            });
        }
        data
    }

    #[test]
    fn data_round_trips_at_every_level_strategy_and_format() {
        let data = sample();
        let mut sizes = Vec::new();
        for level in [Level::DEFAULT]
            .into_iter()
            .chain((0..=10).filter_map(Level::new))
        {
            let stream = compress(&data, level);
            assert!(stream.len() <= compress_bound(data.len()));
            assert_eq!(decompress(&stream, data.len()).unwrap(), data, "{level:?}");
            sizes.push(stream.len());
            for strategy in [
                Strategy::Filtered,
                Strategy::HuffmanOnly,
                Strategy::Rle,
                Strategy::Fixed,
            ] {
                for format in [Format::Zlib, Format::Raw, Format::Gzip] {
                    let options = Options::from_level(level, format, strategy);
                    let stream = compress_with(&data, &options);
                    assert!(stream.len() <= compress_bound(data.len()));
                    let result = decompress_with(&stream, format, data.len()).unwrap();
                    assert_eq!(result.data, data, "{level:?} {strategy:?} {format:?}");
                    assert_eq!(result.bytes_read, stream.len());
                    assert_eq!(result.bytes_written, data.len());
                }
            }
        }
        // Level 0 stores, and level 10 is the smallest.
        assert!(sizes[1] > data.len() && sizes[11] < data.len() / 2 && sizes[11] <= sizes[2]);
        // Nothing in, a stream of nothing out.
        assert_eq!(decompress(&compress(&[], Level::BEST), 0).unwrap(), b"");
    }

    #[test]
    fn compress_into_decompress_into_slice_and_reset_reuse_buffers() {
        use core::hash::{Hash, Hasher};
        struct DummyHasher(u64);
        impl Hasher for DummyHasher {
            fn finish(&self) -> u64 {
                self.0
            }
            fn write(&mut self, bytes: &[u8]) {
                for &b in bytes {
                    self.0 = self.0.wrapping_mul(131).wrapping_add(u64::from(b));
                }
            }
        }

        let data = sample();
        let opts_zlib = Options::from_level(Level::FASTEST, Format::Zlib, Strategy::Default);
        let opts_gzip = Options::from_level(Level::BEST, Format::Gzip, Strategy::Default);
        assert!(compress_bound(usize::MAX) >= usize::MAX - 16);

        let mut comp_buf = Vec::new();
        compress_into(&data, &opts_gzip, &mut comp_buf);
        assert_eq!(comp_buf, compress_with(&data, &opts_gzip));
        let warm_ptr = comp_buf.as_ptr();
        compress_into(&data, &opts_zlib, &mut comp_buf);
        assert_eq!(comp_buf.as_ptr(), warm_ptr);
        assert_eq!(comp_buf, compress_with(&data, &opts_zlib));

        let mut decomp_buf = Vec::with_capacity(data.len());
        let dec_ptr = decomp_buf.as_ptr();
        let res = decompress_into(&comp_buf, Format::Zlib, data.len(), &mut decomp_buf).unwrap();
        assert_eq!(decomp_buf.as_ptr(), dec_ptr);
        assert_eq!(res.data, b"");
        assert_eq!(res.bytes_read, comp_buf.len());
        assert_eq!(res.bytes_written, data.len());
        assert_eq!(decomp_buf, data);

        // Hash derives on UnsupportedLevel and Decompressed.
        let mut h = DummyHasher(0);
        UnsupportedLevel(11).hash(&mut h);
        res.hash(&mut h);
        assert_ne!(h.finish(), 0);

        let mut slice_buf = vec![0u8; data.len() + 16];
        let sres = decompress_slice(&comp_buf, Format::Zlib, &mut slice_buf).unwrap();
        assert_eq!(sres.bytes_read, comp_buf.len());
        assert_eq!(sres.bytes_written, data.len());
        assert_eq!(&slice_buf[..sres.bytes_written], &data[..]);
        assert_eq!(
            decompress_slice(&comp_buf, Format::Zlib, &mut slice_buf[..data.len() - 1]),
            Err(DecompressError::OutputTooLarge)
        );

        // Compressor::reset, reset_with, Clone, Default, Debug.
        let mut compressor = Compressor::default();
        let _ = alloc::format!("{compressor:?}");
        compressor.compress(&data[..1000], Flush::None).unwrap();
        let mut cloned = compressor.clone();
        compressor.compress(&data[1000..], Flush::Finish).unwrap();
        cloned.compress(&data[1000..], Flush::Finish).unwrap();
        assert_eq!(compressor.take_output(), cloned.take_output());

        compressor.reset_with(&opts_gzip);
        compressor.compress(&data, Flush::Finish).unwrap();
        assert_eq!(compressor.crc32(), crc32(&data));
        assert_eq!(compressor.take_output(), compress_with(&data, &opts_gzip));

        compressor.reset();
        compressor.compress(b"again", Flush::Finish).unwrap();
        assert_eq!(
            decompress_with(&compressor.take_output(), Format::Gzip, 10)
                .unwrap()
                .data,
            b"again"
        );
    }

    #[test]
    fn gzip_optional_header_fields_and_trailers_are_validated() {
        let payload = b"RFC 1952 gzip header with FEXTRA, FNAME, FCOMMENT, and FHCRC!";
        let raw_opts = Options::from_level(Level::DEFAULT, Format::Raw, Strategy::Default);
        let deflate_body = compress_with(payload, &raw_opts);

        let mut gz = Vec::new();
        // FLG = FTEXT(0x01) | FHCRC(0x02) | FEXTRA(0x04) | FNAME(0x08) | FCOMMENT(0x10) = 0x1F
        gz.extend_from_slice(&[0x1F, 0x8B, 8, 0x1F, 1, 2, 3, 4, 0, 0xFF]);
        // FEXTRA: XLEN = 3, bytes = b"xyz"
        gz.extend_from_slice(&[3, 0, b'x', b'y', b'z']);
        // FNAME (NUL-terminated)
        gz.extend_from_slice(b"hello.txt\0");
        // FCOMMENT (NUL-terminated)
        gz.extend_from_slice(b"a comment\0");
        // FHCRC: low 16 bits of CRC-32 of header so far
        let hcrc = (crc32(&gz) & 0xFFFF) as u16;
        gz.extend_from_slice(&hcrc.to_le_bytes());
        let header_end = gz.len();
        gz.extend_from_slice(&deflate_body);
        gz.extend_from_slice(&crc32(payload).to_le_bytes());
        gz.extend_from_slice(&(payload.len() as u32).to_le_bytes());

        let res = decompress_with(&gz, Format::Gzip, payload.len()).unwrap();
        assert_eq!(res.data, payload);
        assert_eq!(res.bytes_read, gz.len());

        // Streaming Decompressor in 1-byte chunks handles full RFC 1952 header too.
        let mut dec = Decompressor::new(Format::Gzip);
        let mut streamed = Vec::new();
        for (i, byte) in gz.iter().enumerate() {
            let mut one = [0u8; 4];
            let step = dec
                .decompress(core::slice::from_ref(byte), &mut one, i + 1 == gz.len())
                .unwrap();
            streamed.extend_from_slice(&one[..step.bytes_written]);
        }
        assert!(dec.is_finished());
        assert_eq!(streamed, payload);

        // Corrupt FHCRC -> ChecksumMismatch
        let mut bad_hcrc = gz.clone();
        bad_hcrc[header_end - 1] ^= 1;
        assert_eq!(
            decompress_with(&bad_hcrc, Format::Gzip, payload.len()),
            Err(DecompressError::ChecksumMismatch)
        );

        // Corrupt ISIZE -> ChecksumMismatch
        let mut bad_isize = gz.clone();
        *bad_isize.last_mut().unwrap() ^= 1;
        assert_eq!(
            decompress_with(&bad_isize, Format::Gzip, payload.len()),
            Err(DecompressError::ChecksumMismatch)
        );

        // Reserved FLG bit set -> Invalid
        let mut bad_flg = gz.clone();
        bad_flg[3] |= 0x20;
        assert_eq!(
            decompress_with(&bad_flg, Format::Gzip, payload.len()),
            Err(DecompressError::Invalid)
        );

        // Truncated inside trailer -> Truncated
        assert_eq!(
            decompress_with(&gz[..gz.len() - 1], Format::Gzip, payload.len()),
            Err(DecompressError::Truncated)
        );
    }

    #[test]
    fn preset_dictionaries_compress_and_validate_fdict() {
        let dict = b"common-json-key\": \"shared-prefix-value\", \"status\": \"ok\", ";
        let msg = b"{\"common-json-key\": \"shared-prefix-value\", \"status\": \"ok\", \"id\": 42}";

        for format in [Format::Zlib, Format::Raw, Format::Gzip] {
            let opts = Options::from_level(Level::BEST, format, Strategy::Default);
            let without_dict = compress_with(msg, &opts);
            let with_dict = compress_with_dict(msg, &opts, dict);
            // Preset dictionary shrinks small repetitive payloads substantially.
            assert!(with_dict.len() < without_dict.len(), "{format:?}");

            let round_trip = decompress_with_dict(&with_dict, format, msg.len(), dict).unwrap();
            assert_eq!(round_trip.data, msg);
            assert_eq!(round_trip.bytes_read, with_dict.len());

            if format == Format::Zlib {
                // Without dictionary -> Invalid (FDICT set).
                assert_eq!(
                    decompress_with(&with_dict, Format::Zlib, msg.len()),
                    Err(DecompressError::Invalid)
                );
                // Wrong dictionary -> ChecksumMismatch (Adler-32 DICTID mismatch).
                assert_eq!(
                    decompress_with_dict(&with_dict, Format::Zlib, msg.len(), b"wrong-dict"),
                    Err(DecompressError::ChecksumMismatch)
                );
                // Stream without FDICT still decompresses when a dictionary is supplied.
                assert_eq!(
                    decompress_with_dict(&without_dict, Format::Zlib, msg.len(), dict)
                        .unwrap()
                        .data,
                    msg
                );
            }
        }

        // Dictionary larger than 32 KiB uses full Adler-32 ID and last 32 KiB window.
        let big_dict: Vec<u8> = (0..50_000u32).map(|i| (i * 13 + 7) as u8).collect();
        let tail_payload = &big_dict[big_dict.len() - 1024..];
        let opts = Options::from_level(Level::DEFAULT, Format::Zlib, Strategy::Default);
        let packed = compress_with_dict(tail_payload, &opts, &big_dict);
        assert!(packed.len() < 40);
        assert_eq!(
            decompress_with_dict(&packed, Format::Zlib, tail_payload.len(), &big_dict)
                .unwrap()
                .data,
            tail_payload
        );

        // Small dictionaries (0..=4 bytes) and boundary-crossing repeats from dict into output.
        for small_dict in [&b""[..], b"a", b"ab", b"abc", b"abcd"] {
            let repeated = b"abcdabcdabcdabcd";
            let s = compress_with_dict(repeated, &opts, small_dict);
            assert_eq!(
                decompress_with_dict(&s, Format::Zlib, repeated.len(), small_dict)
                    .unwrap()
                    .data,
                repeated
            );
        }

        // Multiple Sync/Full flushes write the container header only once (`wrote_header`).
        let mut comp = Compressor::new(&Options::from_level(
            Level::FASTEST,
            Format::Gzip,
            Strategy::Default,
        ));
        for chunk in [b"one".as_slice(), b"two", b"three"] {
            comp.compress(chunk, Flush::Sync).unwrap();
            comp.compress(b"!", Flush::Full).unwrap();
        }
        comp.compress(&[], Flush::Finish).unwrap();
        assert_eq!(
            decompress_with(&comp.take_output(), Format::Gzip, 64)
                .unwrap()
                .data,
            b"one!two!three!"
        );
    }

    #[test]
    fn overlapping_matches_of_every_period_round_trip() {
        for period in 2..=17usize {
            let pattern: Vec<u8> = (0..period).map(|i| (i as u8).wrapping_mul(37)).collect();
            let data: Vec<u8> = pattern.iter().copied().cycle().take(4096 + 13).collect();
            let stream = compress(&data, Level::BEST);
            assert_eq!(decompress(&stream, data.len()).unwrap(), data);
            let mut slice = vec![0u8; data.len()];
            let res = decompress_slice(&stream, Format::Zlib, &mut slice).unwrap();
            assert_eq!(res.bytes_written, data.len());
            assert_eq!(slice, data);
        }
    }

    #[test]
    fn bad_streams_are_refused_with_the_reason() {
        let data = sample();
        let stream = compress(&data, Level::new(6).unwrap());
        assert_eq!(
            decompress(&stream, data.len() - 1),
            Err(DecompressError::OutputTooLarge)
        );
        assert_eq!(
            decompress(&stream[..stream.len() - 1], data.len()),
            Err(DecompressError::Truncated)
        );
        let mut damaged = stream.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(
            decompress(&damaged, data.len()),
            Err(DecompressError::ChecksumMismatch)
        );
        assert_eq!(
            decompress(b"\x78\x9C\xFF", 100),
            Err(DecompressError::Invalid)
        );
    }

    #[test]
    fn damaged_streams_never_give_more_than_the_limit() {
        // Random bytes, and valid streams with bytes changed: whatever comes of them, nothing
        // panics and no more than the limit comes out.
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        let options = Options {
            format: Format::Raw,
            max_probes: 128,
            greedy_parsing: false,
            ..Options::default()
        };
        let good = compress_with(
            &(0..3000u32)
                .map(|i| (i % 251) as u8 ^ (i / 97) as u8)
                .collect::<Vec<u8>>(),
            &options,
        );
        for i in 0..6000 {
            let stream: Vec<u8> = if i % 2 == 0 {
                (0..=(next() % 80)).map(|_| next() as u8).collect()
            } else {
                let mut stream = good.clone();
                for _ in 0..=(next() % 4) {
                    let at = next() as usize % stream.len();
                    stream[at] = next() as u8;
                }
                stream
            };
            let limit = next() as usize % 5000;
            if let Ok(result) = decompress_with(&stream, Format::Raw, limit) {
                assert!(result.data.len() <= limit && result.bytes_read <= stream.len());
            }
            let _ = decompress(&stream, limit);
        }
    }

    #[test]
    fn input_in_pieces_gives_the_same_stream() {
        let data: Vec<u8> = (0..100_000u32)
            .map(|i| (i.wrapping_mul(i) >> 7) as u8 ^ (i / 1000) as u8)
            .collect();
        let options = Options::from_level(Level::new(6).unwrap(), Format::Zlib, Strategy::Default);
        let whole = compress_with(&data, &options);
        let mut compressor = Compressor::new(&options);
        for piece in data.chunks(777) {
            compressor.compress(piece, Flush::None).unwrap();
            assert!(!compressor.is_finished());
        }
        compressor.compress(&[], Flush::Finish).unwrap();
        assert!(compressor.is_finished());
        assert_eq!(compressor.adler32(), adler32(&data));
        assert_eq!(compressor.take_output(), whole);
        // Once finished, it accepts no more.
        assert_eq!(
            compressor.compress(b"more", Flush::Finish),
            Err(AlreadyFinished)
        );
        assert_eq!(compressor.take_output(), b"");
        // A sync flush in the middle leaves a stream that still holds everything.
        let mut compressor = Compressor::new(&options);
        compressor.compress(&data[..40_000], Flush::Sync).unwrap();
        let flushed = compressor.output().len();
        assert_eq!(
            decompress(compressor.output(), data.len()),
            Err(DecompressError::Truncated)
        );
        compressor.compress(&data[40_000..], Flush::Finish).unwrap();
        let stream = compressor.take_output();
        assert!(stream.len() > flushed);
        assert_eq!(decompress(&stream, data.len()).unwrap(), data);
    }

    #[cfg(feature = "std")]
    #[test]
    fn std_io_streaming_adapters_round_trip_across_chunk_sizes() {
        use crate::io::{
            DeflateDecoder, DeflateEncoder, GzipDecoder, GzipEncoder, ZlibDecoder, ZlibEncoder,
        };
        use std::io::{Read, Write};

        let data = sample();

        // ZlibEncoder + ZlibDecoder (including mid-stream flush and tiny reads)
        let mut zenc = ZlibEncoder::new(Vec::new(), Level::DEFAULT);
        for (i, chunk) in data.chunks(1337).enumerate() {
            zenc.write_all(chunk).unwrap();
            if i == 10 {
                zenc.flush().unwrap();
            }
        }
        let zstream = zenc.finish().unwrap();
        let mut zdec = ZlibDecoder::new(&zstream[..]);
        let mut zout = Vec::new();
        let mut small = [0u8; 257];
        loop {
            let n = zdec.read(&mut small).unwrap();
            if n == 0 {
                break;
            }
            zout.extend_from_slice(&small[..n]);
        }
        assert_eq!(zout, data);

        // DeflateEncoder + DeflateDecoder (including stored blocks Level::NONE and drop-finish)
        let mut dstream = Vec::new();
        {
            let mut denc = DeflateEncoder::new(&mut dstream, Level::NONE);
            denc.write_all(&data).unwrap();
        }
        let mut dout = Vec::new();
        DeflateDecoder::new(&dstream[..])
            .read_to_end(&mut dout)
            .unwrap();
        assert_eq!(dout, data);

        // GzipEncoder + GzipDecoder (including concatenated multi-member gzip streams!)
        let mut g1 = GzipEncoder::new(Vec::new(), Level::FASTEST);
        g1.write_all(&data[..25_000]).unwrap();
        let mut gstream = g1.finish().unwrap();
        let mut g2 = GzipEncoder::new(Vec::new(), Level::BEST);
        g2.write_all(&data[25_000..]).unwrap();
        gstream.extend_from_slice(&g2.finish().unwrap());

        let mut gout = Vec::new();
        GzipDecoder::new(&gstream[..])
            .read_to_end(&mut gout)
            .unwrap();
        assert_eq!(gout, data);

        // Preset dictionary via ZlibEncoder::with_dict + ZlibDecoder::new_with_dict
        let dict = &data[..4096];
        let opts = Options::from_level(Level::DEFAULT, Format::Zlib, Strategy::Default);
        let mut denc = ZlibEncoder::with_dict(Vec::new(), &opts, dict);
        denc.write_all(&data[..8192]).unwrap();
        let dict_stream = denc.finish().unwrap();
        let mut dict_out = Vec::new();
        ZlibDecoder::new_with_dict(&dict_stream[..], dict)
            .read_to_end(&mut dict_out)
            .unwrap();
        assert_eq!(dict_out, &data[..8192]);

        // Zero-length Huffman bomb rejected by streaming decoder without allocating
        let bomb = [0x05u8, 0x00, 0x80, 0x00, 0xFE, 0x16, 0x00, 0x00];
        let mut bomb_out = Vec::new();
        assert_eq!(
            DeflateDecoder::new(&bomb[..])
                .read_to_end(&mut bomb_out)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(bomb_out.capacity(), 0);
    }
}

/// The README's examples, compiled and run as doctests.
#[cfg(all(doctest, feature = "std", feature = "zip"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

/// The Guide's examples, compiled and run as doctests.
#[cfg(all(doctest, feature = "std", feature = "zip"))]
#[doc = include_str!("../docs/guide.md")]
struct GuideDoctests;
