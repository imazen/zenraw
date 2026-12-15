//! Photography-grade RAW development pipeline (`#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`).
//!
//! Full end-to-end processing order:
//! 1. Resource limit validation (`max_pixels`, `max_decode_bytes`)
//! 2. `OpcodeList1` (pre-linearization corrections, if present)
//! 3. `LinearizationTable` + per-CFA/DeltaH/V `BlackLevel` + `WhiteLevel` normalization
//! 4. `OpcodeList2` (`GainMap` lens shading, `FixVignetteRadial`, bad-pixel fixes, row/col ops)
//! 5. Pre-demosaic White Balance (for Bayer/X-Trans CFA sensors — prevents chromatic edge halos)
//! 6. Demosaic (`Rcd` default, `Bilinear`, X-Trans 5×5, or `LinearRaw` pass-through)
//! 7. `OpcodeList3` (post-demosaic opcodes)
//! 8. Highlight reconstruction (`Reconstruct`, `Clip`, `Unclip`)
//! 9. DNG 1.7.1 color science:
//!    - `ProfileGainTableMap` (DNG 1.6 Smart HDR spatially-varying gain)
//!    - Dual/triple-illuminant `ForwardMatrix` (preferred) or `ColorMatrix` + Bradford (single WB!)
//!    - Optional `ProfileHueSatMap` & `ProfileLookTable` (3D HSV ProPhoto LUT)
//!    - `BaselineExposure` + user `exposure_ev` (`2^EV`)
//!    - Target `OutputPrimaries` (`Srgb`, `DisplayP3`, `Bt2020`) + smooth gamut soft-clip
//! 10. Tone curve (`ProfileToneCurve` PCHIP spline or `zentone` AgX/Filmic/Hable/ACES) + `linear-srgb` transfer
//! 11. `ActiveArea` + `DefaultCrop` + EXIF Orientation (1–8)
//! 12. `zenpixels::PixelBuf` packaging with measured `ExactDepth` & `SampleClaims`!

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

whereat::define_at_crate_info!(path = "crates/zenraw-develop/");

pub mod color;
pub mod demosaic;
pub mod denoise;
pub mod error;
pub mod highlight;
pub mod normalize;
pub mod opcodes;
pub mod orient;
pub mod tone;

pub use color::{OutputPrimaries, SolvedColorTransform, solve_dng_color};
pub use demosaic::DemosaicMethod;
pub use denoise::DenoiseConfig;
pub use error::{DevelopError, Result};
pub use highlight::HighlightMode;
pub use tone::ToneCurveMode;

use alloc::format;
use whereat::{ResultAtExt, at};
use zenpixels::{ExactDepth, FloatClaims, PixelBuf, PixelFormat, SampleClaims};
use zenraw_parse::{AllocPref, RawData, RawImage, SensorLayout};

/// Output rendering mode for RAW development.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputMode {
    /// Display-ready 16-bit sRGB-encoded RGB (`RGB16_SRGB` in target primaries; default).
    #[default]
    Develop,
    /// Display-ready 8-bit sRGB-encoded RGB (`RGB8_SRGB` in target primaries).
    DevelopU8,
    /// Scene-referred linear `f32` RGB (`RGBF32_LINEAR` in target primaries), clamped to `[0, 1]`.
    Linear,
    /// Scene-referred linear `f32` RGB (`RGBF32_LINEAR` in target primaries), unclamped
    /// (preserves out-of-gamut negatives and HDR highlights `> 1.0`).
    LinearExtended,
    /// Raw camera-space linear `f32` RGB (`RGBF32_LINEAR`, primaries `Unknown`), no WB or color matrix.
    CameraRaw,
}

