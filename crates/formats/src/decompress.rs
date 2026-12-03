//! Bounded, pure-Rust decompressors for the stream formats a firmware image commonly carries:
//! xz, standalone LZMA (`.lzma`), bzip2 and Zstandard. Each decoder caps its output at `max_out`
//! bytes (returning `TooLarge` rather than allocating without limit) and never panics on a corrupt
//! or truncated stream. gzip/zlib/zip live in `firmware`; these complete the set.
//!
//! All three backing crates (`lzma-rs`, `bzip2-rs`, `ruzstd`) are pure Rust and build for
//! `wasm32-unknown-unknown`.

use std::io::{self, Read, Write};

/// Why a decode stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DecompressError {
    #[error("the compressed stream is damaged")]
    Corrupt,
    #[error("the compressed stream ends early")]
    Truncated,
    #[error("the output would exceed the size limit")]
    TooLarge,
}

/// A `Write` sink that collects at most `cap` bytes, then refuses the rest. The `exceeded` flag lets
/// the caller tell a size-limit stop from a genuine decode error.
struct CapWrite {
    buf: Vec<u8>,
    cap: usize,
    exceeded: bool,
}

impl CapWrite {
    fn new(cap: usize) -> Self {
        CapWrite { buf: Vec::new(), cap, exceeded: false }
    }
}

