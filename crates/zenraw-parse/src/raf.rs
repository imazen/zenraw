//! Fujifilm RAF container, metadata, and bitstream decoder.
//!
//! Supports:
//! - **Uncompressed Bayer & X-Trans RAF** (12-bit LSB-first packed, 14-bit LSB-first
//!   packed, and 14/16-bit aligned words — e.g. X-A1, X-Pro1, X-E2).
//! - **Lossless Compressed `"IS"` (`0x4953`) X-Trans RAF** (6-row 6-pass
//!   adaptive Golomb-Rice predictive coding — e.g. X-T2, X-T20, X-T3).
//! - Embedded JPEG APP1 EXIF (`Make`, `Model`, `Orientation`, `XMP`), big-endian
//!   Fujifilm CFA header directory (`0x0100`, `0x0110`, `0x0111`, `0x0130`, reversed
//!   6×6 X-Trans `0x0131`, `0x2FF0`), and embedded TIFF `FujiIFD` (`0xF000` ->
//!   dimensions, bit depth, `BlackLevel` `0xF00A`, and as-shot `WB_GRBLevels` `0xF00E`).
//!
//! Zero unsafe code, zero shelling out, `#![no_std]` + `alloc`.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use whereat::at;

use crate::dng::{
    BlackLevelSpec, CfaPattern, DngColorProfile, RawData, RawImage, RawMetadata, SensorLayout,
};
use crate::error::{AllocPref, LimitKind, ParseError, Result, alloc_zeroed};
use crate::limits::DecodeLimits;
use crate::tags;
use crate::tiff::{self, ByteOrder, IfdKind, TiffFile};
use crate::xmp::{copy_xmp, extract_xmp_checked};

/// Fixed 16-byte Fujifilm RAF file signature.
const RAF_MAGIC: &[u8; 16] = b"FUJIFILMCCD-RAW ";

/// Minimum RAF header byte length covering the 6 big-endian directory offsets/lengths (`84..108`).
const RAF_MIN_HEADER_LEN: usize = 108;

/// Standard 6×6 X-Trans pattern used by Fuji `"IS"` lossless compressed X-Trans sensors
/// (`r0=GGRGGB, r1=GGBGGR, r2=BRGRBG, r3=GGBGGR, r4=GGRGGB, r5=RBGBRG`).
const XTRANS_IS_STANDARD: [u8; 36] = [
    1, 1, 0, 1, 1, 2, // row 0: G G R G G B
    1, 1, 2, 1, 1, 0, // row 1: G G B G G R
    2, 0, 1, 0, 2, 1, // row 2: B R G R B G
    1, 1, 2, 1, 1, 0, // row 3: G G B G G R
    1, 1, 0, 1, 1, 2, // row 4: G G R G G B
    0, 2, 1, 2, 0, 1, // row 5: R B G B R G
];

/// Probe a Fujifilm RAF file's metadata without decoding raw sensor samples.
pub fn probe_raf(data: &[u8], limits: &DecodeLimits) -> Result<RawMetadata> {
    let (meta, _) = parse_raf_structure(data, limits)?;
    Ok(meta)
}

/// Decode a Fujifilm RAF file into raw 16-bit sensor samples (`RawImage`).
pub fn decode_raf(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    let (meta, payload) = parse_raf_structure(data, limits)?;
    let limits = &limits.after_reserving(meta.heap_bytes())?;

    limits.check_image_allocation(meta.width, meta.height, 1, 2)?;
    let w = meta.width as usize;
    let h = meta.height as usize;

    let samples = match payload.kind {
        RafPayloadKind::CompressedIs => decode_fuji_is(payload.bytes, w, h, limits, pulse)?,
        RafPayloadKind::Uncompressed { byte_order } => decode_raf_uncompressed(
            payload.bytes,
            w,
            h,
            meta.bits_per_sample,
            byte_order,
            limits.alloc_pref(),
            pulse,
        )?,
    };

    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    Ok(RawImage {
        metadata: meta,
        data: RawData::U16(samples),
    })
}

#[derive(Clone, Copy, Debug)]
enum RafPayloadKind {
    Uncompressed { byte_order: ByteOrder },
    CompressedIs,
}

struct RafPayload<'a> {
    bytes: &'a [u8],
    kind: RafPayloadKind,
}

#[derive(Default)]
struct CfaHeaderInfo {
    raw_size: Option<(u32, u32)>,
    crop_origin: Option<(u32, u32)>,
    crop_size: Option<(u32, u32)>,
    xtrans_cfa: Option<[u8; 36]>,
    legacy_wb_grb: Option<[f64; 3]>,
}

#[derive(Default)]
struct JpegExifInfo {
    make: Option<String>,
    model: Option<String>,
    orientation: Option<u16>,
    xmp: Option<String>,
}

impl JpegExifInfo {
    fn heap_bytes(&self) -> u64 {
        [&self.make, &self.model, &self.xmp]
            .into_iter()
            .flatten()
            .map(|s| s.capacity() as u64)
            .sum()
    }
}

