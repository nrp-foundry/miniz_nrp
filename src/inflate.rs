//! The decompressor (`miniz_tinfl.c`), both one-shot and streaming.
//!
//! miniz's `tinfl_decompress` can stop wherever its input or its room for output runs out and
//! resume when called again. One-shot calls ([`inflate_into`], [`inflate_slice`]) give all of
//! the input and room at once, so running out of input is `Truncated` and running out of room
//! is `OutputTooLarge`, matching miniz on a 64-bit processor byte for byte and status for
//! status. [`Decompressor`] keeps a 32 KiB circular window so streams of any size can be
//! decompressed incrementally.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;

use crate::deflate::DICT_SIZE;
use crate::{DecompressError, Format, adler32, adler32_update, crc32, crc32_update};

const NUM_LITLEN_SYMS: usize = 288;
const NUM_DIST_SYMS: usize = 32;
const NUM_PRECODE_SYMS: usize = 19;
const WIN_MASK: usize = DICT_SIZE - 1;

/// Codes of up to this many bits are decoded with one look-up; longer ones continue in a
/// tree.
const FAST_BITS: u32 = 10;
const FAST_SIZE: usize = 1 << FAST_BITS;

const LENGTH_BASE: [u16; 31] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258, 0, 0,
];
const LENGTH_EXTRA: [u8; 31] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0, 0, 0,
];
const DIST_BASE: [u16; 32] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577, 0, 0,
];
const DIST_EXTRA: [u8; 32] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 0, 0,
];
/// The order in which a dynamic block's header lists the code lengths of its precode.
const PRECODE_ORDER: [u8; NUM_PRECODE_SYMS] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

#[inline]
fn trim_dict(dict: &[u8]) -> &[u8] {
    &dict[dict.len().saturating_sub(DICT_SIZE)..]
}

/// Destination buffer for one-shot decompression.
trait Output {
    fn len(&self) -> usize;
    fn max_len(&self) -> usize;
    fn written(&self) -> &[u8];
    fn push(&mut self, byte: u8) -> Result<(), DecompressError>;
    fn push_fast(&mut self, byte: u8);
    fn extend_slice(&mut self, bytes: &[u8]);
    fn copy_match(
        &mut self,
        dist: usize,
        len: usize,
        dictionary: &[u8],
    ) -> Result<(), DecompressError>;
}

struct VecOut<'a> {
    out: &'a mut Vec<u8>,
    max_len: usize,
}

impl Output for VecOut<'_> {
    #[inline]
    fn len(&self) -> usize {
        self.out.len()
    }

    #[inline]
    fn max_len(&self) -> usize {
        self.max_len
    }

    #[inline]
    fn written(&self) -> &[u8] {
        self.out
    }

    #[inline]
    fn push(&mut self, byte: u8) -> Result<(), DecompressError> {
        if self.out.len() >= self.max_len {
            return Err(DecompressError::OutputTooLarge);
        }
        self.out.push(byte);
        Ok(())
    }

    #[inline]
    fn push_fast(&mut self, byte: u8) {
        self.out.push(byte);
    }

    #[inline]
    fn extend_slice(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    #[inline]
    fn copy_match(
        &mut self,
        dist: usize,
        len: usize,
        dictionary: &[u8],
    ) -> Result<(), DecompressError> {
        let end = self.out.len();
        if dist == 0 || dist > end + dictionary.len() {
            return Err(DecompressError::Invalid);
        }
        if end.saturating_add(len) > self.max_len {
            return Err(DecompressError::OutputTooLarge);
        }
        if dist > end {
            let dict_from = dictionary.len() - (dist - end);
            let from_dict = len.min(dictionary.len() - dict_from);
            self.out
                .extend_from_slice(&dictionary[dict_from..dict_from + from_dict]);
            let mut left = len - from_dict;
            while left > 0 {
                let copy = left.min(self.out.len());
                self.out.extend_from_within(..copy);
                left -= copy;
            }
            return Ok(());
        }
        let from = end - dist;
        if dist >= len {
            self.out.extend_from_within(from..from + len);
        } else if dist == 1 {
            let byte = self.out[from];
            self.out.resize(end + len, byte);
        } else {
            // The copy overlaps what it writes: double the available period in place.
            self.out.reserve(len);
            let mut left = len;
            while left > 0 {
                let copy = left.min(self.out.len() - from);
                self.out.extend_from_within(from..from + copy);
                left -= copy;
            }
        }
        Ok(())
    }
}

struct SliceOut<'a> {
    out: &'a mut [u8],
    pos: usize,
}

impl Output for SliceOut<'_> {
    #[inline]
    fn len(&self) -> usize {
        self.pos
    }

    #[inline]
    fn max_len(&self) -> usize {
        self.out.len()
    }

    #[inline]
    fn written(&self) -> &[u8] {
        &self.out[..self.pos]
    }

    #[inline]
    fn push(&mut self, byte: u8) -> Result<(), DecompressError> {
        if self.pos >= self.out.len() {
            return Err(DecompressError::OutputTooLarge);
        }
        self.out[self.pos] = byte;
        self.pos += 1;
        Ok(())
    }

    #[inline]
    fn push_fast(&mut self, byte: u8) {
        self.out[self.pos] = byte;
        self.pos += 1;
    }

    #[inline]
    fn extend_slice(&mut self, bytes: &[u8]) {
        self.out[self.pos..self.pos + bytes.len()].copy_from_slice(bytes);
        self.pos += bytes.len();
    }

    #[inline]
    fn copy_match(
        &mut self,
        dist: usize,
        len: usize,
        dictionary: &[u8],
    ) -> Result<(), DecompressError> {
        let end = self.pos;
        if dist == 0 || dist > end + dictionary.len() {
            return Err(DecompressError::Invalid);
        }
        if end.saturating_add(len) > self.out.len() {
            return Err(DecompressError::OutputTooLarge);
        }
        if dist > end {
            let dict_from = dictionary.len() - (dist - end);
            let from_dict = len.min(dictionary.len() - dict_from);
            self.extend_slice(&dictionary[dict_from..dict_from + from_dict]);
            let mut left = len - from_dict;
            while left > 0 {
                let copy = left.min(self.pos);
                self.out.copy_within(..copy, self.pos);
                self.pos += copy;
                left -= copy;
            }
            return Ok(());
        }
        let from = end - dist;
        if dist >= len {
            self.out.copy_within(from..from + len, end);
            self.pos += len;
        } else if dist == 1 {
            let byte = self.out[from];
            self.out[end..end + len].fill(byte);
            self.pos += len;
        } else {
            let mut left = len;
            while left > 0 {
                let copy = left.min(self.pos - from);
                self.out.copy_within(from..from + copy, self.pos);
                self.pos += copy;
                left -= copy;
            }
        }
        Ok(())
    }
}

/// Decompresses `input` into `out` (clearing `out` first), up to `max_len` bytes, returning
/// the number of input bytes read. If decompression fails, `out` is left empty.
pub(crate) fn inflate_into(
    input: &[u8],
    format: Format,
    max_len: usize,
    dict: Option<&[u8]>,
    out: &mut Vec<u8>,
) -> Result<usize, DecompressError> {
    out.clear();
    let mut inflater = Inflater::new(input, VecOut { out, max_len });
    match inflater.run(format, dict) {
        Ok(()) => Ok(inflater.bits.pos),
        Err(err) => {
            inflater.out.out.clear();
            Err(err)
        }
    }
}

/// Decompresses `input` into the fixed-size slice `out`, returning `(bytes_read, bytes_written)`.
pub(crate) fn inflate_slice(
    input: &[u8],
    format: Format,
    out: &mut [u8],
) -> Result<(usize, usize), DecompressError> {
    let mut inflater = Inflater::new(input, SliceOut { out, pos: 0 });
    inflater.run(format, None)?;
    Ok((inflater.bits.pos, inflater.out.pos))
}

