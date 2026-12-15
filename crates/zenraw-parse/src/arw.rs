//! Sony ARW (ARW 1.0, ARW 2.x, ARW 4.0) container and bitstream decoder.
//!
//! Supports:
//! - **Sony ARW 1.0** (DSLR-A100): Minolta `\0MRI`/`\0PRD`/`\0WBG` metadata via
//!   `DNGPrivateData` (`0xC634`), column-major right-to-left even/odd scan with
//!   leading-zero canonical delta decoding.
//! - **Sony ARW 2.x Uncompressed** (`Compression = 1`, `SonyRawFileType = 0`):
//!   16-bit LE container words or packed MSB-first samples (e.g. ILCE-7M2, ILCE-7SM3).
//! - **Sony ARW 2.x Lossy Compressed** (`Compression = 32767`, `SonyRawFileType = 2/3`):
//!   interleaved 16-byte (128-bit) 16-pixel same-color block-delta decoding plus
//!   exact 4-knee piecewise-linear `SonyToneCurve` (`0x7010`) expansion (12-bit & 14-bit).
//! - **Sony ARW 4.0 Lossless Compressed** (`Compression = 7`, `SonyRawFileType = 4`,
//!   tiled ITU-T T.81 LJPEG-92):
//!   - 14-bit Bayer Large (`Photometric = 32803` CFA, `256×256×4` or `256×512×2` LJPEG tiles — e.g. ILCE-9M3).
//!   - 15-bit 3-channel YCbCr 4:2:0 Medium/Small (`Photometric = 6` YCbCr, `512×512` `2×2,1×1,1×1`
//!     LJPEG tiles converted via TIFF `YCbCrCoefficients` `0x0211` — e.g. ILCE-1M2).
//! - Decrypted `SR2SubIFD` metadata (`BlackLevel` `0x7310`, `WB_RGGBLevels` `0x7313`,
//!   `WhiteLevel` `0x787F`, embedded camera-to-sRGB `ColorMatrix` `0x7800`).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;

use crate::dng::{
    BlackLevelSpec, CfaPattern, DngColorProfile, RawData, RawImage, RawMetadata, SensorLayout,
};
use crate::error::{AllocPref, LimitKind, ParseError, Result, alloc_zeroed};
use crate::limits::DecodeLimits;
use crate::ljpeg::decode_ljpeg;
use crate::makernote::{SonyMetadata, parse_sony_metadata_result, srgb_matrix_to_xyz_d50};
use crate::tags;
use crate::tiff::{ByteOrder, Ifd, TiffFile};
use crate::unpack::unpack_u16_row;
use crate::xmp::extract_xmp_checked;
use crate::{FileFormat, classify, unsupported_format};

/// Probe Sony ARW metadata without decoding sensor pixels.
pub fn probe_arw(data: &[u8], limits: &DecodeLimits) -> Result<RawMetadata> {
    if let format @ (FileFormat::Srf | FileFormat::Sr2) = classify(data) {
        return Err(unsupported_format(format));
    }
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 10 * 1024)?;
    let (meta, _, _) = build_arw_metadata(data, &tiff, limits)?;
    Ok(meta)
}

/// Decode a Sony ARW (1.0 / 2.x / 4.0) file into raw 16-bit sensor samples.
pub fn decode_arw(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    if let format @ (FileFormat::Srf | FileFormat::Sr2) = classify(data) {
        return Err(unsupported_format(format));
    }
    let tiff = TiffFile::parse(data, limits)?;
    let limits = &tiff.decode_limits(data, limits, 10 * 1024)?;
    let (meta, variant, _) = build_arw_metadata(data, &tiff, limits)?;
    let limits = &limits.after_reserving(meta.xmp_bytes())?;

    let bo = tiff.byte_order();
    let w = meta.width as usize;
    let h = meta.height as usize;
    let spp = usize::from(meta.samples_per_pixel);

    limits.check_image_allocation(
        meta.width,
        meta.height,
        u32::from(meta.samples_per_pixel),
        2,
    )?;

    let samples = match variant {
        ArwVariant::Arw1 { stream_offset } => {
            if stream_offset >= data.len() {
                return Err(at!(ParseError::UnexpectedEof(format!(
                    "Sony ARW 1.0 stream offset {stream_offset} exceeds file length {}",
                    data.len()
                ))));
            }
            decode_arw1(&data[stream_offset..], w, h, limits.alloc_pref(), pulse)?
        }
        ArwVariant::SubIfd { ifd_idx } => {
            let raw_ifd = &tiff.ifds()[ifd_idx];
            match meta.compression {
                tags::COMPRESSION_UNCOMPRESSED => decode_arw_uncompressed(
                    data,
                    raw_ifd,
                    bo,
                    w,
                    h,
                    meta.bits_per_sample,
                    limits.alloc_pref(),
                    pulse,
                )?,
                tags::COMPRESSION_SONY_ARW2 => {
                    let strip_offsets = raw_ifd.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536);
                    let strip_counts = raw_ifd.u64_vec(data, bo, tags::STRIP_BYTE_COUNTS, 65_536);
                    let off = usize::try_from(*strip_offsets.first().ok_or_else(|| {
                        at!(ParseError::Malformed(
                            "Sony ARW2 missing StripOffsets".into()
                        ))
                    })?)
                    .map_err(|_| at!(ParseError::Malformed("ARW2 strip offset overflow".into())))?;
                    let count = strip_counts
                        .first()
                        .and_then(|&c| usize::try_from(c).ok())
                        .unwrap_or_else(|| data.len().saturating_sub(off));
                    let end = off.checked_add(count).ok_or_else(|| {
                        at!(ParseError::Malformed("ARW2 strip end overflow".into()))
                    })?;
                    if end > data.len() {
                        return Err(at!(ParseError::UnexpectedEof(format!(
                            "Sony ARW2 strip [{off}..{end}] exceeds file length {}",
                            data.len()
                        ))));
                    }
                    let tone = read_sony_tone_curve(raw_ifd, data, bo);
                    decode_arw2(&data[off..end], w, h, tone, limits.alloc_pref(), pulse)?
                }
                tags::COMPRESSION_JPEG => decode_arw4_ljpeg(
                    data,
                    raw_ifd,
                    bo,
                    w,
                    h,
                    spp,
                    meta.photometric,
                    limits,
                    pulse,
                )?,
                other => {
                    return Err(at!(ParseError::UnsupportedFeature(format!(
                        "unsupported Sony ARW compression {other}"
                    ))));
                }
            }
        }
    };

    Ok(RawImage {
        metadata: meta,
        data: RawData::U16(samples),
    })
}