fn parse_raf_structure<'a>(
    data: &'a [u8],
    limits: &DecodeLimits,
) -> Result<(RawMetadata, RafPayload<'a>)> {
    if data.len() < RAF_MIN_HEADER_LEN || &data[..16] != RAF_MAGIC {
        return Err(at!(ParseError::Malformed(
            "missing Fujifilm RAF header magic".into()
        )));
    }

    let limits = &limits.after_reserving(1024)?; // Header model, CFA and small calibration vectors.
    let hdr_model = read_ascii_trimmed(&data[28..60]);
    let jpeg_off = read_be_u32(data, 84) as usize;
    let jpeg_len = read_be_u32(data, 88) as usize;
    let cfa_hdr_off = read_be_u32(data, 92) as usize;
    let cfa_hdr_len = read_be_u32(data, 96) as usize;
    let cfa_off = read_be_u32(data, 100) as usize;
    let cfa_len_raw = read_be_u32(data, 104) as usize;

    // 1. Parse optional embedded JPEG preview for EXIF Make/Model/Orientation/XMP.
    let exif = if jpeg_len > 0 {
        if let Some(jpeg_end) = jpeg_off.checked_add(jpeg_len)
            && jpeg_end <= data.len()
        {
            parse_jpeg_exif(&data[jpeg_off..jpeg_end], limits)?
        } else {
            JpegExifInfo::default()
        }
    } else {
        JpegExifInfo::default()
    };
    let limits = &limits.after_reserving(exif.heap_bytes())?;

    // 2. Parse big-endian Fujifilm CFA header directory.
    let cfah = if cfa_hdr_len > 0 {
        let end = cfa_hdr_off.checked_add(cfa_hdr_len).ok_or_else(|| {
            at!(ParseError::Malformed(
                "RAF CFA header offset overflow".into()
            ))
        })?;
        if end > data.len() {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "RAF CFA header [{cfa_hdr_off}..{end}] exceeds file length {}",
                data.len()
            ))));
        }
        parse_cfa_header(&data[cfa_hdr_off..end], limits)?
    } else {
        CfaHeaderInfo::default()
    };

    // 3. Slice CFA data container.
    if cfa_off >= data.len() {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "RAF CFA offset {cfa_off} exceeds file length {}",
            data.len()
        ))));
    }
    let cfa_end = if cfa_len_raw == 0 {
        data.len()
    } else {
        let end = cfa_off
            .checked_add(cfa_len_raw)
            .ok_or_else(|| at!(ParseError::Malformed("RAF CFA length overflow".into())))?;
        if end > data.len() {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "RAF CFA block [{cfa_off}..{end}] exceeds file length {}",
                data.len()
            ))));
        }
        end
    };
    let cfa_block = &data[cfa_off..cfa_end];

    // Determine CFA pattern & layout (X-Trans 6×6 from tag 0x0131, else 2×2 RGGB Bayer).
    let (sensor_layout, cfa_pattern) = if let Some(xt) = cfah.xtrans_cfa {
        (SensorLayout::XTrans, CfaPattern::new(6, 6, xt.to_vec())?)
    } else {
        (SensorLayout::Bayer, CfaPattern::rggb())
    };

    // 4. Parse embedded CFA TIFF (`FujiIFD` via tag 0xF000) if present, else legacy raw-only RAF.
    let mut raw_width = cfah.raw_size.map(|(w, _)| w).unwrap_or(0);
    let mut raw_height = cfah.raw_size.map(|(_, h)| h).unwrap_or(0);
    let mut bits_per_sample: u16 = 14;
    let mut black_level = BlackLevelSpec::default();
    let mut wb_grb = cfah.legacy_wb_grb;
    let mut strip_slice = cfa_block;
    let mut byte_order = ByteOrder::LittleEndian;

    let is_tiff = cfa_block.len() >= 8
        && (&cfa_block[..4] == b"II\x2A\x00" || &cfa_block[..4] == b"MM\x00\x2A");

    if is_tiff {
        let tiff = TiffFile::parse(cfa_block, limits)?;
        let limits = &limits.after_reserving(tiff.heap_bytes())?;
        byte_order = tiff.byte_order();
        let ifd0 = tiff.ifd0();
        if let Some(fuji_off) = ifd0.u64_val(cfa_block, byte_order, tags::FUJI_RAW_IFD)
            && fuji_off != 0
        {
            let fuji_ifd = tiff::parse_single_ifd(
                cfa_block,
                fuji_off,
                byte_order,
                false,
                IfdKind::SubIfd,
                limits,
            )?;
            if let Some(w) =
                fuji_ifd.u32_val(cfa_block, byte_order, tags::FUJI_RAW_IMAGE_FULL_WIDTH)
                && w > 0
            {
                raw_width = w;
            }
            if let Some(h) =
                fuji_ifd.u32_val(cfa_block, byte_order, tags::FUJI_RAW_IMAGE_FULL_HEIGHT)
                && h > 0
            {
                raw_height = h;
            }
            if let Some(bps) = fuji_ifd.u16_val(cfa_block, byte_order, tags::FUJI_BITS_PER_SAMPLE)
                && (8..=16).contains(&bps)
            {
                bits_per_sample = bps;
            }
            if let Some(off_u64) = fuji_ifd.u64_val(cfa_block, byte_order, tags::FUJI_STRIP_OFFSETS)
            {
                let off = usize::try_from(off_u64).map_err(|_| {
                    at!(ParseError::Malformed(
                        "FujiIFD strip offset overflow".into()
                    ))
                })?;
                let len = fuji_ifd
                    .u64_val(cfa_block, byte_order, tags::FUJI_STRIP_BYTE_COUNTS)
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or_else(|| cfa_block.len().saturating_sub(off));
                let end = off.checked_add(len).ok_or_else(|| {
                    at!(ParseError::Malformed("FujiIFD strip end overflow".into()))
                })?;
                if end > cfa_block.len() {
                    return Err(at!(ParseError::UnexpectedEof(format!(
                        "FujiIFD strip [{off}..{end}] exceeds CFA block length {}",
                        cfa_block.len()
                    ))));
                }
                strip_slice = &cfa_block[off..end];
            }

            // BlackLevel (0xF00A): 36 entries for X-Trans (stored reversed like 0x0131),
            // 4 entries for Bayer, or 1 uniform entry.
            let bl_vals = fuji_ifd.u64_vec(cfa_block, byte_order, tags::FUJI_BLACK_LEVEL, 64);
            if bl_vals.len() == 36 && sensor_layout == SensorLayout::XTrans {
                let mut levels = Vec::with_capacity(36);
                for i in 0..36 {
                    levels.push(bl_vals[35 - i] as f64);
                }
                black_level = BlackLevelSpec {
                    repeat_dim: [6, 6],
                    levels,
                    delta_h: Vec::new(),
                    delta_v: Vec::new(),
                };
            } else if bl_vals.len() == 4 {
                black_level = BlackLevelSpec {
                    repeat_dim: [2, 2],
                    levels: bl_vals.iter().map(|&v| v as f64).collect(),
                    delta_h: Vec::new(),
                    delta_v: Vec::new(),
                };
            } else if !bl_vals.is_empty() {
                black_level = BlackLevelSpec {
                    repeat_dim: [1, 1],
                    levels: vec![bl_vals[0] as f64],
                    delta_h: Vec::new(),
                    delta_v: Vec::new(),
                };
            }

            // As-shot white balance: WB_GRBLevels (0xF00E), fallback WB_GRBLevelsAuto (0xF00D).
            let wb_vals = fuji_ifd.u64_vec(cfa_block, byte_order, tags::FUJI_WB_GRB_LEVELS, 8);
            let wb_vals = if wb_vals.len() >= 3 {
                wb_vals
            } else {
                fuji_ifd.u64_vec(cfa_block, byte_order, tags::FUJI_WB_GRB_LEVELS_AUTO, 8)
            };
            if wb_vals.len() >= 3 && wb_vals[0] > 0 && wb_vals[1] > 0 && wb_vals[2] > 0 {
                wb_grb = Some([wb_vals[0] as f64, wb_vals[1] as f64, wb_vals[2] as f64]);
            }
        }
    } else if raw_width > 0 && raw_height > 0 {
        // Legacy raw-only RAF: infer bit depth from payload size.
        let pixels = u64::from(raw_width).saturating_mul(u64::from(raw_height));
        let len = strip_slice.len() as u64;
        if len >= pixels.saturating_mul(2) {
            bits_per_sample = 14;
        } else if len >= pixels.saturating_mul(3) / 2 {
            bits_per_sample = 12;
        }
    }

    if raw_width == 0 || raw_height == 0 {
        return Err(at!(ParseError::Malformed(
            "RAF file missing valid raw sensor dimensions".into()
        )));
    }

    // Detect Fuji "IS" lossless compressed stream vs uncompressed.
    let is_compressed = strip_slice.len() >= 16 && &strip_slice[..2] == b"IS";
    let (compression, payload_kind) = if is_compressed {
        if strip_slice[3] == 0 {
            return Err(at!(ParseError::UnsupportedFeature(
                "Fujifilm compressed Bayer RAF".into()
            )));
        }
        (tags::COMPRESSION_FUJI_IS, RafPayloadKind::CompressedIs)
    } else {
        (
            tags::COMPRESSION_UNCOMPRESSED,
            RafPayloadKind::Uncompressed { byte_order },
        )
    };

    // If compressed "IS", cross-check bit depth from the "IS" header (byte 4).
    if is_compressed {
        let is_bits = u16::from(strip_slice[4]);
        if (12..=16).contains(&is_bits) {
            bits_per_sample = is_bits;
        }
    }

    let white_level_val = f64::from((1u32 << bits_per_sample) - 1);
    let make = exif.make.unwrap_or_else(|| String::from("FUJIFILM"));
    let model = exif
        .model
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| hdr_model.clone());
    limits.check_working_memory((model.len() as u64 + make.len() as u64).saturating_mul(3))?;
    let unique_camera_model = if model
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"FUJIFILM"))
    {
        model.clone()
    } else if model.is_empty() {
        make.clone()
    } else {
        format!("FUJIFILM {model}")
    };

    let mut color_profile = DngColorProfile {
        analog_balance: [1.0, 1.0, 1.0],
        baseline_noise: 1.0,
        baseline_sharpness: 1.0,
        linear_response_limit: 1.0,
        anti_alias_strength: 1.0,
        ..DngColorProfile::default()
    };
    if let Some([g, r, b]) = wb_grb
        && g > 0.0
        && r > 0.0
        && b > 0.0
    {
        color_profile.as_shot_neutral = Some([g / r, 1.0, g / b]);
    }

    let (crop_origin, crop_size) = match (cfah.crop_origin, cfah.crop_size) {
        (Some((cx, cy)), Some((cw, ch)))
            if cw > 0
                && ch > 0
                && cx.saturating_add(cw) <= raw_width
                && cy.saturating_add(ch) <= raw_height =>
        {
            (
                [f64::from(cx), f64::from(cy)],
                [f64::from(cw), f64::from(ch)],
            )
        }
        _ => ([0.0, 0.0], [f64::from(raw_width), f64::from(raw_height)]),
    };

    let meta = RawMetadata {
        width: raw_width,
        height: raw_height,
        samples_per_pixel: 1,
        bits_per_sample,
        sample_format: tags::SAMPLE_FORMAT_UINT,
        compression,
        photometric: tags::PHOTOMETRIC_CFA,
        sensor_layout,
        cfa: Some(cfa_pattern),
        dng_version: None,
        make,
        model,
        unique_camera_model,
        orientation: exif.orientation.unwrap_or(1),
        active_area: [0, 0, raw_height, raw_width],
        masked_areas: Vec::new(),
        default_crop_origin: crop_origin,
        default_crop_size: crop_size,
        default_scale: [1.0, 1.0],
        black_level,
        white_level: vec![white_level_val],
        linearization_table: None,
        color_profile,
        opcode_list_1: Vec::new(),
        opcode_list_2: Vec::new(),
        opcode_list_3: Vec::new(),
        xmp: exif.xmp,
        is_tiled: false,
        tile_width: raw_width,
        tile_height: raw_height,
        strip_or_tile_count: 1,
        predictor: tags::PREDICTOR_NONE,
        planar_configuration: 1,
    };

    Ok((
        meta,
        RafPayload {
            bytes: strip_slice,
            kind: payload_kind,
        },
    ))
}

