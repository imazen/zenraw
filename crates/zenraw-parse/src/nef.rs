//! Nikon NEF container and compressed/uncompressed bitstream decoder.
//!
//! Supports:
//! - Uncompressed NEF (`Compression = 1`): 12-bit/14-bit MSB-first packed (e.g. D200)
//!   and 16-bit container words in TIFF byte order (e.g. D300 14-bit BE/LE).
//! - Nikon Lossless Huffman (`Compression = 34713`, `0x0096` version `0x46` / `0x49`,
//!   12-bit and 14-bit — e.g. D7200, Z 6).
//! - Nikon Lossy Type 1 (`Compression = 34713`, `0x0096` version `0x44, 0x10`,
//!   12-bit direct quantization curve — e.g. D70, D40X).
//! - Nikon Lossy Type 2 (`Compression = 34713`, `0x0096` version `0x44, 0x20`,
//!   12-bit and 14-bit 257-knot floor-interpolated curve — e.g. D3200, D7200).
//! - Nikon MakerNote metadata: `WB_RBLevels` (`0x000C`), `ColorBalance` v0103 (`0x0097`),
//!   `BlackLevel` (`0x003D` with 12-bit scale adjustment), `CropHiSpeed` (`0x0045`).
//! - Nikon High Efficiency HE (`Compression = 34718` / `NEFCompression = 13` /
//!   `FF 10 FF 50` codestream) is gated behind the opt-in Cargo feature `nikon-he`
//!   (delegating to `ticoraw`, disabled by default). Without `nikon-he`, returns
//!   `ParseError::UnsupportedFeature`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;

use crate::dng::{
    BlackLevelSpec, CfaPattern, DngColorProfile, RawData, RawImage, RawMetadata, SensorLayout,
};
use crate::error::{AllocPref, LimitKind, ParseError, Result, alloc_zeroed};
use crate::limits::DecodeLimits;
use crate::makernote::{NikonMakerNote, parse_nikon_makernote_checked};
use crate::tags;
use crate::tiff::{ByteOrder, Ifd, TiffFile};
use crate::unpack::unpack_u16_row;
use crate::xmp::extract_xmp_checked;
use crate::{FileFormat, classify, unsupported_format};

// ── Nikon NEF Canonical Huffman Specifications ───────────────────────
// Fixed format-defined canonical Huffman code length counts (bits 1..=10)
// and symbol orderings for Nikon NEF compressed bitstreams.

const NIKON_12_LOSSY_COUNTS: [u8; 10] = [0, 1, 5, 1, 1, 1, 1, 1, 2, 0];
const NIKON_12_LOSSY_SYMS: [u8; 13] = [5, 4, 3, 6, 2, 7, 1, 0, 8, 9, 11, 10, 12];

const NIKON_12_LOSSY_SPLIT_SYMS: [u8; 13] = [3, 4, 5, 6, 2, 7, 1, 0, 8, 9, 11, 10, 12];

const NIKON_12_LOSSLESS_COUNTS: [u8; 10] = [0, 1, 4, 2, 3, 1, 2, 0, 0, 0];
const NIKON_12_LOSSLESS_SYMS: [u8; 13] = [5, 4, 6, 3, 7, 2, 8, 1, 9, 0, 10, 11, 12];

const NIKON_14_LOSSY_COUNTS: [u8; 10] = [0, 1, 4, 3, 1, 1, 1, 1, 1, 2];
const NIKON_14_LOSSY_SYMS: [u8; 15] = [5, 6, 4, 7, 8, 3, 9, 2, 1, 0, 10, 11, 12, 13, 14];

const NIKON_14_LOSSY_SPLIT_SYMS: [u8; 15] = [4, 5, 6, 3, 7, 2, 8, 1, 9, 0, 10, 11, 12, 13, 14];

const NIKON_14_LOSSLESS_COUNTS: [u8; 10] = [0, 1, 4, 2, 2, 3, 1, 2, 0, 0];
const NIKON_14_LOSSLESS_SYMS: [u8; 15] = [7, 6, 8, 5, 9, 4, 10, 3, 11, 12, 2, 0, 1, 13, 14];

/// Probe Nikon NEF metadata without decoding sensor pixels.
pub fn probe_nef(data: &[u8], limits: &DecodeLimits) -> Result<RawMetadata> {
    if classify(data) == FileFormat::Nrw {
        return Err(unsupported_format(FileFormat::Nrw));
    }
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 512)?;
    let (meta, _, _) = build_nef_metadata(data, &tiff, limits)?;
    Ok(meta)
}