/// The input, read a bit at a time, least significant first.
struct BitReader<'a> {
    input: &'a [u8],
    pos: usize,
    buffer: u64,
    count: u32,
}

impl BitReader<'_> {
    #[inline]
    fn read_byte(&mut self) -> Result<u32, DecompressError> {
        let byte = *self.input.get(self.pos).ok_or(DecompressError::Truncated)?;
        self.pos += 1;
        Ok(u32::from(byte))
    }

    /// Reads bytes into the buffer until it holds at least `n` bits (`TINFL_NEED_BITS`).
    #[inline]
    fn fill(&mut self, n: u32) -> Result<(), DecompressError> {
        loop {
            let byte = self.read_byte()?;
            self.buffer |= u64::from(byte) << self.count;
            self.count += 8;
            if self.count >= n {
                return Ok(());
            }
        }
    }

    #[inline]
    fn skip(&mut self, n: u32) -> Result<(), DecompressError> {
        if self.count < n {
            self.fill(n)?;
        }
        self.buffer >>= n;
        self.count -= n;
        Ok(())
    }

    #[inline]
    fn read(&mut self, n: u32) -> Result<u32, DecompressError> {
        if self.count < n {
            self.fill(n)?;
        }
        let bits = (self.buffer & ((1 << n) - 1)) as u32;
        self.buffer >>= n;
        self.count -= n;
        Ok(bits)
    }

    /// Reads a byte, from the buffer if it has any bits left, else from the input.
    #[inline]
    fn read_aligned_byte(&mut self) -> Result<u32, DecompressError> {
        if self.count != 0 {
            self.read(8)
        } else {
            self.read_byte()
        }
    }

    /// Decodes the next symbol of `table` and its code length (`TINFL_HUFF_DECODE`).
    ///
    /// With fewer than two bytes of input left, it reads only as many bytes as the code
    /// needs, so that it never reads past the end of the stream.
    #[inline]
    fn decode(&mut self, table: &Table) -> Result<(u32, u32), DecompressError> {
        if self.count < 15 {
            if self.input.len() - self.pos < 2 {
                loop {
                    let entry = table.fast_entry(self.buffer);
                    if entry >= 0 {
                        let len = (entry >> 9) as u32;
                        if len != 0 && self.count >= len {
                            break;
                        }
                    } else if self.count > FAST_BITS {
                        let mut len = FAST_BITS;
                        let mut entry = entry;
                        loop {
                            entry = table.child(entry, self.buffer, len);
                            len += 1;
                            if entry >= 0 || self.count < len + 1 {
                                break;
                            }
                        }
                        if entry >= 0 {
                            break;
                        }
                    }
                    let byte = self.read_byte()?;
                    self.buffer |= u64::from(byte) << self.count;
                    self.count += 8;
                    if self.count >= 15 {
                        break;
                    }
                }
            } else {
                let two = u16::from_le_bytes([self.input[self.pos], self.input[self.pos + 1]]);
                self.buffer |= u64::from(two) << self.count;
                self.pos += 2;
                self.count += 16;
            }
        }
        let (sym, len) = table.lookup(self.buffer);
        self.buffer >>= len;
        self.count = self.count.wrapping_sub(len);
        Ok((sym, len))
    }
}

/// The decoding tables of one of a block's three codes: entries for every 10-bit prefix,
/// each a symbol and its length, or for a longer code, the root of a binary tree in `tree`.
/// (Tree nodes are negative, `!index`; leaves are symbols.)
#[derive(Clone)]
struct Table {
    fast: [i16; FAST_SIZE],
    tree: [i16; NUM_LITLEN_SYMS * 2],
}

impl Table {
    fn new() -> Table {
        Table {
            fast: [0; FAST_SIZE],
            tree: [0; NUM_LITLEN_SYMS * 2],
        }
    }

    #[inline]
    fn fast_entry(&self, buffer: u64) -> i32 {
        i32::from(self.fast[(buffer & (FAST_SIZE as u64 - 1)) as usize])
    }

    /// The child of tree node `node` that bit `bit` of `buffer` selects.
    #[inline]
    fn child(&self, node: i32, buffer: u64, bit: u32) -> i32 {
        i32::from(self.tree[(!node + ((buffer >> bit) & 1) as i32) as usize])
    }

    /// The symbol whose code starts `buffer`, and the code's length.
    #[inline]
    fn lookup(&self, buffer: u64) -> (u32, u32) {
        let entry = self.fast_entry(buffer);
        if entry >= 0 {
            ((entry & 511) as u32, (entry >> 9) as u32)
        } else {
            let mut len = FAST_BITS;
            let mut entry = entry;
            loop {
                entry = self.child(entry, buffer, len);
                len += 1;
                if entry >= 0 {
                    return (entry as u32, len);
                }
            }
        }
    }

    /// Builds the tables for canonical codes of the lengths `lens`; an incomplete or
    /// oversubscribed set of lengths is invalid, unless it has only one code.
    fn build(&mut self, lens: &[u8]) -> Result<(), DecompressError> {
        let mut num_codes = [0u32; 16];
        for &len in lens {
            num_codes[usize::from(len)] += 1;
        }
        let mut next_code = [0u32; 17];
        let (mut used, mut total) = (0, 0);
        for len in 1..=15 {
            used += num_codes[len];
            total = (total + num_codes[len]) << 1;
            next_code[len + 1] = total;
        }
        if total != 65536 && used > 1 {
            return Err(DecompressError::Invalid);
        }
        self.fast = [0; FAST_SIZE];
        self.tree = [0; NUM_LITLEN_SYMS * 2];
        let mut tree_next: i32 = -1;
        for (sym, &len) in lens.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let len = u32::from(len);
            let code = next_code[len as usize];
            next_code[len as usize] += 1;
            let mut rev_code = code.reverse_bits() >> (32 - len);
            if len <= FAST_BITS {
                let entry = ((len << 9) | sym as u32) as i16;
                while (rev_code as usize) < FAST_SIZE {
                    self.fast[rev_code as usize] = entry;
                    rev_code += 1 << len;
                }
                continue;
            }
            let slot = rev_code as usize & (FAST_SIZE - 1);
            let mut node = i32::from(self.fast[slot]);
            if node == 0 {
                self.fast[slot] = tree_next as i16;
                node = tree_next;
                tree_next -= 2;
            }
            rev_code >>= FAST_BITS - 1;
            for _ in FAST_BITS + 1..len {
                rev_code >>= 1;
                node -= (rev_code & 1) as i32;
                let at = (-node - 1) as usize;
                if self.tree[at] == 0 {
                    self.tree[at] = tree_next as i16;
                    node = tree_next;
                    tree_next -= 2;
                } else {
                    node = i32::from(self.tree[at]);
                }
            }
            rev_code >>= 1;
            node -= (rev_code & 1) as i32;
            self.tree[(-node - 1) as usize] = sym as i16;
        }
        Ok(())
    }

    fn build_fixed_litlen(&mut self) {
        let mut lens = [0u8; NUM_LITLEN_SYMS];
        lens[..144].fill(8);
        lens[144..256].fill(9);
        lens[256..280].fill(7);
        lens[280..].fill(8);
        let _ = self.build(&lens);
    }

    fn build_fixed_dist(&mut self) {
        let lens = [5u8; NUM_DIST_SYMS];
        let _ = self.build(&lens);
    }
}