fn parse_cfa_header(buf: &[u8], limits: &DecodeLimits) -> Result<CfaHeaderInfo> {
    let mut info = CfaHeaderInfo::default();
    if buf.len() < 4 {
        return Err(at!(ParseError::UnexpectedEof(
            "RAF CFA header shorter than 4-byte count".into()
        )));
    }
    let count = read_be_u32(buf, 0) as usize;
    if count > limits.max_ifd_entries() {
        return Err(at!(ParseError::LimitExceeded(
            LimitKind::Structure,
            format!(
                "RAF CFA header tag count {count} exceeds limit {}",
                limits.max_ifd_entries()
            ),
        )));
    }

    let mut pos = 4usize;
    for _ in 0..count {
        if pos.checked_add(4).is_none_or(|e| e > buf.len()) {
            break;
        }
        let tag = read_be_u16(buf, pos);
        let len = read_be_u16(buf, pos + 2) as usize;
        pos += 4;
        let Some(end) = pos.checked_add(len) else {
            break;
        };
        if end > buf.len() {
            break;
        }
        let val = &buf[pos..end];
        pos = end;

        match tag {
            0x0100 if val.len() >= 4 => {
                // [raw_height, raw_width] big-endian u16
                let h = u32::from(read_be_u16(val, 0));
                let w = u32::from(read_be_u16(val, 2));
                if w > 0 && h > 0 {
                    info.raw_size = Some((w, h));
                }
            }
            0x0110 if val.len() >= 4 => {
                // [crop_top, crop_left] big-endian u16
                let top = u32::from(read_be_u16(val, 0));
                let left = u32::from(read_be_u16(val, 2));
                info.crop_origin = Some((left, top));
            }
            0x0111 if val.len() >= 4 => {
                // [crop_height, crop_width] big-endian u16
                let ch = u32::from(read_be_u16(val, 0));
                let cw = u32::from(read_be_u16(val, 2));
                if cw > 0 && ch > 0 {
                    info.crop_size = Some((cw, ch));
                }
            }
            0x0131 if val.len() == 36 => {
                // 6×6 X-Trans CFA pattern stored in reverse order:
                // color_at(row, col) = val[35 - ((row % 6) * 6 + (col % 6))].
                let mut cfa = [0u8; 36];
                let mut valid = true;
                for (i, dst) in cfa.iter_mut().enumerate() {
                    let c = val[35 - i];
                    if c > 2 {
                        valid = false;
                        break;
                    }
                    *dst = c;
                }
                if valid {
                    info.xtrans_cfa = Some(cfa);
                }
            }
            0x2FF0 if val.len() >= 6 => {
                let g = f64::from(read_be_u16(val, 0));
                let r = f64::from(read_be_u16(val, 2));
                let b = f64::from(read_be_u16(val, 4));
                if g > 0.0 && r > 0.0 && b > 0.0 {
                    info.legacy_wb_grb = Some([g, r, b]);
                }
            }
            _ => {}
        }
    }

    Ok(info)
}

fn parse_jpeg_exif(jpeg: &[u8], limits: &DecodeLimits) -> Result<JpegExifInfo> {
    let mut out = JpegExifInfo::default();
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return Ok(out);
    }

    let mut pos = 2usize;
    while pos + 2 <= jpeg.len() {
        if jpeg[pos] != 0xFF {
            break;
        }
        while pos < jpeg.len() && jpeg[pos] == 0xFF {
            pos += 1;
        }
        if pos >= jpeg.len() {
            break;
        }
        let marker = jpeg[pos];
        pos += 1;

        // End of headers (SOS) or EOI
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        // Standalone markers without length
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > jpeg.len() {
            break;
        }
        let seg_len = read_be_u16(jpeg, pos) as usize;
        if seg_len < 2 || pos + seg_len > jpeg.len() {
            break;
        }
        let seg = &jpeg[pos + 2..pos + seg_len];
        pos += seg_len;

        if marker == 0xE1 {
            let available = &limits.after_reserving(out.heap_bytes())?;
            if seg.len() >= 14 && &seg[..6] == b"Exif\0\0" {
                let tiff_slice = &seg[6..];
                let tiff = match TiffFile::parse(tiff_slice, available) {
                    Ok(tiff) => Some(tiff),
                    Err(error) if error.error().is_allocation_error() => return Err(error),
                    Err(_) => None,
                };
                if let Some(tiff) = tiff {
                    let available = &tiff.decode_limits(tiff_slice, available, 0)?;
                    let ifd0 = tiff.ifd0();
                    let bo = tiff.byte_order();
                    if let Some(m) = ifd0.ascii_val(tiff_slice, bo, tags::MAKE) {
                        out.make = Some(m);
                    }
                    if let Some(m) = ifd0.ascii_val(tiff_slice, bo, tags::MODEL) {
                        out.model = Some(m);
                    }
                    if let Some(ori) = ifd0.u16_val(tiff_slice, bo, tags::ORIENTATION)
                        && (1..=8).contains(&ori)
                    {
                        out.orientation = Some(ori);
                    }
                    if out.xmp.is_none() {
                        out.xmp = extract_xmp_checked(tiff_slice, available)?;
                    }
                }
            } else if out.xmp.is_none() && seg.starts_with(b"http://ns.adobe.com/xap/1.0/\0") {
                let xmp_bytes = &seg[29..];
                out.xmp = copy_xmp(Some(xmp_bytes), available)?.map(|mut packet| {
                    packet.truncate(packet.trim_end_matches('\0').len());
                    packet
                });
            }
        }
    }

    Ok(out)
}

// ── Uncompressed RAF Pixel Decoders ──────────────────────────────────

