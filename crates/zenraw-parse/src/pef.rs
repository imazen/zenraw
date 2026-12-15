//! Pentax PEF container and lossless Huffman bitstream decoder.
//!
//! Supports:
//! - Pentax compressed PEF (`Compression = 65535`, 12-bit and 14-bit):
//!   parses the 12-bit left-aligned Huffman table from Pentax MakerNote tag
//!   `0x0220` (with standard fallback table), decodes the MSB-first bitstream
//!   using a 4096-entry direct lookup table, and reconstructs samples via
//!   Pentax's 2-column Bayer same-color delta predictor.
//! - Uncompressed packed PEF (`Compression = 1` or `32773`, 12/14/16-bit MSB-first).
//! - Pentax MakerNote metadata: `RawBorder` (`0x0038`), `RawSize` (`0x0039`),
//!   `BlackPoint` (`0x0200`), `WhitePoint` (`0x0201`), `WhiteLevel` (`0x0224`).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;

use crate::dng::{
    BlackLevelSpec, CfaPattern, DngColorProfile, RawData, RawImage, RawMetadata, SensorLayout,
};
use crate::error::{AllocPref, LimitKind, ParseError, Result, alloc_zeroed};
use crate::limits::DecodeLimits;
use crate::makernote::{PentaxMakerNote, parse_pentax_makernote_result};
use crate::tags;
use crate::tiff::{ByteOrder, TiffFile};
use crate::unpack::unpack_u16_row;
use crate::xmp::extract_xmp_checked;

/// Standard Pentax 12-bit default Huffman codewords & lengths (used only if tag `0x0220` is absent).
const PENTAX_DEFAULT_CODES: [u16; 13] = [
    0x0F00, 0x0C00, 0x0800, 0x0000, 0x0400, 0x0A00, 0x0E00, 0x0F80, 0x0FC0, 0x0FE0, 0x0FF0, 0x0FF8,
    0x0FFC,
];
const PENTAX_DEFAULT_LENS: [u8; 13] = [5, 3, 3, 2, 2, 3, 4, 6, 7, 8, 9, 10, 10];

/// Probe Pentax PEF metadata without decoding sensor pixels.
pub fn probe_pef(data: &[u8], limits: &DecodeLimits) -> Result<RawMetadata> {
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 10 * 1024)?;
    let (meta, _) = build_pef_metadata(data, &tiff, limits)?;
    Ok(meta)
}

