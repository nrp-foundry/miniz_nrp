#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;
use miniz_nrp::{
    Compressor, Decompressor, Flush, Format, Level, Options, Strategy, compress_with,
    compress_with_dict, decompress_slice, decompress_with, decompress_with_dict,
};

fuzz_target!(|data: &[u8]| {
    const MAX_OUT: usize = 64 * 1024;

    // 1. Untrusted byte decoding across all three container formats.
    for format in [Format::Raw, Format::Zlib, Format::Gzip] {
        if let Ok(res) = decompress_with(data, format, MAX_OUT) {
            assert!(res.data.len() <= MAX_OUT);
            assert_eq!(res.data.len(), res.bytes_written);
            assert!(res.bytes_read <= data.len());
        }

        let mut fixed = [0u8; 256];
        if let Ok(res) = decompress_slice(data, format, &mut fixed) {
            assert!(res.bytes_written <= fixed.len());
            assert!(res.bytes_read <= data.len());
        }

        let mut dec = Decompressor::new(format);
        let mut out_total = 0usize;
        let mut pos = 0usize;
        let mut chunk_out = [0u8; 128];
        while !dec.is_finished() && out_total < MAX_OUT {
            let step_in = (data.len() - pos).min(19);
            let eof = pos + step_in == data.len();
            match dec.decompress(&data[pos..pos + step_in], &mut chunk_out, eof) {
                Ok(step) => {
                    pos += step.bytes_read;
                    out_total += step.bytes_written;
                    if step.bytes_read == 0 && step.bytes_written == 0 && eof {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }

    // 2. Compression + decompression roundtrip invariant.
    if data.len() >= 3 {
        let level = Level::new(data[0] % 11).unwrap_or(Level::DEFAULT);
        let format = match data[1] % 3 {
            0 => Format::Zlib,
            1 => Format::Raw,
            _ => Format::Gzip,
        };
        let strategy = match data[2] % 5 {
            0 => Strategy::Default,
            1 => Strategy::Filtered,
            2 => Strategy::HuffmanOnly,
            3 => Strategy::Rle,
            _ => Strategy::Fixed,
        };
        let payload = &data[3..data.len().min(3 + 8192)];
        let options = Options::from_level(level, format, strategy);

        let compressed = compress_with(payload, &options);
        let roundtrip = decompress_with(&compressed, format, payload.len()).unwrap();
        assert_eq!(roundtrip.data, payload);

        if payload.len() >= 16 {
            let (dict, body) = payload.split_at(payload.len() / 4);
            let packed = compress_with_dict(body, &options, dict);
            let unpacked = decompress_with_dict(&packed, format, body.len(), dict).unwrap();
            assert_eq!(unpacked.data, body);

            let mut inc = Compressor::new(&options);
            let mid = body.len() / 2;
            inc.compress(&body[..mid], Flush::Sync).unwrap();
            inc.compress(&body[mid..], Flush::Finish).unwrap();
            let inc_out = inc.take_output();
            assert_eq!(
                decompress_with(&inc_out, format, body.len()).unwrap().data,
                body
            );
        }
    }
});