fn decode_raf_uncompressed(
    src: &[u8],
    width: usize,
    height: usize,
    bits_per_sample: u16,
    byte_order: ByteOrder,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| at!(ParseError::OutOfMemory("RAF pixel count overflow".into())))?;
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, pixels)?;

    let bytes_16 = pixels
        .checked_mul(2)
        .ok_or_else(|| at!(ParseError::OutOfMemory("RAF byte size overflow".into())))?;

    if src.len() >= bytes_16 {
        // 16-bit container words (used by 14-bit uncompressed RAFs such as X-E2).
        let row_bytes = width * 2;
        for row in 0..height {
            if (row & 31) == 0 {
                pulse.check().map_err(|r| at!(ParseError::from(r)))?;
            }
            let row_src = &src[row * row_bytes..(row + 1) * row_bytes];
            let row_dst = &mut out[row * width..(row + 1) * width];
            match byte_order {
                ByteOrder::LittleEndian => {
                    for (d, &chunk) in row_dst.iter_mut().zip(row_src.as_chunks::<2>().0) {
                        *d = u16::from_le_bytes(chunk);
                    }
                }
                ByteOrder::BigEndian => {
                    for (d, &chunk) in row_dst.iter_mut().zip(row_src.as_chunks::<2>().0) {
                        *d = u16::from_be_bytes(chunk);
                    }
                }
            }
        }
        return Ok(out);
    }

    if bits_per_sample == 12 {
        // 12-bit LSB-first packed (2 pixels per 3 bytes: X-A1, X-Pro1, etc.).
        let need_bytes = pixels
            .checked_mul(3)
            .map(|b| b.div_ceil(2))
            .ok_or_else(|| at!(ParseError::OutOfMemory("RAF 12-bit byte overflow".into())))?;
        if src.len() < need_bytes {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "RAF 12-bit packed stream needs {need_bytes} bytes, got {}",
                src.len()
            ))));
        }
        unpack_lsb_12bit(src, &mut out, width, height, pulse)?;
        return Ok(out);
    }

    if bits_per_sample == 14 {
        // 14-bit LSB-first packed (4 pixels per 7 bytes).
        let need_bytes = pixels
            .checked_mul(7)
            .map(|b| b.div_ceil(4))
            .ok_or_else(|| at!(ParseError::OutOfMemory("RAF 14-bit byte overflow".into())))?;
        if src.len() < need_bytes {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "RAF 14-bit packed stream needs {need_bytes} bytes, got {}",
                src.len()
            ))));
        }
        unpack_lsb_14bit(src, &mut out, width, height, pulse)?;
        return Ok(out);
    }

    Err(at!(ParseError::UnsupportedFeature(format!(
        "unsupported uncompressed RAF layout: {}x{} @ {} bps ({} bytes)",
        width,
        height,
        bits_per_sample,
        src.len()
    ))))
}

fn unpack_lsb_12bit(
    src: &[u8],
    dst: &mut [u16],
    width: usize,
    height: usize,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let mut si = 0usize;
    let mut di = 0usize;
    let total = width * height;
    let pairs = total / 2;

    for p in 0..pairs {
        if (p & 0xFFFF) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        let b0 = u16::from(src[si]);
        let b1 = u16::from(src[si + 1]);
        let b2 = u16::from(src[si + 2]);
        dst[di] = b0 | ((b1 & 0x0F) << 8);
        dst[di + 1] = (b1 >> 4) | (b2 << 4);
        si += 3;
        di += 2;
    }
    if di < total && si + 1 < src.len() {
        let b0 = u16::from(src[si]);
        let b1 = u16::from(src[si + 1]);
        dst[di] = b0 | ((b1 & 0x0F) << 8);
    }
    Ok(())
}

fn unpack_lsb_14bit(
    src: &[u8],
    dst: &mut [u16],
    width: usize,
    height: usize,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let total = width * height;
    let mut bit_buf: u64 = 0;
    let mut bit_cnt: u32 = 0;
    let mut si = 0usize;

    for (i, d) in dst.iter_mut().take(total).enumerate() {
        if (i & 0x1FFFF) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        while bit_cnt < 14 {
            let b = src.get(si).copied().ok_or_else(|| {
                at!(ParseError::UnexpectedEof(
                    "truncated RAF 14-bit LSB-packed stream".into()
                ))
            })?;
            bit_buf |= u64::from(b) << bit_cnt;
            bit_cnt += 8;
            si += 1;
        }
        *d = (bit_buf & 0x3FFF) as u16;
        bit_buf >>= 14;
        bit_cnt -= 14;
    }
    Ok(())
}

// ── Fujifilm "IS" (0x4953) Lossless Compressed Bitstream Decoder ─────

struct FujiIsHeader {
    raw_type: u8,
    raw_bits: u8,
    raw_height: usize,
    raw_width: usize,
    block_size: usize,
    total_lines: usize,
    block_sizes: Vec<usize>,
    data_offset: usize,
}

fn parse_fuji_is_header(src: &[u8]) -> Result<FujiIsHeader> {
    if src.len() < 16 || &src[..2] != b"IS" {
        return Err(at!(ParseError::Malformed(
            "invalid Fujifilm compressed header signature".into()
        )));
    }
    let lossless_flag = src[2];
    if lossless_flag != 1 {
        return Err(at!(ParseError::UnsupportedFeature(format!(
            "unsupported Fujifilm compressed flag {lossless_flag} (only lossless flag=1 supported)"
        ))));
    }
    let raw_type = src[3];
    let raw_bits = src[4];
    if !(12..=16).contains(&raw_bits) {
        return Err(at!(ParseError::UnsupportedFeature(format!(
            "unsupported Fujifilm compressed bit depth {raw_bits}"
        ))));
    }
    let raw_height = usize::from(read_be_u16(src, 5));
    let _raw_rounded_width = usize::from(read_be_u16(src, 7));
    let raw_width = usize::from(read_be_u16(src, 9));
    let block_size = usize::from(read_be_u16(src, 11));
    let blocks_in_row = usize::from(src[13]);
    let total_lines = usize::from(read_be_u16(src, 14));

    if raw_width == 0
        || raw_height == 0
        || block_size == 0
        || blocks_in_row == 0
        || total_lines == 0
    {
        return Err(at!(ParseError::Malformed(
            "Fujifilm compressed header contains zero dimension".into()
        )));
    }

    let table_end = 16usize
        .checked_add(blocks_in_row.saturating_mul(4))
        .ok_or_else(|| at!(ParseError::Malformed("Fuji block table overflow".into())))?;
    let data_offset = (table_end + 15) & !15;
    if data_offset > src.len() {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "Fuji compressed header table ({data_offset} bytes) exceeds payload ({})",
            src.len()
        ))));
    }

    let mut block_sizes = Vec::with_capacity(blocks_in_row);
    let mut sum: usize = data_offset;
    for i in 0..blocks_in_row {
        let sz = read_be_u32(src, 16 + i * 4) as usize;
        sum = sum
            .checked_add(sz)
            .ok_or_else(|| at!(ParseError::Malformed("Fuji block size sum overflow".into())))?;
        block_sizes.push(sz);
    }
    if sum > src.len() {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "Fuji compressed blocks need {sum} bytes, got {}",
            src.len()
        ))));
    }

    Ok(FujiIsHeader {
        raw_type,
        raw_bits,
        raw_height,
        raw_width,
        block_size,
        total_lines,
        block_sizes,
        data_offset,
    })
}

/// Fast MSB-first `u64`-buffered bit reader with safe bounds tracking.
struct MsbBitReader<'a> {
    buf: &'a [u8],
    byte_pos: usize,
    bit_buf: u64,
    bits_left: u32,
    /// Number of zero bits synthetically shifted in past EOF.
    eof_zero_bits: u32,
}

impl<'a> MsbBitReader<'a> {
    #[inline]
    fn new(buf: &'a [u8]) -> Self {
        let mut r = Self {
            buf,
            byte_pos: 0,
            bit_buf: 0,
            bits_left: 0,
            eof_zero_bits: 0,
        };
        r.refill();
        r
    }

    #[inline]
    fn refill(&mut self) {
        while self.bits_left <= 56 {
            if self.byte_pos + 4 <= self.buf.len() && self.bits_left <= 32 {
                let word = u32::from_be_bytes([
                    self.buf[self.byte_pos],
                    self.buf[self.byte_pos + 1],
                    self.buf[self.byte_pos + 2],
                    self.buf[self.byte_pos + 3],
                ]);
                self.byte_pos += 4;
                self.bit_buf |= u64::from(word) << (32 - self.bits_left);
                self.bits_left += 32;
            } else if self.byte_pos < self.buf.len() {
                let b = self.buf[self.byte_pos];
                self.byte_pos += 1;
                self.bit_buf |= u64::from(b) << (56 - self.bits_left);
                self.bits_left += 8;
            } else {
                break;
            }
        }
    }

