//! ITU-T T.81 (ISO/IEC 10918-1) Annex H Lossless JPEG (LJPEG-92) decoder.
//!
//! Supports:
//! - Sample precision `P` in `2..=16` bits
//! - `1..=4` components with arbitrary `(H, V)` sampling factors (plus fast path for `1x1`)
//! - All 7 ITU-T T.81 predictors (`Ss` = 1..=7; `0` treated as `1`)
//! - Point transform (`Al` = 0..=15)
//! - Restart intervals (`DRI`) and `RST0..RST7` markers
//! - Canonical Huffman tables with 10-bit direct lookup acceleration
//! - Cooperative cancellation via `how_far::Pulse` (checked per strip of rows)
//! - `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc`, fallible allocations

use alloc::format;
use alloc::vec::Vec;
use whereat::at;

use crate::error::{AllocPref, ParseError, Result, alloc_zeroed};

// Four retained sets of Huffman symbols plus a replacement, the component
// metadata and small vectors for up to four subsampled planes and scan entries.
pub(crate) const HEADER_HEAP_BYTES: u64 = 2048;

/// Fast lookup table width in bits (10 bits = 1024 entries × 2 bytes = 2 KiB per table).
const FAST_BITS: u32 = 10;
const FAST_SIZE: usize = 1 << FAST_BITS;

/// Decoded LJPEG SOF3 header metadata (header-only O(1) probe).
#[derive(Clone, Debug)]
pub struct LjpegHeader {
    pub precision: u8,
    pub width: usize,
    pub height: usize,
    /// `(component_id, h_samp, v_samp)` per component.
    pub components: Vec<(u8, usize, usize)>,
}

/// Parse only the `SOF3` marker of an LJPEG-92 stream without decoding any entropy data.
pub fn parse_ljpeg_header(data: &[u8]) -> Result<LjpegHeader> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return Err(at!(ParseError::Malformed(
            "LJPEG missing SOI marker".into()
        )));
    }
    let mut pos = 2usize;
    while pos + 2 <= data.len() {
        while pos < data.len() && data[pos] != 0xFF {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            break;
        }
        let marker = data[pos];
        pos += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if pos + 2 > data.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        if seg_len < 2 || pos + seg_len > data.len() {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "LJPEG header segment 0xFF{marker:02X} length {seg_len} out of bounds"
            ))));
        }
        let seg = &data[pos + 2..pos + seg_len];
        pos += seg_len;
        if marker == 0xC3 {
            if seg.len() < 6 {
                return Err(at!(ParseError::Malformed("LJPEG SOF3 too short".into())));
            }
            let precision = seg[0];
            let height = usize::from(u16::from_be_bytes([seg[1], seg[2]]));
            let width = usize::from(u16::from_be_bytes([seg[3], seg[4]]));
            let nf = usize::from(seg[5]);
            if nf == 0 || nf > 4 || seg.len() < 6 + nf * 3 {
                return Err(at!(ParseError::Malformed(format!(
                    "LJPEG invalid SOF3 component count {nf}"
                ))));
            }
            let mut components = Vec::with_capacity(nf);
            for i in 0..nf {
                let id = seg[6 + i * 3];
                let hv = seg[6 + i * 3 + 1];
                let h_samp = usize::from(hv >> 4);
                let v_samp = usize::from(hv & 0x0F);
                if h_samp == 0 || h_samp > 4 || v_samp == 0 || v_samp > 4 {
                    return Err(at!(ParseError::Malformed(format!(
                        "LJPEG invalid sampling factor {h_samp}x{v_samp}"
                    ))));
                }
                components.push((id, h_samp, v_samp));
            }
            return Ok(LjpegHeader {
                precision,
                width,
                height,
                components,
            });
        }
    }
    Err(at!(ParseError::Malformed(
        "LJPEG missing SOF3 marker".into()
    )))
}

/// Decoded LJPEG frame geometry and sample data.
#[derive(Clone, Debug)]
pub struct LjpegImage {
    /// Width of one component plane in samples (`SOF3.X` when all `Hi == 1`).
    pub width: usize,
    /// Height in lines (`SOF3.Y` or caller fallback if `SOF3.Y == 0`).
    pub height: usize,
    /// Number of interleaved components (`Nf`, 1..=4).
    pub components: usize,
    /// Sample precision in bits (`2..=16`).
    pub precision: u8,
    /// Total samples per MCU row (equals `width * sum(Hi * Vi)` for 1x1 -> `width * components`).
    pub row_samples: usize,
    /// Decoded 16-bit samples in scanline order.
    pub samples: Vec<u16>,
}