/// Decode a Pentax PEF file into raw 16-bit sensor samples.
pub fn decode_pef(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 10 * 1024)?;
    let (meta, mk) = build_pef_metadata(data, &tiff, limits)?;
    let limits = &limits.after_reserving(
        meta.xmp_bytes()
            .saturating_add(pentax_table_bytes(mk.as_ref())),
    )?;

    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();
    let w = meta.width as usize;
    let h = meta.height as usize;

    let strip_offsets = ifd0.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536);
    let strip_counts = ifd0.u64_vec(data, bo, tags::STRIP_BYTE_COUNTS, 65_536);
    if strip_offsets.is_empty() {
        return Err(at!(ParseError::Malformed(
            "Pentax PEF missing StripOffsets".into()
        )));
    }

    let total_samples = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("PEF dimension overflow".into())))?;
    limits.check_image_allocation(meta.width, meta.height, 1, 2)?;

    // The verified Pentax *ist DL fixture uses tag 32773 for a single packed
    // 12-bit strip. All other PackBits streams need a PackBits decoder.
    let compression = if meta.compression == tags::COMPRESSION_PACKBITS {
        let row_bytes = (u64::from(meta.width) * 12).div_ceil(8);
        if meta.model != "PENTAX *ist DL"
            || meta.bits_per_sample != 12
            || strip_offsets.len() != 1
            || strip_counts.as_slice() != [row_bytes * u64::from(meta.height)]
            || ifd0.u32_val(data, bo, tags::ROWS_PER_STRIP) != Some(meta.height)
        {
            return Err(at!(ParseError::UnsupportedFeature(
                "Pentax PEF PackBits".into()
            )));
        }
        tags::COMPRESSION_UNCOMPRESSED
    } else {
        meta.compression
    };

    let samples = match compression {
        tags::COMPRESSION_PENTAX_HUFFMAN => {
            let off = usize::try_from(strip_offsets[0])
                .map_err(|_| at!(ParseError::Malformed("PEF strip offset overflow".into())))?;
            let count = strip_counts
                .first()
                .and_then(|&c| usize::try_from(c).ok())
                .unwrap_or_else(|| data.len().saturating_sub(off));
            let end = off
                .checked_add(count)
                .ok_or_else(|| at!(ParseError::Malformed("PEF strip end overflow".into())))?;
            if end > data.len() {
                return Err(at!(ParseError::UnexpectedEof(format!(
                    "PEF strip [{off}..{end}] exceeds file length {}",
                    data.len()
                ))));
            }
            let huff = parse_pentax_huffman(mk.as_ref().and_then(|m| m.huffman_table.as_deref()))?;
            decode_pentax_huffman(&data[off..end], w, h, &huff, limits.alloc_pref(), pulse)?
        }
        tags::COMPRESSION_UNCOMPRESSED => {
            let mut out: Vec<u16> = alloc_zeroed(limits.alloc_pref(), true, total_samples)?;
            let rps = ifd0
                .u32_val(data, bo, tags::ROWS_PER_STRIP)
                .unwrap_or(meta.height) as usize;
            let row_bytes = (w * usize::from(meta.bits_per_sample)).div_ceil(8);
            let mut y = 0usize;
            for (si, &off_u64) in strip_offsets.iter().enumerate() {
                pulse.check().map_err(|r| at!(ParseError::from(r)))?;
                let off = usize::try_from(off_u64)
                    .map_err(|_| at!(ParseError::Malformed("PEF strip offset overflow".into())))?;
                let rows_here = rps.min(h.saturating_sub(y));
                let expected = rows_here * row_bytes;
                let end = off
                    .checked_add(expected)
                    .ok_or_else(|| at!(ParseError::Malformed("PEF strip end overflow".into())))?;
                if end > data.len() {
                    return Err(at!(ParseError::UnexpectedEof(format!(
                        "PEF uncompressed strip {si} [{off}..{end}] exceeds file length {}",
                        data.len()
                    ))));
                }
                for r in 0..rows_here {
                    if (r & 63) == 0 {
                        pulse.check().map_err(|r| at!(ParseError::from(r)))?;
                    }
                    let src_row = &data[off + r * row_bytes..off + (r + 1) * row_bytes];
                    let dst_row = &mut out[(y + r) * w..(y + r + 1) * w];
                    unpack_u16_row(src_row, dst_row, meta.bits_per_sample, bo)?;
                }
                y += rows_here;
                if y >= h {
                    break;
                }
            }
            out
        }
        other => {
            return Err(at!(ParseError::UnsupportedFeature(format!(
                "unsupported Pentax PEF compression {other}"
            ))));
        }
    };

    Ok(RawImage {
        metadata: meta,
        data: RawData::U16(samples),
    })
}