    /// Count up to `limit` leading zero bits, consuming the terminating `'1'` bit.
    /// Returns `Ok(z)` where `z <= limit`.
    #[inline]
    fn read_unary_zeros(&mut self, limit: u32) -> Result<u32> {
        if self.bits_left < limit + 1 {
            self.refill();
        }
        let lz = self.bit_buf.leading_zeros().min(self.bits_left);
        if lz >= limit {
            // Consumed `limit` zeros; next bit must be the escape stop bit '1'.
            self.consume(limit)?;
            let stop = self.read_bits(1)?;
            if stop != 1 {
                return Err(at!(ParseError::Malformed(
                    "Fuji Golomb-Rice escape missing stop bit 1".into()
                )));
            }
            return Ok(limit);
        }
        // `lz < limit` and bit at position `lz` is guaranteed '1' (unless EOF reached).
        if lz == self.bits_left {
            return Err(at!(ParseError::UnexpectedEof(
                "truncated Fuji Golomb-Rice unary prefix".into()
            )));
        }
        self.consume(lz + 1)?;
        Ok(lz)
    }

    #[inline]
    fn consume(&mut self, n: u32) -> Result<()> {
        if n == 0 {
            return Ok(());
        }
        if self.bits_left < n {
            self.refill();
        }
        if self.bits_left < n {
            // Allow at most 15 bytes of zero padding only if we haven't overrun; otherwise EOF.
            let deficit = n - self.bits_left;
            self.eof_zero_bits = self.eof_zero_bits.saturating_add(deficit);
            if self.eof_zero_bits > 64 {
                return Err(at!(ParseError::UnexpectedEof(
                    "unexpected EOF in Fuji compressed block".into()
                )));
            }
            self.bit_buf = 0;
            self.bits_left = 0;
            return Ok(());
        }
        self.bit_buf = if n >= 64 { 0 } else { self.bit_buf << n };
        self.bits_left -= n;
        Ok(())
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        if self.bits_left < n {
            self.refill();
        }
        let val = (self.bit_buf >> (64 - n)) as u32;
        self.consume(n)?;
        Ok(val)
    }
}

#[derive(Clone, Copy)]
struct GrContext {
    a: i32,
    n: i32,
}

impl GrContext {
    #[inline]
    const fn new(init_a: i32) -> Self {
        Self { a: init_a, n: 1 }
    }
}

/// Even-column coding mask for a line within a pass.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EvenMode {
    /// No even samples coded (all even slots filled via `pred_even`).
    None,
    /// Every even slot `0, 2, 4, ...` coded.
    All,
    /// Even slots `0, 4, 8, ...` (`xe & 3 == 0`) coded.
    Mod4Zero,
    /// Even slots `2, 6, 10, ...` (`xe & 3 == 2`) coded.
    Mod4Two,
}

impl EvenMode {
    #[inline]
    const fn has_even(self, xe: usize) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Mod4Zero => (xe & 3) == 0,
            Self::Mod4Two => (xe & 3) == 2,
        }
    }
}

/// 4-level symmetric gradient quantization for Fuji Golomb-Rice contexts (`-4..=+4`).
#[inline]
fn quant_grad(g: i32, q_pts: [i32; 3]) -> i32 {
    let ag = g.abs();
    let q = if ag == 0 {
        0
    } else if ag < q_pts[0] {
        1
    } else if ag < q_pts[1] {
        2
    } else if ag < q_pts[2] {
        3
    } else {
        4
    };
    if g < 0 { -q } else { q }
}

/// Edge-adaptive 3-neighbor predictor for even slots (`Rb = p1[x]`, `Rc = p1[x-1]`,
/// `Rd = p1[x+1]`, `P2b = p2[x]`).
#[inline]
fn pred_even(rb: i32, rc: i32, rd: i32, p2b: i32) -> i32 {
    let dc = (rb - rc).abs();
    let dd = (rb - rd).abs();
    let dp = (rb - p2b).abs();
    if dc < dd {
        if dp < dd {
            (2 * rb + rc + p2b) >> 2
        } else {
            (2 * rb + rc + rd) >> 2
        }
    } else if dd < dc {
        if dp < dc {
            (2 * rb + rd + p2b) >> 2
        } else {
            (2 * rb + rc + rd) >> 2
        }
    } else {
        (2 * rb + rc + rd) >> 2
    }
}

/// Edge-adaptive predictor for odd slots (`Ra = cur[x-1]`, `Rb = cur[x+1]`,
/// `Rc = p1[x-1]`, `Rd = p1[x]`, `Re = p1[x+1]`).
#[inline]
fn pred_odd(ra: i32, rb: i32, rc: i32, rd: i32, re: i32) -> i32 {
    if (rd > rc && rd > re) || (rd < rc && rd < re) {
        (ra + rb + 2 * rd) >> 2
    } else {
        (ra + rb) >> 1
    }
}

#[inline]
fn decode_gr_residual(
    br: &mut MsbBitReader<'_>,
    ctx: &mut GrContext,
    grad: i32,
    raw_bits: u32,
    limit: u32,
) -> Result<i32> {
    let mut k = 0u32;
    while (ctx.n << k) < ctx.a {
        k += 1;
    }
    let z = br.read_unary_zeros(limit)?;
    let u = if z == limit {
        br.read_bits(raw_bits)? + 1
    } else {
        (z << k) | br.read_bits(k)?
    };
    let d_raw = if (u & 1) != 0 {
        -(((u + 1) >> 1) as i32)
    } else {
        (u >> 1) as i32
    };
    ctx.a += d_raw.abs();
    if ctx.n == 64 {
        ctx.n >>= 1;
        ctx.a >>= 1;
    }
    ctx.n += 1;
    Ok(if grad < 0 { -d_raw } else { d_raw })
}

#[inline]
fn wrap_sample(val: i32, modulo: i32) -> u16 {
    let v = if val < 0 {
        val + modulo
    } else if val >= modulo {
        val - modulo
    } else {
        val
    };
    v.clamp(0, modulo - 1) as u16
}

struct PassParams {
    raw_bits: u32,
    limit: u32,
    modulo: i32,
    q_pts: [i32; 3],
    line_width: usize,
}

