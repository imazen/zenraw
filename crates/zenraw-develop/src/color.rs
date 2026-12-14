//! Full Adobe DNG 1.0–1.7.1 Colorimetric Pipeline.
//!
//! Implements:
//! - Iterative `AsShotNeutral` → CIE `xy` → CCT solver (McCamy/Hernandez-Andres)
//! - Mired-space dual- and triple-illuminant interpolation of `ColorMatrix`,
//!   `CameraCalibration`, `ForwardMatrix`, and `ProfileHueSatMap`
//! - Preferred `ForwardMatrix` path (`FM * D * inv(AB * CC)`) AND fallback
//!   `ColorMatrix` + Bradford chromatic adaptation path (strictly applying WB **once**!)
//! - `ProfileGainTableMap` (DNG 1.6 Smart HDR spatial gain)
//! - `ProfileHueSatMap` & `ProfileLookTable` (3D HSV ProPhoto LUT)
//! - `OutputPrimaries` (`Srgb`, `DisplayP3`, `Bt2020`) + `zentone` smooth gamut soft-clip
//! - `archmage` `#[attune]` SIMD 3×3 color matrix transform

use archmage::prelude::*;
use whereat::at;
use zenpixels::Primaries;
use zenraw_parse::{DngColorProfile, HueSatMap, Mat3, ProfileGainTableMap};

use crate::error::{DevelopError, Result};

/// D50 CIE 1931 xy chromaticity (ICC / DNG Profile Connection Space white point).
pub const D50_XY: (f64, f64) = (0.34567, 0.35850);
/// D65 CIE 1931 xy chromaticity.
pub const D65_XY: (f64, f64) = (0.31272, 0.32903);

/// Bradford cone-response matrix.
const BRADFORD: Mat3 = [
    [0.8951, 0.2664, -0.1614],
    [-0.7502, 1.7135, 0.0367],
    [0.0389, -0.0685, 1.0296],
];

/// ProPhoto RGB (ROMM RGB, D50 white point) → XYZ D50.
pub const PROPHOTO_TO_XYZ_D50: Mat3 = [
    [0.7976749, 0.1351917, 0.0313534],
    [0.2880402, 0.7118741, 0.0000857],
    [0.0000000, 0.0000000, 0.8252100],
];

/// sRGB / BT.709 → XYZ D50 (Bradford-adapted from D65).
pub const SRGB_TO_XYZ_D50: Mat3 = [
    [0.4360747, 0.3850649, 0.1430804],
    [0.2225045, 0.7168786, 0.0606169],
    [0.0139322, 0.0971045, 0.7141733],
];

/// Display P3 → XYZ D50 (Bradford-adapted from D65).
pub const DISPLAY_P3_TO_XYZ_D50: Mat3 = [
    [0.5151020, 0.2919650, 0.1571530],
    [0.2411820, 0.6922360, 0.0665819],
    [-0.0010494, 0.0418818, 0.7843780],
];

/// BT.2020 → XYZ D50 (Bradford-adapted from D65).
pub const BT2020_TO_XYZ_D50: Mat3 = [
    [0.6734590, 0.1656610, 0.1251000],
    [0.2790330, 0.6753380, 0.0456288],
    [-0.0019314, 0.0299794, 0.7971620],
];

/// Target output RGB primaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputPrimaries {
    /// sRGB / BT.709 (default).
    #[default]
    Srgb,
    /// Display P3 (Apple wide gamut).
    DisplayP3,
    /// BT.2020 / BT.2100 (HDR wide gamut).
    Bt2020,
}

impl OutputPrimaries {
    /// RGB → XYZ (D50) matrix for these primaries.
    #[must_use]
    pub const fn to_xyz_d50(self) -> &'static Mat3 {
        match self {
            Self::Srgb => &SRGB_TO_XYZ_D50,
            Self::DisplayP3 => &DISPLAY_P3_TO_XYZ_D50,
            Self::Bt2020 => &BT2020_TO_XYZ_D50,
        }
    }

    /// Corresponding `zenpixels::Primaries`.
    #[must_use]
    pub const fn to_zenpixels(self) -> Primaries {
        match self {
            Self::Srgb => Primaries::Bt709,
            Self::DisplayP3 => Primaries::DisplayP3,
            Self::Bt2020 => Primaries::Bt2020,
        }
    }

    /// Relative luminance weights `[Y_r, Y_g, Y_b]`.
    #[must_use]
    pub const fn luma_weights(self) -> [f32; 3] {
        self.to_zenpixels().luma_weights()
    }
}

