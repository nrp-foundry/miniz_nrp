# Changelog

## 0.4.0

- **`.zip` archives.** Added `miniz_nrp::zip` (`ZipReader`, `ZipWriter`, CRC-32 checks, Zip64
  metadata, and `ZipEntry::sanitized_name` against Zip-Slip paths), working in `#![no_std]` +
  `alloc`, plus `ZipStreamReader` and `ZipStreamWriter` over `std::io` with `std`. Added the
  `std` and `zip` features (both on by default) and the `zip_archive` example. Compressed
  output is unchanged.

- **`#![no_std]` targets checked in CI, and fuzzing.** CI now builds with default features
  off for `thumbv7em-none-eabihf` and `wasm32-unknown-unknown`. Added `cargo fuzz` targets
  (`fuzz/`) and a `fuzz_smoke` test, and docs.rs now builds with every feature.

- The repository moved to <https://github.com/nrp-foundry/miniz_nrp>.

## 0.3.0

- **Gzip, preset dictionaries, streaming decompression and `std::io` adapters.** Added
  `Format::Gzip` (RFC 1952), preset dictionary compression and decompression
  (`compress_with_dict`, `decompress_with_dict`), a resumable 32 KiB circular-window
  `Decompressor`, and (under the default `std` feature)
  `io::{ZlibEncoder, ZlibDecoder, DeflateEncoder, DeflateDecoder, GzipEncoder, GzipDecoder}`
  implementing `std::io::{Read, Write}`.

- **`#![no_std]` support and buffer-reusing APIs.** Disabling default features builds with
  `#![no_std]` and `alloc`. Added `Compressor::reset` and `reset_with`, `compress_into`,
  `decompress_into`, `decompress_slice`, and `const fn compress_bound`.

- **Security and performance improvements.** Closed a crafted zero-length Huffman slow-path
  loop in `inflate` so streams exceeding `max_output_len` fail immediately with
  `DecompressError::OutputTooLarge` without allocating, consolidated `Compressor` state into a
  single `Box` allocation, added slice-by-8 CRC-32 tables and doubling periodic match copies,
  and replaced `blocks_written: u32` wrap tracking with `wrote_header: bool`.

- Output is unchanged, checked against miniz on 30,000 sources (809 MB).

## 0.2.1

- **Stricter lints, enforced in CI.** `Cargo.toml` turns on clippy's pedantic group for every
  target, and forbids `unsafe` code in the tests, examples and benchmarks as well as the
  library. The functions that return a `Result` document their errors.

- **No `expect` in the library.** `compress_with` no longer goes through a check that cannot
  fail.

- Output is unchanged, checked against miniz on 30,000 sources (809 MB), and so is speed.

## 0.2.0

- **Breaking: an idiomatic API.** Compression levels are a `Level` type (0 to 10, or
  `Level::DEFAULT`, miniz's default), so `compress(&data, Level::DEFAULT)` replaces
  `compress(&data, -1)`. miniz's compression flags are an `Options` struct of named fields,
  with a `Format` (zlib or raw DEFLATE) and, through `Options::from_level`, a `Strategy`;
  `compress_with` compresses with them. Decompression returns a `Result` with a
  `DecompressError` saying why it failed: `decompress` reads a zlib stream, replacing
  `uncompress`, and `decompress_with` reads either format and reports the input it
  occupied. Streaming compression is a `Compressor` with a `Flush` enum, whose `compress`
  returns a `Result` in place of a status code. The checksums are `adler32` and `crc32`,
  with `adler32_update` and `crc32_update` to continue one. The `tdef` and `tinfl` modules
  are no longer public.

- **Faster.** Compression is 4% to 37% faster and decompression 39% to 74% faster at levels
  1 to 9, depending on the data and level (see [Performance](docs/performance.md)). Output
  is unchanged, checked against miniz on 30,000 files (800 MB).

- **Rewritten as idiomatic Rust.** The code no longer mirrors miniz's C line by line.

- **Documentation.** Every public item is documented, the README is a short overview, and
  the detail is in [Guide](docs/guide.md), [Verification](docs/verification.md) and
  [Performance](docs/performance.md).

## 0.1.0

- First release: miniz's compressor and decompressor, moved out of
  [rustbcx](https://github.com/nrp-foundry/rustbcx), where it was `rustbcx::miniz`.