impl OutputMode {
    /// Target `zenpixels::PixelFormat` for this output mode and primaries.
    #[must_use]
    pub fn pixel_format(self, target: OutputPrimaries) -> PixelFormat {
        let prim = target.to_zenpixels();
        match self {
            Self::Develop => PixelFormat::RGB16_SRGB
                .with_primaries(prim)
                .unwrap_or(PixelFormat::RGB16_SRGB),
            Self::DevelopU8 => PixelFormat::RGB8_SRGB
                .with_primaries(prim)
                .unwrap_or(PixelFormat::RGB8_SRGB),
            Self::Linear | Self::LinearExtended => PixelFormat::RGBF32_LINEAR
                .with_primaries(prim)
                .unwrap_or(PixelFormat::RGBF32_LINEAR),
            Self::CameraRaw => PixelFormat::RGBF32_LINEAR
                .with_primaries(zenpixels::Primaries::Unknown)
                .unwrap_or(PixelFormat::RGBF32_LINEAR),
        }
    }
}

/// Configuration for the RAW development pipeline (private fields + builders).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DevelopConfig {
    demosaic: DemosaicMethod,
    output: OutputMode,
    target: OutputPrimaries,
    highlight: HighlightMode,
    denoise: DenoiseConfig,
    tone_curve: ToneCurveMode,
    exposure_ev: f32,
    apply_baseline_exposure: bool,
    apply_opcodes: bool,
    apply_gain_table_map: bool,
    apply_crop: bool,
    apply_orientation: bool,
    wb_override: Option<[f32; 3]>,
    max_pixels: u64,
    max_decode_bytes: u64,
    alloc_pref: AllocPref,
}

impl Default for DevelopConfig {
    fn default() -> Self {
        Self {
            demosaic: DemosaicMethod::default(),
            output: OutputMode::default(),
            target: OutputPrimaries::default(),
            highlight: HighlightMode::default(),
            denoise: DenoiseConfig::default(),
            tone_curve: ToneCurveMode::default(),
            exposure_ev: 0.0,
            apply_baseline_exposure: true,
            apply_opcodes: true,
            apply_gain_table_map: true,
            apply_crop: true,
            apply_orientation: true,
            wb_override: None,
            max_pixels: 200_000_000,
            max_decode_bytes: 1024 * 1024 * 1024,
            alloc_pref: AllocPref::CodecDefault,
        }
    }
}