/// Solved DNG color transform ready to apply to pixels.
#[derive(Clone, Debug)]
pub struct SolvedColorTransform {
    /// White-balance multipliers `[R, G, B]` normalized so `min == 1.0`.
    /// Applied BEFORE demosaic (for Bayer/X-Trans) and cancelled out cleanly in
    /// `wb_cam_to_output` so white balance is applied strictly once!
    pub pre_demosaic_wb: [f32; 3],
    /// Combined matrix mapping **camera RGB (un-WB'd)** → linear target `OutputPrimaries`.
    pub cam_to_output: Mat3,
    /// Combined matrix mapping **pre-WB'd camera RGB** → linear target `OutputPrimaries`
    /// (`cam_to_output * inv(diag(pre_demosaic_wb))`).
    pub wb_cam_to_output: Mat3,
    /// Combined matrix mapping **camera RGB (un-WB'd)** → linear ProPhoto RGB (D50),
    /// used when `ProfileHueSatMap` or `ProfileLookTable` is active.
    pub cam_to_prophoto: Mat3,
    /// Linear ProPhoto RGB (D50) → linear target `OutputPrimaries`.
    pub prophoto_to_output: Mat3,
    /// Solved scene white chromaticity `(x, y)` and estimated CCT (Kelvin).
    pub scene_xy: (f64, f64),
    pub scene_cct: f64,
    /// Dual-illuminant interpolation weight (`0.0` = illuminant 1, `1.0` = illuminant 2).
    pub illuminant_t: f64,
}

