//! Opponent-color highlight reconstruction & inpainting for clipped sensor channels.
//!
//! When one or two channels saturate at the sensor white level while the remaining
//! Channel(s) still hold detail, naive white-balance multiplication produces harsh
//! Magenta or cyan color casts. This module provides selectable policies:
//! - [`HighlightMode::Clip`]: clamp channels at the common white-balanced ceiling `min(wb)`.
//! - [`HighlightMode::Unclip`]: leave white-balanced values unclamped (preserves HDR range).
//! - [`HighlightMode::Reconstruct`]: opponent-color (`Y, C1, C2`) guided
//!   highlight inpainting that diffuses reliable chromaticity from unclipped neighbors
//!   into partially clipped highlight lobes, reconstructs clipped luminance from the
//!   remaining unclipped channel(s), and smoothly rolls fully clipped cores to neutral white!
//!
//! Zero-overhead fast path when no pixels exceed `min_clip`. `#![no_std]` + `alloc`,
//! `#![forbid(unsafe_code)]`, fallible allocations, cooperative `how_far::Pulse` cancellation.

use alloc::vec::Vec;
use archmage::prelude::*;
use whereat::at;
use zenraw_parse::AllocPref;

use crate::error::{DevelopError, Result, alloc_zeroed};

/// Highlight handling policy for pixels where 1+ channels hit sensor saturation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HighlightMode {
    /// Recover clipped highlights via opponent-color chroma diffusion
    /// from unclipped surroundings + unclipped-channel luminance reconstruction (default).
    #[default]
    Reconstruct,
    /// Hard-clip white-balanced channels at `1.0` (eliminates magenta highlights
    /// at the cost of highlight detail above the lowest-WB channel ceiling).
    Clip,
    /// Preserve unclamped white-balanced values (best for `LinearExtended` HDR export).
    Unclip,
}

#[inline]
fn rgb_to_opp(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let y = (r + g + b) * (1.0 / 3.0);
    let c1 = (r - b) * 0.5;
    let c2 = (2.0 * g - r - b) * 0.25;
    (y, c1, c2)
}

#[inline]
fn opp_to_rgb(y: f32, c1: f32, c2: f32) -> (f32, f32, f32) {
    let g = y + (4.0 / 3.0) * c2;
    let r = y + c1 - (2.0 / 3.0) * c2;
    let b = y - c1 - (2.0 / 3.0) * c2;
    (r, g, b)
}

/// Apply highlight handling to white-balanced linear camera RGB (`[R, G, B]` interleaved).
///
/// `clip_levels` holds the post-white-balance saturation ceiling for each channel
/// (`wb[c]`, where sensor saturation before WB was `1.0`). When `wb` is normalized
/// so `min(wb) == 1.0`, the lowest channel clips at `1.0` and boosted channels (e.g.
/// red at `2.1`, blue at `1.6`) have higher ceilings (`[2.1, 1.0, 1.6]`).
pub fn apply_highlights(
    rgb: &mut [f32],
    width: usize,
    height: usize,
    clip_levels: [f32; 3],
    mode: HighlightMode,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let min_clip = clip_levels[0]
        .min(clip_levels[1])
        .min(clip_levels[2])
        .max(1e-6);

    match mode {
        HighlightMode::Unclip => Ok(()),
        HighlightMode::Clip => {
            for batch in rgb.chunks_mut(1 << 18) {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                for v in batch.iter_mut() {
                    *v = v.min(min_clip);
                }
            }
            Ok(())
        }
        HighlightMode::Reconstruct => {
            reconstruct_opponent_inpaint(rgb, width, height, clip_levels, alloc_pref, pulse)
        }
    }
}