enum ArwVariant {
    Arw1 { stream_offset: usize },
    SubIfd { ifd_idx: usize },
}

fn find_arw_raw_ifd(data: &[u8], tiff: &TiffFile) -> Option<usize> {
    let bo = tiff.byte_order();
    let mut best: Option<(usize, u64)> = None;
    for (idx, ifd) in tiff.ifds().iter().enumerate() {
        let subt = ifd.u32_val(data, bo, tags::NEW_SUBFILE_TYPE).unwrap_or(1);
        let photo = ifd.u16_val(data, bo, tags::PHOTOMETRIC_INTERPRETATION);
        let comp = ifd.u16_val(data, bo, tags::COMPRESSION);
        let has_sony_raw_type = ifd.entry(tags::SONY_RAW_FILE_TYPE).is_some();
        let is_raw = photo == Some(tags::PHOTOMETRIC_CFA)
            || comp == Some(tags::COMPRESSION_SONY_ARW2)
            || (has_sony_raw_type && subt == 0);
        if !is_raw {
            continue;
        }
        let w = ifd.u64_val(data, bo, tags::IMAGE_WIDTH).unwrap_or(0);
        let h = ifd.u64_val(data, bo, tags::IMAGE_LENGTH).unwrap_or(0);
        let area = w.saturating_mul(h);
        if area == 0 {
            continue;
        }
        let score = if subt == 0 {
            area.saturating_add(1 << 40)
        } else {
            area
        };
        if best.is_none_or(|(_, b)| score > b) {
            best = Some((idx, score));
        }
    }
    best.map(|(i, _)| i)
}

