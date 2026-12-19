//! Unified pure-Rust decompression helpers for `.gz`/BGZF, `.zst`, `.bz2`, and `.xz`.
//!
//! Shared across main file loading ([`crate::table`]), `stdin` magic-byte detection
//! ([`crate::main`]), external `@file` filter lists ([`crate::expr`]), and dynamic
//! shell-completion header peeking ([`crate::cli`]).

use std::io::{self, BufReader, Cursor, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use flate2::read::{GzDecoder, MultiGzDecoder};
use rayon::prelude::*;

/// Default upper bound on decompressed/loaded input size (4 GiB) to guard against
/// decompression bombs while comfortably covering large tabular/bioinformatics files.
/// Override via `--max-bytes <SIZE>` or `VITAB_MAX_BYTES`.
pub const DEFAULT_MAX_DECOMPRESS_BYTES: usize = 4 * 1024 * 1024 * 1024;

/// Sentinel stored in `MAX_DECOMPRESS_BYTES_OVERRIDE` meaning "not explicitly overridden".
const UNSET_OVERRIDE: usize = 0;

static MAX_DECOMPRESS_BYTES_OVERRIDE: AtomicUsize = AtomicUsize::new(UNSET_OVERRIDE);

/// Parses a human-friendly byte size (`4G`, `512M`, `100MiB`, `65536`, `0`/`unlimited`).
///
/// Returning `usize::MAX` disables the byte cap.
pub fn parse_byte_size(raw: &str) -> Result<usize, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("expected a byte size like '4G', '512M', '1048576', or 'unlimited'".into());
    }
    if trimmed.eq_ignore_ascii_case("unlimited")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed == "0"
    {
        return Ok(usize::MAX);
    }

    let split_idx = trimmed
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (num_str, unit_raw) = trimmed.split_at(split_idx);
    if num_str.is_empty() {
        return Err(format!(
            "invalid byte size '{raw}' (expected e.g. '4G', '512M', '1048576', or 'unlimited')"
        ));
    }
    let base: u128 = num_str.parse().map_err(|_| {
        format!("invalid byte size '{raw}' (number is out of range)")
    })?;
    if base == 0 {
        return Ok(usize::MAX);
    }
    let unit = unit_raw.trim().to_ascii_lowercase();
    let mult: u128 = match unit.as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024_u128 * 1024 * 1024 * 1024,
        _ => {
            return Err(format!(
                "unknown byte size unit '{unit_raw}' in '{raw}' (supported: B, K/KB/KiB, M/MB/MiB, G/GB/GiB, T/TB/TiB, or 'unlimited')"
            ));
        }
    };
    let bytes = base
        .checked_mul(mult)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| format!("byte size '{raw}' overflows platform address space"))?;
    Ok(bytes)
}

/// Overrides the process-wide maximum input/decompression byte limit (use `usize::MAX` for unlimited).
pub fn set_max_decompress_bytes(limit: usize) {
    let stored = if limit == UNSET_OVERRIDE {
        usize::MAX
    } else {
        limit
    };
    MAX_DECOMPRESS_BYTES_OVERRIDE.store(stored, Ordering::Relaxed);
}

/// Returns the active maximum input/decompression byte limit.
///
/// Precedence: explicit [`set_max_decompress_bytes`] (`--max-bytes`) > `VITAB_MAX_BYTES` env var
/// > [`DEFAULT_MAX_DECOMPRESS_BYTES`] (4 GiB).
pub fn max_decompress_bytes() -> usize {
    configured_max_decompress_bytes().unwrap_or(DEFAULT_MAX_DECOMPRESS_BYTES)
}

pub(crate) fn configured_max_decompress_bytes() -> Option<usize> {
    let ov = MAX_DECOMPRESS_BYTES_OVERRIDE.load(Ordering::Relaxed);
    if ov != UNSET_OVERRIDE {
        return Some(ov);
    }
    std::env::var("VITAB_MAX_BYTES").ok().and_then(|val| parse_byte_size(&val).ok())
}

/// Formats a byte count cleanly for human-readable error messages.
pub fn format_byte_limit(limit: usize) -> String {
    const GIB: usize = 1024 * 1024 * 1024;
    const MIB: usize = 1024 * 1024;
    const KIB: usize = 1024;
    if limit.is_multiple_of(GIB) && limit >= GIB {
        format!("{} GiB", limit / GIB)
    } else if limit.is_multiple_of(MIB) && limit >= MIB {
        format!("{} MiB", limit / MIB)
    } else if limit.is_multiple_of(KIB) && limit >= KIB {
        format!("{} KiB", limit / KIB)
    } else {
        format!("{limit} B")
    }
}

/// Supported input compression formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Zstd,
    Bzip2,
    Xz,
}

impl Compression {
    /// Detects compression format from leading file/stream magic bytes (up to 6 bytes).
    pub fn from_magic(prefix: &[u8]) -> Self {
        if prefix.len() >= 2 && prefix[0] == 0x1f && prefix[1] == 0x8b {
            Self::Gzip
        } else if prefix.len() >= 4
            && (prefix[..4] == [0x28, 0xb5, 0x2f, 0xfd]
                || (matches!(prefix[0], 0x50..=0x5f) && prefix[1..4] == [0x2a, 0x4d, 0x18]))
        {
            Self::Zstd
        } else if prefix.len() >= 6
            && prefix[0] == b'B'
            && prefix[1] == b'Z'
            && prefix[2] == b'h'
            && matches!(prefix[3], b'1'..=b'9')
            && (prefix[4..6] == *b"1A" || prefix[4..6] == [0x17, 0x72])
        {
            Self::Bzip2
        } else if prefix.len() >= 6 && prefix[..6] == [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00] {
            Self::Xz
        } else {
            Self::None
        }
    }

    /// Detects compression format from a file path extension (case-insensitive).
    pub fn from_path(path: &Path) -> Self {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return Self::None;
        };
        if ext.eq_ignore_ascii_case("gz") || ext.eq_ignore_ascii_case("bgz") {
            Self::Gzip
        } else if ext.eq_ignore_ascii_case("zst") || ext.eq_ignore_ascii_case("zstd") {
            Self::Zstd
        } else if ext.eq_ignore_ascii_case("bz2") {
            Self::Bzip2
        } else if ext.eq_ignore_ascii_case("xz") {
            Self::Xz
        } else {
            Self::None
        }
    }
}

