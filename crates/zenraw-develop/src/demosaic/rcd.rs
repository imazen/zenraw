//! Ratio-Corrected Demosaicing (RCD) for 2×2 Bayer CFA sensors.
//!
//! Implemented from scratch directly from the 4-stage mathematical formulation:
//! 1. **Directional discrimination (H/V & diagonal P/Q):** local high-pass gradients
//!    across 1D neighborhoods averaged over 3×3 local windows to robustly distinguish
//!    horizontal, vertical, and diagonal edges without chromatic-aberration bias.
//! 2. **Bayer-balanced Low-Pass Filter (LPF):** symmetric 3×3 kernel (`0.25*C +
//!    0.125*cross + 0.0625*diag`) at R/B sites yielding phase-invariant local luminance.
//! 3. **Ratio-corrected Green reconstruction:** interpolates missing green at R/B
//!    sites using LPF-domain relative ratios `G_n * (1 + 0.5*(L_c - L_n) / (L_c + L_n + eps))`,
//!    blended by smoothed H/V directional weights (eliminating edge overshooting).
//! 4. **Color-difference Red/Blue reconstruction:** reconstructs opposite chroma (R at B,
//!    B at R) via diagonal P/Q color-difference blending `(C - G)`, then R & B at G sites
//!    via H/V color-difference blending.
//!
//! Optimized with:
//! - Rolling row-strip scratch buffers for `vh_raw` (3 rows) and `lpf` (5 rows), cutting
//!   working-set memory in half vs full-plane scratch (`2 * W * H * 4B` instead of `4 * W * H * 4B`)
//!   while keeping intermediate rows hot in L1/L2 cache.
//! - `archmage` `#[attune(_*_t, define(f32x8))]` SIMD horizontal passes across x86-64-v3,
//!   NEON, WASM128, and scalar.
//! - Pure safe Rust (`#![forbid(unsafe_code)]`), fallible allocations, and `how_far::Pulse`
//!   cancellation.

use alloc::vec::Vec;
use archmage::prelude::*;
use whereat::at;
use zenraw_parse::{AllocPref, CfaPattern};

use crate::demosaic::bilinear::{cross_avg, diag_avg, horiz_avg, vert_avg};
use crate::error::{DevelopError, Result, alloc_zeroed};

const R: u8 = 0;
const G: u8 = 1;
const B: u8 = 2;
const EPS: f32 = 1e-6;

/// SIMD kernel: compute raw H/V directional discriminator for one row (`col in 3..width-3`).
#[attune(_*_t, define(f32x8))]
#[allow(clippy::too_many_arguments)]
fn rcd_vh_raw_row_kernel(token: Token, rows: [&[f32]; 7], dst: &mut [f32], width: usize) {
    let [r_m3, r_m2, r_m1, r_0, r_p1, r_p2, r_p3] = rows;
    let three = f32x8::splat_t(token, 3.0);
    let two = f32x8::splat_t(token, 2.0);
    let scale1 = f32x8::splat_t(token, 0.0625);
    let eps = f32x8::splat_t(token, EPS);

    let mut col = 3usize;
    let end = width - 3;
    while col + 8 <= end {
        let c = f32x8::load_t(token, r_0[col..col + 8].try_into().unwrap());
        let ym1 = f32x8::load_t(token, r_m1[col..col + 8].try_into().unwrap());
        let yp1 = f32x8::load_t(token, r_p1[col..col + 8].try_into().unwrap());
        let ym2 = f32x8::load_t(token, r_m2[col..col + 8].try_into().unwrap());
        let yp2 = f32x8::load_t(token, r_p2[col..col + 8].try_into().unwrap());
        let ym3 = f32x8::load_t(token, r_m3[col..col + 8].try_into().unwrap());
        let yp3 = f32x8::load_t(token, r_p3[col..col + 8].try_into().unwrap());

        let v1 = three * (ym1 - yp1) + (yp3 - ym3);
        let v2 = two * c - ym2 - yp2;
        let v_stat = (v1 * v1) * scale1 + (v2 * v2);

        let xm1 = f32x8::load_t(token, r_0[col - 1..col + 7].try_into().unwrap());
        let xp1 = f32x8::load_t(token, r_0[col + 1..col + 9].try_into().unwrap());
        let xm2 = f32x8::load_t(token, r_0[col - 2..col + 6].try_into().unwrap());
        let xp2 = f32x8::load_t(token, r_0[col + 2..col + 10].try_into().unwrap());
        let xm3 = f32x8::load_t(token, r_0[col - 3..col + 5].try_into().unwrap());
        let xp3 = f32x8::load_t(token, r_0[col + 3..col + 11].try_into().unwrap());

        let h1 = three * (xm1 - xp1) + (xp3 - xm3);
        let h2 = two * c - xm2 - xp2;
        let h_stat = (h1 * h1) * scale1 + (h2 * h2);

        let w = v_stat / (v_stat + h_stat + eps);
        w.store((&mut dst[col..col + 8]).try_into().unwrap());
        col += 8;
    }
    while col < end {
        let c = r_0[col];
        let v1 = 3.0 * (r_m1[col] - r_p1[col]) + (r_p3[col] - r_m3[col]);
        let v2 = 2.0 * c - r_m2[col] - r_p2[col];
        let v_stat = (v1 * v1) * 0.0625 + (v2 * v2);
        let h1 = 3.0 * (r_0[col - 1] - r_0[col + 1]) + (r_0[col + 3] - r_0[col - 3]);
        let h2 = 2.0 * c - r_0[col - 2] - r_0[col + 2];
        let h_stat = (h1 * h1) * 0.0625 + (h2 * h2);
        dst[col] = v_stat / (v_stat + h_stat + EPS);
        col += 1;
    }
}