fn build_pef_metadata(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Result<(RawMetadata, Option<PentaxMakerNote>)> {
    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();

    let width = ifd0
        .u32_val(data, bo, tags::IMAGE_WIDTH)
        .ok_or_else(|| at!(ParseError::Malformed("PEF missing ImageWidth".into())))?;
    let height = ifd0
        .u32_val(data, bo, tags::IMAGE_LENGTH)
        .ok_or_else(|| at!(ParseError::Malformed("PEF missing ImageLength".into())))?;
    let bps = ifd0.u16_val(data, bo, tags::BITS_PER_SAMPLE).unwrap_or(12);
    let compression = ifd0
        .u16_val(data, bo, tags::COMPRESSION)
        .unwrap_or(tags::COMPRESSION_PENTAX_HUFFMAN);
    let orientation = ifd0.u16_val(data, bo, tags::ORIENTATION).unwrap_or(1);
    let make = ifd0
        .ascii_val(data, bo, tags::MAKE)
        .map(|s| String::from(s.trim()))
        .unwrap_or_else(|| String::from("PENTAX"));
    let model = ifd0
        .ascii_val(data, bo, tags::MODEL)
        .map(|s| String::from(s.trim()))
        .unwrap_or_default();

    limits.check_image_allocation(width, height, 1, 2)?;

    let mk = parse_pentax_makernote_result(data, tiff, limits).transpose()?;
    let limits = &limits.after_reserving(pentax_table_bytes(mk.as_ref()))?;

    // CFA pattern: check IFD0 tag 0x828E first, else default RGGB (refined by CameraDb for BGGR models like K-5 II s)
    let cfa = read_ifd_cfa(ifd0, data, bo).unwrap_or_else(CfaPattern::rggb);

    // ActiveArea / DefaultCrop from MakerNote 0x0038 (border [left, top]) & 0x0039 (size [w, h])
    let active_area = [0u32, 0u32, height, width];
    let (default_crop_origin, default_crop_size) = match mk.as_ref() {
        Some(m) => match (m.raw_border, m.raw_size) {
            (Some([bl, bt]), Some([rw, rh]))
                if bl.saturating_add(rw) <= width && bt.saturating_add(rh) <= height =>
            {
                (
                    [f64::from(bl), f64::from(bt)],
                    [f64::from(rw), f64::from(rh)],
                )
            }
            (None, Some([rw, rh])) if rw <= width && rh <= height => {
                ([0.0, 0.0], [f64::from(rw), f64::from(rh)])
            }
            _ => ([0.0, 0.0], [f64::from(width), f64::from(height)]),
        },
        None => ([0.0, 0.0], [f64::from(width), f64::from(height)]),
    };

    let black_level = match mk.as_ref().and_then(|m| m.black_point) {
        Some(bp) => BlackLevelSpec {
            repeat_dim: [2, 2],
            levels: alloc::vec![bp[0], bp[1], bp[2], bp[3]],
            delta_h: Vec::new(),
            delta_v: Vec::new(),
        },
        None => BlackLevelSpec::default(),
    };

    let default_wl = f64::from((1u32 << bps.clamp(8, 16)) - 1);
    let wl = mk
        .as_ref()
        .and_then(|m| m.white_level)
        .unwrap_or(default_wl);

    let as_shot_neutral = mk.as_ref().and_then(|m| m.white_point).map(|wp| {
        // Pentax WhitePoint = [R, G1, G2, B] multipliers scaled by 8192 -> AsShotNeutral = 1 / mult
        let g = 0.5 * (wp[1] + wp[2]);
        let r_n = (g / wp[0]).clamp(1e-4, 10.0);
        let b_n = (g / wp[3]).clamp(1e-4, 10.0);
        [r_n, 1.0, b_n]
    });

    let color_profile = DngColorProfile {
        analog_balance: [1.0, 1.0, 1.0],
        as_shot_neutral,
        baseline_noise: 1.0,
        baseline_sharpness: 1.0,
        linear_response_limit: 1.0,
        anti_alias_strength: 1.0,
        ..DngColorProfile::default()
    };

    let meta = RawMetadata {
        dng_version: None,
        make,
        model,
        unique_camera_model: String::new(),
        width,
        height,
        samples_per_pixel: 1,
        bits_per_sample: bps,
        sample_format: tags::SAMPLE_FORMAT_UINT,
        compression,
        predictor: tags::PREDICTOR_NONE,
        planar_configuration: 1,
        photometric: tags::PHOTOMETRIC_CFA,
        orientation,
        sensor_layout: SensorLayout::Bayer,
        cfa: Some(cfa),
        active_area,
        masked_areas: Vec::new(),
        default_crop_origin,
        default_crop_size,
        default_scale: [1.0, 1.0],
        black_level,
        white_level: alloc::vec![wl],
        linearization_table: None,
        color_profile,
        opcode_list_1: Vec::new(),
        opcode_list_2: Vec::new(),
        opcode_list_3: Vec::new(),
        xmp: extract_xmp_checked(data, limits)?,
        is_tiled: false,
        tile_width: width,
        tile_height: height,
        strip_or_tile_count: ifd0.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536).len(),
    };

    Ok((meta, mk))
}

fn pentax_table_bytes(note: Option<&PentaxMakerNote>) -> u64 {
    note.and_then(|note| note.huffman_table.as_ref())
        .map_or(0, |table| table.capacity() as u64)
}

fn read_ifd_cfa(ifd: &crate::tiff::Ifd, data: &[u8], bo: ByteOrder) -> Option<CfaPattern> {
    let dim = ifd.u64_vec(data, bo, tags::CFA_REPEAT_PATTERN_DIM, 2);
    let pat = ifd.u64_vec(data, bo, tags::CFA_PATTERN, 64);
    if dim.len() == 2 && !pat.is_empty() {
        let h = dim[0] as usize;
        let w = dim[1] as usize;
        let colors: Vec<u8> = pat.into_iter().map(|v| v as u8).collect();
        return CfaPattern::new(w, h, colors).ok();
    }
    None
}