impl DevelopConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Use highlight clipping and a linear tone response before the output transfer.
    ///
    /// This preset skips opponent-color reconstruction and tone curves, including
    /// an embedded DNG profile curve. Builders can override either choice.
    #[must_use]
    pub fn fast() -> Self {
        Self::new()
            .with_highlight_mode(HighlightMode::Clip)
            .with_tone_curve(ToneCurveMode::None)
    }

    #[must_use]
    pub fn with_demosaic(mut self, method: DemosaicMethod) -> Self {
        self.demosaic = method;
        self
    }

    #[must_use]
    pub fn with_output(mut self, mode: OutputMode) -> Self {
        self.output = mode;
        self
    }

    #[must_use]
    pub fn with_target(mut self, target: OutputPrimaries) -> Self {
        self.target = target;
        self
    }

    #[must_use]
    pub fn with_highlight_mode(mut self, mode: HighlightMode) -> Self {
        self.highlight = mode;
        self
    }

    #[must_use]
    pub fn with_denoise(mut self, denoise: DenoiseConfig) -> Self {
        self.denoise = denoise;
        self
    }

    #[must_use]
    pub fn with_tone_curve(mut self, mode: ToneCurveMode) -> Self {
        self.tone_curve = mode;
        self
    }

    #[must_use]
    pub fn with_exposure_ev(mut self, ev: f32) -> Self {
        self.exposure_ev = ev;
        self
    }

    #[must_use]
    pub fn with_baseline_exposure(mut self, apply: bool) -> Self {
        self.apply_baseline_exposure = apply;
        self
    }

    #[must_use]
    pub fn with_opcodes(mut self, apply: bool) -> Self {
        self.apply_opcodes = apply;
        self
    }

    #[must_use]
    pub fn with_gain_table_map(mut self, apply: bool) -> Self {
        self.apply_gain_table_map = apply;
        self
    }

    #[must_use]
    pub fn with_crop(mut self, apply: bool) -> Self {
        self.apply_crop = apply;
        self
    }

    #[must_use]
    pub fn with_orientation(mut self, apply: bool) -> Self {
        self.apply_orientation = apply;
        self
    }

    #[must_use]
    pub fn with_wb_override(mut self, wb: [f32; 3]) -> Self {
        self.wb_override = Some(wb);
        self
    }

    #[must_use]
    pub fn with_max_pixels(mut self, max_pixels: u64) -> Self {
        self.max_pixels = max_pixels;
        self
    }

    #[must_use]
    pub fn with_max_decode_bytes(mut self, bytes: u64) -> Self {
        self.max_decode_bytes = bytes;
        self
    }

    #[must_use]
    pub fn with_alloc_pref(mut self, pref: AllocPref) -> Self {
        self.alloc_pref = pref;
        self
    }

    // ── Accessors ────────────────────────────────────────────────────

    #[must_use]
    pub const fn demosaic(&self) -> DemosaicMethod {
        self.demosaic
    }

    #[must_use]
    pub const fn output(&self) -> OutputMode {
        self.output
    }

    #[must_use]
    pub const fn target(&self) -> OutputPrimaries {
        self.target
    }

    #[must_use]
    pub const fn highlight_mode(&self) -> HighlightMode {
        self.highlight
    }

    #[must_use]
    pub const fn denoise(&self) -> DenoiseConfig {
        self.denoise
    }

    #[must_use]
    pub const fn tone_curve(&self) -> ToneCurveMode {
        self.tone_curve
    }

    #[must_use]
    pub const fn exposure_ev(&self) -> f32 {
        self.exposure_ev
    }

    #[must_use]
    pub const fn apply_crop(&self) -> bool {
        self.apply_crop
    }

    #[must_use]
    pub const fn apply_orientation(&self) -> bool {
        self.apply_orientation
    }

    #[must_use]
    pub const fn wb_override(&self) -> Option<[f32; 3]> {
        self.wb_override
    }

    #[must_use]
    pub const fn max_pixels(&self) -> u64 {
        self.max_pixels
    }

    #[must_use]
    pub const fn max_decode_bytes(&self) -> u64 {
        self.max_decode_bytes
    }

    #[must_use]
    pub const fn alloc_pref(&self) -> AllocPref {
        self.alloc_pref
    }
}

/// Result of developing a [`RawImage`].
#[derive(Debug)]
pub struct DevelopOutput {
    pub pixels: PixelBuf,
    pub width: u32,
    pub height: u32,
    pub orientation_applied: bool,
    pub solved_color: SolvedColorTransform,
}