struct Inflater<'a, O> {
    bits: BitReader<'a>,
    out: O,
    litlen: Table,
    dist: Table,
    precode: Table,
    litlen_lens: [u8; NUM_LITLEN_SYMS],
    dist_lens: [u8; NUM_DIST_SYMS],
    precode_lens: [u8; NUM_PRECODE_SYMS],
}

impl<'a, O: Output> Inflater<'a, O> {
    fn new(input: &'a [u8], out: O) -> Self {
        Inflater {
            bits: BitReader {
                input,
                pos: 0,
                buffer: 0,
                count: 0,
            },
            out,
            litlen: Table::new(),
            dist: Table::new(),
            precode: Table::new(),
            litlen_lens: [0; NUM_LITLEN_SYMS],
            dist_lens: [0; NUM_DIST_SYMS],
            precode_lens: [0; NUM_PRECODE_SYMS],
        }
    }

    /// Reads and validates any container header, returning the active preset dictionary slice.
    fn read_header<'d>(
        &mut self,
        format: Format,
        dict: Option<&'d [u8]>,
    ) -> Result<&'d [u8], DecompressError> {
        match format {
            Format::Raw => Ok(dict.map_or(&[][..], trim_dict)),
            Format::Zlib => {
                let cmf = self.bits.read_byte()?;
                let flg = self.bits.read_byte()?;
                if (cmf * 256 + flg) % 31 != 0 || cmf & 15 != 8 {
                    return Err(DecompressError::Invalid);
                }
                if flg & 32 != 0 {
                    let Some(d) = dict else {
                        return Err(DecompressError::Invalid);
                    };
                    let mut dict_id = 0u32;
                    for _ in 0..4 {
                        dict_id = (dict_id << 8) | self.bits.read_byte()?;
                    }
                    if dict_id != adler32(d) {
                        return Err(DecompressError::ChecksumMismatch);
                    }
                    Ok(trim_dict(d))
                } else {
                    Ok(&[])
                }
            }
            Format::Gzip => {
                let start = self.bits.pos;
                let id1 = self.bits.read_byte()?;
                let id2 = self.bits.read_byte()?;
                let cm = self.bits.read_byte()?;
                let flg = self.bits.read_byte()?;
                for _ in 0..6 {
                    self.bits.read_byte()?;
                }
                if id1 != 0x1F || id2 != 0x8B || cm != 8 || flg & 0xE0 != 0 {
                    return Err(DecompressError::Invalid);
                }
                if flg & 0x04 != 0 {
                    let xlen = (self.bits.read_byte()? | (self.bits.read_byte()? << 8)) as usize;
                    if self.bits.input.len() - self.bits.pos < xlen {
                        return Err(DecompressError::Truncated);
                    }
                    self.bits.pos += xlen;
                }
                if flg & 0x08 != 0 {
                    while self.bits.read_byte()? != 0 {}
                }
                if flg & 0x10 != 0 {
                    while self.bits.read_byte()? != 0 {}
                }
                if flg & 0x02 != 0 {
                    let header_crc = crc32(&self.bits.input[start..self.bits.pos]);
                    let crc16 = self.bits.read_byte()? | (self.bits.read_byte()? << 8);
                    if (header_crc & 0xFFFF) != crc16 {
                        return Err(DecompressError::ChecksumMismatch);
                    }
                }
                Ok(dict.map_or(&[][..], trim_dict))
            }
        }
    }

    /// Decompresses the whole stream and verifies its container header and trailer.
    fn run(&mut self, format: Format, dict: Option<&[u8]>) -> Result<(), DecompressError> {
        let active_dict = self.read_header(format, dict)?;

        loop {
            let header = self.bits.read(3)?;
            match header >> 1 {
                0 => self.stored_block()?,
                1 => {
                    self.litlen.build_fixed_litlen();
                    self.dist.build_fixed_dist();
                    self.huffman_block(active_dict)?;
                }
                2 => {
                    let (num_litlen, num_dist) = self.dynamic_header()?;
                    self.dist.build(&self.dist_lens[..num_dist])?;
                    self.litlen.build(&self.litlen_lens[..num_litlen])?;
                    self.huffman_block(active_dict)?;
                }
                _ => return Err(DecompressError::Invalid),
            }
            if header & 1 != 0 {
                break;
            }
        }

        // Return to a byte boundary, and give back any whole bytes read ahead of the end of
        // the stream.
        self.bits.skip(self.bits.count & 7)?;
        while self.bits.pos > 0 && self.bits.count >= 8 {
            self.bits.pos -= 1;
            self.bits.count -= 8;
        }
        self.bits.buffer &= !(!0u64).checked_shl(self.bits.count).unwrap_or(0);

        match format {
            Format::Raw => {}
            Format::Zlib => {
                let mut checksum = 0u32;
                for _ in 0..4 {
                    checksum = (checksum << 8) | self.bits.read_aligned_byte()?;
                }
                if adler32(self.out.written()) != checksum {
                    return Err(DecompressError::ChecksumMismatch);
                }
            }
            Format::Gzip => {
                let mut trailer = [0u8; 8];
                for byte in &mut trailer {
                    *byte = self.bits.read_aligned_byte()? as u8;
                }
                let expected_crc =
                    u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
                let expected_isize =
                    u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);
                let written = self.out.written();
                if crc32(written) != expected_crc || (written.len() as u32) != expected_isize {
                    return Err(DecompressError::ChecksumMismatch);
                }
            }
        }
        Ok(())
    }

    fn stored_block(&mut self) -> Result<(), DecompressError> {
        self.bits.skip(self.bits.count & 7)?;
        let mut header = [0u32; 4];
        for byte in &mut header {
            *byte = self.bits.read_aligned_byte()?;
        }
        let mut left = header[0] | header[1] << 8;
        if left != 0xFFFF ^ (header[2] | header[3] << 8) {
            return Err(DecompressError::Invalid);
        }
        while left != 0 && self.bits.count != 0 {
            let byte = self.bits.read(8)?;
            self.out.push(byte as u8)?;
            left -= 1;
        }
        while left != 0 {
            if self.out.len() >= self.out.max_len() {
                return Err(DecompressError::OutputTooLarge);
            }
            let input = &self.bits.input[self.bits.pos..];
            if input.is_empty() {
                return Err(DecompressError::Truncated);
            }
            let n = (self.out.max_len() - self.out.len())
                .min(input.len())
                .min(left as usize);
            self.out.extend_slice(&input[..n]);
            self.bits.pos += n;
            left -= n as u32;
        }
        Ok(())
    }

    /// Reads a dynamic block's code lengths into `litlen_lens` and `dist_lens`, and gives
    /// back how many of each there are.
    fn dynamic_header(&mut self) -> Result<(usize, usize), DecompressError> {
        let num_litlen = self.bits.read(5)? as usize + 257;
        let num_dist = self.bits.read(5)? as usize + 1;
        let num_precode = self.bits.read(4)? as usize + 4;
        self.precode_lens = [0; NUM_PRECODE_SYMS];
        for &sym in &PRECODE_ORDER[..num_precode] {
            self.precode_lens[usize::from(sym)] = self.bits.read(3)? as u8;
        }
        self.precode.build(&self.precode_lens)?;

        // Both tables' lengths, one run after another: room for a run of 138 past the end.
        let mut lens = [0u8; NUM_LITLEN_SYMS + NUM_DIST_SYMS + 137];
        let total = num_litlen + num_dist;
        let mut n = 0;
        while n < total {
            let (sym, _) = self.bits.decode(&self.precode)?;
            if sym < 16 {
                lens[n] = sym as u8;
                n += 1;
                continue;
            }
            if sym == 16 && n == 0 {
                return Err(DecompressError::Invalid);
            }
            let k = sym as usize - 16;
            let run = self.bits.read([2, 3, 7][k])? as usize + [3, 3, 11][k];
            let len = if sym == 16 { lens[n - 1] } else { 0 };
            lens[n..n + run].fill(len);
            n += run;
        }
        if n != total {
            return Err(DecompressError::Invalid);
        }
        self.litlen_lens[..num_litlen].copy_from_slice(&lens[..num_litlen]);
        self.dist_lens[..num_dist].copy_from_slice(&lens[num_litlen..total]);
        Ok((num_litlen, num_dist))
    }

    /// Decodes a block's codes, up to its end code.
    fn huffman_block(&mut self, dictionary: &[u8]) -> Result<(), DecompressError> {
        loop {
            let sym = self.literals()?;
            if sym == 256 {
                return Ok(());
            }

            let k = sym as usize - 257;
            let mut len = u32::from(LENGTH_BASE[k]);
            let extra = u32::from(LENGTH_EXTRA[k]);
            if extra != 0 {
                len += self.bits.read(extra)?;
            }
            let (k, _) = self.bits.decode(&self.dist)?;
            let k = k as usize;
            let mut dist = u32::from(DIST_BASE[k]);
            let extra = u32::from(DIST_EXTRA[k]);
            if extra != 0 {
                dist += self.bits.read(extra)?;
            }

            self.out
                .copy_match(dist as usize, len as usize, dictionary)?;
        }
    }

    /// Decodes and writes literals up to the next length or end code, and gives that back.
    fn literals(&mut self) -> Result<u32, DecompressError> {
        loop {
            let bits = &mut self.bits;
            if bits.input.len() - bits.pos < 4 || self.out.max_len() - self.out.len() < 2 {
                // Near the end of the input or the room: one symbol at a time, carefully.
                // A zero-length entry has at least 15 buffered bits and would emit literal 0
                // without consuming bits until `max_len` is exceeded (`TINFL_STATUS_HAS_MORE_OUTPUT`).
                let (sym, len) = bits.decode(&self.litlen)?;
                if len == 0 {
                    return Err(DecompressError::OutputTooLarge);
                }
                if sym >= 256 {
                    return Ok(sym & 511);
                }
                self.out.push(sym as u8)?;
            } else {
                // Up to two symbols from one refill of the buffer.
                if bits.count < 30 {
                    let at = bits.pos;
                    let word = u32::from_le_bytes(bits.input[at..at + 4].try_into().unwrap());
                    bits.buffer |= u64::from(word) << bits.count;
                    bits.pos += 4;
                    bits.count += 32;
                }
                let (first, len) = self.litlen.lookup(bits.buffer);
                bits.buffer >>= len;
                bits.count = bits.count.wrapping_sub(len);
                if len == 0 {
                    return Err(DecompressError::Invalid);
                }
                if first & 256 != 0 {
                    return Ok(first & 511);
                }
                let (second, len) = self.litlen.lookup(bits.buffer);
                bits.buffer >>= len;
                bits.count = bits.count.wrapping_sub(len);
                if len == 0 {
                    return Err(DecompressError::Invalid);
                }
                self.out.push_fast(first as u8);
                if second & 256 != 0 {
                    return Ok(second & 511);
                }
                self.out.push_fast(second as u8);
            }
        }
    }
}

