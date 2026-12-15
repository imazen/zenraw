//! Canon CR2 container, slice un-striper, and sRAW/Bayer decoder.
//!
//! Supports:
//! - Full Bayer CR2 (12-bit and 14-bit LJPEG-92, `Nf = 2` or `Nf = 4`),
//!   with exact CR2 vertical slice un-striping (`0xC640` `CR2Slice = [n, w, last_w]`).
//! - Canon sRAW / mRAW subsampled 15-bit YCbCr LJPEG-92 (`Nf = 3`, `H = 2, V = 1` or `2x2`),
//!   un-sliced and decoded into 3-spp linear RGB (`SensorLayout::LinearRaw`).
//! - Canon MakerNote `SensorInfo` (`0x00E0`) active crop borders, `ColorData` (`0x4001`)
//!   white balance & specular white level, and physical optical-black border measurement
//!   for bodies whose `ColorData` omits explicit black levels.

use alloc::borrow::Cow;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;

use crate::dng::{
    BlackLevelSpec, CfaPattern, DngColorProfile, RawData, RawImage, RawMetadata, SensorLayout,
};
use crate::error::{AllocPref, LimitKind, ParseError, Result, alloc_zeroed};
use crate::limits::DecodeLimits;
use crate::ljpeg::{LjpegHeader, decode_ljpeg, parse_ljpeg_header};
use crate::makernote::{CanonMakerNote, parse_canon_makernote_result};
use crate::tags;
use crate::tiff::{Ifd, TiffFile, parse_classic_ifd_at};
use crate::xmp::extract_xmp_checked;

/// Parsed CR2 RAW IFD descriptor.
struct Cr2RawLocation {
    strip_offset: usize,
    strip_len: usize,
    slices: [usize; 3], // [n_slices, slice_w, last_slice_w]
    sraw_type: u32,
    sof: LjpegHeader,
    is_sraw: bool,
    raw_width: usize,
    raw_height: usize,
}

/// Probe Canon CR2 metadata in O(header) without decoding any LJPEG entropy data.
pub fn probe_cr2(data: &[u8], limits: &DecodeLimits) -> Result<RawMetadata> {
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 34 * 1024)?;
    let (meta, _, _) = build_cr2_metadata(data, &tiff, limits)?;
    Ok(meta)
}

/// Decode a Canon CR2 file into raw sensor samples (`RawImage`).
pub fn decode_cr2(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 34 * 1024)?;
    let (mut meta, loc, mk) = build_cr2_metadata(data, &tiff, limits)?;
    let limits = &limits.after_reserving(meta.xmp_bytes())?;

    if meta.sensor_layout == SensorLayout::LinearRaw {
        return Err(at!(ParseError::UnsupportedFeature(
            "Canon CR2 sRAW/mRAW".into()
        )));
    }
    let strip = data
        .get(loc.strip_offset..loc.strip_offset + loc.strip_len)
        .ok_or_else(|| {
            at!(ParseError::UnexpectedEof(
                "CR2 raw strip out of bounds".into()
            ))
        })?;

    let sensor_samples = u64::from(meta.width)
        .saturating_mul(u64::from(meta.height))
        .saturating_mul(u64::from(meta.samples_per_pixel));
    let max_samples = limits
        .max_pixels()
        .saturating_mul(u64::from(meta.samples_per_pixel).max(2))
        .min(limits.max_memory_bytes() / 2)
        .min(usize::MAX as u64) as usize;
    let working = if loc.is_sraw { 8 } else { 4 };
    limits.check_working_memory(
        sensor_samples
            .saturating_mul(working)
            .saturating_add(crate::ljpeg::HEADER_HEAP_BYTES),
    )?;

    let lj = decode_ljpeg(
        strip,
        Some(loc.sof.height),
        max_samples,
        limits.alloc_pref(),
        pulse,
    )?;

    if loc.is_sraw {
        let rgb = decode_cr2_sraw(&lj.samples, &loc, mk.as_ref(), limits.alloc_pref(), pulse)?;
        Ok(RawImage {
            metadata: meta,
            data: RawData::U16(rgb),
        })
    } else {
        let samples = unsplice_cr2_bayer(
            &lj.samples,
            loc.raw_width,
            loc.raw_height,
            loc.slices,
            limits.alloc_pref(),
            pulse,
        )?;

        // Measure optical-black border per Bayer phase if ColorData did not provide black levels
        if mk.as_ref().and_then(|m| m.black_levels).is_none()
            && let Some(measured) = measure_optical_black_bayer(
                &samples,
                loc.raw_width,
                loc.raw_height,
                meta.active_area,
            )
        {
            meta.black_level = BlackLevelSpec {
                repeat_dim: [2, 2],
                levels: alloc::vec![measured[0], measured[1], measured[2], measured[3]],
                delta_h: Vec::new(),
                delta_v: Vec::new(),
            };
        }

        Ok(RawImage {
            metadata: meta,
            data: RawData::U16(samples),
        })
    }
}

