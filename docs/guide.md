# Guide

[Overview](../README.md) · **Guide** · [Verification](verification.md) · [Performance](performance.md)

---

- [Compression levels](#compression-levels)
- [Options and container formats](#options-and-container-formats)
- [Preset dictionaries and buffer reuse](#preset-dictionaries-and-buffer-reuse)
- [Compressing and decompressing in pieces](#compressing-and-decompressing-in-pieces)
- [`std::io` streaming adapters](#stdio-streaming-adapters)
- [`.zip` archives (`miniz_nrp::zip`)](#zip-archives-miniz_nrpzip)
- [Checksums](#checksums)
- [Correspondence with miniz](#correspondence-with-miniz)
- [Differences from miniz](#differences-from-miniz)

## Compression levels

| Level | Constant | Candidates searched | Parsing |
|---|---|---|---|
| 0 | `Level::NONE` | none: data stored as is | |
| 1 | `Level::FASTEST` | 1 | Greedy |
| 2, 3 | | 6, 32 | Greedy |
| 4 to 8 | | 16 to 512 | Lazy |
| 9 | `Level::BEST` | 768 | Lazy |
| 10 | `Level::UBER` | 1,500 | Lazy |
| default | `Level::DEFAULT` | 128, as level 6 | Greedy |

Greedy parsing takes each match as it is found; lazy parsing first checks whether the next
position has a longer one. `Level::DEFAULT` is miniz's `MZ_DEFAULT_COMPRESSION`, the level
`mz_compress` uses: it searches as level 6 does but parses greedily, so its streams differ
from level 6's.

`Level::new` accepts 0 to 10 and returns `None` otherwise; `Level::try_from` does the same with
an error.

## Options and container formats

`compress` writes a zlib stream at a level. For raw DEFLATE (`Format::Raw`), gzip
(`Format::Gzip`), a strategy, or finer control, `compress_with` takes `Options`: miniz's
compression flags as named fields. `Options::from_level` gives the options miniz derives from
a level, format and strategy (`tdefl_create_comp_flags_from_zip_params`), and any field can
then be changed:

```rust
use miniz_nrp::{Format, Level, Options, Strategy, compress_with, decompress_with};

let data = vec![42u8; 10_000];
let options = Options::from_level(Level::BEST, Format::Gzip, Strategy::Rle);
let stream = compress_with(&data, &options);

let result = decompress_with(&stream, Format::Gzip, data.len()).unwrap();
assert_eq!(result.data, data);
```

| Strategy | Effect |
|---|---|
| `Strategy::Default` | General-purpose compression |
| `Strategy::Filtered` | Matches of five bytes or fewer are discarded |
| `Strategy::HuffmanOnly` | No matches: Huffman coding of the bytes only |
| `Strategy::Rle` | Only runs of the preceding byte |
| `Strategy::Fixed` | Only DEFLATE's fixed Huffman codes |

## Preset dictionaries and buffer reuse

`compress_with_dict` and `decompress_with_dict` prime the 32 KiB sliding window with shared
dictionary bytes (and write/verify the `FDICT` Adler-32 identifier on `Format::Zlib` streams).
`compress_into`, `decompress_into`, and `decompress_slice` avoid heap allocation on hot paths:

```rust
use miniz_nrp::{Format, Level, Options, Strategy, compress_into, decompress_slice};

let options = Options::from_level(Level::FASTEST, Format::Raw, Strategy::Default);
let mut compressed = Vec::new();
compress_into(b"zero-allocation slice decode", &options, &mut compressed);

let mut out = [0u8; 64];
let res = decompress_slice(&compressed, Format::Raw, &mut out).unwrap();
assert_eq!(&out[..res.bytes_written], b"zero-allocation slice decode");
```

## Compressing and decompressing in pieces

A `Compressor` accepts input in pieces (`reset` and `reset_with` reuse its internal window and
hash tables across streams). Each call to `compress` takes all the input it is given and a
`Flush`:

- `Flush::None` waits for more input.
- `Flush::Sync` ends the current block and pads to a byte boundary, so that everything given
  so far can be decompressed from the output so far.
- `Flush::Full` does the same and forgets the input so far, so that decompression could start
  again from that point.
- `Flush::Finish` ends the stream. After it, `compress` returns `Err(AlreadyFinished)`.

```rust
use miniz_nrp::{Compressor, Decompressor, Flush, Format, Options, compress_with};

let data = b"a stream compressed in pieces, a stream compressed in pieces".repeat(50);
let options = Options::default();

let mut compressor = Compressor::new(&options);
for piece in data.chunks(100) {
    compressor.compress(piece, Flush::None).unwrap();
}
compressor.compress(&[], Flush::Finish).unwrap();

let encoded = compressor.take_output();
assert_eq!(encoded, compress_with(&data, &options));

let mut decompressor = Decompressor::new(Format::Zlib);
let mut decoded = Vec::new();
let mut buf = [0u8; 256];
let mut pos = 0;
while !decompressor.is_finished() {
    let step = decompressor.decompress(&encoded[pos..], &mut buf, true).unwrap();
    pos += step.bytes_read;
    decoded.extend_from_slice(&buf[..step.bytes_written]);
}
assert_eq!(decoded, data);
```

One-shot `decompress` and `decompress_with` take a limit on the decompressed size and fail
with `DecompressError` (`Truncated`, `Invalid`, `ChecksumMismatch`, or `OutputTooLarge`).
Output is allocated as it is produced, so a large limit costs nothing for a small stream.

## `std::io` streaming adapters

With the default `std` feature, `miniz_nrp::io` provides `ZlibEncoder` / `ZlibDecoder`,
`DeflateEncoder` / `DeflateDecoder`, and `GzipEncoder` / `GzipDecoder` (including multi-member
gzip decoding):

```rust
use std::io::{Read, Write};
use miniz_nrp::Level;
use miniz_nrp::io::{GzipDecoder, GzipEncoder};

let mut enc = GzipEncoder::new(Vec::new(), Level::DEFAULT);
enc.write_all(b"streamed gzip payload").unwrap();
let bytes = enc.finish().unwrap();

let mut out = Vec::new();
GzipDecoder::new(&bytes[..]).read_to_end(&mut out).unwrap();
assert_eq!(out, b"streamed gzip payload");
```

## `.zip` archives (`miniz_nrp::zip`)

With the default `zip` feature, `miniz_nrp::zip` reads and writes `.zip` archives:

- **In `#![no_std]` + `alloc`:** `ZipWriter` builds an archive into a `Vec<u8>` (reusing a
  single raw-DEFLATE `Compressor` across entries), and `ZipReader` parses the End of Central
  Directory (including Zip64 metadata) and extracts entries from `&[u8]`, verifying both
  uncompressed byte length and CRC-32.
- **With `std`:** `ZipStreamWriter<W: Write>` streams archives directly to any `Write` sink
  without requiring `Seek`, and `ZipStreamReader<R: Read + Seek>` (including
  `ZipStreamReader::open(path)`) seeks to the Central Directory and streams entries on demand.
- **Zip-Slip protection:** Always inspect `entry.sanitized_name()` before mapping an archive
  entry to a host path; it rejects empty paths, NUL bytes, drive letters / colons, leading `/`
  or `\`, and `.` or `..` segments.

```rust
use miniz_nrp::Level;
use miniz_nrp::zip::{CompressionMethod, ZipFileOptions, ZipReader, ZipWriter};

let mut writer = ZipWriter::new();
writer.set_comment("release bundle").unwrap();
writer.add_directory("config").unwrap();
writer.add_file("config/app.toml", b"port = 8080\n", Level::DEFAULT).unwrap();
writer
    .add_file_with_options(
        "config/nonce.bin",
        &[0x91, 0x4C, 0x2F, 0xE8],
        &ZipFileOptions::from_level(Level::BEST).store_if_incompressible(true),
    )
    .unwrap();
let archive = writer.finish().unwrap();

let reader = ZipReader::new(&archive).unwrap();
assert_eq!(reader.comment(), "release bundle");
assert_eq!(
    reader.entry_by_name("config/nonce.bin").unwrap().1.method,
    CompressionMethod::Stored
);
assert_eq!(
    reader.extract_by_name("config/app.toml", 1024).unwrap(),
    b"port = 8080\n"
);
```

## Checksums

`adler32` and `crc32` compute the checksums of a slice (including in `const` contexts);
`adler32_update` and `crc32_update` continue a checksum over more data:

```rust
use miniz_nrp::{adler32, adler32_update, crc32, crc32_update};

const CRC: u32 = crc32(b"123456789");
assert_eq!(CRC, 0xCBF4_3926);

let (head, tail) = b"Wikipedia".split_at(4);
assert_eq!(adler32_update(adler32(head), tail), 0x11E6_0398);
assert_eq!(crc32_update(crc32(head), tail), crc32(b"Wikipedia"));
```

## Correspondence with miniz

| miniz | miniz_nrp |
|---|---|
| `mz_compress2(dest, len, source, source_len, level)` | `compress(source, level)` |
| `mz_uncompress` | `decompress(stream, max_len)` |
| `tdefl_compress_mem_to_heap(source, len, out_len, flags)` | `compress_with(source, &options)` |
| `tdefl_create_comp_flags_from_zip_params(level, window_bits, strategy)` | `Options::from_level(level, format, strategy)` |
| `tdefl_init` with `tdefl_compress_buffer` | `Compressor::new` with `Compressor::compress` |
| `TDEFL_NO_FLUSH`, `TDEFL_SYNC_FLUSH`, `TDEFL_FULL_FLUSH`, `TDEFL_FINISH` | `Flush::None`, `Flush::Sync`, `Flush::Full`, `Flush::Finish` |
| `tdefl_get_adler32` | `Compressor::adler32` |
| `tinfl_decompress` (one-shot or incremental) | `decompress_with` / `Decompressor::decompress` |
| `TINFL_FLAG_PARSE_ZLIB_HEADER` | `Format::Zlib` |
| `mz_zip_reader_*` / `mz_zip_writer_*` | `zip::ZipReader`, `zip::ZipStreamReader`, `zip::ZipWriter`, `zip::ZipStreamWriter` |
| `mz_adler32`, `mz_crc32` | `adler32_update`, `crc32_update` |

| `tdefl` flag | `Options` field |
|---|---|
| The low 12 bits: probes | `max_probes` |
| `TDEFL_WRITE_ZLIB_HEADER` | `format: Format::Zlib` |
| `TDEFL_COMPUTE_ADLER32` | `compute_adler32` |
| `TDEFL_GREEDY_PARSING_FLAG` | `greedy_parsing` |
| `TDEFL_RLE_MATCHES` | `rle_matches` |
| `TDEFL_FILTER_MATCHES` | `filter_matches` |
| `TDEFL_FORCE_ALL_STATIC_BLOCKS` | `force_static_blocks` |
| `TDEFL_FORCE_ALL_RAW_BLOCKS` | `force_raw_blocks` |

## Differences from miniz

- **Output is collected, not written to a callback.** `Compressor` keeps its output until
  `take_output` takes it (or `compress_into` swaps in a caller's `Vec<u8>`). Where miniz
  writes blocks into a buffer of the caller's, the blocks it writes are the same.

- **Explicit one-shot vs incremental decompression.** `decompress_with`, `decompress_into`,
  and `decompress_slice` decode complete inputs in one call without allocating a 32 KiB
  ring-buffer window, whereas `Decompressor` maintains the 32 KiB window to pause and resume
  across arbitrary input/output chunk boundaries.

- **No status codes.** Errors are `Result`s: `DecompressError`, `AlreadyFinished`, and
  `zip::ZipError` replace C integer status codes.

- **`TDEFL_NONDETERMINISTIC_PARSING_FLAG` is not offered**, since it lets output depend on
  the contents of uninitialised memory.
