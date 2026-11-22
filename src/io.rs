//! Streaming [`std::io::Read`] and [`std::io::Write`] adapters for zlib, raw DEFLATE, and
//! gzip streams, backed by [`Compressor`] and [`Decompressor`].
//!
//! ```
//! use std::io::{Read, Write};
//! use miniz_nrp::Level;
//! use miniz_nrp::io::{GzipDecoder, GzipEncoder};
//!
//! let mut encoder = GzipEncoder::new(Vec::new(), Level::DEFAULT);
//! encoder.write_all(b"streaming gzip in safe Rust").unwrap();
//! let compressed = encoder.finish().unwrap();
//!
//! let mut decoded = Vec::new();
//! GzipDecoder::new(&compressed[..]).read_to_end(&mut decoded).unwrap();
//! assert_eq!(decoded, b"streaming gzip in safe Rust");
//! ```

use std::io::{self, ErrorKind, Read, Write};

use crate::{Compressor, DecompressError, Decompressor, Flush, Format, Level, Options, Strategy};

const IO_BUF_SIZE: usize = 8 * 1024;
const WRITE_CHUNK_SIZE: usize = 64 * 1024;

#[derive(Debug)]
struct EncoderCore<W: Write> {
    inner: Option<W>,
    compressor: Compressor,
    out_pos: usize,
}

impl<W: Write> EncoderCore<W> {
    fn new(writer: W, level: Level, format: Format) -> Self {
        let options = Options::from_level(level, format, Strategy::Default);
        EncoderCore {
            inner: Some(writer),
            compressor: Compressor::new(&options),
            out_pos: 0,
        }
    }

    fn with_options(writer: W, options: &Options, format: Format) -> Self {
        let mut opts = *options;
        opts.format = format;
        EncoderCore {
            inner: Some(writer),
            compressor: Compressor::new(&opts),
            out_pos: 0,
        }
    }

    fn with_dict(writer: W, options: &Options, format: Format, dict: &[u8]) -> Self {
        let mut opts = *options;
        opts.format = format;
        EncoderCore {
            inner: Some(writer),
            compressor: Compressor::new_with_dict(&opts, dict),
            out_pos: 0,
        }
    }

    fn get_ref(&self) -> &W {
        self.inner.as_ref().expect("writer present")
    }

    fn get_mut(&mut self) -> &mut W {
        self.inner.as_mut().expect("writer present")
    }

