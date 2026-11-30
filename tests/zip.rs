//! Integration tests for `miniz_nrp::zip` covering multi-file archives, `Stored` and
//! `Deflate` levels, directories, comments, Zip-Slip path sanitization, Zip64 headers,
//! truncated/corrupted inputs, and `Read + Seek` / `Write` streaming.

#![cfg(feature = "zip")]

#[cfg(feature = "std")]
use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom};

use miniz_nrp::zip::{CompressionMethod, ZipEntry, ZipError, ZipFileOptions, ZipReader, ZipWriter};
#[cfg(feature = "std")]
use miniz_nrp::zip::{ZipStreamReader, ZipStreamWriter};
use miniz_nrp::{DecompressError, Level, Strategy, crc32};

fn synthetic_payload(seed: u32, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_add(1);
    (0..len)
        .map(|i| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if i % 32 < 20 {
                b"miniz_nrp zip archive test! "[i % 28]
            } else {
                (state >> 24) as u8
            }
        })
        .collect()
}

#[test]
fn empty_archive_and_comments_round_trip() {
    let archive = ZipWriter::default().finish().unwrap();
    assert_eq!(archive.len(), 22);
    let reader = ZipReader::new(&archive).unwrap();
    assert!(reader.is_empty());
    assert_eq!(reader.len(), 0);
    assert_eq!(reader.comment(), "");
    assert!(reader.entry(0).is_none());
    assert!(matches!(
        reader.extract(0, 64),
        Err(ZipError::EntryNotFound)
    ));
    assert!(matches!(
        reader.extract_by_name("missing.txt", 64),
        Err(ZipError::EntryNotFound)
    ));

    // Archive comment containing a fake EOCD signature (`PK\x05\x06`) must not fool the
    // backwards EOCD scanner.
    let tricky_comment = "prefix PK\x05\x06\x00\x00\x00\x00 fake eocd suffix";
    let mut writer = ZipWriter::with_capacity(256);
    assert!(writer.is_empty());
    writer.set_comment(tricky_comment).unwrap();
    writer
        .add_file("note.txt", b"authentic", Level::DEFAULT)
        .unwrap();
    assert_eq!(writer.len(), 1);
    let bytes = writer.finish().unwrap();

    let reader = ZipReader::new(&bytes).unwrap();
    assert_eq!(reader.comment(), tricky_comment);
    assert_eq!(
        reader.extract_by_name("note.txt", 64).unwrap(),
        b"authentic"
    );

    // Maximum 65,535-byte comment succeeds; 65,536 bytes is rejected.
    let max_comment = "z".repeat(usize::from(u16::MAX));
    let mut w_max = ZipWriter::new();
    w_max.set_comment(&max_comment).unwrap();
    assert!(matches!(
        w_max.set_comment("z".repeat(usize::from(u16::MAX) + 1)),
        Err(ZipError::InvalidArchive)
    ));
    let max_bytes = w_max.finish().unwrap();
    let r_max = ZipReader::new(&max_bytes).unwrap();
    assert_eq!(r_max.comment().len(), usize::from(u16::MAX));
}

