//! Adobe DNG 1.0–1.7.1 container, metadata, and tile/strip decoder.
//!
//! Implements the Adobe DNG Specification (1.0–1.7.1), TIFF 6.0 / BigTIFF,
//! And ITU-T T.81 Annex H lossless JPEG.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::{ResultAtExt, at};

use crate::apple::ProfileGainTableMap;
use crate::error::{AllocPref, LimitKind, ParseError, Result, alloc_zeroed};
use crate::limits::DecodeLimits;
use crate::ljpeg::decode_ljpeg;
use crate::opcodes::{OpcodeEntry, parse_opcode_list};
use crate::tags;
use crate::tiff::{ByteOrder, Ifd, TiffFile};
use crate::unpack::{undo_horizontal_diff_u16, unpack_f32_row, unpack_u16_row};
use crate::xmp::{copy_xmp, extract_xmp_checked};

/// 3×3 double-precision matrix in row-major order.
pub type Mat3 = [[f64; 3]; 3];

pub(crate) fn vec_bytes<T>(values: &Vec<T>) -> u64 {
    values.capacity() as u64 * size_of::<T>() as u64
}

/// Color Filter Array (CFA) repeating tile description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CfaPattern {
    width: usize,
    height: usize,
    /// CFA color indices in row-major order (`0=R, 1=G, 2=B, 3=C/E, 4=M, 5=Y, 6=W`).
    colors: Vec<u8>,
}

impl CfaPattern {
    /// Standard 2×2 RGGB Bayer pattern.
    #[must_use]
    pub fn rggb() -> Self {
        Self {
            width: 2,
            height: 2,
            colors: alloc::vec![0, 1, 1, 2],
        }
    }

    /// Construct a CFA pattern if dimensions and color slice match.
    pub fn new(width: usize, height: usize, colors: Vec<u8>) -> Result<Self> {
        if width == 0 || height == 0 || width.checked_mul(height) != Some(colors.len()) {
            return Err(at!(ParseError::Malformed(format!(
                "invalid CFA pattern dims {width}x{height} for {} entries",
                colors.len()
            ))));
        }
        Ok(Self {
            width,
            height,
            colors,
        })
    }

    #[inline]
    #[must_use]
    pub const fn width(&self) -> usize {
        self.width
    }

    #[inline]
    #[must_use]
    pub const fn height(&self) -> usize {
        self.height
    }

    #[inline]
    #[must_use]
    pub fn colors(&self) -> &[u8] {
        &self.colors
    }

    #[inline]
    #[must_use]
    pub fn is_bayer(&self) -> bool {
        self.width == 2 && self.height == 2
    }

    #[inline]
    #[must_use]
    pub fn is_xtrans(&self) -> bool {
        self.width == 6 && self.height == 6
    }

    /// Lookup color index at `(row, col)`.
    #[inline]
    #[must_use]
    pub fn color_at(&self, row: usize, col: usize) -> u8 {
        self.colors[(row % self.height) * self.width + (col % self.width)]
    }

    /// Human-readable pattern string (e.g. `"RGGB"` or 36-char X-Trans string).
    #[must_use]
    pub fn to_pattern_string(&self) -> String {
        self.colors
            .iter()
            .map(|&c| match c {
                0 => 'R',
                1 => 'G',
                2 => 'B',
                3 => 'C',
                4 => 'M',
                5 => 'Y',
                6 => 'W',
                _ => '?',
            })
            .collect()
    }
}

/// Sensor sample layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SensorLayout {
    /// 2×2 Bayer Color Filter Array (`samples_per_pixel == 1`).
    Bayer,
    /// 6×6 Fujifilm X-Trans Color Filter Array (`samples_per_pixel == 1`).
    XTrans,
    /// Other non-Bayer single-plane CFA (`samples_per_pixel == 1`).
    OtherCfa,
    /// Already demosaiced / multi-sample linear RGB (`PhotometricInterpretation == LinearRaw` or `spp >= 3`).
    LinearRaw,
    /// Single-channel monochrome sensor.
    Monochrome,
}

/// Decoded sensor pixel storage (either 16-bit integer ADU or 32-bit float).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum RawData {
    /// Unsigned 16-bit sensor ADU values (length = `width * height * samples_per_pixel`).
    U16(Vec<u16>),
    /// 32-bit floating-point sensor values (length = `width * height * samples_per_pixel`).
    F32(Vec<f32>),
}

impl RawData {
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::U16(v) => v.len(),
            Self::F32(v) => v.len(),
        }
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Per-sensor black level specification (DNG `BlackLevel*` tags).
#[derive(Clone, Debug, PartialEq)]
pub struct BlackLevelSpec {
    /// Repeating pattern dimensions `[rows, cols]` (default `[1, 1]`).
    pub repeat_dim: [usize; 2],
    /// Repeating black level values (length `repeat_dim[0] * repeat_dim[1] * spp`).
    pub levels: Vec<f64>,
    /// Optional per-column additive deltas (`BlackLevelDeltaH`).
    pub delta_h: Vec<f64>,
    /// Optional per-row additive deltas (`BlackLevelDeltaV`).
    pub delta_v: Vec<f64>,
}

impl Default for BlackLevelSpec {
    fn default() -> Self {
        Self {
            repeat_dim: [1, 1],
            levels: alloc::vec![0.0],
            delta_h: Vec::new(),
            delta_v: Vec::new(),
        }
    }
}

/// 3D HSV lookup table (`ProfileHueSatMap` or `ProfileLookTable`).
#[derive(Clone, Debug, PartialEq)]
pub struct HueSatMap {
    pub hue_divs: u32,
    pub sat_divs: u32,
    pub val_divs: u32,
    /// Interleaved `[hue_shift_deg, sat_scale, val_scale]` triples.
    pub data: Vec<f32>,
}

/// DNG 1.0–1.7.1 color calibration & rendering profile metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DngColorProfile {
    pub calibration_illuminant_1: Option<u16>,
    pub calibration_illuminant_2: Option<u16>,
    pub calibration_illuminant_3: Option<u16>,
    pub color_matrix_1: Option<Mat3>,
    pub color_matrix_2: Option<Mat3>,
    pub color_matrix_3: Option<Mat3>,
    pub forward_matrix_1: Option<Mat3>,
    pub forward_matrix_2: Option<Mat3>,
    pub forward_matrix_3: Option<Mat3>,
    pub camera_calibration_1: Option<Mat3>,
    pub camera_calibration_2: Option<Mat3>,
    pub camera_calibration_3: Option<Mat3>,
    pub analog_balance: [f64; 3],
    pub as_shot_neutral: Option<[f64; 3]>,
    pub as_shot_white_xy: Option<[f64; 2]>,
    pub baseline_exposure: f64,
    pub baseline_noise: f64,
    pub baseline_sharpness: f64,
    pub linear_response_limit: f64,
    pub bayer_green_split: u32,
    pub anti_alias_strength: f64,
    pub profile_name: Option<String>,
    /// Raw `[x0, y0, x1, y1, ...]` control point pairs from `ProfileToneCurve`.
    pub profile_tone_curve: Option<Vec<f32>>,
    pub hue_sat_map_1: Option<HueSatMap>,
    pub hue_sat_map_2: Option<HueSatMap>,
    pub hue_sat_map_encoding: u32,
    pub look_table: Option<HueSatMap>,
    /// DNG 1.6 `ProfileGainTableMap` (Smart HDR spatial gain).
    pub gain_table_map: Option<ProfileGainTableMap>,
    /// Per-channel `(S, O)` noise model pairs: `Var(x) = S*x + O`.
    pub noise_profile: Vec<(f64, f64)>,
}

