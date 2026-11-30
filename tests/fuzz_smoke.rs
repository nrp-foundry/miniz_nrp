//! Deterministic in-tree fuzz-smoke tests feeding 1,000+ adversarial, truncated,
//! bit-flipped, forged-header, and randomized roundtrip inputs across the DEFLATE/zlib/gzip
//! codecs and `.zip` archive reader/writer on stable Rust.

#[cfg(all(feature = "std", feature = "zip"))]
use std::io::Cursor;

#[cfg(all(feature = "std", feature = "zip"))]
use miniz_nrp::zip::ZipStreamReader;
#[cfg(feature = "zip")]
use miniz_nrp::zip::{ZipFileOptions, ZipReader, ZipWriter};
use miniz_nrp::{
    Compressor, Decompressor, Flush, Format, Level, Options, Strategy, compress_with,
    compress_with_dict, decompress_slice, decompress_with, decompress_with_dict,
};

struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Rng(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn fill_bytes(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(8) {
            let word = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

#[test]
fn deterministic_codec_fuzz_smoke_750_cases() {
    let mut rng = Rng::new(0xDEC0_DE55_2026_0001);
    let seed_payload: Vec<u8> = (0..2048u32)
        .map(|i| b"fuzz-smoke repeatable pattern! "[(i as usize) % 31] ^ (i / 128) as u8)
        .collect();

    let corpora: [Vec<u8>; 3] = [
        compress_with(
            &seed_payload,
            &Options::from_level(Level::DEFAULT, Format::Raw, Strategy::Default),
        ),
        compress_with(
            &seed_payload,
            &Options::from_level(Level::FASTEST, Format::Zlib, Strategy::Filtered),
        ),
        compress_with(
            &seed_payload,
            &Options::from_level(Level::BEST, Format::Gzip, Strategy::Default),
        ),
    ];

    // 600 adversarial / truncated / bit-flipped / random inputs
    for case in 0..600usize {
        let input: Vec<u8> = match case % 4 {
            0 => {
                // Pure random noise
                let len = rng.next_usize(256);
                let mut v = vec![0u8; len];
                rng.fill_bytes(&mut v);
                v
            }
            1 => {
                // Truncated valid stream
                let base = &corpora[case % 3];
                let cut = rng.next_usize(base.len() + 1);
                base[..cut].to_vec()
            }
            2 => {
                // Bit-flipped valid stream
                let mut v = corpora[case % 3].clone();
                let flips = 1 + rng.next_usize(6);
                for _ in 0..flips {
                    let idx = rng.next_usize(v.len());
                    let bit = 1u8 << rng.next_usize(8);
                    v[idx] ^= bit;
                }
                v
            }
            _ => {
                // Crafted header + random tail (gzip flags / zlib FDICT / dynamic block)
                let mut v = match case % 3 {
                    0 => vec![
                        0x1F,
                        0x8B,
                        8,
                        (rng.next_u64() & 0x3F) as u8,
                        0,
                        0,
                        0,
                        0,
                        0,
                        255,
                    ],
                    1 => vec![0x78, 0xBB],
                    _ => vec![0x05, 0xC0, 0x81, 0x00],
                };
                let extra = rng.next_usize(96);
                let start = v.len();
                v.resize(start + extra, 0);
                rng.fill_bytes(&mut v[start..]);
                v
            }
        };

        let limit = rng.next_usize(4096);
        for format in [Format::Raw, Format::Zlib, Format::Gzip] {
            if let Ok(res) = decompress_with(&input, format, limit) {
                assert!(res.data.len() <= limit);
                assert_eq!(res.bytes_written, res.data.len());
                assert!(res.bytes_read <= input.len());
            }

            let mut fixed = [0u8; 128];
            if let Ok(res) = decompress_slice(&input, format, &mut fixed) {
                assert!(res.bytes_written <= fixed.len());
            }

            let mut dec = Decompressor::new(format);
            let mut pos = 0usize;
            let mut written = 0usize;
            let mut scratch = [0u8; 64];
            let step_size = 1 + rng.next_usize(23);
            while !dec.is_finished() && written < 4096 {
                let take = (input.len() - pos).min(step_size);
                let eof = pos + take == input.len();
                match dec.decompress(&input[pos..pos + take], &mut scratch, eof) {
                    Ok(step) => {
                        pos += step.bytes_read;
                        written += step.bytes_written;
                        if step.bytes_read == 0 && step.bytes_written == 0 && eof {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

#[test]
fn deterministic_codec_roundtrip_fuzz_smoke_150_cases() {
    let mut rng = Rng::new(0xDEC0_DE55_2026_0099);
    // 150 randomized roundtrip cases across levels, formats, strategies, flushes & dictionaries
    for _ in 0..150usize {
        let len = rng.next_usize(3000);
        let mut payload = vec![0u8; len];
        for (i, slot) in payload.iter_mut().enumerate() {
            *slot = if i % 7 < 4 {
                (i % 29) as u8
            } else {
                rng.next_u64() as u8
            };
        }
        let level = Level::new((rng.next_u64() % 11) as u8).unwrap();
        let format = [Format::Zlib, Format::Raw, Format::Gzip][rng.next_usize(3)];
        let strategy = [
            Strategy::Default,
            Strategy::Filtered,
            Strategy::HuffmanOnly,
            Strategy::Rle,
            Strategy::Fixed,
        ][rng.next_usize(5)];
        let opts = Options::from_level(level, format, strategy);

        let stream = compress_with(&payload, &opts);
        assert_eq!(
            decompress_with(&stream, format, payload.len())
                .unwrap()
                .data,
            payload
        );

        let dict_len = rng.next_usize(512);
        let mut dict = vec![0u8; dict_len];
        rng.fill_bytes(&mut dict);
        let dstream = compress_with_dict(&payload, &opts, &dict);
        assert_eq!(
            decompress_with_dict(&dstream, format, payload.len(), &dict)
                .unwrap()
                .data,
            payload
        );

        let mut comp = Compressor::new(&opts);
        let split = rng.next_usize(payload.len() + 1);
        let flush = [Flush::None, Flush::Sync, Flush::Full][rng.next_usize(3)];
        comp.compress(&payload[..split], flush).unwrap();
        comp.compress(&payload[split..], Flush::Finish).unwrap();
        assert_eq!(
            decompress_with(&comp.take_output(), format, payload.len())
                .unwrap()
                .data,
            payload
        );
    }
}

#[cfg(feature = "zip")]
#[test]
fn deterministic_zip_fuzz_smoke_600_cases() {
    let mut rng = Rng::new(0x5A49_5000_2026_0002);

    let mut seed_writer = ZipWriter::new();
    seed_writer.set_comment("seed-comment").unwrap();
    seed_writer.add_directory("dir").unwrap();
    seed_writer
        .add_file(
            "dir/deflate.txt",
            &b"hello zip fuzz! ".repeat(64),
            Level::DEFAULT,
        )
        .unwrap();
    seed_writer
        .add_file("dir/stored.bin", b"raw-stored-bytes-123456", Level::NONE)
        .unwrap();
    let valid_zip = seed_writer.finish().unwrap();

    // 500 adversarial / mutated / truncated / forged EOCD+CD inputs
    for case in 0..500usize {
        let candidate: Vec<u8> = match case % 4 {
            0 => {
                // Mutated valid .zip archive
                let mut v = valid_zip.clone();
                let edits = 1 + rng.next_usize(5);
                for _ in 0..edits {
                    let at = rng.next_usize(v.len());
                    v[at] ^= 1u8 << rng.next_usize(8);
                }
                v
            }
            1 => {
                // Truncated valid .zip archive
                let cut = rng.next_usize(valid_zip.len() + 1);
                valid_zip[..cut].to_vec()
            }
            2 => {
                // Forged EOCD claiming huge entry counts / offsets on tiny buffer
                let mut v = vec![0u8; 22 + rng.next_usize(96)];
                rng.fill_bytes(&mut v);
                let eocd = v.len() - 22;
                v[eocd..eocd + 4].copy_from_slice(&0x0605_4B50u32.to_le_bytes());
                v[eocd + 4..eocd + 8].fill(0);
                v[eocd + 20..eocd + 22].fill(0);
                v
            }
            _ => {
                // Pure random bytes
                let mut v = vec![0u8; rng.next_usize(180)];
                rng.fill_bytes(&mut v);
                v
            }
        };

        let slice_res = ZipReader::new(&candidate);
        #[cfg(feature = "std")]
        {
            let stream_res = ZipStreamReader::new(Cursor::new(&candidate));
            assert_eq!(slice_res.is_ok(), stream_res.is_ok());
            if let (Ok(r), Ok(mut sr)) = (&slice_res, stream_res) {
                for idx in 0..r.len() {
                    let a = r.extract(idx, 8192);
                    let b = sr.extract(idx, 8192);
                    assert_eq!(a.is_ok(), b.is_ok());
                    if let (Ok(ba), Ok(bb)) = (a, b) {
                        assert_eq!(ba, bb);
                    }
                }
            }
        }
        if let Ok(r) = slice_res {
            for idx in 0..r.len() {
                if let Some(safe) = r.entries()[idx].sanitized_name() {
                    assert_ne!(safe, "");
                    assert!(!safe.contains('\0'));
                    assert!(!safe.contains(':'));
                    assert!(!safe.starts_with('/'));
                    assert!(!safe.starts_with('\\'));
                }
                if let Ok(bytes) = r.extract(idx, 4096) {
                    assert!(bytes.len() <= 4096);
                }
            }
        }
    }
}

#[cfg(feature = "zip")]
#[test]
fn deterministic_zip_roundtrip_fuzz_smoke_100_cases() {
    let mut rng = Rng::new(0x5A49_5000_2026_0099);
    // 100 randomized multi-entry .zip roundtrip archives
    for round in 0..100usize {
        let mut writer = ZipWriter::new();
        let file_count = 1 + rng.next_usize(6);
        let mut expected = Vec::with_capacity(file_count);

        for f in 0..file_count {
            let len = rng.next_usize(1500);
            let mut body = vec![0u8; len];
            for (i, b) in body.iter_mut().enumerate() {
                *b = if (i + round) % 5 < 3 {
                    b'a' + (i % 26) as u8
                } else {
                    rng.next_u64() as u8
                };
            }
            let name = format!("batch_{round}/entry_{f}.bin");
            let level = Level::new((rng.next_u64() % 11) as u8).unwrap();
            let opts = ZipFileOptions::from_level(level)
                .store_if_incompressible((f & 1) == 1)
                .comment(format!("c-{f}"));
            writer.add_file_with_options(&name, &body, &opts).unwrap();
            expected.push((name, body));
        }

        let archive = writer.finish().unwrap();
        let reader = ZipReader::new(&archive).unwrap();
        assert_eq!(reader.len(), expected.len());
        for (name, body) in &expected {
            assert_eq!(&reader.extract_by_name(name, body.len()).unwrap(), body);
        }
    }
}