// ── Pentax Lossless Huffman Table & Decoder ───────────────

/// 12-bit direct lookup table for Pentax PEF Huffman decoding (4096 entries).
///
/// Each entry packs `(bit_len: u8, symbol: u8)`. `bit_len == 0` indicates an invalid prefix.
pub(crate) struct PentaxHuffLut {
    /// Indexed by next 12 MSB bits of the bitstream.
    lut: Vec<(u8, u8)>,
    /// Maximum code length in bits (`<= 12` for standard Pentax tables; extended fallback if `> 12`).
    max_len: u8,
    /// Fallback `(code_16_left_aligned, len, symbol)` for codes longer than 12 bits if ever encountered.
    long_codes: Vec<(u16, u8, u8)>,
}

/// Parse Pentax MakerNote tag `0x0220` (`HuffmanTable`) into a fast lookup table.
///
/// Format observed in CC0 Pentax PEF files (`K10D` 12-bit = 53 B, `K-5 II s` 14-bit = 59 B):
/// - Bytes `0..14`: 14-byte table header (`depth`, `0`, `22`, plus 4 u16 header fields)
/// - Bytes `14..14 + 2*N`: `N` big-endian `u16` Huffman codewords, left-aligned in 12 bits (`0x000..=0xFFF`)
/// - Bytes `14 + 2*N..14 + 3*N`: `N` `u8` bit-lengths for symbols `0..N` (where `N = 13` for 12-bit, `15` for 14-bit, up to `17`)
pub(crate) fn parse_pentax_huffman(table_bytes: Option<&[u8]>) -> Result<PentaxHuffLut> {
    let (codes, lens): (Vec<u16>, Vec<u8>) = match table_bytes {
        Some(raw) if raw.len() >= 14 + 3 * 13 => {
            // Standard Pentax MakerNote 0x0220 layout: 14-byte header + N*2 codewords + N lengths
            let rem = raw.len() - 14;
            if rem % 3 != 0 {
                return Err(at!(ParseError::Malformed(format!(
                    "Pentax Huffman table length {} is not 14 + 3*N",
                    raw.len()
                ))));
            }
            let n = rem / 3;
            if !(1..=17).contains(&n) {
                return Err(at!(ParseError::Malformed(format!(
                    "Pentax Huffman symbol count {n} out of range 1..=17"
                ))));
            }
            let mut cs = Vec::with_capacity(n);
            for i in 0..n {
                let off = 14 + i * 2;
                cs.push(u16::from_be_bytes([raw[off], raw[off + 1]]));
            }
            let ls = raw[14 + 2 * n..14 + 3 * n].to_vec();
            (cs, ls)
        }
        Some(raw) => {
            return Err(at!(ParseError::Malformed(format!(
                "Pentax Huffman table too short ({} bytes)",
                raw.len()
            ))));
        }
        None => (PENTAX_DEFAULT_CODES.to_vec(), PENTAX_DEFAULT_LENS.to_vec()),
    };

    build_pentax_huff_lut(&codes, &lens)
}

fn build_pentax_huff_lut(codes: &[u16], lens: &[u8]) -> Result<PentaxHuffLut> {
    let mut lut = alloc::vec![(0u8, 0u8); 4096];
    let mut long_codes = Vec::new();
    let mut max_len = 0u8;

    // Detect whether codewords are 12-bit left-aligned (max <= 0x0FFF) or 16-bit left-aligned
    let max_code = codes.iter().copied().max().unwrap_or(0);
    let align_bits: u32 = if max_code <= 0x0FFF { 12 } else { 16 };

    for (sym, (&code, &len)) in codes.iter().zip(lens.iter()).enumerate() {
        if len == 0 {
            continue;
        }
        if len > 16 {
            return Err(at!(ParseError::Malformed(format!(
                "Pentax Huffman code length {len} exceeds 16"
            ))));
        }
        if len > max_len {
            max_len = len;
        }
        let code16 = if align_bits == 12 { code << 4 } else { code };
        if len <= 12 {
            let prefix12 = (code16 >> 4) as usize;
            let fill = 1usize << (12 - usize::from(len));
            let base = prefix12 & !(fill - 1);
            for slot in &mut lut[base..base + fill] {
                *slot = (len, sym as u8);
            }
        } else {
            long_codes.push((code16, len, sym as u8));
        }
    }

    if max_len == 0 {
        return Err(at!(ParseError::Malformed(
            "empty Pentax Huffman table".into()
        )));
    }

    Ok(PentaxHuffLut {
        lut,
        max_len,
        long_codes,
    })
}

