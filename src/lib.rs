//! Pure-Rust camera RAW/DNG decoder and photography development pipeline.
//!
//! - `#![no_std]` + `alloc` core (`std` and `deflate` enabled by default; `jpeg`, `jxl`, `nikon-he`, `zencodec`, `inventory` opt-in)
//! - `#![forbid(unsafe_code)]` across the entire workspace
//! - Pure in-process Rust with zero external C libraries or subprocess shelling out
//! - Cooperative cancellation & progress via [`how_far::Pulse`] / [`enough::Stop`]
//! - Location-traced errors via [`whereat::At`]
//! - Native [`zenpixels::PixelBuf`] output and optional [`zencodec`] 0.2 integration

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

whereat::define_at_crate_info!();

mod error;
#[cfg(feature = "inventory")]
mod inventory;
#[cfg(feature = "zencodec")]
mod observation;
mod progress;
#[cfg(feature = "zencodec")]
mod zencodec_impl;

#[cfg(feature = "apple")]
pub mod apple {
    //! Apple APPLEDNG / AMPF HDR gain-map and `ProfileGainTableMap` helpers.
    pub use zenraw_parse::apple::{GainMapInfo, ProfileGainTableMap, extract_gain_map};
}

#[cfg(feature = "exif")]
pub mod exif {
    //! Pure-Rust EXIF/DNG metadata and embedded JPEG preview extraction.
    pub use zenraw_parse::exif::{ExifMetadata, extract_dng_preview, is_ampf, read_metadata};
}

#[cfg(feature = "xmp")]
pub mod xmp {
    //! `no_std + alloc` XMP packet locator and property helpers.
    pub use zenraw_parse::xmp::{extract_xmp, extract_xmp_range, get_xmp_property};
}

pub use error::{RawError, RawLimitKind, Result};
#[cfg(feature = "zencodec")]
pub use zencodec_impl::{DNG_FORMAT, RAW_FORMAT, RawDecoderConfig};

// Re-export clean public domain types from the modular workspace crates
// (never exposing archmage / magetypes / zenpixels-convert).
pub use zenraw_cameras::{
    BuiltinCameraDb, CameraDb, CameraQuery, CameraSpec, DcpProfile, parse_dcp,
};
pub use zenraw_develop::{
    DemosaicMethod, DenoiseConfig, DevelopConfig, HighlightMode, OutputMode, OutputPrimaries,
    ToneCurveMode,
};
pub use zenraw_parse::{
    AllocPref, CfaPattern, DecodeLimits, FileFormat, RawData, RawImage, RawMetadata, SensorLayout,
    classify,
};

use alloc::string::String;
use alloc::vec::Vec;
use whereat::{ResultAtExt, at, at_crate};
use zenpixels::PixelBuf;

/// Configuration for high-level [`decode()`] (private fields + builders).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct RawDecodeConfig {
    limits: DecodeLimits,
    develop: DevelopConfig,
    dcp: Option<DcpProfile>,
}

