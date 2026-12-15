//! Panasonic / Leica RW2 / RWL container and V4 bitstream decoder.
//!
//! Supports:
//! - Panasonic RW2 / Leica RWL (`II\x55\x00` TIFF variant) metadata parsing:
//!   sensor dimensions (`0x0002`/`0x0003`), active sensor borders (`0x0004`–`0x0007`),
//!   CFA phase (`0x0009`), bit depth (`0x000A`), white/linearity limits (`0x000E`–`0x0010`),
//!   per-channel black levels (`0x001C`–`0x001E`), as-shot white balance (`0x0024`–`0x0026`,
//!   fallback `0x0011`/`0x0012`), raw format (`0x002D`), and raw offset (`0x0118`/`0x0111`).
//! - Panasonic V4 (`RawFormat = 4`) rotated 16 KiB chunk / 16-byte (14-pixel) self-synchronizing
//!   delta bitstream decoder with exact first-nonzero 12-bit escape and lower-clamped shift groups.
//! - Uncompressed 12-bit packed / 16-bit LE fallback when `RawFormat != 4`.
//!
//! Parses Panasonic/Leica RAW TIFF/EXIF tags and V4 compressed strips.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;

use crate::dng::{
    BlackLevelSpec, CfaPattern, DngColorProfile, RawData, RawImage, RawMetadata, SensorLayout,
};
use crate::error::{AllocPref, ParseError, Result, alloc_zeroed};
use crate::limits::DecodeLimits;
use crate::tags;
use crate::tiff::{ByteOrder, TiffFile, TiffKind};
use crate::unpack::unpack_u16_row;
use crate::xmp::extract_xmp_checked;

/// Chunk byte size for Panasonic V4 rotated-chunk compression (`16 KiB = 1024 × 16-byte blocks`).
const RW2_V4_CHUNK_BYTES: usize = 0x4000;
/// Starting byte offset inside each `0x4000`-byte Panasonic V4 chunk (`8184`).
const RW2_V4_ROTATE_OFFSET: usize = 0x1FF8;
/// Pixels decoded per 16-byte Panasonic V4 block.
const RW2_V4_PIXELS_PER_BLOCK: usize = 14;
/// Shift lookup table indexed by the 2-bit shift code in each 3-pixel group.
const RW2_V4_SHIFTS: [u32; 4] = [0, 1, 2, 4];

/// Internal RW2 raw-stream descriptor built during metadata probing.
struct Rw2StreamInfo {
    raw_offset: usize,
    raw_format: u16,
}

/// Probe Panasonic RW2 / Leica RWL metadata without decoding sensor pixels.
pub fn probe_rw2(data: &[u8], limits: &DecodeLimits) -> Result<RawMetadata> {
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 1024)?;
    let (meta, _) = build_rw2_metadata(data, &tiff, limits)?;
    Ok(meta)
}

/// Decode a Panasonic RW2 / Leica RWL file into raw 16-bit sensor samples.
pub fn decode_rw2(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 1024)?;
    let (meta, info) = build_rw2_metadata(data, &tiff, limits)?;
    let limits = &limits.after_reserving(meta.xmp_bytes())?;

    let w = meta.width as usize;
    let h = meta.height as usize;
    let total_samples = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("RW2 dimension overflow".into())))?;
    limits.check_image_allocation(meta.width, meta.height, 1, 2)?;

    let raw_slice = data.get(info.raw_offset..).ok_or_else(|| {
        at!(ParseError::UnexpectedEof(format!(
            "RW2 raw data offset {} exceeds file length {}",
            info.raw_offset,
            data.len()
        )))
    })?;

    let samples = match info.raw_format {
        4 => decode_rw2_v4(raw_slice, total_samples, limits.alloc_pref(), pulse)?,
        _ => decode_rw2_uncompressed(
            raw_slice,
            w,
            h,
            meta.bits_per_sample,
            tiff.byte_order(),
            limits.alloc_pref(),
            pulse,
        )?,
    };

    Ok(RawImage {
        metadata: meta,
        data: RawData::U16(samples),
    })
}