/// Decode a Nikon NEF file into raw 16-bit sensor samples.
pub fn decode_nef(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    if classify(data) == FileFormat::Nrw {
        return Err(unsupported_format(FileFormat::Nrw));
    }
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 512)?;
    let (meta, raw_ifd_idx, mk) = build_nef_metadata(data, &tiff, limits)?;
    let note_bytes = nikon_table_bytes(mk.as_ref());
    let xmp_bytes = meta.xmp_bytes();
    let limits = &limits.after_reserving(note_bytes.saturating_add(xmp_bytes))?;

    let bo = tiff.byte_order();
    let raw_ifd = &tiff.ifds()[raw_ifd_idx];
    let w = meta.width as usize;
    let h = meta.height as usize;

    let strip_offsets = raw_ifd.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536);
    let strip_counts = raw_ifd.u64_vec(data, bo, tags::STRIP_BYTE_COUNTS, 65_536);
    if strip_offsets.is_empty() {
        return Err(at!(ParseError::Malformed(
            "Nikon NEF missing StripOffsets".into()
        )));
    }

    let is_he_strip = strip_offsets
        .first()
        .and_then(|&o| usize::try_from(o).ok())
        .and_then(|o| data.get(o..)?.get(..4))
        .is_some_and(|hdr| hdr == b"\xFF\x10\xFF\x50");
    let maker_compression = mk.as_ref().and_then(|note| note.nef_compression);
    let is_he = meta.compression == tags::COMPRESSION_NIKON_HE
        || maker_compression == Some(13)
        || is_he_strip;

    if is_he {
        if maker_compression != Some(13) {
            return Err(at!(ParseError::UnsupportedFeature(
                "Nikon High Efficiency stream with an unidentified HE/HE* mode".into()
            )));
        }
        return decode_nef_he(data, meta, &strip_offsets, &strip_counts, limits, pulse);
    }

    let total_samples = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("NEF dimension overflow".into())))?;
    limits.check_image_allocation(meta.width, meta.height, 1, 2)?;

    let samples = match meta.compression {
        tags::COMPRESSION_UNCOMPRESSED => decode_nef_uncompressed(
            data,
            raw_ifd,
            bo,
            w,
            h,
            meta.bits_per_sample,
            &strip_offsets,
            &strip_counts,
            limits.alloc_pref(),
            pulse,
        )?,
        tags::COMPRESSION_NIKON_NEF => {
            let strip = extract_single_strip(data, &strip_offsets, &strip_counts)?;
            let mk_ref = mk.as_ref().ok_or_else(|| {
                at!(ParseError::Malformed(
                    "compressed Nikon NEF missing MakerNote".into()
                ))
            })?;
            let lin_bytes = mk_ref.linearization_table.as_deref().ok_or_else(|| {
                at!(ParseError::Malformed(
                    "compressed Nikon NEF missing MakerNote 0x0096 LinearizationTable".into()
                ))
            })?;
            let params =
                parse_nikon_0096(lin_bytes, mk_ref.byte_order, meta.bits_per_sample, limits)?;
            let curve = params.curve.as_ref().map_or(0, |c| c.capacity() as u64 * 2);
            limits.check_working_memory(
                (total_samples as u64)
                    .saturating_mul(2)
                    .saturating_add(curve),
            )?;
            decode_nef_compressed(strip, w, h, &params, limits.alloc_pref(), pulse)?
        }
        other => {
            return Err(at!(ParseError::UnsupportedFeature(format!(
                "unsupported Nikon NEF compression {other}"
            ))));
        }
    };

    debug_assert_eq!(samples.len(), total_samples);
    Ok(RawImage {
        metadata: meta,
        data: RawData::U16(samples),
    })
}

fn extract_single_strip<'a>(
    data: &'a [u8],
    strip_offsets: &[u64],
    strip_counts: &[u64],
) -> Result<&'a [u8]> {
    let off = usize::try_from(strip_offsets[0])
        .map_err(|_| at!(ParseError::Malformed("NEF strip offset overflow".into())))?;
    let count = strip_counts
        .first()
        .and_then(|&c| usize::try_from(c).ok())
        .unwrap_or_else(|| data.len().saturating_sub(off));
    let end = off
        .checked_add(count)
        .ok_or_else(|| at!(ParseError::Malformed("NEF strip end overflow".into())))?;
    data.get(off..end).ok_or_else(|| {
        at!(ParseError::UnexpectedEof(format!(
            "NEF compressed strip [{off}..{end}] exceeds file length {}",
            data.len()
        )))
    })
}

#[cfg(not(feature = "nikon-he"))]
fn decode_nef_he(
    _data: &[u8],
    _meta: RawMetadata,
    _strip_offsets: &[u64],
    _strip_counts: &[u64],
    _limits: &DecodeLimits,
    _pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    Err(at!(ParseError::UnsupportedFeature(
        "Nikon High Efficiency (HE) requires opt-in Cargo feature `nikon-he`".into()
    )))
}