/// Canonical Huffman table for LJPEG difference-category symbols (`ssss` in `0..=16`).
#[derive(Clone, Debug)]
struct HuffTable {
    /// Direct lookup for codes <= `FAST_BITS`: `(code_len << 8) | symbol`. Zero means slow path.
    fast: [u16; FAST_SIZE],
    /// Maximum code value + 1 for each bit length `1..=16` (0-indexed: `len - 1`).
    max_code: [i32; 16],
    /// Offset into `values` for each bit length `1..=16`.
    val_offset: [i32; 16],
    /// Symbol values ordered by canonical code.
    values: Vec<u8>,
}

impl HuffTable {
    fn build(counts: &[u8; 16], symbols: &[u8]) -> Result<Self> {
        let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
        if total != symbols.len() || total > 256 {
            return Err(at!(ParseError::Malformed(format!(
                "LJPEG DHT symbol count mismatch: counts sum {total}, got {}",
                symbols.len()
            ))));
        }

        let mut fast = [0u16; FAST_SIZE];
        let mut max_code = [-1i32; 16];
        let mut val_offset = [0i32; 16];

        let mut code: u32 = 0;
        let mut sym_idx: usize = 0;

        for bit_len in 1..=16usize {
            let count = usize::from(counts[bit_len - 1]);
            val_offset[bit_len - 1] = (sym_idx as i32) - (code as i32);

            for _ in 0..count {
                let sym = symbols[sym_idx];
                if sym > 16 {
                    return Err(at!(ParseError::Malformed(format!(
                        "LJPEG DHT invalid lossless category symbol {sym} (> 16)"
                    ))));
                }
                if bit_len <= FAST_BITS as usize {
                    let shift = (FAST_BITS as usize) - bit_len;
                    let base = (code as usize) << shift;
                    let span = 1usize << shift;
                    let entry = ((bit_len as u16) << 8) | u16::from(sym);
                    if base + span > FAST_SIZE {
                        return Err(at!(ParseError::Malformed(
                            "LJPEG DHT canonical code overflow".into()
                        )));
                    }
                    for slot in &mut fast[base..base + span] {
                        *slot = entry;
                    }
                }
                code += 1;
                sym_idx += 1;
            }

            if count > 0 {
                max_code[bit_len - 1] = (code as i32) - 1;
            }
            code <<= 1;
            if bit_len < 16 && code > (1u32 << (bit_len + 1)) {
                return Err(at!(ParseError::Malformed(
                    "LJPEG DHT oversubscribed Huffman tree".into()
                )));
            }
        }

        Ok(Self {
            fast,
            max_code,
            val_offset,
            values: symbols.to_vec(),
        })
    }
}

/// MSB-first JPEG entropy bit reader with ITU-T T.81 `0xFF 0x00` byte unstuffing.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    /// Bits are left-aligned in `buf` (MSB = next bit to read).
    buf: u64,
    /// Number of valid bits currently in `buf` (`0..=64`).
    bits: u32,
    /// Marker byte encountered after `0xFF` (e.g., `0xD0..=0xD7` or `0xD9`), if any.
    pending_marker: Option<u8>,
}