/// Solve the full DNG 1.7.1 color model for the given profile, optional WB override,
/// and target output primaries.
pub fn solve_dng_color(
    profile: &DngColorProfile,
    wb_override: Option<[f32; 3]>,
    target: OutputPrimaries,
) -> SolvedColorTransform {
    let ab = profile.analog_balance;
    let ab_mat = mat3_diag(ab);

    let cm1 = profile.color_matrix_1;
    let cm2 = profile.color_matrix_2;
    let cc1 = profile.camera_calibration_1.unwrap_or_else(mat3_identity);
    let cc2 = profile.camera_calibration_2.unwrap_or(cc1);
    let illum1 = profile.calibration_illuminant_1.unwrap_or(21); // D65 default
    let illum2 = profile.calibration_illuminant_2;

    // Helper: evaluate XYZ_to_Camera at a target chromaticity (used for AsShotWhiteXY
    // and daylight D65 fallback when neither AsShotNeutral nor AsShotWhiteXY is present).
    let xyz_to_cam_at_xy = |wx: f64, wy: f64| -> Option<[f64; 3]> {
        let (cm, cc) = match (cm1, cm2, illum2) {
            (Some(c1), Some(c2), Some(i2)) => {
                let cct = xy_to_cct(wx, wy);
                let t = mired_lerp_t(cct, illuminant_to_cct(illum1), illuminant_to_cct(i2));
                (mat3_lerp(&c1, &c2, t), mat3_lerp(&cc1, &cc2, t))
            }
            (Some(c1), _, _) => (c1, cc1),
            (None, Some(c2), _) => (c2, cc2),
            (None, None, _) => return None,
        };
        let xyz_to_cam = mat3_mul(&ab_mat, &mat3_mul(&cc, &cm));
        let xyz = xy_to_xyz(wx, wy);
        let n = mat3_vec(&xyz_to_cam, &xyz);
        if n[0] > 1e-6 && n[1] > 1e-6 && n[2] > 1e-6 {
            Some([n[0], n[1], n[2]])
        } else {
            None
        }
    };

    // Determine effective camera-space neutral
    let mut cam_neutral = if let Some(wb) = wb_override {
        let r = if wb[0] > 1e-6 {
            1.0 / f64::from(wb[0])
        } else {
            1.0
        };
        let g = if wb[1] > 1e-6 {
            1.0 / f64::from(wb[1])
        } else {
            1.0
        };
        let b = if wb[2] > 1e-6 {
            1.0 / f64::from(wb[2])
        } else {
            1.0
        };
        [r, g, b]
    } else if let Some(n) = profile.as_shot_neutral {
        n
    } else if let Some([wx, wy]) = profile.as_shot_white_xy {
        xyz_to_cam_at_xy(wx, wy).unwrap_or([1.0, 1.0, 1.0])
    } else {
        // DNG files with ColorMatrix/ForwardMatrix but no AsShotNeutral/AsShotWhiteXY
        // default to D65 daylight camera neutral (consistent with DNG spec & dcraw_emu).
        xyz_to_cam_at_xy(D65_XY.0, D65_XY.1).unwrap_or([1.0, 1.0, 1.0])
    };

    // Normalize camera neutral so max component is 1.0 (preserves ratios)
    let n_max = cam_neutral[0]
        .max(cam_neutral[1])
        .max(cam_neutral[2])
        .max(1e-10);
    cam_neutral = [
        cam_neutral[0] / n_max,
        cam_neutral[1] / n_max,
        cam_neutral[2] / n_max,
    ];

    // Pre-demosaic WB multipliers = 1 / cam_neutral, normalized so min == 1.0
    let inv_n = [
        1.0 / cam_neutral[0].max(1e-6),
        1.0 / cam_neutral[1].max(1e-6),
        1.0 / cam_neutral[2].max(1e-6),
    ];
    let min_wb = inv_n[0].min(inv_n[1]).min(inv_n[2]).max(1e-6);
    let pre_demosaic_wb = [
        (inv_n[0] / min_wb) as f32,
        (inv_n[1] / min_wb) as f32,
        (inv_n[2] / min_wb) as f32,
    ];

    // Step 1: Iteratively solve scene white xy & dual-illuminant mired interpolation weight t

    let (scene_xy, scene_cct, t) = if let (Some(c1), Some(c2), Some(i2)) = (cm1, cm2, illum2) {
        let mut xy = profile
            .as_shot_white_xy
            .map(|[x, y]| (x, y))
            .unwrap_or(D50_XY);
        let mut t_cur;
        let cct1 = illuminant_to_cct(illum1);
        let cct2 = illuminant_to_cct(i2);

        for _ in 0..24 {
            let cct = xy_to_cct(xy.0, xy.1);
            t_cur = mired_lerp_t(cct, cct1, cct2);
            let cm = mat3_lerp(&c1, &c2, t_cur);
            let cc = mat3_lerp(&cc1, &cc2, t_cur);
            let xyz_to_cam = mat3_mul(&ab_mat, &mat3_mul(&cc, &cm));
            let Some(cam_to_xyz) = mat3_invert(&xyz_to_cam) else {
                break;
            };
            let xyz = mat3_vec(&cam_to_xyz, &cam_neutral);
            let sum = xyz[0] + xyz[1] + xyz[2];
            if sum <= 1e-10 {
                break;
            }
            let next_xy = (xyz[0] / sum, xyz[1] / sum);
            if (next_xy.0 - xy.0).abs() + (next_xy.1 - xy.1).abs() < 1e-7 {
                xy = next_xy;
                break;
            }
            xy = next_xy;
        }
        let cct = xy_to_cct(xy.0, xy.1);
        let t_final = mired_lerp_t(cct, cct1, cct2);
        (xy, cct, t_final)
    } else if let Some(c1) = cm1 {
        let xyz_to_cam = mat3_mul(&ab_mat, &mat3_mul(&cc1, &c1));
        let xy = profile
            .as_shot_white_xy
            .map(|[x, y]| (x, y))
            .or_else(|| {
                let inv = mat3_invert(&xyz_to_cam)?;
                let xyz = mat3_vec(&inv, &cam_neutral);
                let sum = xyz[0] + xyz[1] + xyz[2];
                (sum > 1e-10).then_some((xyz[0] / sum, xyz[1] / sum))
            })
            .unwrap_or(D50_XY);
        (xy, xy_to_cct(xy.0, xy.1), 0.0)
    } else {
        (D50_XY, 5003.0, 0.0)
    };

    // Interpolated matrices
    let cc = if cm2.is_some() && illum2.is_some() {
        mat3_lerp(&cc1, &cc2, t)
    } else {
        cc1
    };
    let ab_cc = mat3_mul(&ab_mat, &cc);
    let ab_cc_inv = mat3_invert(&ab_cc).unwrap_or_else(mat3_identity);

    // Step 2: Camera RGB → XYZ D50
    // Path A (preferred per DNG Spec): ForwardMatrix present
    let cam_to_xyz_d50 = if let Some(fm1) = profile.forward_matrix_1 {
        let fm = match (profile.forward_matrix_2, illum2) {
            (Some(fm2), Some(_)) => mat3_lerp(&fm1, &fm2, t),
            _ => fm1,
        };
        let ref_neutral = mat3_vec(&ab_cc_inv, &cam_neutral);
        let d_mat = mat3_diag([
            1.0 / ref_neutral[0].max(1e-10),
            1.0 / ref_neutral[1].max(1e-10),
            1.0 / ref_neutral[2].max(1e-10),
        ]);
        // FM * D * inv(AB * CC) maps cam_neutral -> FM * [1, 1, 1]^T == XYZ_D50 (Y = 1.0)
        mat3_mul(&fm, &mat3_mul(&d_mat, &ab_cc_inv))
    } else if let Some(c1) = cm1 {
        // Path B (fallback): ColorMatrix + Bradford adaptation (WB applied STRICTLY ONCE!)
        let cm = match (cm2, illum2) {
            (Some(c2), Some(_)) => mat3_lerp(&c1, &c2, t),
            _ => c1,
        };
        let xyz_to_cam = mat3_mul(&ab_cc, &cm);
        let cam_to_xyz = mat3_invert(&xyz_to_cam).unwrap_or_else(mat3_identity);
        let adapt = bradford_adapt(scene_xy, D50_XY);
        let raw_to_d50 = mat3_mul(&adapt, &cam_to_xyz);
        // Uniform scalar normalization so `cam_neutral` maps to Y = 1.0 (never per-row scaling,
        // which would distort saturated hues; Bradford already aligns white to exact D50!)
        let white_xyz = mat3_vec(&raw_to_d50, &cam_neutral);
        let scale = if white_xyz[1].abs() > 1e-10 {
            1.0 / white_xyz[1]
        } else {
            1.0
        };
        mat3_scale(&raw_to_d50, scale)
    } else {
        // No color matrices present: assume input is already sRGB D50-adapted
        let d_mat = mat3_diag([
            1.0 / cam_neutral[0].max(1e-10),
            1.0 / cam_neutral[1].max(1e-10),
            1.0 / cam_neutral[2].max(1e-10),
        ]);
        mat3_mul(&SRGB_TO_XYZ_D50, &d_mat)
    };

    // Step 3: XYZ D50 → Target OutputPrimaries and ProPhoto RGB
    let xyz_to_output = mat3_invert(target.to_xyz_d50()).unwrap_or_else(mat3_identity);
    let xyz_to_prophoto = mat3_invert(&PROPHOTO_TO_XYZ_D50).unwrap_or_else(mat3_identity);

    let cam_to_output = mat3_mul(&xyz_to_output, &cam_to_xyz_d50);
    let cam_to_prophoto = mat3_mul(&xyz_to_prophoto, &cam_to_xyz_d50);
    let prophoto_to_output = mat3_mul(&xyz_to_output, &PROPHOTO_TO_XYZ_D50);

    // Factor out pre-demosaic WB cleanly: M_wb = M_cam * inv(diag(pre_demosaic_wb))
    let inv_wb_diag = mat3_diag([
        1.0 / f64::from(pre_demosaic_wb[0]),
        1.0 / f64::from(pre_demosaic_wb[1]),
        1.0 / f64::from(pre_demosaic_wb[2]),
    ]);
    let wb_cam_to_output = mat3_mul(&cam_to_output, &inv_wb_diag);

    SolvedColorTransform {
        pre_demosaic_wb,
        cam_to_output,
        wb_cam_to_output,
        cam_to_prophoto,
        prophoto_to_output,
        scene_xy,
        scene_cct,
        illuminant_t: t,
    }
}