fn reconstruct_opponent_inpaint(
    rgb: &mut [f32],
    width: usize,
    height: usize,
    clip_levels: [f32; 3],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let n = width.saturating_mul(height);
    if n == 0 || rgb.len() < n * 3 {
        return Ok(());
    }

    let min_clip = clip_levels[0]
        .min(clip_levels[1])
        .min(clip_levels[2])
        .max(1e-6);
    let max_clip = clip_levels[0].max(clip_levels[1]).max(clip_levels[2]);
    let span = (max_clip - min_clip).max(1e-4);

    let thr = [
        clip_levels[0] * 0.992,
        clip_levels[1] * 0.992,
        clip_levels[2] * 0.992,
    ];

    // Pass 0: Fast scan to see if ANY pixel exceeds `min_clip` (zero alloc on unclipped frames!)
    let mut any_over = false;
    for batch_start in (0..n).step_by(1 << 16) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        let end = n.min(batch_start + (1 << 16));
        for i in batch_start..end {
            let b = i * 3;
            if rgb[b] > min_clip || rgb[b + 1] > min_clip || rgb[b + 2] > min_clip {
                any_over = true;
                break;
            }
        }
        if any_over {
            break;
        }
    }
    if !any_over {
        return Ok(());
    }

    // Build compact clip mask (`0` = clean, `1` = 1-2 channels clipped or >min_clip, `2` = all 3 clipped)
    // and collect indices of pixels needing opponent-chroma diffusion.
    let mut mask: Vec<u8> = alloc_zeroed(alloc_pref, true, n)?;
    let mut chroma: Vec<[f32; 2]> = alloc_zeroed(alloc_pref, true, n)?;
    let mut active_pixels: Vec<u32> = Vec::new();

    for batch_start in (0..n).step_by(1 << 16) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        let end = n.min(batch_start + (1 << 16));
        for i in batch_start..end {
            let b = i * 3;
            let r = rgb[b];
            let g = rgb[b + 1];
            let bl = rgb[b + 2];
            let (_, c1, c2) = rgb_to_opp(r, g, bl);

            let sat_r = r >= thr[0];
            let sat_g = g >= thr[1];
            let sat_b = bl >= thr[2];
            let sat_cnt = u8::from(sat_r) + u8::from(sat_g) + u8::from(sat_b);

            if sat_cnt == 0 && r.max(g).max(bl) <= min_clip {
                chroma[i] = [c1, c2];
            } else if sat_cnt == 3 {
                mask[i] = 2;
                active_pixels.push(i as u32);
            } else if sat_cnt > 0 {
                // At least one channel genuinely hit saturation -> its raw `(c1, c2)` is
                // magenta/cyan corrupted; seed at neutral `(0, 0)` so diffusion pulls ONLY
                // clean unclipped chromaticity inward from the surrounding boundary!
                mask[i] = 1;
                active_pixels.push(i as u32);
            } else {
                // Unclipped pixel above `min_clip` (e.g., bright warm/cool highlight where
                // boosted R/B is still below its own ceiling) -> keep authentic chroma!
                mask[i] = 0;
                chroma[i] = [c1, c2];
            }
        }
    }

    if active_pixels.is_empty() {
        return Ok(());
    }

    if width >= 3 && height >= 3 {
        attuned!(
            diffuse_chroma(width, height, &mask, &active_pixels, &mut chroma, pulse),
            [_v4_t(cfg(avx512)), _v3_t, _neon_t, _wasm128_t, _scalar_t]
        )?;
    }

    // Reconstruct clipped pixels from diffused opponent chroma `(C1, C2)` + unclipped channel luminance `Y`
    for batch in active_pixels.chunks(1 << 15) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        for &idx_u32 in batch {
            let i = idx_u32 as usize;
            let b = i * 3;
            let r = rgb[b];
            let g = rgb[b + 1];
            let bl = rgb[b + 2];

            let c_max = r.max(g).max(bl);
            let sat_r = r >= thr[0];
            let sat_g = g >= thr[1];
            let sat_b = bl >= thr[2];

            let [c1, c2] = chroma[i];
            if mask[i] == 2 {
                // All 3 channels clipped: smooth neutral rolloff preserving peak brightness
                let (nr, ng, nb) = opp_to_rgb(c_max, c1 * 0.2, c2 * 0.2);
                rgb[b] = nr.max(min_clip);
                rgb[b + 1] = ng.max(min_clip);
                rgb[b + 2] = nb.max(min_clip);
                continue;
            }

            let (orig_y, _, _) = rgb_to_opp(r, g, bl);

            // Estimate true luminance Y from the UNCLIPPED channel(s) plus diffused chroma!
            let mut y_sum = 0.0f32;
            let mut y_cnt = 0.0f32;
            if !sat_r {
                y_sum += r - c1 + (2.0 / 3.0) * c2;
                y_cnt += 1.0;
            }
            if !sat_g {
                y_sum += g - (4.0 / 3.0) * c2;
                y_cnt += 1.0;
            }
            if !sat_b {
                y_sum += bl + c1 + (2.0 / 3.0) * c2;
                y_cnt += 1.0;
            }

            let y_est = if y_cnt > 0.0 {
                (y_sum / y_cnt).max(orig_y).max(min_clip)
            } else {
                c_max
            };

            let (rec_r, rec_g, rec_b) = opp_to_rgb(y_est, c1, c2);
            // Clipped channel(s) take reconstructed value directly (never clamped back to magenta!);
            // unclipped channel(s) stay anchored to measured sensor data with smooth rolloff near full clip.
            let t = ((c_max - min_clip) / span).clamp(0.0, 1.0);
            let w_unclipped = 0.25 * t * t;
            rgb[b] = if sat_r {
                rec_r.max(r)
            } else {
                (r + (rec_r - r) * w_unclipped).max(0.0)
            };
            rgb[b + 1] = if sat_g {
                rec_g.max(g)
            } else {
                (g + (rec_g - g) * w_unclipped).max(0.0)
            };
            rgb[b + 2] = if sat_b {
                rec_b.max(bl)
            } else {
                (bl + (rec_b - bl) * w_unclipped).max(0.0)
            };
        }
    }

    Ok(())
}

