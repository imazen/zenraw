//! Generic TIFF-EP (ISO 12234-2) and Leaf `.mos` RAW decoder.
//!
//! Handles non-DNG TIFF-based camera RAWs that store sensor pixels in standard
//! Uncompressed, LJPEG-92 (Compression 6/7/99), or Deflate (8/32946) strips or tiles:
//! - Leaf `.mos` (Aptus / Valeo / Credo, Compression = 99 LJPEG-92 + `0x8606` PKTS metadata)
//! - Generic TIFF-EP CFA RAWs (Hasselblad `.3fr`/`.fff`, Kodak uncompressed/LJPEG, Leica, Mamiya)

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;

use crate::dng::{
    BlackLevelSpec, CfaPattern, DngColorProfile, RawData, RawImage, RawMetadata, SensorLayout,
};
use crate::error::{LimitKind, ParseError, Result, alloc_zeroed};
use crate::limits::DecodeLimits;
use crate::ljpeg::decode_ljpeg;
use crate::makernote::{LeafPktsMetadata, parse_leaf_pkts};
use crate::tags;
use crate::tiff::{ByteOrder, Ifd, TiffFile};
use crate::unpack::{undo_horizontal_diff_u16, unpack_u16_row};
use crate::xmp::extract_xmp_checked;

/// Probe generic TIFF-EP / Leaf `.mos` metadata without decoding sensor pixels.
pub fn probe_tiff_ep(data: &[u8], limits: &DecodeLimits) -> Result<RawMetadata> {
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 2 * 1024)?;
    let (meta, _) = build_tiff_ep_metadata(data, &tiff, limits)?;
    Ok(meta)
}

