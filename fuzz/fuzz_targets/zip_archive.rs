#![no_main]
#![forbid(unsafe_code)]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use miniz_nrp::Level;
use miniz_nrp::zip::{ZipFileOptions, ZipReader, ZipStreamReader, ZipWriter};

fuzz_target!(|data: &[u8]| {
    const MAX_OUT: usize = 64 * 1024;

    // 1. Untrusted .zip archive parsing and bounded extraction.
    let slice_res = ZipReader::new(data);
    let stream_res = ZipStreamReader::new(Cursor::new(data));
    assert_eq!(slice_res.is_ok(), stream_res.is_ok());

    if let (Ok(reader), Ok(mut stream_reader)) = (slice_res, stream_res) {
        assert_eq!(reader.len(), stream_reader.len());
        assert_eq!(reader.comment(), stream_reader.comment());
        for i in 0..reader.len().min(32) {
            let entry = &reader.entries()[i];
            if let Some(safe) = entry.sanitized_name() {
                assert_ne!(safe, "");
                assert!(!safe.contains('\0'));
                assert!(!safe.contains(':'));
                assert!(!safe.starts_with('/'));
                assert!(!safe.starts_with('\\'));
                assert!(!safe.split(['/', '\\']).any(|seg| seg == "." || seg == ".."));
            }
            let a = reader.extract(i, MAX_OUT);
            let b = stream_reader.extract(i, MAX_OUT);
            assert_eq!(a.is_ok(), b.is_ok());
            if let (Ok(bytes_a), Ok(bytes_b)) = (a, b) {
                assert_eq!(bytes_a, bytes_b);
                assert!(bytes_a.len() <= MAX_OUT);
            }
        }
    }

    // 2. Multi-entry .zip roundtrip invariant.
    if data.len() >= 2 {
        let level_a = Level::new(data[0] % 11).unwrap_or(Level::DEFAULT);
        let store_incomp = (data[1] & 1) != 0;
        let payload = &data[2..data.len().min(2 + 4096)];
        let mid = payload.len() / 2;

        let mut writer = ZipWriter::new();
        writer.add_directory("dir").unwrap();
        writer
            .add_file("dir/a.bin", &payload[..mid], level_a)
            .unwrap();
        writer
            .add_file_with_options(
                "dir/b.bin",
                &payload[mid..],
                &ZipFileOptions::from_level(Level::FASTEST)
                    .store_if_incompressible(store_incomp)
                    .comment("entry-b"),
            )
            .unwrap();
        let archive = writer.finish().unwrap();

        let reader = ZipReader::new(&archive).unwrap();
        assert_eq!(reader.len(), 3);
        assert_eq!(
            reader.extract_by_name("dir/a.bin", mid).unwrap(),
            &payload[..mid]
        );
        assert_eq!(
            reader
                .extract_by_name("dir/b.bin", payload.len() - mid)
                .unwrap(),
            &payload[mid..]
        );
    }
});