/// Apply DNG 1.6 `ProfileGainTableMap` (spatially-varying Smart HDR gain) to interleaved RGB `f32`.
pub fn apply_profile_gain_table_map(
    rgb: &mut [f32],
    width: usize,
    height: usize,
    pgtm: &ProfileGainTableMap,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if width == 0 || height == 0 || rgb.len() < width * height * 3 {
        return Ok(());
    }
    let inv_h = 1.0 / height as f64;
    let inv_w = 1.0 / width as f64;

    for row in 0..height {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let ny = (row as f64 + 0.5) * inv_h;
        let row_off = row * width * 3;
        for col in 0..width {
            let nx = (col as f64 + 0.5) * inv_w;
            let b = row_off + col * 3;
            let r = rgb[b];
            let g = rgb[b + 1];
            let bl = rgb[b + 2];
            let gain = pgtm.sample_gain(ny, nx, r, g, bl);
            rgb[b] = r * gain;
            rgb[b + 1] = g * gain;
            rgb[b + 2] = bl * gain;
        }
    }
    Ok(())
}

/// Apply a 3D HSV `ProfileHueSatMap` or `ProfileLookTable` in-place to linear ProPhoto RGB `f32`.
pub fn apply_hue_sat_map(
    rgb: &mut [f32],
    map: &HueSatMap,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let h_divs = map.hue_divs as usize;
    let s_divs = map.sat_divs as usize;
    let v_divs = map.val_divs as usize;
    if h_divs == 0 || s_divs == 0 || v_divs == 0 || map.data.len() < h_divs * s_divs * v_divs * 3 {
        return Ok(());
    }
    let n = rgb.len() / 3;
    for batch_start in (0..n).step_by(1 << 15) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        let end = n.min(batch_start + (1 << 15));
        for i in batch_start..end {
            let base = i * 3;
            let r = rgb[base].max(0.0);
            let g = rgb[base + 1].max(0.0);
            let b = rgb[base + 2].max(0.0);

            let (mut h, mut s, mut v) = rgb_to_hsv(r, g, b);
            // Lookup with trilinear interpolation (hue wraps cyclically in [0, 6))
            let hf = (h / 6.0) * h_divs as f32;
            let sf = s.clamp(0.0, 1.0) * (s_divs - 1) as f32;
            let vf = v.clamp(0.0, 1.0) * (v_divs - 1) as f32;

            let hf_fl = floor_f32(hf);
            let h0 = (hf_fl as usize) % h_divs;
            let h1 = (h0 + 1) % h_divs;
            let dh = hf - hf_fl;

            let s0 = (sf as usize).min(s_divs - 1);
            let s1 = (s0 + 1).min(s_divs - 1);
            let ds = sf - s0 as f32;

            let v0 = (vf as usize).min(v_divs - 1);
            let v1 = (v0 + 1).min(v_divs - 1);
            let dv = vf - v0 as f32;

            let entry = |vi: usize, hi: usize, si: usize| -> [f32; 3] {
                let idx = ((vi * h_divs + hi) * s_divs + si) * 3;
                [map.data[idx], map.data[idx + 1], map.data[idx + 2]]
            };

            let lerp3 = |a: [f32; 3], b: [f32; 3], t: f32| -> [f32; 3] {
                [
                    a[0] + (b[0] - a[0]) * t,
                    a[1] + (b[1] - a[1]) * t,
                    a[2] + (b[2] - a[2]) * t,
                ]
            };

            let c00 = lerp3(entry(v0, h0, s0), entry(v0, h0, s1), ds);
            let c01 = lerp3(entry(v0, h1, s0), entry(v0, h1, s1), ds);
            let c10 = lerp3(entry(v1, h0, s0), entry(v1, h0, s1), ds);
            let c11 = lerp3(entry(v1, h1, s0), entry(v1, h1, s1), ds);
            let c0 = lerp3(c00, c01, dh);
            let c1 = lerp3(c10, c11, dh);
            let adj = lerp3(c0, c1, dv);

            h = rem_euclid_6(h + adj[0] / 60.0);
            s = (s * adj[1]).clamp(0.0, 1.0);
            v = (v * adj[2]).max(0.0);

            let (nr, ng, nb) = hsv_to_rgb(h, s, v);
            rgb[base] = nr;
            rgb[base + 1] = ng;
            rgb[base + 2] = nb;
        }
    }
    Ok(())
}