fn find_cr2_raw_ifd<'a>(
    data: &[u8],
    tiff: &'a TiffFile,
    limits: &DecodeLimits,
) -> Result<Cow<'a, Ifd>> {
    let bo = tiff.byte_order();
    // Standard CR2 header stores IFD3 (RAW IFD) offset in bytes 12..16
    if data.len() >= 16 && &data[8..12] == b"CR\x02\x00" {
        let raw_ifd_off = u32::from_le_bytes([data[12], data[13], data[14], data[15]]) as u64;
        if raw_ifd_off > 0 && (raw_ifd_off as usize) < data.len() {
            if let Some(ifd) = tiff.ifds().iter().find(|ifd| ifd.offset() == raw_ifd_off)
                && ifd.entry(tags::STRIP_OFFSETS).is_some()
            {
                return Ok(Cow::Borrowed(ifd));
            }
            match parse_classic_ifd_at(data, raw_ifd_off, bo, limits) {
                Ok(ifd) if ifd.entry(tags::STRIP_OFFSETS).is_some() => return Ok(Cow::Owned(ifd)),
                Err(error) if error.error().is_allocation_error() => return Err(error),
                _ => {}
            }
        }
    }

    // Fallback: search main IFD chain for CR2 RAW IFD carrying CR2_SLICE or CR2_RAW_IFD_FLAG
    for ifd in tiff.ifds().iter().rev() {
        if ifd.entry(tags::STRIP_OFFSETS).is_some()
            && (ifd.entry(tags::CR2_SLICE).is_some() || ifd.entry(tags::CR2_RAW_IFD_FLAG).is_some())
        {
            return Ok(Cow::Borrowed(ifd));
        }
    }

    Err(at!(ParseError::Malformed(
        "CR2 file missing RAW IFD3".into()
    )))
}