#[allow(clippy::too_many_arguments)]
fn decode_pass(
    br: &mut MsbBitReader<'_>,
    params: &PassParams,
    grad_even: &mut [GrContext; 41],
    grad_odd: &mut [GrContext; 41],
    mode_a: EvenMode,
    p1_a: &[u16],
    p2_a: &[u16],
    cur_a: &mut [u16],
    mode_b: EvenMode,
    p1_b: &[u16],
    p2_b: &[u16],
    cur_b: &mut [u16],
) -> Result<()> {
    let lw = params.line_width;
    let half = lw / 2;
    let q_pts = params.q_pts;

    // Symmetric left & right sentinels from previous line (preserved across the pass).
    cur_a[0] = p1_a[1];
    cur_a[lw + 1] = p1_a[lw];
    cur_b[0] = p1_b[1];
    cur_b[lw + 1] = p1_b[lw];

    for s in 0..(half + 5) {
        if s >= 5 {
            let xo = 2 * (s - 5) + 1;
            let idx = xo + 1;

            // Line A odd sample
            let ra = i32::from(cur_a[idx - 1]);
            let rb = i32::from(cur_a[idx + 1]);
            let rc = i32::from(p1_a[idx - 1]);
            let rd = i32::from(p1_a[idx]);
            let re = i32::from(p1_a[idx + 1]);
            let g = 9 * quant_grad(rd - rc, q_pts) + quant_grad(rc - ra, q_pts);
            let p = pred_odd(ra, rb, rc, rd, re);
            let d = decode_gr_residual(
                br,
                &mut grad_odd[g.unsigned_abs() as usize],
                g,
                params.raw_bits,
                params.limit,
            )?;
            cur_a[idx] = wrap_sample(p + d, params.modulo);

            // Line B odd sample
            let ra = i32::from(cur_b[idx - 1]);
            let rb = i32::from(cur_b[idx + 1]);
            let rc = i32::from(p1_b[idx - 1]);
            let rd = i32::from(p1_b[idx]);
            let re = i32::from(p1_b[idx + 1]);
            let g = 9 * quant_grad(rd - rc, q_pts) + quant_grad(rc - ra, q_pts);
            let p = pred_odd(ra, rb, rc, rd, re);
            let d = decode_gr_residual(
                br,
                &mut grad_odd[g.unsigned_abs() as usize],
                g,
                params.raw_bits,
                params.limit,
            )?;
            cur_b[idx] = wrap_sample(p + d, params.modulo);
        }

        if s < half {
            let xe = 2 * s;
            let idx = xe + 1;

            // Line A even sample
            let rb = i32::from(p1_a[idx]);
            let rc = i32::from(p1_a[idx - 1]);
            let rd = i32::from(p1_a[idx + 1]);
            let p2b = i32::from(p2_a[idx]);
            let p = pred_even(rb, rc, rd, p2b);
            if mode_a.has_even(xe) {
                let g = 9 * quant_grad(rb - p2b, q_pts) + quant_grad(rc - rb, q_pts);
                let d = decode_gr_residual(
                    br,
                    &mut grad_even[g.unsigned_abs() as usize],
                    g,
                    params.raw_bits,
                    params.limit,
                )?;
                cur_a[idx] = wrap_sample(p + d, params.modulo);
            } else {
                cur_a[idx] = p.clamp(0, params.modulo - 1) as u16;
            }

            // Line B even sample
            let rb = i32::from(p1_b[idx]);
            let rc = i32::from(p1_b[idx - 1]);
            let rd = i32::from(p1_b[idx + 1]);
            let p2b = i32::from(p2_b[idx]);
            let p = pred_even(rb, rc, rd, p2b);
            if mode_b.has_even(xe) {
                let g = 9 * quant_grad(rb - p2b, q_pts) + quant_grad(rc - rb, q_pts);
                let d = decode_gr_residual(
                    br,
                    &mut grad_even[g.unsigned_abs() as usize],
                    g,
                    params.raw_bits,
                    params.limit,
                )?;
                cur_b[idx] = wrap_sample(p + d, params.modulo);
            } else {
                cur_b[idx] = p.clamp(0, params.modulo - 1) as u16;
            }
        }
    }

    Ok(())
}