/// Header-only metadata extracted by `probe_dng()` without decoding pixel tiles.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RawMetadata {
    pub width: u32,
    pub height: u32,
    pub samples_per_pixel: u16,
    pub bits_per_sample: u16,
    pub sample_format: u16,
    pub compression: u16,
    pub photometric: u16,
    pub sensor_layout: SensorLayout,
    pub cfa: Option<CfaPattern>,
    pub dng_version: Option<[u8; 4]>,
    pub make: String,
    pub model: String,
    pub unique_camera_model: String,
    pub orientation: u16,
    /// `[top, left, bottom, right]` of active sensor region.
    pub active_area: [u32; 4],
    /// Optically black masked rectangles `[top, left, bottom, right]`.
    pub masked_areas: Vec<[u32; 4]>,
    /// `[x, y]` crop origin relative to `active_area`.
    pub default_crop_origin: [f64; 2],
    /// `[width, height]` crop size relative to `active_area`.
    pub default_crop_size: [f64; 2],
    /// `[h_scale, v_scale]` pixel aspect ratio (default `[1.0, 1.0]`).
    pub default_scale: [f64; 2],
    pub black_level: BlackLevelSpec,
    pub white_level: Vec<f64>,
    pub linearization_table: Option<Vec<u16>>,
    pub color_profile: DngColorProfile,
    pub opcode_list_1: Vec<OpcodeEntry>,
    pub opcode_list_2: Vec<OpcodeEntry>,
    pub opcode_list_3: Vec<OpcodeEntry>,
    pub xmp: Option<String>,
    pub is_tiled: bool,
    pub tile_width: u32,
    pub tile_height: u32,
    pub strip_or_tile_count: usize,
    pub predictor: u16,
    pub planar_configuration: u16,
}

impl DngColorProfile {
    /// Bytes of heap storage retained by the color profile.
    #[must_use]
    pub fn heap_bytes(&self) -> u64 {
        self.profile_name
            .as_ref()
            .map_or(0, |s| s.capacity() as u64)
            + self.profile_tone_curve.as_ref().map_or(0, vec_bytes)
            + [&self.hue_sat_map_1, &self.hue_sat_map_2, &self.look_table]
                .into_iter()
                .flatten()
                .map(|table| vec_bytes(&table.data))
                .sum::<u64>()
            + self
                .gain_table_map
                .as_ref()
                .map_or(0, ProfileGainTableMap::heap_bytes)
            + vec_bytes(&self.noise_profile)
    }
}

impl RawMetadata {
    /// Bytes of heap storage retained by the parsed metadata.
    #[must_use]
    pub fn heap_bytes(&self) -> u64 {
        let opcode_bytes = [
            &self.opcode_list_1,
            &self.opcode_list_2,
            &self.opcode_list_3,
        ]
        .into_iter()
        .map(|list| vec_bytes(list) + list.iter().map(OpcodeEntry::heap_bytes).sum::<u64>())
        .sum::<u64>();
        opcode_bytes
            + self.color_profile.heap_bytes()
            + self.xmp_bytes()
            + self.make.capacity() as u64
            + self.model.capacity() as u64
            + self.unique_camera_model.capacity() as u64
            + self.cfa.as_ref().map_or(0, |cfa| vec_bytes(&cfa.colors))
            + vec_bytes(&self.masked_areas)
            + vec_bytes(&self.black_level.levels)
            + vec_bytes(&self.black_level.delta_h)
            + vec_bytes(&self.black_level.delta_v)
            + vec_bytes(&self.white_level)
            + self.linearization_table.as_ref().map_or(0, vec_bytes)
    }

    pub(crate) fn xmp_bytes(&self) -> u64 {
        self.xmp.as_ref().map_or(0, |s| s.capacity() as u64)
    }

    /// Post-active-area and default-crop dimensions `(width, height)` before orientation.
    #[must_use]
    pub fn cropped_dimensions(&self) -> (u32, u32) {
        let [top, left, bottom, right] = self.active_area;
        let active_w = right.saturating_sub(left).min(self.width);
        let active_h = bottom.saturating_sub(top).min(self.height);
        let crop_x = (self.default_crop_origin[0].max(0.0) as u32).min(active_w);
        let crop_y = (self.default_crop_origin[1].max(0.0) as u32).min(active_h);
        let crop_w = (self.default_crop_size[0].max(0.0) as u32).min(active_w - crop_x);
        let crop_h = (self.default_crop_size[1].max(0.0) as u32).min(active_h - crop_y);
        (
            if crop_w > 0 { crop_w } else { active_w },
            if crop_h > 0 { crop_h } else { active_h },
        )
    }

    /// Estimated peak memory in bytes for raw sensor decode (`u16` or `f32` buffer + one tile scratch).
    #[must_use]
    pub fn estimated_parse_memory_bytes(&self) -> u64 {
        let bps_bytes: u64 = if self.sample_format == tags::SAMPLE_FORMAT_FLOAT {
            4
        } else {
            2
        };
        let full = u64::from(self.width)
            .saturating_mul(u64::from(self.height))
            .saturating_mul(u64::from(self.samples_per_pixel))
            .saturating_mul(bps_bytes);
        let tile = u64::from(self.tile_width)
            .saturating_mul(u64::from(self.tile_height))
            .saturating_mul(u64::from(self.samples_per_pixel))
            .saturating_mul(bps_bytes);
        full.saturating_add(tile)
    }
}

/// Complete decoded sensor image + metadata returned by `zenraw-parse`.
#[derive(Clone, Debug)]
pub struct RawImage {
    pub metadata: RawMetadata,
    pub data: RawData,
}

/// Probe DNG metadata without decompressing pixels.
pub fn probe_dng(data: &[u8], limits: &DecodeLimits) -> Result<RawMetadata> {
    let tiff = TiffFile::parse(data, limits).at()?;
    let limits = &tiff.decode_limits(data, limits, 512)?;
    let (raw_ifd, _) = select_raw_ifd(&tiff, data)?;
    extract_dng_metadata(&tiff, raw_ifd, data, limits)
}

/// Parse and decompress a DNG file into raw sensor samples (`RawImage`).
pub fn decode_dng(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawImage> {
    decode_dng_with_admission(data, limits, pulse, |meta| {
        let unsupported = if meta.sample_format == tags::SAMPLE_FORMAT_FLOAT {
            "floating-point DNG sensor samples"
        } else {
            match meta.compression {
                tags::COMPRESSION_DEFLATE | tags::COMPRESSION_OLD_DEFLATE => "DNG Deflate",
                tags::COMPRESSION_LOSSY_JPEG => "DNG lossy JPEG tiles",
                tags::COMPRESSION_JXL => "DNG JPEG XL tiles",
                _ => return Ok(()),
            }
        };
        Err(at!(ParseError::UnsupportedFeature(unsupported.into())))
    })
}

fn decode_dng_with_admission(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
    admit: impl FnOnce(&RawMetadata) -> Result<()>,
) -> Result<RawImage> {
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    let tiff = TiffFile::parse(data, limits).at()?;
    let limits = &tiff.decode_limits(data, limits, 512)?;
    let (raw_ifd, _) = select_raw_ifd(&tiff, data)?;
    let meta = extract_dng_metadata(&tiff, raw_ifd, data, limits)?;
    let limits = &limits.after_reserving(meta.xmp_bytes())?;
    admit(&meta)?;

    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    let raw_data = decode_dng_pixels(&tiff, raw_ifd, &meta, data, limits, pulse)?;
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;

    Ok(RawImage {
        metadata: meta,
        data: raw_data,
    })
}

fn select_raw_ifd<'a>(tiff: &'a TiffFile, data: &[u8]) -> Result<(&'a Ifd, usize)> {
    let bo = tiff.byte_order();
    let mut best_full_raw: Option<(&Ifd, usize, u64)> = None;
    let mut best_any_raw: Option<(&Ifd, usize, u64)> = None;
    let mut best_full_any: Option<(&Ifd, usize, u64)> = None;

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
        let pixels = u64::from(w) * u64::from(h);
        let subfile = ifd.u32_val(data, bo, tags::NEW_SUBFILE_TYPE).unwrap_or(0);
        let photo = ifd
            .u16_val(data, bo, tags::PHOTOMETRIC_INTERPRETATION)
            .unwrap_or(0);
        let is_raw_photo = photo == tags::PHOTOMETRIC_CFA || photo == tags::PHOTOMETRIC_LINEAR_RAW;
        let is_full_res = (subfile & 0x1) == 0 && (subfile & 0x10000) == 0;

        if is_full_res && is_raw_photo && best_full_raw.is_none_or(|b| pixels > b.2) {
            best_full_raw = Some((ifd, idx, pixels));
        }
        if is_raw_photo && best_any_raw.is_none_or(|b| pixels > b.2) {
            best_any_raw = Some((ifd, idx, pixels));
        }
        if is_full_res && best_full_any.is_none_or(|b| pixels > b.2) {
            best_full_any = Some((ifd, idx, pixels));
        }
    }

    if let Some((ifd, idx, _)) = best_full_raw.or(best_any_raw).or(best_full_any) {
        Ok((ifd, idx))
    } else {
        Err(at!(ParseError::Malformed(
            "no decodable image IFD found in DNG/TIFF".into()
        )))
    }
}