impl<'a> BitReader<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
            pending_marker: None,
        }
    }

    /// Ensure at least 32 valid bits in `buf` (padding with 0 bits past EOI/marker).
    #[inline(always)]
    fn refill(&mut self) {
        if self.bits >= 32 {
            return;
        }
        // Fast path: if 4 bytes are available and none is 0xFF, load all 4 at once.
        if self.pending_marker.is_none() && self.pos + 4 <= self.data.len() {
            let b0 = self.data[self.pos];
            let b1 = self.data[self.pos + 1];
            let b2 = self.data[self.pos + 2];
            let b3 = self.data[self.pos + 3];
            if (b0 != 0xFF) & (b1 != 0xFF) & (b2 != 0xFF) & (b3 != 0xFF) {
                let word = u32::from_be_bytes([b0, b1, b2, b3]);
                self.buf |= u64::from(word) << (32 - self.bits);
                self.bits += 32;
                self.pos += 4;
                return;
            }
        }
        self.refill_slow();
    }

    #[cold]
    fn refill_slow(&mut self) {
        while self.bits <= 56 {
            if self.pending_marker.is_some() || self.pos >= self.data.len() {
                // Pad with zeros past end of entropy segment (handles short final codes safely).
                self.bits = 64;
                return;
            }
            let b = self.data[self.pos];
            self.pos += 1;
            if b == 0xFF {
                // Skip fill bytes 0xFF per ITU-T T.81 B.1.1.2
                while self.pos < self.data.len() && self.data[self.pos] == 0xFF {
                    self.pos += 1;
                }
                if self.pos >= self.data.len() {
                    self.pending_marker = Some(0xD9);
                    self.bits = 64;
                    return;
                }
                let next = self.data[self.pos];
                self.pos += 1;
                if next == 0x00 {
                    // Stuffed literal 0xFF byte
                    self.buf |= 0xFFu64 << (56 - self.bits);
                    self.bits += 8;
                } else {
                    // Actual marker (RST0..7, EOI, etc.)
                    self.pending_marker = Some(next);
                    self.bits = 64;
                    return;
                }
            } else {
                self.buf |= u64::from(b) << (56 - self.bits);
                self.bits += 8;
            }
        }
    }

    #[inline(always)]
    fn peek_bits(&mut self, n: u32) -> u32 {
        if self.bits < n {
            self.refill();
        }
        (self.buf >> (64 - n)) as u32
    }

    #[inline(always)]
    fn consume(&mut self, n: u32) {
        self.buf <<= n;
        self.bits -= n;
    }

    /// Decode one lossless difference value using Huffman table `ht`.
    #[inline(always)]
    fn decode_diff(&mut self, ht: &HuffTable) -> Result<i32> {
        if self.bits < 32 {
            self.refill();
        }
        let fast_idx = (self.buf >> (64 - FAST_BITS)) as usize;
        let entry = ht.fast[fast_idx];
        let ssss: u32 = if entry != 0 {
            let len = u32::from(entry >> 8);
            self.consume(len);
            u32::from(entry & 0xFF)
        } else {
            self.decode_huff_slow(ht)?
        };

        if ssss == 0 {
            return Ok(0);
        }
        if ssss == 16 {
            // ITU-T T.81 Table H.1: SSSS == 16 reads 0 extra bits and decodes to -32768.
            return Ok(-32768);
        }

        if self.bits < ssss {
            self.refill();
        }
        let v = (self.buf >> (64 - ssss)) as i32;
        self.consume(ssss);

        // ITU-T T.81 Figure F.12 EXTEND(V, T)
        let threshold = 1i32 << (ssss - 1);
        if v < threshold {
            Ok(v + ((-1i32) << ssss) + 1)
        } else {
            Ok(v)
        }
    }

    #[cold]
    fn decode_huff_slow(&mut self, ht: &HuffTable) -> Result<u32> {
        let mut code: i32 = 0;
        for bit_len in 1..=16usize {
            let bit = self.peek_bits(1) as i32;
            self.consume(1);
            code = (code << 1) | bit;
            if code <= ht.max_code[bit_len - 1] {
                let idx = (code + ht.val_offset[bit_len - 1]) as usize;
                let sym = *ht
                    .values
                    .get(idx)
                    .ok_or_else(|| at!(ParseError::Malformed("LJPEG Huffman index OOB".into())))?;
                return Ok(u32::from(sym));
            }
        }
        Err(at!(ParseError::Malformed(
            "LJPEG invalid Huffman code in entropy stream".into()
        )))
    }

    /// Synchronize to the next restart marker (`RST0..=RST7`) and discard padding bits.
    fn consume_restart_marker(&mut self) -> Result<()> {
        self.buf = 0;
        self.bits = 0;
        if let Some(m) = self.pending_marker.take() {
            if (0xD0..=0xD7).contains(&m) {
                return Ok(());
            }
            // Some encoders omit a final restart marker right before EOI.
            if m == 0xD9 {
                self.pending_marker = Some(m);
                return Ok(());
            }
        }
        // Scan forward for 0xFF followed by RST0..7 (or EOI)
        while self.pos + 1 < self.data.len() {
            if self.data[self.pos] == 0xFF {
                let mut p = self.pos + 1;
                while p < self.data.len() && self.data[p] == 0xFF {
                    p += 1;
                }
                if p >= self.data.len() {
                    break;
                }
                let m = self.data[p];
                if m == 0x00 {
                    self.pos = p + 1;
                    continue;
                }
                if (0xD0..=0xD7).contains(&m) {
                    self.pos = p + 1;
                    return Ok(());
                }
                if m == 0xD9 {
                    self.pos = p + 1;
                    self.pending_marker = Some(0xD9);
                    return Ok(());
                }
                // Unexpected non-restart marker — stop scanning
                return Err(at!(ParseError::Malformed(format!(
                    "LJPEG expected restart marker, found 0xFF{m:02X}"
                ))));
            }
            self.pos += 1;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct SofComponent {
    id: u8,
    h_samp: usize,
    v_samp: usize,
}

#[derive(Clone, Debug)]
struct Sof3Header {
    precision: u8,
    height: usize,
    width: usize,
    components: Vec<SofComponent>,
}

/// Decode an ITU-T T.81 Lossless JPEG (SOF3) stream into raw 16-bit samples.
///
/// `fallback_height`: used if `SOF3.Y == 0` (some DNG/CR2 streams omit height in SOF3).
/// `max_samples`: hard upper bound on output sample count to prevent OOM DoS.
pub fn decode_ljpeg(
    data: &[u8],
    fallback_height: Option<usize>,
    max_samples: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<LjpegImage> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return Err(at!(ParseError::Malformed(
            "LJPEG stream does not start with SOI (0xFFD8)".into()
        )));
    }

    let mut pos = 2usize;
    let mut sof: Option<Sof3Header> = None;
    let mut huff_tables: [Option<HuffTable>; 4] = [None, None, None, None];
    let mut restart_interval: usize = 0;

    let mut scan_comps: Vec<(usize, usize)> = Vec::new(); // (sof_comp_idx, huff_table_idx)
    let mut predictor: u8 = 1;
    let mut point_transform: u8 = 0;
    let mut entropy_start: Option<usize> = None;

    while pos < data.len() {
        // Find next marker
        if data[pos] != 0xFF {
            return Err(at!(ParseError::Malformed(format!(
                "LJPEG expected marker 0xFF at offset {pos}, got 0x{:02X}",
                data[pos]
            ))));
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            return Err(at!(ParseError::UnexpectedEof(
                "LJPEG truncated marker".into()
            )));
        }
        let marker = data[pos];
        pos += 1;

        if marker == 0xD9 {
            return Err(at!(ParseError::Malformed(
                "LJPEG reached EOI before SOS".into()
            )));
        }
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }

        if pos + 2 > data.len() {
            return Err(at!(ParseError::UnexpectedEof(
                "LJPEG truncated segment length".into()
            )));
        }
        let seg_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        if seg_len < 2 || pos + seg_len > data.len() {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "LJPEG segment 0xFF{marker:02X} length {seg_len} out of bounds"
            ))));
        }
        let seg = &data[pos + 2..pos + seg_len];
        pos += seg_len;

        match marker {
            0xC3 => {
                // SOF3: Lossless (sequential), Huffman
                if seg.len() < 6 {
                    return Err(at!(ParseError::Malformed("LJPEG SOF3 too short".into())));
                }
                let precision = seg[0];
                if !(2..=16).contains(&precision) {
                    return Err(at!(ParseError::Malformed(format!(
                        "LJPEG invalid precision {precision}"
                    ))));
                }
                let height = usize::from(u16::from_be_bytes([seg[1], seg[2]]));
                let width = usize::from(u16::from_be_bytes([seg[3], seg[4]]));
                let nf = usize::from(seg[5]);
                if nf == 0 || nf > 4 || seg.len() < 6 + nf * 3 {
                    return Err(at!(ParseError::Malformed(format!(
                        "LJPEG invalid SOF3 component count {nf}"
                    ))));
                }
                let mut components = Vec::with_capacity(nf);
                for i in 0..nf {
                    let id = seg[6 + i * 3];
                    let hv = seg[6 + i * 3 + 1];
                    let h_samp = usize::from(hv >> 4);
                    let v_samp = usize::from(hv & 0x0F);
                    if h_samp == 0 || h_samp > 4 || v_samp == 0 || v_samp > 4 {
                        return Err(at!(ParseError::Malformed(format!(
                            "LJPEG invalid sampling factor {h_samp}x{v_samp}"
                        ))));
                    }
                    components.push(SofComponent { id, h_samp, v_samp });
                }
                sof = Some(Sof3Header {
                    precision,
                    height,
                    width,
                    components,
                });
            }
            0xC0..=0xC2 | 0xC5..=0xCF => {
                return Err(at!(ParseError::UnsupportedType(format!(
                    "expected LJPEG SOF3, found JPEG SOF marker 0xFF{marker:02X}"
                ))));
            }
            0xC4 => {
                // DHT: Define Huffman Table(s)
                let mut off = 0usize;
                while off < seg.len() {
                    if off + 17 > seg.len() {
                        return Err(at!(ParseError::Malformed("LJPEG DHT truncated".into())));
                    }
                    let tc_th = seg[off];
                    let tc = tc_th >> 4;
                    let th = usize::from(tc_th & 0x0F);
                    off += 1;
                    if tc != 0 || th >= 4 {
                        return Err(at!(ParseError::Malformed(format!(
                            "LJPEG DHT invalid class {tc} / id {th}"
                        ))));
                    }
                    let mut counts = [0u8; 16];
                    counts.copy_from_slice(&seg[off..off + 16]);
                    off += 16;
                    let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
                    if off + total > seg.len() {
                        return Err(at!(ParseError::Malformed(
                            "LJPEG DHT symbol list truncated".into()
                        )));
                    }
                    let table = HuffTable::build(&counts, &seg[off..off + total])?;
                    huff_tables[th] = Some(table);
                    off += total;
                }
            }
            0xDD => {
                // DRI: Define Restart Interval
                if seg.len() != 2 {
                    return Err(at!(ParseError::Malformed("LJPEG DRI length != 2".into())));
                }
                restart_interval = usize::from(u16::from_be_bytes([seg[0], seg[1]]));
            }
            0xDA => {
                // SOS: Start of Scan
                let header = sof
                    .as_ref()
                    .ok_or_else(|| at!(ParseError::Malformed("LJPEG SOS before SOF3".into())))?;
                if seg.is_empty() {
                    return Err(at!(ParseError::Malformed("LJPEG SOS empty".into())));
                }
                let ns = usize::from(seg[0]);
                if ns == 0 || ns > 4 || seg.len() < 1 + ns * 2 + 3 {
                    return Err(at!(ParseError::Malformed(format!(
                        "LJPEG SOS invalid component count {ns}"
                    ))));
                }
                scan_comps.clear();
                for i in 0..ns {
                    let cs = seg[1 + i * 2];
                    let td = usize::from(seg[1 + i * 2 + 1] >> 4);
                    if td >= 4 || huff_tables[td].is_none() {
                        return Err(at!(ParseError::Malformed(format!(
                            "LJPEG SOS references undefined Huffman table {td}"
                        ))));
                    }
                    let comp_idx = header
                        .components
                        .iter()
                        .position(|c| c.id == cs)
                        .unwrap_or(i.min(header.components.len() - 1));
                    scan_comps.push((comp_idx, td));
                }
                let ss = seg[1 + ns * 2];
                let al = seg[1 + ns * 2 + 2] & 0x0F;
                if ss > 7 {
                    return Err(at!(ParseError::Malformed(format!(
                        "LJPEG invalid predictor Ss={ss}"
                    ))));
                }
                predictor = if ss == 0 { 1 } else { ss };
                point_transform = al;
                entropy_start = Some(pos);
                break;
            }
            _ => {
                // Ignore APPn, COM, DQT, etc.
            }
        }
    }

    let sof = sof.ok_or_else(|| at!(ParseError::Malformed("LJPEG missing SOF3".into())))?;
    let entropy_offset =
        entropy_start.ok_or_else(|| at!(ParseError::Malformed("LJPEG missing SOS".into())))?;

    let width = sof.width;
    let height = if sof.height == 0 {
        fallback_height.unwrap_or(0)
    } else {
        sof.height
    };
    if width == 0 || height == 0 {
        return Err(at!(ParseError::Malformed(format!(
            "LJPEG zero dimensions: {width}x{height}"
        ))));
    }

    let all_1x1 = scan_comps
        .iter()
        .all(|&(ci, _)| sof.components[ci].h_samp == 1 && sof.components[ci].v_samp == 1);

    if all_1x1 {
        decode_scan_1x1(
            &data[entropy_offset..],
            width,
            height,
            sof.precision,
            predictor,
            point_transform,
            restart_interval,
            &scan_comps,
            &huff_tables,
            max_samples,
            alloc_pref,
            pulse,
        )
    } else {
        decode_scan_subsampled(
            &data[entropy_offset..],
            &sof,
            height,
            predictor,
            point_transform,
            restart_interval,
            &scan_comps,
            &huff_tables,
            max_samples,
            alloc_pref,
            pulse,
        )
    }
}