/// Decode a generic TIFF-EP / Leaf `.mos` RAW file into raw sensor samples.
pub fn decode_tiff_ep(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 2 * 1024)?;
    let (meta, raw_idx) = build_tiff_ep_metadata(data, &tiff, limits)?;
    let limits = &limits.after_reserving(meta.xmp_bytes())?;
    if meta.compression == tags::COMPRESSION_PACKBITS {
        return Err(at!(ParseError::UnsupportedFeature(
            "TIFF-EP PackBits".into()
        )));
    }

    let bo = tiff.byte_order();
    let raw = &tiff.ifds()[raw_idx];
    let img_w = meta.width as usize;
    let img_h = meta.height as usize;
    let spp = usize::from(meta.samples_per_pixel);
    let total_samples = img_w
        .checked_mul(img_h)
        .and_then(|p| p.checked_mul(spp))
        .ok_or_else(|| at!(ParseError::Malformed("TIFF-EP output size overflow".into())))?;

    let sensor = (total_samples as u64).saturating_mul(2);
    let tile_samples = u64::from(meta.tile_width)
        .saturating_mul(u64::from(meta.tile_height))
        .saturating_mul(u64::from(meta.samples_per_pixel));
    let scratch = if meta.compression == tags::COMPRESSION_UNCOMPRESSED {
        u64::from(meta.tile_width) * u64::from(meta.samples_per_pixel) * 2
    } else {
        tile_samples
            .saturating_mul(4)
            .saturating_add(crate::ljpeg::HEADER_HEAP_BYTES)
    };
    limits.check_working_memory(sensor.saturating_add(scratch))?;

    let (offsets, counts) = if meta.is_tiled {
        (
            raw.u64_vec(data, bo, tags::TILE_OFFSETS, 65_536),
            raw.u64_vec(data, bo, tags::TILE_BYTE_COUNTS, 65_536),
        )
    } else {
        (
            raw.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536),
            raw.u64_vec(data, bo, tags::STRIP_BYTE_COUNTS, 65_536),
        )
    };

    if offsets.is_empty() {
        return Err(at!(ParseError::Malformed(
            "TIFF-EP RAW IFD missing strip/tile offsets".into()
        )));
    }

    let tw = meta.tile_width as usize;
    let th = meta.tile_height as usize;
    let tiles_x = if meta.is_tiled { img_w.div_ceil(tw) } else { 1 };

    let mut out: Vec<u16> = alloc_zeroed(limits.alloc_pref(), true, total_samples)?;

    for (idx, &off_u64) in offsets.iter().enumerate().take(meta.strip_or_tile_count) {
        pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        let off = usize::try_from(off_u64).map_err(|_| {
            at!(ParseError::Malformed(
                "TIFF-EP chunk offset overflow".into()
            ))
        })?;
        let len = counts
            .get(idx)
            .and_then(|&c| usize::try_from(c).ok())
            .unwrap_or_else(|| data.len().saturating_sub(off));
        let end = off
            .checked_add(len)
            .ok_or_else(|| at!(ParseError::Malformed("TIFF-EP chunk end overflow".into())))?;
        if end > data.len() {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "TIFF-EP chunk {idx} [{off}..{end}] exceeds file length {}",
                data.len()
            ))));
        }
        let chunk = &data[off..end];

        let (tx, ty) = if meta.is_tiled {
            (idx % tiles_x, idx / tiles_x)
        } else {
            (0, idx)
        };
        let x0 = tx * tw;
        let y0 = ty * th;
        let copy_w = tw.min(img_w.saturating_sub(x0));
        let copy_h = th.min(img_h.saturating_sub(y0));
        if copy_w == 0 || copy_h == 0 {
            continue;
        }

        match meta.compression {
            tags::COMPRESSION_OLD_JPEG
            | tags::COMPRESSION_JPEG
            | tags::COMPRESSION_LEAF_KODAK_JPEG => {
                let max_chunk_samples = tw
                    .checked_mul(th)
                    .and_then(|p| p.checked_mul(spp))
                    .unwrap_or(usize::MAX);
                let lj = decode_ljpeg(
                    chunk,
                    Some(copy_h),
                    max_chunk_samples.max(copy_w * copy_h * spp),
                    limits.alloc_pref(),
                    pulse,
                )?;
                let tile_row_s = lj.row_samples;
                for r in 0..copy_h {
                    let src_start = r * tile_row_s;
                    let src_end = src_start + copy_w * spp;
                    if src_end > lj.samples.len() {
                        return Err(at!(ParseError::UnexpectedEof(format!(
                            "TIFF-EP LJPEG chunk {idx} row {r} truncated"
                        ))));
                    }
                    let dst_start = ((y0 + r) * img_w + x0) * spp;
                    out[dst_start..dst_start + copy_w * spp]
                        .copy_from_slice(&lj.samples[src_start..src_end]);
                }
            }
            tags::COMPRESSION_UNCOMPRESSED => {
                let row_samples = if meta.is_tiled { tw } else { copy_w } * spp;
                let row_bytes = (row_samples * usize::from(meta.bits_per_sample)).div_ceil(8);
                let mut row_buf: Vec<u16> = alloc_zeroed(limits.alloc_pref(), true, row_samples)?;
                for r in 0..copy_h {
                    if (r & 63) == 0 {
                        pulse.check().map_err(|r| at!(ParseError::from(r)))?;
                    }
                    let src_row =
                        chunk
                            .get(r * row_bytes..(r + 1) * row_bytes)
                            .ok_or_else(|| {
                                at!(ParseError::UnexpectedEof(format!(
                                    "TIFF-EP uncompressed chunk {idx} row {r} truncated"
                                )))
                            })?;
                    unpack_u16_row(src_row, &mut row_buf, meta.bits_per_sample, bo)?;
                    if meta.predictor == tags::PREDICTOR_HORIZONTAL_DIFF {
                        undo_horizontal_diff_u16(&mut row_buf, spp);
                    }
                    let dst_start = ((y0 + r) * img_w + x0) * spp;
                    out[dst_start..dst_start + copy_w * spp]
                        .copy_from_slice(&row_buf[..copy_w * spp]);
                }
            }
            other => {
                return Err(at!(ParseError::UnsupportedFeature(format!(
                    "unsupported TIFF-EP RAW compression {other}"
                ))));
            }
        }
    }

    Ok(RawImage {
        metadata: meta,
        data: RawData::U16(out),
    })
}