/// Strips one known compression extension (`.gz`, `.bgz`, `.zst`, `.zstd`, `.bz2`, `.xz`)
/// from a lowercase file name so underlying format extensions (`.csv`, `.vcf`, `.gff3`, ...)
/// can be inspected uniformly.
pub fn strip_compression_ext(name_lower: &str) -> &str {
    for ext in [".gz", ".bgz", ".zst", ".zstd", ".bz2", ".xz"] {
        if let Some(stripped) = name_lower.strip_suffix(ext) {
            return stripped;
        }
    }
    name_lower
}

/// Peeks up to 6 bytes from `reader` (handling short/interrupted reads) and returns the
/// peeked prefix alongside the detected [`Compression`].
pub fn peek_compression<R: Read>(reader: &mut R) -> io::Result<(Vec<u8>, Compression)> {
    let mut magic = [0u8; 6];
    let mut filled = 0usize;
    while filled < magic.len() {
        match reader.read(&mut magic[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let prefix = magic[..filled].to_vec();
    let comp = Compression::from_magic(&prefix);
    Ok((prefix, comp))
}

/// Small fixed-prefix reader used by [`MultiZstdDecoder`] to inspect 4-byte frame magic
/// reliably even when the underlying stream returns 1–3 bytes per read.
struct PrependReader<R> {
    prefix: [u8; 4],
    pos: usize,
    len: usize,
    inner: R,
}

impl<R: Read> PrependReader<R> {
    fn new(inner: R) -> Self {
        Self {
            prefix: [0; 4],
            pos: 0,
            len: 0,
            inner,
        }
    }

    fn prepend(&mut self, bytes: &[u8]) {
        debug_assert!(self.pos == self.len);
        self.prefix[..bytes.len()].copy_from_slice(bytes);
        self.pos = 0;
        self.len = bytes.len();
    }

    fn read_up_to_4(&mut self) -> io::Result<([u8; 4], usize)> {
        let mut out = [0u8; 4];
        let mut filled = 0usize;
        while filled < 4 {
            match self.read(&mut out[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok((out, filled))
    }
}

impl<R: Read> Read for PrependReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.len {
            let n = (self.len - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        loop {
            match self.inner.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

/// Multi-frame Zstandard reader that handles concatenated frames, empty frames, and skippable
/// frames (`0x184D2A50..=0x184D2A5F`) without dropping trailing frames.
struct MultiZstdDecoder<R: Read> {
    state: ZstdState<PrependReader<R>>,
}

enum ZstdState<R: Read> {
    Idle(R),
    Active(Box<ruzstd::decoding::StreamingDecoder<R, ruzstd::decoding::FrameDecoder>>),
    Done,
}

impl<R: Read> MultiZstdDecoder<R> {
    fn new(reader: R) -> Self {
        Self {
            state: ZstdState::Idle(PrependReader::new(reader)),
        }
    }
}

impl<R: Read> Read for MultiZstdDecoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            match std::mem::replace(&mut self.state, ZstdState::Done) {
                ZstdState::Done => return Ok(0),
                ZstdState::Active(mut dec) => match dec.read(buf) {
                    Ok(0) => {
                        self.state = ZstdState::Idle(dec.into_inner());
                    }
                    Ok(n) => {
                        self.state = ZstdState::Active(dec);
                        return Ok(n);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        self.state = ZstdState::Active(dec);
                        continue;
                    }
                    Err(e) => return Err(e),
                },
                ZstdState::Idle(mut reader) => {
                    let (magic, filled) = reader.read_up_to_4()?;
                    if filled == 0 {
                        return Ok(0);
                    }
                    // Handle Zstd skippable frames: 4-byte magic (0x184D2A50..=0x184D2A5F LE)
                    // followed by 4-byte LE payload size.
                    if filled == 4
                        && matches!(magic[0], 0x50..=0x5f)
                        && magic[1..4] == [0x2a, 0x4d, 0x18]
                    {
                        let mut size_buf = [0u8; 4];
                        reader.read_exact(&mut size_buf)?;
                        let skip_len = u32::from_le_bytes(size_buf) as u64;
                        let skipped = io::copy(&mut (&mut reader).take(skip_len), &mut io::sink())?;
                        if skipped < skip_len {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "truncated zstd skippable frame",
                            ));
                        }
                        self.state = ZstdState::Idle(reader);
                        continue;
                    }
                    reader.prepend(&magic[..filled]);
                    let dec = ruzstd::decoding::StreamingDecoder::new(reader)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                    self.state = ZstdState::Active(Box::new(dec));
                }
            }
        }
    }
}

const BZ2_BLOCK_MAGIC: [u8; 6] = [0x31, 0x41, 0x59, 0x26, 0x53, 0x59]; // 1AY&SY
const BZ2_EOS_MAGIC_BYTES: [u8; 6] = [0x17, 0x72, 0x45, 0x38, 0x50, 0x90];
const BZ2_EOS_MAGIC_U64: u64 = 0x1772_4538_5090;

fn is_bzip2_stream_start(slice: &[u8]) -> bool {
    slice.len() >= 10
        && slice[0] == b'B'
        && slice[1] == b'Z'
        && slice[2] == b'h'
        && matches!(slice[3], b'1'..=b'9')
        && (slice[4..10] == BZ2_BLOCK_MAGIC || slice[4..10] == BZ2_EOS_MAGIC_BYTES)
}

/// Checks whether the 10–11 bytes immediately preceding a candidate bzip2 stream header contain
/// the bit-aligned 48-bit end-of-stream magic (`0x177245385090`), 32-bit combined CRC, and
/// `0..=7` zero padding bits to the byte boundary.
fn has_preceding_bzip2_eos(prev_tail: &[u8], chunk_prefix: &[u8]) -> bool {
    let avail = prev_tail.len() + chunk_prefix.len();
    if avail < 10 {
        return false;
    }
    let n = avail.min(11);
    let mut tail = [0u8; 11];
    let from_chunk = chunk_prefix.len().min(n);
    let from_prev = n - from_chunk;
    if from_prev > 0 {
        tail[..from_prev].copy_from_slice(&prev_tail[prev_tail.len() - from_prev..]);
    }
    if from_chunk > 0 {
        tail[from_prev..n].copy_from_slice(&chunk_prefix[chunk_prefix.len() - from_chunk..]);
    }

    // p = 0: byte-aligned EOS magic immediately followed by 4-byte CRC.
    if tail[n - 10..n - 4] == BZ2_EOS_MAGIC_BYTES {
        return true;
    }

    // p in 1..=7: p trailing zero bits in last byte, 32-bit CRC, and 48-bit EOS magic
    // spanning the 7 bytes tail[0..7] shifted right by p bits.
    if n == 11 {
        let last = tail[10];
        let mut val56: u64 = 0;
        for &b in &tail[..7] {
            val56 = (val56 << 8) | u64::from(b);
        }
        for p in 1u32..8 {
            let pad_mask = (1u8 << p) - 1;
            if (last & pad_mask) == 0 && ((val56 >> p) & 0xFFFF_FFFF_FFFF) == BZ2_EOS_MAGIC_U64 {
                return true;
            }
        }
    }
    false
}

struct Bzip2SegmentSource<R: Read> {
    reader: R,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    scanned_to: usize,
    upstream_eof: bool,
    segment_end: Option<usize>,
    stream_offset: usize,
    prev_tail: [u8; 11],
    prev_tail_len: usize,
}

impl<R: Read> Bzip2SegmentSource<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buf: vec![0u8; 64 * 1024],
            pos: 0,
            len: 0,
            scanned_to: 0,
            upstream_eof: false,
            segment_end: None,
            stream_offset: 0,
            prev_tail: [0u8; 11],
            prev_tail_len: 0,
        }
    }

    fn record_tail(&mut self, slice: &[u8]) {
        if slice.len() >= 11 {
            self.prev_tail.copy_from_slice(&slice[slice.len() - 11..]);
            self.prev_tail_len = 11;
        } else if !slice.is_empty() {
            let keep = (self.prev_tail_len + slice.len()).min(11);
            let keep_old = keep - slice.len();
            if keep_old > 0 && self.prev_tail_len > keep_old {
                self.prev_tail
                    .copy_within(self.prev_tail_len - keep_old..self.prev_tail_len, 0);
            }
            self.prev_tail[keep_old..keep].copy_from_slice(slice);
            self.prev_tail_len = keep;
        }
    }

    fn refill(&mut self) -> io::Result<usize> {
        let rem = self.len - self.pos;
        if self.pos > 0 && rem > 0 {
            self.buf.copy_within(self.pos..self.len, 0);
        }
        self.scanned_to = self.scanned_to.saturating_sub(self.pos);
        self.pos = 0;
        self.len = rem;
        if self.len == self.buf.len() {
            self.buf.resize(self.buf.len() * 2, 0);
        }
        loop {
            match self.reader.read(&mut self.buf[self.len..]) {
                Ok(0) => {
                    self.upstream_eof = true;
                    return Ok(0);
                }
                Ok(n) => {
                    self.len += n;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn advance_to_next_segment(&mut self) -> io::Result<bool> {
        if let Some(end) = self.segment_end.take() {
            self.pos = end;
            self.scanned_to = end;
            self.stream_offset = 0;
            self.prev_tail_len = 0;
            return Ok(true);
        }
        while !self.upstream_eof && (self.len - self.pos) < 10 {
            if self.refill()? == 0 {
                break;
            }
        }
        if (self.len - self.pos) >= 10 && is_bzip2_stream_start(&self.buf[self.pos..self.len]) {
            self.scanned_to = self.pos;
            self.stream_offset = 0;
            self.prev_tail_len = 0;
            return Ok(true);
        }
        Ok(false)
    }
}

impl<R: Read> Read for Bzip2SegmentSource<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(end) = self.segment_end {
                if self.pos >= end {
                    return Ok(0);
                }
                let n = (end - self.pos).min(out.len());
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                let slice_end = self.pos + n;
                let mut tmp = [0u8; 11];
                let tail_n = n.min(11);
                tmp[..tail_n].copy_from_slice(&self.buf[slice_end - tail_n..slice_end]);
                self.record_tail(&tmp[..tail_n]);
                self.pos = slice_end;
                self.stream_offset += n;
                return Ok(n);
            }

            // Every valid bzip2 stream is at least 14 bytes (4B header + 6B EOS magic + 4B CRC).
            let min_k = if self.stream_offset < 14 {
                self.pos + (14 - self.stream_offset)
            } else {
                self.pos
            };
            let scan_start = min_k.max(self.scanned_to);
            if self.len >= 10 && scan_start <= self.len - 10 {
                let scan_end = self.len - 9; // exclusive bound for start byte `b'B'`
                let mut cursor = scan_start;
                while cursor < scan_end {
                    let Some(rel) = memchr::memchr(b'B', &self.buf[cursor..scan_end]) else {
                        break;
                    };
                    let k = cursor + rel;
                    if is_bzip2_stream_start(&self.buf[k..k + 10])
                        && has_preceding_bzip2_eos(
                            &self.prev_tail[..self.prev_tail_len],
                            &self.buf[self.pos..k],
                        )
                    {
                        self.segment_end = Some(k);
                        break;
                    }
                    cursor = k + 1;
                }
                self.scanned_to = scan_end;
                if self.segment_end.is_some() {
                    continue;
                }
            }

            // Hold back 10 bytes until upstream EOF so a 10-byte next-stream header straddling
            // chunk boundaries is always scanned before the last byte of the current stream is
            // yielded to the decoder.
            let avail_end = if self.upstream_eof {
                self.len
            } else {
                self.len.saturating_sub(10)
            };
            if avail_end > self.pos {
                let n = (avail_end - self.pos).min(out.len());
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                let slice_end = self.pos + n;
                let mut tmp = [0u8; 11];
                let tail_n = n.min(11);
                tmp[..tail_n].copy_from_slice(&self.buf[slice_end - tail_n..slice_end]);
                self.record_tail(&tmp[..tail_n]);
                self.pos = slice_end;
                self.stream_offset += n;
                return Ok(n);
            }

            if self.upstream_eof {
                return Ok(0);
            }
            self.refill()?;
        }
    }
}

/// Multi-stream Bzip2 reader built on `bzip2_rs::decoder::Decoder` + [`Bzip2SegmentSource`] so
/// concatenated streams (e.g. `pbzip2`, `lbzip2`, `cat a.bz2 b.bz2`) are decoded completely.
struct MultiBzip2Decoder<R: Read> {
    source: Bzip2SegmentSource<R>,
    decoder: bzip2_rs::decoder::Decoder,
    done: bool,
}

impl<R: Read> MultiBzip2Decoder<R> {
    fn new(reader: R) -> Self {
        Self {
            source: Bzip2SegmentSource::new(reader),
            decoder: bzip2_rs::decoder::Decoder::new(),
            done: false,
        }
    }
}

impl<R: Read> Read for MultiBzip2Decoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use bzip2_rs::decoder::{ReadState, WriteState};
        if buf.is_empty() || self.done {
            return Ok(0);
        }
        let mut zero_reads: u8 = 0;
        let mut tmp_buf = [0u8; 32 * 1024];
        loop {
            match self
                .decoder
                .read(buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?
            {
                ReadState::NeedsWrite(space) => {
                    let cap = space.min(tmp_buf.len());
                    let read = self.source.read(&mut tmp_buf[..cap])?;
                    if read == 0 {
                        // bzip2-rs requires at most 2 consecutive zero-byte flushes before Eof
                        // (1st flushes the final block, 2nd transitions into ReadState::Eof).
                        // A 3rd consecutive zero read proves the stream is empty or truncated.
                        if zero_reads >= 2 {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "empty or truncated bzip2 stream",
                            ));
                        }
                        zero_reads += 1;
                    } else {
                        zero_reads = 0;
                    }
                    match self
                        .decoder
                        .write(&tmp_buf[..read])
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?
                    {
                        WriteState::NeedsRead => {}
                        WriteState::Written(written) => debug_assert_eq!(written, read),
                    }
                }
                ReadState::Read(n) => return Ok(n),
                ReadState::Eof => {
                    if self.source.advance_to_next_segment()? {
                        self.decoder = bzip2_rs::decoder::Decoder::new();
                        zero_reads = 0;
                        continue;
                    }
                    self.done = true;
                    return Ok(0);
                }
            }
        }
    }
}