#[cfg(feature = "nikon-he")]
fn decode_nef_he(
    data: &[u8],
    mut meta: RawMetadata,
    strip_offsets: &[u64],
    strip_counts: &[u64],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    let w = meta.width as usize;
    let h = meta.height as usize;
    let total_samples = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("NEF dimension overflow".into())))?;
    limits.check_image_allocation(meta.width, meta.height, 1, 2)?;

    let strip = extract_single_strip(data, strip_offsets, strip_counts)?;
    let map_tico_err = |e: ticoraw::TicoError| match e {
        ticoraw::TicoError::Truncated { what, offset } => at!(ParseError::UnexpectedEof(format!(
            "Nikon HE truncated {what} at offset {offset}"
        ))),
        ticoraw::TicoError::Unsupported(msg) => {
            at!(ParseError::UnsupportedFeature(format!("Nikon HE: {msg}")))
        }
        other => at!(ParseError::Malformed(format!("Nikon HE: {other}"))),
    };

    let header_bytes = tico_header_bound(strip)?;
    limits.check_working_memory(header_bytes)?;
    let hdr = ticoraw::header::parse_main_header(strip).map_err(map_tico_err)?;
    if u32::from(hdr.pih.wf) != meta.width || u32::from(hdr.pih.hf) != meta.height {
        return Err(at!(ParseError::Malformed(format!(
            "Nikon HE codestream {}x{} disagrees with TIFF IFD {}x{}",
            hdr.pih.wf, hdr.pih.hf, meta.width, meta.height
        ))));
    }
    if meta.black_level.levels.is_empty()
        && let Ok(curve) = ticoraw::header::TransferCurve::from_extension(&hdr.pih.extension)
    {
        let b = curve.black as f64;
        meta.black_level = BlackLevelSpec {
            repeat_dim: [2, 2],
            levels: alloc::vec![b, b, b, b],
            delta_h: Vec::new(),
            delta_v: Vec::new(),
        };
    }

    // ticoraw 0.2.0 allocates four i32 quarter-resolution planes and
    // either a fifth wavelet plane or the full u16 mosaic. Entropy uses
    // two precinct states, coefficient rows and slice jobs. Reserve
    // for every slice to allow downstream feature unification with rayon.
    let slices = (h as u64 / 4).div_ceil(u64::from(hdr.pih.hsl).max(1));
    let slice_scratch = slices.saturating_mul((w as u64 * 32).saturating_add(64 * 1024));
    let pixels = total_samples as u64;
    let frame = (pixels * 6).max(pixels * 4 + slice_scratch);
    limits.check_working_memory(header_bytes.saturating_add(frame))?;
    drop(hdr);
    let decoded = ticoraw::decode_ticoraw(strip).map_err(map_tico_err)?;
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;

    if decoded.width != w || decoded.height != h || decoded.pixels.len() != total_samples {
        return Err(at!(ParseError::Malformed(format!(
            "Nikon HE decoded {}x{} ({} samples), expected {w}x{h} ({total_samples})",
            decoded.width,
            decoded.height,
            decoded.pixels.len()
        ))));
    }

    Ok(RawImage {
        metadata: meta,
        data: RawData::U16(decoded.pixels),
    })
}

#[cfg(feature = "nikon-he")]
fn tico_header_bound(strip: &[u8]) -> Result<u64> {
    let mut offset = 2;
    while let Some(header) = strip.get(offset..).and_then(|rest| rest.first_chunk::<4>()) {
        let marker = u16::from_be_bytes([header[0], header[1]]);
        if marker == ticoraw::header::SLH {
            // Account for payload copies, component storage, and Vec growth in
            // the index of optional segments, even with empty marker payloads.
            return Ok((offset as u64).saturating_mul(32).saturating_add(4096));
        }
        let size = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if size < 2 {
            return Err(at!(ParseError::Malformed(
                "Nikon HE main header marker length".into()
            )));
        }
        offset = offset.saturating_add(2 + size);
    }
    Err(at!(ParseError::UnexpectedEof(
        "Nikon HE main header".into()
    )))
}

fn nikon_table_bytes(note: Option<&NikonMakerNote>) -> u64 {
    note.and_then(|note| note.linearization_table.as_ref())
        .map_or(0, |table| table.capacity() as u64)
}

fn find_nef_raw_ifd(data: &[u8], tiff: &TiffFile) -> Result<usize> {
    let bo = tiff.byte_order();
    let mut best: Option<(usize, u64)> = None;
    for (idx, ifd) in tiff.ifds().iter().enumerate() {
        let photo = ifd.u16_val(data, bo, tags::PHOTOMETRIC_INTERPRETATION);
        let comp = ifd.u16_val(data, bo, tags::COMPRESSION);
        let subt = ifd.u32_val(data, bo, tags::NEW_SUBFILE_TYPE).unwrap_or(0);
        let is_raw = photo == Some(tags::PHOTOMETRIC_CFA)
            || comp == Some(tags::COMPRESSION_NIKON_NEF)
            || comp == Some(tags::COMPRESSION_NIKON_HE);
        if !is_raw {
            continue;
        }
        let w = ifd.u64_val(data, bo, tags::IMAGE_WIDTH).unwrap_or(0);
        let h = ifd.u64_val(data, bo, tags::IMAGE_LENGTH).unwrap_or(0);
        let area = w.saturating_mul(h);
        if area == 0 {
            continue;
        }
        // Prefer full-resolution NewSubfileType == 0 over reduced CFA previews (e.g. Z 6 Sub[4])
        let score = if subt == 0 {
            area.saturating_add(1 << 40)
        } else {
            area
        };
        if best.is_none_or(|(_, b)| score > b) {
            best = Some((idx, score));
        }
    }
    best.map(|(i, _)| i).ok_or_else(|| {
        at!(ParseError::Malformed(
            "Nikon NEF missing raw CFA IFD".into()
        ))
    })
}