fn read_mat3(ifd0: &Ifd, raw: &Ifd, data: &[u8], bo: ByteOrder, tag: u16) -> Option<Mat3> {
    let vals = {
        let v = raw.f64_vec(data, bo, tag, 9);
        if v.len() == 9 {
            v
        } else {
            ifd0.f64_vec(data, bo, tag, 9)
        }
    };
    if vals.len() < 9 || vals.iter().any(|x| !x.is_finite()) {
        return None;
    }
    Some([
        [vals[0], vals[1], vals[2]],
        [vals[3], vals[4], vals[5]],
        [vals[6], vals[7], vals[8]],
    ])
}

fn parse_hue_sat_map(
    ifd0: &Ifd,
    raw: &Ifd,
    data: &[u8],
    bo: ByteOrder,
    dims_tag: u16,
    data_tag: u16,
) -> Option<HueSatMap> {
    let dims = {
        let v = raw.u64_vec(data, bo, dims_tag, 3);
        if v.len() == 3 {
            v
        } else {
            ifd0.u64_vec(data, bo, dims_tag, 3)
        }
    };
    if dims.len() < 3 {
        return None;
    }
    let h = u32::try_from(dims[0]).ok()?;
    let s = u32::try_from(dims[1]).ok()?;
    let v = u32::try_from(dims[2]).ok()?;
    let total = u64::from(h)
        .checked_mul(u64::from(s))?
        .checked_mul(u64::from(v))?
        .checked_mul(3)?;
    if total == 0 || total > 4 * 1024 * 1024 {
        return None;
    }
    let total_usize = total as usize;
    let raw_f64 = {
        let vec = raw.f64_vec(data, bo, data_tag, total_usize);
        if vec.len() == total_usize {
            vec
        } else {
            ifd0.f64_vec(data, bo, data_tag, total_usize)
        }
    };
    if raw_f64.len() < total_usize {
        return None;
    }
    Some(HueSatMap {
        hue_divs: h,
        sat_divs: s,
        val_divs: v,
        data: raw_f64.into_iter().map(|x| x as f32).collect(),
    })
}