/// Attempts to parse `bytes` as a sequence of BGZF (SAMtools/htslib blocked gzip) blocks
/// and decompress all blocks in parallel via `rayon` into a single exact-sized `Vec<u8>`.
///
/// Returns `None` if `bytes` is not valid BGZF (e.g., regular single-stream `.gz`) so the
/// caller seamlessly falls back to sequential `MultiGzDecoder`.
pub fn try_decompress_bgzf_parallel(
    bytes: &[u8],
    max_bytes: usize,
) -> Option<io::Result<Vec<u8>>> {
    if bytes.len() < 26 || bytes[0] != 0x1f || bytes[1] != 0x8b || (bytes[3] & 0x04) == 0 {
        return None;
    }

    // Walk BGZF block boundaries (RFC 1952 + BGZF `BC` subfield: SI1='B', SI2='C', SLEN=2, BSIZE=u16).
    let mut blocks: Vec<(usize, usize, usize)> = Vec::new(); // (start, end, isize)
    let mut offset = 0usize;
    let mut total_uncompressed = 0usize;
    while offset < bytes.len() {
        if offset + 18 > bytes.len() {
            return None;
        }
        let b = &bytes[offset..];
        if b[0] != 0x1f || b[1] != 0x8b || b[2] != 8 || (b[3] & 0x04) == 0 {
            return None;
        }
        let xlen = u16::from_le_bytes([b[10], b[11]]) as usize;
        if offset + 12 + xlen > bytes.len() {
            return None;
        }
        // Locate `BC` subfield inside FEXTRA
        let extra = &b[12..12 + xlen];
        let mut ex = 0usize;
        let mut bsize_opt = None;
        while ex + 4 <= extra.len() {
            let si1 = extra[ex];
            let si2 = extra[ex + 1];
            let slen = u16::from_le_bytes([extra[ex + 2], extra[ex + 3]]) as usize;
            if ex + 4 + slen > extra.len() {
                return None;
            }
            if si1 == b'B' && si2 == b'C' && slen == 2 {
                bsize_opt = Some(u16::from_le_bytes([extra[ex + 4], extra[ex + 5]]) as usize + 1);
                break;
            }
            ex += 4 + slen;
        }
        let bsize = bsize_opt?;
        if bsize < 26 || offset + bsize > bytes.len() {
            return None;
        }
        let end = offset + bsize;
        let isize_val =
            u32::from_le_bytes([bytes[end - 4], bytes[end - 3], bytes[end - 2], bytes[end - 1]])
                as usize;
        // BGZF blocks have uncompressed size <= 65536 bytes.
        if isize_val > 65_536 {
            return None;
        }
        total_uncompressed = total_uncompressed.saturating_add(isize_val);
        if max_bytes != usize::MAX && total_uncompressed > max_bytes {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "input exceeds maximum decompressed size limit of {} (pass --max-bytes <SIZE> or --max-bytes unlimited / VITAB_MAX_BYTES to override)",
                    format_byte_limit(max_bytes)
                ),
            )));
        }
        blocks.push((offset, end, isize_val));
        offset = end;
    }

    // Only parallelize when there are enough BGZF blocks to amortize Rayon scheduling.
    if blocks.len() < 4 {
        return None;
    }

    let chunks_res: io::Result<Vec<Vec<u8>>> = blocks
        .par_iter()
        .map(|&(start, end, expected)| {
            let dec = GzDecoder::new(&bytes[start..end]);
            let mut chunk = Vec::with_capacity(expected);
            dec.take(expected as u64 + 1).read_to_end(&mut chunk)?;
            if chunk.len() != expected {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid BGZF block size"));
            }
            Ok(chunk)
        })
        .collect();
    let chunks = match chunks_res {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };
    let actual_total: usize = chunks.iter().map(Vec::len).sum();
    if max_bytes != usize::MAX && actual_total > max_bytes {
        return Some(Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "input exceeds maximum decompressed size limit of {} (pass --max-bytes <SIZE> or --max-bytes unlimited / VITAB_MAX_BYTES to override)",
                format_byte_limit(max_bytes)
            ),
        )));
    }
    let mut out = Vec::with_capacity(actual_total);
    for c in chunks {
        out.extend_from_slice(&c);
    }
    Some(Ok(out))
}

