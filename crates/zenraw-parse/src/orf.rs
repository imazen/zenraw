//! Olympus / OM System ORF container and lossless bitstream decoder.
//!
//! Supports:
//! - Olympus `IIRO` 12-bit lossless adaptive Rice-Golomb compressed ORF (E-P3, E-M5, E-M1,
//!   E-M1 Mark II, OM-1, and modern Micro Four Thirds bodies):
//!   decodes the MSB-first continuous bitstream with 2-parity adaptive state (`a0`, `a1`, `a2`),
//!   12-zero escape codes, and 2D gradient-switched Bayer same-color prediction.
//! - Olympus `IIRS` 12-bit big-endian packed multi-strip ORF (including two-field interlaced
//!   sensors such as C7070WZ, where even and odd rows are stored in separate strip fields).
//! - Uncompressed 12-bit packed / 16-bit LE ORF fallback.
//! - Olympus EXIF MakerNote metadata (both modern `"OLYMPUS\0II\x03\0"` `ImageProcessing` `0x2040`
//!   SubIFD and legacy `"OLYMP\0"` MakerNotes): white balance, black levels, active crop,
//!   valid bit depth, saturation level, and embedded camera-to-sRGB 3×3 color matrix.
//!
//! Parses Olympus/OM System ORF TIFF/EXIF structures, MakerNotes, and bitstreams.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;

use crate::dng::{
    BlackLevelSpec, CfaPattern, DngColorProfile, RawData, RawImage, RawMetadata, SensorLayout,
};
use crate::error::{AllocPref, ParseError, Result, alloc_zeroed};
use crate::limits::DecodeLimits;
use crate::makernote::{parse_olympus_makernote_result, srgb_matrix_to_xyz_d50};
use crate::tags;
use crate::tiff::{ByteOrder, TiffFile, TiffKind};
use crate::unpack::unpack_u16_row;
use crate::xmp::extract_xmp_checked;

/// Detected Olympus ORF raw payload layout.
enum OrfEncoding {
    /// Modern `IIRO` 12-bit lossless adaptive Rice-Golomb compressed stream (starts after 7-byte header).
    Compressed { offset: usize, length: usize },
    /// Two-field interlaced 12-bit big-endian packed strips (even rows in field 0, odd rows in field 1).
    Interlaced12Be {
        field0_offset: usize,
        field1_offset: usize,
    },
    /// Standard linear multi-strip or single-strip uncompressed samples.
    Uncompressed {
        strip_offsets: Vec<u64>,
        rows_per_strip: usize,
        packed_12_be: bool,
    },
}

/// Probe Olympus / OM System ORF metadata without decoding sensor pixels.
pub fn probe_orf(data: &[u8], limits: &DecodeLimits) -> Result<RawMetadata> {
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 1024)?;
    let (meta, _) = build_orf_metadata(data, &tiff, limits)?;
    Ok(meta)
}

/// Decode an Olympus / OM System ORF file into raw 16-bit sensor samples.
pub fn decode_orf(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 1024)?;
    let (meta, encoding) = build_orf_metadata(data, &tiff, limits)?;
    let limits = &limits.after_reserving(meta.xmp_bytes())?;

    let w = meta.width as usize;
    let h = meta.height as usize;
    limits.check_image_allocation(meta.width, meta.height, 1, 2)?;

    let samples = match encoding {
        OrfEncoding::Compressed { offset, length } => {
            let end = offset
                .checked_add(length)
                .ok_or_else(|| at!(ParseError::Malformed("ORF compressed end overflow".into())))?;
            if end > data.len() || length < 7 {
                return Err(at!(ParseError::UnexpectedEof(format!(
                    "ORF compressed payload [{offset}..{end}] out of range (len={})",
                    data.len()
                ))));
            }
            decode_orf_compressed(&data[offset + 7..end], w, h, limits.alloc_pref(), pulse)?
        }
        OrfEncoding::Interlaced12Be {
            field0_offset,
            field1_offset,
        } => decode_orf_interlaced_12be(
            data,
            field0_offset,
            field1_offset,
            w,
            h,
            limits.alloc_pref(),
            pulse,
        )?,
        OrfEncoding::Uncompressed {
            strip_offsets,
            rows_per_strip,
            packed_12_be,
        } => decode_orf_uncompressed(
            data,
            &strip_offsets,
            rows_per_strip,
            w,
            h,
            meta.bits_per_sample,
            tiff.byte_order(),
            packed_12_be,
            limits.alloc_pref(),
            pulse,
        )?,
    };

    Ok(RawImage {
        metadata: meta,
        data: RawData::U16(samples),
    })
}