fn build_nef_metadata(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Result<(RawMetadata, usize, Option<NikonMakerNote>)> {
    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();
    let raw_idx = find_nef_raw_ifd(data, tiff)?;
    let raw_ifd = &tiff.ifds()[raw_idx];

    let width = raw_ifd
        .u32_val(data, bo, tags::IMAGE_WIDTH)
        .ok_or_else(|| at!(ParseError::Malformed("NEF missing ImageWidth".into())))?;
    let height = raw_ifd
        .u32_val(data, bo, tags::IMAGE_LENGTH)
        .ok_or_else(|| at!(ParseError::Malformed("NEF missing ImageLength".into())))?;
    let bps = raw_ifd
        .u16_val(data, bo, tags::BITS_PER_SAMPLE)
        .unwrap_or(14);
    let compression = raw_ifd
        .u16_val(data, bo, tags::COMPRESSION)
        .unwrap_or(tags::COMPRESSION_UNCOMPRESSED);
    let orientation = ifd0
        .u16_val(data, bo, tags::ORIENTATION)
        .or_else(|| raw_ifd.u16_val(data, bo, tags::ORIENTATION))
        .unwrap_or(1);

    let make = ifd0
        .ascii_val(data, bo, tags::MAKE)
        .map(|s| String::from(s.trim()))
        .unwrap_or_else(|| String::from("NIKON CORPORATION"));
    let model = ifd0
        .ascii_val(data, bo, tags::MODEL)
        .map(|s| String::from(s.trim()))
        .unwrap_or_default();

    limits.check_image_allocation(width, height, 1, 2)?;

    let mk = parse_nikon_makernote_checked(data, tiff, limits)?;
    if mk.as_ref().and_then(|note| note.nef_compression) == Some(14) {
        return Err(at!(ParseError::UnsupportedFeature(
            "Nikon High Efficiency* (HE*)".into()
        )));
    }
    let limits = &limits.after_reserving(nikon_table_bytes(mk.as_ref()))?;
    let cfa = read_ifd_cfa(raw_ifd, data, bo).unwrap_or_else(CfaPattern::rggb);

    let active_area = [0u32, 0u32, height, width];
    let (default_crop_origin, default_crop_size) = match mk.as_ref().and_then(|m| m.crop_hi_speed) {
        Some([left, top, cw, ch])
            if left.saturating_add(cw) <= width && top.saturating_add(ch) <= height =>
        {
            (
                [f64::from(left), f64::from(top)],
                [f64::from(cw), f64::from(ch)],
            )
        }
        _ => ([0.0, 0.0], [f64::from(width), f64::from(height)]),
    };

    // Nikon MakerNote 0x003D BlackLevel: newer 14-bit-native Nikon bodies (e.g. D7200, Z 6)
    // record 0x003D in 14-bit units (e.g. 600, 1008) even when shooting 12-bit NEF,
    // where the actual 12-bit black level is shifted right by 2 (150, 252).
    let black_level = match mk.as_ref().and_then(|m| m.black_level) {
        Some(mut bl) => {
            if bps <= 12 && bl.iter().any(|&v| v >= 500.0) {
                for v in &mut bl {
                    *v = f64::from((*v as u32) >> 2);
                }
            }
            BlackLevelSpec {
                repeat_dim: [2, 2],
                levels: alloc::vec![bl[0], bl[1], bl[2], bl[3]],
                delta_h: Vec::new(),
                delta_v: Vec::new(),
            }
        }
        None => BlackLevelSpec::default(),
    };

    let wl = f64::from((1u32 << bps.clamp(8, 16)) - 1);

    let as_shot_neutral = mk.as_ref().and_then(|m| m.wb_rb_levels).map(|wb| {
        // Nikon WB_RBLevels = [R, B, G1, G2] multipliers -> AsShotNeutral = G / mult
        let g = 0.5 * (wb[2] + wb[3]);
        let r_n = (g / wb[0]).clamp(1e-4, 10.0);
        let b_n = (g / wb[1]).clamp(1e-4, 10.0);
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

    let strip_count = raw_ifd.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536).len();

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
        strip_or_tile_count: strip_count,
    };

    Ok((meta, raw_idx, mk))
}

fn read_ifd_cfa(ifd: &Ifd, data: &[u8], bo: ByteOrder) -> Option<CfaPattern> {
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

#[allow(clippy::too_many_arguments)]
fn decode_nef_uncompressed(
    data: &[u8],
    raw_ifd: &Ifd,
    bo: ByteOrder,
    w: usize,
    h: usize,
    bps: u16,
    strip_offsets: &[u64],
    strip_counts: &[u64],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let total = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("NEF output overflow".into())))?;
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total)?;
    let rps = raw_ifd
        .u32_val(data, bo, tags::ROWS_PER_STRIP)
        .unwrap_or(h as u32) as usize;
    let rps = rps.max(1);

    // Determine whether strips store 16-bit container words (e.g. D300 14-bit BE) or tightly packed `bps`-bit MSB-first (e.g. D200 12-bit BE).
    let first_rows = rps.min(h);
    let packed_first_strip = first_rows * (w * usize::from(bps)).div_ceil(8);
    let u16_first_strip = first_rows * w * 2;
    let effective_bps: u16 = match strip_counts.first().copied() {
        Some(c) if (c as usize) >= u16_first_strip => 16,
        Some(c) if (c as usize) >= packed_first_strip => bps,
        None => {
            let off0 = usize::try_from(strip_offsets[0]).unwrap_or(0);
            if data.len().saturating_sub(off0) >= total * 2 {
                16
            } else {
                bps
            }
        }
        _ => bps,
    };
    let row_bytes = if effective_bps == 16 {
        w * 2
    } else {
        (w * usize::from(effective_bps)).div_ceil(8)
    };

    let mut y = 0usize;
    for (si, &off_u64) in strip_offsets.iter().enumerate() {
        pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        let off = usize::try_from(off_u64)
            .map_err(|_| at!(ParseError::Malformed("NEF strip offset overflow".into())))?;
        let rows_here = rps.min(h.saturating_sub(y));
        let expected = rows_here * row_bytes;
        let end = off
            .checked_add(expected)
            .ok_or_else(|| at!(ParseError::Malformed("NEF strip end overflow".into())))?;
        if end > data.len() {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "NEF uncompressed strip {si} [{off}..{end}] exceeds file length {}",
                data.len()
            ))));
        }
        for r in 0..rows_here {
            if (r & 63) == 0 {
                pulse.check().map_err(|r| at!(ParseError::from(r)))?;
            }
            let src_row = &data[off + r * row_bytes..off + (r + 1) * row_bytes];
            let dst_row = &mut out[(y + r) * w..(y + r + 1) * w];
            unpack_u16_row(src_row, dst_row, effective_bps, bo)?;
        }
        y += rows_here;
        if y >= h {
            break;
        }
    }

    Ok(out)
}