fn build_arw_metadata(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Result<(RawMetadata, ArwVariant, Option<SonyMetadata>)> {
    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();
    let sony = parse_sony_metadata_result(data, tiff, limits).transpose()?;

    let make = ifd0
        .ascii_val(data, bo, tags::MAKE)
        .map(|s| String::from(s.trim()))
        .unwrap_or_else(|| String::from("SONY"));
    let model = ifd0
        .ascii_val(data, bo, tags::MODEL)
        .map(|s| String::from(s.trim()))
        .unwrap_or_default();
    let orientation = ifd0.u16_val(data, bo, tags::ORIENTATION).unwrap_or(1);

    // Variant 1: ARW 1.0 (DSLR-A100) — detected via Minolta MRW block in DNGPrivateData (0xC634)
    if let Some(mrw) = sony.as_ref().and_then(|s| s.mrw.as_ref()) {
        let stream_offset =
            usize::try_from(ifd0.u64_val(data, bo, tags::SUB_IFDS).ok_or_else(|| {
                at!(ParseError::Malformed(
                    "Sony ARW 1.0 missing SubIFDs raw offset".into()
                ))
            })?)
            .map_err(|_| {
                at!(ParseError::Malformed(
                    "ARW 1.0 stream offset overflow".into()
                ))
            })?;

        // Sony DSLR-A100 ARW 1.0 encodes `ccd_width + 1` columns (3881×2608; row 2607 padding)
        // with GRBG Bayer alignment at (0, 0) and active image area `image_width × image_height`.
        let width = mrw.ccd_width.saturating_add(1);
        let height = mrw.ccd_height;
        let bps = if mrw.pixel_size > 0 {
            mrw.pixel_size
        } else {
            12
        };
        limits.check_image_allocation(width, height, 1, 2)?;

        let as_shot_neutral = mrw.wb_rggb.map(|wb| {
            let g = 0.5 * (wb[1] + wb[2]);
            [
                (g / wb[0]).clamp(1e-4, 10.0),
                1.0,
                (g / wb[3]).clamp(1e-4, 10.0),
            ]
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

        let crop_w = mrw.image_width.min(width);
        let crop_h = mrw.image_height.min(height.saturating_sub(1));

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
            compression: tags::COMPRESSION_SONY_ARW2,
            predictor: tags::PREDICTOR_NONE,
            planar_configuration: 1,
            photometric: tags::PHOTOMETRIC_CFA,
            orientation,
            sensor_layout: SensorLayout::Bayer,
            cfa: CfaPattern::new(2, 2, alloc::vec![1, 0, 2, 1]).ok(), // GRBG
            active_area: [0, 0, height.saturating_sub(1), width],
            masked_areas: Vec::new(),
            default_crop_origin: [0.0, 0.0],
            default_crop_size: [f64::from(crop_w), f64::from(crop_h)],
            default_scale: [1.0, 1.0],
            black_level: BlackLevelSpec::default(),
            white_level: alloc::vec![f64::from((1u32 << bps.clamp(8, 16)) - 1)],
            linearization_table: None,
            color_profile,
            opcode_list_1: Vec::new(),
            opcode_list_2: Vec::new(),
            opcode_list_3: Vec::new(),
            xmp: extract_xmp_checked(data, limits)?,
            is_tiled: false,
            tile_width: width,
            tile_height: height,
            strip_or_tile_count: 1,
        };
        return Ok((meta, ArwVariant::Arw1 { stream_offset }, sony));
    }

    // Variant 2: ARW 2.x / 4.0 SubIFD
    let raw_idx = find_arw_raw_ifd(data, tiff)
        .ok_or_else(|| at!(ParseError::Malformed("Sony ARW missing raw SubIFD".into())))?;
    let raw_ifd = &tiff.ifds()[raw_idx];

    let width = raw_ifd
        .u32_val(data, bo, tags::IMAGE_WIDTH)
        .ok_or_else(|| at!(ParseError::Malformed("ARW missing ImageWidth".into())))?;
    let height = raw_ifd
        .u32_val(data, bo, tags::IMAGE_LENGTH)
        .ok_or_else(|| at!(ParseError::Malformed("ARW missing ImageLength".into())))?;
    let bps = raw_ifd
        .u16_val(data, bo, tags::BITS_PER_SAMPLE)
        .unwrap_or(14);
    let compression = raw_ifd
        .u16_val(data, bo, tags::COMPRESSION)
        .unwrap_or(tags::COMPRESSION_UNCOMPRESSED);
    let photometric = raw_ifd
        .u16_val(data, bo, tags::PHOTOMETRIC_INTERPRETATION)
        .unwrap_or(tags::PHOTOMETRIC_CFA);
    let spp = raw_ifd
        .u16_val(data, bo, tags::SAMPLES_PER_PIXEL)
        .unwrap_or(1);

    limits.check_image_allocation(width, height, u32::from(spp), 2)?;

    let is_linear_rgb = photometric == tags::PHOTOMETRIC_YCBCR && spp == 3;
    let sensor_layout = if is_linear_rgb {
        SensorLayout::LinearRaw
    } else {
        SensorLayout::Bayer
    };
    let cfa = if is_linear_rgb {
        None
    } else {
        read_ifd_cfa(raw_ifd, data, bo).or_else(|| Some(CfaPattern::rggb()))
    };

    // Crop: prefer DNG DefaultCropOrigin/Size (present on ARW 4.0) or SonyRawImageSize (0x7038)
    let raw_img_size = raw_ifd.u64_vec(data, bo, tags::SONY_RAW_IMAGE_SIZE, 2);
    let crop_orig_f = raw_ifd.f64_vec(data, bo, tags::DEFAULT_CROP_ORIGIN, 2);
    let crop_size_f = raw_ifd.f64_vec(data, bo, tags::DEFAULT_CROP_SIZE, 2);
    let (default_crop_origin, default_crop_size) = if crop_size_f.len() == 2
        && crop_size_f[0] > 0.0
        && crop_size_f[1] > 0.0
        && crop_size_f[0] <= f64::from(width)
        && crop_size_f[1] <= f64::from(height)
    {
        let ox = crop_orig_f.first().copied().unwrap_or(0.0).max(0.0);
        let oy = crop_orig_f.get(1).copied().unwrap_or(0.0).max(0.0);
        (
            [ox, oy],
            [
                crop_size_f[0].min(f64::from(width) - ox),
                crop_size_f[1].min(f64::from(height) - oy),
            ],
        )
    } else if raw_img_size.len() == 2
        && raw_img_size[0] > 0
        && raw_img_size[1] > 0
        && raw_img_size[0] <= u64::from(width)
        && raw_img_size[1] <= u64::from(height)
    {
        ([0.0, 0.0], [raw_img_size[0] as f64, raw_img_size[1] as f64])
    } else {
        ([0.0, 0.0], [f64::from(width), f64::from(height)])
    };

    // Extract BlackLevel, WB, WhiteLevel, ColorMatrix from SubIFD & decrypted SR2SubIFD
    let sr2 = sony.as_ref().and_then(|s| s.sr2.as_ref());

    // Black level: SubIFD 0x7310 or SR2 0x7310 (note: ARW 4.0 15-bit YCbCr stores 14-bit black level
    // 512 which scales << 1 -> 1024 in 15-bit YCbCr space!)
    let sub_bl = raw_ifd.u64_vec(data, bo, tags::SONY_BLACK_LEVEL, 4);
    let raw_bl = if sub_bl.len() >= 4 {
        Some([
            sub_bl[0] as f64,
            sub_bl[1] as f64,
            sub_bl[2] as f64,
            sub_bl[3] as f64,
        ])
    } else {
        sr2.and_then(|s| s.black_level)
    };
    let black_level = match raw_bl {
        Some(bl) => {
            if is_linear_rgb {
                let scale = if bps == 15 { 2.0 } else { 1.0 };
                let avg = 0.25 * (bl[0] + bl[1] + bl[2] + bl[3]) * scale;
                BlackLevelSpec {
                    repeat_dim: [1, 1],
                    levels: alloc::vec![avg, avg, avg],
                    delta_h: Vec::new(),
                    delta_v: Vec::new(),
                }
            } else {
                BlackLevelSpec {
                    repeat_dim: [2, 2],
                    levels: alloc::vec![bl[0], bl[1], bl[2], bl[3]],
                    delta_h: Vec::new(),
                    delta_v: Vec::new(),
                }
            }
        }
        None => BlackLevelSpec::default(),
    };

    // White level: SR2 0x787F (15360 in 14-bit; ARW2 curve always expands into 14-bit space,
    // even when SubIFD BitsPerSample == 12! ARW4 15-bit YCbCr scales by 2 -> 30720).
    let default_wl = if compression == tags::COMPRESSION_SONY_ARW2 {
        16383.0
    } else {
        f64::from((1u32 << bps.clamp(8, 16)) - 1)
    };
    let wl = match sr2.and_then(|s| s.white_level) {
        Some(w14) if is_linear_rgb && bps == 15 => w14 * 2.0,
        Some(w14) => w14,
        None => default_wl,
    };

    // White balance: SubIFD 0x7313 or SR2 0x7313 (`[R, G1, G2, B]` gains, G = 1024)
    let sub_wb = raw_ifd.f64_vec(data, bo, tags::SONY_WB_RGGB_LEVELS, 4);
    let wb_rggb = if sub_wb.len() >= 4
        && sub_wb[0] > 0.0
        && sub_wb[1] > 0.0
        && sub_wb[2] > 0.0
        && sub_wb[3] > 0.0
    {
        Some([sub_wb[0], sub_wb[1], sub_wb[2], sub_wb[3]])
    } else {
        sr2.and_then(|s| s.wb_rggb)
    };
    // Note: Sony 3-channel YCbCr Lossless M/S (ILCE-1M2) is ALREADY white-balanced in camera!
    // (Observe SubIFD `0x7039 = [2328/2335, 1, 1613/1607]` and 4channels neutral gray R≈G≈B).
    let as_shot_neutral = if is_linear_rgb {
        Some([1.0, 1.0, 1.0])
    } else {
        wb_rggb.map(|wb| {
            let g = 0.5 * (wb[1] + wb[2]);
            [
                (g / wb[0]).clamp(1e-4, 10.0),
                1.0,
                (g / wb[3]).clamp(1e-4, 10.0),
            ]
        })
    };

    // Embedded Sony SR2 0x7800 camera-to-sRGB matrix -> DNG ForwardMatrix1 (XYZ D50)
    let forward_matrix_1 = sr2
        .and_then(|s| s.color_matrix_srgb)
        .map(|m_sony| srgb_matrix_to_xyz_d50(&m_sony));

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

    let tile_offsets = raw_ifd.u64_vec(data, bo, tags::TILE_OFFSETS, 65_536);
    let is_tiled = !tile_offsets.is_empty();
    let tile_width = raw_ifd.u32_val(data, bo, tags::TILE_WIDTH).unwrap_or(width);
    let tile_height = raw_ifd
        .u32_val(data, bo, tags::TILE_LENGTH)
        .unwrap_or(height);
    let strip_or_tile_count = if is_tiled {
        tile_offsets.len()
    } else {
        raw_ifd.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536).len()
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
        compression,
        predictor: tags::PREDICTOR_NONE,
        planar_configuration: 1,
        photometric,
        orientation,
        sensor_layout,
        cfa,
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
        is_tiled,
        tile_width,
        tile_height,
        strip_or_tile_count,
    };

    Ok((meta, ArwVariant::SubIfd { ifd_idx: raw_idx }, sony))
}

fn read_ifd_cfa(ifd: &Ifd, data: &[u8], bo: ByteOrder) -> Option<CfaPattern> {
    let dim = ifd.u64_vec(data, bo, tags::CFA_REPEAT_PATTERN_DIM, 2);
    let pat = ifd.u64_vec(data, bo, tags::CFA_PATTERN, 64);
    if dim.len() == 2 && !pat.is_empty() && pat.iter().all(|&v| v <= 3) {
        let h = dim[0] as usize;
        let w = dim[1] as usize;
        let colors: Vec<u8> = pat.into_iter().map(|v| v as u8).collect();
        return CfaPattern::new(w, h, colors).ok();
    }
    None
}

fn read_sony_tone_curve(ifd: &Ifd, data: &[u8], bo: ByteOrder) -> [u16; 4] {
    let tc = ifd.u64_vec(data, bo, tags::SONY_TONE_CURVE, 4);
    if tc.len() == 4 && tc[3] > 0 && tc[0] <= tc[1] && tc[1] <= tc[2] && tc[2] <= tc[3] {
        [tc[0] as u16, tc[1] as u16, tc[2] as u16, tc[3] as u16]
    } else {
        // Default Sony ARW2 4-knee curve when 0x7010 is absent or all-zero
        [8000, 10400, 12900, 14100]
    }
}

// ── Sony ARW 1.0 Decoder (DSLR-A100) ──────────────────────

/// MSB-first bitreader for Sony ARW 1.0 compressed bitstreams.
struct Arw1BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> Arw1BitReader<'a> {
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

    /// Decode one signed ARW 1.0 difference using Sony's inverted canonical prefix code:
    /// - `11` -> 1 bit
    /// - `10` -> 2 bits
    /// - `011` -> 0 bits (diff = 0)
    /// - `010` -> 3 bits
    /// - `001` -> 4 bits
    /// - `000...1` (`z` zeros + `1`, `3 <= z <= 14`) -> `z + 2` bits
    /// - `000000000000000` (15 zeros) -> 17 bits
    #[inline(always)]
    fn read_diff(&mut self) -> i32 {
        if self.bits < 33 {
            self.fill();
        }
        let p15 = ((self.buf >> (self.bits - 15)) & 0x7FFF) as u32;
        let top3 = p15 >> 12;
        let (clen, nb): (u32, u32) = match top3 {
            6 | 7 => (2, 1),
            4 | 5 => (2, 2),
            3 => (3, 0),
            2 => (3, 3),
            1 => (3, 4),
            0 => {
                if p15 == 0 {
                    (15, 17)
                } else {
                    let z = p15.leading_zeros() - 17; // leading zeros inside 15-bit window (3..=14)
                    (z + 1, z + 2)
                }
            }
            _ => unreachable!(),
        };
        self.bits -= clen;
        if nb == 0 {
            return 0;
        }
        self.bits -= nb;
        let bits = ((self.buf >> self.bits) & ((1u64 << nb) - 1)) as u32;
        if (bits & (1u32 << (nb - 1))) == 0 {
            (bits as i32) - ((1i32 << nb) - 1)
        } else {
            bits as i32
        }
    }
}