fn build_orf_metadata(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Result<(RawMetadata, OrfEncoding)> {
    if tiff.kind() != TiffKind::OlympusOrf {
        return Err(at!(ParseError::Malformed(
            "expected Olympus ORF header (IIRO/IIRS)".into()
        )));
    }
    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();

    let width = ifd0
        .u32_val(data, bo, tags::IMAGE_WIDTH)
        .ok_or_else(|| at!(ParseError::Malformed("ORF missing ImageWidth".into())))?;
    let mut height = ifd0
        .u32_val(data, bo, tags::IMAGE_LENGTH)
        .ok_or_else(|| at!(ParseError::Malformed("ORF missing ImageLength".into())))?;
    let ifd_bps = ifd0.u16_val(data, bo, tags::BITS_PER_SAMPLE).unwrap_or(16);
    let orientation = ifd0.u16_val(data, bo, tags::ORIENTATION).unwrap_or(1);

    let make = ifd0
        .ascii_val(data, bo, tags::MAKE)
        .map(|s| String::from(s.trim()))
        .unwrap_or_else(|| String::from("OLYMPUS"));
    let model = ifd0
        .ascii_val(data, bo, tags::MODEL)
        .map(|s| String::from(s.trim()))
        .unwrap_or_default();

    let strip_offsets = ifd0.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536);
    let strip_counts = ifd0.u64_vec(data, bo, tags::STRIP_BYTE_COUNTS, 65_536);
    if strip_offsets.is_empty() {
        return Err(at!(ParseError::Malformed(
            "ORF missing StripOffsets".into()
        )));
    }

    let mk = parse_olympus_makernote_result(data, tiff, limits).transpose()?;
    let bps = mk.as_ref().and_then(|m| m.valid_bits).unwrap_or(12);

    // Determine encoding variant:
    // 1. Two-field interlaced 12-bit BE packed (e.g. C7070WZ `IIRS`):
    //    multi-strip with `ifd_bps == 12` and a non-contiguous gap right after `ceil(height/2)` rows.
    // 2. Modern `IIRO` compressed: single strip whose byte count is strictly less than
    //    `width * height * 2` (and `width * height * 3 / 2`) with 7-byte header.
    // 3. Uncompressed linear strips (12-bit BE packed or 16-bit LE).
    let w_usize = width as usize;
    let h_usize = height as usize;
    let encoding = detect_orf_encoding(
        data,
        &strip_offsets,
        &strip_counts,
        ifd0.u32_val(data, bo, tags::ROWS_PER_STRIP)
            .unwrap_or(height) as usize,
        w_usize,
        &mut height,
        ifd_bps,
    )?;

    limits.check_image_allocation(width, height, 1, 2)?;

    let cfa = read_ifd_cfa(ifd0, data, bo).unwrap_or_else(CfaPattern::rggb);

    // Active crop from Olympus MakerNote (0x0612..0x0615 or legacy 0x102E/0x102F)
    let (default_crop_origin, default_crop_size) = match mk.as_ref().and_then(|m| m.crop) {
        Some([cl, ct, cw, ch])
            if cl.saturating_add(cw) <= width && ct.saturating_add(ch) <= height =>
        {
            (
                [f64::from(cl), f64::from(ct)],
                [f64::from(cw), f64::from(ch)],
            )
        }
        _ => ([0.0, 0.0], [f64::from(width), f64::from(height)]),
    };

    let black_level = match mk.as_ref().and_then(|m| m.black_level) {
        Some(bl) if bl.iter().any(|&v| v > 0.0) => BlackLevelSpec {
            repeat_dim: [2, 2],
            levels: alloc::vec![bl[0], bl[1], bl[2], bl[3]],
            delta_h: Vec::new(),
            delta_v: Vec::new(),
        },
        _ => BlackLevelSpec::default(),
    };

    let default_wl = f64::from((1u32 << bps.clamp(8, 16)) - 1);
    let wl = mk
        .as_ref()
        .and_then(|m| m.white_level)
        .map(|w_val| w_val.min(default_wl))
        .unwrap_or(default_wl);

    let as_shot_neutral = mk.as_ref().and_then(|m| m.wb_rb_levels).map(|wb| {
        // Olympus WB_RBLevels = [R, B, G1, G2] (256-scaled multipliers)
        let g = 0.5 * (wb[2] + wb[3]);
        [
            (g / wb[0]).clamp(1e-4, 10.0),
            1.0,
            (g / wb[1]).clamp(1e-4, 10.0),
        ]
    });

    // Embedded Olympus MakerNote camera-to-sRGB matrix -> DNG ForwardMatrix1 (XYZ D50)
    let forward_matrix_1 = mk
        .as_ref()
        .and_then(|m| m.color_matrix_srgb)
        .map(|m_oly| srgb_matrix_to_xyz_d50(&m_oly));

    let color_profile = DngColorProfile {
        calibration_illuminant_1: forward_matrix_1.map(|_| 21), // D65
        forward_matrix_1,
        analog_balance: [1.0, 1.0, 1.0],
        as_shot_neutral,
        baseline_noise: 1.0,
        baseline_sharpness: 1.0,
        linear_response_limit: 1.0,
        anti_alias_strength: 1.0,
        ..DngColorProfile::default()
    };

    let strip_or_tile_count = strip_offsets.len().max(1);
    let _ = h_usize;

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
        compression: tags::COMPRESSION_UNCOMPRESSED,
        predictor: tags::PREDICTOR_NONE,
        planar_configuration: 1,
        photometric: tags::PHOTOMETRIC_CFA,
        orientation,
        sensor_layout: SensorLayout::Bayer,
        cfa: Some(cfa),
        active_area: [0, 0, height, width],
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
        strip_or_tile_count,
    };

    Ok((meta, encoding))
}