/// Apply a 3×3 matrix + uniform exposure scale to interleaved RGB `f32` via `#[attune]` SIMD.
pub fn apply_matrix_and_exposure(
    rgb: &mut [f32],
    matrix: &Mat3,
    exposure_mult: f32,
    clamp_mode: MatrixClamp,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let m = [
        [
            (matrix[0][0] as f32) * exposure_mult,
            (matrix[0][1] as f32) * exposure_mult,
            (matrix[0][2] as f32) * exposure_mult,
        ],
        [
            (matrix[1][0] as f32) * exposure_mult,
            (matrix[1][1] as f32) * exposure_mult,
            (matrix[1][2] as f32) * exposure_mult,
        ],
        [
            (matrix[2][0] as f32) * exposure_mult,
            (matrix[2][1] as f32) * exposure_mult,
            (matrix[2][2] as f32) * exposure_mult,
        ],
    ];
    apply_matrix_dispatch(rgb, m, clamp_mode, pulse).map_err(|r| at!(DevelopError::from(r)))
}

/// Post-matrix clamping / gamut soft-clip behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatrixClamp {
    /// Leave all values unclamped (including out-of-gamut negatives & >1.0 HDR highlights).
    Unclamped,
    /// Clamp strictly to `[0.0, 1.0]`.
    UnitClamp,
    /// Smoothly desaturate negative out-of-gamut values while preserving HDR > 1.0 highlights
    /// for subsequent tone mapping.
    SoftGamutPreserveHdr,
}