fn build_rw2_metadata(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Result<(RawMetadata, Rw2StreamInfo)> {
    if tiff.kind() != TiffKind::PanasonicRw2 {
        return Err(at!(ParseError::Malformed(
            "expected Panasonic RW2/RWL header (II\\x55\\x00)".into()
        )));
    }
    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();

    let width = ifd0
        .u32_val(data, bo, tags::PANASONIC_SENSOR_WIDTH)
        .or_else(|| ifd0.u32_val(data, bo, tags::IMAGE_WIDTH))
        .ok_or_else(|| at!(ParseError::Malformed("RW2 missing SensorWidth".into())))?;
    let height = ifd0
        .u32_val(data, bo, tags::PANASONIC_SENSOR_HEIGHT)
        .or_else(|| ifd0.u32_val(data, bo, tags::IMAGE_LENGTH))
        .ok_or_else(|| at!(ParseError::Malformed("RW2 missing SensorHeight".into())))?;
    let bps = ifd0
        .u16_val(data, bo, tags::PANASONIC_BITS_PER_SAMPLE)
        .or_else(|| ifd0.u16_val(data, bo, tags::BITS_PER_SAMPLE))
        .unwrap_or(12);
    let orientation = ifd0.u16_val(data, bo, tags::ORIENTATION).unwrap_or(1);

    let make = ifd0
        .ascii_val(data, bo, tags::MAKE)
        .map(|s| String::from(s.trim()))
        .unwrap_or_else(|| String::from("Panasonic"));
    let model = ifd0
        .ascii_val(data, bo, tags::MODEL)
        .map(|s| String::from(s.trim()))
        .unwrap_or_default();

    limits.check_image_allocation(width, height, 1, 2)?;

    // CFA pattern from Panasonic tag 0x0009 (1=RGGB, 2=GRBG, 3=GBRG, 4=BGGR)
    let cfa_code = ifd0
        .u16_val(data, bo, tags::PANASONIC_CFA_PATTERN)
        .unwrap_or(1);
    let cfa = match cfa_code {
        1 => CfaPattern::rggb(),
        2 => CfaPattern::new(2, 2, alloc::vec![1, 0, 2, 1]).unwrap_or_else(|_| CfaPattern::rggb()),
        3 => CfaPattern::new(2, 2, alloc::vec![1, 2, 0, 1]).unwrap_or_else(|_| CfaPattern::rggb()),
        4 => CfaPattern::new(2, 2, alloc::vec![2, 1, 1, 0]).unwrap_or_else(|_| CfaPattern::rggb()),
        _ => CfaPattern::rggb(),
    };

    // Sensor active borders (tags 0x0004..0x0007: top, left, bottom, right)
    let top = ifd0
        .u32_val(data, bo, tags::PANASONIC_SENSOR_TOP_BORDER)
        .unwrap_or(0);
    let left = ifd0
        .u32_val(data, bo, tags::PANASONIC_SENSOR_LEFT_BORDER)
        .unwrap_or(0);
    let bottom = ifd0
        .u32_val(data, bo, tags::PANASONIC_SENSOR_BOTTOM_BORDER)
        .unwrap_or(height);
    let right = ifd0
        .u32_val(data, bo, tags::PANASONIC_SENSOR_RIGHT_BORDER)
        .unwrap_or(width);

    let (default_crop_origin, default_crop_size) =
        if right > left && bottom > top && right <= width && bottom <= height {
            (
                [f64::from(left), f64::from(top)],
                [f64::from(right - left), f64::from(bottom - top)],
            )
        } else {
            ([0.0, 0.0], [f64::from(width), f64::from(height)])
        };

    // Per-channel black levels from 0x001C..0x001E (R, G, B), mapped to the 2x2 CFA layout.
    // Panasonic 12-bit RW2/RWL sensors store black level relative to an implicit +15 pedestal
    // offset (empirically verified across all 5 CC0 Panasonic/Leica bodies, including DMC-GF1
    // where tags 0x001C..0x001E are 0 and active sensor floor sits at ~15-16).
    let bl_r = ifd0.u32_val(data, bo, tags::PANASONIC_BLACK_LEVEL_RED);
    let bl_g = ifd0.u32_val(data, bo, tags::PANASONIC_BLACK_LEVEL_GREEN);
    let bl_b = ifd0.u32_val(data, bo, tags::PANASONIC_BLACK_LEVEL_BLUE);
    let black_level = match (bl_r, bl_g, bl_b) {
        (Some(r), Some(g), Some(b)) => {
            let offset = if bps == 12 { 15.0 } else { 0.0 };
            let rgb = [
                f64::from(r) + offset,
                f64::from(g) + offset,
                f64::from(b) + offset,
            ];
            let levels: Vec<f64> = cfa
                .colors()
                .iter()
                .map(|&ch| rgb[usize::from(ch.min(2))])
                .collect();
            BlackLevelSpec {
                repeat_dim: [2, 2],
                levels,
                delta_h: Vec::new(),
                delta_v: Vec::new(),
            }
        }
        _ => BlackLevelSpec::default(),
    };

    // White level: tags 0x000E..0x0010 (LinearityLimitRed/Green/Blue), clamped to bit-depth max
    // (some older 12-bit bodies such as DMC-GF1 write 16383 in LinearityLimit even though data is 12-bit).
    let max_for_bps = f64::from((1u32 << bps.clamp(8, 16)) - 1);
    let wl_vals = [
        ifd0.u32_val(data, bo, tags::PANASONIC_LINEARITY_LIMIT_RED),
        ifd0.u32_val(data, bo, tags::PANASONIC_LINEARITY_LIMIT_GREEN),
        ifd0.u32_val(data, bo, tags::PANASONIC_LINEARITY_LIMIT_BLUE),
    ];
    let wl = wl_vals
        .into_iter()
        .flatten()
        .filter(|&v| v > 255)
        .map(f64::from)
        .min_by(|a, b| a.total_cmp(b))
        .map(|v| v.min(max_for_bps))
        .unwrap_or(max_for_bps);

    // As-shot white balance: prefer 0x0024..0x0026 (WBRed/Green/BlueLevel), fallback 0x0011/0x0012
    let as_shot_neutral = match (
        ifd0.u32_val(data, bo, tags::PANASONIC_WB_RED_LEVEL),
        ifd0.u32_val(data, bo, tags::PANASONIC_WB_GREEN_LEVEL),
        ifd0.u32_val(data, bo, tags::PANASONIC_WB_BLUE_LEVEL),
    ) {
        (Some(r), Some(g), Some(b)) if r > 0 && g > 0 && b > 0 => {
            let g_f = f64::from(g);
            Some([
                (g_f / f64::from(r)).clamp(1e-4, 10.0),
                1.0,
                (g_f / f64::from(b)).clamp(1e-4, 10.0),
            ])
        }
        _ => match (
            ifd0.u32_val(data, bo, tags::PANASONIC_RED_BALANCE),
            ifd0.u32_val(data, bo, tags::PANASONIC_BLUE_BALANCE),
        ) {
            (Some(rb), Some(bb)) if rb > 0 && bb > 0 => Some([
                (256.0 / f64::from(rb)).clamp(1e-4, 10.0),
                1.0,
                (256.0 / f64::from(bb)).clamp(1e-4, 10.0),
            ]),
            _ => None,
        },
    };

    // Raw data offset: prefer tag 0x0118 (RawDataOffset); fallback to StripOffsets (0x0111) if != 0xFFFFFFFF
    let raw_offset_u64 = ifd0
        .u64_val(data, bo, tags::PANASONIC_RAW_DATA_OFFSET)
        .or_else(|| {
            ifd0.u64_val(data, bo, tags::STRIP_OFFSETS)
                .filter(|&v| v != u64::from(u32::MAX))
        })
        .ok_or_else(|| at!(ParseError::Malformed("RW2 missing RawDataOffset".into())))?;
    let raw_offset = usize::try_from(raw_offset_u64)
        .map_err(|_| at!(ParseError::Malformed("RW2 raw offset overflow".into())))?;

    let raw_format = ifd0
        .u16_val(data, bo, tags::PANASONIC_RAW_FORMAT)
        .unwrap_or(4);
    if raw_format != 4 {
        return Err(at!(ParseError::UnsupportedFeature(format!(
            "Panasonic RW2 RawFormat {raw_format}"
        ))));
    }

    // XMP: search main TIFF and embedded preview JPEG (`0x002E`) if present
    let xmp = match extract_xmp_checked(data, limits)? {
        Some(xmp) => Some(xmp),
        None => extract_xmp_checked(
            ifd0.bytes_val(data, bo, tags::PANASONIC_JPG_FROM_RAW)
                .unwrap_or_default(),
            limits,
        )?,
    };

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
        compression: if raw_format == 4 {
            tags::COMPRESSION_UNCOMPRESSED
        } else {
            raw_format
        },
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
        xmp,
        is_tiled: false,
        tile_width: width,
        tile_height: height,
        strip_or_tile_count: 1,
    };

    Ok((
        meta,
        Rw2StreamInfo {
            raw_offset,
            raw_format,
        },
    ))
}