fn detect_orf_encoding(
    data: &[u8],
    strip_offsets: &[u64],
    strip_counts: &[u64],
    rows_per_strip: usize,
    w: usize,
    height: &mut u32,
    ifd_bps: u16,
) -> Result<OrfEncoding> {
    let h = *height as usize;

    // Case 1: Check for two-field interlaced 12-bit BE packed strips (e.g. Olympus `IIRS` C7070WZ).
    if ifd_bps == 12 && strip_offsets.len() > 2 && strip_counts.len() == strip_offsets.len() {
        let row_bytes = (w * 3).div_ceil(2);
        let half_rows = h.div_ceil(2);
        let half_bytes = half_rows
            .checked_mul(row_bytes)
            .ok_or_else(|| at!(ParseError::Malformed("ORF field byte overflow".into())))?;

        let mut acc = 0usize;
        for i in 0..strip_offsets.len() - 1 {
            let cnt = usize::try_from(strip_counts[i])
                .map_err(|_| at!(ParseError::Malformed("ORF strip count overflow".into())))?;
            acc = acc.saturating_add(cnt);
            let cur_end = strip_offsets[i].saturating_add(strip_counts[i]);
            let next_off = strip_offsets[i + 1];
            if acc == half_bytes && next_off > cur_end {
                let f0 = usize::try_from(strip_offsets[0]).map_err(|_| {
                    at!(ParseError::Malformed("ORF field 0 offset overflow".into()))
                })?;
                let f1 = usize::try_from(next_off).map_err(|_| {
                    at!(ParseError::Malformed("ORF field 1 offset overflow".into()))
                })?;
                // Some interlaced sensors record odd ImageLength (e.g. 2309) even though both
                // even and odd fields contain `half_rows` complete rows (2310 = 2 * 1155).
                if h % 2 == 1 && f1.saturating_add(half_bytes) <= data.len() {
                    *height = (half_rows * 2) as u32;
                }
                return Ok(OrfEncoding::Interlaced12Be {
                    field0_offset: f0,
                    field1_offset: f1,
                });
            }
        }
    }

    // Case 2: Single-strip modern `IIRO` 12-bit compressed bitstream.
    if strip_offsets.len() == 1 {
        let off = usize::try_from(strip_offsets[0])
            .map_err(|_| at!(ParseError::Malformed("ORF strip offset overflow".into())))?;
        let count = strip_counts
            .first()
            .and_then(|&c| usize::try_from(c).ok())
            .unwrap_or_else(|| data.len().saturating_sub(off));
        let uncomp_16 = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(2))
            .ok_or_else(|| at!(ParseError::Malformed("ORF size overflow".into())))?;
        let uncomp_12 = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(3))
            .map(|n| n.div_ceil(2))
            .ok_or_else(|| at!(ParseError::Malformed("ORF size overflow".into())))?;

        if count < uncomp_12 && count < uncomp_16 {
            return Ok(OrfEncoding::Compressed {
                offset: off,
                length: count,
            });
        }
    }

    // Case 3: Linear uncompressed (12-bit BE packed or 16-bit LE).
    Ok(OrfEncoding::Uncompressed {
        strip_offsets: strip_offsets.to_vec(),
        rows_per_strip: rows_per_strip.max(1),
        packed_12_be: ifd_bps == 12,
    })
}