/// Decode Sony ARW 1.0 (DSLR-A100): column-major right-to-left, even rows then odd rows,
/// running accumulator across the entire sensor without per-column resets.
pub(crate) fn decode_arw1(
    stream: &[u8],
    width: usize,
    height: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    if width == 0 || height < 2 {
        return Err(at!(ParseError::LimitExceeded(
            LimitKind::Dimension,
            format!("invalid Sony ARW 1.0 dimensions {width}x{height}"),
        )));
    }
    let total = width
        .checked_mul(height)
        .ok_or_else(|| at!(ParseError::Malformed("ARW 1.0 output overflow".into())))?;
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total)?;
    let mut br = Arw1BitReader::new(stream);
    let mut sum: i32 = 0;
    // Active rows written: on DSLR-A100 height=2608 (even), row 2607 (height-1) is read
    // to keep the running accumulator synchronized, while active height is height-1.
    let write_h = if height.is_multiple_of(2) {
        height - 1
    } else {
        height
    };

    for col in (0..width).rev() {
        if (col & 63) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        for parity in 0..2usize {
            let mut row = parity;
            while row < height {
                sum = sum.wrapping_add(br.read_diff());
                if row < write_h {
                    out[row * width + col] = (sum & 0x0FFF) as u16;
                }
                row += 2;
            }
        }
    }

    Ok(out)
}