// ============================================================================
// Resumable 32 KiB windowed streaming Decompressor
// ============================================================================

/// How much input and output one call to [`Decompressor::decompress`] processed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DecompressStep {
    /// Bytes consumed from the input slice.
    pub bytes_read: usize,
    /// Bytes written to the output slice.
    pub bytes_written: usize,
    /// Whether the stream has reached its end (including trailer verification).
    pub finished: bool,
}

#[derive(Clone)]
struct StreamBuffers {
    window: [u8; DICT_SIZE],
    litlen: Table,
    dist: Table,
    precode: Table,
    dyn_lens: [u8; NUM_LITLEN_SYMS + NUM_DIST_SYMS + 137],
}

#[derive(Clone, Copy)]
enum State {
    ZlibHeader {
        got: u8,
        bytes: [u8; 2],
    },
    ZlibDictId {
        got: u8,
        bytes: [u8; 4],
    },
    GzipHeader {
        got: u8,
        bytes: [u8; 10],
    },
    GzipExtraLen {
        flg: u8,
        got: u8,
        bytes: [u8; 2],
        crc: u32,
    },
    GzipExtraBody {
        flg: u8,
        left: u16,
        crc: u32,
    },
    GzipFName {
        flg: u8,
        crc: u32,
    },
    GzipComment {
        flg: u8,
        crc: u32,
    },
    GzipHcrc {
        got: u8,
        bytes: [u8; 2],
        crc: u32,
    },
    BlockHeader,
    StoredHeader {
        got: u8,
        bytes: [u8; 4],
    },
    StoredBody {
        left: u32,
    },
    DynamicCounts,
    DynamicPrecode {
        num_litlen: u16,
        num_dist: u8,
        num_precode: u8,
        idx: u8,
        lens: [u8; NUM_PRECODE_SYMS],
    },
    DynamicLengths {
        num_litlen: u16,
        num_dist: u8,
        pos: u16,
    },
    HuffmanLiterals,
    HuffmanLenExtra {
        base: u16,
        extra: u8,
    },
    HuffmanDist {
        len: u16,
    },
    HuffmanDistExtra {
        len: u16,
        base: u16,
        extra: u8,
    },
    CopyMatch {
        dist: u16,
        left: u16,
    },
    Trailer {
        got: u8,
        bytes: [u8; 8],
    },
    Done,
    Failed(DecompressError),
}

/// A resumable streaming decompressor backed by a 32 KiB sliding window.
///
/// Unlike [`crate::decompress_with`], which requires all input at once, `Decompressor` accepts
/// arbitrarily small input chunks and writes into arbitrarily small output buffers while
/// keeping constant memory.
#[derive(Clone)]
pub struct Decompressor {
    format: Format,
    state: State,
    bits_buf: u64,
    bits_count: u32,
    final_block: bool,
    win_pos: usize,
    win_filled: usize,
    expected_dict_adler: Option<u32>,
    adler32: u32,
    crc32: u32,
    total_out: u32,
    buf: Box<StreamBuffers>,
}

impl Default for Decompressor {
    /// A streaming decompressor for [`Format::Zlib`].
    fn default() -> Self {
        Decompressor::new(Format::Zlib)
    }
}

impl fmt::Debug for Decompressor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decompressor")
            .field("format", &self.format)
            .field("finished", &self.is_finished())
            .field("adler32", &self.adler32)
            .field("crc32", &self.crc32)
            .field("total_out", &self.total_out)
            .finish_non_exhaustive()
    }
}

fn initial_state(format: Format) -> State {
    match format {
        Format::Raw => State::BlockHeader,
        Format::Zlib => State::ZlibHeader {
            got: 0,
            bytes: [0; 2],
        },
        Format::Gzip => State::GzipHeader {
            got: 0,
            bytes: [0; 10],
        },
    }
}

impl Decompressor {
    /// Creates a streaming decompressor for `format`.
    // Safe Rust initializes the single boxed 32 KiB window + table bundle via `Box::new`.
    #[allow(clippy::large_stack_arrays)]
    #[must_use]
    pub fn new(format: Format) -> Self {
        Decompressor {
            format,
            state: initial_state(format),
            bits_buf: 0,
            bits_count: 0,
            final_block: false,
            win_pos: 0,
            win_filled: 0,
            expected_dict_adler: None,
            adler32: 1,
            crc32: 0,
            total_out: 0,
            buf: Box::new(StreamBuffers {
                window: [0; DICT_SIZE],
                litlen: Table::new(),
                dist: Table::new(),
                precode: Table::new(),
                dyn_lens: [0; NUM_LITLEN_SYMS + NUM_DIST_SYMS + 137],
            }),
        }
    }