// ── Nikon NEF Huffman & Linearization Curve Decoder ───────

/// Fast 10-bit prefix lookup table for Nikon NEF canonical Huffman trees (all codes <= 10 bits).
struct NikonHuffLut {
    lut: [NikonHuffEntry; 1024],
}

#[derive(Clone, Copy, Default)]
struct NikonHuffEntry {
    bits: u8,
    extra: u8,
    diff: i16,
}

#[inline(always)]
fn extend_nef_diff(raw: u32, bits: u32) -> i32 {
    if raw < (1 << (bits - 1)) {
        raw as i32 - ((1 << bits) - 1)
    } else {
        raw as i32
    }
}

impl NikonHuffLut {
    fn from_canonical(counts: &[u8; 10], syms: &[u8]) -> Result<Self> {
        let mut lut = [NikonHuffEntry::default(); 1024];
        let mut code = 0usize;
        let mut si = 0usize;
        for (idx, &cnt) in counts.iter().enumerate() {
            let bits = (idx + 1) as u8;
            for _ in 0..cnt {
                let sym = *syms.get(si).ok_or_else(|| {
                    at!(ParseError::Malformed(
                        "Nikon Huffman symbol list shorter than counts".into()
                    ))
                })?;
                si += 1;
                let shift = 10usize - usize::from(bits);
                let fill = 1usize << shift;
                let base = code << shift;
                if base + fill > 1024 {
                    return Err(at!(ParseError::Malformed(
                        "Nikon Huffman Kraft sum overflow".into()
                    )));
                }
                for (suffix, slot) in lut[base..base + fill].iter_mut().enumerate() {
                    // The 10-bit prefix often includes the entire residual. Decode
                    // it once here, leaving long residuals for the bitstream reader.
                    *slot = match sym {
                        0 => NikonHuffEntry {
                            bits,
                            extra: 0,
                            diff: 0,
                        },
                        16 => NikonHuffEntry {
                            bits,
                            extra: 0,
                            diff: i16::MIN,
                        },
                        n if usize::from(n) <= shift => NikonHuffEntry {
                            bits: bits + n,
                            extra: 0,
                            diff: extend_nef_diff(
                                (suffix >> (shift - usize::from(n))) as u32,
                                u32::from(n),
                            ) as i16,
                        },
                        extra => NikonHuffEntry {
                            bits,
                            extra,
                            diff: 0,
                        },
                    };
                }
                code += 1;
            }
            code <<= 1;
        }
        Ok(Self { lut })
    }
}

struct Nikon0096Params {
    vpred: [[i32; 2]; 2],
    tree_main: NikonHuffLut,
    tree_split: Option<NikonHuffLut>,
    split_row: usize,
    curve: Option<Vec<u16>>,
}