#[test]
fn multi_file_stored_deflate_levels_directories_and_options() {
    let text = synthetic_payload(7, 12_000);
    let empty_data: &[u8] = b"";
    let tiny_incompressible = [0xA5u8, 0x5A, 0xC3, 0x3C, 0xF0];

    let mut writer = ZipWriter::new();
    writer.set_comment("archive-comment-🦀").unwrap();
    writer.add_directory("assets").unwrap();
    writer.add_directory("assets/nested/").unwrap();
    writer
        .add_file("assets/stored.bin", &text, Level::NONE)
        .unwrap();
    writer
        .add_file("assets/empty.txt", empty_data, Level::BEST)
        .unwrap();

    for lvl in 1..=10 {
        let name = format!("levels/l{lvl}.dat");
        writer
            .add_file(&name, &text, Level::new(lvl).unwrap())
            .unwrap();
    }

    writer
        .add_file_with_options(
            "assets/auto_stored.bin",
            &tiny_incompressible,
            &ZipFileOptions::new()
                .level(Level::DEFAULT)
                .strategy(Strategy::Default)
                .store_if_incompressible(true)
                .last_modified_dos(0x4A21, 0x5800)
                .external_attr(0o100_644 << 16)
                .comment("auto-fallback"),
        )
        .unwrap();

    writer
        .add_file_with_options(
            "unicodé/données.txt",
            b"UTF-8 entry name and comment",
            &ZipFileOptions::from_level(Level::BEST)
                .strategy(Strategy::Filtered)
                .comment("commentaire UTF-8 ✓"),
        )
        .unwrap();

    let archive = writer.finish().unwrap();
    let reader = ZipReader::new(&archive).unwrap();
    assert_eq!(reader.comment(), "archive-comment-🦀");
    assert_eq!(reader.len(), 16);

    // Directories
    let dir0 = reader.entry(0).unwrap();
    assert_eq!(dir0.name, "assets/");
    assert!(dir0.is_dir());
    assert_eq!(dir0.method, CompressionMethod::Stored);
    assert_eq!(reader.extract(0, 0).unwrap(), b"");

    let dir1 = reader.entry(1).unwrap();
    assert_eq!(dir1.name, "assets/nested/");
    assert!(dir1.is_dir());

    // Stored vs Deflate verification
    let (_, stored_entry) = reader.entry_by_name("assets/stored.bin").unwrap();
    assert_eq!(stored_entry.method, CompressionMethod::Stored);
    assert_eq!(stored_entry.compressed_size, text.len() as u64);
    assert_eq!(stored_entry.crc32, crc32(&text));
    assert_eq!(
        reader
            .extract_by_name("assets/stored.bin", text.len())
            .unwrap(),
        text
    );

    assert_eq!(
        reader.extract_by_name("assets/empty.txt", 0).unwrap(),
        empty_data
    );

    // Reuse output allocation across all 10 compression levels
    let mut reused = Vec::with_capacity(text.len());
    let initial_ptr = reused.as_ptr();
    for lvl in 1..=10 {
        let name = format!("levels/l{lvl}.dat");
        let (idx, entry) = reader.entry_by_name(&name).unwrap();
        assert_eq!(entry.method, CompressionMethod::Deflate);
        assert!(entry.compressed_size < text.len() as u64);
        let n = reader.extract_into(idx, text.len(), &mut reused).unwrap();
        assert_eq!(n, text.len());
        assert_eq!(reused, text);
        assert_eq!(reused.as_ptr(), initial_ptr);
    }

    // Incompressible fallback + custom DOS metadata
    let (_, auto_entry) = reader.entry_by_name("assets/auto_stored.bin").unwrap();
    assert_eq!(auto_entry.method, CompressionMethod::Stored);
    assert_eq!(auto_entry.dos_date, 0x4A21);
    assert_eq!(auto_entry.dos_time, 0x5800);
    assert_eq!(auto_entry.external_attr, 0o100_644 << 16);
    assert_eq!(auto_entry.comment, "auto-fallback");
    assert_eq!(
        reader
            .extract_by_name("assets/auto_stored.bin", 16)
            .unwrap(),
        tiny_incompressible
    );

    // UTF-8 name & comment
    let (_, utf8_entry) = reader.entry_by_name("unicodé/données.txt").unwrap();
    assert_eq!(utf8_entry.comment, "commentaire UTF-8 ✓");
    assert_eq!(
        reader.extract_by_name("unicodé/données.txt", 64).unwrap(),
        b"UTF-8 entry name and comment"
    );
}

#[test]
fn zip_slip_path_sanitization_rejects_traversal_and_host_prefixes() {
    let make = |name: &str| ZipEntry {
        name: String::from(name),
        method: CompressionMethod::Stored,
        crc32: 0,
        compressed_size: 0,
        uncompressed_size: 0,
        dos_time: 0,
        dos_date: 0x0021,
        external_attr: 0,
        comment: String::new(),
    };

    for unsafe_path in [
        "",
        ".",
        "./",
        "./file.txt",
        "..",
        "../etc/passwd",
        "..\\Windows\\System32\\cmd.exe",
        "safe/../../escape.txt",
        "safe\\..\\escape.txt",
        "safe/./file.txt",
        "/etc/shadow",
        "\\Windows\\win.ini",
        "\\\\server\\share\\file.txt",
        "C:\\Windows\\System32",
        "C:/Users/admin",
        "d:autorun.inf",
        "subdir/file.txt:zone.identifier",
        "valid\0hidden.sh",
        "///",
    ] {
        assert_eq!(
            make(unsafe_path).sanitized_name(),
            None,
            "expected Zip-Slip rejection for {unsafe_path:?}"
        );
    }

    for safe_path in [
        "hello.txt",
        "src/zip.rs",
        "docs/nested/guide.md",
        "assets/",
        "release..v2/archive..tar.gz",
        ".gitignore",
        "dir/.hidden",
    ] {
        assert_eq!(
            make(safe_path).sanitized_name(),
            Some(safe_path),
            "expected safe path acceptance for {safe_path:?}"
        );
    }
}

