//! `NoiseProfile`-driven undecimated À-Trous wavelet denoiser.
//!
//! Operates in-place in linear opponent-color space (`Y, C1, C2`) using a 2-level
//! Separable `B3` cubic B-spline À-Trous wavelet transform (`[1, 4, 6, 4, 1] / 16` at
//! Strides 1 & 2) with signal-dependent variance derived from DNG `NoiseProfile`
//! (`0xC761`, `Var(x) = S * x + O`) and non-negative Garrote detail shrinkage.
//!
//! Memory-lean design:
//! - Converts `rgb` to opponent `(Y, C1, C2)` **in-place** (zero extra 3-plane copy).
//! - Denoises `C1`, then `C2` (reading clean `Y` directly from `rgb[i * 3]`), then `Y`
//!   last, using a 5-row rolling ring buffer for the horizontal pass (`5 * width` floats).
//! - Peak scratch is only `3 * W * H * 4B` (down from `8 * W * H * 4B`).
//!
//! - Preserves sharp edges and mean luminance while strongly suppressing chroma blotches
//!   and fine shadow grain.
//! - Zero overhead when disabled (`DenoiseConfig::off()`, the default).
//! - `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`, fallible allocations,
//!   cooperative `how_far::Pulse` cancellation.

use alloc::vec::Vec;
use whereat::at;
use zenraw_parse::AllocPref;

use crate::error::{DevelopError, Result, alloc_zeroed};

/// Configuration for optional linear-domain wavelet denoising (private fields + builders).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct DenoiseConfig {
    enabled: bool,
    use_noise_profile: bool,
    luma_strength: f32,
    chroma_strength: f32,
    manual_sigma: f32,
}

impl Default for DenoiseConfig {
    fn default() -> Self {
        Self::off()
    }
}

impl DenoiseConfig {
    /// Disable denoising (default — zero overhead).
    #[must_use]
    pub const fn off() -> Self {
        Self {
            enabled: false,
            use_noise_profile: true,
            luma_strength: 0.0,
            chroma_strength: 0.0,
            manual_sigma: 0.0,
        }
    }

    /// Enable automatic `NoiseProfile`-driven denoising (uses DNG tag `0xC761` `(S, O)`
    /// variance model when present; gentle luma `0.45`, stronger chroma `1.45`).
    #[must_use]
    pub const fn auto() -> Self {
        Self {
            enabled: true,
            use_noise_profile: true,
            luma_strength: 0.45,
            chroma_strength: 1.45,
            manual_sigma: 0.0,
        }
    }

    /// Enable manual noise-floor denoising with explicit linear-domain standard deviation `sigma`
    /// (typical values: `0.002` low ISO, `0.008` medium ISO, `0.025` high ISO).
    #[must_use]
    pub const fn with_manual_sigma(sigma: f32) -> Self {
        Self {
            enabled: sigma > 0.0,
            use_noise_profile: false,
            luma_strength: 0.5,
            chroma_strength: 1.6,
            manual_sigma: if sigma > 0.0 { sigma } else { 0.0 },
        }
    }

    /// Scale luminance shrinkage threshold (`0.0` = chroma-only denoise, `1.0` = strong).
    #[must_use]
    pub const fn with_luma_strength(mut self, strength: f32) -> Self {
        self.luma_strength = if strength > 0.0 { strength } else { 0.0 };
        self
    }

    /// Scale chrominance shrinkage threshold (`0.0` = off, `1.5` = recommended, `3.0` = strong).
    #[must_use]
    pub const fn with_chroma_strength(mut self, strength: f32) -> Self {
        self.chroma_strength = if strength > 0.0 { strength } else { 0.0 };
        self
    }

    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled && (self.luma_strength > 0.0 || self.chroma_strength > 0.0)
    }

    #[must_use]
    pub const fn luma_strength(&self) -> f32 {
        self.luma_strength
    }

    #[must_use]
    pub const fn chroma_strength(&self) -> f32 {
        self.chroma_strength
    }
}

/// Pure `no_std` non-negative square root accurate to full `f32` precision.
#[inline]
fn sqrt_f32(x: f32) -> f32 {
    if x <= 0.0 || !x.is_finite() {
        return 0.0;
    }
    let mut y = f32::from_bits((x.to_bits() >> 1) + 0x1fc0_0000);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y
}

/// Non-negative Garrote shrinkage: zeroes noise below `thresh` while asymptotically
/// preserving large edge amplitudes (`shrink(d) -> d` as `|d| >> thresh`).
#[inline]
fn garrote_shrink(detail: f32, thresh: f32) -> f32 {
    if thresh <= 0.0 {
        return detail;
    }
    let ad = detail.abs();
    if ad <= thresh {
        0.0
    } else {
        let ratio = thresh / ad;
        detail * (1.0 - ratio * ratio)
    }
}