/// Detects binary BAM (`BAM\x01`) or CRAM (`CRAM` + supported major/minor version) magic
/// in decompressed bytes.
pub fn detect_binary_alignment_magic(prefix: &[u8]) -> Option<&'static str> {
    if prefix.starts_with(b"BAM\x01") {
        return Some("Convert BAM/CRAM first with samtools view -h");
    }
    if prefix.starts_with(b"CRAM") && matches!(prefix.get(4..6), Some([1..=4, 0..=1])) {
        return Some("Convert BAM/CRAM first with samtools view -h");
    }
    None
}

/// Peeks the first decompressed bytes of a BGZF/gzip slice to reject binary BAM/CRAM
/// before spinning up parallel full-file BGZF decompression.
pub fn peek_bgzf_binary_alignment_magic(bytes: &[u8]) -> Option<&'static str> {
    let prefix = decompress_prefix(bytes, Compression::Gzip, 6).ok()?;
    detect_binary_alignment_magic(&prefix)
}

fn read_prefix_exact_or_eof<R: Read>(reader: &mut R, limit: usize) -> io::Result<Vec<u8>> {
    let mut prefix = Vec::with_capacity(limit);
    let mut scratch = [0u8; 6];
    while prefix.len() < limit {
        let want = (limit - prefix.len()).min(scratch.len());
        match reader.read(&mut scratch[..want]) {
            Ok(0) => break,
            Ok(n) => prefix.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(prefix)
}

fn drain_checked_stream<R: Read>(mut reader: R, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut bounded = BoundedReader {
        inner: &mut reader,
        read_so_far: 0,
        limit: max_bytes,
    };
    // Only peek up to min(6, max_bytes) bytes first so BAM/CRAM magic is rejected without
    // reading the rest of the stream or exceeding tight `--max-bytes` limits.
    let peek_len = 6usize.min(max_bytes);
    let mut out = if peek_len > 0 {
        read_prefix_exact_or_eof(&mut bounded, peek_len)?
    } else {
        Vec::new()
    };
    if let Some(msg) = detect_binary_alignment_magic(&out) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
    }
    if out.len() < peek_len {
        return Ok(out);
    }
    let mut chunk = [0u8; 8192];
    loop {
        match bounded.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Decompresses `reader` up to `max_bytes`, rejecting BAM/CRAM binary streams as soon as
/// the first 4–6 decompressed bytes arrive (without reopening the decoder or reading the
/// rest of the stream for plain, gzip/BGZF, zstd, and bzip2 inputs).
pub fn decompress_to_vec_with_early_check<R: Read>(
    reader: R,
    compression: Compression,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    match compression {
        Compression::None => drain_checked_stream(reader, max_bytes),
        Compression::Gzip => drain_checked_stream(MultiGzDecoder::new(reader), max_bytes),
        Compression::Zstd => drain_checked_stream(
            MultiZstdDecoder::new(BufReader::with_capacity(8192, reader)),
            max_bytes,
        ),
        Compression::Bzip2 => drain_checked_stream(
            MultiBzip2Decoder::new(BufReader::with_capacity(8192, reader)),
            max_bytes,
        ),
        Compression::Xz => {
            let out = decompress_to_vec_limited(reader, compression, max_bytes)?;
            if let Some(msg) = detect_binary_alignment_magic(&out) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
            }
            Ok(out)
        }
    }
}

/// Decompresses all bytes (including concatenated Gzip, Zstandard and Bzip2 streams) from
/// `reader` using `compression`, enforcing the active [`max_decompress_bytes`] safety limit.
pub fn decompress_to_vec<R: Read>(reader: R, compression: Compression) -> io::Result<Vec<u8>> {
    decompress_to_vec_limited(reader, compression, max_decompress_bytes())
}

/// Decompresses all bytes from `reader` using `compression`, failing cleanly if the expanded
/// payload exceeds `max_bytes` (pass `usize::MAX` for unlimited).
pub fn decompress_to_vec_limited<R: Read>(
    mut reader: R,
    compression: Compression,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let check_limit = |len: usize| -> io::Result<()> {
        if max_bytes != usize::MAX && len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "input exceeds maximum decompressed size limit of {} (pass --max-bytes <SIZE> or --max-bytes unlimited / VITAB_MAX_BYTES to override)",
                    format_byte_limit(max_bytes)
                ),
            ));
        }
        Ok(())
    };
    let read_cap = if max_bytes == usize::MAX {
        u64::MAX
    } else {
        (max_bytes as u64).saturating_add(1)
    };
    match compression {
        Compression::None => {
            if max_bytes == usize::MAX {
                reader.read_to_end(&mut out)?;
            } else {
                reader.take(read_cap).read_to_end(&mut out)?;
                check_limit(out.len())?;
            }
        }
        Compression::Gzip => {
            let dec = MultiGzDecoder::new(reader);
            dec.take(read_cap).read_to_end(&mut out)?;
            check_limit(out.len())?;
        }
        Compression::Zstd => {
            let dec = MultiZstdDecoder::new(BufReader::with_capacity(256 * 1024, reader));
            dec.take(read_cap).read_to_end(&mut out)?;
            check_limit(out.len())?;
        }
        Compression::Bzip2 => {
            let dec = MultiBzip2Decoder::new(BufReader::with_capacity(256 * 1024, reader));
            dec.take(read_cap).read_to_end(&mut out)?;
            check_limit(out.len())?;
        }
        Compression::Xz => {
            let mut br = BufReader::with_capacity(256 * 1024, reader);
            if max_bytes == usize::MAX {
                lzma_rs::xz_decompress(&mut br, &mut out).map_err(xz_decode_error)?;
            } else {
                let mut lw = LimitWriter {
                    buf: Vec::new(),
                    limit: max_bytes.saturating_add(1),
                };
                match lzma_rs::xz_decompress(&mut br, &mut lw) {
                    Ok(()) => {}
                    Err(_) if lw.buf.len() > max_bytes => {
                        check_limit(lw.buf.len())?;
                    }
                    Err(e) => {
                        return Err(xz_decode_error(e));
                    }
                }
                check_limit(lw.buf.len())?;
                out = lw.buf;
            }
        }
    }
    Ok(out)
}