fn build_cr2_metadata(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Result<(RawMetadata, Cr2RawLocation, Option<CanonMakerNote>)> {
    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();
    let raw_ifd = find_cr2_raw_ifd(data, tiff, limits)?;
    let limits = &limits.after_reserving(match &raw_ifd {
        Cow::Borrowed(_) => 0,
        Cow::Owned(ifd) => ifd.heap_bytes(),
    })?;

    let strip_off_u64 = raw_ifd
        .u64_val(data, bo, tags::STRIP_OFFSETS)
        .ok_or_else(|| {
            at!(ParseError::Malformed(
                "CR2 RAW IFD missing StripOffsets".into()
            ))
        })?;
    let strip_offset = usize::try_from(strip_off_u64)
        .map_err(|_| at!(ParseError::Malformed("CR2 strip offset overflow".into())))?;
    let strip_len = raw_ifd
        .u64_val(data, bo, tags::STRIP_BYTE_COUNTS)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or_else(|| data.len().saturating_sub(strip_offset));
    if strip_offset
        .checked_add(strip_len)
        .is_none_or(|end| end > data.len())
    {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "CR2 raw strip [{strip_offset}..+{strip_len}] exceeds file length {}",
            data.len()
        ))));
    }

    let sof = parse_ljpeg_header(&data[strip_offset..strip_offset + strip_len])?;
    let sraw_type = raw_ifd.u32_val(data, bo, tags::CR2_SRAW_TYPE).unwrap_or(0);
    let slice_vec = raw_ifd.u64_vec(data, bo, tags::CR2_SLICE, 4);
    let raw_slices = if slice_vec.len() >= 3 {
        [
            slice_vec[0] as usize,
            slice_vec[1] as usize,
            slice_vec[2] as usize,
        ]
    } else {
        [0, 0, 0]
    };

    let all_1x1 = sof.components.iter().all(|&(_, h, v)| h == 1 && v == 1);
    let is_sraw = !all_1x1 && sof.components.len() == 3;

    let (raw_width, raw_height, spp, layout, cfa) = if is_sraw {
        // Canon sRAW / mRAW: SOF3.X = Y-plane width, SOF3.Y = Y-plane height
        (sof.width, sof.height, 3u16, SensorLayout::LinearRaw, None)
    } else {
        let nf = sof.components.len();
        let total_samples = sof
            .width
            .checked_mul(sof.height)
            .and_then(|p| p.checked_mul(nf))
            .ok_or_else(|| at!(ParseError::Malformed("CR2 SOF3 size overflow".into())))?;

        let (rw, rh) = if raw_slices[2] > 0 {
            let rw = raw_slices[0]
                .checked_mul(raw_slices[1])
                .and_then(|a| a.checked_add(raw_slices[2]))
                .ok_or_else(|| at!(ParseError::Malformed("CR2 slice width overflow".into())))?;
            if rw == 0 || total_samples % rw != 0 {
                return Err(at!(ParseError::Malformed(format!(
                    "CR2 slice total width {rw} does not divide LJPEG sample count {total_samples}"
                ))));
            }
            (rw, total_samples / rw)
        } else {
            (sof.width * nf, sof.height)
        };

        (rw, rh, 1u16, SensorLayout::Bayer, Some(CfaPattern::rggb()))
    };

    let width_u32 = u32::try_from(raw_width).map_err(|_| {
        at!(ParseError::LimitExceeded(
            LimitKind::Dimension,
            "CR2 width overflow".into()
        ))
    })?;
    let height_u32 = u32::try_from(raw_height).map_err(|_| {
        at!(ParseError::LimitExceeded(
            LimitKind::Dimension,
            "CR2 height overflow".into()
        ))
    })?;
    limits.check_image_allocation(width_u32, height_u32, u32::from(spp), 2)?;

    let make = ifd0
        .ascii_val(data, bo, tags::MAKE)
        .map(|s| String::from(s.trim()))
        .unwrap_or_else(|| String::from("Canon"));
    let model = ifd0
        .ascii_val(data, bo, tags::MODEL)
        .map(|s| String::from(s.trim()))
        .unwrap_or_default();
    let orientation = ifd0.u16_val(data, bo, tags::ORIENTATION).unwrap_or(1);

    let mk = parse_canon_makernote_result(data, tiff, limits).transpose()?;

    // ActiveArea from Canon SensorInfo (0x00E0) when valid and aligned within sensor bounds
    let active_area = mk
        .as_ref()
        .and_then(|m| m.sensor_active_area)
        .filter(|&[t, l, b, r]| b > t && r > l && b <= height_u32 && r <= width_u32)
        .unwrap_or([0, 0, height_u32, width_u32]);

    let active_w = f64::from(active_area[3] - active_area[1]);
    let active_h = f64::from(active_area[2] - active_area[0]);

    let black_level = match mk.as_ref().and_then(|m| m.black_levels) {
        Some(bl) if !is_sraw => BlackLevelSpec {
            repeat_dim: [2, 2],
            levels: alloc::vec![bl[0], bl[1], bl[2], bl[3]],
            delta_h: Vec::new(),
            delta_v: Vec::new(),
        },
        _ => BlackLevelSpec::default(),
    };

    let default_wl = if is_sraw {
        16383.0
    } else {
        f64::from((1u32 << sof.precision.clamp(8, 16)) - 1)
    };
    let wl = if is_sraw {
        16383.0
    } else {
        mk.as_ref()
            .and_then(|m| m.white_level)
            .unwrap_or(default_wl)
    };

    let as_shot_neutral = mk.as_ref().and_then(|m| m.wb_rggb).map(|wb| {
        let g = 0.5 * (wb[1] + wb[2]);
        let r_n = (g / wb[0]).clamp(1e-4, 10.0);
        let b_n = (g / wb[3]).clamp(1e-4, 10.0);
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
        width: width_u32,
        height: height_u32,
        samples_per_pixel: spp,
        bits_per_sample: u16::from(sof.precision),
        sample_format: tags::SAMPLE_FORMAT_UINT,
        compression: tags::COMPRESSION_OLD_JPEG,
        predictor: tags::PREDICTOR_NONE,
        planar_configuration: 1,
        photometric: if is_sraw {
            tags::PHOTOMETRIC_LINEAR_RAW
        } else {
            tags::PHOTOMETRIC_CFA
        },
        orientation,
        sensor_layout: layout,
        cfa,
        active_area,
        masked_areas: Vec::new(),
        default_crop_origin: [0.0, 0.0],
        default_crop_size: [active_w, active_h],
        default_scale: [1.0, 1.0],
        black_level,
        white_level: alloc::vec![wl; usize::from(spp)],
        linearization_table: None,
        color_profile,
        opcode_list_1: Vec::new(),
        opcode_list_2: Vec::new(),
        opcode_list_3: Vec::new(),
        xmp: extract_xmp_checked(data, limits)?,
        is_tiled: false,
        tile_width: width_u32,
        tile_height: height_u32,
        strip_or_tile_count: 1,
    };

    let loc = Cr2RawLocation {
        strip_offset,
        strip_len,
        slices: raw_slices,
        sraw_type,
        sof,
        is_sraw,
        raw_width,
        raw_height,
    };

    Ok((meta, loc, mk))
}

