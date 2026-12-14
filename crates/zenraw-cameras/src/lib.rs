//! Camera metadata registry (`CameraDb` DI trait) and runtime Adobe `.dcp` reader.
//!
//! # Metadata Resolution
//! - DNG files are self-describing and need no external database.
//! - For vendor RAW formats, callers can:
//!   1. Rely on camera MakerNote/EXIF metadata extracted directly from the file,
//!   2. Use [`BuiltinCameraDb`] for empirical sensor geometry facts (e.g. CFA overrides),
//!   3. Load Adobe `.dcp` (DNG Camera Profile) files at runtime via [`parse_dcp`], or
//!   4. Inject any custom [`CameraDb`] implementation via Dependency Injection.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

whereat::define_at_crate_info!(path = "crates/zenraw-cameras/");

pub mod dcp;
pub mod lens;

pub use dcp::{DcpProfile, parse_dcp};
pub use lens::{DistortionModel, LensCorrection, TcaModel, VignetteModel};

use alloc::string::String;
use alloc::vec::Vec;
use zenraw_parse::{BlackLevelSpec, CfaPattern, DngColorProfile, Mat3, RawMetadata};

/// Camera identification query passed to a [`CameraDb`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraQuery<'a> {
    pub make: &'a str,
    pub model: &'a str,
    pub mode: Option<&'a str>,
    pub iso: Option<u32>,
    pub bit_depth: Option<u16>,
}

/// Optional camera-level calibration/geometry fallback data returned by a [`CameraDb`].
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct CameraSpec {
    pub canonical_make: String,
    pub canonical_model: String,
    pub cfa: Option<CfaPattern>,
    pub active_area: Option<[u32; 4]>,
    pub default_crop_origin: Option<[f64; 2]>,
    pub default_crop_size: Option<[f64; 2]>,
    pub black_level: Option<BlackLevelSpec>,
    pub white_level: Option<Vec<f64>>,
    pub color_matrix_1: Option<Mat3>,
    pub color_matrix_2: Option<Mat3>,
    pub forward_matrix_1: Option<Mat3>,
    pub forward_matrix_2: Option<Mat3>,
    pub illuminant_1: Option<u16>,
    pub illuminant_2: Option<u16>,
}

impl CameraSpec {
    /// Merge any missing color-profile fields from this spec into a [`DngColorProfile`].
    pub fn fill_missing_profile(&self, profile: &mut DngColorProfile) {
        if profile.color_matrix_1.is_none() {
            profile.color_matrix_1 = self.color_matrix_1;
            if profile.calibration_illuminant_1.is_none() {
                profile.calibration_illuminant_1 = self.illuminant_1;
            }
        }
        if profile.color_matrix_2.is_none() {
            profile.color_matrix_2 = self.color_matrix_2;
            if profile.calibration_illuminant_2.is_none() {
                profile.calibration_illuminant_2 = self.illuminant_2;
            }
        }
        if profile.forward_matrix_1.is_none() {
            profile.forward_matrix_1 = self.forward_matrix_1;
        }
        if profile.forward_matrix_2.is_none() {
            profile.forward_matrix_2 = self.forward_matrix_2;
        }
    }

    /// Merge missing camera metadata (CFA override for tagless formats like PEF,
    /// active area, black/white levels, and color matrices) into [`RawMetadata`].
    pub fn apply_missing_metadata(&self, meta: &mut RawMetadata) {
        if let Some(ref cfa) = self.cfa {
            meta.cfa = Some(cfa.clone());
        }
        if let Some(aa) = self.active_area
            && meta.active_area == [0, 0, meta.height, meta.width]
            && aa[2] <= meta.height
            && aa[3] <= meta.width
        {
            meta.active_area = aa;
        }
        if let Some(ref bl) = self.black_level
            && meta.black_level.levels.iter().all(|&v| v == 0.0)
        {
            meta.black_level = bl.clone();
        }
        if let Some(ref wl) = self.white_level
            && !wl.is_empty()
            && meta.white_level.is_empty()
        {
            meta.white_level = wl.clone();
        }
        self.fill_missing_profile(&mut meta.color_profile);
    }
}

/// Dependency-injected camera metadata provider.
///
/// Implement this trait to supply custom camera calibrations, runtime-loaded `.dcp`
/// profiles, or external user-managed camera tables.
pub trait CameraDb: Send + Sync {
    /// Look up fallback sensor geometry or color matrices for a camera.
    fn lookup(&self, query: &CameraQuery<'_>) -> Option<CameraSpec>;
}

/// Built-in camera database containing empirical sensor geometry facts.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinCameraDb;

impl CameraDb for BuiltinCameraDb {
    fn lookup(&self, query: &CameraQuery<'_>) -> Option<CameraSpec> {
        let make_up = query.make.trim();
        let model_up = query.model.trim();

        // Pentax PEF files omit TIFF tag 0x828E (CFAPattern); Sony-sensor Pentax K-5/K-3/K-30
        // bodies use BGGR rather than RGGB.
        if make_up.eq_ignore_ascii_case("PENTAX")
            || make_up.eq_ignore_ascii_case("PENTAX Corporation")
            || make_up.eq_ignore_ascii_case("RICOH IMAGING COMPANY, LTD.")
        {
            let is_bggr = model_up.contains("K-x")
                || model_up.contains("K-r")
                || model_up.contains("K-5")
                || model_up.contains("K-3")
                || model_up.contains("K-30")
                || model_up.contains("K-50")
                || model_up.contains("K-01")
                || model_up.contains("K-S1")
                || model_up.contains("K-S2")
                || model_up.contains("K-70")
                || model_up.contains("K-1");
            if is_bggr {
                return Some(CameraSpec {
                    canonical_make: String::from(make_up),
                    canonical_model: String::from(model_up),
                    cfa: CfaPattern::new(2, 2, alloc::vec![2, 1, 1, 0]).ok(),
                    ..CameraSpec::default()
                });
            }
        }

        // Olympus ORF files omit TIFF tag 0x828E (CFAPattern); most Olympus/OM System
        // bodies use RGGB, whereas the original E-M1 uses a BGGR sensor (empirically
        // verified directly against CC0 raw.pixls.us samples).
        if (make_up.contains("OLYMPUS") || make_up.contains("Olympus"))
            && model_up.eq_ignore_ascii_case("E-M1")
        {
            return Some(CameraSpec {
                canonical_make: String::from(make_up),
                canonical_model: String::from(model_up),
                cfa: CfaPattern::new(2, 2, alloc::vec![2, 1, 1, 0]).ok(),
                ..CameraSpec::default()
            });
        }

        None
    }
}