/// Decode a single 16-byte Panasonic V4 block into 14 raw sensor samples.
///
/// Each 16-byte block is read as a single 128-bit little-endian integer (`blk[15]` is MSB,
/// `blk[0]` is LSB) and consumed MSB-first:
/// - For each pixel `i` in `0..14` (parity `c = i & 1`):
///   - When `i % 3 == 2` (`i = 2, 5, 8, 11`), read a 2-bit shift selector indexing `[0, 1, 2, 4]`.
///   - Read an 8-bit field `j`.
///   - Before parity `c` has emitted its first non-zero value: if `j != 0` or `i >= 12` (the last
///     pixel of parity `c`, guaranteeing all 128 bits are consumed), read 4 more bits to form the
///     12-bit literal `(j << 4) | lo4`; otherwise emit `0`.
///   - Once parity `c` is active:
///     - `j == 0` repeats `pred[c]`.
///     - `shift == 4` replaces the upper 8 bits while preserving the low 4 bits: `(j << 4) | (pred[c] & 0xF)`.
///     - `shift in {0, 1, 2}` clamps `pred[c] >> shift` below at `128`, adds `(j - 128)`, and
///       preserves the low `shift` bits (unclamped above 4095).
#[inline]
pub(crate) fn decode_rw2_v4_block(blk: [u8; 16]) -> [u16; RW2_V4_PIXELS_PER_BLOCK] {
    let v = u128::from_le_bytes(blk);
    let mut pos = 128u32;
    let mut pred = [0i32; 2];
    let mut non_zero = [false; 2];
    let mut sh = 0u32;
    let mut out = [0u16; RW2_V4_PIXELS_PER_BLOCK];

    for (i, slot) in out.iter_mut().enumerate() {
        let c = i & 1;
        if i % 3 == 2 {
            pos -= 2;
            sh = RW2_V4_SHIFTS[((v >> pos) & 3) as usize];
        }
        pos -= 8;
        let j = ((v >> pos) & 0xFF) as i32;

        let val = if !non_zero[c] {
            if j != 0 || i >= 12 {
                pos -= 4;
                let lit = (j << 4) | (((v >> pos) & 0xF) as i32);
                pred[c] = lit;
                non_zero[c] = true;
                lit
            } else {
                0
            }
        } else if j == 0 {
            pred[c]
        } else if sh == 4 {
            let nv = (j << 4) | (pred[c] & 0xF);
            pred[c] = nv;
            nv
        } else {
            let hi = (pred[c] >> sh).max(128);
            let lo = pred[c] & ((1 << sh) - 1);
            let nv = ((hi + j - 128) << sh) | lo;
            pred[c] = nv;
            nv
        };

        *slot = val.clamp(0, i32::from(u16::MAX)) as u16;
    }

    out
}