// ── Sony ARW 2.x Uncompressed & Lossy 16-Pixel Block Decoder

#[allow(clippy::too_many_arguments)]
fn decode_arw_uncompressed(
    data: &[u8],
    raw_ifd: &Ifd,
    bo: ByteOrder,
    w: usize,
    h: usize,
    bps: u16,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let strip_offsets = raw_ifd.u64_vec(data, bo, tags::STRIP_OFFSETS, 65_536);
    let strip_counts = raw_ifd.u64_vec(data, bo, tags::STRIP_BYTE_COUNTS, 65_536);
    if strip_offsets.is_empty() {
        return Err(at!(ParseError::Malformed(
            "Sony ARW uncompressed missing StripOffsets".into()
        )));
    }
    let total = w
        .checked_mul(h)
        .ok_or_else(|| at!(ParseError::Malformed("ARW output overflow".into())))?;
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total)?;
    let rps = raw_ifd
        .u32_val(data, bo, tags::ROWS_PER_STRIP)
        .unwrap_or(h as u32)
        .max(1) as usize;

    let first_rows = rps.min(h);
    let u16_strip = first_rows * w * 2;
    let effective_bps = match strip_counts.first().copied() {
        Some(c) if (c as usize) >= u16_strip => 16,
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
            .map_err(|_| at!(ParseError::Malformed("ARW strip offset overflow".into())))?;
        let rows_here = rps.min(h.saturating_sub(y));
        let expected = rows_here * row_bytes;
        let end = off
            .checked_add(expected)
            .ok_or_else(|| at!(ParseError::Malformed("ARW strip end overflow".into())))?;
        if end > data.len() {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "ARW uncompressed strip {si} [{off}..{end}] exceeds file length {}",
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

/// Build the 4097-entry Sony ARW 2.x piecewise-linear companding LUT from tag `0x7010` (`[c0, c1, c2, c3]`).
///
/// Breakpoints in 12-bit index space (`val11 << 1`) are `[0, c0>>2, c1>>2, c2>>2, c3>>2, 4096]`,
/// with step sizes `1, 2, 4, 8, 16` across the five segments.
pub(crate) fn build_arw2_tone_curve(c4: [u16; 4]) -> Vec<u16> {
    let lims: [usize; 6] = [
        0,
        usize::from(c4[0] >> 2).min(4096),
        usize::from(c4[1] >> 2).min(4096),
        usize::from(c4[2] >> 2).min(4096),
        usize::from(c4[3] >> 2).min(4096),
        4096,
    ];
    let mut curve = alloc::vec![0u16; 4097];
    let mut y: u32 = 0;
    for seg in 0..5usize {
        let lo = lims[seg];
        let hi = lims[seg + 1].max(lo);
        let step = 1u32 << seg;
        for slot in &mut curve[lo..hi] {
            *slot = y.min(65535) as u16;
            y = y.saturating_add(step);
        }
    }
    curve[4096] = y.min(65535) as u16;
    curve
}

/// Decode Sony ARW 2.x lossy compressed Bayer rows (`Compression = 32767`).
///
/// Each row of `width` pixels consists of `width` bytes = `width / 32` groups of
/// two interleaved 16-byte (128-bit) blocks (even columns then odd columns).
pub(crate) fn decode_arw2(
    stream: &[u8],
    width: usize,
    height: usize,
    tone_curve_knots: [u16; 4],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    if width == 0 || height == 0 || !width.is_multiple_of(32) {
        return Err(at!(ParseError::Malformed(format!(
            "Sony ARW2 dimensions {width}x{height} require width divisible by 32"
        ))));
    }
    let total = width
        .checked_mul(height)
        .ok_or_else(|| at!(ParseError::Malformed("ARW2 output overflow".into())))?;
    if stream.len() < total {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "Sony ARW2 stream needs {total} bytes, got {}",
            stream.len()
        ))));
    }

    let curve = build_arw2_tone_curve(tone_curve_knots);
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, total)?;

    for row in 0..height {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
        }
        let src_row = &stream[row * width..(row + 1) * width];
        let dst_row = &mut out[row * width..(row + 1) * width];

        let mut col = 0usize;
        while col < width {
            for blk in 0..2usize {
                let off = col + blk * 16;
                let word = u128::from_le_bytes(src_row[off..off + 16].try_into().unwrap());
                let max11 = (word & 0x7FF) as u32;
                let min11 = ((word >> 11) & 0x7FF) as u32;
                let imax = ((word >> 22) & 0xF) as usize;
                let imin = ((word >> 26) & 0xF) as usize;

                let diff = max11.saturating_sub(min11);
                let mut shift = 0u32;
                while shift < 4 && (diff >> shift) > 127 {
                    shift += 1;
                }

                let mut bitpos = 30u32;
                for k in 0..16usize {
                    let val11 = if k == imax {
                        max11
                    } else if k == imin {
                        min11
                    } else {
                        let d7 = ((word >> bitpos) & 0x7F) as u32;
                        bitpos += 7;
                        min11.saturating_add(d7 << shift)
                    };
                    let idx = ((val11 << 1) as usize).min(4096);
                    dst_row[col + 2 * k + blk] = curve[idx];
                }
            }
            col += 32;
        }
    }

    Ok(out)
}