    /// Creates a streaming decompressor primed with the preset dictionary `dict`.
    #[must_use]
    pub fn new_with_dict(format: Format, dict: &[u8]) -> Self {
        let mut dec = Decompressor::new(format);
        dec.apply_dict(dict);
        dec
    }

    /// Resets the decompressor for a new stream of `format`, reusing its 32 KiB window and
    /// table allocation.
    pub fn reset(&mut self, format: Format) {
        self.format = format;
        self.state = initial_state(format);
        self.bits_buf = 0;
        self.bits_count = 0;
        self.final_block = false;
        self.win_pos = 0;
        self.win_filled = 0;
        self.expected_dict_adler = None;
        self.adler32 = 1;
        self.crc32 = 0;
        self.total_out = 0;
    }

    /// Resets the decompressor for a new stream of `format` primed with `dict`, reusing its
    /// allocation.
    pub fn reset_with_dict(&mut self, format: Format, dict: &[u8]) {
        self.reset(format);
        self.apply_dict(dict);
    }

    fn apply_dict(&mut self, dict: &[u8]) {
        if self.format == Format::Zlib {
            self.expected_dict_adler = Some(adler32(dict));
        }
        let d = trim_dict(dict);
        self.buf.window[..d.len()].copy_from_slice(d);
        self.win_pos = d.len() & WIN_MASK;
        self.win_filled = d.len();
    }