/// Parse Nikon MakerNote tag `0x0096` (`LinearizationTable`) for compressed NEFs.
fn parse_nikon_0096(
    raw: &[u8],
    bo: ByteOrder,
    bps: u16,
    limits: &DecodeLimits,
) -> Result<Nikon0096Params> {
    if raw.len() < 10 {
        return Err(at!(ParseError::Malformed(format!(
            "Nikon 0x0096 table too short ({} bytes)",
            raw.len()
        ))));
    }
    let read_u16 = |off: usize| -> u16 {
        match bo {
            ByteOrder::BigEndian => u16::from_be_bytes([raw[off], raw[off + 1]]),
            ByteOrder::LittleEndian => u16::from_le_bytes([raw[off], raw[off + 1]]),
        }
    };

    let ver0 = raw[0];
    let ver1 = raw[1];
    let vpred = [
        [i32::from(read_u16(2)), i32::from(read_u16(4))],
        [i32::from(read_u16(6)), i32::from(read_u16(8))],
    ];

    let is_14 = bps >= 14;
    let max_val: usize = 1usize << bps.clamp(8, 16);

    match (ver0, ver1) {
        // Lossless NEF (e.g. D7200, Z 6: ver = 0x46/0x30 or 0x46/0x20 or 0x49/*)
        (0x46 | 0x49, _) => {
            let tree_main = if is_14 {
                NikonHuffLut::from_canonical(&NIKON_14_LOSSLESS_COUNTS, &NIKON_14_LOSSLESS_SYMS)?
            } else {
                NikonHuffLut::from_canonical(&NIKON_12_LOSSLESS_COUNTS, &NIKON_12_LOSSLESS_SYMS)?
            };
            Ok(Nikon0096Params {
                vpred,
                tree_main,
                tree_split: None,
                split_row: usize::MAX,
                curve: None,
            })
        }
        // Lossy Type 1 (12-bit direct quantization table, e.g. D70, D40X: ver = 0x44, 0x10)
        (0x44, 0x10) => {
            if raw.len() < 12 {
                return Err(at!(ParseError::Malformed(
                    "Nikon 0x0096 Lossy Type 1 header truncated".into()
                )));
            }
            let csize = usize::from(read_u16(10));
            let need = 12 + csize * 2;
            if csize == 0 || need > raw.len() {
                return Err(at!(ParseError::Malformed(format!(
                    "Nikon 0x0096 Lossy Type 1 curve size {csize} exceeds length {}",
                    raw.len()
                ))));
            }
            limits.check_working_memory(csize as u64 * 2)?;
            let mut curve = Vec::with_capacity(csize);
            for i in 0..csize {
                curve.push(read_u16(12 + i * 2));
            }
            let tree_main = if is_14 {
                NikonHuffLut::from_canonical(&NIKON_14_LOSSY_COUNTS, &NIKON_14_LOSSY_SYMS)?
            } else {
                NikonHuffLut::from_canonical(&NIKON_12_LOSSY_COUNTS, &NIKON_12_LOSSY_SYMS)?
            };
            Ok(Nikon0096Params {
                vpred,
                tree_main,
                tree_split: None,
                split_row: usize::MAX,
                curve: Some(curve),
            })
        }
        // Lossy Type 2 (257-knot floor-interpolated curve, e.g. D3200 12-bit, D7200 14-bit: ver = 0x44, 0x20)
        (0x44, 0x20) => {
            if raw.len() < 12 {
                return Err(at!(ParseError::Malformed(
                    "Nikon 0x0096 Lossy Type 2 header truncated".into()
                )));
            }
            let csize = usize::from(read_u16(10));
            let need = 12 + csize * 2;
            if csize < 2 || need > raw.len() {
                return Err(at!(ParseError::Malformed(format!(
                    "Nikon 0x0096 Lossy Type 2 knot count {csize} invalid for length {}",
                    raw.len()
                ))));
            }
            let segments = csize - 1;
            let step = (max_val / segments).max(1);
            limits.check_working_memory(max_val as u64 * 2)?;
            let mut curve = alloc::vec![0u16; max_val];
            for i in 0..segments {
                let a = i32::from(read_u16(12 + i * 2));
                let b = i32::from(read_u16(12 + (i + 1) * 2));
                let base = i * step;
                for j in 0..step {
                    let idx = base + j;
                    if idx >= max_val {
                        break;
                    }
                    // Exact Nikon Type 2 floor interpolation between adjacent knots
                    let val = a + ((b - a) * (j as i32)) / (step as i32);
                    curve[idx] = val.clamp(0, 65535) as u16;
                }
            }
            let tree_main = if is_14 {
                NikonHuffLut::from_canonical(&NIKON_14_LOSSY_COUNTS, &NIKON_14_LOSSY_SYMS)?
            } else {
                NikonHuffLut::from_canonical(&NIKON_12_LOSSY_COUNTS, &NIKON_12_LOSSY_SYMS)?
            };
            let tree_split = Some(if is_14 {
                NikonHuffLut::from_canonical(&NIKON_14_LOSSY_COUNTS, &NIKON_14_LOSSY_SPLIT_SYMS)?
            } else {
                NikonHuffLut::from_canonical(&NIKON_12_LOSSY_COUNTS, &NIKON_12_LOSSY_SPLIT_SYMS)?
            });
            Ok(Nikon0096Params {
                vpred,
                tree_main,
                tree_split,
                // Type 2 split row (only active on older cameras with explicit split marker)
                split_row: usize::MAX,
                curve: Some(curve),
            })
        }
        _ => Err(at!(ParseError::UnsupportedFeature(format!(
            "unsupported Nikon 0x0096 version (0x{ver0:02X}, 0x{ver1:02X})"
        )))),
    }
}