fn extract_dng_metadata(
    tiff: &TiffFile,
    raw: &Ifd,
    data: &[u8],
    limits: &DecodeLimits,
) -> Result<RawMetadata> {
    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();

    let width = raw
        .u32_val(data, bo, tags::IMAGE_WIDTH)
        .ok_or_else(|| at!(ParseError::Malformed("missing ImageWidth".into())))?;
    let height = raw
        .u32_val(data, bo, tags::IMAGE_LENGTH)
        .ok_or_else(|| at!(ParseError::Malformed("missing ImageLength".into())))?;
    let spp = raw.u16_val(data, bo, tags::SAMPLES_PER_PIXEL).unwrap_or(1);
    if spp == 0 || spp > 4 {
        return Err(at!(ParseError::UnsupportedFeature(format!(
            "unsupported SamplesPerPixel={spp}"
        ))));
    }
    limits.check_image_allocation(width, height, u32::from(spp), 0)?;
    let bps_vec = raw.u64_vec(data, bo, tags::BITS_PER_SAMPLE, 4);
    let bits_per_sample = bps_vec
        .first()
        .and_then(|&v| u16::try_from(v).ok())
        .unwrap_or(16);
    let sample_format = raw
        .u16_val(data, bo, tags::SAMPLE_FORMAT)
        .unwrap_or(tags::SAMPLE_FORMAT_UINT);
    let compression = raw
        .u16_val(data, bo, tags::COMPRESSION)
        .unwrap_or(tags::COMPRESSION_UNCOMPRESSED);
    let photometric = raw
        .u16_val(data, bo, tags::PHOTOMETRIC_INTERPRETATION)
        .unwrap_or(tags::PHOTOMETRIC_CFA);
    let predictor = raw
        .u16_val(data, bo, tags::PREDICTOR)
        .unwrap_or(tags::PREDICTOR_NONE);
    let planar_configuration = raw
        .u16_val(data, bo, tags::PLANAR_CONFIGURATION)
        .unwrap_or(1);

    // DNG version
    let dng_version = ifd0
        .bytes_val(data, bo, tags::DNG_VERSION)
        .or_else(|| raw.bytes_val(data, bo, tags::DNG_VERSION))
        .filter(|b| b.len() >= 4)
        .map(|b| [b[0], b[1], b[2], b[3]]);

    // CFA pattern & sensor layout
    let cfa = if photometric == tags::PHOTOMETRIC_CFA {
        let dim = raw.u64_vec(data, bo, tags::CFA_REPEAT_PATTERN_DIM, 2);
        let pat_bytes = raw.bytes_val(data, bo, tags::CFA_PATTERN);
        if dim.len() == 2
            && let Some(pat) = pat_bytes
        {
            // DNG spec: CFARepeatPatternDim is [rows, cols]
            let rows = usize::try_from(dim[0]).unwrap_or(0);
            let cols = usize::try_from(dim[1]).unwrap_or(0);
            if rows > 0 && cols > 0 && rows <= 16 && cols <= 16 && pat.len() >= rows * cols {
                Some(CfaPattern::new(cols, rows, pat[..rows * cols].to_vec())?)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let sensor_layout = if photometric == tags::PHOTOMETRIC_LINEAR_RAW || spp >= 3 {
        SensorLayout::LinearRaw
    } else if let Some(ref c) = cfa {
        if c.is_bayer() {
            SensorLayout::Bayer
        } else if c.is_xtrans() {
            SensorLayout::XTrans
        } else {
            SensorLayout::OtherCfa
        }
    } else if spp == 1 {
        SensorLayout::Monochrome
    } else {
        SensorLayout::LinearRaw
    };

    // Camera identity & orientation
    let make = ifd0
        .ascii_val(data, bo, tags::MAKE)
        .or_else(|| raw.ascii_val(data, bo, tags::MAKE))
        .unwrap_or_default();
    let model = ifd0
        .ascii_val(data, bo, tags::MODEL)
        .or_else(|| raw.ascii_val(data, bo, tags::MODEL))
        .unwrap_or_default();
    let unique_camera_model = ifd0
        .ascii_val(data, bo, tags::UNIQUE_CAMERA_MODEL)
        .or_else(|| raw.ascii_val(data, bo, tags::UNIQUE_CAMERA_MODEL))
        .unwrap_or_else(|| model.clone());
    let orientation = ifd0
        .u16_val(data, bo, tags::ORIENTATION)
        .or_else(|| raw.u16_val(data, bo, tags::ORIENTATION))
        .filter(|&o| (1..=8).contains(&o))
        .unwrap_or(1);

    // Geometry: ActiveArea, MaskedAreas, DefaultCrop, DefaultScale
    let active_area = {
        let v = raw.u64_vec(data, bo, tags::ACTIVE_AREA, 4);
        if v.len() == 4 {
            let t = u32::try_from(v[0]).unwrap_or(0).min(height);
            let l = u32::try_from(v[1]).unwrap_or(0).min(width);
            let b = u32::try_from(v[2]).unwrap_or(height).min(height);
            let r = u32::try_from(v[3]).unwrap_or(width).min(width);
            if b > t && r > l {
                [t, l, b, r]
            } else {
                [0, 0, height, width]
            }
        } else {
            [0, 0, height, width]
        }
    };

    let masked_areas = {
        let v = raw.u64_vec(data, bo, tags::MASKED_AREAS, 64);
        let mut rects = Vec::new();
        for chunk in v.as_chunks::<4>().0 {
            rects.push([
                u32::try_from(chunk[0]).unwrap_or(0),
                u32::try_from(chunk[1]).unwrap_or(0),
                u32::try_from(chunk[2]).unwrap_or(0),
                u32::try_from(chunk[3]).unwrap_or(0),
            ]);
        }
        rects
    };

    let active_w = f64::from(active_area[3] - active_area[1]);
    let active_h = f64::from(active_area[2] - active_area[0]);
    let default_crop_origin = {
        let v = raw.f64_vec(data, bo, tags::DEFAULT_CROP_ORIGIN, 2);
        if v.len() == 2 && v[0].is_finite() && v[1].is_finite() {
            [v[0], v[1]]
        } else {
            [0.0, 0.0]
        }
    };
    let default_crop_size = {
        let v = raw.f64_vec(data, bo, tags::DEFAULT_CROP_SIZE, 2);
        if v.len() == 2 && v[0].is_finite() && v[1].is_finite() && v[0] > 0.0 && v[1] > 0.0 {
            [v[0], v[1]]
        } else {
            [
                (active_w - default_crop_origin[0]).max(1.0),
                (active_h - default_crop_origin[1]).max(1.0),
            ]
        }
    };
    let default_scale = {
        let v = raw.f64_vec(data, bo, tags::DEFAULT_SCALE, 2);
        if v.len() == 2 && v[0] > 0.0 && v[1] > 0.0 && v[0].is_finite() && v[1].is_finite() {
            [v[0], v[1]]
        } else {
            [1.0, 1.0]
        }
    };

    // LinearizationTable
    let linearization_table = {
        let v = raw.u64_vec(data, bo, tags::LINEARIZATION_TABLE, 65_536);
        if v.is_empty() {
            None
        } else {
            Some(v.into_iter().map(|x| x.min(65_535) as u16).collect())
        }
    };

    // BlackLevel (+ RepeatDim, DeltaH, DeltaV)
    let black_level = {
        let dim = raw.u64_vec(data, bo, tags::BLACK_LEVEL_REPEAT_DIM, 2);
        let r_rows = dim
            .first()
            .and_then(|&v| usize::try_from(v).ok())
            .filter(|&v| (1..=16).contains(&v))
            .unwrap_or(1);
        let r_cols = dim
            .get(1)
            .and_then(|&v| usize::try_from(v).ok())
            .filter(|&v| (1..=16).contains(&v))
            .unwrap_or(1);
        let max_bl = r_rows * r_cols * usize::from(spp);
        let mut levels = raw.f64_vec(data, bo, tags::BLACK_LEVEL, max_bl.max(16));
        if levels.is_empty() {
            levels.push(0.0);
        }
        let delta_h = raw.f64_vec(data, bo, tags::BLACK_LEVEL_DELTA_H, width as usize);
        let delta_v = raw.f64_vec(data, bo, tags::BLACK_LEVEL_DELTA_V, height as usize);
        BlackLevelSpec {
            repeat_dim: [r_rows, r_cols],
            levels,
            delta_h,
            delta_v,
        }
    };

    // WhiteLevel
    let white_level = {
        let v = raw.f64_vec(data, bo, tags::WHITE_LEVEL, 4);
        if v.is_empty() {
            let default_wl = if sample_format == tags::SAMPLE_FORMAT_FLOAT {
                1.0
            } else {
                f64::from((1u32 << bits_per_sample.min(16)) - 1)
            };
            alloc::vec![default_wl; usize::from(spp)]
        } else {
            v
        }
    };

    // Color Profile (DNG 1.0–1.7.1)
    let analog_balance = {
        let v = ifd0.f64_vec(data, bo, tags::ANALOG_BALANCE, 3);
        if v.len() == 3 && v.iter().all(|&x| x.is_finite() && x > 0.0) {
            [v[0], v[1], v[2]]
        } else {
            [1.0, 1.0, 1.0]
        }
    };
    let as_shot_neutral = {
        let v = ifd0.f64_vec(data, bo, tags::AS_SHOT_NEUTRAL, 3);
        let v = if v.len() == 3 {
            v
        } else {
            raw.f64_vec(data, bo, tags::AS_SHOT_NEUTRAL, 3)
        };
        if v.len() == 3 && v.iter().all(|&x| x.is_finite() && x > 0.0) {
            Some([v[0], v[1], v[2]])
        } else {
            None
        }
    };
    let as_shot_white_xy = {
        let v = ifd0.f64_vec(data, bo, tags::AS_SHOT_WHITE_XY, 2);
        if v.len() == 2 && v.iter().all(|&x| x.is_finite() && x > 0.0) {
            Some([v[0], v[1]])
        } else {
            None
        }
    };

    let baseline_exposure = ifd0
        .f64_val(data, bo, tags::BASELINE_EXPOSURE)
        .or_else(|| raw.f64_val(data, bo, tags::BASELINE_EXPOSURE))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
        + ifd0
            .f64_val(data, bo, tags::BASELINE_EXPOSURE_OFFSET)
            .filter(|x| x.is_finite())
            .unwrap_or(0.0);

    let profile_tone_curve = {
        let v = ifd0.f64_vec(data, bo, tags::PROFILE_TONE_CURVE, 16_384);
        let v = if v.len() >= 4 {
            v
        } else {
            raw.f64_vec(data, bo, tags::PROFILE_TONE_CURVE, 16_384)
        };
        if v.len() >= 4 && v.len() % 2 == 0 {
            Some(v.into_iter().map(|x| x as f32).collect())
        } else {
            None
        }
    };

    let gain_table_map = raw
        .bytes_val(data, bo, tags::PROFILE_GAIN_TABLE_MAP)
        .or_else(|| ifd0.bytes_val(data, bo, tags::PROFILE_GAIN_TABLE_MAP))
        .and_then(|blob| ProfileGainTableMap::parse(blob, limits.alloc_pref()).ok());

    let noise_profile = {
        let v = raw.f64_vec(data, bo, tags::NOISE_PROFILE, 16);
        let v = if v.len() >= 2 {
            v
        } else {
            ifd0.f64_vec(data, bo, tags::NOISE_PROFILE, 16)
        };
        v.as_chunks::<2>()
            .0
            .iter()
            .filter(|c| c[0].is_finite() && c[1].is_finite())
            .map(|c| (c[0], c[1]))
            .collect()
    };

    let color_profile = DngColorProfile {
        calibration_illuminant_1: ifd0
            .u16_val(data, bo, tags::CALIBRATION_ILLUMINANT_1)
            .or_else(|| raw.u16_val(data, bo, tags::CALIBRATION_ILLUMINANT_1)),
        calibration_illuminant_2: ifd0
            .u16_val(data, bo, tags::CALIBRATION_ILLUMINANT_2)
            .or_else(|| raw.u16_val(data, bo, tags::CALIBRATION_ILLUMINANT_2)),
        calibration_illuminant_3: ifd0
            .u16_val(data, bo, tags::CALIBRATION_ILLUMINANT_3)
            .or_else(|| raw.u16_val(data, bo, tags::CALIBRATION_ILLUMINANT_3)),
        color_matrix_1: read_mat3(ifd0, raw, data, bo, tags::COLOR_MATRIX_1),
        color_matrix_2: read_mat3(ifd0, raw, data, bo, tags::COLOR_MATRIX_2),
        color_matrix_3: read_mat3(ifd0, raw, data, bo, tags::COLOR_MATRIX_3),
        forward_matrix_1: read_mat3(ifd0, raw, data, bo, tags::FORWARD_MATRIX_1),
        forward_matrix_2: read_mat3(ifd0, raw, data, bo, tags::FORWARD_MATRIX_2),
        forward_matrix_3: read_mat3(ifd0, raw, data, bo, tags::FORWARD_MATRIX_3),
        camera_calibration_1: read_mat3(ifd0, raw, data, bo, tags::CAMERA_CALIBRATION_1),
        camera_calibration_2: read_mat3(ifd0, raw, data, bo, tags::CAMERA_CALIBRATION_2),
        camera_calibration_3: read_mat3(ifd0, raw, data, bo, tags::CAMERA_CALIBRATION_3),
        analog_balance,
        as_shot_neutral,
        as_shot_white_xy,
        baseline_exposure,
        baseline_noise: ifd0.f64_val(data, bo, tags::BASELINE_NOISE).unwrap_or(1.0),
        baseline_sharpness: ifd0
            .f64_val(data, bo, tags::BASELINE_SHARPNESS)
            .unwrap_or(1.0),
        linear_response_limit: ifd0
            .f64_val(data, bo, tags::LINEAR_RESPONSE_LIMIT)
            .unwrap_or(1.0),
        bayer_green_split: raw.u32_val(data, bo, tags::BAYER_GREEN_SPLIT).unwrap_or(0),
        anti_alias_strength: raw
            .f64_val(data, bo, tags::ANTI_ALIAS_STRENGTH)
            .unwrap_or(1.0),
        profile_name: ifd0
            .ascii_val(data, bo, tags::PROFILE_NAME)
            .or_else(|| raw.ascii_val(data, bo, tags::PROFILE_NAME)),
        profile_tone_curve,
        hue_sat_map_1: parse_hue_sat_map(
            ifd0,
            raw,
            data,
            bo,
            tags::PROFILE_HUE_SAT_MAP_DIMS,
            tags::PROFILE_HUE_SAT_MAP_DATA_1,
        ),
        hue_sat_map_2: parse_hue_sat_map(
            ifd0,
            raw,
            data,
            bo,
            tags::PROFILE_HUE_SAT_MAP_DIMS,
            tags::PROFILE_HUE_SAT_MAP_DATA_2,
        ),
        hue_sat_map_encoding: ifd0
            .u32_val(data, bo, tags::PROFILE_HUE_SAT_MAP_ENCODING)
            .unwrap_or(0),
        look_table: parse_hue_sat_map(
            ifd0,
            raw,
            data,
            bo,
            tags::PROFILE_LOOK_TABLE_DIMS,
            tags::PROFILE_LOOK_TABLE_DATA,
        ),
        gain_table_map,
        noise_profile,
    };

    // Opcodes 1/2/3
    let opcode_list_1 = match raw.bytes_val(data, bo, tags::OPCODE_LIST_1) {
        Some(b) => parse_opcode_list(b, limits.alloc_pref())?,
        None => Vec::new(),
    };
    let opcode_list_2 = match raw.bytes_val(data, bo, tags::OPCODE_LIST_2) {
        Some(b) => parse_opcode_list(b, limits.alloc_pref())?,
        None => Vec::new(),
    };
    let opcode_list_3 = match raw.bytes_val(data, bo, tags::OPCODE_LIST_3) {
        Some(b) => parse_opcode_list(b, limits.alloc_pref())?,
        None => Vec::new(),
    };

    // Strip vs Tile layout
    let is_tiled = raw.entry(tags::TILE_OFFSETS).is_some();
    let (tile_width, tile_height, strip_or_tile_count) = if is_tiled {
        let tw = raw
            .u32_val(data, bo, tags::TILE_WIDTH)
            .ok_or_else(|| at!(ParseError::Malformed("tiled DNG missing TileWidth".into())))?;
        let th = raw
            .u32_val(data, bo, tags::TILE_LENGTH)
            .ok_or_else(|| at!(ParseError::Malformed("tiled DNG missing TileLength".into())))?;
        if tw == 0 || th == 0 {
            return Err(at!(ParseError::Malformed(format!(
                "zero tile dimension {tw}x{th}"
            ))));
        }
        let tiles_x = width.div_ceil(tw);
        let tiles_y = height.div_ceil(th);
        let total = usize::try_from(u64::from(tiles_x) * u64::from(tiles_y))
            .map_err(|_| at!(ParseError::OutOfMemory("tile count overflow".into())))?;
        (tw, th, total)
    } else {
        let rps = raw
            .u32_val(data, bo, tags::ROWS_PER_STRIP)
            .filter(|&r| r > 0)
            .unwrap_or(height)
            .min(height);
        let strips = height.div_ceil(rps) as usize;
        (width, rps, strips)
    };

    if strip_or_tile_count > limits.max_tiles() {
        return Err(at!(ParseError::LimitExceeded(
            LimitKind::Structure,
            format!(
                "strip/tile count {strip_or_tile_count} exceeds limit {}",
                limits.max_tiles()
            ),
        )));
    }

    // XMP packet (tag 700 or byte scan)
    let xmp = match copy_xmp(ifd0.bytes_val(data, bo, tags::XMP), limits)? {
        Some(xmp) => Some(xmp),
        None => extract_xmp_checked(data, limits)?,
    };

    Ok(RawMetadata {
        width,
        height,
        samples_per_pixel: spp,
        bits_per_sample,
        sample_format,
        compression,
        photometric,
        sensor_layout,
        cfa,
        dng_version,
        make,
        model,
        unique_camera_model,
        orientation,
        active_area,
        masked_areas,
        default_crop_origin,
        default_crop_size,
        default_scale,
        black_level,
        white_level,
        linearization_table,
        color_profile,
        opcode_list_1,
        opcode_list_2,
        opcode_list_3,
        xmp,
        is_tiled,
        tile_width,
        tile_height,
        strip_or_tile_count,
        predictor,
        planar_configuration,
    })
}

fn decode_dng_pixels(
    tiff: &TiffFile,
    raw: &Ifd,
    meta: &RawMetadata,
    data: &[u8],
    limits: &DecodeLimits,
    pulse: &dyn how_far::Pulse,
) -> Result<RawData> {
    if meta.planar_configuration != 1 {
        return Err(at!(ParseError::UnsupportedFeature(format!(
            "unsupported PlanarConfiguration={} (only chunky=1 supported)",
            meta.planar_configuration
        ))));
    }

    let bo = tiff.byte_order();
    let is_float = meta.sample_format == tags::SAMPLE_FORMAT_FLOAT;
    let bytes_per_sample: u64 = if is_float { 4 } else { 2 };
    let total_samples = limits.check_image_allocation(
        meta.width,
        meta.height,
        u32::from(meta.samples_per_pixel),
        bytes_per_sample,
    )?;

    let tile_samples = u64::from(meta.tile_width)
        .saturating_mul(u64::from(meta.tile_height))
        .saturating_mul(u64::from(meta.samples_per_pixel));
    let row_samples = u64::from(meta.tile_width) * u64::from(meta.samples_per_pixel);
    let scratch = match meta.compression {
        tags::COMPRESSION_UNCOMPRESSED => row_samples.saturating_mul(8),
        tags::COMPRESSION_JPEG => tile_samples
            .saturating_mul(8)
            .saturating_add(crate::ljpeg::HEADER_HEAP_BYTES),
        tags::COMPRESSION_DEFLATE | tags::COMPRESSION_OLD_DEFLATE => tile_samples
            .saturating_mul(u64::from(meta.bits_per_sample).div_ceil(8))
            .saturating_add(row_samples.saturating_mul(9))
            .saturating_add(32),
        _ => tile_samples.saturating_mul(8),
    };
    let sensor = (total_samples as u64).saturating_mul(bytes_per_sample);
    limits.check_working_memory(sensor.saturating_add(scratch))?;

    let (off_tag, cnt_tag) = if meta.is_tiled {
        (tags::TILE_OFFSETS, tags::TILE_BYTE_COUNTS)
    } else {
        (tags::STRIP_OFFSETS, tags::STRIP_BYTE_COUNTS)
    };
    let offsets = raw.u64_vec(data, bo, off_tag, limits.max_tiles());
    let byte_counts = raw.u64_vec(data, bo, cnt_tag, limits.max_tiles());
    if offsets.len() < meta.strip_or_tile_count {
        return Err(at!(ParseError::Malformed(format!(
            "expected {} strip/tile offsets, found {}",
            meta.strip_or_tile_count,
            offsets.len()
        ))));
    }

    let img_w = meta.width as usize;
    let img_h = meta.height as usize;
    let spp = usize::from(meta.samples_per_pixel);
    let tw = meta.tile_width as usize;
    let th = meta.tile_height as usize;
    let tiles_x = if meta.is_tiled { img_w.div_ceil(tw) } else { 1 };

    if is_float {
        let mut out: Vec<f32> = alloc_zeroed(limits.alloc_pref(), true, total_samples)?;
        for (idx, &offset) in offsets.iter().enumerate().take(meta.strip_or_tile_count) {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
            let (tx, ty) = if meta.is_tiled {
                (idx % tiles_x, idx / tiles_x)
            } else {
                (0, idx)
            };
            let x0 = tx * tw;
            let y0 = ty * th;
            let copy_w = tw.min(img_w.saturating_sub(x0));
            let copy_h = th.min(img_h.saturating_sub(y0));
            let chunk = slice_chunk(data, offset, byte_counts.get(idx).copied())?;

            decode_float_chunk(
                chunk, meta, tw, th, x0, y0, copy_w, copy_h, img_w, spp, bo, limits, &mut out,
                pulse,
            )?;
        }
        Ok(RawData::F32(out))
    } else {
        let mut out: Vec<u16> = alloc_zeroed(limits.alloc_pref(), true, total_samples)?;
        for (idx, &offset) in offsets.iter().enumerate().take(meta.strip_or_tile_count) {
            pulse.check().map_err(|r| at!(ParseError::from(r)))?;
            let (tx, ty) = if meta.is_tiled {
                (idx % tiles_x, idx / tiles_x)
            } else {
                (0, idx)
            };
            let x0 = tx * tw;
            let y0 = ty * th;
            let copy_w = tw.min(img_w.saturating_sub(x0));
            let copy_h = th.min(img_h.saturating_sub(y0));
            let chunk = slice_chunk(data, offset, byte_counts.get(idx).copied())?;

            decode_u16_chunk(
                chunk, meta, tw, th, x0, y0, copy_w, copy_h, img_w, spp, bo, limits, &mut out,
                pulse,
            )?;
        }
        Ok(RawData::U16(out))
    }
}

fn slice_chunk(data: &[u8], offset_u64: u64, count_u64: Option<u64>) -> Result<&[u8]> {
    let offset = usize::try_from(offset_u64)
        .map_err(|_| at!(ParseError::Malformed("chunk offset overflows usize".into())))?;
    if offset > data.len() {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "chunk offset {offset} exceeds file length {}",
            data.len()
        ))));
    }
    match count_u64 {
        Some(cnt) => {
            let len = usize::try_from(cnt).map_err(|_| {
                at!(ParseError::Malformed(
                    "chunk byte count overflows usize".into()
                ))
            })?;
            let end = offset
                .checked_add(len)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| {
                    at!(ParseError::UnexpectedEof(format!(
                        "chunk [{offset}..+{len}] exceeds file length {}",
                        data.len()
                    )))
                })?;
            Ok(&data[offset..end])
        }
        None => Ok(&data[offset..]),
    }
}