/// MSB-first bitreader for Pentax compressed bitstreams (no JPEG 0xFF00 byte stuffing).
struct PentaxBitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> PentaxBitReader<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    #[inline(always)]
    fn fill(&mut self) {
        while self.bits <= 56 {
            let b = if self.pos < self.data.len() {
                let v = self.data[self.pos];
                self.pos += 1;
                v
            } else {
                0
            };
            self.buf = (self.buf << 8) | u64::from(b);
            self.bits += 8;
        }
    }

    #[inline(always)]
    fn peek(&mut self, n: u32) -> u32 {
        if self.bits < n {
            self.fill();
        }
        ((self.buf >> (self.bits - n)) & ((1u64 << n) - 1)) as u32
    }

    #[inline(always)]
    fn consume(&mut self, n: u32) {
        self.bits -= n;
    }

    #[inline(always)]
    fn get_bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        if self.bits < n {
            self.fill();
        }
        self.bits -= n;
        ((self.buf >> self.bits) & ((1u64 << n) - 1)) as u32
    }

    #[inline(always)]
    fn decode_symbol(&mut self, huff: &PentaxHuffLut) -> Result<u8> {
        let p12 = self.peek(12) as usize;
        let (len, sym) = huff.lut[p12];
        if len != 0 {
            self.consume(u32::from(len));
            return Ok(sym);
        }
        if huff.max_len > 12 {
            let p16 = self.peek(16) as u16;
            for &(code16, clen, csym) in &huff.long_codes {
                let mask = !((1u16 << (16 - u32::from(clen))) - 1);
                if (p16 & mask) == (code16 & mask) {
                    self.consume(u32::from(clen));
                    return Ok(csym);
                }
            }
        }
        Err(at!(ParseError::Malformed(
            "invalid Pentax Huffman code in bitstream".into()
        )))
    }
}

/// Sign-extend an `n`-bit Pentax/JPEG magnitude code to a signed delta.
#[inline(always)]
fn extend_diff(bits: u32, n: u32) -> i32 {
    if n == 0 {
        return 0;
    }
    let half = 1u32 << (n - 1);
    if bits < half {
        (bits as i32) - ((1i32 << n) - 1)
    } else {
        bits as i32
    }
}