#[inline(always)]
fn predict_interior(predictor: u8, ra: i32, rb: i32, rc: i32) -> i32 {
    match predictor {
        1 => ra,
        2 => rb,
        3 => rc,
        4 => ra + rb - rc,
        5 => ra + ((rb - rc) >> 1),
        6 => rb + ((ra - rc) >> 1),
        7 => (ra + rb) >> 1,
        _ => ra,
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_scan_1x1(
    entropy: &[u8],
    width: usize,
    height: usize,
    precision: u8,
    predictor: u8,
    point_transform: u8,
    restart_interval: usize,
    scan_comps: &[(usize, usize)],
    huff_tables: &[Option<HuffTable>; 4],
    max_samples: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<LjpegImage> {
    let comps = scan_comps.len();
    let row_samples = width
        .checked_mul(comps)
        .ok_or_else(|| at!(ParseError::OutOfMemory("LJPEG row width overflow".into())))?;
    let total_samples = row_samples.checked_mul(height).ok_or_else(|| {
        at!(ParseError::OutOfMemory(
            "LJPEG total sample overflow".into()
        ))
    })?;
    if total_samples > max_samples {
        return Err(at!(ParseError::Malformed(format!(
            "LJPEG output {total_samples} samples exceeds limit {max_samples}"
        ))));
    }

    let mut samples: Vec<u16> = alloc_zeroed(alloc_pref, true, total_samples)?;
    let mut reader = BitReader::new(entropy);

    let init_pred: i32 = if precision > point_transform {
        1i32 << (precision - point_transform - 1)
    } else {
        0
    };

    // Resolve concrete table references up front for the inner loop
    let tables: [&HuffTable; 4] = [
        huff_tables[scan_comps[0].1].as_ref().unwrap(),
        huff_tables[scan_comps[1.min(comps - 1)].1]
            .as_ref()
            .unwrap(),
        huff_tables[scan_comps[2.min(comps - 1)].1]
            .as_ref()
            .unwrap(),
        huff_tables[scan_comps[3.min(comps - 1)].1]
            .as_ref()
            .unwrap(),
    ];

    let mut mcu_since_rst: usize = 0;

    for row in 0..height {
        if (row & 15) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }

        let row_off = row * row_samples;
        let prev_row_off = row.saturating_sub(1) * row_samples;

        for col in 0..width {
            if restart_interval > 0 && mcu_since_rst == restart_interval {
                reader.consume_restart_marker()?;
                mcu_since_rst = 0;
            }

            let base = row_off + col * comps;
            let is_restart_origin = mcu_since_rst == 0;
            let is_first_line_after_rst = mcu_since_rst < width;

            for c in 0..comps {
                let diff = reader.decode_diff(tables[c])?;
                let pred = if is_restart_origin {
                    init_pred
                } else if is_first_line_after_rst {
                    // First line of scan or restart interval: Predictor 1 (Ra)
                    let ra_idx = base - comps + c;
                    i32::from(samples[ra_idx])
                } else if col == 0 {
                    // First column of subsequent line: Predictor 2 (Rb)
                    i32::from(samples[prev_row_off + c])
                } else {
                    let ra = i32::from(samples[base - comps + c]);
                    let rb = i32::from(samples[prev_row_off + col * comps + c]);
                    let rc = i32::from(samples[prev_row_off + (col - 1) * comps + c]);
                    predict_interior(predictor, ra, rb, rc)
                };
                samples[base + c] = pred.wrapping_add(diff) as u16;
            }

            mcu_since_rst += 1;
        }
    }

    if point_transform > 0 {
        let shift = u32::from(point_transform);
        for s in &mut samples {
            *s = s.wrapping_shl(shift);
        }
    }

    Ok(LjpegImage {
        width,
        height,
        components: comps,
        precision,
        row_samples,
        samples,
    })
}

#[allow(clippy::too_many_arguments)]
fn decode_scan_subsampled(
    entropy: &[u8],
    sof: &Sof3Header,
    height: usize,
    predictor: u8,
    point_transform: u8,
    restart_interval: usize,
    scan_comps: &[(usize, usize)],
    huff_tables: &[Option<HuffTable>; 4],
    max_samples: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<LjpegImage> {
    // General MCU decoding for H > 1 or V > 1 (e.g., Canon/Hasselblad 2x1 / 2x2 lossless JPEG).
    let max_h = scan_comps
        .iter()
        .map(|&(ci, _)| sof.components[ci].h_samp)
        .max()
        .unwrap_or(1);
    let max_v = scan_comps
        .iter()
        .map(|&(ci, _)| sof.components[ci].v_samp)
        .max()
        .unwrap_or(1);

    let mcu_cols = sof.width.div_ceil(max_h);
    let mcu_rows = height.div_ceil(max_v);
    let mcu_samples: usize = scan_comps
        .iter()
        .map(|&(ci, _)| sof.components[ci].h_samp * sof.components[ci].v_samp)
        .sum();
    let row_samples = mcu_cols.checked_mul(mcu_samples).ok_or_else(|| {
        at!(ParseError::OutOfMemory(
            "LJPEG subsampled row overflow".into()
        ))
    })?;
    let total_samples = row_samples.checked_mul(mcu_rows).ok_or_else(|| {
        at!(ParseError::OutOfMemory(
            "LJPEG subsampled total overflow".into()
        ))
    })?;
    if total_samples > max_samples {
        return Err(at!(ParseError::Malformed(format!(
            "LJPEG subsampled output {total_samples} exceeds limit {max_samples}"
        ))));
    }

    // Decode per component plane first so each component uses exact (x-1, y-1) prediction,
    // then interleave into scanline order.
    let mut planes: Vec<(usize, usize, Vec<u16>)> = Vec::with_capacity(scan_comps.len());
    for &(ci, _) in scan_comps {
        let pw = mcu_cols * sof.components[ci].h_samp;
        let ph = mcu_rows * sof.components[ci].v_samp;
        let buf = alloc_zeroed(alloc_pref, true, pw * ph)?;
        planes.push((pw, ph, buf));
    }

    let mut reader = BitReader::new(entropy);
    let init_pred: i32 = if sof.precision > point_transform {
        1i32 << (sof.precision - point_transform - 1)
    } else {
        0
    };

    let mut mcu_since_rst: usize = 0;

    for my in 0..mcu_rows {
        if (my & 15) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        for mx in 0..mcu_cols {
            if restart_interval > 0 && mcu_since_rst == restart_interval {
                reader.consume_restart_marker()?;
                mcu_since_rst = 0;
            }
            let rst_origin_mcu = mcu_since_rst == 0;
            let first_mcu_row_after_rst = mcu_since_rst < mcu_cols;

            for (si, &(ci, td)) in scan_comps.iter().enumerate() {
                let ht = huff_tables[td].as_ref().unwrap();
                let hs = sof.components[ci].h_samp;
                let vs = sof.components[ci].v_samp;
                let (pw, _ph, ref mut plane) = planes[si];

                for vy in 0..vs {
                    let y = my * vs + vy;
                    for hx in 0..hs {
                        let x = mx * hs + hx;
                        let diff = reader.decode_diff(ht)?;
                        let pred = if rst_origin_mcu && vy == 0 && hx == 0 {
                            init_pred
                        } else if first_mcu_row_after_rst && vy == 0 {
                            let prev_idx = y * pw + x - 1;
                            i32::from(plane[prev_idx])
                        } else if x == 0 {
                            // First column of a new MCU row (`vy == 0`) predicts from the first
                            // row of the previous MCU (`y - vs`); subsequent sub-rows within the
                            // first MCU (`vy > 0`) predict from the previous sub-row (`y - 1`).
                            let prev_y = if vy == 0 { y - vs } else { y - 1 };
                            i32::from(plane[prev_y * pw])
                        } else {
                            let ra = i32::from(plane[y * pw + x - 1]);
                            let rb = i32::from(plane[(y - 1) * pw + x]);
                            let rc = i32::from(plane[(y - 1) * pw + x - 1]);
                            predict_interior(predictor, ra, rb, rc)
                        };
                        plane[y * pw + x] = pred.wrapping_add(diff) as u16;
                    }
                }
            }
            mcu_since_rst += 1;
        }
    }

    // Interleave decoded planes in MCU raster order
    let mut samples: Vec<u16> = alloc_zeroed(alloc_pref, true, total_samples)?;
    let mut dst = 0usize;
    let shift = u32::from(point_transform);
    for my in 0..mcu_rows {
        for mx in 0..mcu_cols {
            for (si, &(ci, _)) in scan_comps.iter().enumerate() {
                let hs = sof.components[ci].h_samp;
                let vs = sof.components[ci].v_samp;
                let (pw, _ph, ref plane) = planes[si];
                for vy in 0..vs {
                    let y = my * vs + vy;
                    for hx in 0..hs {
                        let x = mx * hs + hx;
                        samples[dst] = plane[y * pw + x].wrapping_shl(shift);
                        dst += 1;
                    }
                }
            }
        }
    }

    Ok(LjpegImage {
        width: sof.width,
        height,
        components: scan_comps.len(),
        precision: sof.precision,
        row_samples,
        samples,
    })
}

/// Minimal LJPEG encoder helper for tests & synthetic fixtures (predictor 1..=7).
#[cfg(test)]
pub(crate) fn encode_ljpeg_test(
    samples: &[u16],
    width: usize,
    height: usize,
    comps: usize,
    precision: u8,
    predictor: u8,
) -> Vec<u8> {
    assert_eq!(samples.len(), width * height * comps);
    // Fixed canonical Huffman table covering ssss = 0..=16 (17 symbols).
    // Codes: 15 codes of length 4 (0..14), 2 codes of length 5 (15, 16) -> 15/16 + 2/32 = 1.0 exact!
    let mut counts = [0u8; 16];
    counts[3] = 15; // length 4
    counts[4] = 2; // length 5
    let syms: Vec<u8> = (0u8..=16).collect();
    let mut code_bits = [(0u16, 0u8); 17];
    for s in 0..15u8 {
        code_bits[s as usize] = (u16::from(s), 4);
    }
    code_bits[15] = (0b11110, 5);
    code_bits[16] = (0b11111, 5);

    let mut out = Vec::new();
    // SOI
    out.extend_from_slice(&[0xFF, 0xD8]);
    // SOF3
    let sof_len = (8 + comps * 3) as u16;
    out.extend_from_slice(&[0xFF, 0xC3]);
    out.extend_from_slice(&sof_len.to_be_bytes());
    out.push(precision);
    out.extend_from_slice(&(height as u16).to_be_bytes());
    out.extend_from_slice(&(width as u16).to_be_bytes());
    out.push(comps as u8);
    for c in 0..comps {
        out.push((c + 1) as u8);
        out.push(0x11);
        out.push(0);
    }
    // DHT
    let dht_len = (2 + 1 + 16 + syms.len()) as u16;
    out.extend_from_slice(&[0xFF, 0xC4]);
    out.extend_from_slice(&dht_len.to_be_bytes());
    out.push(0x00);
    out.extend_from_slice(&counts);
    out.extend_from_slice(&syms);
    // SOS
    let sos_len = (6 + comps * 2) as u16;
    out.extend_from_slice(&[0xFF, 0xDA]);
    out.extend_from_slice(&sos_len.to_be_bytes());
    out.push(comps as u8);
    for c in 0..comps {
        out.push((c + 1) as u8);
        out.push(0x00);
    }
    out.push(predictor);
    out.push(0);
    out.push(0);

    // Bit writer with 0xFF00 stuffing
    let mut bit_buf: u64 = 0;
    let mut bit_cnt: u32 = 0;
    let mut write_bits = |val: u32, len: u32, dst: &mut Vec<u8>| {
        if len == 0 {
            return;
        }
        bit_buf = (bit_buf << len) | u64::from(val & ((1u32 << len) - 1));
        bit_cnt += len;
        while bit_cnt >= 8 {
            bit_cnt -= 8;
            let b = ((bit_buf >> bit_cnt) & 0xFF) as u8;
            dst.push(b);
            if b == 0xFF {
                dst.push(0x00);
            }
        }
    };

    let init_pred = 1i32 << (precision - 1);
    let row_s = width * comps;
    for row in 0..height {
        for col in 0..width {
            for c in 0..comps {
                let idx = row * row_s + col * comps + c;
                let pred = if row == 0 && col == 0 {
                    init_pred
                } else if row == 0 {
                    i32::from(samples[idx - comps])
                } else if col == 0 {
                    i32::from(samples[idx - row_s])
                } else {
                    let ra = i32::from(samples[idx - comps]);
                    let rb = i32::from(samples[idx - row_s]);
                    let rc = i32::from(samples[idx - row_s - comps]);
                    predict_interior(predictor, ra, rb, rc)
                };
                // Wrapping signed 16-bit difference in -32768..=32767
                let diff = i32::from((samples[idx].wrapping_sub(pred as u16)) as i16);
                if diff == 0 {
                    let (cw, cl) = code_bits[0];
                    write_bits(u32::from(cw), u32::from(cl), &mut out);
                } else if diff == -32768 {
                    let (cw, cl) = code_bits[16];
                    write_bits(u32::from(cw), u32::from(cl), &mut out);
                } else {
                    let abs_d = diff.unsigned_abs();
                    let ssss = 32 - abs_d.leading_zeros();
                    let (cw, cl) = code_bits[ssss as usize];
                    write_bits(u32::from(cw), u32::from(cl), &mut out);
                    let extra = if diff > 0 {
                        diff as u32
                    } else {
                        ((diff + ((1i32 << ssss) - 1)) as u32) & ((1u32 << ssss) - 1)
                    };
                    write_bits(extra, ssss, &mut out);
                }
            }
        }
    }
    drop(write_bits);
    if bit_cnt > 0 {
        let pad = 8 - bit_cnt;
        let b = (((bit_buf << pad) | ((1u64 << pad) - 1)) & 0xFF) as u8;
        out.push(b);
        if b == 0xFF {
            out.push(0x00);
        }
    }
    // EOI
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_all_7_predictors_and_16bit_wrap() {
        let w = 17;
        let h = 13;
        let comps = 2;
        let mut src = Vec::with_capacity(w * h * comps);
        for y in 0..h {
            for x in 0..w {
                // Deliberately span full 0..=65535 range including -32768 jump!
                let v0 = if (x + y) % 5 == 0 {
                    65535
                } else if (x + y) % 7 == 0 {
                    0
                } else {
                    ((x * 131 + y * 977) & 0xFFFF) as u16
                };
                let v1 = (((x * 4099) ^ (y * 1013)) & 0xFFFF) as u16;
                src.push(v0);
                src.push(v1);
            }
        }
        for pred in 1..=7u8 {
            let encoded = encode_ljpeg_test(&src, w, h, comps, 16, pred);
            let decoded = decode_ljpeg(
                &encoded,
                None,
                src.len(),
                AllocPref::Fallible,
                &how_far::NoPulse,
            )
            .expect("decode should succeed");
            assert_eq!(decoded.width, w);
            assert_eq!(decoded.height, h);
            assert_eq!(decoded.components, comps);
            assert_eq!(decoded.samples, src, "mismatch on predictor {pred}");
        }
    }
}