    /// Whether the stream has finished and passed any trailer check.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// Decompresses as much of `input` into `out` as possible.
    ///
    /// Pass `eof = true` when no further input bytes exist after `input` (so an incomplete
    /// stream is reported as [`DecompressError::Truncated`]).
    ///
    /// # Errors
    ///
    /// A [`DecompressError`] if the stream is invalid, fails its checksum, or ends early when
    /// `eof` is `true`.
    #[allow(clippy::too_many_lines)]
    pub fn decompress(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        eof: bool,
    ) -> Result<DecompressStep, DecompressError> {
        let mut in_pos = 0usize;
        let mut out_pos = 0usize;
        let mut checksummed_to = 0usize;

        let res = 'step: loop {
            match self.state {
                State::Done => break 'step Ok(()),
                State::Failed(err) => break 'step Err(err),

                State::ZlibHeader { mut got, mut bytes } => {
                    while (got as usize) < 2 {
                        if in_pos < input.len() {
                            bytes[got as usize] = input[in_pos];
                            in_pos += 1;
                            got += 1;
                        } else if eof {
                            self.state = State::Failed(DecompressError::Truncated);
                            break 'step Err(DecompressError::Truncated);
                        } else {
                            self.state = State::ZlibHeader { got, bytes };
                            break 'step Ok(());
                        }
                    }
                    let cmf = u32::from(bytes[0]);
                    let flg = u32::from(bytes[1]);
                    if (cmf * 256 + flg) % 31 != 0 || cmf & 15 != 8 {
                        self.state = State::Failed(DecompressError::Invalid);
                        break 'step Err(DecompressError::Invalid);
                    }
                    if flg & 32 != 0 {
                        if self.expected_dict_adler.is_none() {
                            self.state = State::Failed(DecompressError::Invalid);
                            break 'step Err(DecompressError::Invalid);
                        }
                        self.state = State::ZlibDictId {
                            got: 0,
                            bytes: [0; 4],
                        };
                    } else {
                        // Stream does not use a preset dictionary even if one was offered.
                        self.win_pos = 0;
                        self.win_filled = 0;
                        self.state = State::BlockHeader;
                    }
                }

                State::ZlibDictId { mut got, mut bytes } => {
                    while (got as usize) < 4 {
                        if in_pos < input.len() {
                            bytes[got as usize] = input[in_pos];
                            in_pos += 1;
                            got += 1;
                        } else if eof {
                            self.state = State::Failed(DecompressError::Truncated);
                            break 'step Err(DecompressError::Truncated);
                        } else {
                            self.state = State::ZlibDictId { got, bytes };
                            break 'step Ok(());
                        }
                    }
                    if Some(u32::from_be_bytes(bytes)) != self.expected_dict_adler {
                        self.state = State::Failed(DecompressError::ChecksumMismatch);
                        break 'step Err(DecompressError::ChecksumMismatch);
                    }
                    self.state = State::BlockHeader;
                }

                State::GzipHeader { mut got, mut bytes } => {
                    while (got as usize) < 10 {
                        if in_pos < input.len() {
                            bytes[got as usize] = input[in_pos];
                            in_pos += 1;
                            got += 1;
                        } else if eof {
                            self.state = State::Failed(DecompressError::Truncated);
                            break 'step Err(DecompressError::Truncated);
                        } else {
                            self.state = State::GzipHeader { got, bytes };
                            break 'step Ok(());
                        }
                    }
                    let flg = bytes[3];
                    if bytes[0] != 0x1F || bytes[1] != 0x8B || bytes[2] != 8 || flg & 0xE0 != 0 {
                        self.state = State::Failed(DecompressError::Invalid);
                        break 'step Err(DecompressError::Invalid);
                    }
                    let hdr_crc = crc32(&bytes);
                    self.state = next_gzip_header_state(flg, 0x04, hdr_crc);
                }

                State::GzipExtraLen {
                    flg,
                    mut got,
                    mut bytes,
                    crc,
                } => {
                    while (got as usize) < 2 {
                        if in_pos < input.len() {
                            bytes[got as usize] = input[in_pos];
                            in_pos += 1;
                            got += 1;
                        } else if eof {
                            self.state = State::Failed(DecompressError::Truncated);
                            break 'step Err(DecompressError::Truncated);
                        } else {
                            self.state = State::GzipExtraLen {
                                flg,
                                got,
                                bytes,
                                crc,
                            };
                            break 'step Ok(());
                        }
                    }
                    let crc = crc32_update(crc, &bytes);
                    let xlen = u16::from_le_bytes(bytes);
                    self.state = State::GzipExtraBody {
                        flg,
                        left: xlen,
                        crc,
                    };
                }

                State::GzipExtraBody {
                    flg,
                    mut left,
                    mut crc,
                } => {
                    let avail = (left as usize).min(input.len() - in_pos);
                    if avail > 0 {
                        crc = crc32_update(crc, &input[in_pos..in_pos + avail]);
                        in_pos += avail;
                        left -= avail as u16;
                    }
                    if left > 0 {
                        if eof {
                            self.state = State::Failed(DecompressError::Truncated);
                            break 'step Err(DecompressError::Truncated);
                        }
                        self.state = State::GzipExtraBody { flg, left, crc };
                        break 'step Ok(());
                    }
                    self.state = next_gzip_header_state(flg, 0x08, crc);
                }

                State::GzipFName { flg, mut crc } => {
                    if let Some(nul) = input[in_pos..].iter().position(|&b| b == 0) {
                        crc = crc32_update(crc, &input[in_pos..=in_pos + nul]);
                        in_pos += nul + 1;
                        self.state = next_gzip_header_state(flg, 0x10, crc);
                    } else {
                        crc = crc32_update(crc, &input[in_pos..]);
                        in_pos = input.len();
                        if eof {
                            self.state = State::Failed(DecompressError::Truncated);
                            break 'step Err(DecompressError::Truncated);
                        }
                        self.state = State::GzipFName { flg, crc };
                        break 'step Ok(());
                    }
                }

                State::GzipComment { flg, mut crc } => {
                    if let Some(nul) = input[in_pos..].iter().position(|&b| b == 0) {
                        crc = crc32_update(crc, &input[in_pos..=in_pos + nul]);
                        in_pos += nul + 1;
                        self.state = next_gzip_header_state(flg, 0x02, crc);
                    } else {
                        crc = crc32_update(crc, &input[in_pos..]);
                        in_pos = input.len();
                        if eof {
                            self.state = State::Failed(DecompressError::Truncated);
                            break 'step Err(DecompressError::Truncated);
                        }
                        self.state = State::GzipComment { flg, crc };
                        break 'step Ok(());
                    }
                }

                State::GzipHcrc {
                    mut got,
                    mut bytes,
                    crc,
                } => {
                    while (got as usize) < 2 {
                        if in_pos < input.len() {
                            bytes[got as usize] = input[in_pos];
                            in_pos += 1;
                            got += 1;
                        } else if eof {
                            self.state = State::Failed(DecompressError::Truncated);
                            break 'step Err(DecompressError::Truncated);
                        } else {
                            self.state = State::GzipHcrc { got, bytes, crc };
                            break 'step Ok(());
                        }
                    }
                    let crc16 = u32::from(u16::from_le_bytes(bytes));
                    if (crc & 0xFFFF) != crc16 {
                        self.state = State::Failed(DecompressError::ChecksumMismatch);
                        break 'step Err(DecompressError::ChecksumMismatch);
                    }
                    self.state = State::BlockHeader;
                }

                State::BlockHeader => {
                    let Some(header) = self.try_read_bits(input, &mut in_pos, eof, 3)? else {
                        break 'step Ok(());
                    };
                    self.final_block = (header & 1) != 0;
                    match header >> 1 {
                        0 => {
                            self.align_to_byte();
                            self.state = State::StoredHeader {
                                got: 0,
                                bytes: [0; 4],
                            };
                        }
                        1 => {
                            self.buf.litlen.build_fixed_litlen();
                            self.buf.dist.build_fixed_dist();
                            self.state = State::HuffmanLiterals;
                        }
                        2 => self.state = State::DynamicCounts,
                        _ => {
                            self.state = State::Failed(DecompressError::Invalid);
                            break 'step Err(DecompressError::Invalid);
                        }
                    }
                }

                State::StoredHeader { mut got, mut bytes } => {
                    while (got as usize) < 4 {
                        if let Some(b) = self.try_read_aligned_byte(input, &mut in_pos, eof)? {
                            bytes[got as usize] = b;
                            got += 1;
                        } else {
                            self.state = State::StoredHeader { got, bytes };
                            break 'step Ok(());
                        }
                    }
                    let len = u16::from_le_bytes([bytes[0], bytes[1]]);
                    let nlen = u16::from_le_bytes([bytes[2], bytes[3]]);
                    if len != !nlen {
                        self.state = State::Failed(DecompressError::Invalid);
                        break 'step Err(DecompressError::Invalid);
                    }
                    self.state = State::StoredBody {
                        left: u32::from(len),
                    };
                }

                State::StoredBody { mut left } => {
                    while left > 0 && self.bits_count >= 8 && out_pos < out.len() {
                        let b = (self.bits_buf & 0xFF) as u8;
                        self.bits_buf >>= 8;
                        self.bits_count -= 8;
                        out[out_pos] = b;
                        out_pos += 1;
                        self.push_window_byte(b);
                        left -= 1;
                    }
                    if left > 0 && self.bits_count == 0 {
                        let n = (left as usize)
                            .min(input.len() - in_pos)
                            .min(out.len() - out_pos);
                        if n > 0 {
                            let slice = &input[in_pos..in_pos + n];
                            out[out_pos..out_pos + n].copy_from_slice(slice);
                            self.push_window_slice(slice);
                            in_pos += n;
                            out_pos += n;
                            left -= n as u32;
                        }
                    }
                    if left == 0 {
                        self.finish_block();
                    } else if out_pos == out.len() {
                        self.state = State::StoredBody { left };
                        break 'step Ok(());
                    } else if eof {
                        self.state = State::Failed(DecompressError::Truncated);
                        break 'step Err(DecompressError::Truncated);
                    } else {
                        self.state = State::StoredBody { left };
                        break 'step Ok(());
                    }
                }

                State::DynamicCounts => {
                    let Some(bits) = self.try_read_bits(input, &mut in_pos, eof, 14)? else {
                        break 'step Ok(());
                    };
                    let num_litlen = (bits & 0x1F) as u16 + 257;
                    let num_dist = ((bits >> 5) & 0x1F) as u8 + 1;
                    let num_precode = ((bits >> 10) & 0x0F) as u8 + 4;
                    self.state = State::DynamicPrecode {
                        num_litlen,
                        num_dist,
                        num_precode,
                        idx: 0,
                        lens: [0; NUM_PRECODE_SYMS],
                    };
                }

                State::DynamicPrecode {
                    num_litlen,
                    num_dist,
                    num_precode,
                    mut idx,
                    mut lens,
                } => {
                    while idx < num_precode {
                        let Some(len) = self.try_read_bits(input, &mut in_pos, eof, 3)? else {
                            self.state = State::DynamicPrecode {
                                num_litlen,
                                num_dist,
                                num_precode,
                                idx,
                                lens,
                            };
                            break 'step Ok(());
                        };
                        lens[usize::from(PRECODE_ORDER[usize::from(idx)])] = len as u8;
                        idx += 1;
                    }
                    if let Err(err) = self.buf.precode.build(&lens) {
                        self.state = State::Failed(err);
                        break 'step Err(err);
                    }
                    self.buf.dyn_lens.fill(0);
                    self.state = State::DynamicLengths {
                        num_litlen,
                        num_dist,
                        pos: 0,
                    };
                }

                State::DynamicLengths {
                    num_litlen,
                    num_dist,
                    mut pos,
                } => {
                    let total = usize::from(num_litlen) + usize::from(num_dist);
                    while (pos as usize) < total {
                        let Some(sym) = self.try_decode_precode_entry(input, &mut in_pos, eof)?
                        else {
                            self.state = State::DynamicLengths {
                                num_litlen,
                                num_dist,
                                pos,
                            };
                            break 'step Ok(());
                        };
                        let n = pos as usize;
                        if sym < 16 {
                            self.buf.dyn_lens[n] = sym as u8;
                            pos += 1;
                        } else {
                            let code = (sym >> 8) as usize;
                            let extra = (sym & 0xFF) as usize;
                            if code == 16 && n == 0 {
                                self.state = State::Failed(DecompressError::Invalid);
                                break 'step Err(DecompressError::Invalid);
                            }
                            let run = extra + [3, 3, 11][code - 16];
                            let fill = if code == 16 {
                                self.buf.dyn_lens[n - 1]
                            } else {
                                0
                            };
                            self.buf.dyn_lens[n..n + run].fill(fill);
                            pos += run as u16;
                        }
                    }
                    if (pos as usize) != total {
                        self.state = State::Failed(DecompressError::Invalid);
                        break 'step Err(DecompressError::Invalid);
                    }
                    let nl = usize::from(num_litlen);
                    if let Err(err) = self
                        .buf
                        .dist
                        .build(&self.buf.dyn_lens[nl..total])
                        .and_then(|()| self.buf.litlen.build(&self.buf.dyn_lens[..nl]))
                    {
                        self.state = State::Failed(err);
                        break 'step Err(err);
                    }
                    self.state = State::HuffmanLiterals;
                }

                State::HuffmanLiterals => {
                    // Fast 2-literal loop when enough input & output exist and no partial code
                    // bytes are held from an earlier chunk (`bits_count <= 7`).
                    if self.bits_count <= 7 && input.len() - in_pos >= 8 && out.len() - out_pos >= 2
                    {
                        let fast_exit = self.fast_literals(input, &mut in_pos, out, &mut out_pos);
                        // Give back any whole read-ahead bytes so `bits_count <= 7` holds.
                        while in_pos > 0 && self.bits_count >= 8 {
                            in_pos -= 1;
                            self.bits_count -= 8;
                        }
                        self.bits_buf &= (1u64 << self.bits_count) - 1;
                        match fast_exit {
                            Ok(Some(256)) => {
                                self.finish_block();
                                continue;
                            }
                            Ok(Some(sym)) => {
                                let k = sym as usize - 257;
                                self.state = State::HuffmanLenExtra {
                                    base: LENGTH_BASE[k],
                                    extra: LENGTH_EXTRA[k],
                                };
                                continue;
                            }
                            Ok(None) => {}
                            Err(err) => {
                                self.state = State::Failed(err);
                                break 'step Err(err);
                            }
                        }
                    }

                    if out_pos == out.len() {
                        // Peek whether the next symbol is EOB (256) so we can finish without
                        // requiring an extra output byte when the block is already done.
                        let peek = self.buf.litlen.fast_entry(self.bits_buf);
                        let is_ready_eob = peek >= 0
                            && (peek & 511) == 256
                            && (peek >> 9) > 0
                            && self.bits_count >= (peek >> 9) as u32;
                        if !is_ready_eob {
                            break 'step Ok(());
                        }
                    }

                    let sym = match try_decode(
                        &mut self.bits_buf,
                        &mut self.bits_count,
                        input,
                        &mut in_pos,
                        eof,
                        &self.buf.litlen,
                        true,
                    ) {
                        Ok(Some(sym)) => sym,
                        Ok(None) => break 'step Ok(()),
                        Err(err) => {
                            self.state = State::Failed(err);
                            break 'step Err(err);
                        }
                    };
                    match sym.cmp(&256) {
                        core::cmp::Ordering::Less => {
                            let b = sym as u8;
                            out[out_pos] = b;
                            out_pos += 1;
                            self.push_window_byte(b);
                        }
                        core::cmp::Ordering::Equal => self.finish_block(),
                        core::cmp::Ordering::Greater => {
                            let k = (sym & 511) as usize - 257;
                            self.state = State::HuffmanLenExtra {
                                base: LENGTH_BASE[k],
                                extra: LENGTH_EXTRA[k],
                            };
                        }
                    }
                }

                State::HuffmanLenExtra { base, extra } => {
                    let add = if extra == 0 {
                        0
                    } else {
                        let Some(bits) =
                            self.try_read_bits(input, &mut in_pos, eof, u32::from(extra))?
                        else {
                            break 'step Ok(());
                        };
                        bits as u16
                    };
                    self.state = State::HuffmanDist { len: base + add };
                }

                State::HuffmanDist { len } => {
                    let sym = match try_decode(
                        &mut self.bits_buf,
                        &mut self.bits_count,
                        input,
                        &mut in_pos,
                        eof,
                        &self.buf.dist,
                        true,
                    ) {
                        Ok(Some(sym)) => sym as usize,
                        Ok(None) => break 'step Ok(()),
                        Err(err) => {
                            self.state = State::Failed(err);
                            break 'step Err(err);
                        }
                    };
                    self.state = State::HuffmanDistExtra {
                        len,
                        base: DIST_BASE[sym],
                        extra: DIST_EXTRA[sym],
                    };
                }

                State::HuffmanDistExtra { len, base, extra } => {
                    let add = if extra == 0 {
                        0
                    } else {
                        let Some(bits) =
                            self.try_read_bits(input, &mut in_pos, eof, u32::from(extra))?
                        else {
                            break 'step Ok(());
                        };
                        bits as u16
                    };
                    let dist = base + add;
                    if dist == 0 || usize::from(dist) > self.win_filled {
                        self.state = State::Failed(DecompressError::Invalid);
                        break 'step Err(DecompressError::Invalid);
                    }
                    self.state = State::CopyMatch { dist, left: len };
                }

                State::CopyMatch { dist, mut left } => {
                    if out_pos == out.len() {
                        break 'step Ok(());
                    }
                    let n = usize::from(left).min(out.len() - out_pos);
                    self.emit_match(usize::from(dist), n, &mut out[out_pos..out_pos + n]);
                    out_pos += n;
                    left -= n as u16;
                    if left == 0 {
                        self.state = State::HuffmanLiterals;
                    } else {
                        self.state = State::CopyMatch { dist, left };
                        break 'step Ok(());
                    }
                }

                State::Trailer { mut got, mut bytes } => {
                    // Flush running checksums over everything emitted so far before checking.
                    if checksummed_to < out_pos {
                        self.update_checksums(&out[checksummed_to..out_pos]);
                        checksummed_to = out_pos;
                    }
                    let needed = match self.format {
                        Format::Raw => 0,
                        Format::Zlib => 4,
                        Format::Gzip => 8,
                    };
                    while (got as usize) < needed {
                        if let Some(b) = self.try_read_aligned_byte(input, &mut in_pos, eof)? {
                            bytes[got as usize] = b;
                            got += 1;
                        } else {
                            self.state = State::Trailer { got, bytes };
                            break 'step Ok(());
                        }
                    }
                    match self.format {
                        Format::Raw => {}
                        Format::Zlib => {
                            let expected =
                                u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                            if self.adler32 != expected {
                                self.state = State::Failed(DecompressError::ChecksumMismatch);
                                break 'step Err(DecompressError::ChecksumMismatch);
                            }
                        }
                        Format::Gzip => {
                            let expected_crc =
                                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                            let expected_isize =
                                u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                            if self.crc32 != expected_crc || self.total_out != expected_isize {
                                self.state = State::Failed(DecompressError::ChecksumMismatch);
                                break 'step Err(DecompressError::ChecksumMismatch);
                            }
                        }
                    }
                    self.state = State::Done;
                    break 'step Ok(());
                }
            }
        };