impl Write for CapWrite {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.cap {
            self.exceeded = true;
            return Err(io::Error::other("output size limit reached"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn cap_of(max_out: u64) -> usize {
    usize::try_from(max_out).unwrap_or(usize::MAX)
}

/// Read a `Read` source into a `Vec`, capped at `cap` bytes.
fn read_capped(mut src: impl Read, cap: usize) -> Result<Vec<u8>, DecompressError> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match src.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                let slice = chunk.get(..n).unwrap_or(&[]);
                if out.len().saturating_add(slice.len()) > cap {
                    return Err(DecompressError::TooLarge);
                }
                out.extend_from_slice(slice);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(DecompressError::Corrupt),
        }
    }
}

/// Decompress every xz stream, including standard stream padding, within one output budget.
pub fn xz(input: &[u8], max_out: u64) -> Result<Vec<u8>, DecompressError> {
    let ranges = xz_stream_ranges(input, max_out)?;
    let mut out = CapWrite::new(cap_of(max_out));
    for range in ranges.into_iter().rev() {
        let stream = input.get(range).ok_or(DecompressError::Truncated)?;
        let mut cursor = io::Cursor::new(stream);
        match lzma_rs::xz_decompress(&mut cursor, &mut out) {
            Ok(()) => {}
            Err(_) if out.exceeded => return Err(DecompressError::TooLarge),
            Err(lzma_rs::error::Error::HeaderTooShort(_)) => return Err(DecompressError::Truncated),
            Err(_) => return Err(DecompressError::Corrupt),
        }
    }
    Ok(out.buf)
}

/// Decode only the first stream in a SquashFS block; bytes after its footer are not another block.
pub(crate) fn xz_single(input: &[u8], max_out: u64) -> Result<Vec<u8>, DecompressError> {
    let mut out = CapWrite::new(cap_of(max_out));
    let mut cursor = io::Cursor::new(input);
    match lzma_rs::xz_decompress(&mut cursor, &mut out) {
        Ok(()) => Ok(out.buf),
        Err(_) if out.exceeded => Err(DecompressError::TooLarge),
        Err(lzma_rs::error::Error::HeaderTooShort(_)) => Err(DecompressError::Truncated),
        Err(_) => {
            // The decoder requires EOF after the first footer. Recheck its consumed prefix as
            // a complete stream, rather than accepting partial output from a failed decode.
            let end = usize::try_from(cursor.position()).map_err(|_| DecompressError::Corrupt)?;
            if end == 0 || end >= input.len() {
                return Err(DecompressError::Corrupt);
            }
            let prefix = input.get(..end).ok_or(DecompressError::Truncated)?;
            drop(out);
            xz(prefix, max_out)
        }
    }
}

/// Find stream boundaries backwards through their checked footer/index sizes, without
/// repeatedly trying the decoder at candidate magic bytes inside compressed data.
fn xz_stream_ranges(input: &[u8], max_out: u64) -> Result<Vec<std::ops::Range<usize>>, DecompressError> {
    let mut ranges = Vec::new();
    let mut end = input.len();
    let mut declared = 0u64;
    while end > 0 {
        let padded_end = end;
        while end > 0 && input.get(end - 1) == Some(&0) {
            end -= 1;
        }
        if end == 0 || !(padded_end - end).is_multiple_of(4) {
            return Err(DecompressError::Corrupt);
        }
        let footer_at = end.checked_sub(12).ok_or(DecompressError::Truncated)?;
        let footer = input.get(footer_at..end).ok_or(DecompressError::Truncated)?;
        let read = crate::bytes::Reader::new(footer);
        let footer_fields = footer.get(4..10).ok_or(DecompressError::Truncated)?;
        if footer.get(10..) != Some(b"YZ") || read.u32_le(0) != Some(crate::firmware::crc32(footer_fields)) {
            return Err(DecompressError::Corrupt);
        }
        let backward = u64::from(read.u32_le(4).ok_or(DecompressError::Truncated)?);
        let index_len = usize::try_from((backward + 1) * 4).map_err(|_| DecompressError::Corrupt)?;
        let index_at = footer_at.checked_sub(index_len).ok_or(DecompressError::Truncated)?;
        let index = input.get(index_at..footer_at).ok_or(DecompressError::Truncated)?;
        let crc_at = index.len().checked_sub(4).ok_or(DecompressError::Truncated)?;
        let index_read = crate::bytes::Reader::new(index);
        let index_fields = index.get(..crc_at).ok_or(DecompressError::Truncated)?;
        if index.first() != Some(&0) || index_read.u32_le(crc_at) != Some(crate::firmware::crc32(index_fields)) {
            return Err(DecompressError::Corrupt);
        }
        let mut records = index.get(1..crc_at).ok_or(DecompressError::Corrupt)?;
        let count = xz_vli(&mut records)?;
        if count > (records.len() / 2) as u64 {
            return Err(DecompressError::Corrupt);
        }
        let mut block_bytes = 0usize;
        for _ in 0..count {
            let unpadded = xz_vli(&mut records)?;
            if unpadded == 0 {
                return Err(DecompressError::Corrupt);
            }
            let padded = usize::try_from(unpadded.checked_add(3).ok_or(DecompressError::Corrupt)? & !3).map_err(|_| DecompressError::Corrupt)?;
            block_bytes = block_bytes.checked_add(padded).filter(|bytes| *bytes <= index_at).ok_or(DecompressError::Corrupt)?;
            declared = declared.checked_add(xz_vli(&mut records)?).filter(|size| *size <= max_out).ok_or(DecompressError::TooLarge)?;
        }
        if records.len() > 3 || records.iter().any(|&byte| byte != 0) {
            return Err(DecompressError::Corrupt);
        }
        let start = index_at.checked_sub(block_bytes).and_then(|at| at.checked_sub(12)).ok_or(DecompressError::Corrupt)?;
        let magic_end = start.checked_add(6).ok_or(DecompressError::Corrupt)?;
        if input.get(start..magic_end) != Some(b"\xfd7zXZ\0") {
            return Err(DecompressError::Corrupt);
        }
        ranges.push(start..end);
        end = start;
    }
    if ranges.is_empty() {
        return Err(DecompressError::Corrupt);
    }
    Ok(ranges)
}

/// XZ variable-length integers have at most nine bytes and no redundant final zero.
fn xz_vli(input: &mut &[u8]) -> Result<u64, DecompressError> {
    let mut value = 0u64;
    for shift in (0..63).step_by(7) {
        let (&byte, rest) = input.split_first().ok_or(DecompressError::Truncated)?;
        *input = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return if shift != 0 && byte == 0 { Err(DecompressError::Corrupt) } else { Ok(value) };
        }
    }
    Err(DecompressError::Corrupt)
}

