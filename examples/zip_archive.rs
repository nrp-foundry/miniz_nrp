//! End-to-end demonstration of `miniz_nrp::zip`: building, inspecting, sanitizing, and
//! extracting `.zip` archives both in memory and over `std::io` streams.
//!
//! ```sh
//! cargo run --example zip_archive
//! ```

use std::io::Cursor;

use miniz_nrp::Level;
use miniz_nrp::zip::{
    CompressionMethod, ZipFileOptions, ZipReader, ZipStreamReader, ZipStreamWriter, ZipWriter,
};

fn main() {
    let readme = b"# Project Bundle\nCompressed with pure, safe Rust in miniz_nrp.\n".repeat(12);
    let config = b"{\n  \"mode\": \"production\",\n  \"workers\": 4\n}\n";
    let incompressible = [0x9Du8, 0x31, 0xF4, 0x7A, 0x18, 0xC2, 0x6E, 0x05];

    // 1. Build an in-memory .zip archive (`#![no_std]` + `alloc` compatible).
    let mut writer = ZipWriter::new();
    writer.set_comment("Created by miniz_nrp").unwrap();
    writer.add_directory("bundle").unwrap();
    writer
        .add_file("bundle/README.md", &readme, Level::BEST)
        .unwrap();
    writer
        .add_file("bundle/config.json", config, Level::NONE)
        .unwrap();
    writer
        .add_file_with_options(
            "bundle/seed.bin",
            &incompressible,
            &ZipFileOptions::from_level(Level::DEFAULT)
                .store_if_incompressible(true)
                .comment("raw seed bytes"),
        )
        .unwrap();
    let archive = writer.finish().unwrap();

    println!(
        "Built archive ({} bytes), comment: {:?}",
        archive.len(),
        ZipReader::new(&archive).unwrap().comment()
    );

    // 2. Inspect and extract entries with ZipReader, reusing a single output buffer.
    let reader = ZipReader::new(&archive).unwrap();
    let mut scratch = Vec::new();
    for (idx, entry) in reader.entries().iter().enumerate() {
        let Some(safe_path) = entry.sanitized_name() else {
            println!("Skipping unsafe archive path: {:?}", entry.name);
            continue;
        };
        if entry.is_dir() {
            println!("[{idx}] dir  {safe_path}");
            continue;
        }
        let written = reader.extract_into(idx, 1024 * 1024, &mut scratch).unwrap();
        println!(
            "[{idx}] file {safe_path:20} {:?} {:4} -> {:4} bytes (crc32={:#010x})",
            entry.method, entry.uncompressed_size, entry.compressed_size, entry.crc32,
        );
        assert_eq!(written, scratch.len());
    }
    assert_eq!(
        reader.extract_by_name("bundle/README.md", 65_536).unwrap(),
        readme
    );
    assert_eq!(
        reader.entry_by_name("bundle/seed.bin").unwrap().1.method,
        CompressionMethod::Stored
    );

    // 3. Stream a .zip archive over `std::io::Write` and `std::io::{Read, Seek}`.
    let mut stream_writer = ZipStreamWriter::new(Cursor::new(Vec::new()));
    stream_writer
        .add_file(
            "logs/app.log",
            b"INFO startup complete\n".repeat(32).as_slice(),
            Level::FASTEST,
        )
        .unwrap();
    let cursor = stream_writer.finish().unwrap();

    let mut stream_reader = ZipStreamReader::new(Cursor::new(cursor.into_inner())).unwrap();
    let log = stream_reader
        .extract_by_name("logs/app.log", 65_536)
        .unwrap();
    println!("Stream-extracted logs/app.log ({} bytes)", log.len());
}