        if checksummed_to < out_pos {
            self.update_checksums(&out[checksummed_to..out_pos]);
        }

        res?;
        Ok(DecompressStep {
            bytes_read: in_pos,
            bytes_written: out_pos,
            finished: matches!(self.state, State::Done),
        })
    }

    #[inline]
    fn update_checksums(&mut self, written: &[u8]) {
        self.total_out = self.total_out.wrapping_add(written.len() as u32);
        match self.format {
            Format::Zlib => self.adler32 = adler32_update(self.adler32, written),
            Format::Gzip => self.crc32 = crc32_update(self.crc32, written),
            Format::Raw => {}
        }
    }

    #[inline]
    fn push_window_byte(&mut self, byte: u8) {
        self.buf.window[self.win_pos] = byte;
        self.win_pos = (self.win_pos + 1) & WIN_MASK;
        if self.win_filled < DICT_SIZE {
            self.win_filled += 1;
        }
    }

    fn push_window_slice(&mut self, bytes: &[u8]) {
        if bytes.len() >= DICT_SIZE {
            let tail = &bytes[bytes.len() - DICT_SIZE..];
            self.buf.window.copy_from_slice(tail);
            self.win_pos = 0;
            self.win_filled = DICT_SIZE;
            return;
        }
        let first = bytes.len().min(DICT_SIZE - self.win_pos);
        self.buf.window[self.win_pos..self.win_pos + first].copy_from_slice(&bytes[..first]);
        let rest = bytes.len() - first;
        if rest > 0 {
            self.buf.window[..rest].copy_from_slice(&bytes[first..]);
        }
        self.win_pos = (self.win_pos + bytes.len()) & WIN_MASK;
        self.win_filled = (self.win_filled + bytes.len()).min(DICT_SIZE);
    }

    #[inline]
    fn emit_match(&mut self, dist: usize, n: usize, target: &mut [u8]) {
        if self.win_pos >= dist && self.win_pos + n <= DICT_SIZE && dist >= n {
            let src = self.win_pos - dist;
            target.copy_from_slice(&self.buf.window[src..src + n]);
            self.buf.window.copy_within(src..src + n, self.win_pos);
            self.win_pos = (self.win_pos + n) & WIN_MASK;
        } else {
            for slot in target {
                let b = self.buf.window[self.win_pos.wrapping_sub(dist) & WIN_MASK];
                *slot = b;
                self.buf.window[self.win_pos] = b;
                self.win_pos = (self.win_pos + 1) & WIN_MASK;
            }
        }
        self.win_filled = (self.win_filled + n).min(DICT_SIZE);
    }

    #[inline]
    fn fast_literals(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        out: &mut [u8],
        out_pos: &mut usize,
    ) -> Result<Option<u32>, DecompressError> {
        while input.len() - *in_pos >= 8 && out.len() - *out_pos >= 2 {
            if self.bits_count < 30 {
                let at = *in_pos;
                let word = u32::from_le_bytes(input[at..at + 4].try_into().unwrap());
                self.bits_buf |= u64::from(word) << self.bits_count;
                *in_pos += 4;
                self.bits_count += 32;
            }
            let (first, len) = self.buf.litlen.lookup(self.bits_buf);
            if len == 0 {
                return Err(DecompressError::Invalid);
            }
            self.bits_buf >>= len;
            self.bits_count -= len;
            if first & 256 != 0 {
                return Ok(Some(first & 511));
            }
            let (second, len) = self.buf.litlen.lookup(self.bits_buf);
            if len == 0 {
                return Err(DecompressError::Invalid);
            }
            self.bits_buf >>= len;
            self.bits_count -= len;
            let b1 = first as u8;
            out[*out_pos] = b1;
            *out_pos += 1;
            self.push_window_byte(b1);
            if second & 256 != 0 {
                return Ok(Some(second & 511));
            }
            let b2 = second as u8;
            out[*out_pos] = b2;
            *out_pos += 1;
            self.push_window_byte(b2);
        }
        Ok(None)
    }

    #[inline]
    fn align_to_byte(&mut self) {
        let skip = self.bits_count & 7;
        self.bits_buf >>= skip;
        self.bits_count -= skip;
    }

    #[inline]
    fn finish_block(&mut self) {
        if self.final_block {
            self.align_to_byte();
            self.state = match self.format {
                Format::Raw => State::Done,
                Format::Zlib | Format::Gzip => State::Trailer {
                    got: 0,
                    bytes: [0; 8],
                },
            };
        } else {
            self.state = State::BlockHeader;
        }
    }

    #[inline]
    fn try_read_bits(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        eof: bool,
        n: u32,
    ) -> Result<Option<u32>, DecompressError> {
        while self.bits_count < n {
            if *in_pos < input.len() {
                self.bits_buf |= u64::from(input[*in_pos]) << self.bits_count;
                *in_pos += 1;
                self.bits_count += 8;
            } else if eof {
                self.state = State::Failed(DecompressError::Truncated);
                return Err(DecompressError::Truncated);
            } else {
                return Ok(None);
            }
        }
        let val = (self.bits_buf & ((1u64 << n) - 1)) as u32;
        self.bits_buf >>= n;
        self.bits_count -= n;
        Ok(Some(val))
    }

    #[inline]
    fn try_read_aligned_byte(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        eof: bool,
    ) -> Result<Option<u8>, DecompressError> {
        if self.bits_count >= 8 {
            let b = (self.bits_buf & 0xFF) as u8;
            self.bits_buf >>= 8;
            self.bits_count -= 8;
            return Ok(Some(b));
        }
        if *in_pos < input.len() {
            let b = input[*in_pos];
            *in_pos += 1;
            Ok(Some(b))
        } else if eof {
            self.state = State::Failed(DecompressError::Truncated);
            Err(DecompressError::Truncated)
        } else {
            Ok(None)
        }
    }

    /// Atomically decodes a precode symbol and (for 16..=18) its extra run-length bits.
    fn try_decode_precode_entry(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        eof: bool,
    ) -> Result<Option<u32>, DecompressError> {
        loop {
            let entry = self.buf.precode.fast_entry(self.bits_buf);
            let sym = (entry & 511) as u32;
            let len = (entry >> 9) as u32;
            if len != 0 {
                let extra_bits = if sym >= 16 {
                    [2u32, 3, 7][sym as usize - 16]
                } else {
                    0
                };
                if self.bits_count >= len + extra_bits {
                    self.bits_buf >>= len;
                    self.bits_count -= len;
                    if sym < 16 {
                        return Ok(Some(sym));
                    }
                    let extra = (self.bits_buf & ((1u64 << extra_bits) - 1)) as u32;
                    self.bits_buf >>= extra_bits;
                    self.bits_count -= extra_bits;
                    return Ok(Some((sym << 8) | extra));
                }
            } else if self.bits_count >= 15 {
                return Ok(Some(0));
            }
            if *in_pos < input.len() {
                self.bits_buf |= u64::from(input[*in_pos]) << self.bits_count;
                *in_pos += 1;
                self.bits_count += 8;
            } else if eof {
                self.state = State::Failed(DecompressError::Truncated);
                return Err(DecompressError::Truncated);
            } else {
                return Ok(None);
            }
        }
    }
}