fn decode_fuji_is(
    src: &[u8],
    expected_w: usize,
    expected_h: usize,
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let alloc_pref = limits.alloc_pref();
    limits.check_working_memory(
        u64::from(src.get(13).copied().unwrap_or(0)) * size_of::<usize>() as u64,
    )?;
    let hdr = parse_fuji_is_header(src)?;
    if hdr.raw_width != expected_w || hdr.raw_height != expected_h {
        return Err(at!(ParseError::Malformed(format!(
            "Fuji compressed dims {}x{} disagree with RAF metadata {}x{}",
            hdr.raw_width, hdr.raw_height, expected_w, expected_h
        ))));
    }

    if hdr.raw_type == 0 {
        return Err(at!(ParseError::UnsupportedFeature(
            "Fujifilm compressed Bayer RAF".into()
        )));
    }
    let raw_bits = u32::from(hdr.raw_bits);
    let max_val = (1i32 << raw_bits) - 1;
    let init_a = ((max_val + 32) >> 6).max(4);
    let limit = 3 * raw_bits - 1;
    let modulo = 1i32 << raw_bits;

    // 14-bit quantization thresholds [0x12, 0x43, 0x114], scaled by bit depth delta.
    let q_pts = if raw_bits >= 14 {
        let sh = raw_bits - 14;
        [0x12 << sh, 0x43 << sh, 0x114 << sh]
    } else {
        let sh = 14 - raw_bits;
        [
            (0x12 >> sh).max(1),
            (0x43 >> sh).max(2),
            (0x114 >> sh).max(3),
        ]
    };

    let pixels = expected_w
        .checked_mul(expected_h)
        .ok_or_else(|| at!(ParseError::OutOfMemory("Fuji output pixel overflow".into())))?;
    // At most 20 u16 line buffers, plus the block-size table.
    let scratch = (hdr.block_size as u64 / 3 + 2) * 40
        + hdr.block_sizes.capacity() as u64 * size_of::<usize>() as u64;
    limits.check_working_memory((pixels as u64 * 2).saturating_add(scratch))?;
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, pixels)?;

    match hdr.raw_type {
        16 => {
            // X-Trans 6-row strip, 4 line slots per 6-col tile.
            if hdr.block_size % 6 != 0 {
                return Err(at!(ParseError::Malformed(format!(
                    "Fuji X-Trans compressed block_size {} not divisible by 6",
                    hdr.block_size
                ))));
            }
            let line_width = (hdr.block_size * 2) / 3;
            if line_width < 10 || (line_width & 1) != 0 {
                return Err(at!(ParseError::Malformed(format!(
                    "invalid Fuji X-Trans line_width {line_width}"
                ))));
            }
            let params = PassParams {
                raw_bits,
                limit,
                modulo,
                q_pts,
                line_width,
            };

            let mut block_off = hdr.data_offset;
            for (blk_idx, &blk_sz) in hdr.block_sizes.iter().enumerate() {
                pulse.check().map_err(|r| at!(ParseError::from(r)))?;
                let blk_slice = &src[block_off..block_off + blk_sz];
                block_off += blk_sz;
                let col_base = blk_idx * hdr.block_size;
                decode_xtrans_block(
                    blk_slice,
                    &params,
                    init_a,
                    hdr.total_lines,
                    col_base,
                    expected_w,
                    expected_h,
                    &mut out,
                    pulse,
                )?;
            }
            Ok(out)
        }
        0 => {
            // Bayer 2-row strip, 1 line slot per 2-col tile.
            if hdr.block_size % 2 != 0 {
                return Err(at!(ParseError::Malformed(format!(
                    "Fuji Bayer compressed block_size {} not divisible by 2",
                    hdr.block_size
                ))));
            }
            let line_width = hdr.block_size / 2;
            if line_width < 10 || (line_width & 1) != 0 {
                return Err(at!(ParseError::Malformed(format!(
                    "invalid Fuji Bayer line_width {line_width}"
                ))));
            }
            let params = PassParams {
                raw_bits,
                limit,
                modulo,
                q_pts,
                line_width,
            };

            let mut block_off = hdr.data_offset;
            for (blk_idx, &blk_sz) in hdr.block_sizes.iter().enumerate() {
                pulse.check().map_err(|r| at!(ParseError::from(r)))?;
                let blk_slice = &src[block_off..block_off + blk_sz];
                block_off += blk_sz;
                let col_base = blk_idx * hdr.block_size;
                decode_bayer_block(
                    blk_slice,
                    &params,
                    init_a,
                    hdr.total_lines,
                    col_base,
                    expected_w,
                    expected_h,
                    &mut out,
                    pulse,
                )?;
            }
            Ok(out)
        }
        other => Err(at!(ParseError::UnsupportedFeature(format!(
            "unsupported Fujifilm compressed raw_type {other}"
        )))),
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_xtrans_block(
    blk_slice: &[u8],
    params: &PassParams,
    init_a: i32,
    total_lines: usize,
    col_base: usize,
    raw_w: usize,
    raw_h: usize,
    out: &mut [u16],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let mut br = MsbBitReader::new(blk_slice);
    let mut grad_even = [[GrContext::new(init_a); 41]; 3];
    let mut grad_odd = [[GrContext::new(init_a); 41]; 3];

    let buf_len = params.line_width + 2;
    let mut r_p2 = vec![0u16; buf_len];
    let mut r_p1 = vec![0u16; buf_len];
    let mut r0 = vec![0u16; buf_len];
    let mut r1 = vec![0u16; buf_len];
    let mut r2 = vec![0u16; buf_len];

    let mut g_p2 = vec![0u16; buf_len];
    let mut g_p1 = vec![0u16; buf_len];
    let mut g0 = vec![0u16; buf_len];
    let mut g1 = vec![0u16; buf_len];
    let mut g2 = vec![0u16; buf_len];
    let mut g3 = vec![0u16; buf_len];
    let mut g4 = vec![0u16; buf_len];
    let mut g5 = vec![0u16; buf_len];

    let mut b_p2 = vec![0u16; buf_len];
    let mut b_p1 = vec![0u16; buf_len];
    let mut b0 = vec![0u16; buf_len];
    let mut b1 = vec![0u16; buf_len];
    let mut b2 = vec![0u16; buf_len];

    let tiles = params.line_width / 4;
    let active_cols = raw_w.saturating_sub(col_base);
    let active_tiles = active_cols.div_ceil(6).min(tiles);

    for strip in 0..total_lines {
        if (strip & 15) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }

        // 6 passes per 6-row X-Trans strip (even passes = R,G; odd passes = G,B).
        decode_pass(
            &mut br,
            params,
            &mut grad_even[0],
            &mut grad_odd[0],
            EvenMode::None,
            &r_p1,
            &r_p2,
            &mut r0,
            EvenMode::All,
            &g_p1,
            &g_p2,
            &mut g0,
        )?;
        decode_pass(
            &mut br,
            params,
            &mut grad_even[1],
            &mut grad_odd[1],
            EvenMode::All,
            &g0,
            &g_p1,
            &mut g1,
            EvenMode::None,
            &b_p1,
            &b_p2,
            &mut b0,
        )?;
        decode_pass(
            &mut br,
            params,
            &mut grad_even[2],
            &mut grad_odd[2],
            EvenMode::Mod4Two,
            &r0,
            &r_p1,
            &mut r1,
            EvenMode::None,
            &g1,
            &g0,
            &mut g2,
        )?;
        decode_pass(
            &mut br,
            params,
            &mut grad_even[0],
            &mut grad_odd[0],
            EvenMode::All,
            &g2,
            &g1,
            &mut g3,
            EvenMode::Mod4Zero,
            &b0,
            &b_p1,
            &mut b1,
        )?;
        decode_pass(
            &mut br,
            params,
            &mut grad_even[1],
            &mut grad_odd[1],
            EvenMode::Mod4Zero,
            &r1,
            &r0,
            &mut r2,
            EvenMode::All,
            &g3,
            &g2,
            &mut g4,
        )?;
        decode_pass(
            &mut br,
            params,
            &mut grad_even[2],
            &mut grad_odd[2],
            EvenMode::None,
            &g4,
            &g3,
            &mut g5,
            EvenMode::Mod4Two,
            &b1,
            &b0,
            &mut b2,
        )?;

        // Scatter the 6×6 X-Trans strip into output image rows (clipping right/bottom edge).
        let row_base = strip * 6;
        if row_base + 6 <= raw_h && col_base < raw_w {
            let off0 = row_base * raw_w + col_base;
            let off1 = off0 + raw_w;
            let off2 = off1 + raw_w;
            let off3 = off2 + raw_w;
            let off4 = off3 + raw_w;
            let off5 = off4 + raw_w;

            let full_tiles = (active_cols / 6).min(tiles);
            for t in 0..full_tiles {
                let s = t * 4 + 1;
                let c = t * 6;
                // Row 0: G G R G G B
                out[off0 + c] = g0[s];
                out[off0 + c + 1] = g0[s + 1];
                out[off0 + c + 2] = r0[s + 1];
                out[off0 + c + 3] = g0[s + 2];
                out[off0 + c + 4] = g0[s + 3];
                out[off0 + c + 5] = b0[s + 3];
                // Row 1: G G B G G R
                out[off1 + c] = g1[s];
                out[off1 + c + 1] = g1[s + 1];
                out[off1 + c + 2] = b0[s + 1];
                out[off1 + c + 3] = g1[s + 2];
                out[off1 + c + 4] = g1[s + 3];
                out[off1 + c + 5] = r0[s + 3];
                // Row 2: B R G R B G
                out[off2 + c] = b1[s];
                out[off2 + c + 1] = r1[s + 1];
                out[off2 + c + 2] = g2[s + 1];
                out[off2 + c + 3] = r1[s + 2];
                out[off2 + c + 4] = b1[s + 3];
                out[off2 + c + 5] = g2[s + 3];
                // Row 3: G G B G G R
                out[off3 + c] = g3[s];
                out[off3 + c + 1] = g3[s + 1];
                out[off3 + c + 2] = b1[s + 1];
                out[off3 + c + 3] = g3[s + 2];
                out[off3 + c + 4] = g3[s + 3];
                out[off3 + c + 5] = r1[s + 3];
                // Row 4: G G R G G B
                out[off4 + c] = g4[s];
                out[off4 + c + 1] = g4[s + 1];
                out[off4 + c + 2] = r2[s + 1];
                out[off4 + c + 3] = g4[s + 2];
                out[off4 + c + 4] = g4[s + 3];
                out[off4 + c + 5] = b2[s + 3];
                // Row 5: R B G B R G
                out[off5 + c] = r2[s];
                out[off5 + c + 1] = b2[s + 1];
                out[off5 + c + 2] = g5[s + 1];
                out[off5 + c + 3] = b2[s + 2];
                out[off5 + c + 4] = r2[s + 3];
                out[off5 + c + 5] = g5[s + 3];
            }

            // Partial right-edge tile (if `active_cols` is not a multiple of 6).
            for t in full_tiles..active_tiles {
                let s = t * 4 + 1;
                let c = t * 6;
                let tile_rows: [[u16; 6]; 6] = [
                    [g0[s], g0[s + 1], r0[s + 1], g0[s + 2], g0[s + 3], b0[s + 3]],
                    [g1[s], g1[s + 1], b0[s + 1], g1[s + 2], g1[s + 3], r0[s + 3]],
                    [b1[s], r1[s + 1], g2[s + 1], r1[s + 2], b1[s + 3], g2[s + 3]],
                    [g3[s], g3[s + 1], b1[s + 1], g3[s + 2], g3[s + 3], r1[s + 3]],
                    [g4[s], g4[s + 1], r2[s + 1], g4[s + 2], g4[s + 3], b2[s + 3]],
                    [r2[s], b2[s + 1], g5[s + 1], b2[s + 2], r2[s + 3], g5[s + 3]],
                ];
                for (dr, trow) in tile_rows.iter().enumerate() {
                    let row_off = (row_base + dr) * raw_w + col_base;
                    for (dc, &val) in trow.iter().enumerate() {
                        if c + dc < active_cols {
                            out[row_off + c + dc] = val;
                        }
                    }
                }
            }
        } else if row_base < raw_h && col_base < raw_w {
            // Partial bottom strip
            for t in 0..active_tiles {
                let s = t * 4 + 1;
                let c = t * 6;
                let tile_rows: [[u16; 6]; 6] = [
                    [g0[s], g0[s + 1], r0[s + 1], g0[s + 2], g0[s + 3], b0[s + 3]],
                    [g1[s], g1[s + 1], b0[s + 1], g1[s + 2], g1[s + 3], r0[s + 3]],
                    [b1[s], r1[s + 1], g2[s + 1], r1[s + 2], b1[s + 3], g2[s + 3]],
                    [g3[s], g3[s + 1], b1[s + 1], g3[s + 2], g3[s + 3], r1[s + 3]],
                    [g4[s], g4[s + 1], r2[s + 1], g4[s + 2], g4[s + 3], b2[s + 3]],
                    [r2[s], b2[s + 1], g5[s + 1], b2[s + 2], r2[s + 3], g5[s + 3]],
                ];
                for (dr, trow) in tile_rows.iter().enumerate() {
                    if row_base + dr < raw_h {
                        let row_off = (row_base + dr) * raw_w + col_base;
                        for (dc, &val) in trow.iter().enumerate() {
                            if c + dc < active_cols {
                                out[row_off + c + dc] = val;
                            }
                        }
                    }
                }
            }
        }

        // Rotate rolling history buffers (zero allocation).
        core::mem::swap(&mut r_p2, &mut r1);
        core::mem::swap(&mut r_p1, &mut r2);
        core::mem::swap(&mut g_p2, &mut g4);
        core::mem::swap(&mut g_p1, &mut g5);
        core::mem::swap(&mut b_p2, &mut b1);
        core::mem::swap(&mut b_p1, &mut b2);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_bayer_block(
    blk_slice: &[u8],
    params: &PassParams,
    init_a: i32,
    total_lines: usize,
    col_base: usize,
    raw_w: usize,
    raw_h: usize,
    out: &mut [u16],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let mut br = MsbBitReader::new(blk_slice);
    let mut grad_even = [[GrContext::new(init_a); 41]; 2];
    let mut grad_odd = [[GrContext::new(init_a); 41]; 2];

    let buf_len = params.line_width + 2;
    let mut r_p2 = vec![0u16; buf_len];
    let mut r_p1 = vec![0u16; buf_len];
    let mut r_cur = vec![0u16; buf_len];
    let mut g1_p2 = vec![0u16; buf_len];
    let mut g1_p1 = vec![0u16; buf_len];
    let mut g1_cur = vec![0u16; buf_len];
    let mut g2_p2 = vec![0u16; buf_len];
    let mut g2_p1 = vec![0u16; buf_len];
    let mut g2_cur = vec![0u16; buf_len];
    let mut b_p2 = vec![0u16; buf_len];
    let mut b_p1 = vec![0u16; buf_len];
    let mut b_cur = vec![0u16; buf_len];

    let active_cols = raw_w.saturating_sub(col_base);

    for strip in 0..total_lines {
        if (strip & 31) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        decode_pass(
            &mut br,
            params,
            &mut grad_even[0],
            &mut grad_odd[0],
            EvenMode::All,
            &r_p1,
            &r_p2,
            &mut r_cur,
            EvenMode::All,
            &g1_p1,
            &g1_p2,
            &mut g1_cur,
        )?;
        decode_pass(
            &mut br,
            params,
            &mut grad_even[1],
            &mut grad_odd[1],
            EvenMode::All,
            &g2_p1,
            &g2_p2,
            &mut g2_cur,
            EvenMode::All,
            &b_p1,
            &b_p2,
            &mut b_cur,
        )?;

        let row0 = strip * 2;
        if row0 < raw_h && col_base < raw_w {
            let off0 = row0 * raw_w + col_base;
            for x in 0..params.line_width {
                let c = x * 2;
                if c < active_cols {
                    out[off0 + c] = r_cur[x + 1];
                }
                if c + 1 < active_cols {
                    out[off0 + c + 1] = g1_cur[x + 1];
                }
            }
        }
        if row0 + 1 < raw_h && col_base < raw_w {
            let off1 = (row0 + 1) * raw_w + col_base;
            for x in 0..params.line_width {
                let c = x * 2;
                if c < active_cols {
                    out[off1 + c] = g2_cur[x + 1];
                }
                if c + 1 < active_cols {
                    out[off1 + c + 1] = b_cur[x + 1];
                }
            }
        }

        core::mem::swap(&mut r_p2, &mut r_p1);
        core::mem::swap(&mut r_p1, &mut r_cur);
        core::mem::swap(&mut g1_p2, &mut g1_p1);
        core::mem::swap(&mut g1_p1, &mut g1_cur);
        core::mem::swap(&mut g2_p2, &mut g2_p1);
        core::mem::swap(&mut g2_p1, &mut g2_cur);
        core::mem::swap(&mut b_p2, &mut b_p1);
        core::mem::swap(&mut b_p1, &mut b_cur);
    }

    Ok(())
}

/// Returns the canonical 6×6 X-Trans pattern used by Fujifilm `"IS"` compressed sensors.
#[must_use]
pub const fn standard_xtrans_pattern() -> &'static [u8; 36] {
    &XTRANS_IS_STANDARD
}

// ── Byte helpers ─────────────────────────────────────────────────────

#[inline]
fn read_be_u16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn read_ascii_trimmed(slice: &[u8]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from(core::str::from_utf8(&slice[..end]).unwrap_or("").trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_lsb_12bit_roundtrip() {
        let samples = [483u16, 463, 488, 465, 0, 4095];
        let mut packed = Vec::new();
        for &pair in samples.as_chunks::<2>().0 {
            let p0 = pair[0];
            let p1 = pair[1];
            packed.push((p0 & 0xFF) as u8);
            packed.push((((p0 >> 8) & 0x0F) | ((p1 & 0x0F) << 4)) as u8);
            packed.push((p1 >> 4) as u8);
        }
        let mut out = vec![0u16; samples.len()];
        unpack_lsb_12bit(&packed, &mut out, 6, 1, &how_far::NoPulse).unwrap();
        assert_eq!(out, samples);
    }

    #[test]
    fn cfa_header_reverses_xtrans_0131() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&1u32.to_be_bytes()); // count = 1
        buf.extend_from_slice(&0x0131u16.to_be_bytes());
        buf.extend_from_slice(&36u16.to_be_bytes());
        let mut stored = [0u8; 36];
        for i in 0..36 {
            stored[35 - i] = XTRANS_IS_STANDARD[i];
        }
        buf.extend_from_slice(&stored);
        let info = parse_cfa_header(&buf, &DecodeLimits::default()).unwrap();
        assert_eq!(info.xtrans_cfa, Some(XTRANS_IS_STANDARD));
    }

    #[test]
    fn rejects_truncated_or_bad_raf_header() {
        let limits = DecodeLimits::default();
        assert!(probe_raf(b"NOT A RAF", &limits).is_err());
        let mut short = vec![0u8; 64];
        short[..16].copy_from_slice(RAF_MAGIC);
        assert!(probe_raf(&short, &limits).is_err());
    }

    #[test]
    fn rejects_non_lossless_fuji_is_header() {
        let mut hdr = [0u8; 32];
        hdr[0] = b'I';
        hdr[1] = b'S';
        hdr[2] = 0; // non-lossless
        hdr[3] = 16;
        hdr[4] = 14;
        assert!(parse_fuji_is_header(&hdr).is_err());
    }

    #[test]
    fn fuji_is_rejects_cancelled_pulse_immediately() {
        struct AlwaysCancel;
        impl how_far::Stop for AlwaysCancel {
            fn check(&self) -> core::result::Result<(), how_far::StopReason> {
                Err(how_far::StopReason::Cancelled)
            }
        }
        // Build minimal valid 1-block 1-strip all-zero "IS" header (18x6, block_size=18, line_width=12)
        let mut stream = Vec::new();
        stream.extend_from_slice(b"IS");
        stream.push(1); // lossless
        stream.push(16); // X-Trans
        stream.push(14); // 14-bit
        stream.extend_from_slice(&6u16.to_be_bytes()); // raw_height
        stream.extend_from_slice(&18u16.to_be_bytes()); // raw_rounded_width
        stream.extend_from_slice(&18u16.to_be_bytes()); // raw_width
        stream.extend_from_slice(&18u16.to_be_bytes()); // block_size
        stream.push(1); // blocks_in_row
        stream.extend_from_slice(&1u16.to_be_bytes()); // total_lines
        stream.extend_from_slice(&64u32.to_be_bytes()); // block_size[0]
        stream.resize(32, 0); // 16-byte aligned header
        stream.resize(32 + 64, 0xFF);

        let pulse = how_far::StopOnly::new(AlwaysCancel);
        let limits = DecodeLimits::default().with_alloc_pref(AllocPref::Fallible);
        let err = decode_fuji_is(&stream, 18, 6, &limits, &pulse);
        assert!(err.is_err());
    }
}