fn select_tiff_ep_raw_ifd(data: &[u8], tiff: &TiffFile) -> Result<usize> {
    let bo = tiff.byte_order();
    let mut best: Option<(usize, u64, u32)> = None;

    for (idx, ifd) in tiff.ifds().iter().enumerate() {
        let Some(w) = ifd.u32_val(data, bo, tags::IMAGE_WIDTH) else {
            continue;
        };
        let Some(h) = ifd.u32_val(data, bo, tags::IMAGE_LENGTH) else {
            continue;
        };
        if w == 0 || h == 0 {
            continue;
        }
        let has_data =
            ifd.entry(tags::STRIP_OFFSETS).is_some() || ifd.entry(tags::TILE_OFFSETS).is_some();
        if !has_data {
            continue;
        }
        let comp = ifd
            .u16_val(data, bo, tags::COMPRESSION)
            .unwrap_or(tags::COMPRESSION_UNCOMPRESSED);
        let photo = ifd
            .u16_val(data, bo, tags::PHOTOMETRIC_INTERPRETATION)
            .unwrap_or(0);
        let subfile = ifd.u32_val(data, bo, tags::NEW_SUBFILE_TYPE).unwrap_or(0);
        let bps = ifd.u16_val(data, bo, tags::BITS_PER_SAMPLE).unwrap_or(8);

        let is_raw_candidate = photo == tags::PHOTOMETRIC_CFA
            || comp == tags::COMPRESSION_LEAF_KODAK_JPEG
            || ifd.entry(tags::LEAF_MOS_METADATA).is_some()
            || (bps > 8
                && matches!(
                    comp,
                    tags::COMPRESSION_UNCOMPRESSED
                        | tags::COMPRESSION_JPEG
                        | tags::COMPRESSION_OLD_JPEG
                        | tags::COMPRESSION_DEFLATE
                        | tags::COMPRESSION_OLD_DEFLATE
                ));
        if !is_raw_candidate {
            continue;
        }

        let priority: u32 = u32::from(photo == tags::PHOTOMETRIC_CFA) * 4
            + u32::from(comp == tags::COMPRESSION_LEAF_KODAK_JPEG) * 4
            + u32::from(subfile == 0) * 2
            + u32::from(bps > 8);
        let area = u64::from(w) * u64::from(h);
        if best.is_none_or(|(_, ba, bp)| (priority, area) > (bp, ba)) {
            best = Some((idx, area, priority));
        }
    }

    best.map(|(idx, _, _)| idx).ok_or_else(|| {
        at!(ParseError::UnsupportedType(
            "TIFF file does not contain a supported TIFF-EP RAW IFD".into()
        ))
    })
}