// Sensor storage remains live while development runs. Compare simultaneous
// allocations within each stage and take the maximum across stages.
fn peak_working_bytes(raw: &RawImage, config: &DevelopConfig, pixels: u64) -> u64 {
    use zenraw_parse::DngOpcode;

    let meta = &raw.metadata;
    let stored = match &raw.data {
        RawData::U16(samples) => (samples.capacity() as u64).saturating_mul(2),
        RawData::F32(samples) => (samples.capacity() as u64).saturating_mul(4),
        _ => u64::MAX,
    };
    let width = u64::from(meta.width);
    let plane = pixels.saturating_mul(4);
    let normalized = plane.saturating_mul(u64::from(meta.samples_per_pixel));
    let rgb = plane.saturating_mul(3);
    let cfa_scratch = match (meta.sensor_layout, config.demosaic) {
        (SensorLayout::Bayer, DemosaicMethod::Rcd | DemosaicMethod::Mlri) => {
            plane.saturating_mul(2).saturating_add(width * 64)
        }
        (SensorLayout::XTrans, DemosaicMethod::Rcd) => plane,
        (SensorLayout::XTrans, DemosaicMethod::Mlri) => plane
            .saturating_mul(2)
            .max(plane.saturating_add(width * 96)),
        _ => 0,
    };
    let shifted_cfa = meta
        .cfa
        .as_ref()
        .filter(|cfa| {
            meta.dng_version.is_some()
                && (!(meta.active_area[0] as usize).is_multiple_of(cfa.height())
                    || !(meta.active_area[1] as usize).is_multiple_of(cfa.width()))
        })
        .map_or(0, |cfa| cfa.colors().len() as u64);
    let mut working = normalized
        .saturating_add(rgb)
        .saturating_add(cfa_scratch)
        .saturating_add(shifted_cfa);

    let copies_sensor = config.apply_opcodes && !meta.opcode_list_1.is_empty();
    if copies_sensor {
        working = working.max(normalized.saturating_mul(3));
    }
    let warp = |entry: &zenraw_parse::OpcodeEntry| {
        matches!(
            entry.opcode,
            DngOpcode::WarpRectilinear { .. } | DngOpcode::WarpFisheye { .. }
        )
    };
    if config.apply_opcodes && meta.opcode_list_2.iter().any(warp) {
        working = working.max(normalized.saturating_mul(2));
    }

    let (crop_w, crop_h) = if config.apply_crop {
        meta.cropped_dimensions()
    } else {
        (meta.width, meta.height)
    };
    let cropped_pixels = u64::from(crop_w)
        .saturating_mul(u64::from(crop_h))
        .min(pixels);
    let cropped_rgb = cropped_pixels.saturating_mul(12);
    if cropped_pixels < pixels {
        working = working.max(rgb.saturating_add(cropped_rgb));
    }
    if config.apply_orientation && (5..=8).contains(&meta.orientation) {
        working = working.max(cropped_rgb.saturating_mul(2));
    }
    if config.apply_opcodes && meta.opcode_list_3.iter().any(warp) {
        working = working.max(rgb.saturating_mul(2));
    }
    if config.output != OutputMode::CameraRaw {
        if config.highlight == HighlightMode::Reconstruct {
            // Clip mask, two opponent planes, and old/new sparse index capacities.
            working = working.max(rgb.saturating_add(pixels.saturating_mul(21)));
        }
        if config.denoise.is_enabled() {
            working = working.max(rgb.saturating_mul(2).saturating_add(width * 32));
        }
    }
    let output_bytes = match config.output {
        OutputMode::Develop => cropped_pixels.saturating_mul(6),
        OutputMode::DevelopU8 => cropped_pixels.saturating_mul(3),
        _ => 0,
    };
    if output_bytes != 0
        && matches!(
            config.tone_curve,
            ToneCurveMode::Auto | ToneCurveMode::ProfileOrLinear
        )
        && let Some(points) = &meta.color_profile.profile_tone_curve
        && points.len() >= 4
    {
        // Spline points, sorting and slope workspace, then the 4097-entry LUT.
        let scratch = (points.len() as u64)
            .saturating_mul(32)
            .saturating_add(4097 * 4);
        working = working.max(cropped_rgb.saturating_add(scratch));
    }
    working = working.max(cropped_rgb.saturating_add(output_bytes.saturating_mul(2)));
    stored
        .saturating_add(meta.heap_bytes())
        .saturating_add(working)
}