impl RawDecodeConfig {
    /// Create a default RAW decode configuration (`OutputMode::Develop`, `DemosaicMethod::Rcd`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Use the fast development preset with the default decode limits.
    ///
    /// See [`DevelopConfig::fast`] for the highlight and tone settings.
    #[must_use]
    pub fn fast() -> Self {
        Self {
            develop: DevelopConfig::fast(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_demosaic(mut self, method: DemosaicMethod) -> Self {
        self.develop = self.develop.with_demosaic(method);
        self
    }

    #[must_use]
    pub fn with_output(mut self, output: OutputMode) -> Self {
        self.develop = self.develop.with_output(output);
        self
    }

    #[must_use]
    pub fn with_target(mut self, target: OutputPrimaries) -> Self {
        self.develop = self.develop.with_target(target);
        self
    }

    #[must_use]
    pub fn with_highlight_mode(mut self, mode: HighlightMode) -> Self {
        self.develop = self.develop.with_highlight_mode(mode);
        self
    }

    #[must_use]
    pub fn with_denoise(mut self, denoise: DenoiseConfig) -> Self {
        self.develop = self.develop.with_denoise(denoise);
        self
    }

    #[must_use]
    pub fn with_tone_curve(mut self, mode: ToneCurveMode) -> Self {
        self.develop = self.develop.with_tone_curve(mode);
        self
    }

    #[must_use]
    pub fn with_exposure_ev(mut self, ev: f32) -> Self {
        self.develop = self.develop.with_exposure_ev(ev);
        self
    }

    #[must_use]
    pub fn with_baseline_exposure(mut self, apply: bool) -> Self {
        self.develop = self.develop.with_baseline_exposure(apply);
        self
    }

    #[must_use]
    pub fn with_opcodes(mut self, apply: bool) -> Self {
        self.develop = self.develop.with_opcodes(apply);
        self
    }

    #[must_use]
    pub fn with_crop(mut self, apply: bool) -> Self {
        self.develop = self.develop.with_crop(apply);
        self
    }

    #[must_use]
    pub fn with_orientation(mut self, apply: bool) -> Self {
        self.develop = self.develop.with_orientation(apply);
        self
    }

    #[must_use]
    pub fn with_wb(mut self, wb: [f32; 3]) -> Self {
        self.develop = self.develop.with_wb_override(wb);
        self
    }

    /// Attach a runtime-loaded Adobe `.dcp` camera profile ([`parse_dcp`]) to override
    /// or supply color matrices, hue/sat maps, and tone curves for non-DNG or custom workflows.
    #[must_use]
    pub fn with_dcp(mut self, profile: DcpProfile) -> Self {
        self.dcp = Some(profile);
        self
    }

    #[must_use]
    pub fn with_max_pixels(mut self, max_pixels: u64) -> Self {
        self.limits = self.limits.with_max_pixels(max_pixels);
        self.develop = self.develop.with_max_pixels(max_pixels);
        self
    }

    #[must_use]
    pub fn with_max_decode_bytes(mut self, max_bytes: u64) -> Self {
        self.limits = self.limits.with_max_memory_bytes(max_bytes);
        self.develop = self.develop.with_max_decode_bytes(max_bytes);
        self
    }

    #[must_use]
    pub fn with_max_input_bytes(mut self, max_bytes: u64) -> Self {
        self.limits = self.limits.with_max_input_bytes(max_bytes);
        self
    }

    #[must_use]
    pub fn with_limits(mut self, limits: DecodeLimits) -> Self {
        self.develop = self
            .develop
            .with_max_pixels(limits.max_pixels())
            .with_max_decode_bytes(limits.max_memory_bytes())
            .with_alloc_pref(limits.alloc_pref());
        self.limits = limits;
        self
    }

    #[must_use]
    pub fn with_alloc_pref(mut self, pref: AllocPref) -> Self {
        self.limits = self.limits.with_alloc_pref(pref);
        self.develop = self.develop.with_alloc_pref(pref);
        self
    }

    #[must_use]
    pub fn limits(&self) -> &DecodeLimits {
        &self.limits
    }

    #[must_use]
    pub fn develop_config(&self) -> &DevelopConfig {
        &self.develop
    }
}

/// Metadata summary returned by [`probe()`] and [`decode()`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RawInfo {
    width: u32,
    height: u32,
    sensor_width: u32,
    sensor_height: u32,
    cfa_pattern: String,
    sensor_layout: SensorLayout,
    orientation: u16,
    bit_depth: Option<u8>,
    make: String,
    model: String,
    is_dng: bool,
    baseline_exposure: f64,
    noise_profile: Vec<(f64, f64)>,
    xmp: Option<String>,
}

impl RawInfo {
    #[cfg(feature = "zencodec")]
    fn heap_bytes(&self) -> u64 {
        self.cfa_pattern.capacity() as u64
            + self.make.capacity() as u64
            + self.model.capacity() as u64
            + self.noise_profile.capacity() as u64 * 16
            + self.xmp.as_ref().map_or(0, |s| s.capacity() as u64)
    }

    pub(crate) fn from_metadata(meta: RawMetadata, apply_crop: bool, apply_orient: bool) -> Self {
        let (mut w, mut h) = if apply_crop {
            meta.cropped_dimensions()
        } else {
            (meta.width, meta.height)
        };
        let mut orient = meta.orientation;
        if apply_orient && (5..=8).contains(&orient) {
            core::mem::swap(&mut w, &mut h);
            orient = 1;
        } else if apply_orient {
            orient = 1;
        }
        Self {
            width: w,
            height: h,
            sensor_width: meta.width,
            sensor_height: meta.height,
            cfa_pattern: meta
                .cfa
                .as_ref()
                .map(CfaPattern::to_pattern_string)
                .unwrap_or_default(),
            sensor_layout: meta.sensor_layout,
            orientation: orient,
            bit_depth: u8::try_from(meta.bits_per_sample).ok(),
            make: meta.make,
            model: meta.model,
            is_dng: meta.dng_version.is_some(),
            baseline_exposure: meta.color_profile.baseline_exposure,
            noise_profile: meta.color_profile.noise_profile,
            xmp: meta.xmp,
        }
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn sensor_width(&self) -> u32 {
        self.sensor_width
    }

    #[must_use]
    pub const fn sensor_height(&self) -> u32 {
        self.sensor_height
    }

    #[must_use]
    pub fn cfa_pattern(&self) -> &str {
        &self.cfa_pattern
    }

    #[must_use]
    pub const fn sensor_layout(&self) -> SensorLayout {
        self.sensor_layout
    }

    #[must_use]
    pub const fn orientation(&self) -> u16 {
        self.orientation
    }

    #[must_use]
    pub const fn bit_depth(&self) -> Option<u8> {
        self.bit_depth
    }

    #[must_use]
    pub fn make(&self) -> &str {
        &self.make
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    pub const fn is_dng(&self) -> bool {
        self.is_dng
    }

    #[must_use]
    pub const fn baseline_exposure(&self) -> f64 {
        self.baseline_exposure
    }

    /// Per-channel DNG `NoiseProfile` (`0xC761`) `(shot_noise, read_noise)` pairs (`Var(x) = S*x + O`).
    #[must_use]
    pub fn noise_profile(&self) -> &[(f64, f64)] {
        &self.noise_profile
    }

    #[must_use]
    pub fn xmp(&self) -> Option<&str> {
        self.xmp.as_deref()
    }
}

/// Decoded and developed RAW/DNG image output.
#[derive(Debug)]
pub struct RawDecodeOutput {
    pixels: PixelBuf,
    info: RawInfo,
}

impl RawDecodeOutput {
    #[must_use]
    pub fn pixels(&self) -> &PixelBuf {
        &self.pixels
    }

    #[must_use]
    pub fn into_pixels(self) -> PixelBuf {
        self.pixels
    }

    #[must_use]
    pub fn info(&self) -> &RawInfo {
        &self.info
    }

    #[must_use]
    pub fn into_parts(self) -> (PixelBuf, RawInfo) {
        (self.pixels, self.info)
    }
}

/// Detect whether leading bytes look like a recognized RAW or DNG container.
#[must_use]
pub fn is_raw_file(data: &[u8]) -> bool {
    classify(data).is_raw()
}

/// Probe RAW/DNG metadata without decoding sensor pixels.
pub fn probe(data: &[u8], pulse: Option<&dyn how_far::Pulse>) -> Result<RawInfo> {
    probe_with_limits(data, &DecodeLimits::default(), pulse)
}

/// Probe with explicit resource limits.
pub fn probe_with_limits(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: Option<&dyn how_far::Pulse>,
) -> Result<RawInfo> {
    let mut seq = progress::Sequence::new(pulse.unwrap_or(&how_far::NoPulse), &["Probe RAW"]);
    let res = seq.run(|p| {
        progress::total(p, 1);
        let meta =
            at_crate!(zenraw_parse::probe(data, limits, Some(p))).map_err_at(RawError::from)?;
        p.advance(1);
        Ok(RawInfo::from_metadata(meta, true, false))
    });
    seq.complete(res)
}

/// Parse raw sensor pixels without running the development pipeline.
pub fn parse_raw(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: Option<&dyn how_far::Pulse>,
) -> Result<RawImage> {
    at_crate!(zenraw_parse::decode(data, limits, pulse)).map_err_at(RawError::from)
}

/// Decode and develop a RAW/DNG file into a [`zenpixels::PixelBuf`].
pub fn decode(
    data: &[u8],
    config: &RawDecodeConfig,
    pulse: Option<&dyn how_far::Pulse>,
) -> Result<RawDecodeOutput> {
    decode_with_db(data, config, &BuiltinCameraDb, pulse)
}

/// Decode and develop a RAW/DNG file with a custom [`CameraDb`] provider (DI).
pub fn decode_with_db(
    data: &[u8],
    config: &RawDecodeConfig,
    db: &dyn CameraDb,
    pulse: Option<&dyn how_far::Pulse>,
) -> Result<RawDecodeOutput> {
    let mut seq = progress::Sequence::new(
        pulse.unwrap_or(&how_far::NoPulse),
        &["Parse RAW sensor data", "Develop RAW pipeline"],
    );
    let res = seq.run(|p| {
        let mut raw = at_crate!(zenraw_parse::decode(data, &config.limits, Some(p)))
            .map_err_at(RawError::from)?;
        // Enrich missing metadata from injected CameraDb (no-op for self-describing DNGs)
        let query = CameraQuery {
            make: &raw.metadata.make,
            model: &raw.metadata.model,
            mode: None,
            iso: None,
            bit_depth: Some(raw.metadata.bits_per_sample),
        };
        if let Some(spec) = db.lookup(&query) {
            spec.apply_missing_metadata(&mut raw.metadata);
        }
        if let Some(ref dcp) = config.dcp {
            let sensor_bytes = match &raw.data {
                RawData::U16(samples) => samples.capacity() as u64 * 2,
                RawData::F32(samples) => samples.capacity() as u64 * 4,
                _ => u64::MAX,
            };
            let bytes = sensor_bytes
                .saturating_add(raw.metadata.heap_bytes())
                .saturating_add(dcp.color_profile.heap_bytes());
            if bytes > config.limits.max_memory_bytes() {
                return Err(at!(RawError::LimitExceeded(
                    RawLimitKind::Memory,
                    alloc::format!("RAW camera profile application needs {bytes} bytes")
                )));
            }
            dcp.apply_to(&mut raw.metadata.color_profile);
        }
        Ok(raw)
    });

    let raw = match res {
        Ok(r) => r,
        Err(e) => return seq.complete(Err(e)),
    };

    let dev_res = seq.run(|p| {
        let out = at_crate!(zenraw_develop::develop(&raw, &config.develop, Some(p)))
            .map_err_at(RawError::from)?;
        let info = RawInfo::from_metadata(
            raw.metadata,
            config.develop.apply_crop(),
            out.orientation_applied,
        );
        Ok(RawDecodeOutput {
            pixels: out.pixels,
            info,
        })
    });
    seq.complete(dev_res)
}

#[cfg(feature = "zencodec")]
pub(crate) fn probe_inner(
    data: &[u8],
    limits: &DecodeLimits,
    apply_crop: bool,
    pulse: &dyn how_far::Pulse,
) -> Result<RawInfo> {
    let meta =
        at_crate!(zenraw_parse::probe(data, limits, Some(pulse))).map_err_at(RawError::from)?;
    Ok(RawInfo::from_metadata(meta, apply_crop, false))
}