fn build_tiff_ep_metadata(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Result<(RawMetadata, usize)> {
    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();
    let raw_idx = select_tiff_ep_raw_ifd(data, tiff)?;
    let raw = &tiff.ifds()[raw_idx];

    let width = raw
        .u32_val(data, bo, tags::IMAGE_WIDTH)
        .ok_or_else(|| at!(ParseError::Malformed("TIFF-EP missing ImageWidth".into())))?;
    let height = raw
        .u32_val(data, bo, tags::IMAGE_LENGTH)
        .ok_or_else(|| at!(ParseError::Malformed("TIFF-EP missing ImageLength".into())))?;
    let spp = raw.u16_val(data, bo, tags::SAMPLES_PER_PIXEL).unwrap_or(1);
    let bps = raw.u16_val(data, bo, tags::BITS_PER_SAMPLE).unwrap_or(16);
    let comp = raw
        .u16_val(data, bo, tags::COMPRESSION)
        .unwrap_or(tags::COMPRESSION_UNCOMPRESSED);
    let pred = raw
        .u16_val(data, bo, tags::PREDICTOR)
        .unwrap_or(tags::PREDICTOR_NONE);
    let photo = raw
        .u16_val(data, bo, tags::PHOTOMETRIC_INTERPRETATION)
        .unwrap_or(tags::PHOTOMETRIC_CFA);

    limits.check_image_allocation(width, height, u32::from(spp), 2)?;

    if comp == 34713 || comp == 32767 {
        return Err(at!(ParseError::UnsupportedType(format!(
            "unsupported vendor TIFF-RAW compression {comp} in generic TIFF-EP path"
        ))));
    }

    // Parse Leaf PKTS metadata (tag 0x8606) if present
    let leaf: Option<LeafPktsMetadata> = raw
        .entry(tags::LEAF_MOS_METADATA)
        .or_else(|| ifd0.entry(tags::LEAF_MOS_METADATA))
        .and_then(|e| e.raw_bytes(data, bo))
        .map(parse_leaf_pkts);

    let make = ifd0
        .ascii_val(data, bo, tags::MAKE)
        .map(|s| String::from(s.trim()))
        .or_else(|| leaf.as_ref().and_then(|l| l.make.clone()))
        .unwrap_or_default();
    let model = ifd0
        .ascii_val(data, bo, tags::MODEL)
        .map(|s| String::from(s.trim()))
        .or_else(|| leaf.as_ref().and_then(|l| l.model.clone()))
        .unwrap_or_default();
    let orientation = ifd0
        .u16_val(data, bo, tags::ORIENTATION)
        .or_else(|| leaf.as_ref().and_then(|l| l.orientation))
        .unwrap_or(1);

    let cfa = read_cfa(raw, data, bo)
        .or_else(|| read_cfa(ifd0, data, bo))
        .or_else(|| leaf.as_ref().and_then(|l| l.cfa.clone()))
        .or_else(|| {
            if spp == 1
                && (photo == tags::PHOTOMETRIC_CFA || comp == tags::COMPRESSION_LEAF_KODAK_JPEG)
            {
                Some(CfaPattern::rggb())
            } else {
                None
            }
        });

    let layout = if spp >= 3 {
        SensorLayout::LinearRaw
    } else if let Some(ref c) = cfa {
        if c.is_bayer() {
            SensorLayout::Bayer
        } else if c.is_xtrans() {
            SensorLayout::XTrans
        } else {
            SensorLayout::OtherCfa
        }
    } else {
        SensorLayout::Monochrome
    };

    let is_tiled = raw.entry(tags::TILE_OFFSETS).is_some();
    let (tile_width, tile_height, strip_or_tile_count) = if is_tiled {
        let tw = raw.u32_val(data, bo, tags::TILE_WIDTH).unwrap_or(width);
        let th = raw.u32_val(data, bo, tags::TILE_LENGTH).unwrap_or(height);
        if tw == 0 || th == 0 {
            return Err(at!(ParseError::LimitExceeded(
                LimitKind::Dimension,
                "TIFF-EP zero tile dimensions".into()
            )));
        }
        let n = raw.u64_vec(data, bo, tags::TILE_OFFSETS, 65_536).len();
        (tw, th, n)
    } else {
        let rps = raw
            .u32_val(data, bo, tags::ROWS_PER_STRIP)
            .unwrap_or(height)
            .max(1);
        let n = raw.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536).len();
        (width, rps, n)
    };

    let default_wl = f64::from((1u32 << bps.clamp(8, 16)) - 1);
    let color_profile = DngColorProfile {
        analog_balance: [1.0, 1.0, 1.0],
        as_shot_neutral: leaf.as_ref().and_then(|l| l.as_shot_neutral),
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
        samples_per_pixel: spp,
        bits_per_sample: bps,
        sample_format: tags::SAMPLE_FORMAT_UINT,
        compression: comp,
        predictor: pred,
        planar_configuration: 1,
        photometric: photo,
        orientation,
        sensor_layout: layout,
        cfa,
        active_area: [0, 0, height, width],
        masked_areas: Vec::new(),
        default_crop_origin: [0.0, 0.0],
        default_crop_size: [f64::from(width), f64::from(height)],
        default_scale: [1.0, 1.0],
        black_level: BlackLevelSpec::default(),
        white_level: alloc::vec![default_wl; usize::from(spp)],
        linearization_table: None,
        color_profile,
        opcode_list_1: Vec::new(),
        opcode_list_2: Vec::new(),
        opcode_list_3: Vec::new(),
        xmp: extract_xmp_checked(data, limits)?,
        is_tiled,
        tile_width,
        tile_height,
        strip_or_tile_count,
    };

    Ok((meta, raw_idx))
}

fn read_cfa(ifd: &Ifd, data: &[u8], bo: ByteOrder) -> Option<CfaPattern> {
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