/// Decompress a standalone LZMA (`.lzma`, `0x5d` props) stream, producing at most `max_out` bytes.
pub fn lzma(input: &[u8], max_out: u64) -> Result<Vec<u8>, DecompressError> {
    let cap = cap_of(max_out).min(isize::MAX as usize);
    let (header, stream) = input.split_at_checked(13).ok_or(DecompressError::Truncated)?;
    let mut header = <[u8; 13]>::try_from(header).map_err(|_| DecompressError::Truncated)?;
    let declared = u64::from_le_bytes(header[5..13].try_into().map_err(|_| DecompressError::Truncated)?);
    if declared != u64::MAX && declared > cap as u64 {
        return Err(DecompressError::TooLarge);
    }
    // The decoder retains a window before flushing to CapWrite. Bound that window too,
    // so a tiny output budget cannot first grow an arbitrarily large dictionary.
    let dictionary = u32::from_le_bytes(header[1..5].try_into().map_err(|_| DecompressError::Truncated)?);
    let window_limit = u32::try_from(cap).unwrap_or(u32::MAX).max(4096);
    let dictionary = dictionary.max(4096).min(window_limit);
    header[1..5].copy_from_slice(&dictionary.to_le_bytes());
    let options = lzma_rs::decompress::Options { memlimit: Some(dictionary as usize), ..Default::default() };
    let mut out = CapWrite::new(cap);
    let mut cursor = io::Cursor::new(header).chain(io::Cursor::new(stream));
    match lzma_rs::lzma_decompress_with_options(&mut cursor, &mut out, &options) {
        Ok(()) => Ok(out.buf),
        Err(_) if out.exceeded => Err(DecompressError::TooLarge),
        Err(lzma_rs::error::Error::HeaderTooShort(_)) => Err(DecompressError::Truncated),
        Err(_) => Err(DecompressError::Corrupt),
    }
}

/// Decode a complete LZMA piece with properties but no size header, bounding its dictionary and output.
pub(crate) fn lzma_raw_complete(input: &[u8], out_len: u32) -> Result<Vec<u8>, DecompressError> {
    let cap = usize::try_from(out_len).map_err(|_| DecompressError::TooLarge)?;
    if cap > isize::MAX as usize {
        return Err(DecompressError::TooLarge);
    }
    let (properties, stream) = input.split_at_checked(5).ok_or(DecompressError::Truncated)?;
    let [property, d0, d1, d2, d3] = <[u8; 5]>::try_from(properties).map_err(|_| DecompressError::Truncated)?;
    // No match can reach farther back than the entire output. Keep the decoder's minimum window,
    // but avoid oversized dictionary arithmetic on 32-bit targets before its memory limit is checked.
    let dictionary = u32::from_le_bytes([d0, d1, d2, d3]).max(4096).min(out_len.max(4096));
    let [d0, d1, d2, d3] = dictionary.to_le_bytes();
    let properties = [property, d0, d1, d2, d3];
    let decode = |size: Option<u64>| {
        let options =
            lzma_rs::decompress::Options { unpacked_size: lzma_rs::decompress::UnpackedSize::UseProvided(size), memlimit: Some(cap), ..Default::default() };
        let mut out = CapWrite::new(cap);
        let mut cursor = io::Cursor::new(properties).chain(io::Cursor::new(stream));
        match lzma_rs::lzma_decompress_with_options(&mut cursor, &mut out, &options) {
            Ok(()) if cursor.get_ref().1.position() == stream.len() as u64 => Ok(out.buf),
            Ok(()) => Err(DecompressError::Corrupt),
            Err(_) if out.exceeded => Err(DecompressError::TooLarge),
            Err(lzma_rs::error::Error::HeaderTooShort(_)) => Err(DecompressError::Truncated),
            Err(_) => Err(DecompressError::Corrupt),
        }
    };
    let output = decode(None)?;
    if output.len() == cap {
        return Ok(output);
    }
    // A zero range code at EOF can precede the last zero literals in a stream without an end marker.
    // Retry a short result with its known size only after completion succeeded; never recover a failed probe.
    drop(output);
    decode(Some(u64::from(out_len)))
}