/// SIMD kernel: 3×3 Gaussian-like (`[1,2,1]/4 × [1,2,1]/4`) blur on three adjacent rows.
#[attune(_*_t, define(f32x8))]
fn blur_3x3_row_kernel(
    token: Token,
    prev: &[f32],
    curr: &[f32],
    next: &[f32],
    dst: &mut [f32],
    start: usize,
    end: usize,
) {
    let w_c = f32x8::splat_t(token, 0.25);
    let w_card = f32x8::splat_t(token, 0.125);
    let w_diag = f32x8::splat_t(token, 0.0625);

    let mut col = start;
    while col + 8 <= end {
        let c0 = f32x8::load_t(token, curr[col..col + 8].try_into().unwrap());
        let cl = f32x8::load_t(token, curr[col - 1..col + 7].try_into().unwrap());
        let cr = f32x8::load_t(token, curr[col + 1..col + 9].try_into().unwrap());
        let p0 = f32x8::load_t(token, prev[col..col + 8].try_into().unwrap());
        let pl = f32x8::load_t(token, prev[col - 1..col + 7].try_into().unwrap());
        let pr = f32x8::load_t(token, prev[col + 1..col + 9].try_into().unwrap());
        let n0 = f32x8::load_t(token, next[col..col + 8].try_into().unwrap());
        let nl = f32x8::load_t(token, next[col - 1..col + 7].try_into().unwrap());
        let nr = f32x8::load_t(token, next[col + 1..col + 9].try_into().unwrap());

        let out = w_c * c0 + w_card * (p0 + n0 + cl + cr) + w_diag * (pl + pr + nl + nr);
        out.store((&mut dst[col..col + 8]).try_into().unwrap());
        col += 8;
    }
    while col < end {
        dst[col] = 0.25 * curr[col]
            + 0.125 * (prev[col] + next[col] + curr[col - 1] + curr[col + 1])
            + 0.0625 * (prev[col - 1] + prev[col + 1] + next[col - 1] + next[col + 1]);
        col += 1;
    }
}