fn xz_decode_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{error} (only single-stream XZ is supported)"))
}

struct LimitWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl Write for LimitWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.buf.len());
        if remaining == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "prefix limit reached",
            ));
        }
        let take = data.len().min(remaining);
        self.buf.extend_from_slice(&data[..take]);
        if take < data.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "prefix limit reached",
            ));
        }
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Decompresses at most `max_bytes` from `reader` (used by fast shell-completion header peeking).
pub fn decompress_prefix<R: Read>(
    reader: R,
    compression: Compression,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    if max_bytes == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(max_bytes.min(8192));
    match compression {
        Compression::None => {
            reader.take(max_bytes as u64).read_to_end(&mut out)?;
        }
        Compression::Gzip => {
            MultiGzDecoder::new(reader)
                .take(max_bytes as u64)
                .read_to_end(&mut out)?;
        }
        Compression::Zstd => {
            MultiZstdDecoder::new(BufReader::new(reader))
                .take(max_bytes as u64)
                .read_to_end(&mut out)?;
        }
        Compression::Bzip2 => {
            MultiBzip2Decoder::new(BufReader::new(reader))
                .take(max_bytes as u64)
                .read_to_end(&mut out)?;
        }
        Compression::Xz => {
            let mut br = BufReader::new(reader);
            let mut lw = LimitWriter {
                buf: Vec::with_capacity(max_bytes.min(8192)),
                limit: max_bytes,
            };
            match lzma_rs::xz_decompress(&mut br, &mut lw) {
                Ok(()) => {}
                Err(_) if lw.buf.len() >= max_bytes => {}
                Err(e) => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
                }
            }
            out = lw.buf;
        }
    }
    Ok(out)
}

