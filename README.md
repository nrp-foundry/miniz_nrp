# miniz_nrp

**zlib, gzip, raw DEFLATE, and `.zip` archives in pure, safe Rust, bit-identical to miniz.**

**Overview** · [Guide](docs/guide.md) · [Verification](docs/verification.md) · [Performance](docs/performance.md)

---

`miniz_nrp` is a native Rust port of the compressor and decompressor of Rich Geldreich's
[miniz](https://github.com/richgel999/miniz) v3.1.0, together with `std::io` streaming
adapters and a pure-Rust `.zip` archive reader and writer. Its compressor produces the same
streams as miniz, byte for byte, at every level and with every option, and its decompressor
accepts and rejects exactly the streams miniz does.

## Highlights

- **Bit-identical output.** Every DEFLATE and zlib stream matches miniz's, which matters for
  formats and tools that store or compare miniz's output, such as tinyexr's and stb's.

- **Exact decompression.** Valid zlib, raw DEFLATE, and RFC 1952 gzip streams decompress to
  the same bytes, and damaged, truncated or oversized ones fail for the same reason.

- **Streaming & zero-allocation APIs.** Incremental `Compressor` / `Decompressor`, `std::io`
  `Read` / `Write` encoders and decoders (`miniz_nrp::io`), and buffer-reusing
  `compress_into`, `decompress_into`, and `decompress_slice`.

- **Pure-Rust `.zip` archives (`miniz_nrp::zip`).** In-memory `ZipReader` / `ZipWriter`
  working in `#![no_std]` + `alloc`, plus `ZipStreamReader` / `ZipStreamWriter` over
  `Read + Seek` and `Write` when `std` is enabled, with CRC-32 verification, Zip64 metadata
  parsing, and Zip-Slip path sanitization (`ZipEntry::sanitized_name`).

- **Zero dependencies & `#![no_std]` ready.** No C compiler, no build script, and `#![no_std]`
  + `alloc` support on 32-bit bare-metal (`thumbv7em-none-eabihf`) and `wasm32`.

- **No `unsafe` code.** Enforced across library, tests, examples, and fuzz targets by
  `#![forbid(unsafe_code)]`.

## Installation

```toml
[dependencies]
miniz_nrp = "0.4"
```

### Cargo features

| Feature | Default | Description |
|---|---|---|
| `std` | Yes | Enables `miniz_nrp::io` streaming adapters, `ZipError::Io`, `ZipStreamReader`, and `ZipStreamWriter`. Disable for `#![no_std]` + `alloc`. |
| `zip` | Yes | Enables `miniz_nrp::zip` (`.zip` archive reader and writer). Works with or without `std`. |

## Quick start

```rust
use miniz_nrp::{DecompressError, Level, compress, crc32, decompress};

let data = b"to be or not to be, that is the question; ".repeat(100);

let stream = compress(&data, Level::DEFAULT);
assert_eq!(decompress(&stream, data.len()).unwrap(), data);

// A limit that is too small is reported, not exceeded.
assert_eq!(
    decompress(&stream, data.len() - 1),
    Err(DecompressError::OutputTooLarge)
);

assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
```

### `.zip` archives

```rust
use miniz_nrp::Level;
use miniz_nrp::zip::{ZipReader, ZipWriter};

let mut writer = ZipWriter::new();
writer.add_directory("docs").unwrap();
writer.add_file("docs/readme.txt", b"archived in safe Rust", Level::DEFAULT).unwrap();
let archive = writer.finish().unwrap();

let reader = ZipReader::new(&archive).unwrap();
let entry = reader.entry_by_name("docs/readme.txt").unwrap().1;
assert_eq!(entry.sanitized_name(), Some("docs/readme.txt"));
assert_eq!(reader.extract_by_name("docs/readme.txt", 1024).unwrap(), b"archived in safe Rust");
```

## Scope

Raw DEFLATE (RFC 1951), zlib (RFC 1950), and gzip (RFC 1952) streams in both directions,
preset dictionaries, `std::io` streaming adapters, `.zip` archives (`Stored` and `Deflate`),
and `const fn` Adler-32 and CRC-32 checksums. miniz's C `z_stream` compatibility wrapper and
PNG writer are not included.

For formats that store libdeflate's exact output, such as OpenEXR's DWA compression,
[libdeflate_nrp](https://github.com/nrp-foundry/libdeflate_nrp) is the counterpart.

## Licence

MIT, as miniz is; see [`LICENSE`](LICENSE), which keeps miniz's copyright notices.

Bug reports and contributions are welcome, above all any stream that `miniz_nrp` compresses or
decompresses differently from miniz.