#[test]
fn corruption_truncation_size_limits_and_unsupported_features_are_caught() {
    let payload = b"integrity-checked payload repeated! ".repeat(40);
    let mut writer = ZipWriter::new();
    writer
        .add_file("deflate.txt", &payload, Level::DEFAULT)
        .unwrap();
    writer
        .add_file("stored.txt", b"0123456789abcdef", Level::NONE)
        .unwrap();
    let archive = writer.finish().unwrap();

    // Every strict prefix truncation fails cleanly without panicking.
    for cut in 0..archive.len() {
        let slice = &archive[..cut];
        if let Ok(r) = ZipReader::new(slice) {
            let res0 = r.extract(0, payload.len());
            let res1 = r.extract(1, 16);
            assert!(res0.is_err() || res1.is_err());
        }
    }

    let reader = ZipReader::new(&archive).unwrap();

    // OutputTooLarge when caller limit is smaller than uncompressed size.
    assert!(matches!(
        reader.extract(0, payload.len() - 1),
        Err(ZipError::OutputTooLarge)
    ));
    assert!(matches!(
        reader.extract(1, 15),
        Err(ZipError::OutputTooLarge)
    ));

    // Flip a byte in the Stored payload -> CrcMismatch.
    let stored_lfh_name_end = archive
        .windows(b"stored.txt".len())
        .position(|w| w == b"stored.txt")
        .unwrap()
        + b"stored.txt".len();
    let mut bad_stored = archive.clone();
    bad_stored[stored_lfh_name_end] ^= 0xFF;
    let r_bad_stored = ZipReader::new(&bad_stored).unwrap();
    assert!(matches!(
        r_bad_stored.extract_by_name("stored.txt", 64),
        Err(ZipError::CrcMismatch)
    ));

    // Corrupt expected CRC-32 in Central Directory (and Local Header) of Deflate entry -> CrcMismatch.
    let mut bad_crc = archive.clone();
    let cd_pos = u32::from_le_bytes(
        archive[archive.len() - 6..archive.len() - 2]
            .try_into()
            .unwrap(),
    ) as usize;
    bad_crc[14] ^= 1; // LFH crc32 low bit
    bad_crc[cd_pos + 16] ^= 1; // CDFH crc32 low bit
    let r_bad_crc = ZipReader::new(&bad_crc).unwrap();
    let mut buf = Vec::new();
    assert!(matches!(
        r_bad_crc.extract_into(0, payload.len(), &mut buf),
        Err(ZipError::CrcMismatch)
    ));
    assert_eq!(buf, b"");

    // Corrupt uncompressed_size in LFH + CDFH to be larger and smaller -> SizeMismatch.
    let mut bigger_claim = archive.clone();
    let claimed_big = (payload.len() as u32) + 5;
    bigger_claim[22..26].copy_from_slice(&claimed_big.to_le_bytes());
    bigger_claim[cd_pos + 24..cd_pos + 28].copy_from_slice(&claimed_big.to_le_bytes());
    let r_big = ZipReader::new(&bigger_claim).unwrap();
    assert!(matches!(
        r_big.extract(0, payload.len() + 100),
        Err(ZipError::SizeMismatch)
    ));

    let mut smaller_claim = archive.clone();
    let claimed_small = (payload.len() as u32) - 5;
    smaller_claim[22..26].copy_from_slice(&claimed_small.to_le_bytes());
    smaller_claim[cd_pos + 24..cd_pos + 28].copy_from_slice(&claimed_small.to_le_bytes());
    let r_small = ZipReader::new(&smaller_claim).unwrap();
    assert!(matches!(
        r_small.extract(0, payload.len() + 100),
        Err(ZipError::SizeMismatch)
    ));

    // Corrupt compression method to 12 (BZip2) -> UnsupportedFeature.
    let mut bad_method = archive.clone();
    bad_method[cd_pos + 10..cd_pos + 12].copy_from_slice(&12u16.to_le_bytes());
    assert!(matches!(
        ZipReader::new(&bad_method),
        Err(ZipError::UnsupportedFeature)
    ));

    // Set encryption flag (bit 0) -> UnsupportedFeature.
    let mut encrypted = archive.clone();
    encrypted[cd_pos + 8] |= 0x01;
    assert!(matches!(
        ZipReader::new(&encrypted),
        Err(ZipError::UnsupportedFeature)
    ));

    // Multi-disk EOCD -> UnsupportedFeature.
    let mut multidisk = archive.clone();
    let eocd_pos = multidisk.len() - 22;
    multidisk[eocd_pos + 4] = 1;
    assert!(matches!(
        ZipReader::new(&multidisk),
        Err(ZipError::UnsupportedFeature)
    ));

    // Display & Error::source coverage
    let err_dec = ZipError::from(DecompressError::Invalid);
    assert_ne!(err_dec.to_string(), "");
    assert!(core::error::Error::source(&err_dec).is_some());
    assert!(core::error::Error::source(&ZipError::InvalidArchive).is_none());
}