    fn drain_output(&mut self) -> io::Result<()> {
        let writer = self.inner.as_mut().expect("writer present");
        let out = self.compressor.output();
        while self.out_pos < out.len() {
            match writer.write(&out[self.out_pos..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "failed to write compressed bytes",
                    ));
                }
                Ok(n) => self.out_pos += n,
                Err(ref e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        self.compressor.clear_output();
        self.out_pos = 0;
        Ok(())
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.drain_output()?;
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk = &buf[..buf.len().min(WRITE_CHUNK_SIZE)];
        self.compressor.compress_unfinished(chunk, Flush::None);
        self.drain_output()?;
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.drain_output()?;
        if !self.compressor.is_finished() {
            self.compressor.compress_unfinished(&[], Flush::Sync);
            self.drain_output()?;
        }
        self.inner.as_mut().expect("writer present").flush()
    }

    fn finish_in_place(&mut self) -> io::Result<()> {
        self.drain_output()?;
        if !self.compressor.is_finished() {
            self.compressor.compress_unfinished(&[], Flush::Finish);
            self.drain_output()?;
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<W> {
        self.finish_in_place()?;
        Ok(self.inner.take().expect("writer present"))
    }
}

impl<W: Write> Drop for EncoderCore<W> {
    fn drop(&mut self) {
        if self.inner.is_some() {
            let _ = self.finish_in_place();
        }
    }
}

#[derive(Debug)]
struct DecoderCore<R> {
    inner: R,
    decompressor: Decompressor,
    buf: Box<[u8; IO_BUF_SIZE]>,
    pos: usize,
    cap: usize,
    eof: bool,
    multi_member: bool,
}

impl<R> DecoderCore<R> {
    fn new(reader: R, format: Format, multi_member: bool) -> Self {
        DecoderCore {
            inner: reader,
            decompressor: Decompressor::new(format),
            buf: Box::new([0; IO_BUF_SIZE]),
            pos: 0,
            cap: 0,
            eof: false,
            multi_member,
        }
    }

    fn new_with_dict(reader: R, format: Format, dict: &[u8]) -> Self {
        DecoderCore {
            inner: reader,
            decompressor: Decompressor::new_with_dict(format, dict),
            buf: Box::new([0; IO_BUF_SIZE]),
            pos: 0,
            cap: 0,
            eof: false,
            multi_member: false,
        }
    }

    fn get_ref(&self) -> &R {
        &self.inner
    }

    fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    fn into_inner(self) -> R {
        self.inner
    }
}

fn to_io_error(err: DecompressError) -> io::Error {
    let kind = match err {
        DecompressError::Truncated => ErrorKind::UnexpectedEof,
        DecompressError::Invalid
        | DecompressError::ChecksumMismatch
        | DecompressError::OutputTooLarge => ErrorKind::InvalidData,
    };
    io::Error::new(kind, err)
}

impl<R: Read> DecoderCore<R> {
    fn refill(&mut self) -> io::Result<()> {
        loop {
            match self.inner.read(&mut self.buf[..]) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(());
                }
                Ok(n) => {
                    self.pos = 0;
                    self.cap = n;
                    return Ok(());
                }
                Err(ref e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.decompressor.is_finished() {
                if !self.multi_member {
                    return Ok(0);
                }
                if self.pos == self.cap && !self.eof {
                    self.refill()?;
                }
                if self.pos == self.cap {
                    return Ok(0);
                }
                self.decompressor.reset(Format::Gzip);
            }
            if self.pos == self.cap && !self.eof {
                self.refill()?;
            }
            let step = self
                .decompressor
                .decompress(&self.buf[self.pos..self.cap], out, self.eof)
                .map_err(to_io_error)?;
            self.pos += step.bytes_read;
            if step.bytes_written > 0 {
                return Ok(step.bytes_written);
            }
        }
    }
}

macro_rules! define_encoder {
    ($(#[$doc:meta])* $name:ident, $format:expr) => {
        $(#[$doc])*
        #[derive(Debug)]
        pub struct $name<W: Write> {
            core: EncoderCore<W>,
        }

        impl<W: Write> $name<W> {
            /// Wraps `writer` and compresses data written to it at `level`.
            #[must_use]
            pub fn new(writer: W, level: Level) -> Self {
                $name {
                    core: EncoderCore::new(writer, level, $format),
                }
            }

            /// Wraps `writer` and compresses with `options` (using this encoder's container
            /// format).
            #[must_use]
            pub fn with_options(writer: W, options: &Options) -> Self {
                $name {
                    core: EncoderCore::with_options(writer, options, $format),
                }
            }

            /// Wraps `writer` and compresses with `options` primed with the preset dictionary
            /// `dict`.
            #[must_use]
            pub fn with_dict(writer: W, options: &Options, dict: &[u8]) -> Self {
                $name {
                    core: EncoderCore::with_dict(writer, options, $format, dict),
                }
            }

            /// Shared reference to the underlying writer.
            #[must_use]
            pub fn get_ref(&self) -> &W {
                self.core.get_ref()
            }

            /// Mutable reference to the underlying writer.
            pub fn get_mut(&mut self) -> &mut W {
                self.core.get_mut()
            }

            /// Finishes the compressed stream, writes all remaining bytes, and returns the
            /// underlying writer.
            ///
            /// # Errors
            ///
            /// Any [`io::Error`] returned while writing the final block and trailer.
            pub fn finish(self) -> io::Result<W> {
                self.core.finish()
            }
        }

        impl<W: Write> Write for $name<W> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.core.write(buf)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.core.flush()
            }
        }
    };
}

macro_rules! define_decoder {
    ($(#[$doc:meta])* $name:ident, $format:expr, $multi:expr) => {
        $(#[$doc])*
        #[derive(Debug)]
        pub struct $name<R> {
            core: DecoderCore<R>,
        }

        impl<R> $name<R> {
            /// Wraps `reader` to decompress bytes read from it.
            #[must_use]
            pub fn new(reader: R) -> Self {
                $name {
                    core: DecoderCore::new(reader, $format, $multi),
                }
            }

            /// Wraps `reader` to decompress a stream compressed with the preset dictionary
            /// `dict`.
            #[must_use]
            pub fn new_with_dict(reader: R, dict: &[u8]) -> Self {
                $name {
                    core: DecoderCore::new_with_dict(reader, $format, dict),
                }
            }

            /// Shared reference to the underlying reader.
            #[must_use]
            pub fn get_ref(&self) -> &R {
                self.core.get_ref()
            }

            /// Mutable reference to the underlying reader.
            pub fn get_mut(&mut self) -> &mut R {
                self.core.get_mut()
            }

            /// Unwraps this decoder, returning the underlying reader.
            #[must_use]
            pub fn into_inner(self) -> R {
                self.core.into_inner()
            }
        }

        impl<R: Read> Read for $name<R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.core.read(buf)
            }
        }
    };
}

define_encoder!(
    /// A [`Write`] adapter that compresses data to a zlib stream ([`Format::Zlib`]).
    ///
    /// Call [`ZlibEncoder::finish`] (or drop the encoder) to write the final block and
    /// Adler-32 trailer.
    ZlibEncoder,
    Format::Zlib
);

define_decoder!(
    /// A [`Read`] adapter that decompresses a zlib stream ([`Format::Zlib`]).
    ZlibDecoder,
    Format::Zlib,
    false
);

define_encoder!(
    /// A [`Write`] adapter that compresses data to a raw DEFLATE stream ([`Format::Raw`]).
    ///
    /// Call [`DeflateEncoder::finish`] (or drop the encoder) to write the final DEFLATE block.
    DeflateEncoder,
    Format::Raw
);

define_decoder!(
    /// A [`Read`] adapter that decompresses a raw DEFLATE stream ([`Format::Raw`]).
    DeflateDecoder,
    Format::Raw,
    false
);

define_encoder!(
    /// A [`Write`] adapter that compresses data to a gzip stream ([`Format::Gzip`], RFC 1952).
    ///
    /// Call [`GzipEncoder::finish`] (or drop the encoder) to write the final block and
    /// CRC-32 / `ISIZE` trailer.
    GzipEncoder,
    Format::Gzip
);

define_decoder!(
    /// A [`Read`] adapter that decompresses a gzip stream ([`Format::Gzip`], RFC 1952),
    /// including concatenated multi-member gzip streams.
    GzipDecoder,
    Format::Gzip,
    true
);