/// Develop a parsed [`RawImage`] into a `zenpixels::PixelBuf`.
pub fn develop(
    raw: &RawImage,
    config: &DevelopConfig,
    pulse: Option<&dyn how_far::Pulse>,
) -> Result<DevelopOutput> {
    let pulse = pulse.unwrap_or(&how_far::NoPulse);
    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
    if pulse.may_report()
        && let Err(e) = pulse.set_total(how_far::Total::Exact(6))
    {
        pulse.record_issue(e);
    }

    if !config.exposure_ev.is_finite() {
        return Err(at!(DevelopError::InvalidParameters(
            "exposure_ev must be finite".into()
        )));
    }
    if let Some(wb) = config.wb_override
        && wb.iter().any(|&v| !v.is_finite() || v <= 0.0)
    {
        return Err(at!(DevelopError::InvalidParameters(
            "wb_override multipliers must be finite and positive".into()
        )));
    }

    let meta = &raw.metadata;
    if config.output != OutputMode::CameraRaw && meta.color_profile.hue_sat_map_2.is_some() {
        return Err(at!(DevelopError::UnsupportedFeature(
            "DNG second hue/saturation map".into()
        )));
    }
    let w = meta.width as usize;
    let h = meta.height as usize;
    let spp = usize::from(meta.samples_per_pixel);

    // Resource cap check BEFORE allocating RGB f32 working buffer
    let pixels_u64 = u64::from(meta.width)
        .checked_mul(u64::from(meta.height))
        .ok_or_else(|| at!(DevelopError::OutOfMemory("pixel count overflow".into())))?;
    if pixels_u64 > config.max_pixels {
        return Err(at!(DevelopError::LimitExceeded(format!(
            "image pixel count {pixels_u64} exceeds max_pixels {}",
            config.max_pixels
        ))));
    }
    let peak = peak_working_bytes(raw, config, pixels_u64);
    if peak > config.max_decode_bytes {
        return Err(at!(DevelopError::LimitExceeded(format!(
            "RAW development peak {peak} bytes exceeds max_decode_bytes {}",
            config.max_decode_bytes
        ))));
    }

    // Solve DNG 1.7.1 color model
    let solved = solve_dng_color(&meta.color_profile, config.wb_override, config.target);

    // Stage 1-2: Optional OpcodeList1 (pre-linearization) + LinearizationTable + BlackLevel/WhiteLevel normalization
    let preserve_upper = matches!(
        config.output,
        OutputMode::LinearExtended | OutputMode::CameraRaw
    ) || config.highlight == HighlightMode::Unclip;
    let mut sensor = if config.apply_opcodes && !meta.opcode_list_1.is_empty() {
        let patched_data =
            opcodes::apply_opcode_list_1(raw, &meta.opcode_list_1, config.alloc_pref, pulse)?;
        normalize::normalize_samples(
            &patched_data,
            meta,
            !preserve_upper,
            config.alloc_pref,
            pulse,
        )?
    } else {
        normalize::normalize_sensor(raw, !preserve_upper, config.alloc_pref, pulse)?
    };

    // Stage 3: DNG OpcodeList2 (GainMap, FixVignetteRadial, bad pixels, etc.) on linear sensor data
    if config.apply_opcodes && !meta.opcode_list_2.is_empty() {
        opcodes::apply_opcode_list(
            &mut sensor,
            w,
            h,
            spp,
            &meta.opcode_list_2,
            config.alloc_pref,
            pulse,
        )?;
    }
    pulse.advance(1);

    // Stage 4-5: Pre-demosaic WB (for CFA) + Demosaic -> interleaved RGB f32
    let is_cfa = matches!(
        meta.sensor_layout,
        SensorLayout::Bayer | SensorLayout::XTrans | SensorLayout::OtherCfa
    ) && spp == 1;

    let mut applied_pre_wb = false;
    let mut rgb = if is_cfa {
        let raw_cfa = meta.cfa.as_ref().ok_or_else(|| {
            at!(DevelopError::UnsupportedFeature(
                "CFA sensor has no CFA pattern description".into()
            ))
        })?;
        // Per DNG 1.7.1 spec, CFAPattern is anchored at the top-left corner of ActiveArea
        // (`active_area[0], active_area[1]`). Shift phase to full-sensor (0, 0) coordinates
        // when ActiveArea has an unaligned top/left offset (e.g. odd ActiveArea.top = 13).
        let shifted_cfa;
        let cfa = if meta.dng_version.is_some()
            && (!(meta.active_area[0] as usize).is_multiple_of(raw_cfa.height())
                || !(meta.active_area[1] as usize).is_multiple_of(raw_cfa.width()))
        {
            let ch = raw_cfa.height();
            let cw = raw_cfa.width();
            let dr = (ch - ((meta.active_area[0] as usize) % ch)) % ch;
            let dc = (cw - ((meta.active_area[1] as usize) % cw)) % cw;
            let mut shifted = alloc::vec![0u8; ch * cw];
            for r in 0..ch {
                for c in 0..cw {
                    shifted[r * cw + c] = raw_cfa.color_at((r + dr) % ch, (c + dc) % cw);
                }
            }
            shifted_cfa = zenraw_parse::CfaPattern::new(cw, ch, shifted).map_err(|_| {
                at!(DevelopError::UnsupportedFeature(
                    "invalid shifted CFA pattern".into()
                ))
            })?;
            &shifted_cfa
        } else {
            raw_cfa
        };
        // Apply WB BEFORE demosaic in non-CameraRaw modes so RCD/color-diff operates on
        // white-balanced channels (suppresses chromatic edge fringing).
        if config.output != OutputMode::CameraRaw {
            let wb = solved.pre_demosaic_wb;
            for row in 0..h {
                if (row & 63) == 0 {
                    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                }
                let row_off = row * w;
                for col in 0..w {
                    let ch = cfa.color_at(row, col) as usize;
                    if ch < 3 {
                        sensor[row_off + col] *= wb[ch];
                    }
                }
            }
            applied_pre_wb = true;
        }
        demosaic::demosaic_cfa(
            &sensor,
            w,
            h,
            cfa,
            config.demosaic,
            config.alloc_pref,
            pulse,
        )?
    } else {
        demosaic::extract_linear_rgb(&sensor, w, h, spp, config.alloc_pref, pulse)?
    };
    drop(sensor);
    pulse.advance(1);

    // Stage 6: OpcodeList3 (post-demosaic opcodes: WarpRectilinear, WarpFisheye, lateral CA, GainMap, etc.)
    if config.apply_opcodes && !meta.opcode_list_3.is_empty() {
        opcodes::apply_opcode_list(
            &mut rgb,
            w,
            h,
            3,
            &meta.opcode_list_3,
            config.alloc_pref,
            pulse,
        )?;
    }
    pulse.advance(1);

    // Stage 7-9: Highlight reconstruction + optional NoiseProfile denoise + DNG Color Pipeline
    if config.output != OutputMode::CameraRaw {
        // Highlight reconstruction on white-balanced camera RGB
        if applied_pre_wb {
            highlight::apply_highlights(
                &mut rgb,
                w,
                h,
                solved.pre_demosaic_wb,
                config.highlight,
                config.alloc_pref,
                pulse,
            )?;
        } else if config.highlight != HighlightMode::Unclip {
            // For LinearRaw (not pre-WB'd), sensor channels saturate at 1.0; apply WB then highlights
            let wb = solved.pre_demosaic_wb;
            let npix = w * h;
            for batch_start in (0..npix).step_by(65_536) {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                let end = npix.min(batch_start + 65_536);
                for i in batch_start..end {
                    let b = i * 3;
                    rgb[b] *= wb[0];
                    rgb[b + 1] *= wb[1];
                    rgb[b + 2] *= wb[2];
                }
            }
            applied_pre_wb = true;
            highlight::apply_highlights(
                &mut rgb,
                w,
                h,
                wb,
                config.highlight,
                config.alloc_pref,
                pulse,
            )?;
        }

        // Optional linear-domain NoiseProfile-driven À-Trous wavelet denoise
        if config.denoise.is_enabled() {
            denoise::apply_wavelet_denoise(
                &mut rgb,
                w,
                h,
                &meta.color_profile.noise_profile,
                config.denoise,
                config.alloc_pref,
                pulse,
            )?;
        }
        pulse.advance(1);

        // DNG 1.6 ProfileGainTableMap (Smart HDR spatially-varying gain)
        if config.apply_gain_table_map
            && let Some(ref pgtm) = meta.color_profile.gain_table_map
        {
            color::apply_profile_gain_table_map(&mut rgb, w, h, pgtm, pulse)?;
        }

        // Compute total linear exposure multiplier (2^(baseline_exposure + user_ev))
        let total_ev = if config.apply_baseline_exposure {
            meta.color_profile.baseline_exposure as f32 + config.exposure_ev
        } else {
            config.exposure_ev
        };
        // Avoid std-only f32::powf in no_std by using magemath / exp2
        let exp_mult = exp2_f32(total_ev);

        // If ProfileHueSatMap or ProfileLookTable is present, route through ProPhoto RGB (D50)
        let has_hsv_lut =
            meta.color_profile.hue_sat_map_1.is_some() || meta.color_profile.look_table.is_some();

        let mat = if applied_pre_wb {
            &solved.wb_cam_to_output
        } else {
            &solved.cam_to_output
        };

        if has_hsv_lut {
            let cam_to_pp = if applied_pre_wb {
                let inv_wb = color::mat3_diag([
                    1.0 / f64::from(solved.pre_demosaic_wb[0]),
                    1.0 / f64::from(solved.pre_demosaic_wb[1]),
                    1.0 / f64::from(solved.pre_demosaic_wb[2]),
                ]);
                color::mat3_mul(&solved.cam_to_prophoto, &inv_wb)
            } else {
                solved.cam_to_prophoto
            };
            color::apply_matrix_and_exposure(
                &mut rgb,
                &cam_to_pp,
                1.0,
                color::MatrixClamp::Unclamped,
                pulse,
            )?;
            if let Some(ref hsm) = meta.color_profile.hue_sat_map_1 {
                color::apply_hue_sat_map(&mut rgb, hsm, pulse)?;
            }
            if let Some(ref look) = meta.color_profile.look_table {
                color::apply_hue_sat_map(&mut rgb, look, pulse)?;
            }
            let clamp_mode = match config.output {
                OutputMode::Linear => color::MatrixClamp::UnitClamp,
                OutputMode::LinearExtended => color::MatrixClamp::Unclamped,
                OutputMode::Develop | OutputMode::DevelopU8 => {
                    color::MatrixClamp::SoftGamutPreserveHdr
                }
                OutputMode::CameraRaw => unreachable!(),
            };
            color::apply_matrix_and_exposure(
                &mut rgb,
                &solved.prophoto_to_output,
                exp_mult,
                clamp_mode,
                pulse,
            )?;
        } else {
            let clamp_mode = match config.output {
                OutputMode::Linear => color::MatrixClamp::UnitClamp,
                OutputMode::LinearExtended => color::MatrixClamp::Unclamped,
                OutputMode::Develop | OutputMode::DevelopU8 => {
                    color::MatrixClamp::SoftGamutPreserveHdr
                }
                OutputMode::CameraRaw => unreachable!(),
            };
            color::apply_matrix_and_exposure(&mut rgb, mat, exp_mult, clamp_mode, pulse)?;
        }

        // Stage 10: Tone curve & gamut soft-clip for display-referred output
        if matches!(config.output, OutputMode::Develop | OutputMode::DevelopU8) {
            tone::apply_tone_curve(
                &mut rgb,
                config.tone_curve,
                meta.color_profile.profile_tone_curve.as_deref(),
                config.target.luma_weights(),
                pulse,
            )?;
            color::apply_gamut_soft_clip(&mut rgb, pulse)?;
        }
        pulse.advance(1);
    } else {
        pulse.advance(2);
    }

    // Stage 11a: ActiveArea + DefaultCrop
    let (mut rgb, mut cur_w, mut cur_h) = if config.apply_crop {
        let [aa_top, aa_left, aa_bot, aa_right] = meta.active_area;
        let aa_w = aa_right.saturating_sub(aa_left) as usize;
        let aa_h = aa_bot.saturating_sub(aa_top) as usize;
        let cx = (meta.default_crop_origin[0].max(0.0) as usize).min(aa_w);
        let cy = (meta.default_crop_origin[1].max(0.0) as usize).min(aa_h);
        let cw = (meta.default_crop_size[0].max(0.0) as usize).min(aa_w.saturating_sub(cx));
        let ch = (meta.default_crop_size[1].max(0.0) as usize).min(aa_h.saturating_sub(cy));
        let x0 = aa_left as usize + cx;
        let y0 = aa_top as usize + cy;
        orient::crop_rgb_f32(rgb, w, h, x0, y0, cw, ch, config.alloc_pref, pulse)?
    } else {
        (rgb, w, h)
    };

    // Stage 11b: EXIF orientation
    let mut orientation_applied = false;
    if config.apply_orientation && meta.orientation > 1 && meta.orientation <= 8 {
        let (rotated, nw, nh) = orient::apply_orientation_rgb_f32(
            rgb,
            cur_w,
            cur_h,
            meta.orientation,
            config.alloc_pref,
            pulse,
        )?;
        rgb = rotated;
        cur_w = nw;
        cur_h = nh;
        orientation_applied = true;
    }

    // Stage 12: Package into zenpixels::PixelBuf with measured ExactDepth & SampleClaims
    let fmt = config.output.pixel_format(config.target);
    let out_w = cur_w as u32;
    let out_h = cur_h as u32;

    let pixels = match config.output {
        OutputMode::Develop => {
            let u16_samples = tone::encode_linear_to_srgb_u16(&rgb, config.alloc_pref, pulse)?;
            let mut buf = PixelBuf::from_samples(u16_samples, out_w, out_h, fmt)
                .map_err_at(DevelopError::from)?;
            let depth_claims = ExactDepth::measure(&buf.as_view())
                .map(SampleClaims::from_depth)
                .unwrap_or(SampleClaims::NONE)
                .with_all_opaque(true);
            buf.assume_claims(depth_claims);
            buf
        }
        OutputMode::DevelopU8 => {
            let u8_samples = tone::encode_linear_to_srgb_u8(&rgb, config.alloc_pref, pulse)?;
            let mut buf = PixelBuf::from_bytes(u8_samples, out_w, out_h, fmt)
                .map_err_at(DevelopError::from)?;
            let depth_claims = ExactDepth::measure(&buf.as_view())
                .map(SampleClaims::from_depth)
                .unwrap_or(SampleClaims::NONE)
                .with_all_opaque(true);
            buf.assume_claims(depth_claims);
            buf
        }
        OutputMode::Linear | OutputMode::LinearExtended | OutputMode::CameraRaw => {
            // Float modes intentionally carry FloatClaims (no integer ExactDepth statement)
            let float_claims = SampleClaims::from_float(FloatClaims::measure_f32_slice(&rgb))
                .with_all_opaque(true);
            let mut buf =
                PixelBuf::from_samples(rgb, out_w, out_h, fmt).map_err_at(DevelopError::from)?;
            buf.assume_claims(float_claims);
            buf
        }
    };

    pulse.advance(1);
    Ok(DevelopOutput {
        pixels,
        width: out_w,
        height: out_h,
        orientation_applied,
        solved_color: solved,
    })
}

/// Pure `no_std` `2^x` for exposure EV (`-20..=+20` stops) using exact `exp2` decomposition.
#[inline]
fn exp2_f32(ev: f32) -> f32 {
    if ev == 0.0 {
        return 1.0;
    }
    let clamped = ev.clamp(-30.0, 30.0);
    // Split ev = k + f, k integer, f in [-0.5, 0.5]
    let k = if clamped >= 0.0 {
        (clamped + 0.5) as i32
    } else {
        (clamped - 0.5) as i32
    };
    let f = clamped - (k as f32);
    // Degree-5 minimax polynomial for 2^f on [-0.5, 0.5] (< 1e-6 rel error)
    let ln2 = core::f32::consts::LN_2;
    let x = f * ln2;
    let p = 1.0 + x * (1.0 + x * (0.5 + x * (1.0 / 6.0 + x * (1.0 / 24.0 + x * (1.0 / 120.0)))));
    let pow2k = f32::from_bits(((k + 127) as u32) << 23);
    pow2k * p
}