#[test]
fn zip64_central_directory_and_eocd_are_parsed() {
    // Construct a standards-compliant Zip64 single-entry archive using 0xFFFFFFFF sentinels,
    // a 0x0001 Zip64 extra field in the Central Directory, a Zip64 EOCD record (0x06064b50),
    // and a Zip64 EOCD Locator (0x07064b50).
    let name = b"zip64.txt";
    let body = b"Zip64 64-bit metadata parsing works!";
    let body_crc = crc32(body);

    let mut archive = Vec::new();
    // Local File Header (with 0xFFFFFFFF sizes pointing to Zip64 metadata in CD)
    archive.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
    archive.extend_from_slice(&45u16.to_le_bytes()); // version needed 4.5
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // Stored
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0x0021u16.to_le_bytes());
    archive.extend_from_slice(&body_crc.to_le_bytes());
    archive.extend_from_slice(&u32::MAX.to_le_bytes());
    archive.extend_from_slice(&u32::MAX.to_le_bytes());
    archive.extend_from_slice(&(name.len() as u16).to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(name);
    archive.extend_from_slice(body);

    let cd_offset = archive.len() as u64;
    // Zip64 Extra Block: tag 0x0001, size 24 (uncompressed u64 + compressed u64 + offset u64)
    let mut z64_extra = Vec::new();
    z64_extra.extend_from_slice(&0x0001u16.to_le_bytes());
    z64_extra.extend_from_slice(&24u16.to_le_bytes());
    z64_extra.extend_from_slice(&(body.len() as u64).to_le_bytes());
    z64_extra.extend_from_slice(&(body.len() as u64).to_le_bytes());
    z64_extra.extend_from_slice(&0u64.to_le_bytes());

    archive.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
    archive.extend_from_slice(&45u16.to_le_bytes());
    archive.extend_from_slice(&45u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0x0021u16.to_le_bytes());
    archive.extend_from_slice(&body_crc.to_le_bytes());
    archive.extend_from_slice(&u32::MAX.to_le_bytes());
    archive.extend_from_slice(&u32::MAX.to_le_bytes());
    archive.extend_from_slice(&(name.len() as u16).to_le_bytes());
    archive.extend_from_slice(&(z64_extra.len() as u16).to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u32.to_le_bytes());
    archive.extend_from_slice(&u32::MAX.to_le_bytes());
    archive.extend_from_slice(name);
    archive.extend_from_slice(&z64_extra);
    let cd_size = archive.len() as u64 - cd_offset;

    let z64_eocd_offset = archive.len() as u64;
    archive.extend_from_slice(&0x0606_4B50u32.to_le_bytes());
    archive.extend_from_slice(&44u64.to_le_bytes()); // remaining record size
    archive.extend_from_slice(&45u16.to_le_bytes());
    archive.extend_from_slice(&45u16.to_le_bytes());
    archive.extend_from_slice(&0u32.to_le_bytes()); // disk 0
    archive.extend_from_slice(&0u32.to_le_bytes()); // cd disk 0
    archive.extend_from_slice(&1u64.to_le_bytes()); // entries on disk
    archive.extend_from_slice(&1u64.to_le_bytes()); // total entries
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());

    // Zip64 EOCD Locator (20 bytes)
    archive.extend_from_slice(&0x0706_4B50u32.to_le_bytes());
    archive.extend_from_slice(&0u32.to_le_bytes());
    archive.extend_from_slice(&z64_eocd_offset.to_le_bytes());
    archive.extend_from_slice(&1u32.to_le_bytes());

    // Standard EOCD with 0xFFFF / 0xFFFFFFFF sentinels
    archive.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&u16::MAX.to_le_bytes());
    archive.extend_from_slice(&u16::MAX.to_le_bytes());
    archive.extend_from_slice(&u32::MAX.to_le_bytes());
    archive.extend_from_slice(&u32::MAX.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());

    let reader = ZipReader::new(&archive).unwrap();
    assert_eq!(reader.len(), 1);
    assert_eq!(reader.extract_by_name("zip64.txt", 128).unwrap(), body);

    #[cfg(feature = "std")]
    {
        let mut sreader = ZipStreamReader::new(Cursor::new(&archive)).unwrap();
        assert_eq!(sreader.extract_by_name("zip64.txt", 128).unwrap(), body);
    }
}