/// MSB-first bitreader for Nikon NEF compressed bitstreams (no JPEG 0xFF00 byte stuffing).
struct NefBitReader<'a> {
    remaining: &'a [u8],
    buf: u64,
    bits: u32,
}

impl<'a> NefBitReader<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        Self {
            remaining: data,
            buf: 0,
            bits: 0,
        }
    }

    #[inline(always)]
    fn fill(&mut self) {
        let word = match self.remaining.split_first_chunk::<4>() {
            Some((word, rest)) => {
                self.remaining = rest;
                *word
            }
            None => {
                // Preserve zero padding past the end of the Nikon strip.
                let mut word = [0; 4];
                word[..self.remaining.len()].copy_from_slice(self.remaining);
                self.remaining = &[];
                word
            }
        };
        self.buf = (self.buf << 32) | u64::from(u32::from_be_bytes(word));
        self.bits += 32;
    }

    #[inline(always)]
    fn decode_diff(&mut self, huff: &NikonHuffLut) -> Result<i32> {
        if self.bits < 26 {
            self.fill();
        }
        let idx = ((self.buf >> (self.bits - 10)) & 0x3FF) as usize;
        let entry = huff.lut[idx];
        if entry.bits == 0 {
            return Err(at!(ParseError::Malformed(
                "invalid Nikon NEF Huffman code in bitstream".into()
            )));
        }
        self.bits -= u32::from(entry.bits);
        if entry.extra == 0 {
            return Ok(i32::from(entry.diff));
        }
        let n = u32::from(entry.extra);
        self.bits -= n;
        let raw = ((self.buf >> self.bits) as u32) & ((1 << n) - 1);
        Ok(extend_nef_diff(raw, n))
    }
}