/// Detect whether a JPEG byte stream is Lossless JPEG (SOF3 = `0xFFC3`).
fn is_ljpeg_sof3(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return false;
    }
    let mut pos = 2usize;
    while pos + 3 < bytes.len() {
        if bytes[pos] != 0xFF {
            return false;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            return false;
        }
        let m = bytes[pos];
        pos += 1;
        if m == 0xC3 {
            return true;
        }
        if (0xC0..=0xCF).contains(&m) && m != 0xC4 && m != 0xC8 && m != 0xCC {
            return false;
        }
        if m == 0xDA || m == 0xD9 {
            return false;
        }
        if pos + 2 > bytes.len() {
            return false;
        }
        let len = usize::from(u16::from_be_bytes([bytes[pos], bytes[pos + 1]]));
        if len < 2 || pos + len > bytes.len() {
            return false;
        }
        pos += len;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn decode_u16_chunk(
    chunk: &[u8],
    meta: &RawMetadata,
    tw: usize,
    th: usize,
    x0: usize,
    y0: usize,
    copy_w: usize,
    copy_h: usize,
    img_w: usize,
    spp: usize,
    bo: ByteOrder,
    limits: &DecodeLimits,
    out: &mut [u16],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    match meta.compression {
        tags::COMPRESSION_UNCOMPRESSED => unpack_u16_block(
            chunk,
            meta.bits_per_sample,
            meta.predictor,
            bo,
            tw,
            copy_w,
            copy_h,
            x0,
            y0,
            img_w,
            spp,
            out,
            pulse,
        ),
        tags::COMPRESSION_JPEG => {
            if is_ljpeg_sof3(chunk) {
                let tile_max = tw
                    .checked_mul(th)
                    .and_then(|v| v.checked_mul(spp))
                    .and_then(|v| v.checked_mul(2))
                    .ok_or_else(|| {
                        at!(ParseError::OutOfMemory("LJPEG tile limit overflow".into()))
                    })?;
                let lj = decode_ljpeg(chunk, Some(copy_h), tile_max, limits.alloc_pref(), pulse)?;
                copy_ljpeg_into_image(&lj, tw, th, x0, y0, copy_w, copy_h, img_w, spp, out)
            } else {
                Err(at!(ParseError::UnsupportedFeature(
                    "DNG JPEG tile without lossless SOF3".into()
                )))
            }
        }
        tags::COMPRESSION_DEFLATE | tags::COMPRESSION_OLD_DEFLATE => {
            let raw_rows = decompress_deflate_chunk(
                chunk,
                tw,
                if meta.is_tiled { th } else { copy_h },
                spp,
                meta.bits_per_sample,
                limits.alloc_pref(),
                pulse,
            )?;
            unpack_u16_block(
                &raw_rows,
                meta.bits_per_sample,
                meta.predictor,
                bo,
                tw,
                copy_w,
                copy_h,
                x0,
                y0,
                img_w,
                spp,
                out,
                pulse,
            )
        }
        other => Err(at!(ParseError::UnsupportedType(format!(
            "unsupported DNG compression type {other}"
        )))),
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_float_chunk(
    chunk: &[u8],
    meta: &RawMetadata,
    tw: usize,
    th: usize,
    x0: usize,
    y0: usize,
    copy_w: usize,
    copy_h: usize,
    img_w: usize,
    spp: usize,
    bo: ByteOrder,
    limits: &DecodeLimits,
    out: &mut [f32],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let raw_buf: Vec<u8>;
    let src: &[u8] = match meta.compression {
        tags::COMPRESSION_UNCOMPRESSED => chunk,
        tags::COMPRESSION_DEFLATE | tags::COMPRESSION_OLD_DEFLATE => {
            raw_buf = decompress_deflate_chunk(
                chunk,
                tw,
                if meta.is_tiled { th } else { copy_h },
                spp,
                meta.bits_per_sample,
                limits.alloc_pref(),
                pulse,
            )?;
            &raw_buf
        }
        other => {
            return Err(at!(ParseError::UnsupportedType(format!(
                "unsupported float DNG compression {other}"
            ))));
        }
    };

    let bytes_per_sample = usize::from(meta.bits_per_sample) / 8;
    let row_bytes = tw
        .checked_mul(spp)
        .and_then(|v| v.checked_mul(bytes_per_sample))
        .ok_or_else(|| at!(ParseError::OutOfMemory("float row byte overflow".into())))?;
    let mut scratch = alloc_zeroed::<f32>(limits.alloc_pref(), false, tw * spp)?;

    for r in 0..copy_h {
        if (r & 31) == 0 {
            pulse.check().map_err(|e| at!(ParseError::from(e)))?;
        }
        let off = r * row_bytes;
        let row_src = src.get(off..off + row_bytes).ok_or_else(|| {
            at!(ParseError::UnexpectedEof(
                "float strip/tile truncated".into()
            ))
        })?;
        unpack_f32_row(
            row_src,
            &mut scratch,
            meta.bits_per_sample,
            bo,
            meta.predictor,
            spp,
        )?;
        let dst_off = ((y0 + r) * img_w + x0) * spp;
        out[dst_off..dst_off + copy_w * spp].copy_from_slice(&scratch[..copy_w * spp]);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn unpack_u16_block(
    src: &[u8],
    bps: u16,
    predictor: u16,
    bo: ByteOrder,
    tw: usize,
    copy_w: usize,
    copy_h: usize,
    x0: usize,
    y0: usize,
    img_w: usize,
    spp: usize,
    out: &mut [u16],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let row_samples = tw * spp;
    let row_bytes = row_samples
        .checked_mul(usize::from(bps))
        .ok_or_else(|| at!(ParseError::OutOfMemory("row bit count overflow".into())))?
        .div_ceil(8);

    let copy_samples = copy_w * spp;
    let mut scratch = if copy_samples < row_samples {
        alloc::vec![0u16; row_samples]
    } else {
        Vec::new()
    };
    for r in 0..copy_h {
        if (r & 31) == 0 {
            pulse.check().map_err(|e| at!(ParseError::from(e)))?;
        }
        let off = r * row_bytes;
        let row_src = src.get(off..off + row_bytes).ok_or_else(|| {
            at!(ParseError::UnexpectedEof(
                "uncompressed strip/tile truncated".into()
            ))
        })?;
        let dst_off = ((y0 + r) * img_w + x0) * spp;
        let dst = &mut out[dst_off..dst_off + copy_samples];
        let unpacked = if copy_samples == row_samples {
            &mut *dst
        } else {
            scratch.as_mut_slice()
        };
        unpack_u16_row(row_src, unpacked, bps, bo)?;
        if predictor == tags::PREDICTOR_HORIZONTAL_DIFF {
            undo_horizontal_diff_u16(unpacked, spp);
        }
        if copy_samples < row_samples {
            dst.copy_from_slice(&scratch[..copy_samples]);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn copy_ljpeg_into_image(
    lj: &crate::ljpeg::LjpegImage,
    tw: usize,
    th: usize,
    x0: usize,
    y0: usize,
    copy_w: usize,
    copy_h: usize,
    img_w: usize,
    spp: usize,
    out: &mut [u16],
) -> Result<()> {
    let tile_row_samples = tw * spp;
    let copy_row_samples = copy_w * spp;

    if lj.row_samples == tile_row_samples && lj.height >= copy_h {
        // Standard 1:1 row mapping (includes Bayer Nf=2 X=W/2 Y=H and LinearRaw Nf=3 X=W Y=H)
        for r in 0..copy_h {
            let src_off = r * lj.row_samples;
            let dst_off = ((y0 + r) * img_w + x0) * spp;
            out[dst_off..dst_off + copy_row_samples]
                .copy_from_slice(&lj.samples[src_off..src_off + copy_row_samples]);
        }
        return Ok(());
    }

    if spp == 1 && lj.components == 4 && lj.width * 2 == tw && lj.height * 2 >= copy_h {
        // 2-row-per-line 4-component Bayer CFA packing: [c0, c1] -> row 2r, [c2, c3] -> row 2r+1
        for r in 0..lj.height {
            let src_row = &lj.samples[r * lj.row_samples..(r + 1) * lj.row_samples];
            let y_even = 2 * r;
            let y_odd = y_even + 1;
            if y_even < copy_h {
                let dst_even = (y0 + y_even) * img_w + x0;
                for col in 0..(copy_w / 2).min(lj.width) {
                    out[dst_even + col * 2] = src_row[col * 4];
                    out[dst_even + col * 2 + 1] = src_row[col * 4 + 1];
                }
                if copy_w % 2 == 1 && (copy_w / 2) < lj.width {
                    out[dst_even + copy_w - 1] = src_row[(copy_w / 2) * 4];
                }
            }
            if y_odd < copy_h {
                let dst_odd = (y0 + y_odd) * img_w + x0;
                for col in 0..(copy_w / 2).min(lj.width) {
                    out[dst_odd + col * 2] = src_row[col * 4 + 2];
                    out[dst_odd + col * 2 + 1] = src_row[col * 4 + 3];
                }
                if copy_w % 2 == 1 && (copy_w / 2) < lj.width {
                    out[dst_odd + copy_w - 1] = src_row[(copy_w / 2) * 4 + 2];
                }
            }
        }
        return Ok(());
    }

    // Fallback: flat stream copy when tile dimensions match total decoded sample count
    if lj.samples.len() == tw * th * spp {
        for r in 0..copy_h {
            let src_off = r * tile_row_samples;
            let dst_off = ((y0 + r) * img_w + x0) * spp;
            out[dst_off..dst_off + copy_row_samples]
                .copy_from_slice(&lj.samples[src_off..src_off + copy_row_samples]);
        }
        return Ok(());
    }

    Err(at!(ParseError::Malformed(format!(
        "LJPEG dimensions {}x{}x{} do not match TIFF tile {}x{}x{}",
        lj.width, lj.height, lj.components, tw, th, spp
    ))))
}

#[cfg(test)]
fn decompress_deflate_chunk(
    compressed: &[u8],
    tw: usize,
    rows: usize,
    spp: usize,
    bps: u16,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u8>> {
    let row_bytes = tw
        .checked_mul(spp)
        .and_then(|v| v.checked_mul(usize::from(bps)))
        .ok_or_else(|| at!(ParseError::OutOfMemory("deflate row overflow".into())))?
        .div_ceil(8);
    let expected = row_bytes
        .checked_mul(rows)
        .ok_or_else(|| at!(ParseError::OutOfMemory("deflate tile overflow".into())))?;
    // Allocate 32-byte slack required by zenflate fast SIMD writes
    let mut buf: Vec<u8> = alloc_zeroed(alloc_pref, true, expected.saturating_add(32))?;
    let mut decomp = zenflate::Decompressor::new();
    let stop = PulseStop(pulse);
    let inflated = match decomp.zlib_decompress(compressed, &mut buf, stop) {
        result @ (Ok(_) | Err(zenflate::DecompressionError::Stopped(_))) => result,
        // Some writers omit the zlib wrapper.
        Err(_) => decomp.deflate_decompress(compressed, &mut buf, stop),
    };
    let written = inflated
        .map_err(|e| match e {
            zenflate::DecompressionError::Stopped(reason) => at!(ParseError::from(reason)),
            other => at!(ParseError::Malformed(format!("deflate error: {other:?}"))),
        })?
        .output_written;
    buf.truncate(written);
    if buf.len() < expected {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "deflate chunk produced {} bytes, expected {expected}",
            buf.len()
        ))));
    }
    Ok(buf)
}

#[cfg(not(test))]
fn decompress_deflate_chunk(
    _compressed: &[u8],
    _tw: usize,
    _rows: usize,
    _spp: usize,
    _bps: u16,
    _alloc_pref: AllocPref,
    _pulse: &dyn how_far::Pulse,
) -> Result<Vec<u8>> {
    Err(at!(ParseError::UnsupportedFeature(
        "Deflate-compressed DNG requires the `deflate` feature".into()
    )))
}

/// Tiny `enough::Stop` bridge over `&dyn how_far::Pulse` for the Deflate qualification controls.
#[cfg(test)]
#[derive(Clone, Copy)]
struct PulseStop<'a>(&'a dyn how_far::Pulse);

#[cfg(test)]
impl enough::Stop for PulseStop<'_> {
    #[inline]
    fn check(&self) -> core::result::Result<(), enough::StopReason> {
        self.0.check()
    }
}

#[cfg(test)]
mod qualification {
    use alloc::{vec, vec::Vec};
    use core::sync::atomic::Ordering;

    use super::{DecodeLimits, ParseError, RawData, RawImage, Result, decode_dng_with_admission};

    fn parse_fixture(
        data: &[u8],
        limits: &DecodeLimits,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> Result<RawImage> {
        decode_dng_with_admission(data, limits, pulse.unwrap_or(&how_far::NoPulse), |_| Ok(()))
    }

    fn build_synthetic_bayer_dng(
        w: u32,
        h: u32,
        bps: u16,
        compression: u16,
        predictor: u16,
        strip: &[u8],
        sample_format: u16,
    ) -> Vec<u8> {
        let mut entries = [
            (0x0100u16, 4u16, 1u32, w),
            (0x0101, 4, 1, h),
            (0x0102, 3, 1, u32::from(bps)),
            (0x0103, 3, 1, u32::from(compression)),
            (0x0106, 3, 1, 32803),
            (0x0111, 4, 1, 0),
            (0x0115, 3, 1, 1),
            (0x0116, 4, 1, h),
            (0x0117, 4, 1, strip.len() as u32),
            (0x013D, 3, 1, u32::from(predictor)),
            (0x0153, 3, 1, u32::from(sample_format)),
            (0x828D, 3, 2, u32::from_le_bytes([2, 0, 2, 0])),
            (0x828E, 1, 4, u32::from_le_bytes([0, 1, 1, 2])),
            (0xC612, 1, 4, u32::from_le_bytes([1, 6, 0, 0])),
        ];
        entries[5].3 = (8 + 2 + entries.len() * 12 + 4) as u32;
        let mut tiff = b"II*\0\x08\0\0\0".to_vec();
        tiff.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, field_type, count, value) in entries {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&field_type.to_le_bytes());
            tiff.extend_from_slice(&count.to_le_bytes());
            tiff.extend_from_slice(&value.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(strip);
        tiff
    }

    #[test]
    fn synthetic_deflate_and_horizontal_predictor_dng_bit_exact() {
        let w = 24u32;
        let h = 16u32;
        let mut expected = Vec::with_capacity((w * h) as usize);
        let mut diff_bytes = Vec::with_capacity((w * h * 2) as usize);

        for r in 0..h {
            let mut prev = 0u16;
            for c in 0..w {
                let v = ((r * 313 + c * 97 + 500) & 0x3FFF) as u16;
                expected.push(v);
                let d = v.wrapping_sub(prev);
                prev = v;
                diff_bytes.extend_from_slice(&d.to_le_bytes());
            }
        }

        // Compress with zenflate zlib
        let mut comp = zenflate::Compressor::new(zenflate::CompressionLevel::balanced());
        let mut compressed = vec![0u8; zenflate::Compressor::zlib_compress_bound(diff_bytes.len())];
        let clen = comp
            .zlib_compress(&diff_bytes, &mut compressed, how_far::Unstoppable)
            .unwrap();
        compressed.truncate(clen);

        // Compression=8 (Deflate), Predictor=2 (Horizontal Differencing)
        let dng = build_synthetic_bayer_dng(w, h, 16, 8, 2, &compressed, 1);
        use std::sync::atomic::AtomicUsize;

        struct Polls<'a> {
            count: &'a AtomicUsize,
            fail_at: usize,
        }

        impl how_far::Stop for Polls<'_> {
            fn check(&self) -> core::result::Result<(), how_far::StopReason> {
                if self.count.fetch_add(1, Ordering::Relaxed) == self.fail_at {
                    return Err(how_far::StopReason::TimedOut);
                }
                Ok(())
            }
        }

        let limits = DecodeLimits::default();
        let count = AtomicUsize::new(0);
        let observe = Polls {
            count: &count,
            fail_at: usize::MAX,
        };
        let raw = parse_fixture(&dng, &limits, Some(&how_far::StopOnly::borrowed(&observe)))
            .expect("deflate DNG parse");
        match raw.data {
            RawData::U16(samples) => {
                assert_eq!(
                    samples, expected,
                    "0-LSB mismatch on Deflate+Predictor2 DNG"
                );
            }
            _ => panic!("expected U16 raw data"),
        }

        for fail_at in 0..count.load(Ordering::Relaxed) {
            count.store(0, Ordering::Relaxed);
            let stop = Polls {
                count: &count,
                fail_at,
            };
            let err = parse_fixture(&dng, &limits, Some(&how_far::StopOnly::borrowed(&stop)))
                .expect_err("timeout must stop decode");
            assert!(
                matches!(
                    err.error(),
                    ParseError::Stopped(how_far::StopReason::TimedOut)
                ),
                "poll {fail_at} got {err:?}"
            );
        }
    }

    #[test]
    fn synthetic_f32_deflate_float_predictor_dng_bit_exact() {
        let w = 16u32;
        let h = 12u32;
        let mut expected = Vec::with_capacity((w * h) as usize);
        for r in 0..h {
            for c in 0..w {
                expected.push(0.05 + (r as f32 * 0.04) + (c as f32 * 0.02));
            }
        }

        // Apply TIFF Tech Note 3 / DNG Floating-Point Predictor (Predictor=3):
        // byte-plane shuffle (big-endian MSB plane first) + horizontal byte differencing per row.
        let mut encoded = Vec::with_capacity((w * h * 4) as usize);
        let row_f = w as usize;
        for r in 0..h as usize {
            let mut planes = vec![0u8; row_f * 4];
            for c in 0..row_f {
                let be = expected[r * row_f + c].to_be_bytes();
                planes[c] = be[0];
                planes[row_f + c] = be[1];
                planes[2 * row_f + c] = be[2];
                planes[3 * row_f + c] = be[3];
            }
            // Horizontal byte differencing across the entire 4*width row buffer (TIFF TN3 spec)
            let mut diff = vec![0u8; planes.len()];
            diff[0] = planes[0];
            for i in 1..planes.len() {
                diff[i] = planes[i].wrapping_sub(planes[i - 1]);
            }
            encoded.extend_from_slice(&diff);
        }

        let mut comp = zenflate::Compressor::new(zenflate::CompressionLevel::balanced());
        let mut compressed = vec![0u8; zenflate::Compressor::zlib_compress_bound(encoded.len())];
        let clen = comp
            .zlib_compress(&encoded, &mut compressed, how_far::Unstoppable)
            .unwrap();
        compressed.truncate(clen);

        // SampleFormat=3 (IEEE float), BitsPerSample=32, Compression=8 (Deflate), Predictor=3
        let dng = build_synthetic_bayer_dng(w, h, 32, 8, 3, &compressed, 3);
        let raw = parse_fixture(&dng, &DecodeLimits::default(), None).expect("float DNG parse");
        match raw.data {
            RawData::F32(actual) => {
                assert_eq!(actual.len(), expected.len());
                for (i, (&a, &e)) in actual.iter().zip(expected.iter()).enumerate() {
                    assert_eq!(
                        a.to_bits(),
                        e.to_bits(),
                        "0-bit float mismatch at sample {i}: got {a} vs expected {e}"
                    );
                }
            }
            _ => panic!("expected F32 raw data"),
        }
    }
}