/// MSB-first 64-bit buffered bit reader for Olympus `IIRO` lossless streams.
struct OrfBitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> OrfBitReader<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    #[inline]
    fn fill(&mut self, needed: u32) {
        while self.bits < needed {
            let b = self.data.get(self.pos).copied().unwrap_or(0);
            self.pos = self.pos.saturating_add(1);
            self.buf = (self.buf << 8) | u64::from(b);
            self.bits += 8;
        }
    }

    #[inline]
    fn get_bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        self.fill(n);
        self.bits -= n;
        ((self.buf >> self.bits) & ((1u64 << n) - 1)) as u32
    }

    /// Count leading zero bits up to `max_zeros`; consumes the terminating `1` bit if `< max_zeros`.
    #[inline]
    fn read_unary_zeros(&mut self, max_zeros: u32) -> u32 {
        self.fill(max_zeros);
        let mut z = 0u32;
        while z < max_zeros {
            self.bits -= 1;
            if ((self.buf >> self.bits) & 1) != 0 {
                return z;
            }
            z += 1;
        }
        max_zeros
    }
}

/// Decode an Olympus `IIRO` 12-bit lossless adaptive Rice-Golomb bitstream.
///
/// Each row resets per-parity state `(a0, a1, a2)` for even/odd Bayer columns:
/// - `nb = if a1 < 3 { max(4, bit_len(a0 >> 2)) } else { max(2, bit_len(a0)) }` (clamped `<= 14`).
/// - Bitstream fields per sample: `sign (1b)`, `low2 (2b)`, unary zeros `z <= 12`.
///   - If `z == 12`: read `(15 - nb)` bits for `hi`, skip 1 stop bit, then `nb` bits for `mid`.
///   - Else (`z < 12`): `hi = z`, then `nb` bits for `mid`.
/// - `u = (hi << nb) | mid`, `raw_q = if sign != 0 { !u } else { u }`, `true_q = raw_q + a2`.
/// - State updates: `a0 = u`, `a1 = if u > 16 { 0 } else { (a1 + 1).min(3) }`, `a2 = (3 * true_q + a2) >> 5`.
/// - Sample value: `pred + ((true_q << 2) | low2)` (mod 65536), where `pred` is:
///   - Rows `0..2`: `0` for `col < 2`, else `left = row[col - 2]`.
///   - Rows `>= 2`: `up = row_m2[col]` for `col < 2`; otherwise gradient-switched using `(left, up, nw)`:
///     - If `nw` lies strictly between `left` and `up`: `left + up - nw` if `max(|left-nw|, |up-nw|) > 32`,
///       else `(left + up) >> 1`.
///     - Otherwise: `left` if `|left - nw| > |up - nw|`, else `up`.
pub(crate) fn decode_orf_compressed(
    bitstream: &[u8],
    w: usize,
    h: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let total_samples = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("ORF dimension overflow".into())))?;
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total_samples)?;
    let mut br = OrfBitReader::new(bitstream);

    for row in 0..h {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }

        let mut a0 = [0u32; 2];
        let mut a1 = [0u32; 2];
        let mut a2 = [0i32; 2];

        let row_off = row * w;
        let prev2_off = row.saturating_sub(2) * w;

        for col in 0..w {
            let c = col & 1;
            let nb = if a1[c] < 3 {
                let s = a0[c] >> 2;
                let bl = if s == 0 { 0 } else { 32 - s.leading_zeros() };
                bl.clamp(4, 14)
            } else {
                let s = a0[c];
                let bl = if s == 0 { 0 } else { 32 - s.leading_zeros() };
                bl.clamp(2, 14)
            };

            let sgn = br.get_bits(1);
            let low2 = br.get_bits(2) as i32;
            let z = br.read_unary_zeros(12);
            let hi = if z == 12 {
                let hval = br.get_bits(15 - nb);
                let _stop = br.get_bits(1);
                hval
            } else {
                z
            };
            let mid = br.get_bits(nb);
            let u = (hi << nb) | mid;

            let raw_q = if sgn != 0 { !(u as i32) } else { u as i32 };
            let true_q = raw_q.wrapping_add(a2[c]);

            let pred = if row < 2 {
                if col < 2 {
                    0i32
                } else {
                    i32::from(out[row_off + col - 2])
                }
            } else {
                let up = i32::from(out[prev2_off + col]);
                if col < 2 {
                    up
                } else {
                    let left = i32::from(out[row_off + col - 2]);
                    let nw = i32::from(out[prev2_off + col - 2]);
                    let dl = (left - nw).abs();
                    let du = (up - nw).abs();
                    if (left < nw && nw < up) || (up < nw && nw < left) {
                        if dl > 32 || du > 32 {
                            left + up - nw
                        } else {
                            (left + up) >> 1
                        }
                    } else if dl > du {
                        left
                    } else {
                        up
                    }
                }
            };

            let diff = true_q.wrapping_shl(2) | low2;
            out[row_off + col] = pred.wrapping_add(diff) as u16;

            a0[c] = u;
            if u > 16 {
                a1[c] = 0;
            } else if a1[c] < 3 {
                a1[c] += 1;
            }
            a2[c] = (true_q.wrapping_mul(3).wrapping_add(a2[c])) >> 5;
        }
    }

    Ok(out)
}