/// Decode a Pentax compressed PEF strip (`Compression = 65535`).
///
/// Prediction scheme (Bayer 2-column same-color):
/// - First 2 rows: `row 0` starts with predictors `(0, 0)` for columns `(0, 1)`, and
///   `row 1` starts with predictors `(0, 0)` for columns `(0, 1)` (the two distinct Bayer rows).
/// - For `row >= 2`, columns `0` and `1` predict from the same column 2 rows above (`row - 2`).
/// - For all rows, columns `c >= 2` predict from `row[c - 2]` (same Bayer color left neighbor).
pub(crate) fn decode_pentax_huffman(
    stream: &[u8],
    width: usize,
    height: usize,
    huff: &PentaxHuffLut,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    if width < 2 || height == 0 {
        return Err(at!(ParseError::LimitExceeded(
            LimitKind::Dimension,
            format!("invalid Pentax image dimensions {width}x{height}"),
        )));
    }
    let total = width
        .checked_mul(height)
        .ok_or_else(|| at!(ParseError::Malformed("PEF output size overflow".into())))?;
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total)?;
    let mut br = PentaxBitReader::new(stream);

    // Track left-edge vertical predictors per Bayer parity (even rows: p0[0..2], odd rows: p1[0..2])
    let mut vpred = [[0i32; 2]; 2];

    for row in 0..height {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        let parity = row & 1;
        let row_dst = &mut out[row * width..(row + 1) * width];

        // Columns 0 and 1 predict vertically from row - 2 (or 0 on rows 0 and 1)
        let mut pred = vpred[parity];
        for (col, dst) in row_dst.iter_mut().enumerate().take(width) {
            let nbits = u32::from(br.decode_symbol(huff)?);
            let diff = if nbits == 0 {
                0
            } else if nbits == 16 {
                -32768
            } else {
                let raw_bits = br.get_bits(nbits);
                extend_diff(raw_bits, nbits)
            };
            let c_idx = col & 1;
            let val = pred[c_idx].wrapping_add(diff);
            pred[c_idx] = val;
            if col < 2 {
                vpred[parity][c_idx] = val;
            }
            *dst = val as u16;
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pentax_huffman_14bit_table_and_stream_roundtrip() {
        // Real 14-bit Pentax 0x0220 table format (14-byte header + 15 u16 codes + 15 u8 lens = 59B)
        let codes_14: [u16; 15] = [
            0x0F00, 0x0C00, 0x0800, 0x0000, 0x0400, 0x0A00, 0x0E00, 0x0F80, 0x0FC0, 0x0FE0, 0x0FF0,
            0x0FF8, 0x0FFC, 0x0FFE, 0x0FFF,
        ];
        let lens_14: [u8; 15] = [5, 3, 3, 2, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 12];
        let mut table = alloc::vec![0u8; 14];
        table[1] = 3;
        table[5] = 22;
        for &c in &codes_14 {
            table.extend_from_slice(&c.to_be_bytes());
        }
        table.extend_from_slice(&lens_14);
        assert_eq!(table.len(), 59);

        let huff = parse_pentax_huffman(Some(&table)).expect("parse 14-bit Pentax table");

        // Build synthetic 14-bit Bayer sensor image and encode using Pentax 2-column predictor
        let w = 24usize;
        let h = 16usize;
        let mut expected = Vec::with_capacity(w * h);
        for r in 0..h {
            for c in 0..w {
                let v =
                    ((r * 313 + c * 179 + if (c & 1) == 0 { 100 } else { 900 }) & 0x3FFF) as u16;
                expected.push(v);
            }
        }

        let mut stream = Vec::new();
        let mut bit_buf: u64 = 0;
        let mut bit_cnt: u32 = 0;
        let mut push_bits = |val: u32, len: u32, dst: &mut Vec<u8>| {
            if len == 0 {
                return;
            }
            bit_buf = (bit_buf << len) | u64::from(val & ((1u32 << len) - 1));
            bit_cnt += len;
            while bit_cnt >= 8 {
                bit_cnt -= 8;
                dst.push(((bit_buf >> bit_cnt) & 0xFF) as u8);
            }
        };

        let mut vpred = [[0i32; 2]; 2];
        for r in 0..h {
            let parity = r & 1;
            let mut pred = vpred[parity];
            for c in 0..w {
                let v = i32::from(expected[r * w + c]);
                let ci = c & 1;
                let diff = v - pred[ci];
                pred[ci] = v;
                if c < 2 {
                    vpred[parity][ci] = v;
                }
                if diff == 0 {
                    let cl = u32::from(lens_14[0]);
                    let cw = u32::from(codes_14[0]) >> (12 - cl);
                    push_bits(cw, cl, &mut stream);
                } else {
                    let abs_d = diff.unsigned_abs();
                    let nbits = (32 - abs_d.leading_zeros()) as usize;
                    let cl = u32::from(lens_14[nbits]);
                    let cw = u32::from(codes_14[nbits]) >> (12 - cl);
                    push_bits(cw, cl, &mut stream);
                    let extra = if diff > 0 {
                        diff as u32
                    } else {
                        ((diff + ((1i32 << nbits) - 1)) as u32) & ((1u32 << nbits) - 1)
                    };
                    push_bits(extra, nbits as u32, &mut stream);
                }
            }
        }
        drop(push_bits);
        if bit_cnt > 0 {
            stream.push(((bit_buf << (8 - bit_cnt)) & 0xFF) as u8);
        }

        let decoded = decode_pentax_huffman(
            &stream,
            w,
            h,
            &huff,
            AllocPref::default(),
            &how_far::NoPulse,
        )
        .expect("decode Pentax Huffman");
        assert_eq!(decoded, expected, "0-LSB exact Pentax Huffman roundtrip");
    }
}