/// Reorder Canon CR2 vertical slices into a standard row-major `width × height` Bayer buffer.
pub(crate) fn unsplice_cr2_bayer(
    src: &[u16],
    width: usize,
    height: usize,
    slices: [usize; 3],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let total = width
        .checked_mul(height)
        .ok_or_else(|| at!(ParseError::Malformed("CR2 output size overflow".into())))?;
    if src.len() < total {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "CR2 LJPEG produced {} samples, expected {total}",
            src.len()
        ))));
    }

    let [n_slices, slice_w, last_slice_w] = slices;
    // Fast path: unsliced or single slice
    if n_slices == 0 || slice_w == 0 || (n_slices == 0 && last_slice_w == width) {
        return Ok(src[..total].to_vec());
    }

    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total)?;
    let mut src_pos = 0usize;

    for s in 0..=n_slices {
        let x0 = s * slice_w;
        let w_s = if s < n_slices { slice_w } else { last_slice_w };
        if x0 + w_s > width {
            return Err(at!(ParseError::Malformed(format!(
                "CR2 slice {s} [{x0}..+{w_s}] exceeds image width {width}"
            ))));
        }
        for r in 0..height {
            if (r & 127) == 0 {
                pulse.check().map_err(|e| at!(ParseError::from(e)))?;
            }
            let dst_off = r * width + x0;
            out[dst_off..dst_off + w_s].copy_from_slice(&src[src_pos..src_pos + w_s]);
            src_pos += w_s;
        }
    }

    Ok(out)
}

/// Measure per-2×2-Bayer-phase optical black level from the left masked border of a CR2 frame.
///
/// Canon CR2 sensors include a wide optical-black margin on the left (`0..active_left`).
/// Sampling an interior strip (`col in 4..(left - 4)`, `row in 16..(height - 16)`) yields
/// the exact physical black level per CFA phase without relying on any external camera table.
fn measure_optical_black_bayer(
    samples: &[u16],
    width: usize,
    height: usize,
    active_area: [u32; 4],
) -> Option<[f64; 4]> {
    let left = active_area[1] as usize;
    if left < 12 || height < 48 {
        return None;
    }
    let c_start = 4usize;
    let c_end = left.saturating_sub(4).min(width);
    let r_start = 16usize;
    let r_end = height.saturating_sub(16);
    if c_end <= c_start + 4 || r_end <= r_start + 4 {
        return None;
    }

    let mut sums = [0u64; 4];
    let mut cnts = [0u64; 4];
    for r in r_start..r_end {
        let row = &samples[r * width..(r + 1) * width];
        let rp = (r & 1) << 1;
        for (c, &v) in row.iter().enumerate().take(c_end).skip(c_start) {
            let phase = rp | (c & 1);
            sums[phase] += u64::from(v);
            cnts[phase] += 1;
        }
    }
    if cnts.contains(&0) {
        return None;
    }
    let mut out = [0.0f64; 4];
    for i in 0..4 {
        out[i] = ((sums[i] as f64 / cnts[i] as f64) + 0.5) as u64 as f64;
    }
    Some(out)
}