/// Decode a two-field interlaced 12-bit big-endian packed ORF (even rows in field 0, odd in field 1).
fn decode_orf_interlaced_12be(
    data: &[u8],
    field0_offset: usize,
    field1_offset: usize,
    w: usize,
    h: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let total_samples = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("ORF dimension overflow".into())))?;
    let row_bytes = (w * 3).div_ceil(2);
    let even_rows = h.div_ceil(2);
    let odd_rows = h / 2;

    let f0_end = field0_offset
        .checked_add(even_rows * row_bytes)
        .ok_or_else(|| at!(ParseError::Malformed("ORF field 0 end overflow".into())))?;
    let f1_end = field1_offset
        .checked_add(odd_rows * row_bytes)
        .ok_or_else(|| at!(ParseError::Malformed("ORF field 1 end overflow".into())))?;
    if f0_end > data.len() || f1_end > data.len() {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "ORF interlaced fields end ({f0_end}, {f1_end}) exceed file length {}",
            data.len()
        ))));
    }

    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total_samples)?;
    for row in 0..h {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        let ro = if (row & 1) == 0 {
            field0_offset + (row / 2) * row_bytes
        } else {
            field1_offset + (row / 2) * row_bytes
        };
        let src = &data[ro..ro + row_bytes];
        let dst = &mut out[row * w..(row + 1) * w];
        unpack_12be_row(src, dst);
    }

    Ok(out)
}

#[inline]
fn unpack_12be_row(src: &[u8], dst: &mut [u16]) {
    let pairs = dst.len() / 2;
    for i in 0..pairs {
        let b0 = u16::from(src[i * 3]);
        let b1 = u16::from(src[i * 3 + 1]);
        let b2 = u16::from(src[i * 3 + 2]);
        dst[i * 2] = (b0 << 4) | (b1 >> 4);
        dst[i * 2 + 1] = ((b1 & 0xF) << 8) | b2;
    }
    if dst.len() % 2 == 1 {
        let i = pairs;
        let b0 = u16::from(src[i * 3]);
        let b1 = u16::from(src[i * 3 + 1]);
        dst[i * 2] = (b0 << 4) | (b1 >> 4);
    }
}

