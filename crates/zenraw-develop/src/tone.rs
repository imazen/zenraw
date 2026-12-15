//! Tone mapping and SIMD display transfer encoding.
//!
//! - Uses **Fritsch-Carlson monotone cubic Hermite spline (PCHIP)** for embedded DNG
//!   `ProfileToneCurve` control points (guaranteed monotonic, overshoot-free).
//! - Uses Imazen's **`zentone`** (`AgX`, `FilmicSpline`, `HableFilmic`,
//!   `Narkowicz`).
//! - Uses Imazen's **`linear-srgb`** SIMD transfer functions for display encoding.

use alloc::vec::Vec;
use whereat::at;
use zenraw_parse::AllocPref;
use zentone::{AgxLook, FilmicSpline, FilmicSplineConfig, Primaries, ToneMap, ToneMapCurve};

use crate::error::{DevelopError, Result, alloc_zeroed};

/// Tone curve selection for display-referred development (`OutputMode::Develop*`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ToneCurveMode {
    /// Use embedded DNG `ProfileToneCurve` if present, else linearized `AgX` (default).
    #[default]
    Auto,
    /// Use embedded DNG `ProfileToneCurve` if present, else linear clip `[0, 1]`.
    ProfileOrLinear,
    /// AgX filmic tone mapper (natural highlight desaturation, default look).
    Agx,
    /// AgX punchy look.
    AgxPunchy,
    /// `zentone` calibrated filmic spline (smooth toe + shoulder).
    FilmicSpline,
    /// Hable filmic curve.
    Hable,
    /// Narkowicz ACES curve.
    Aces,
    /// No tone curve (pure linear `[0, 1]` before sRGB OETF).
    None,
}

/// Apply the configured tone curve in-place to linear RGB `f32` (`width * height * 3`).
pub fn apply_tone_curve(
    rgb: &mut [f32],
    mode: ToneCurveMode,
    profile_tone_curve: Option<&[f32]>,
    luma_weights: [f32; 3],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let resolved = match mode {
        ToneCurveMode::Auto => {
            if let Some(pts) = profile_tone_curve
                && pts.len() >= 4
            {
                return apply_profile_curve_lut(rgb, pts, luma_weights, pulse);
            }
            ToneCurveMode::Agx
        }
        ToneCurveMode::ProfileOrLinear => {
            if let Some(pts) = profile_tone_curve
                && pts.len() >= 4
            {
                return apply_profile_curve_lut(rgb, pts, luma_weights, pulse);
            }
            ToneCurveMode::None
        }
        other => other,
    };

    let len = (rgb.len() / 3) * 3;
    let pixels: &mut [[f32; 3]] = bytemuck::cast_slice_mut(&mut rgb[..len]);
    match resolved {
        ToneCurveMode::None | ToneCurveMode::Auto | ToneCurveMode::ProfileOrLinear => {
            for chunk in pixels.chunks_mut(65_536) {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                for p in chunk.iter_mut() {
                    p[0] = p[0].clamp(0.0, 1.0);
                    p[1] = p[1].clamp(0.0, 1.0);
                    p[2] = p[2].clamp(0.0, 1.0);
                }
            }
        }
        ToneCurveMode::Agx => {
            let curve = ToneMapCurve::Agx(AgxLook::Default);
            for chunk in pixels.chunks_mut(65_536) {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                curve.map_strip(chunk);
            }
        }
        ToneCurveMode::AgxPunchy => {
            let curve = ToneMapCurve::Agx(AgxLook::Punchy);
            for chunk in pixels.chunks_mut(65_536) {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                curve.map_strip(chunk);
            }
        }
        ToneCurveMode::FilmicSpline => {
            let cfg = FilmicSplineConfig::default().with_white_point_source(2.5);
            let primaries = if (luma_weights[0] - 0.2627).abs() < 0.01 {
                Primaries::Bt2020
            } else if (luma_weights[0] - 0.2290).abs() < 0.01 {
                Primaries::DisplayP3
            } else {
                Primaries::Bt709
            };
            let curve = FilmicSpline::new(&cfg).with_primaries(primaries);
            for chunk in pixels.chunks_mut(65_536) {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                curve.map_strip(chunk);
            }
        }
        ToneCurveMode::Hable => {
            let curve = ToneMapCurve::HableFilmic;
            for chunk in pixels.chunks_mut(65_536) {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                curve.map_strip(chunk);
            }
        }
        ToneCurveMode::Aces => {
            let curve = ToneMapCurve::Narkowicz;
            for chunk in pixels.chunks_mut(65_536) {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                curve.map_strip(chunk);
            }
        }
    }

    Ok(())
}