/// Compute one horizontal `B3` À-Trous row (`[1, 4, 6, 4, 1] / 16` at step `stride`).
#[inline]
fn blur_h_row(src: &[f32], dst: &mut [f32], width: usize, stride: usize) {
    let s2 = 2 * stride;
    for col in 0..width {
        let c_m2 = col.saturating_sub(s2);
        let c_m1 = col.saturating_sub(stride);
        let c_p1 = (col + stride).min(width - 1);
        let c_p2 = (col + s2).min(width - 1);
        dst[col] =
            (src[c_m2] + 4.0 * src[c_m1] + 6.0 * src[col] + 4.0 * src[c_p1] + src[c_p2]) * 0.0625;
    }
}

/// Apply 2-level separable `B3`-spline À-Trous wavelet denoising in-place to linear RGB `f32`.
pub fn apply_wavelet_denoise(
    rgb: &mut [f32],
    width: usize,
    height: usize,
    noise_profile: &[(f64, f64)],
    config: DenoiseConfig,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if !config.is_enabled() || width < 8 || height < 8 {
        return Ok(());
    }
    let n = width.saturating_mul(height);
    if rgb.len() < n * 3 {
        return Ok(());
    }

    // Resolve shot/read noise model `(s_shot, o_read)` from DNG NoiseProfile or manual sigma
    let (s_shot, o_read) = if config.use_noise_profile && !noise_profile.is_empty() {
        let mut s_sum = 0.0f64;
        let mut o_sum = 0.0f64;
        let mut cnt = 0.0f64;
        for &(s, o) in noise_profile {
            if s.is_finite() && o.is_finite() && (s > 0.0 || o > 0.0) {
                s_sum += s.max(0.0);
                o_sum += o.max(0.0);
                cnt += 1.0;
            }
        }
        if cnt > 0.0 {
            ((s_sum / cnt) as f32, (o_sum / cnt) as f32)
        } else if config.manual_sigma > 0.0 {
            (0.0, config.manual_sigma * config.manual_sigma)
        } else {
            return Ok(());
        }
    } else if config.manual_sigma > 0.0 {
        (0.0, config.manual_sigma * config.manual_sigma)
    } else {
        return Ok(());
    };

    if s_shot <= 0.0 && o_read <= 0.0 {
        return Ok(());
    }

    // Convert RGB -> orthonormal opponent (Y, C1, C2) IN-PLACE inside `rgb`!
    for batch_start in (0..n).step_by(1 << 16) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        let end = n.min(batch_start + (1 << 16));
        for i in batch_start..end {
            let b = i * 3;
            let r = rgb[b];
            let g = rgb[b + 1];
            let bl = rgb[b + 2];
            rgb[b] = (r + g + bl) * (1.0 / 3.0); // Y
            rgb[b + 1] = (r - bl) * 0.5; // C1
            rgb[b + 2] = (2.0 * g - r - bl) * 0.25; // C2
        }
    }

    // Only 3 single-channel planes + 9-row horizontal ring buffer (`O(width)`) total!
    let mut cur: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;
    let mut low: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;
    let mut accum: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;
    // Max stride is 2 -> 2 * stride = 4 rows above/below -> 9-row rolling ring covers [-4..=+4]
    let mut h_ring: [Vec<f32>; 9] = [
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
    ];

    // Exact 2D `B3` À-Trous white-noise detail standard-deviation factors at scales 0 (stride 1) & 1 (stride 2)
    const SCALE_SIGMA: [f32; 2] = [0.8908, 0.2007];
    const STRIDES: [usize; 2] = [1, 2];

    // Order: C1 (ch=1), C2 (ch=2), then Y (ch=0) LAST so `rgb[i * 3]` holds original clean Y
    // for signal-dependent variance `Var(y) = S * y + O` across all three channels!
    let channels: [(usize, f32, f32); 3] = [
        (1, config.chroma_strength, core::f32::consts::FRAC_1_SQRT_2),
        (2, config.chroma_strength, 0.612_372_46),
        (0, config.luma_strength, 0.577_350_26),
    ];

    for (ch, strength, opp_gain) in channels {
        if strength <= 0.0 {
            continue;
        }
        // Extract channel into `cur` and zero `accum`
        for i in 0..n {
            cur[i] = rgb[i * 3 + ch];
            accum[i] = 0.0;
        }

        for (scale_idx, &stride) in STRIDES.iter().enumerate() {
            let s2 = 2 * stride;
            let k_scale = strength * opp_gain * SCALE_SIGMA[scale_idx];

            // Prime rows `0..=s2` into `h_ring`
            for r in 0..=s2 {
                let rc = r.min(height - 1);
                blur_h_row(
                    &cur[rc * width..(rc + 1) * width],
                    &mut h_ring[r % 9],
                    width,
                    stride,
                );
            }

            let is_last = scale_idx + 1 == STRIDES.len();

            for row in 0..height {
                if (row & 63) == 0 {
                    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                }
                // Precompute horizontal blur for `row + s2` (if not already primed)
                let next_r = row + s2;
                if row > 0 && next_r < height {
                    blur_h_row(
                        &cur[next_r * width..(next_r + 1) * width],
                        &mut h_ring[next_r % 9],
                        width,
                        stride,
                    );
                }

                let rm2 = &h_ring[row.saturating_sub(s2) % 9];
                let rm1 = &h_ring[row.saturating_sub(stride) % 9];
                let r0 = &h_ring[row % 9];
                let rp1 = &h_ring[(row + stride).min(height - 1) % 9];
                let rp2 = &h_ring[(row + s2).min(height - 1) % 9];

                let row_off = row * width;
                for col in 0..width {
                    let i = row_off + col;
                    let smooth =
                        (rm2[col] + 4.0 * rm1[col] + 6.0 * r0[col] + 4.0 * rp1[col] + rp2[col])
                            * 0.0625;
                    let detail = cur[i] - smooth;
                    let y_pos = rgb[i * 3].max(0.0);
                    let sigma_px = sqrt_f32(s_shot * y_pos + o_read);
                    let shrunk = garrote_shrink(detail, k_scale * sigma_px);
                    if is_last {
                        // Write denoised channel directly back into `rgb` on final scale!
                        rgb[i * 3 + ch] = accum[i] + shrunk + smooth;
                    } else {
                        accum[i] += shrunk;
                        low[i] = smooth;
                    }
                }
            }

            if !is_last {
                core::mem::swap(&mut cur, &mut low);
            }
        }
    }

    // Convert denoised opponent (Y, C1, C2) back to linear RGB IN-PLACE!
    for batch_start in (0..n).step_by(1 << 16) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        let end = n.min(batch_start + (1 << 16));
        for i in batch_start..end {
            let b = i * 3;
            let y = rgb[b];
            let c1 = rgb[b + 1];
            let c2 = rgb[b + 2];
            rgb[b] = (y + c1 - (2.0 / 3.0) * c2).max(0.0);
            rgb[b + 1] = (y + (4.0 / 3.0) * c2).max(0.0);
            rgb[b + 2] = (y - c1 - (2.0 / 3.0) * c2).max(0.0);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_profile_wavelet_denoise_boosts_snr_and_preserves_edges() {
        let (w, h) = (48, 48);
        let mut clean = alloc::vec![0.0f32; w * h * 3];
        let mut noisy = alloc::vec![0.0f32; w * h * 3];
        let mut state = 0x1234_5678u32;
        let mut next_u = || -> f32 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            ((state >> 8) as f32) * (1.0 / 16_777_216.0) - 0.5
        };

        for r in 0..h {
            for c in 0..w {
                let base = if c < w / 2 {
                    [0.20f32, 0.22, 0.25]
                } else {
                    [0.65f32, 0.60, 0.55]
                };
                let o = (r * w + c) * 3;
                for ch in 0..3 {
                    clean[o + ch] = base[ch];
                    let noise = (next_u() + next_u() + next_u()) * 0.04;
                    noisy[o + ch] = (base[ch] + noise).max(0.0);
                }
            }
        }

        let mse = |a: &[f32], b: &[f32]| -> f64 {
            let mut s = 0.0f64;
            let mut cnt = 0usize;
            for r in 4..(h - 4) {
                for c in 4..(w - 4) {
                    let o = (r * w + c) * 3;
                    for ch in 0..3 {
                        let d = f64::from(a[o + ch] - b[o + ch]);
                        s += d * d;
                        cnt += 1;
                    }
                }
            }
            s / cnt as f64
        };

        let mse_before = mse(&noisy, &clean);
        let mut denoised = noisy.clone();
        apply_wavelet_denoise(
            &mut denoised,
            w,
            h,
            &[(0.0002, 0.0003)],
            DenoiseConfig::auto(),
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        let mse_after = mse(&denoised, &clean);
        assert!(
            mse_after < mse_before * 0.45,
            "NoiseProfile wavelet denoise should cut MSE > 2x: before={mse_before:.6} after={mse_after:.6}"
        );

        let left_y = denoised[(24 * w + 10) * 3 + 1];
        let right_y = denoised[(24 * w + 38) * 3 + 1];
        assert!(
            (left_y - 0.22).abs() < 0.03 && (right_y - 0.60).abs() < 0.03,
            "step levels distorted: left={left_y:.3} right={right_y:.3}"
        );
    }
}