/// Alternating Gauss-Seidel sweeps reuse just-updated neighbors. Pack the
/// independent chroma sums into lanes of a single pixel.
#[attune(_*_t, define(f32x4), +v4(cfg(avx512)))]
fn diffuse_chroma(
    token: Token,
    width: usize,
    height: usize,
    mask: &[u8],
    active: &[u32],
    chroma: &mut [[f32; 2]],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let len = active.len();
    for pass in 0..12 {
        let reverse = (pass & 1) != 0;
        let mut row_start = 0;
        let mut row_end = 0;
        let mut has_above = false;
        let mut has_below = false;
        for step in 0..len {
            if (step & ((1 << 15) - 1)) == 0 {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
            }
            let i = active[if reverse { len - 1 - step } else { step }] as usize;
            if i < row_start || i >= row_end {
                let row = i / width;
                row_start = row * width;
                row_end = row_start + width;
                has_above = row != 0;
                has_below = row + 1 < height;
            }

            let mut ws = if mask[i] == 2 { 0.35 } else { 0.0 };
            let mut sum = f32x4::zero_t(token);
            let mut accum = |neighbor: usize| {
                const WEIGHT: [f32; 4] = [3.0, 1.0, 0.25, 0.25];
                let weight = WEIGHT[usize::from(mask[neighbor] & 3)];
                let [c1, c2] = chroma[neighbor];
                let vector = f32x4::from_array_t(token, [c1, c2, 0.0, 0.0]);
                sum += f32x4::splat_t(token, weight) * vector;
                ws += weight;
            };
            // Keep the original top, bottom, left, right addition order.
            if has_above {
                accum(i - width);
            }
            if has_below {
                accum(i + width);
            }
            if i > row_start {
                accum(i - 1);
            }
            if i + 1 < row_end {
                accum(i + 1);
            }
            if ws > 0.0 {
                let [c1, c2, _, _] = (sum / f32x4::splat_t(token, ws)).to_array();
                chroma[i] = [c1, c2];
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffusion_tiers_preserve_scalar_sweep_bits() {
        // The dispatch permutation tests temporarily disable tokens process-wide.
        #[cfg(feature = "std")]
        let _guard = archmage::testing::lock_token_testing();
        let (w, h) = (13, 9);
        let mask: Vec<u8> = (0..w * h)
            .map(|i| {
                if i / w == 3 {
                    0
                } else {
                    ((i + i / 5) % 3) as u8
                }
            })
            .collect();
        let active: Vec<u32> = (0..w * h)
            .filter(|&i| mask[i] != 0)
            .map(|i| i as u32)
            .collect();
        let source: Vec<[f32; 2]> = (0..w * h)
            .map(|i| {
                [
                    (i as f32 - 67.0) * f32::from_bits(0x3b91_508f),
                    if i % 3 == 1 {
                        -0.0
                    } else {
                        (33.0 - i as f32) * 0.013
                    },
                ]
            })
            .collect();
        let mut expected = source.clone();
        for pass in 0..12 {
            for step in 0..active.len() {
                let i = active[if pass % 2 == 0 {
                    step
                } else {
                    active.len() - 1 - step
                }] as usize;
                let row = i / w;
                let col = i % w;
                let mut sum = [0.0f32; 2];
                let mut weights = if mask[i] == 2 { 0.35 } else { 0.0 };
                let neighbors = [
                    (row > 0).then(|| i - w),
                    (row + 1 < h).then_some(i + w),
                    (col > 0).then(|| i - 1),
                    (col + 1 < w).then_some(i + 1),
                ];
                for neighbor in neighbors.into_iter().flatten() {
                    let weight = [3.0, 1.0, 0.25][usize::from(mask[neighbor])];
                    sum[0] += weight * expected[neighbor][0];
                    sum[1] += weight * expected[neighbor][1];
                    weights += weight;
                }
                expected[i] = [sum[0] / weights, sum[1] / weights];
            }
        }
        let verify = |name, kernel: &dyn Fn(&mut [[f32; 2]]) -> Result<()>| {
            let mut result = source.clone();
            kernel(&mut result).unwrap();
            for (i, (actual, reference)) in result.into_iter().zip(&expected).enumerate() {
                assert_eq!(
                    actual.map(f32::to_bits),
                    reference.map(f32::to_bits),
                    "{name}, pixel {i}"
                );
            }
        };
        verify("scalar", &|chroma| {
            diffuse_chroma_scalar_t(ScalarToken, w, h, &mask, &active, chroma, &how_far::NoPulse)
        });
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = X64V3Token::summon() {
            verify("V3", &|chroma| {
                diffuse_chroma_v3_t(token, w, h, &mask, &active, chroma, &how_far::NoPulse)
            });
        }
        #[cfg(all(target_arch = "x86_64", feature = "avx512"))]
        if let Some(token) = X64V4Token::summon() {
            verify("V4", &|chroma| {
                diffuse_chroma_v4_t(token, w, h, &mask, &active, chroma, &how_far::NoPulse)
            });
        }
        #[cfg(target_arch = "aarch64")]
        verify("NEON", &|chroma| {
            diffuse_chroma_neon_t(
                NeonToken::summon().expect("NEON"),
                w,
                h,
                &mask,
                &active,
                chroma,
                &how_far::NoPulse,
            )
        });
        #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
        verify("WASM128", &|chroma| {
            diffuse_chroma_wasm128_t(
                Wasm128Token::summon().expect("WASM128"),
                w,
                h,
                &mask,
                &active,
                chroma,
                &how_far::NoPulse,
            )
        });
    }

    #[test]
    fn opponent_inpaint_eliminates_magenta_cast_and_preserves_unclipped_frames() {
        let (w, h) = (24, 24);
        let wb = [2.0f32, 1.0, 1.5];

        // 1. Unclipped image must be 100% bit-exact untouched
        let orig = alloc::vec![0.4f32; w * h * 3];
        let mut copy = orig.clone();
        apply_highlights(
            &mut copy,
            w,
            h,
            wb,
            HighlightMode::Reconstruct,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        assert_eq!(copy, orig);

        // 2. Warm sky gradient whose center clips G at 1.0 while R=1.6, B=1.1 (naive magenta cast!)
        let mut rgb = alloc::vec![0.0f32; w * h * 3];
        for r in 0..h {
            for c in 0..w {
                let dx = (c as f32 - 12.0) / 10.0;
                let dy = (r as f32 - 12.0) / 10.0;
                let dist = (dx * dx + dy * dy).min(1.0);
                // True warm scene color ratio R:G:B = 1.05 : 1.0 : 0.85, peaking at 1.6 in center
                let lum = 1.55 - 0.85 * dist;
                let o = (r * w + c) * 3;
                rgb[o] = (lum * 1.05).min(wb[0]);
                rgb[o + 1] = (lum * 1.0).min(wb[1]); // G clips at 1.0!
                rgb[o + 2] = (lum * 0.85).min(wb[2]);
            }
        }
        let center = (12 * w + 12) * 3;
        // Before reconstruction, G=1.0 while R=1.6275 and B=1.3175 -> strong magenta spike (G << R, B)!
        assert!(rgb[center + 1] <= 1.001 && rgb[center] > 1.5 && rgb[center + 2] > 1.25);

        apply_highlights(
            &mut rgb,
            w,
            h,
            wb,
            HighlightMode::Reconstruct,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();

        // After opponent reconstruction, G is recovered cleanly above 1.25 with warm R > G > B hue!
        let (cr, cg, cb) = (rgb[center], rgb[center + 1], rgb[center + 2]);
        assert!(
            cg > 1.25 && cr >= cg && cg >= cb,
            "expected recovered warm highlight without magenta cast, got RGB=({cr:.3},{cg:.3},{cb:.3})"
        );
    }
}