/// Evaluate DNG `ProfileToneCurve` via 4097-entry Fritsch-Carlson PCHIP spline LUT.
fn apply_profile_curve_lut(
    rgb: &mut [f32],
    xy_pairs: &[f32],
    _luma_weights: [f32; 3],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let lut = build_pchip_lut(xy_pairs, 4096);
    if lut.len() < 2 {
        return Ok(());
    }
    let max_idx = (lut.len() - 1) as f32;
    let last = lut.len() - 1;

    for batch in rgb.chunks_mut(1 << 18) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        for v in batch.iter_mut() {
            let x = v.clamp(0.0, 1.0);
            let idx_f = x * max_idx;
            let idx = (idx_f as usize).min(last - 1);
            let frac = idx_f - idx as f32;
            *v = lut[idx] + (lut[idx + 1] - lut[idx]) * frac;
        }
    }
    Ok(())
}

/// Build a monotonic cubic Hermite (Fritsch-Carlson PCHIP) LUT of length `steps + 1`.
fn build_pchip_lut(xy_pairs: &[f32], steps: usize) -> Vec<f32> {
    let n = xy_pairs.len() / 2;
    let mut pts: Vec<(f64, f64)> = (0..n)
        .filter_map(|i| {
            let x = f64::from(xy_pairs[i * 2]);
            let y = f64::from(xy_pairs[i * 2 + 1]);
            (x.is_finite() && y.is_finite()).then_some((x, y))
        })
        .collect();
    if pts.len() < 2 {
        return Vec::new();
    }
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts.dedup_by(|a, b| (a.0 - b.0).abs() < 1e-9);
    let m = pts.len();
    if m < 2 {
        return Vec::new();
    }

    // Secant slopes
    let mut h = Vec::with_capacity(m - 1);
    let mut d = Vec::with_capacity(m - 1);
    for i in 0..(m - 1) {
        let hi = (pts[i + 1].0 - pts[i].0).max(1e-12);
        h.push(hi);
        d.push((pts[i + 1].1 - pts[i].1) / hi);
    }

    // Fritsch-Carlson weighted harmonic mean interior tangents
    let mut tangents = alloc::vec![0.0f64; m];
    tangents[0] = d[0];
    tangents[m - 1] = d[m - 2];
    for i in 1..(m - 1) {
        if d[i - 1] * d[i] <= 0.0 {
            tangents[i] = 0.0;
        } else {
            let w1 = 2.0 * h[i] + h[i - 1];
            let w2 = h[i] + 2.0 * h[i - 1];
            tangents[i] = (w1 + w2) / (w1 / d[i - 1] + w2 / d[i]);
        }
    }

    let mut lut = Vec::with_capacity(steps + 1);
    let mut seg = 0usize;
    for s in 0..=steps {
        let x = (s as f64) / (steps as f64);
        let y = if x <= pts[0].0 {
            pts[0].1
        } else if x >= pts[m - 1].0 {
            pts[m - 1].1
        } else {
            while seg + 1 < m - 1 && x > pts[seg + 1].0 {
                seg += 1;
            }
            let hi = h[seg];
            let t = ((x - pts[seg].0) / hi).clamp(0.0, 1.0);
            let t2 = t * t;
            let t3 = t2 * t;
            let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
            let h10 = t3 - 2.0 * t2 + t;
            let h01 = -2.0 * t3 + 3.0 * t2;
            let h11 = t3 - t2;
            h00 * pts[seg].1
                + h10 * hi * tangents[seg]
                + h01 * pts[seg + 1].1
                + h11 * hi * tangents[seg + 1]
        };
        lut.push((y as f32).clamp(0.0, 1.0));
    }
    lut
}

/// Encode linear `[0, 1]` `f32` samples to sRGB `u16` (`0..=65535`) via `linear-srgb` SIMD.
pub fn encode_linear_to_srgb_u16(
    linear: &[f32],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u16>> {
    let mut out: Vec<u16> = alloc_zeroed(alloc_pref, true, linear.len())?;
    for (src, dst) in linear.chunks(1 << 18).zip(out.chunks_mut(1 << 18)) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        linear_srgb::default::linear_to_srgb_u16_slice(src, dst);
    }
    Ok(out)
}

/// Encode linear `[0, 1]` `f32` samples to sRGB `u8` (`0..=255`) via `linear-srgb` SIMD.
pub fn encode_linear_to_srgb_u8(
    linear: &[f32],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = alloc_zeroed(alloc_pref, true, linear.len())?;
    for (src, dst) in linear.chunks(1 << 18).zip(out.chunks_mut(1 << 18)) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        linear_srgb::default::linear_to_srgb_u8_slice(src, dst);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midgray_stays_display_linear_without_double_gamma() {
        let luma = [0.2126, 0.7152, 0.0722];
        for mode in [ToneCurveMode::FilmicSpline, ToneCurveMode::Agx] {
            let mut px = [0.1845f32, 0.1845, 0.1845];
            apply_tone_curve(&mut px, mode, None, luma, &how_far::NoPulse).unwrap();
            for &c in &px {
                assert!(
                    (0.14..=0.28).contains(&c),
                    "tone curve {mode:?} must stay display-linear at 18.45% midgray (got {c}, double-gamma would be ~0.46-0.50)"
                );
            }
        }
    }
}