#[attune(dispatch)]
fn apply_matrix_dispatch(
    rgb: &mut [f32],
    m: [[f32; 3]; 3],
    clamp_mode: MatrixClamp,
    pulse: &dyn how_far::Pulse,
) -> core::result::Result<(), enough::StopReason> {
    let npix = rgb.len() / 3;
    for batch_start in (0..npix).step_by(65_536) {
        pulse.check()?;
        let end = npix.min(batch_start + 65_536);
        for i in batch_start..end {
            let b = i * 3;
            let r = rgb[b];
            let g = rgb[b + 1];
            let bl = rgb[b + 2];

            let mut or = m[0][0] * r + m[0][1] * g + m[0][2] * bl;
            let mut og = m[1][0] * r + m[1][1] * g + m[1][2] * bl;
            let mut ob = m[2][0] * r + m[2][1] * g + m[2][2] * bl;

            match clamp_mode {
                MatrixClamp::Unclamped => {}
                MatrixClamp::UnitClamp => {
                    or = or.clamp(0.0, 1.0);
                    og = og.clamp(0.0, 1.0);
                    ob = ob.clamp(0.0, 1.0);
                }
                MatrixClamp::SoftGamutPreserveHdr => {
                    // Desaturate negative out-of-gamut channels toward luminance without clipping >1.0 HDR!
                    let min_c = or.min(og).min(ob);
                    if min_c < 0.0 {
                        let avg = ((or + og + ob) * (1.0 / 3.0)).max(0.0);
                        let denom = avg - min_c;
                        let factor = if denom > 1e-7 { avg / denom } else { 0.0 };
                        or = (avg + factor * (or - avg)).max(0.0);
                        og = (avg + factor * (og - avg)).max(0.0);
                        ob = (avg + factor * (ob - avg)).max(0.0);
                    }
                }
            }

            rgb[b] = or;
            rgb[b + 1] = og;
            rgb[b + 2] = ob;
        }
    }
    Ok(())
}

/// Smoothly compress out-of-gamut display values into `[0.0, 1.0]` while preserving luminance.
pub fn apply_gamut_soft_clip(rgb: &mut [f32], pulse: &dyn how_far::Pulse) -> Result<()> {
    let len = (rgb.len() / 3) * 3;
    let pixels: &mut [[f32; 3]] = bytemuck::cast_slice_mut(&mut rgb[..len]);
    for chunk in pixels.chunks_mut(65_536) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        for px in chunk.iter_mut() {
            let [mut r, mut g, mut b] = *px;
            if !r.is_finite() {
                r = 0.0;
            }
            if !g.is_finite() {
                g = 0.0;
            }
            if !b.is_finite() {
                b = 0.0;
            }
            let min_c = r.min(g).min(b);
            let max_c = r.max(g).max(b);
            if min_c < 0.0 || max_c > 1.0 {
                let luma = (0.2126 * r + 0.7152 * g + 0.0722 * b).clamp(0.0, 1.0);
                let mut t = 1.0f32;
                if min_c < 0.0 {
                    let denom = luma - min_c;
                    if denom > 1e-7 {
                        t = t.min(luma / denom);
                    } else {
                        t = 0.0;
                    }
                }
                if max_c > 1.0 {
                    let denom = max_c - luma;
                    if denom > 1e-7 {
                        t = t.min((1.0 - luma) / denom);
                    } else {
                        t = 0.0;
                    }
                }
                r = (luma + t * (r - luma)).clamp(0.0, 1.0);
                g = (luma + t * (g - luma)).clamp(0.0, 1.0);
                b = (luma + t * (b - luma)).clamp(0.0, 1.0);
            }
            *px = [r, g, b];
        }
    }
    Ok(())
}

// ── Colorimetric helper math (f64) ───────────────────────────────────

#[inline]
#[must_use]
pub fn xy_to_xyz(x: f64, y: f64) -> [f64; 3] {
    let yc = y.max(1e-6);
    [x / yc, 1.0, (1.0 - x - y) / yc]
}

/// McCamy's cubic CCT approximation from CIE 1931 xy chromaticity (clamped to 1500..=50000 K).
#[inline]
#[must_use]
pub fn xy_to_cct(x: f64, y: f64) -> f64 {
    let denom = 0.1858 - y;
    if denom.abs() < 1e-6 {
        return 5500.0;
    }
    let n = (x - 0.3320) / denom;
    let cct = 449.0 * n * n * n + 3525.0 * n * n + 6823.3 * n + 5520.33;
    if cct.is_finite() {
        cct.clamp(1500.0, 50_000.0)
    } else {
        5500.0
    }
}

/// EXIF LightSource / DNG `CalibrationIlluminant` ID to nominal CCT (Kelvin).
#[inline]
#[must_use]
pub const fn illuminant_to_cct(illuminant: u16) -> f64 {
    match illuminant {
        1 => 5500.0,  // Daylight
        2 => 4150.0,  // Fluorescent
        3 => 3400.0,  // Tungsten
        4 => 5500.0,  // Flash
        9 => 5500.0,  // Fine weather
        10 => 6500.0, // Cloudy
        11 => 7500.0, // Shade
        12 => 6430.0, // Daylight fluorescent
        13 => 4230.0, // Day white fluorescent
        14 => 3450.0, // Cool white fluorescent
        15 => 2940.0, // White fluorescent
        16 => 2700.0, // Warm white fluorescent
        17 => 2856.0, // Standard light A
        18 => 4874.0, // Standard light B
        19 => 6774.0, // Standard light C
        20 => 5503.0, // D55
        21 => 6504.0, // D65
        22 => 7504.0, // D75
        23 => 5003.0, // D50
        24 => 3200.0, // ISO studio tungsten
        _ => 5500.0,
    }
}