#[cfg(feature = "std")]
struct TinyInterruptedReader<'a> {
    inner: Cursor<&'a [u8]>,
    step: usize,
}

#[cfg(feature = "std")]
impl Read for TinyInterruptedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.step = self.step.wrapping_add(1);
        if self.step.is_multiple_of(3) {
            return Err(io::Error::new(ErrorKind::Interrupted, "simulated signal"));
        }
        let cap = buf.len().min(7);
        self.inner.read(&mut buf[..cap])
    }
}

#[cfg(feature = "std")]
impl Seek for TinyInterruptedReader<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[cfg(feature = "std")]
#[test]
fn stream_reader_and_writer_match_slice_and_work_on_files_and_tiny_reads() {
    let data_a = synthetic_payload(101, 45_000);
    let data_b = synthetic_payload(202, 9_000);

    let mut mem_writer = ZipWriter::new();
    let mut stream_writer = ZipStreamWriter::new(Vec::new());
    mem_writer.set_comment("streamed-archive").unwrap();
    stream_writer.set_comment("streamed-archive").unwrap();
    mem_writer.add_directory("pkg").unwrap();
    stream_writer.add_directory("pkg").unwrap();
    mem_writer
        .add_file("pkg/alpha.bin", &data_a, Level::DEFAULT)
        .unwrap();
    stream_writer
        .add_file("pkg/alpha.bin", &data_a, Level::DEFAULT)
        .unwrap();
    mem_writer
        .add_file("pkg/beta.bin", &data_b, Level::NONE)
        .unwrap();
    stream_writer
        .add_file("pkg/beta.bin", &data_b, Level::NONE)
        .unwrap();

    assert_eq!(stream_writer.len(), 3);
    assert!(!stream_writer.is_empty());
    let mem_bytes = mem_writer.finish().unwrap();
    let streamed_bytes = stream_writer.finish().unwrap();
    assert_eq!(mem_bytes, streamed_bytes);

    // Stress ZipStreamReader with 7-byte reads + ErrorKind::Interrupted retries.
    let tricky = TinyInterruptedReader {
        inner: Cursor::new(&streamed_bytes),
        step: 0,
    };
    let mut sreader = ZipStreamReader::new(tricky).unwrap();
    assert_eq!(sreader.len(), 3);
    assert_eq!(sreader.comment(), "streamed-archive");
    assert_eq!(
        sreader
            .extract_by_name("pkg/alpha.bin", data_a.len())
            .unwrap(),
        data_a
    );
    assert_eq!(
        sreader
            .extract_by_name("pkg/beta.bin", data_b.len())
            .unwrap(),
        data_b
    );
    let _inner = sreader.into_inner();

    // File-path roundtrip (`ZipStreamWriter::create` + `ZipStreamReader::open`).
    let path = std::env::temp_dir().join(format!("miniz_nrp_test_{}.zip", std::process::id()));
    {
        let mut fw = ZipStreamWriter::create(&path).unwrap();
        fw.add_file("hello.txt", b"file-backed zip", Level::BEST)
            .unwrap();
        let _file = fw.finish().unwrap();
    }
    let mut fr = ZipStreamReader::open(&path).unwrap();
    assert_eq!(
        fr.extract_by_name("hello.txt", 64).unwrap(),
        b"file-backed zip"
    );
    drop(fr);
    let _ = std::fs::remove_file(&path);
}