/// Decode a Panasonic V4 (`RawFormat = 4`) rotated-chunk stream into `total_samples` pixels.
fn decode_rw2_v4(
    raw: &[u8],
    total_samples: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let total_blocks = total_samples.div_ceil(RW2_V4_PIXELS_PER_BLOCK);
    let needed_bytes = total_blocks
        .checked_mul(16)
        .ok_or_else(|| at!(ParseError::Malformed("RW2 V4 byte count overflow".into())))?;
    if raw.len() < needed_bytes {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "RW2 V4 stream has {} bytes, need at least {needed_bytes} for {total_samples} pixels",
            raw.len()
        ))));
    }

    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total_samples)?;
    let mut written = 0usize;
    let mut chunk_start = 0usize;

    while written < total_samples {
        pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        let remaining_bytes = raw.len().saturating_sub(chunk_start);
        if remaining_bytes < 16 {
            return Err(at!(ParseError::UnexpectedEof(
                "RW2 V4 stream truncated mid-chunk".into()
            )));
        }

        if remaining_bytes >= RW2_V4_CHUNK_BYTES {
            let chunk = &raw[chunk_start..chunk_start + RW2_V4_CHUNK_BYTES];
            let blocks_in_chunk = RW2_V4_CHUNK_BYTES / 16;
            for b in 0..blocks_in_chunk {
                if written >= total_samples {
                    break;
                }
                let off = (RW2_V4_ROTATE_OFFSET + b * 16) & (RW2_V4_CHUNK_BYTES - 1);
                let mut blk = [0u8; 16];
                if off + 16 <= RW2_V4_CHUNK_BYTES {
                    blk.copy_from_slice(&chunk[off..off + 16]);
                } else {
                    let first = RW2_V4_CHUNK_BYTES - off;
                    blk[..first].copy_from_slice(&chunk[off..]);
                    blk[first..].copy_from_slice(&chunk[..16 - first]);
                }
                let px = decode_rw2_v4_block(blk);
                let take = RW2_V4_PIXELS_PER_BLOCK.min(total_samples - written);
                out[written..written + take].copy_from_slice(&px[..take]);
                written += take;
            }
            chunk_start += RW2_V4_CHUNK_BYTES;
        } else {
            // Trailing partial chunk (< 16 KiB): read linear 16-byte blocks
            let chunk = &raw[chunk_start..];
            for &blk in chunk.as_chunks::<16>().0 {
                if written >= total_samples {
                    break;
                }
                let px = decode_rw2_v4_block(blk);
                let take = RW2_V4_PIXELS_PER_BLOCK.min(total_samples - written);
                out[written..written + take].copy_from_slice(&px[..take]);
                written += take;
            }
            break;
        }
    }

    Ok(out)
}