/// Wraps any [`Read`] stream to enforce a maximum byte limit without buffering the entire stream.
struct BoundedReader<R> {
    inner: R,
    read_so_far: usize,
    limit: usize,
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.limit == usize::MAX || buf.is_empty() {
            return self.inner.read(buf);
        }
        let remaining_plus_one = self
            .limit
            .saturating_sub(self.read_so_far)
            .saturating_add(1);
        let capped_len = buf.len().min(remaining_plus_one);
        let n = self.inner.read(&mut buf[..capped_len])?;
        self.read_so_far = self.read_so_far.saturating_add(n);
        if self.read_so_far > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "input exceeds maximum decompressed size limit of {} (pass --max-bytes <SIZE> or --max-bytes unlimited / VITAB_MAX_BYTES to override)",
                    format_byte_limit(self.limit)
                ),
            ));
        }
        Ok(n)
    }
}

/// Opens a boxed [`Read`] stream that transparently decompresses `reader` based on magic bytes
/// (falling back to `fallback_path` extension when magic bytes are not recognized).
pub fn open_decompressed_reader<R: Read + 'static>(
    mut reader: R,
    fallback_path: Option<&Path>,
) -> io::Result<Box<dyn Read>> {
    let (prefix, magic) = peek_compression(&mut reader)?;
    let comp = if magic != Compression::None {
        magic
    } else if !prefix.is_empty() {
        fallback_path
            .map(Compression::from_path)
            .unwrap_or(Compression::None)
    } else {
        Compression::None
    };
    let limit = max_decompress_bytes();
    let chained = Cursor::new(prefix).chain(reader);
    match comp {
        Compression::None => Ok(Box::new(BoundedReader {
            inner: chained,
            read_so_far: 0,
            limit,
        })),
        Compression::Gzip => Ok(Box::new(BoundedReader {
            inner: MultiGzDecoder::new(chained),
            read_so_far: 0,
            limit,
        })),
        Compression::Zstd => Ok(Box::new(BoundedReader {
            inner: MultiZstdDecoder::new(BufReader::new(chained)),
            read_so_far: 0,
            limit,
        })),
        Compression::Bzip2 => Ok(Box::new(BoundedReader {
            inner: MultiBzip2Decoder::new(BufReader::new(chained)),
            read_so_far: 0,
            limit,
        })),
        Compression::Xz => {
            let data = decompress_to_vec_limited(chained, comp, limit)?;
            Ok(Box::new(Cursor::new(data)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;

    #[test]
    fn detects_magic_bytes_and_strips_extensions() {
        assert_eq!(Compression::from_magic(&[0x1f, 0x8b, 0x08]), Compression::Gzip);
        assert_eq!(
            Compression::from_magic(&[0x28, 0xb5, 0x2f, 0xfd, 0x00]),
            Compression::Zstd
        );
        assert_eq!(Compression::from_magic(b"BZh91AY"), Compression::Bzip2);
        assert_eq!(
            Compression::from_magic(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]),
            Compression::Xz
        );
        assert_eq!(Compression::from_magic(b"gene\tval\n"), Compression::None);

        assert_eq!(strip_compression_ext("data.csv.zst"), "data.csv");
        assert_eq!(strip_compression_ext("var.vcf.bz2"), "var.vcf");
        assert_eq!(strip_compression_ext("genes.gff3.xz"), "genes.gff3");
        assert_eq!(strip_compression_ext("a.tsv.bgz"), "a.tsv");
        assert_eq!(strip_compression_ext("plain.tsv"), "plain.tsv");
    }

    #[test]
    fn round_trips_gzip_zstd_bzip2_and_xz_and_handles_chunked_peek() {
        let payload = b"gene\tscore\nTP53\t0.99\nEGFR\t0.42\n";
        let bz2_bytes: &[u8] = &[
            66, 90, 104, 57, 49, 65, 89, 38, 83, 89, 248, 143, 32, 22, 0, 0, 13, 95, 128, 0, 48, 0,
            1, 94, 32, 3, 128, 84, 0, 10, 129, 152, 0, 32, 0, 34, 32, 13, 52, 98, 12, 133, 26, 50,
            6, 141, 50, 52, 59, 108, 162, 34, 22, 12, 17, 32, 203, 40, 106, 180, 127, 59, 83, 140,
            252, 248, 187, 146, 41, 194, 132, 135, 196, 121, 0, 176,
        ];
        let zst_bytes: &[u8] = &[
            40, 181, 47, 253, 4, 88, 249, 0, 0, 103, 101, 110, 101, 9, 115, 99, 111, 114, 101, 10,
            84, 80, 53, 51, 9, 48, 46, 57, 57, 10, 69, 71, 70, 82, 9, 48, 46, 52, 50, 10, 15, 252,
            31, 100,
        ];

        // Gzip
        let mut gz_enc = GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz_enc.write_all(payload).unwrap();
        let gz_bytes = gz_enc.finish().unwrap();
        assert_eq!(
            decompress_to_vec(gz_bytes.as_slice(), Compression::Gzip).unwrap(),
            payload
        );

        // Zstd
        assert_eq!(Compression::from_magic(zst_bytes), Compression::Zstd);
        assert_eq!(
            decompress_to_vec(zst_bytes, Compression::Zstd).unwrap(),
            payload
        );
        assert_eq!(
            decompress_prefix(zst_bytes, Compression::Zstd, 10).unwrap(),
            &payload[..10]
        );

        // Bzip2
        assert_eq!(Compression::from_magic(bz2_bytes), Compression::Bzip2);
        assert_eq!(
            decompress_to_vec(bz2_bytes, Compression::Bzip2).unwrap(),
            payload
        );
        assert_eq!(
            decompress_prefix(bz2_bytes, Compression::Bzip2, 10).unwrap(),
            &payload[..10]
        );

        // XZ
        let mut xz_bytes = Vec::new();
        lzma_rs::xz_compress(&mut Cursor::new(payload), &mut xz_bytes).unwrap();
        assert_eq!(Compression::from_magic(&xz_bytes), Compression::Xz);
        assert_eq!(
            decompress_to_vec(xz_bytes.as_slice(), Compression::Xz).unwrap(),
            payload
        );
        assert_eq!(
            decompress_prefix(xz_bytes.as_slice(), Compression::Xz, 10).unwrap(),
            &payload[..10]
        );

        // open_decompressed_reader auto-detects all 4 formats from magic bytes alone
        for raw in [gz_bytes.as_slice(), zst_bytes, bz2_bytes, xz_bytes.as_slice()] {
            let mut r = open_decompressed_reader(Cursor::new(raw.to_vec()), None).unwrap();
            let mut out = Vec::new();
            r.read_to_end(&mut out).unwrap();
            assert_eq!(out, payload);
        }

        // 1-byte chunked peek
        struct OneByteReader<'a>(&'a [u8]);
        impl Read for OneByteReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }
        let mut r = OneByteReader(&xz_bytes);
        let (prefix, comp) = peek_compression(&mut r).unwrap();
        assert_eq!(comp, Compression::Xz);
        assert_eq!(prefix.len(), 6);
    }

    #[test]
    fn multi_frame_zstd_skippable_and_multi_stream_bzip2_and_strict_magic() {
        let payload = b"gene\tscore\nTP53\t0.99\nEGFR\t0.42\n";
        let bz2_bytes: &[u8] = &[
            66, 90, 104, 57, 49, 65, 89, 38, 83, 89, 248, 143, 32, 22, 0, 0, 13, 95, 128, 0, 48, 0,
            1, 94, 32, 3, 128, 84, 0, 10, 129, 152, 0, 32, 0, 34, 32, 13, 52, 98, 12, 133, 26, 50,
            6, 141, 50, 52, 59, 108, 162, 34, 22, 12, 17, 32, 203, 40, 106, 180, 127, 59, 83, 140,
            252, 248, 187, 146, 41, 194, 132, 135, 196, 121, 0, 176,
        ];
        // Valid 14-byte empty bzip2 stream (`bzip2 < /dev/null`)
        let bz2_empty: &[u8] = &[
            b'B', b'Z', b'h', b'9', 0x17, 0x72, 0x45, 0x38, 0x50, 0x90, 0x00, 0x00, 0x00, 0x00,
        ];
        let zst_bytes: &[u8] = &[
            40, 181, 47, 253, 4, 88, 249, 0, 0, 103, 101, 110, 101, 9, 115, 99, 111, 114, 101, 10,
            84, 80, 53, 51, 9, 48, 46, 57, 57, 10, 69, 71, 70, 82, 9, 48, 46, 52, 50, 10, 15, 252,
            31, 100,
        ];
        // Valid empty zstd frame (magic + FHD=0x20 Single_Segment + FCS=0 + final empty raw block 0x01,0x00,0x00)
        let zst_empty: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x00, 0x01, 0x00, 0x00];
        // Valid zstd skippable frame (magic 0x184D2A50 LE, payload len=4, payload="META")
        let zst_skip: &[u8] = &[0x50, 0x2a, 0x4d, 0x18, 0x04, 0x00, 0x00, 0x00, b'M', b'E', b'T', b'A'];

        // 1. Plain-text "BZh1\tscore\n" must NOT be misclassified as Bzip2
        assert_eq!(Compression::from_magic(b"BZh1\tscore\n"), Compression::None);
        assert_eq!(Compression::from_magic(bz2_empty), Compression::Bzip2);
        assert_eq!(Compression::from_magic(zst_skip), Compression::Zstd);

        // 2. Multi-frame Zstd: skippable + empty + frame1 + skippable + frame2
        let mut multi_zst = Vec::new();
        multi_zst.extend_from_slice(zst_skip);
        multi_zst.extend_from_slice(zst_empty);
        multi_zst.extend_from_slice(zst_bytes);
        multi_zst.extend_from_slice(zst_skip);
        multi_zst.extend_from_slice(zst_bytes);
        let mut expected_double = Vec::new();
        expected_double.extend_from_slice(payload);
        expected_double.extend_from_slice(payload);

        assert_eq!(
            decompress_to_vec(multi_zst.as_slice(), Compression::Zstd).unwrap(),
            expected_double
        );
        assert_eq!(
            decompress_prefix(multi_zst.as_slice(), Compression::Zstd, payload.len() + 5).unwrap(),
            &expected_double[..payload.len() + 5]
        );

        // 3. Multi-stream Bzip2: empty + stream1 + stream2, including 1-byte chunked reads
        struct OneByte<'a>(&'a [u8]);
        impl Read for OneByte<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }
        let mut multi_bz2 = Vec::new();
        multi_bz2.extend_from_slice(bz2_empty);
        multi_bz2.extend_from_slice(bz2_bytes);
        multi_bz2.extend_from_slice(bz2_bytes);

        assert_eq!(
            decompress_to_vec(multi_bz2.as_slice(), Compression::Bzip2).unwrap(),
            expected_double
        );
        assert_eq!(
            decompress_to_vec(OneByte(&multi_bz2), Compression::Bzip2).unwrap(),
            expected_double
        );
        assert_eq!(
            decompress_to_vec(OneByte(&multi_zst), Compression::Zstd).unwrap(),
            expected_double
        );
        assert_eq!(
            decompress_prefix(multi_bz2.as_slice(), Compression::Bzip2, payload.len() + 5).unwrap(),
            &expected_double[..payload.len() + 5]
        );

        // 4. max_bytes == 0 returns empty without failing for all formats
        for comp in [
            Compression::None,
            Compression::Gzip,
            Compression::Zstd,
            Compression::Bzip2,
            Compression::Xz,
        ] {
            assert!(decompress_prefix(&[][..], comp, 0).unwrap().is_empty());
        }

        // 5. R2-A1: Truncated bzip2 streams of any length must return Err immediately (never hang)
        for bad in [
            &b""[..],
            &b"B"[..],
            &b"BZh"[..],
            &b"BZh9"[..],
            &b"BZh91A"[..],
            &bz2_bytes[..bz2_bytes.len() - 1],
        ] {
            assert!(
                decompress_to_vec(bad, Compression::Bzip2).is_err(),
                "truncated bz2 of len {} must error",
                bad.len()
            );
        }
        let mut good_plus_trunc = bz2_bytes.to_vec();
        good_plus_trunc.extend_from_slice(b"BZh91AY&SY");
        assert!(decompress_to_vec(good_plus_trunc.as_slice(), Compression::Bzip2).is_err());

        // 6. R2-A3: EINTR mid-stream in zstd must retry cleanly without truncating
        struct EintrReader<'a> {
            data: &'a [u8],
            pos: usize,
            eintr_at: usize,
            fired: bool,
        }
        impl Read for EintrReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.fired && self.pos >= self.eintr_at {
                    self.fired = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                if self.pos >= self.data.len() || buf.is_empty() {
                    return Ok(0);
                }
                let n = (self.data.len() - self.pos).min(buf.len()).min(3);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }
        let eintr_r = EintrReader {
            data: &multi_zst,
            pos: 0,
            eintr_at: 18,
            fired: false,
        };
        assert_eq!(
            decompress_to_vec(eintr_r, Compression::Zstd).unwrap(),
            expected_double
        );
    }

    #[test]
    fn early_check_rejects_bam_and_cram_before_draining_stream_or_hitting_small_limit() {
        use flate2::{Compression as GzLevel, write::GzEncoder};

        // 1. Raw BAM\x01 with huge trailing payload: custom Read panics if read past 32 bytes.
        struct GuardedBamReader {
            prefix: &'static [u8],
            pos: usize,
            max_allowed: usize,
            eintr_once: bool,
        }
        impl Read for GuardedBamReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.eintr_once && self.pos == 2 {
                    self.eintr_once = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                assert!(
                    self.pos < self.max_allowed,
                    "reader drained past early-check boundary ({})",
                    self.pos
                );
                if buf.is_empty() {
                    return Ok(0);
                }
                let take = buf.len().min(2);
                for slot in &mut buf[..take] {
                    *slot = self.prefix.get(self.pos).copied().unwrap_or(0xAA);
                    self.pos += 1;
                }
                Ok(take)
            }
        }
        let err = decompress_to_vec_with_early_check(
            GuardedBamReader {
                prefix: b"BAM\x01extra_payload",
                pos: 0,
                max_allowed: 16,
                eintr_once: false,
            },
            Compression::None,
            48,
        )
        .unwrap_err();
        assert!(err.to_string().contains("samtools view -h"), "err={err}");

        // 2. CRAM magic rejected early even under tight max_bytes
        let err = decompress_to_vec_with_early_check(
            GuardedBamReader {
                prefix: b"CRAM\x03\x00extra_payload",
                pos: 0,
                max_allowed: 16,
                eintr_once: false,
            },
            Compression::None,
            48,
        )
        .unwrap_err();
        assert!(err.to_string().contains("samtools view -h"), "err={err}");

        // 3. Multi-block incompressible gzipped BAM (simulating multi-block BGZF BAM > 128 KiB
        // compressed) MUST reject early WITHOUT reading the full compressed stream!
        let mut gz_bam = Vec::new();
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        for blk in 0..8 {
            let mut raw = Vec::with_capacity(24 * 1024);
            if blk == 0 {
                raw.extend_from_slice(b"BAM\x01");
            }
            while raw.len() < 24 * 1024 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                raw.extend_from_slice(&state.to_le_bytes());
            }
            let mut gz = GzEncoder::new(Vec::new(), GzLevel::fast());
            gz.write_all(&raw).unwrap();
            gz_bam.extend_from_slice(&gz.finish().unwrap());
        }
        assert!(
            gz_bam.len() > 128 * 1024,
            "compressed incompressible BAM fixture must exceed 128 KiB, got {}",
            gz_bam.len()
        );

        struct CountingReader<'a> {
            data: &'a [u8],
            pos: usize,
        }
        impl Read for CountingReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = (self.data.len() - self.pos).min(buf.len()).min(1024);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }
        let mut reader = CountingReader {
            data: &gz_bam,
            pos: 0,
        };
        let err = decompress_to_vec_with_early_check(&mut reader, Compression::Gzip, 48)
            .unwrap_err();
        assert!(err.to_string().contains("samtools view -h"), "err={err}");
        assert!(
            reader.pos < gz_bam.len() / 2,
            "early BAM check drained too much of the compressed stream: read {} of {} bytes",
            reader.pos,
            gz_bam.len()
        );

        // 4. Legitimate gzipped text passes through intact without losing or duplicating prefix bytes
        let text = b"pair01\t99\tchr1\t101\t60\t4M\t=\t151\t54\tACGT\tIIII\tNM:i:0\n";
        let mut gz_ok = GzEncoder::new(Vec::new(), GzLevel::default());
        gz_ok.write_all(text).unwrap();
        let gz_ok = gz_ok.finish().unwrap();
        let out = decompress_to_vec_with_early_check(gz_ok.as_slice(), Compression::Gzip, 4096)
            .unwrap();
        assert_eq!(out, text);

        // 5. Short 1..3 byte inputs never panic or falsely trigger BAM/CRAM rejection
        for short in [&b"B"[..], &b"BA"[..], &b"BAM"[..], &b"CRA"[..], &b"\x1f"[..]] {
            let out = decompress_to_vec_with_early_check(short, Compression::None, 4096).unwrap();
            assert_eq!(out, short);
        }

        // 6. Corrupted gzip/zstd/bzip2 streams fail cleanly without misreporting BAM/CRAM
        for (comp, bad) in [
            (Compression::Gzip, &b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xffCORRUPT"[..]),
            (Compression::Zstd, &b"\x28\xb5\x2f\xfdCORRUPT"[..]),
            (Compression::Bzip2, &b"BZh9CORRUPT"[..]),
        ] {
            let err = decompress_to_vec_with_early_check(bad, comp, 4096).unwrap_err();
            assert!(
                !err.to_string().contains("samtools view -h"),
                "corrupted {comp:?} stream should not misreport BAM/CRAM: {err}"
            );
        }

        // 7. BoundedReader clamps read length to limit+1
        let data = vec![b'A'; 4096];
        let mut br = BoundedReader {
            inner: Cursor::new(data),
            read_so_far: 0,
            limit: 16,
        };
        let mut big_buf = vec![0u8; 2048];
        let err = br.read(&mut big_buf).unwrap_err();
        assert!(err.to_string().contains("maximum decompressed size limit"));
        assert_eq!(br.read_so_far, 17);
    }
}