// ── Sony ARW 4.0 Lossless Tiled LJPEG-92 Decoder ──────────

#[allow(clippy::too_many_arguments)]
fn decode_arw4_ljpeg(
    data: &[u8],
    raw_ifd: &Ifd,
    bo: ByteOrder,
    w: usize,
    h: usize,
    spp: usize,
    photometric: u16,
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let tile_offsets = raw_ifd.u64_vec(data, bo, tags::TILE_OFFSETS, 65_536);
    let tile_counts = raw_ifd.u64_vec(data, bo, tags::TILE_BYTE_COUNTS, 65_536);
    if tile_offsets.is_empty() || tile_offsets.len() != tile_counts.len() {
        return Err(at!(ParseError::Malformed(
            "Sony ARW 4.0 missing valid TileOffsets/TileByteCounts".into()
        )));
    }
    let tw = raw_ifd.u32_val(data, bo, tags::TILE_WIDTH).unwrap_or(512) as usize;
    let th = raw_ifd.u32_val(data, bo, tags::TILE_LENGTH).unwrap_or(512) as usize;
    if tw == 0 || th == 0 {
        return Err(at!(ParseError::Malformed(
            "Sony ARW 4.0 zero tile dimensions".into()
        )));
    }

    let tiles_x = w.div_ceil(tw);
    let tiles_y = h.div_ceil(th);
    if tile_offsets.len() < tiles_x.saturating_mul(tiles_y) {
        return Err(at!(ParseError::Malformed(format!(
            "Sony ARW 4.0 has {} tiles, expected {}",
            tile_offsets.len(),
            tiles_x * tiles_y
        ))));
    }

    let total_samples = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(spp))
        .ok_or_else(|| at!(ParseError::Malformed("ARW 4.0 output overflow".into())))?;
    let tile_scratch = (tw as u64)
        .saturating_mul(th as u64)
        .saturating_mul(16)
        .saturating_add(crate::ljpeg::HEADER_HEAP_BYTES);
    limits.check_working_memory(
        (total_samples as u64)
            .saturating_mul(2)
            .saturating_add(tile_scratch),
    )?;
    let mut out: Vec<u16> = alloc_zeroed(limits.alloc_pref(), true, total_samples)?;

    let is_ycbcr = photometric == tags::PHOTOMETRIC_YCBCR && spp == 3;
    // Chroma zero bias from ReferenceBlackWhite[1] (16383 for 15-bit Sony ARW 4.0 YCbCr).
    // Standard ITU-T T.871 / JFIF BT.601 YCbCr -> RGB coefficients in f32 (exact match to
    // Sony ARW 4.0 YCbCr 0x0211 = [0.299, 0.587, 0.114] when Tag 0x0211 is BT.601).
    let ycc = raw_ifd.f64_vec(data, bo, tags::YCBCR_COEFFICIENTS, 3);
    let is_bt601 = ycc.len() != 3
        || ((ycc[0] - 0.299).abs() < 1e-3
            && (ycc[1] - 0.587).abs() < 1e-3
            && (ycc[2] - 0.114).abs() < 1e-3);
    let (c_r_cr, c_g_cb, c_g_cr, c_b_cb): (f32, f32, f32, f32) = if is_bt601 {
        (1.402_f32, 0.34414_f32, 0.71414_f32, 1.772_f32)
    } else {
        let (lr, lg, lb) = (ycc[0], ycc[1], ycc[2]);
        (
            (2.0 - 2.0 * lr) as f32,
            (2.0 * lb * (1.0 - lb) / lg) as f32,
            (2.0 * lr * (1.0 - lr) / lg) as f32,
            (2.0 - 2.0 * lb) as f32,
        )
    };

    let ref_bw = raw_ifd.f64_vec(data, bo, tags::REFERENCE_BLACK_WHITE, 6);
    let chroma_bias: f32 = if ref_bw.len() >= 2 && ref_bw[1] > 0.0 {
        ref_bw[1] as f32
    } else {
        16383.0
    };

    let tile_max_samples = tw
        .checked_mul(th)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| at!(ParseError::Malformed("ARW 4.0 tile limit overflow".into())))?;

    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
            let tidx = ty * tiles_x + tx;
            let off = usize::try_from(tile_offsets[tidx])
                .map_err(|_| at!(ParseError::Malformed("ARW4 tile offset overflow".into())))?;
            let cnt = usize::try_from(tile_counts[tidx])
                .map_err(|_| at!(ParseError::Malformed("ARW4 tile count overflow".into())))?;
            let end = off
                .checked_add(cnt)
                .ok_or_else(|| at!(ParseError::Malformed("ARW4 tile end overflow".into())))?;
            if end > data.len() {
                return Err(at!(ParseError::UnexpectedEof(format!(
                    "Sony ARW 4.0 tile {tidx} [{off}..{end}] exceeds file length {}",
                    data.len()
                ))));
            }

            let lj = decode_ljpeg(
                &data[off..end],
                Some(th),
                tile_max_samples,
                limits.alloc_pref(),
                pulse,
            )?;

            let x0 = tx * tw;
            let y0 = ty * th;
            let copy_w = tw.min(w.saturating_sub(x0));
            let copy_h = th.min(h.saturating_sub(y0));

            if is_ycbcr {
                // 4:2:0 YCbCr tile: MCU = [Y00, Y01, Y10, Y11, Cb, Cr] (6 samples per 2×2 pixel block)
                let mcu_cols = tw.div_ceil(2);
                let mcu_rows = th.div_ceil(2);
                let expected = mcu_cols * mcu_rows * 6;
                if lj.samples.len() < expected {
                    return Err(at!(ParseError::Malformed(format!(
                        "ARW 4.0 YCbCr tile {tidx} decoded {} samples, expected {expected}",
                        lj.samples.len()
                    ))));
                }
                for my in 0..mcu_rows {
                    let py = my * 2;
                    if py >= copy_h {
                        break;
                    }
                    for mx in 0..mcu_cols {
                        let px = mx * 2;
                        if px >= copy_w {
                            break;
                        }
                        let base = (my * mcu_cols + mx) * 6;
                        let ys = [
                            f32::from(lj.samples[base]),
                            f32::from(lj.samples[base + 1]),
                            f32::from(lj.samples[base + 2]),
                            f32::from(lj.samples[base + 3]),
                        ];
                        let cb = f32::from(lj.samples[base + 4]) - chroma_bias;
                        let cr = f32::from(lj.samples[base + 5]) - chroma_bias;
                        let dr = c_r_cr * cr;
                        let dg_cb = c_g_cb * cb;
                        let dg_cr = c_g_cr * cr;
                        let db = c_b_cb * cb;

                        for vy in 0..2usize {
                            if py + vy >= copy_h {
                                continue;
                            }
                            let dst_row_off = (y0 + py + vy) * w * 3;
                            for hx in 0..2usize {
                                if px + hx >= copy_w {
                                    continue;
                                }
                                let yv = ys[vy * 2 + hx];
                                let r = (yv + dr).clamp(0.0, 65535.0) as u16;
                                let g = ((yv - dg_cb) - dg_cr).clamp(0.0, 65535.0) as u16;
                                let b = (yv + db).clamp(0.0, 65535.0) as u16;
                                let o = dst_row_off + (x0 + px + hx) * 3;
                                out[o] = r;
                                out[o + 1] = g;
                                out[o + 2] = b;
                            }
                        }
                    }
                }
            } else if lj.components == 4 && lj.width * 2 == tw && lj.height * 2 == th {
                // Sony ARW 4.0 4-component Bayer quad tile (e.g. ILCE-9M3: 256×256×4 -> 512×512 CFA)
                for qy in 0..lj.height {
                    let py = qy * 2;
                    if py >= copy_h {
                        break;
                    }
                    let row_top = (y0 + py) * w + x0;
                    let has_bot = py + 1 < copy_h;
                    let row_bot = if has_bot { (y0 + py + 1) * w + x0 } else { 0 };
                    let src_row = qy * lj.row_samples;
                    for qx in 0..lj.width {
                        let px = qx * 2;
                        if px >= copy_w {
                            break;
                        }
                        let s = src_row + qx * 4;
                        out[row_top + px] = lj.samples[s];
                        if px + 1 < copy_w {
                            out[row_top + px + 1] = lj.samples[s + 1];
                        }
                        if has_bot {
                            out[row_bot + px] = lj.samples[s + 2];
                            if px + 1 < copy_w {
                                out[row_bot + px + 1] = lj.samples[s + 3];
                            }
                        }
                    }
                }
            } else if lj.row_samples >= tw && lj.height >= th {
                // Standard 1- or 2-component Bayer tile (row_samples == tw)
                for r in 0..copy_h {
                    let src = &lj.samples[r * lj.row_samples..r * lj.row_samples + copy_w];
                    let dst = &mut out[(y0 + r) * w + x0..(y0 + r) * w + x0 + copy_w];
                    dst.copy_from_slice(src);
                }
            } else {
                return Err(at!(ParseError::UnsupportedFeature(format!(
                    "unsupported Sony ARW 4.0 LJPEG tile geometry {}x{}x{} for {}x{} tile",
                    lj.width, lj.height, lj.components, tw, th
                ))));
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arw2_tone_curve_matches_known_sony_breakpoints() {
        let curve = build_arw2_tone_curve([8000, 10400, 12900, 14100]);
        assert_eq!(curve[0], 0);
        assert_eq!(curve[1000 << 1], 2000);
        assert_eq!(curve[1001 << 1], 2004);
        assert_eq!(curve[1300 << 1], 3200);
        assert_eq!(curve[1301 << 1], 3208);
        assert_eq!(curve[1612 << 1], 5696);
        assert_eq!(curve[1613 << 1], 5708); // spans 3225 boundary (+4 + +8)
        assert_eq!(curve[1614 << 1], 5724);
        assert_eq!(curve[1762 << 1], 8092);
        assert_eq!(curve[1763 << 1], 8116); // spans 3525 boundary (+8 + +16)
        assert_eq!(curve[2021 << 1], 16372);
        assert_eq!(curve[2025 << 1], 16500);
    }

    #[test]
    fn arw2_block_decode_roundtrip() {
        // Construct a single 32-pixel row (2 interleaved 16-byte blocks)
        let knots = [8000, 10400, 12900, 14100];
        let curve = build_arw2_tone_curve(knots);

        let even11: [u32; 16] = [
            280, 290, 300, 310, 320, 330, 340, 350, 345, 335, 325, 315, 305, 295, 285, 282,
        ];
        let odd11: [u32; 16] = [
            1000, 1020, 1040, 1060, 1080, 1100, 1120, 1140, 1160, 1180, 1200, 1190, 1170, 1150,
            1130, 1110,
        ];

        let pack_block = |vals: &[u32; 16]| -> [u8; 16] {
            let (imax, &max11) = vals.iter().enumerate().max_by_key(|&(_, v)| v).unwrap();
            let (imin, &min11) = vals.iter().enumerate().min_by_key(|&(_, v)| v).unwrap();
            let mut shift = 0u32;
            while ((max11 - min11) >> shift) > 127 {
                shift += 1;
            }
            let mut word: u128 = u128::from(max11)
                | (u128::from(min11) << 11)
                | ((imax as u128) << 22)
                | ((imin as u128) << 26);
            let mut bp = 30u32;
            for (k, &v) in vals.iter().enumerate() {
                if k == imax || k == imin {
                    continue;
                }
                let d7 = ((v - min11) >> shift) & 0x7F;
                word |= u128::from(d7) << bp;
                bp += 7;
            }
            word.to_le_bytes()
        };

        let mut stream = Vec::with_capacity(32);
        stream.extend_from_slice(&pack_block(&even11));
        stream.extend_from_slice(&pack_block(&odd11));

        let decoded = decode_arw2(
            &stream,
            32,
            1,
            knots,
            AllocPref::default(),
            &how_far::NoPulse,
        )
        .expect("decode ARW2");
        for k in 0..16 {
            assert_eq!(decoded[2 * k], curve[(even11[k] << 1) as usize]);
            assert_eq!(decoded[2 * k + 1], curve[(odd11[k] << 1) as usize]);
        }
    }

    #[test]
    fn arw1_leading_zero_huffman_roundtrip() {
        // Encode a 4x4 image with Sony ARW 1.0 column-major inverted prefix coding
        let w = 4usize;
        let h = 4usize;
        // write_h = 3 (row 3 is padding in even-height ARW1)
        let mut expected = [0u16; 16];
        for r in 0..3 {
            for c in 0..w {
                expected[r * w + c] = ((r * 137 + c * 91 + 200) & 0xFFF) as u16;
            }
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

        let mut acc = 0i32;
        for col in (0..w).rev() {
            for parity in 0..2 {
                let mut row = parity;
                while row < h {
                    let target = i32::from(expected[row * w + col]);
                    let diff = target - acc;
                    acc = target;
                    let nb = if diff == 0 {
                        0u32
                    } else {
                        32 - diff.unsigned_abs().leading_zeros()
                    };
                    let (cw, cl): (u32, u32) = match nb {
                        0 => (0b011, 3),
                        1 => (0b11, 2),
                        2 => (0b10, 2),
                        3 => (0b010, 3),
                        4 => (0b001, 3),
                        5..=16 => (1, nb - 1),
                        _ => (0, 15),
                    };
                    push(cw, cl, &mut stream);
                    if nb > 0 {
                        let extra = if diff > 0 {
                            diff as u32
                        } else {
                            ((diff + ((1i32 << nb) - 1)) as u32) & ((1u32 << nb) - 1)
                        };
                        push(extra, nb, &mut stream);
                    }
                    row += 2;
                }
            }
        }
        drop(push);
        if bcnt > 0 {
            stream.push(((bbuf << (8 - bcnt)) & 0xFF) as u8);
        }

        let decoded = decode_arw1(&stream, w, h, AllocPref::default(), &how_far::NoPulse)
            .expect("decode ARW1");
        assert_eq!(decoded.as_slice(), &expected[..]);
    }
}