/// Fallback linear uncompressed ORF decoder (12-bit BE packed or 16-bit LE).
#[allow(clippy::too_many_arguments)]
fn decode_orf_uncompressed(
    data: &[u8],
    strip_offsets: &[u64],
    rows_per_strip: usize,
    w: usize,
    h: usize,
    bps: u16,
    bo: ByteOrder,
    packed_12_be: bool,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let total_samples = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("ORF dimension overflow".into())))?;
    let eff_bps = if packed_12_be { 12 } else { 16.max(bps) };
    let row_bytes = (w * usize::from(eff_bps)).div_ceil(8);
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total_samples)?;

    let mut y = 0usize;
    for (si, &off_u64) in strip_offsets.iter().enumerate() {
        pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        let off = usize::try_from(off_u64)
            .map_err(|_| at!(ParseError::Malformed("ORF strip offset overflow".into())))?;
        let rows_here = rows_per_strip.min(h.saturating_sub(y));
        let expected = rows_here * row_bytes;
        let end = off
            .checked_add(expected)
            .ok_or_else(|| at!(ParseError::Malformed("ORF strip end overflow".into())))?;
        if end > data.len() {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "ORF uncompressed strip {si} [{off}..{end}] exceeds file length {}",
                data.len()
            ))));
        }
        for r in 0..rows_here {
            if (r & 63) == 0 {
                pulse.check().map_err(|r| at!(ParseError::from(r)))?;
            }
            let src = &data[off + r * row_bytes..off + (r + 1) * row_bytes];
            let dst = &mut out[(y + r) * w..(y + r + 1) * w];
            if packed_12_be {
                unpack_12be_row(src, dst);
            } else {
                unpack_u16_row(src, dst, eff_bps, bo)?;
            }
        }
        y += rows_here;
        if y >= h {
            break;
        }
    }

    Ok(out)
}

fn read_ifd_cfa(ifd: &crate::tiff::Ifd, data: &[u8], bo: ByteOrder) -> Option<CfaPattern> {
    let dim = ifd.u64_vec(data, bo, tags::CFA_REPEAT_PATTERN_DIM, 2);
    let pat = ifd.bytes_val(data, bo, tags::CFA_PATTERN)?;
    if dim.len() == 2 && dim[0] == 2 && dim[1] == 2 && pat.len() >= 4 {
        CfaPattern::new(2, 2, pat[..4].to_vec()).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orf_compressed_row0_om1_prefix() {
        // First 12 bytes after 7-byte header from empirical 12-bit IIRO bitstream:
        // decodes [314, 328, 319, 328, 314, 320, 308, 320]
        let stream: [u8; 12] = [
            0x41, 0xE0, 0x09, 0x59, 0x64, 0xDE, 0x32, 0x3A, 0x02, 0x2B, 0x2C, 0xE6,
        ];
        let out = decode_orf_compressed(&stream, 8, 1, AllocPref::default(), &how_far::NoPulse)
            .expect("decode 8 pixels");
        assert_eq!(out, [314, 328, 319, 328, 314, 320, 308, 320]);
    }

    #[test]
    fn orf_compressed_escape_12_zeros_prefix() {
        // First 12 bytes after 7-byte header with two 12-zero escapes (1201, 1667)
        // followed by normal adaptive pixels (1226, 1659).
        let stream: [u8; 12] = [
            0x20, 0x00, 0x04, 0xB8, 0xC0, 0x00, 0x0D, 0x42, 0xCA, 0xCA, 0x8F, 0x4F,
        ];
        let out = decode_orf_compressed(&stream, 4, 1, AllocPref::default(), &how_far::NoPulse)
            .expect("decode 4 pixels");
        assert_eq!(out, [1201, 1667, 1226, 1659]);
    }

    #[test]
    fn orf_unpack_12be_pair() {
        let src = [0x3A, 0x18, 0x4F, 0x3A, 0x38, 0x20];
        let mut dst = [0u16; 4];
        unpack_12be_row(&src, &mut dst);
        assert_eq!(dst, [929, 2127, 931, 2080]);
    }
}