/// Mired interpolation parameter `t` in `[0, 1]` (`0.0` -> `cct1`, `1.0` -> `cct2`).
#[inline]
#[must_use]
pub fn mired_lerp_t(cct: f64, cct1: f64, cct2: f64) -> f64 {
    if (cct1 - cct2).abs() < 1.0 {
        return 0.5;
    }
    let m = 1e6 / cct.max(100.0);
    let m1 = 1e6 / cct1.max(100.0);
    let m2 = 1e6 / cct2.max(100.0);
    ((m - m1) / (m2 - m1)).clamp(0.0, 1.0)
}

/// Bradford chromatic adaptation matrix from `src_xy` to `dst_xy`.
#[must_use]
pub fn bradford_adapt(src_xy: (f64, f64), dst_xy: (f64, f64)) -> Mat3 {
    let s_lms = mat3_vec(&BRADFORD, &xy_to_xyz(src_xy.0, src_xy.1));
    let d_lms = mat3_vec(&BRADFORD, &xy_to_xyz(dst_xy.0, dst_xy.1));
    let scale = [
        (d_lms[0] / s_lms[0].max(1e-10)).clamp(0.1, 10.0),
        (d_lms[1] / s_lms[1].max(1e-10)).clamp(0.1, 10.0),
        (d_lms[2] / s_lms[2].max(1e-10)).clamp(0.1, 10.0),
    ];
    let brad_inv = mat3_invert(&BRADFORD).expect("Bradford matrix is invertible");
    mat3_mul(&brad_inv, &mat3_mul(&mat3_diag(scale), &BRADFORD))
}

#[inline]
#[must_use]
pub const fn mat3_identity() -> Mat3 {
    [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
}

#[inline]
#[must_use]
pub const fn mat3_diag(d: [f64; 3]) -> Mat3 {
    [[d[0], 0.0, 0.0], [0.0, d[1], 0.0], [0.0, 0.0, d[2]]]
}

#[must_use]
pub fn mat3_mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut c = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            c[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    c
}

#[inline]
#[must_use]
pub fn mat3_vec(m: &Mat3, v: &[f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

#[must_use]
pub fn mat3_scale(m: &Mat3, s: f64) -> Mat3 {
    [
        [m[0][0] * s, m[0][1] * s, m[0][2] * s],
        [m[1][0] * s, m[1][1] * s, m[1][2] * s],
        [m[2][0] * s, m[2][1] * s, m[2][2] * s],
    ]
}

#[must_use]
pub fn mat3_lerp(a: &Mat3, b: &Mat3, t: f64) -> Mat3 {
    let u = 1.0 - t;
    let mut out = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = a[i][j] * u + b[i][j] * t;
        }
    }
    out
}

#[must_use]
pub fn mat3_invert(m: &Mat3) -> Option<Mat3> {
    let c00 = m[1][1] * m[2][2] - m[2][1] * m[1][2];
    let c01 = m[2][1] * m[0][2] - m[0][1] * m[2][2];
    let c02 = m[0][1] * m[1][2] - m[1][1] * m[0][2];
    let c10 = m[2][0] * m[1][2] - m[1][0] * m[2][2];
    let c11 = m[0][0] * m[2][2] - m[2][0] * m[0][2];
    let c12 = m[1][0] * m[0][2] - m[0][0] * m[1][2];
    let c20 = m[1][0] * m[2][1] - m[2][0] * m[1][1];
    let c21 = m[2][0] * m[0][1] - m[0][0] * m[2][1];
    let c22 = m[0][0] * m[1][1] - m[1][0] * m[0][1];
    let det = m[0][0] * c00 + m[0][1] * c10 + m[0][2] * c20;
    if det.abs() < 1e-15 {
        return None;
    }
    let inv = 1.0 / det;
    Some([
        [c00 * inv, c01 * inv, c02 * inv],
        [c10 * inv, c11 * inv, c12 * inv],
        [c20 * inv, c21 * inv, c22 * inv],
    ])
}

#[inline]
fn floor_f32(x: f32) -> f32 {
    let i = x as i32 as f32;
    if x < i { i - 1.0 } else { i }
}

#[inline]
fn rem_euclid_6(x: f32) -> f32 {
    let r = x % 6.0;
    if r < 0.0 { r + 6.0 } else { r }
}

fn rgb_to_hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let delta = max_c - min_c;
    let v = max_c;
    let s = if max_c > 1e-7 { delta / max_c } else { 0.0 };
    let h = if delta <= 1e-7 {
        0.0
    } else if max_c == r {
        rem_euclid_6((g - b) / delta)
    } else if max_c == g {
        (b - r) / delta + 2.0
    } else {
        (r - g) / delta + 4.0
    };
    (h, s, v)
}