/// Fallback uncompressed RW2 decoder (12-bit packed or 16-bit LE).
fn decode_rw2_uncompressed(
    raw: &[u8],
    w: usize,
    h: usize,
    bps: u16,
    bo: ByteOrder,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let total_samples = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("RW2 dimension overflow".into())))?;
    let eff_bps = if raw.len() >= total_samples.saturating_mul(2) {
        16
    } else {
        bps
    };
    let row_bytes = (w * usize::from(eff_bps)).div_ceil(8);
    let needed = row_bytes
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("RW2 row byte overflow".into())))?;
    if raw.len() < needed {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "RW2 uncompressed stream has {} bytes, need {needed}",
            raw.len()
        ))));
    }

    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total_samples)?;
    for y in 0..h {
        if (y & 63) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        let src = &raw[y * row_bytes..(y + 1) * row_bytes];
        let dst = &mut out[y * w..(y + 1) * w];
        unpack_u16_row(src, dst, eff_bps, bo)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rw2_v4_block_all_4095() {
        let blk = [0xFFu8; 16];
        let px = decode_rw2_v4_block(blk);
        assert_eq!(px, [4095u16; 14]);
    }

    #[test]
    fn rw2_v4_block_trailing_12bit_escape_at_i12_i13() {
        // Empirical edge case: pixels 0..12 are 0, so both parities stay inactive until i=12,13
        // where 12-bit literals 15 and 3840 occupy the final 24 bits.
        let blk: [u8; 16] = [
            0x00, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let px = decode_rw2_v4_block(blk);
        assert_eq!(px, [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 15, 3840]);
    }

    #[test]
    fn rw2_v4_block_low_clamp_and_shift4() {
        // Block with shift=4 (sh=3) replacing high 8 bits while preserving low 4 bits,
        // and shift=2 exceeding 4095 (unclamped above 4095).
        let blk: [u8; 16] = [
            0xFB, 0x08, 0xFB, 0x08, 0xFB, 0x08, 0xFB, 0x07, 0xFC, 0x08, 0xFC, 0x09, 0xFC, 0x08,
            0xFC, 0x07,
        ];
        let px = decode_rw2_v4_block(blk);
        assert_eq!(
            px,
            [
                127, 3080, 3855, 632, 3855, 647, 3919, 646, 4183, 382, 4447, 505, 4327, 628
            ]
        );
    }

    #[test]
    fn rw2_v4_block_zero_delta_repeats_pred() {
        // Block where d=0 after non_zero=true keeps previous parity pixel unchanged.
        let blk: [u8; 16] = [
            0x00, 0x90, 0x7F, 0xB8, 0xE5, 0x49, 0x82, 0x68, 0xD8, 0xC7, 0x99, 0x1F, 0x25, 0xA5,
            0x20, 0x0D,
        ];
        let px = decode_rw2_v4_block(blk);
        assert_eq!(
            px,
            [
                210, 165, 230, 163, 205, 160, 211, 168, 229, 161, 211, 160, 227, 160
            ]
        );
    }

    #[test]
    fn rw2_v4_block_delayed_first_nonzero() {
        // Block where pixel 0 is 0 (8-bit zero) and first nonzero even pixel appears at i=2.
        let blk: [u8; 16] = [
            0x86, 0x8A, 0x80, 0xEC, 0x0D, 0x16, 0x82, 0xB7, 0x87, 0x08, 0xE6, 0x61, 0x2B, 0x60,
            0x09, 0x00,
        ];
        let px = decode_rw2_v4_block(blk);
        assert_eq!(
            px,
            [
                0, 150, 173, 157, 197, 165, 192, 157, 197, 160, 192, 160, 202, 166
            ]
        );
    }
}