/// Demosaic a 2×2 Bayer CFA image using Ratio-Corrected Demosaicing.
pub fn demosaic_bayer_rcd(
    cfa_data: &[f32],
    width: usize,
    height: usize,
    cfa: &CfaPattern,
    rgb: &mut [f32],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    // Tiny images (< 10×10) cannot form the 9-pixel directional stencil -> bilinear
    if width < 10 || height < 10 {
        return crate::demosaic::bilinear::demosaic_bayer_bilinear(
            cfa_data, width, height, cfa, rgb, pulse,
        );
    }

    let n = width * height;
    let tile = [
        [cfa.color_at(0, 0), cfa.color_at(0, 1)],
        [cfa.color_at(1, 0), cfa.color_at(1, 1)],
    ];

    // Working planes (2 * n floats total instead of 4 * n, plus O(width) rolling ring buffers):
    // - `vh_dir`: smoothed horizontal interpolation weight in [0, 1]
    // - `green`: reconstructed full green plane
    let mut vh_dir: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;
    let mut green: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;

    // Copy measured green samples and bilinear-fill 4-pixel borders of `green`
    for row in 0..height {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let r_off = row * width;
        let is_border = row < 4 || row + 4 >= height;
        for col in 0..width {
            let color = tile[row & 1][col & 1];
            if color == G {
                green[r_off + col] = cfa_data[r_off + col];
            } else if is_border || col < 4 || col + 4 >= width {
                green[r_off + col] = cross_avg(cfa_data, width, height, row, col);
            }
        }
    }

    // ── Stage 1: Streaming H/V directional discriminator + 3×3 blur (3-row ring) ──
    let mut vh_ring: [Vec<f32>; 3] = [
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
    ];
    let compute_vh_row = |r: usize, dst: &mut [f32]| {
        let rm3 = &cfa_data[(r - 3) * width..(r - 2) * width];
        let rm2 = &cfa_data[(r - 2) * width..(r - 1) * width];
        let rm1 = &cfa_data[(r - 1) * width..r * width];
        let r0 = &cfa_data[r * width..(r + 1) * width];
        let rp1 = &cfa_data[(r + 1) * width..(r + 2) * width];
        let rp2 = &cfa_data[(r + 2) * width..(r + 3) * width];
        let rp3 = &cfa_data[(r + 3) * width..(r + 4) * width];
        attuned!(rcd_vh_raw_row_kernel(
            [rm3, rm2, rm1, r0, rp1, rp2, rp3],
            dst,
            width
        ));
    };

    // Prime rows 3 and 4 into ring slots 0 and 1
    compute_vh_row(3, &mut vh_ring[0]);
    compute_vh_row(4, &mut vh_ring[1]);

    for row in 4..(height - 4) {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        compute_vh_row(row + 1, &mut vh_ring[(row + 1) % 3]);
        let prev = &vh_ring[(row - 1) % 3];
        let curr = &vh_ring[row % 3];
        let next = &vh_ring[(row + 1) % 3];
        let dst = &mut vh_dir[row * width..(row + 1) * width];
        attuned!(blur_3x3_row_kernel(prev, curr, next, dst, 4, width - 4));
    }
    drop(vh_ring);

    // ── Stage 2 + 3: Streaming Bayer-balanced 3×3 LPF (5-row ring) + Ratio-corrected Green ──
    let mut lpf_ring: [Vec<f32>; 5] = [
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
    ];
    let compute_lpf_row = |r: usize, dst: &mut [f32]| {
        let prev = &cfa_data[(r - 1) * width..r * width];
        let curr = &cfa_data[r * width..(r + 1) * width];
        let next = &cfa_data[(r + 1) * width..(r + 2) * width];
        attuned!(blur_3x3_row_kernel(prev, curr, next, dst, 1, width - 1));
    };

    // Prime LPF rows 2, 3, 4, 5
    for r in 2..=5 {
        compute_lpf_row(r, &mut lpf_ring[r % 5]);
    }

    for row in 4..(height - 4) {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        // Compute row + 2 LPF (needed for vertical ratio at `row`)
        compute_lpf_row(row + 2, &mut lpf_ring[(row + 2) % 5]);

        let lpf_m2 = &lpf_ring[(row - 2) % 5];
        let lpf_0 = &lpf_ring[row % 5];
        let lpf_p2 = &lpf_ring[(row + 2) % 5];
        let r_off = row * width;

        // First R/B column in this row (start at col >= 4 matching non-G parity)
        let start_col = if tile[row & 1][4 & 1] == G { 5 } else { 4 };
        let mut col = start_col;
        while col < width - 4 {
            let i = r_off + col;
            let lc = lpf_0[col].max(0.0);

            // Vertical ratio-corrected estimate using LPF at (row-2, col) and (row+2, col)
            let ln = lpf_m2[col].max(0.0);
            let ls = lpf_p2[col].max(0.0);
            let gn = cfa_data[i - width];
            let gs = cfa_data[i + width];
            let ratio_n = (lc - ln) / (lc + ln + EPS);
            let ratio_s = (lc - ls) / (lc + ls + EPS);
            let gv = 0.5 * (gn * (1.0 + 0.5 * ratio_n) + gs * (1.0 + 0.5 * ratio_s));

            // Horizontal ratio-corrected estimate using LPF at (row, col-2) and (row, col+2)
            let lw = lpf_0[col - 2].max(0.0);
            let le = lpf_0[col + 2].max(0.0);
            let gw = cfa_data[i - 1];
            let ge = cfa_data[i + 1];
            let ratio_w = (lc - lw) / (lc + lw + EPS);
            let ratio_e = (lc - le) / (lc + le + EPS);
            let gh = 0.5 * (gw * (1.0 + 0.5 * ratio_w) + ge * (1.0 + 0.5 * ratio_e));

            // Blend along the dominant smooth direction
            let w_h = vh_dir[i];
            green[i] = (w_h * gh + (1.0 - w_h) * gv).max(0.0);
            col += 2;
        }
    }
    drop(lpf_ring);

    // Populate Green + measured R/B into `rgb`, plus bilinear fallback on 4-px borders
    for row in 0..height {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let is_border_row = row < 4 || row + 4 >= height;
        let r_row_has_red = tile[row & 1][0] == R || tile[row & 1][1] == R;
        for col in 0..width {
            let i = row * width + col;
            let o = i * 3;
            let color = tile[row & 1][col & 1];
            rgb[o + 1] = green[i];

            if is_border_row || col < 4 || col + 4 >= width {
                match color {
                    R => {
                        rgb[o] = cfa_data[i];
                        rgb[o + 2] = diag_avg(cfa_data, width, height, row, col);
                    }
                    B => {
                        rgb[o] = diag_avg(cfa_data, width, height, row, col);
                        rgb[o + 2] = cfa_data[i];
                    }
                    _ => {
                        let ha = horiz_avg(cfa_data, width, row, col);
                        let va = vert_avg(cfa_data, width, height, row, col);
                        if r_row_has_red {
                            rgb[o] = ha;
                            rgb[o + 2] = va;
                        } else {
                            rgb[o] = va;
                            rgb[o + 2] = ha;
                        }
                    }
                }
            } else if color == R {
                rgb[o] = cfa_data[i];
            } else if color == B {
                rgb[o + 2] = cfa_data[i];
            }
        }
    }

    // ── Stage 4a: Reconstruct opposite chroma (R at B sites, B at R sites) using P/Q diag ──
    for row in 4..(height - 4) {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let start_col = if tile[row & 1][4 & 1] == G { 5 } else { 4 };
        let opp_ch = if tile[row & 1][start_col & 1] == R {
            2usize
        } else {
            0usize
        };
        let r_off = row * width;
        let mut col = start_col;
        while col < width - 4 {
            let i = r_off + col;
            let nw = i - width - 1;
            let ne = i - width + 1;
            let sw = i + width - 1;
            let se = i + width + 1;

            let cd_nw = cfa_data[nw] - green[nw];
            let cd_ne = cfa_data[ne] - green[ne];
            let cd_sw = cfa_data[sw] - green[sw];
            let cd_se = cfa_data[se] - green[se];

            let p_grad = (cd_ne - cd_sw).abs() + (green[ne] - green[sw]).abs();
            let q_grad = (cd_nw - cd_se).abs() + (green[nw] - green[se]).abs();
            let p_var = p_grad * p_grad;
            let q_var = q_grad * q_grad;
            let pq_w = p_var / (p_var + q_var + EPS);

            let cd_p = 0.5 * (cd_ne + cd_sw);
            let cd_q = 0.5 * (cd_nw + cd_se);
            let cd = pq_w * cd_q + (1.0 - pq_w) * cd_p;

            rgb[i * 3 + opp_ch] = (green[i] + cd).max(0.0);
            col += 2;
        }
    }

    // ── Stage 4b: Reconstruct R and B at Green sites using H/V color differences ──
    for row in 4..(height - 4) {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let start_col = if tile[row & 1][4 & 1] == G { 4 } else { 5 };
        let r_off = row * width;
        let mut col = start_col;
        while col < width - 4 {
            let i = r_off + col;
            let g_c = green[i];
            let w_h = vh_dir[i];

            let n_idx = i - width;
            let s_idx = i + width;
            let w_idx = i - 1;
            let e_idx = i + 1;

            let gn = green[n_idx];
            let gs = green[s_idx];
            let gw = green[w_idx];
            let ge = green[e_idx];

            for ch in [0usize, 2usize] {
                let cd_h = 0.5 * ((rgb[w_idx * 3 + ch] - gw) + (rgb[e_idx * 3 + ch] - ge));
                let cd_v = 0.5 * ((rgb[n_idx * 3 + ch] - gn) + (rgb[s_idx * 3 + ch] - gs));
                rgb[i * 3 + ch] = (g_c + w_h * cd_h + (1.0 - w_h) * cd_v).max(0.0);
            }
            col += 2;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rcd_reconstructs_flat_and_sharp_edges_cleanly() {
        let w = 32;
        let h = 32;
        let cfa = CfaPattern::rggb();

        // Test 1: uniform color patch -> exact recovery
        let target = [0.6f32, 0.4f32, 0.25f32];
        let mut flat = alloc::vec![0.0f32; w * h];
        for r in 0..h {
            for c in 0..w {
                flat[r * w + c] = target[cfa.color_at(r, c) as usize];
            }
        }
        let mut rgb = alloc::vec![0.0f32; w * h * 3];
        demosaic_bayer_rcd(
            &flat,
            w,
            h,
            &cfa,
            &mut rgb,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        for r in 4..(h - 4) {
            for c in 4..(w - 4) {
                let o = (r * w + c) * 3;
                for ch in 0..3 {
                    assert!(
                        (rgb[o + ch] - target[ch]).abs() < 1e-5,
                        "flat mismatch at ({r},{c}) ch={ch}: got {} expected {}",
                        rgb[o + ch],
                        target[ch]
                    );
                }
            }
        }

        // Test 2: vertical monochrome step edge -> RCD beats bilinear on zippering!
        let mut step = alloc::vec![0.0f32; w * h];
        for r in 0..h {
            for c in 0..w {
                step[r * w + c] = if c < w / 2 { 0.1 } else { 0.9 };
            }
        }
        let mut rgb_rcd = alloc::vec![0.0f32; w * h * 3];
        let mut rgb_bil = alloc::vec![0.0f32; w * h * 3];
        demosaic_bayer_rcd(
            &step,
            w,
            h,
            &cfa,
            &mut rgb_rcd,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        crate::demosaic::bilinear::demosaic_bayer_bilinear(
            &step,
            w,
            h,
            &cfa,
            &mut rgb_bil,
            &how_far::NoPulse,
        )
        .unwrap();

        let err_of = |buf: &[f32]| -> f32 {
            let mut sum = 0.0f32;
            for r in 5..(h - 5) {
                for c in 5..(w - 5) {
                    let expected = if c < w / 2 { 0.1 } else { 0.9 };
                    let o = (r * w + c) * 3;
                    for ch in 0..3 {
                        sum += (buf[o + ch] - expected).abs();
                    }
                }
            }
            sum
        };
        let e_rcd = err_of(&rgb_rcd);
        let e_bil = err_of(&rgb_bil);
        assert!(
            e_rcd < e_bil * 0.5,
            "RCD should dramatically outperform bilinear on sharp vertical edge: rcd={e_rcd}, bil={e_bil}"
        );
    }

    #[cfg(feature = "_dev")]
    #[test]
    fn rcd_simd_matches_scalar_across_token_permutations() {
        use archmage::testing::{CompileTimePolicy, for_each_token_permutation};
        let (w, h) = (37, 29);
        let cfa = CfaPattern::rggb();
        let mut cfa_data = alloc::vec![0.0f32; w * h];
        for r in 0..h {
            for c in 0..w {
                cfa_data[r * w + c] = ((r * 7 + c * 11) % 256) as f32 / 255.0;
            }
        }
        let mut baseline: Option<Vec<f32>> = None;
        let report = for_each_token_permutation(CompileTimePolicy::WarnStderr, |_| {
            let mut rgb = alloc::vec![0.0f32; w * h * 3];
            demosaic_bayer_rcd(
                &cfa_data,
                w,
                h,
                &cfa,
                &mut rgb,
                AllocPref::Fallible,
                &how_far::NoPulse,
            )
            .unwrap();
            if let Some(ref base) = baseline {
                for (idx, (&a, &b)) in base.iter().zip(rgb.iter()).enumerate() {
                    assert!(
                        (a - b).abs() < 1e-6,
                        "RCD SIMD/scalar drift at {idx}: {a} vs {b}"
                    );
                }
            } else {
                baseline = Some(rgb);
            }
        });
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        assert!(report.permutations_run >= 2);
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        assert!(report.permutations_run >= 1);
    }
}