fn next_gzip_header_state(flg: u8, from_flag: u8, crc: u32) -> State {
    if from_flag == 0x04 && flg & 0x04 != 0 {
        return State::GzipExtraLen {
            flg,
            got: 0,
            bytes: [0; 2],
            crc,
        };
    }
    if (from_flag == 0x04 || from_flag == 0x08) && flg & 0x08 != 0 {
        return State::GzipFName { flg, crc };
    }
    if (from_flag == 0x04 || from_flag == 0x08 || from_flag == 0x10) && flg & 0x10 != 0 {
        return State::GzipComment { flg, crc };
    }
    if flg & 0x02 != 0 {
        return State::GzipHcrc {
            got: 0,
            bytes: [0; 2],
            crc,
        };
    }
    State::BlockHeader
}

#[inline]
fn try_decode(
    bits_buf: &mut u64,
    bits_count: &mut u32,
    input: &[u8],
    in_pos: &mut usize,
    eof: bool,
    table: &Table,
    zero_len_invalid: bool,
) -> Result<Option<u32>, DecompressError> {
    loop {
        let entry = table.fast_entry(*bits_buf);
        if entry >= 0 {
            let len = (entry >> 9) as u32;
            if len != 0 {
                if *bits_count >= len {
                    let sym = (entry & 511) as u32;
                    *bits_buf >>= len;
                    *bits_count -= len;
                    return Ok(Some(sym));
                }
            } else if *bits_count >= 15 {
                if zero_len_invalid {
                    return Err(DecompressError::Invalid);
                }
                return Ok(Some(0));
            }
        } else if *bits_count > FAST_BITS {
            let mut len = FAST_BITS;
            let mut node = entry;
            loop {
                node = table.child(node, *bits_buf, len);
                len += 1;
                if node >= 0 {
                    if *bits_count >= len {
                        let sym = node as u32;
                        *bits_buf >>= len;
                        *bits_count -= len;
                        return Ok(Some(sym));
                    }
                    break;
                }
                if *bits_count <= len {
                    break;
                }
            }
        }
        if *in_pos < input.len() {
            *bits_buf |= u64::from(input[*in_pos]) << *bits_count;
            *in_pos += 1;
            *bits_count += 8;
        } else if eof {
            return Err(DecompressError::Truncated);
        } else {
            return Ok(None);
        }
    }
}