fn decode_nef_compressed(
    stream: &[u8],
    width: usize,
    height: usize,
    params: &Nikon0096Params,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    if width < 2 || height == 0 {
        return Err(at!(ParseError::LimitExceeded(
            LimitKind::Dimension,
            format!("invalid Nikon NEF dimensions {width}x{height}"),
        )));
    }
    let total = width
        .checked_mul(height)
        .ok_or_else(|| at!(ParseError::Malformed("NEF output overflow".into())))?;
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total)?;
    let mut br = NefBitReader::new(stream);

    let mut vpred = params.vpred;
    let map = |val: i32| match params.curve.as_deref() {
        Some(lut) if !lut.is_empty() => lut[val.clamp(0, (lut.len() - 1) as i32) as usize],
        _ => val as u16,
    };

    for (row, dst) in out.chunks_exact_mut(width).enumerate() {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        let huff = if row >= params.split_row {
            params.tree_split.as_ref().unwrap_or(&params.tree_main)
        } else {
            &params.tree_main
        };
        let vertical = &mut vpred[row & 1];
        let mut left = vertical[0].wrapping_add(br.decode_diff(huff)?);
        let mut right = vertical[1].wrapping_add(br.decode_diff(huff)?);
        *vertical = [left, right];
        dst[0] = map(left);
        dst[1] = map(right);

        let (pairs, tail) = dst[2..].as_chunks_mut::<2>();
        for pair in pairs {
            left = left.wrapping_add(br.decode_diff(huff)?);
            right = right.wrapping_add(br.decode_diff(huff)?);
            *pair = [map(left), map(right)];
        }
        if let [last] = tail {
            *last = map(left.wrapping_add(br.decode_diff(huff)?));
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_nef_stream(
        samples: &[u16],
        w: usize,
        h: usize,
        vpred_init: [[i32; 2]; 2],
        counts: &[u8; 10],
        syms: &[u8],
    ) -> Vec<u8> {
        // Build symbol -> (code, len) table
        let mut sym_enc = [(0u32, 0u32); 16];
        let mut code = 0u32;
        let mut si = 0usize;
        for (idx, &cnt) in counts.iter().enumerate() {
            let bits = (idx + 1) as u32;
            for _ in 0..cnt {
                sym_enc[usize::from(syms[si])] = (code, bits);
                si += 1;
                code += 1;
            }
            code <<= 1;
        }

        let mut stream = Vec::new();
        let mut bbuf = 0u64;
        let mut bcnt = 0u32;
        let mut push = |val: u32, len: u32, dst: &mut Vec<u8>| {
            if len == 0 {
                return;
            }
            bbuf = (bbuf << len) | u64::from(val & ((1u32 << len) - 1));
            bcnt += len;
            while bcnt >= 8 {
                bcnt -= 8;
                dst.push(((bbuf >> bcnt) & 0xFF) as u8);
            }
        };

        let mut vpred = vpred_init;
        for row in 0..h {
            let p = row & 1;
            let mut hpred = vpred[p];
            for col in 0..w {
                let v = i32::from(samples[row * w + col]);
                let ci = col & 1;
                let diff = v - hpred[ci];
                hpred[ci] = v;
                if col < 2 {
                    vpred[p][ci] = v;
                }
                if diff == 0 {
                    let (cw, cl) = sym_enc[0];
                    push(cw, cl, &mut stream);
                } else {
                    let nb = (32 - diff.unsigned_abs().leading_zeros()) as usize;
                    let (cw, cl) = sym_enc[nb];
                    push(cw, cl, &mut stream);
                    let extra = if diff > 0 {
                        diff as u32
                    } else {
                        ((diff + ((1i32 << nb) - 1)) as u32) & ((1u32 << nb) - 1)
                    };
                    push(extra, nb as u32, &mut stream);
                }
            }
        }
        drop(push);
        if bcnt > 0 {
            stream.push(((bbuf << (8 - bcnt)) & 0xFF) as u8);
        }
        stream
    }

    #[test]
    fn nef_odd_rows_cross_word_refills_with_short_and_long_differences() {
        let expected = [
            512, 513, 512, 510, 542, 514, 512, 513, 801, 499, 523, 505, 521, 508, 767,
        ];
        let vpred = [[512, 512]; 2];
        let stream = encode_nef_stream(
            &expected,
            5,
            3,
            vpred,
            &NIKON_12_LOSSLESS_COUNTS,
            &NIKON_12_LOSSLESS_SYMS,
        );
        let params = Nikon0096Params {
            vpred,
            tree_main: NikonHuffLut::from_canonical(
                &NIKON_12_LOSSLESS_COUNTS,
                &NIKON_12_LOSSLESS_SYMS,
            )
            .unwrap(),
            tree_split: None,
            split_row: usize::MAX,
            curve: None,
        };
        let decoded = decode_nef_compressed(
            &stream,
            5,
            3,
            &params,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        assert_eq!(decoded, expected);
    }

    #[test]
    fn nef_14bit_lossless_and_lossy2_curve_roundtrip() {
        let w = 20usize;
        let h = 12usize;
        let mut expected = Vec::with_capacity(w * h);
        for r in 0..h {
            for c in 0..w {
                let v =
                    ((1500 + r * 77 + c * 41 + if (c & 1) == 0 { 0 } else { 400 }) & 0x3FFF) as u16;
                expected.push(v);
            }
        }
        let vpred = [[2048, 2048], [2048, 2048]];
        let stream = encode_nef_stream(
            &expected,
            w,
            h,
            vpred,
            &NIKON_14_LOSSLESS_COUNTS,
            &NIKON_14_LOSSLESS_SYMS,
        );
        // Build synthetic 0x0096 v0x46/0x30 (LE)
        let mut raw96 = alloc::vec![0x46u8, 0x30u8];
        for v in [2048u16; 4] {
            raw96.extend_from_slice(&v.to_le_bytes());
        }
        let params = parse_nikon_0096(
            &raw96,
            ByteOrder::LittleEndian,
            14,
            &DecodeLimits::default(),
        )
        .unwrap();
        let decoded = decode_nef_compressed(
            &stream,
            w,
            h,
            &params,
            AllocPref::default(),
            &how_far::NoPulse,
        )
        .unwrap();
        assert_eq!(
            decoded, expected,
            "0-LSB exact Nikon 14-bit lossless roundtrip"
        );

        // Verify Lossy Type 2 floor interpolation on 12-bit knot [7]=112 -> [8]=143 (step 16)
        let mut raw_l2 = alloc::vec![0x44u8, 0x20u8];
        for v in [328u16; 4] {
            raw_l2.extend_from_slice(&v.to_be_bytes());
        }
        raw_l2.extend_from_slice(&257u16.to_be_bytes());
        for i in 0..257u16 {
            let val = if i <= 7 {
                i * 16
            } else if i == 8 {
                143
            } else {
                4095
            };
            raw_l2.extend_from_slice(&val.to_be_bytes());
        }
        let p2 =
            parse_nikon_0096(&raw_l2, ByteOrder::BigEndian, 12, &DecodeLimits::default()).unwrap();
        let curve = p2.curve.as_ref().unwrap();
        assert_eq!(curve[112], 112);
        assert_eq!(curve[114], 115); // 112 + (31 * 2) / 16 = 115 (floor, matching Nikon/LibRaw)
        assert_eq!(curve[128], 143);
    }
}