/// Decode the property bytes and raw stream of a ZIP method-14 member.
#[cfg(test)]
pub(crate) fn lzma_zip(input: &[u8], expected_size: u64, has_end_marker: bool, max_out: u64) -> Result<Vec<u8>, DecompressError> {
    let cap = cap_of(max_out).min(isize::MAX as usize);
    if expected_size > cap as u64 {
        return Err(DecompressError::TooLarge);
    }
    let (properties, stream) = input.split_at_checked(5).ok_or(DecompressError::Truncated)?;
    let [property, d0, d1, d2, d3] = <[u8; 5]>::try_from(properties).map_err(|_| DecompressError::Truncated)?;
    let window_limit = u32::try_from(cap).unwrap_or(u32::MAX).max(4096);
    let dictionary = u32::from_le_bytes([d0, d1, d2, d3]).max(4096).min(window_limit);
    let [d0, d1, d2, d3] = dictionary.to_le_bytes();
    let properties = [property, d0, d1, d2, d3];
    let size = if has_end_marker { None } else { Some(expected_size) };
    let options = lzma_rs::decompress::Options {
        unpacked_size: lzma_rs::decompress::UnpackedSize::UseProvided(size),
        memlimit: Some(dictionary as usize),
        ..Default::default()
    };
    let mut out = CapWrite::new(cap);
    let mut cursor = io::Cursor::new(properties).chain(io::Cursor::new(stream));
    match lzma_rs::lzma_decompress_with_options(&mut cursor, &mut out, &options) {
        Ok(()) if cursor.get_ref().1.position() == stream.len() as u64 => Ok(out.buf),
        Ok(()) => Err(DecompressError::Corrupt),
        Err(_) if out.exceeded => Err(DecompressError::TooLarge),
        Err(lzma_rs::error::Error::HeaderTooShort(_)) => Err(DecompressError::Truncated),
        Err(_) => Err(DecompressError::Corrupt),
    }
}

/// Most places a following stream's header is tried at before the rest is read as one stream: a
/// real boundary is the first header after a stream, so only hostile input needs more.
const BZIP2_STREAM_TRIES: usize = 8;

/// Decompress every concatenated bzip2 stream (pbzip2 writes one per chunk, and `bzip2 -d` reads
/// them all), producing at most `max_out` bytes in total. The decoder stops at the end of the first
/// stream without saying where it ended; a stream ends on a byte, and the next begins with its
/// header, so each stream is the input up to the next header that decodes whole.
pub fn bzip2(input: &[u8], max_out: u64) -> Result<Vec<u8>, DecompressError> {
    bzip2_streams(input, max_out).map(|(out, _)| out)
}

/// [`bzip2`], also giving where each stream after the first began in `input`, so a scan that found
/// those headers as regions of their own can tell they were read already.
pub fn bzip2_streams(input: &[u8], max_out: u64) -> Result<(Vec<u8>, Vec<usize>), DecompressError> {
    let cap = cap_of(max_out);
    let mut out = Vec::new();
    let mut starts = Vec::new();
    let mut rest = input;
    loop {
        let left = cap.saturating_sub(out.len());
        let stream = bzip2_stream_starts(rest).take(BZIP2_STREAM_TRIES).find_map(|at| {
            let before = rest.get(..at)?;
            // The decoder ignores what follows a stream, so a header only joins on where the
            // stream before it actually ended: separate streams with other data between stay apart.
            if !ends_a_bzip2_stream(before) {
                return None;
            }
            let part = read_capped(bzip2_rs::DecoderReader::new(before), left);
            // A size-limit stop is the answer; a header inside compressed data just doesn't decode.
            if part == Err(DecompressError::TooLarge) { Some((at, part)) } else { part.ok().map(|p| (at, Ok(p))) }
        });
        let Some((at, part)) = stream else {
            // The last stream (or the only one): anything after its end is left alone, as before.
            out.extend(read_capped(bzip2_rs::DecoderReader::new(rest), left)?);
            return Ok((out, starts));
        };
        out.extend(part?);
        rest = rest.get(at..).unwrap_or_default();
        starts.push(input.len() - rest.len());
    }
}

/// `data` ends where a bzip2 stream does: its end-of-stream marker and combined CRC, then up to 7
/// zero bits of padding to the byte.
fn ends_a_bzip2_stream(data: &[u8]) -> bool {
    const END: u128 = 0x1772_4538_5090;
    let Some(tail) = data.len().checked_sub(11).and_then(|from| data.get(from..)) else { return false };
    let bits = tail.iter().fold(0u128, |v, &b| (v << 8) | u128::from(b));
    (0..8).any(|pad| bits & ((1 << pad) - 1) == 0 && (bits >> (pad + 32)) & 0xFFFF_FFFF_FFFF == END)
}