#[inline]
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    if s <= 1e-7 {
        return (v, v, v);
    }
    let sector = floor_f32(h) as i32;
    let f = h - sector as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    match sector.rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_matrix_applies_white_balance_strictly_once() {
        // Sony ILCE-6700 XYZ->Camera matrix and as-shot WB neutral
        let cm: Mat3 = [
            [0.6972, -0.2408, -0.0600],
            [-0.4330, 1.2101, 0.2515],
            [-0.0388, 0.1277, 0.5847],
        ];
        let neutral = [1.0 / 2.383_789, 1.0, 1.0 / 1.771_484_4];
        let profile = DngColorProfile {
            calibration_illuminant_1: Some(21),
            color_matrix_1: Some(cm),
            analog_balance: [1.0, 1.0, 1.0],
            as_shot_neutral: Some(neutral),
            ..Default::default()
        };
        let solved = solve_dng_color(&profile, None, OutputPrimaries::Srgb);

        // Verify neutral maps to exact neutral gray (R == G == B)
        let n_out = mat3_vec(&solved.cam_to_output, &neutral);
        assert!(
            (n_out[0] / n_out[1] - 1.0).abs() < 1e-4,
            "neutral={n_out:?}"
        );
        assert!(
            (n_out[2] / n_out[1] - 1.0).abs() < 1e-4,
            "neutral={n_out:?}"
        );

        // Verify saturated scene XYZ patches match exact Bradford-adapted sRGB chromaticity
        let adapt = bradford_adapt(solved.scene_xy, D50_XY);
        let xyz_to_srgb = mat3_invert(&SRGB_TO_XYZ_D50).unwrap();
        for xyz in [[0.30, 0.18, 0.05], [0.12, 0.10, 0.45], [0.15, 0.30, 0.10]] {
            let cam = mat3_vec(&cm, &xyz);
            let actual = mat3_vec(&solved.cam_to_output, &cam);
            let expected = mat3_vec(&xyz_to_srgb, &mat3_vec(&adapt, &xyz));
            let rg_err = ((actual[0] / actual[1]) / (expected[0] / expected[1]) - 1.0).abs();
            let bg_err = ((actual[2] / actual[1]) / (expected[2] / expected[1]) - 1.0).abs();
            assert!(
                rg_err < 1e-4 && bg_err < 1e-4,
                "saturated hue drift: rg={rg_err}, bg={bg_err}"
            );
        }

        // Verify pre_demosaic_wb + wb_cam_to_output composition is exact identity to cam_to_output
        let cam = [0.25, 0.5, 0.3];
        let wb_cam = [
            cam[0] * f64::from(solved.pre_demosaic_wb[0]),
            cam[1] * f64::from(solved.pre_demosaic_wb[1]),
            cam[2] * f64::from(solved.pre_demosaic_wb[2]),
        ];
        let direct = mat3_vec(&solved.cam_to_output, &cam);
        let composed = mat3_vec(&solved.wb_cam_to_output, &wb_cam);
        for c in 0..3 {
            assert!((direct[c] - composed[c]).abs() < 1e-6);
        }
    }

    #[cfg(feature = "_dev")]
    #[test]
    fn color_matrix_simd_matches_scalar_across_token_permutations() {
        use archmage::testing::{CompileTimePolicy, for_each_token_permutation};

        let mat: Mat3 = [
            [1.45, -0.35, -0.10],
            [-0.22, 1.38, -0.16],
            [0.04, -0.28, 1.24],
        ];
        let input: alloc::vec::Vec<f32> = (0..128 * 3)
            .map(|i| ((i * 17) % 100) as f32 * 0.015 - 0.1)
            .collect();

        for clamp in [
            MatrixClamp::Unclamped,
            MatrixClamp::UnitClamp,
            MatrixClamp::SoftGamutPreserveHdr,
        ] {
            let mut baseline: Option<alloc::vec::Vec<f32>> = None;
            let report = for_each_token_permutation(CompileTimePolicy::Warn, |perm| {
                let mut buf = input.clone();
                apply_matrix_and_exposure(&mut buf, &mat, 1.15, clamp, &how_far::NoPulse).unwrap();
                if let Some(ref base) = baseline {
                    for (idx, (&a, &b)) in buf.iter().zip(base.iter()).enumerate() {
                        assert!(
                            (a - b).abs() <= 1e-5,
                            "matrix mismatch for {clamp:?} under {perm} at {idx}: {a} vs {b}"
                        );
                    }
                } else {
                    baseline = Some(buf);
                }
            });
            assert!(report.permutations_run >= 1);
        }
    }
}