/// Decode Canon sRAW / mRAW (`Nf = 3`, subsampled `2x1` or `2x2` YCbCr) into 3-spp linear RGB.
fn decode_cr2_sraw(
    ljpeg_samples: &[u16],
    loc: &Cr2RawLocation,
    mk: Option<&CanonMakerNote>,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let w = loc.raw_width;
    let h = loc.raw_height;
    let (_, hs0, vs0) = loc.sof.components[0];
    if hs0 != 2 || (vs0 != 1 && vs0 != 2) {
        return Err(at!(ParseError::UnsupportedFeature(format!(
            "unsupported Canon sRAW sampling {hs0}x{vs0}"
        ))));
    }

    let mcu_samples = hs0 * vs0 + 2; // 4 for 2x1 (4:2:2), 6 for 2x2 (4:2:0)
    let mcu_cols = w / hs0;
    let mcu_rows = h / vs0;
    let row_samples = mcu_cols * mcu_samples;
    let expected_total = row_samples * mcu_rows;
    if ljpeg_samples.len() < expected_total {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "CR2 sRAW LJPEG produced {} samples, expected {expected_total}",
            ljpeg_samples.len()
        ))));
    }

    // 1. Un-slice vertical slices of MCU sample rows into row-major MCU rows
    let unstriped = unsplice_cr2_bayer(
        ljpeg_samples,
        row_samples,
        mcu_rows,
        loc.slices,
        alloc_pref,
        pulse,
    )?;

    // 2. Unpack Y, Cb, Cr planes (Cb/Cr are 15-bit signed offset by 1<<14 = 16384 in sRAW)
    let mut y_plane: Vec<i32> = alloc_zeroed(alloc_pref, true, w * h)?;
    let mut cb_plane: Vec<i32> = alloc_zeroed(alloc_pref, true, mcu_cols * mcu_rows)?;
    let mut cr_plane: Vec<i32> = alloc_zeroed(alloc_pref, true, mcu_cols * mcu_rows)?;

    for my in 0..mcu_rows {
        if (my & 63) == 0 {
            pulse.check().map_err(|e| at!(ParseError::from(e)))?;
        }
        let mcu_row = &unstriped[my * row_samples..(my + 1) * row_samples];
        for mx in 0..mcu_cols {
            let base = mx * mcu_samples;
            if vs0 == 1 {
                // 4:2:2: [Y0, Y1, Cb, Cr]
                y_plane[my * w + mx * 2] = i32::from(mcu_row[base]);
                y_plane[my * w + mx * 2 + 1] = i32::from(mcu_row[base + 1]);
                cb_plane[my * mcu_cols + mx] = i32::from(mcu_row[base + 2]) - 16384;
                cr_plane[my * mcu_cols + mx] = i32::from(mcu_row[base + 3]) - 16384;
            } else {
                // 4:2:0: [Y00, Y01, Y10, Y11, Cb, Cr]
                let y0 = my * 2;
                let x0 = mx * 2;
                y_plane[y0 * w + x0] = i32::from(mcu_row[base]);
                y_plane[y0 * w + x0 + 1] = i32::from(mcu_row[base + 1]);
                y_plane[(y0 + 1) * w + x0] = i32::from(mcu_row[base + 2]);
                y_plane[(y0 + 1) * w + x0 + 1] = i32::from(mcu_row[base + 3]);
                cb_plane[my * mcu_cols + mx] = i32::from(mcu_row[base + 4]) - 16384;
                cr_plane[my * mcu_cols + mx] = i32::from(mcu_row[base + 5]) - 16384;
            }
        }
    }

    // 3. Upsample chroma, convert Canon sRAW YCbCr -> linear RGB, and undo Canon's
    //    pre-subsampling measured WB (`ColorData[73..77]`) back into camera-native RGB
    //    so downstream `AsShotNeutral` applies the exact requested white balance.
    let inv_sraw_gain = match mk.and_then(|m| m.sraw_wb) {
        Some([mr, mg1, mg2, mb]) => {
            let mg = 0.5 * (mg1 + mg2);
            let gr = mg / mr;
            let gg = 1.0;
            let gb = mg / mb;
            // Normalize so max gain is 1.0 (never clips highlights on inversion)
            let max_g = gr.max(gg).max(gb);
            [gr / max_g, gg / max_g, gb / max_g]
        }
        None => [1.0, 1.0, 1.0],
    };

    let mut rgb: Vec<u16> = alloc_zeroed(alloc_pref, true, w * h * 3)?;
    let _sraw_ver = loc.sraw_type;
    for r in 0..h {
        if (r & 63) == 0 {
            pulse.check().map_err(|e| at!(ParseError::from(e)))?;
        }
        let cy = (r / vs0).min(mcu_rows - 1);
        for c in 0..w {
            let y = y_plane[r * w + c];
            let cx = c / 2;
            let (cb, cr) = if (c & 1) == 0 || cx + 1 >= mcu_cols {
                (cb_plane[cy * mcu_cols + cx], cr_plane[cy * mcu_cols + cx])
            } else {
                (
                    (cb_plane[cy * mcu_cols + cx] + cb_plane[cy * mcu_cols + cx + 1]) >> 1,
                    (cr_plane[cy * mcu_cols + cx] + cr_plane[cy * mcu_cols + cx + 1]) >> 1,
                )
            };
            // Canon sRAW encodes unscaled chroma differences Cr = R - Y, Cb = B - Y
            // over BT.601 luminance Y = 0.299*R + 0.587*G + 0.114*B:
            //   R = Y + Cr
            //   G = Y - (0.114/0.587)*Cb - (0.299/0.587)*Cr  (≈ Y - (795*Cb + 2086*Cr) >> 12)
            //   B = Y + Cb
            let rf = f64::from((y + cr).max(0)) * inv_sraw_gain[0];
            let gf = f64::from((y - ((cb * 795 + cr * 2086) >> 12)).max(0)) * inv_sraw_gain[1];
            let bf = f64::from((y + cb).max(0)) * inv_sraw_gain[2];
            let dst = (r * w + c) * 3;
            rgb[dst] = (rf + 0.5).clamp(0.0, 16383.0) as u16;
            rgb[dst + 1] = (gf + 0.5).clamp(0.0, 16383.0) as u16;
            rgb[dst + 2] = (bf + 0.5).clamp(0.0, 16383.0) as u16;
        }
    }

    Ok(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ljpeg::{decode_ljpeg, encode_ljpeg_test};

    #[test]
    fn cr2_vertical_slice_roundtrip_and_optical_black() {
        let w = 24usize;
        let h = 20usize;
        let slices = [2usize, 8, 8]; // 2*8 + 8 = 24
        let mut expected = Vec::with_capacity(w * h);
        for r in 0..h {
            for c in 0..w {
                let v = if c < 14 {
                    // Left optical-black border: phase-dependent black around 512..515
                    512 + (((r & 1) << 1) | (c & 1)) as u16
                } else {
                    ((r * 211 + c * 97 + 1000) & 0x3FFF) as u16
                };
                expected.push(v);
            }
        }

        // Pack into CR2 vertical slice order (slice 0: cols 0..8, slice 1: cols 8..16, slice 2: cols 16..24)
        let mut sliced = Vec::with_capacity(w * h);
        for s in 0..=slices[0] {
            let x0 = s * slices[1];
            let ws = if s < slices[0] { slices[1] } else { slices[2] };
            for r in 0..h {
                sliced.extend_from_slice(&expected[r * w + x0..r * w + x0 + ws]);
            }
        }

        // Encode sliced stream as 2-component 14-bit LJPEG-92 (matching Canon CR2 SOF3)
        let encoded = encode_ljpeg_test(&sliced, w / 2, h, 2, 14, 1);
        let decoded = decode_ljpeg(
            &encoded,
            Some(h),
            w * h,
            AllocPref::default(),
            &how_far::NoPulse,
        )
        .expect("decode CR2 LJPEG");
        let restored = unsplice_cr2_bayer(
            &decoded.samples,
            w,
            h,
            slices,
            AllocPref::default(),
            &how_far::NoPulse,
        )
        .expect("unsplice CR2 slices");
        assert_eq!(restored, expected, "0-LSB exact CR2 slice roundtrip");

        // Also test optical-black border measurement on a 64x64 frame
        let bw = 64usize;
        let bh = 64usize;
        let mut blk = alloc::vec![0u16; bw * bh];
        for r in 0..bh {
            for c in 0..bw {
                blk[r * bw + c] = if c < 20 {
                    2048 + (((r & 1) << 1) | (c & 1)) as u16
                } else {
                    8000
                };
            }
        }
        let bl = measure_optical_black_bayer(&blk, bw, bh, [0, 20, bh as u32, bw as u32])
            .expect("optical black");
        assert_eq!(bl, [2048.0, 2049.0, 2050.0, 2051.0]);
    }
}