/// Where another bzip2 stream may start after the first byte: `BZh`, a level digit, then a block's
/// or the end-of-stream marker (an empty stream).
fn bzip2_stream_starts(input: &[u8]) -> impl Iterator<Item = usize> + '_ {
    const BLOCK: [u8; 6] = [0x31, 0x41, 0x59, 0x26, 0x53, 0x59];
    const END: [u8; 6] = [0x17, 0x72, 0x45, 0x38, 0x50, 0x90];
    input.windows(10).enumerate().skip(1).filter_map(|(at, w)| {
        let (head, marker) = w.split_at(4);
        (head.starts_with(b"BZh") && (b'1'..=b'9').contains(&head[3]) && (marker == BLOCK || marker == END)).then_some(at)
    })
}

/// Decompress a Zstandard stream, producing at most `max_out` bytes.
pub fn zstd(mut input: &[u8], max_out: u64) -> Result<Vec<u8>, DecompressError> {
    if input.is_empty() {
        return Err(DecompressError::Corrupt);
    }
    let mut out = CapWrite::new(cap_of(max_out));
    while !input.is_empty() {
        if matches!(input.get(..4), Some([0x50..=0x5f, 0x2a, 0x4d, 0x18])) {
            let header = input.get(4..8).and_then(|s| s.try_into().ok()).ok_or(DecompressError::Truncated)?;
            let len = u32::from_le_bytes(header) as usize;
            input = input.get(8..).and_then(|body| body.get(len..)).ok_or(DecompressError::Truncated)?;
            continue;
        }
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(&mut input).map_err(|_| DecompressError::Corrupt)?;
        if io::copy(&mut decoder, &mut out).is_err() {
            return Err(if out.exceeded { DecompressError::TooLarge } else { DecompressError::Corrupt });
        }
    }
    Ok(out.buf)
}

/// Decompress one raw LZ4 block (no frame) that inflates to exactly `out_len` bytes, as Unity
/// bundles store them.
pub fn lz4_block(input: &[u8], out_len: usize) -> Result<Vec<u8>, DecompressError> {
    let out = lz4_block_capped(input, out_len)?;
    if out.len() != out_len {
        return Err(DecompressError::Truncated);
    }
    Ok(out)
}

/// Decode one raw LZ4 block when its output size is an upper bound, as in SquashFS metadata.
pub(crate) fn lz4_block_capped(input: &[u8], out_len: usize) -> Result<Vec<u8>, DecompressError> {
    let mut out = Vec::with_capacity(out_len.min(64 << 20));
    let mut i = 0usize;
    let byte = |i: &mut usize| -> Result<u8, DecompressError> {
        let b = *input.get(*i).ok_or(DecompressError::Truncated)?;
        *i += 1;
        Ok(b)
    };
    // A 4-bit length of 15 continues in the following bytes, 255 at a time.
    let length = |i: &mut usize, base: u8| -> Result<usize, DecompressError> {
        let mut n = usize::from(base);
        if base == 15 {
            loop {
                let b = byte(i)?;
                n = n.checked_add(usize::from(b)).ok_or(DecompressError::Corrupt)?;
                if b != 255 {
                    break;
                }
            }
        }
        Ok(n)
    };
    while i < input.len() {
        let token = byte(&mut i)?;
        let literals = length(&mut i, token >> 4)?;
        let end = i.checked_add(literals).ok_or(DecompressError::Corrupt)?;
        let run = input.get(i..end).ok_or(DecompressError::Truncated)?;
        if out.len() + literals > out_len {
            return Err(DecompressError::TooLarge);
        }
        out.extend_from_slice(run);
        i = end;
        // The last sequence has literals only.
        if i >= input.len() {
            break;
        }
        let offset = usize::from(u16::from_le_bytes([byte(&mut i)?, byte(&mut i)?]));
        if offset == 0 || offset > out.len() {
            return Err(DecompressError::Corrupt);
        }
        let len = length(&mut i, token & 15)?.checked_add(4).ok_or(DecompressError::Corrupt)?;
        if out.len() + len > out_len {
            return Err(DecompressError::TooLarge);
        }
        // Each copied run extends the same repeating pattern, so it can
        // supply the next run even when the match overlaps its destination.
        let start = out.len() - offset;
        let mut remaining = len;
        while remaining > 0 {
            let count = remaining.min(out.len() - start);
            out.extend_from_within(start..start + count);
            remaining -= count;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_anything_testkit::firmware as fx;

    #[test]
    fn lz4_blocks_with_literals_and_overlapping_matches() {
        // "abcabcabcabc!": 3 literals, a 9-byte match 3 back (overlapping), then "!".
        let block = [0x35, b'a', b'b', b'c', 3, 0, 0x10, b'!'];
        assert_eq!(lz4_block(&block, 13).unwrap(), b"abcabcabcabc!");
        // A long literal run uses the extra length bytes.
        let mut long = vec![0xf0, 5]; // 15 + 5 = 20 literals
        long.extend_from_slice(&[b'x'; 20]);
        assert_eq!(lz4_block(&long, 20).unwrap(), [b'x'; 20]);
        assert_eq!(lz4_block(&block, 12), Err(DecompressError::TooLarge));
        assert_eq!(lz4_block(&block, 14), Err(DecompressError::Truncated));
        assert_eq!(lz4_block(&[0x10, b'a', 9, 0], 10), Err(DecompressError::Corrupt), "a match before the start");
        for n in 0..64u8 {
            let junk: Vec<u8> = (0..n).map(|k| k.wrapping_mul(37).wrapping_add(n)).collect();
            let _ = lz4_block(&junk, 100);
        }
    }

    #[test]
    fn long_lz4_matches_repeat_the_entire_offset_pattern() {
        for pattern in [&b"x"[..], &b"abc"[..], &b"01234567"[..]] {
            let mut block = vec![((pattern.len() as u8) << 4) | 15];
            block.extend_from_slice(pattern);
            block.extend_from_slice(&(pattern.len() as u16).to_le_bytes());
            block.extend_from_slice(&[255, 255, 7, 0x50]);
            block.extend_from_slice(b"final");
            let mut expected = pattern.to_vec();
            expected.extend(pattern.iter().copied().cycle().take(19 + 255 + 255 + 7));
            expected.extend_from_slice(b"final");
            assert_eq!(lz4_block(&block, expected.len()).unwrap(), expected);
        }
    }

    #[test]
    fn xz_round_trip() {
        let c = fx::XZ_FIXTURE;
        assert_eq!(xz(c, 1 << 20).unwrap(), fx::XZ_PLAIN);
        // A tiny cap reports TooLarge, never a partial lie.
        assert_eq!(xz(c, 4), Err(DecompressError::TooLarge));
        // Truncation never panics.
        for len in 0..c.len() {
            let _ = xz(&c[..len], 1 << 20);
        }
    }

    #[test]
    fn xz_concatenated_streams_and_padding_share_one_budget() {
        let input = [fx::XZ_FIXTURE, &[0; 4], fx::XZ_FIXTURE, &[0; 8]].concat();
        let expected = [fx::XZ_PLAIN, fx::XZ_PLAIN].concat();
        assert_eq!(xz(&input, expected.len() as u64).unwrap(), expected);
        assert_eq!(xz(&input, expected.len() as u64 - 1), Err(DecompressError::TooLarge));
        let mut empty = Vec::new();
        lzma_rs::xz_compress(&mut io::Cursor::new(b""), &mut empty).unwrap();
        let with_empty = [&empty[..], fx::XZ_FIXTURE, &empty[..]].concat();
        assert_eq!(xz(&with_empty, fx::XZ_PLAIN.len() as u64).unwrap(), fx::XZ_PLAIN);
        assert!(xz(&empty, 0).unwrap().is_empty());
    }

    #[test]
    fn xz_first_stream_ignores_the_tail_and_keeps_its_own_budget() {
        let cap = fx::XZ_PLAIN.len() as u64;
        assert_eq!(xz_single(fx::XZ_FIXTURE, cap).unwrap(), fx::XZ_PLAIN);
        for tail in [fx::XZ_FIXTURE, &fx::XZ_FIXTURE[..13], b"junk", &[0; 4]] {
            let input = [fx::XZ_FIXTURE, tail].concat();
            assert_eq!(xz_single(&input, cap).unwrap(), fx::XZ_PLAIN);
            assert_eq!(xz_single(&input, cap - 1), Err(DecompressError::TooLarge));
        }
        let mut empty = Vec::new();
        lzma_rs::xz_compress(&mut io::Cursor::new(b""), &mut empty).unwrap();
        let input = [&empty[..], fx::XZ_FIXTURE].concat();
        assert!(xz_single(&input, 0).unwrap().is_empty());
    }

    #[test]
    fn xz_first_stream_never_returns_failed_decode_output() {
        for len in 0..fx::XZ_FIXTURE.len() {
            assert!(xz_single(&fx::XZ_FIXTURE[..len], 1024).is_err(), "truncated at {len}");
        }
        for at in [0, 8, fx::XZ_FIXTURE.len() - 13, fx::XZ_FIXTURE.len() - 12, fx::XZ_FIXTURE.len() - 1] {
            let mut input = fx::XZ_FIXTURE.to_vec();
            input[at] ^= 1;
            input.extend_from_slice(fx::XZ_FIXTURE);
            assert!(xz_single(&input, 1024).is_err(), "damaged at {at}");
        }
    }

    #[test]
    fn xz_rejects_incomplete_members_and_nonstandard_padding() {
        for padding in [1, 2, 3, 5] {
            let input = [fx::XZ_FIXTURE, &vec![0; padding]].concat();
            assert!(xz(&input, 1000).is_err());
        }
        assert!(xz(&[&[0; 4][..], fx::XZ_FIXTURE].concat(), 1000).is_err());
        assert!(xz(&[fx::XZ_FIXTURE, b"junk"].concat(), 1000).is_err());
        for missing in 1..fx::XZ_FIXTURE.len() {
            let input = [fx::XZ_FIXTURE, &fx::XZ_FIXTURE[..fx::XZ_FIXTURE.len() - missing]].concat();
            assert!(xz(&input, 1000).is_err(), "missing {missing} bytes");
        }
        for at in [fx::XZ_FIXTURE.len() - 13, fx::XZ_FIXTURE.len() - 12] {
            let mut damaged = fx::XZ_FIXTURE.to_vec();
            damaged[at] ^= 1;
            assert!(xz(&damaged, 1000).is_err());
        }
    }

    #[test]
    fn xz_index_sizes_and_integer_encodings_are_checked() {
        assert_eq!(xz_vli(&mut &[0x80, 0][..]), Err(DecompressError::Corrupt));
        assert_eq!(xz_vli(&mut &[0xff; 10][..]), Err(DecompressError::Corrupt));
        assert_eq!(xz_vli(&mut &[0x81, 1][..]), Ok(129));
        let mut damaged = fx::XZ_FIXTURE.to_vec();
        let footer = damaged.len() - 12;
        let backward = u32::from_le_bytes(damaged[footer + 4..footer + 8].try_into().unwrap());
        let index = footer - (backward as usize + 1) * 4;
        damaged[index + 2] = 0;
        let checksum = crate::firmware::crc32(&damaged[index..footer - 4]);
        damaged[footer - 4..footer].copy_from_slice(&checksum.to_le_bytes());
        assert!(xz(&damaged, 1000).is_err());
    }

    #[test]
    fn lzma_round_trip() {
        let c = fx::LZMA_FIXTURE;
        assert_eq!(lzma(c, 1 << 20).unwrap(), fx::LZMA_PLAIN);
        assert_eq!(lzma(c, 4), Err(DecompressError::TooLarge));
        for len in 0..c.len() {
            let _ = lzma(&c[..len], 1 << 20);
        }
    }

    #[test]
    fn standalone_lzma_checks_declared_sizes_before_decoding() {
        let mut header = [0u8; 13];
        header[0] = 0x5d;
        header[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
        header[5..13].copy_from_slice(&1_000_000_000u64.to_le_bytes());
        assert_eq!(lzma(&header, 64), Err(DecompressError::TooLarge));
        assert_eq!(lzma(&header[..12], 64), Err(DecompressError::Truncated));
        let mut valid = fx::LZMA_FIXTURE.to_vec();
        valid[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(lzma(&valid, fx::LZMA_PLAIN.len() as u64).unwrap(), fx::LZMA_PLAIN);
        assert_eq!(lzma(&valid, 0), Err(DecompressError::TooLarge));
    }

    #[test]
    fn standalone_lzma_stops_before_a_large_window_reaches_a_damaged_tail() {
        let plain = vec![b'a'; 16 * 1024];
        let mut compressed = Vec::new();
        lzma_rs::lzma_compress(&mut io::Cursor::new(&plain), &mut compressed).unwrap();
        compressed.truncate(compressed.len() - 5);
        assert_eq!(lzma(&compressed, 64), Err(DecompressError::TooLarge));
        assert_eq!(lzma(&compressed, plain.len() as u64), Err(DecompressError::Corrupt));
    }

    /// `b"first stream\n"`, `b"second stream\n"` and `b""`, each compressed on its own by Python
    /// 3.13's `bz2.compress`: concatenated as pbzip2 writes them.
    const BZ_FIRST: &str = "425a68393141592653592a045d3800000251800010400023221c002000310030201a62730b4908271e2ee48a70a1205408ba70";
    const BZ_SECOND: &str = "425a683931415926535984529094000005d180001040002e039c0020002200d0d040d0340504bd384f1e1e2ee48a70a12108a52128";
    const BZ_EMPTY: &str = "425a683917724538509000000000";

    /// Every concatenated stream is read, as `bzip2 -d` does, within one output budget; a header
    /// that turns up inside compressed data doesn't cut a stream short.
    #[test]
    fn bzip2_reads_every_concatenated_stream() {
        let hex = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
        let (first, second, empty) = (hex(BZ_FIRST), hex(BZ_SECOND), hex(BZ_EMPTY));
        let joined = [first.clone(), empty.clone(), second.clone(), first.clone()].concat();
        assert_eq!(bzip2(&joined, 1 << 20).unwrap(), b"first stream\nsecond stream\nfirst stream\n");
        assert_eq!(bzip2(&joined, 20), Err(DecompressError::TooLarge), "the budget covers all streams together");
        // A header spliced into the middle of a stream is tried and fails; the damage is still reported.
        let mut fake = fx::BZIP2_FIXTURE.to_vec();
        let mid = fake.len() / 2;
        fake.splice(mid..mid, b"BZh91AY&SY".iter().copied());
        assert!(bzip2(&fake, 1 << 20).is_err(), "a damaged stream is still damaged");
        assert_eq!(bzip2(&[fx::BZIP2_FIXTURE, &second].concat(), 1 << 20).unwrap(), [fx::BZIP2_PLAIN, b"second stream\n"].concat());
        // Two streams with other data between them are separate regions, not one stream.
        let apart = [first.clone(), vec![0; 16], second.clone()].concat();
        assert_eq!(bzip2_streams(&apart, 1 << 20).unwrap(), (b"first stream\n".to_vec(), vec![]));
        let adjacent = [first.clone(), second.clone()].concat();
        assert_eq!(bzip2_streams(&adjacent, 1 << 20).unwrap(), (b"first stream\nsecond stream\n".to_vec(), vec![first.len()]));
    }

    #[test]
    fn bzip2_round_trip() {
        let c = fx::BZIP2_FIXTURE;
        assert_eq!(bzip2(c, 1 << 20).unwrap(), fx::BZIP2_PLAIN);
        assert_eq!(bzip2(c, 2), Err(DecompressError::TooLarge));
        for len in 0..c.len() {
            let _ = bzip2(&c[..len], 1 << 20);
        }
    }

    #[test]
    fn zstd_round_trip() {
        let c = fx::ZSTD_FIXTURE;
        assert_eq!(zstd(c, 1 << 20).unwrap(), fx::ZSTD_PLAIN);
        assert_eq!(zstd(c, 2), Err(DecompressError::TooLarge));
        for len in 0..c.len() {
            let _ = zstd(&c[..len], 1 << 20);
        }
    }

    #[test]
    fn zstandard_members_can_contain_multiple_frames() {
        let frame = fx::ZSTD_FIXTURE;
        let plain = fx::ZSTD_PLAIN;
        let skip = [0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3];
        let input = [frame, &skip, frame].concat();
        let expected = [plain, plain].concat();
        assert_eq!(zstd(&input, expected.len() as u64).unwrap(), expected);
        assert_eq!(zstd(&input, plain.len() as u64), Err(DecompressError::TooLarge));
        assert!(zstd(&[frame, &skip[..9]].concat(), u64::MAX).is_err());
        assert!(zstd(&[frame, &frame[..5]].concat(), u64::MAX).is_err());
    }

    #[test]
    fn garbage_never_panics() {
        for seed in 0..64u64 {
            let n = craft_anything_testkit::noise(seed, 400);
            let _ = xz(&n, 1 << 20);
            let _ = lzma(&n, 1 << 20);
            let _ = bzip2(&n, 1 << 20);
            let _ = zstd(&n, 1 << 20);
        }
    }
}
