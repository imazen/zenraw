//! LMMSE + Guided Residual Interpolation (MLRI) Bayer CFA demosaicing.
//!
//! Derived from published formulations (Zhang & Wu, IEEE TIP 2005
//! LMMSE directional primary color-difference estimation; Kiku et al., IEEE TIP 2016
//! Minimized-Laplacian Residual Interpolation).
//!
//! Stages:
//! 1. **LMMSE Directional Green Reconstruction:** Computes horizontal and vertical
//!    Laplacian-assisted primary color-difference signals (`dh`, `dv`) in O(width)
//!    rolling row strips, estimates local directional signal vs noise variance over
//!    9-tap windows, and fuses H/V estimates by inverse posterior MMSE variance.
//! 2. **Guided Residual Interpolation (MLRI) for R and B:** Fits a regularized local
//!    linear model `C ≈ a * G + b` (`a = (cov(G,C) + reg) / (var(G) + reg)`) over known
//!    same-color neighbors in a 5×5 support window, then directionally interpolates only
//!    the small residual `C - (a*G + b)` (eliminating chroma bleed on saturated edges
//!    where `R` and `G` have unequal contrast slopes).
//! 3. **Edge-Gated 3×3 Chroma Median Suppression:** Removes isolated Nyquist false-color
//!    spikes in high-frequency detail regions using a 3-row rolling scratch buffer.
//!
//! Pure safe Rust (`#![forbid(unsafe_code)]`), `#![no_std]` + `alloc`, fallible
//! Allocations, and cooperative `how_far::Pulse` cancellation.

use alloc::vec::Vec;
use whereat::at;
use zenraw_parse::{AllocPref, CfaPattern};

use crate::demosaic::bilinear::{cross_avg, diag_avg, horiz_avg, vert_avg};
use crate::error::{DevelopError, Result, alloc_zeroed};

const R: u8 = 0;
const G: u8 = 1;
const B: u8 = 2;
const EPS: f32 = 1e-7;
const GUIDE_REG: f32 = 1e-4;

/// Demosaic a 2×2 Bayer CFA image using LMMSE Green + MLRI Residual R/B.
pub fn demosaic_bayer_mlri(
    cfa_data: &[f32],
    width: usize,
    height: usize,
    cfa: &CfaPattern,
    rgb: &mut [f32],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if width < 12 || height < 12 {
        return crate::demosaic::rcd::demosaic_bayer_rcd(
            cfa_data, width, height, cfa, rgb, alloc_pref, pulse,
        );
    }

    let n = width * height;
    let tile = [
        [cfa.color_at(0, 0), cfa.color_at(0, 1)],
        [cfa.color_at(1, 0), cfa.color_at(1, 1)],
    ];

    // Full reconstructed Green plane (`n` floats) + H/V weight (`n` floats)
    let mut green: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;
    let mut vh_weight: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;

    // Copy known Green sites and bilinear-fill 5-pixel borders
    for row in 0..height {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let r_off = row * width;
        let is_border = row < 5 || row + 5 >= height;
        for col in 0..width {
            if tile[row & 1][col & 1] == G {
                green[r_off + col] = cfa_data[r_off + col];
            } else if is_border || col < 5 || col + 5 >= width {
                green[r_off + col] = cross_avg(cfa_data, width, height, row, col);
            }
        }
    }

    // ── Stage 1: LMMSE directional Green estimation using 9-row rolling `dv` ring ──
    let mut dh_row: Vec<f32> = alloc_zeroed(alloc_pref, false, width)?;
    let mut mh_row: Vec<f32> = alloc_zeroed(alloc_pref, false, width)?;
    let mut dv_ring: [Vec<f32>; 9] = [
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
    let mut mv_ring: [Vec<f32>; 5] = [
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
    ];

    let compute_dv_row = |r: usize, dst: &mut [f32]| {
        let r_off = r * width;
        let rm2 = (r - 2) * width;
        let rm1 = (r - 1) * width;
        let rp1 = (r + 1) * width;
        let rp2 = (r + 2) * width;
        for col in 0..width {
            let c0 = cfa_data[r_off + col];
            let interp = 0.5 * (cfa_data[rm1 + col] + cfa_data[rp1 + col])
                + 0.25 * (2.0 * c0 - cfa_data[rm2 + col] - cfa_data[rp2 + col]);
            // Consistent sign: C - G along the column regardless of pixel parity
            dst[col] = if tile[r & 1][col & 1] == G {
                interp - c0
            } else {
                c0 - interp
            };
        }
    };

    // Prime `dv_ring` for rows 2..=9 (first interior row is 5, needing 5-4=1? Start at row 6!)
    // Actually rows 6..height-6 have `r - 4 >= 2` and `r + 4 <= height - 3`, so all dv taps are valid!
    // Fill rows 5 and height-6 with border cross_avg? Better: fill rows 4..6 and height-6..height-4 too
    // using clamped dv rows so only a 4-pixel border falls back, matching RCD!
    let fill_dv_clamped = |r: usize, dst: &mut [f32]| {
        let rc = r.clamp(2, height - 3);
        compute_dv_row(rc, dst);
    };

    for r in 0..9usize {
        fill_dv_clamped(r, &mut dv_ring[r % 9]);
    }
    // Prime smooth `mv_ring` for rows 2..=5 (5-tap [1,4,6,4,1]/16 vertical blur of dv)
    let compute_mv_row = |r: usize, dv_r: &[Vec<f32>; 9], dst: &mut [f32]| {
        let dm2 = &dv_r[(r - 2) % 9];
        let dm1 = &dv_r[(r - 1) % 9];
        let d0 = &dv_r[r % 9];
        let dp1 = &dv_r[(r + 1) % 9];
        let dp2 = &dv_r[(r + 2) % 9];
        for col in 0..width {
            dst[col] =
                (dm2[col] + 4.0 * dm1[col] + 6.0 * d0[col] + 4.0 * dp1[col] + dp2[col]) * 0.0625;
        }
    };
    for r in 2..=6 {
        compute_mv_row(r, &dv_ring, &mut mv_ring[r % 5]);
    }

    for row in 5..(height - 5) {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        // Advance rolling `dv_ring` to `row + 4` and `mv_ring` to `row + 2`
        fill_dv_clamped(row + 4, &mut dv_ring[(row + 4) % 9]);
        compute_mv_row(row + 2, &dv_ring, &mut mv_ring[(row + 2) % 5]);

        // Compute horizontal primary color difference `dh_row` and smoothed `mh_row`
        let r_off = row * width;
        for col in 2..(width - 2) {
            let c0 = cfa_data[r_off + col];
            let interp = 0.5 * (cfa_data[r_off + col - 1] + cfa_data[r_off + col + 1])
                + 0.25 * (2.0 * c0 - cfa_data[r_off + col - 2] - cfa_data[r_off + col + 2]);
            dh_row[col] = if tile[row & 1][col & 1] == G {
                interp - c0
            } else {
                c0 - interp
            };
        }
        dh_row[0] = dh_row[2];
        dh_row[1] = dh_row[2];
        dh_row[width - 2] = dh_row[width - 3];
        dh_row[width - 1] = dh_row[width - 3];

        for col in 2..(width - 2) {
            mh_row[col] = (dh_row[col - 2]
                + 4.0 * dh_row[col - 1]
                + 6.0 * dh_row[col]
                + 4.0 * dh_row[col + 1]
                + dh_row[col + 2])
                * 0.0625;
        }
        mh_row[0] = mh_row[2];
        mh_row[1] = mh_row[2];
        mh_row[width - 2] = mh_row[width - 3];
        mh_row[width - 1] = mh_row[width - 3];

        let dv_cur = &dv_ring[row % 9];
        let mv_cur = &mv_ring[row % 5];

        for col in 5..(width - 5) {
            // 9-tap horizontal LMMSE statistics around `col` (indices col-4..=col+4)
            let mut sum_mh = 0.0f32;
            for &v in &mh_row[(col - 4)..=(col + 4)] {
                sum_mh += v;
            }
            let mean_h = sum_mh * (1.0 / 9.0);
            let mut sig_h = 0.0f32;
            let mut noise_h = 0.0f32;
            for (&dh, &mh) in dh_row[(col - 4)..=(col + 4)]
                .iter()
                .zip(&mh_row[(col - 4)..=(col + 4)])
            {
                let ds = mh - mean_h;
                let dn = dh - mh;
                sig_h += ds * ds;
                noise_h += dn * dn;
            }
            sig_h *= 1.0 / 9.0;
            noise_h *= 1.0 / 9.0;

            // 9-tap vertical LMMSE statistics around `row` (`row-4..=row+4` in `dv_ring`,
            // `row-2..=row+2` in `mv_ring` for mean/noise estimation)
            let mut sum_mv = 0.0f32;
            for dr in 0..5usize {
                sum_mv += mv_ring[(row + dr - 2) % 5][col];
            }
            let mean_v = sum_mv * 0.2;
            let mut sig_v = 0.0f32;
            let mut noise_v = 0.0f32;
            for dr in 0..5usize {
                let r_k = row + dr - 2;
                let mv = mv_ring[r_k % 5][col];
                let ds = mv - mean_v;
                let dn = dv_ring[r_k % 9][col] - mv;
                sig_v += ds * ds;
                noise_v += dn * dn;
            }
            // Include outer +/-3, +/-4 vertical taps against local vertical mean to match 9-tap aperture
            for r_k in [row - 4, row - 3, row + 3, row + 4] {
                let dn = dv_ring[r_k % 9][col] - mean_v;
                noise_v += 0.5 * dn * dn;
            }
            sig_v *= 0.2;
            noise_v *= 1.0 / 7.0;

            let d_h = mh_row[col] + (sig_h / (sig_h + noise_h + EPS)) * (dh_row[col] - mh_row[col]);
            let d_v = mv_cur[col] + (sig_v / (sig_v + noise_v + EPS)) * (dv_cur[col] - mv_cur[col]);

            let post_h = (sig_h * noise_h) / (sig_h + noise_h + EPS) + noise_h * 0.25;
            let post_v = (sig_v * noise_v) / (sig_v + noise_v + EPS) + noise_v * 0.25;
            let w_h = post_v / (post_h + post_v + EPS);
            vh_weight[r_off + col] = w_h;

            if tile[row & 1][col & 1] != G {
                let d_est = w_h * d_h + (1.0 - w_h) * d_v;
                green[r_off + col] = (cfa_data[r_off + col] - d_est).max(0.0);
            }
        }
    }
    drop(dh_row);
    drop(mh_row);
    drop(dv_ring);
    drop(mv_ring);

    // Copy Green & measured R/B + bilinear fallback on 5-pixel borders into `rgb`
    for row in 0..height {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let is_border = row < 5 || row + 5 >= height;
        let r_row_has_red = tile[row & 1][0] == R || tile[row & 1][1] == R;
        for col in 0..width {
            let i = row * width + col;
            let o = i * 3;
            let color = tile[row & 1][col & 1];
            rgb[o + 1] = green[i];
            if is_border || col < 5 || col + 5 >= width {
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

    // ── Stage 2a: Guided Residual Interpolation for opposite chroma (R at B, B at R) ──
    for row in 5..(height - 5) {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let start_col = if tile[row & 1][5 & 1] == G { 6 } else { 5 };
        let opp_ch = if tile[row & 1][start_col & 1] == R {
            2usize
        } else {
            0usize
        };
        let r_off = row * width;
        let mut col = start_col;
        while col < width - 5 {
            let i = r_off + col;
            // 4 immediate diagonal neighbors of opposite color (`dr, dc in {-1, +1}`),
            // plus outer 8 neighbors at `{±1, ±3}` for stable linear guide regression.
            let nw = i - width - 1;
            let ne = i - width + 1;
            let sw = i + width - 1;
            let se = i + width + 1;

            let samples = [
                (green[nw], cfa_data[nw]),
                (green[ne], cfa_data[ne]),
                (green[sw], cfa_data[sw]),
                (green[se], cfa_data[se]),
                (green[i - 3 * width - 1], cfa_data[i - 3 * width - 1]),
                (green[i - 3 * width + 1], cfa_data[i - 3 * width + 1]),
                (green[i + 3 * width - 1], cfa_data[i + 3 * width - 1]),
                (green[i + 3 * width + 1], cfa_data[i + 3 * width + 1]),
                (green[i - width - 3], cfa_data[i - width - 3]),
                (green[i - width + 3], cfa_data[i - width + 3]),
                (green[i + width - 3], cfa_data[i + width - 3]),
                (green[i + width + 3], cfa_data[i + width + 3]),
            ];
            let (a, b) = fit_local_linear_guide(&samples);

            // Residuals at the 4 diagonal taps
            let r_nw = cfa_data[nw] - (a * green[nw] + b);
            let r_ne = cfa_data[ne] - (a * green[ne] + b);
            let r_sw = cfa_data[sw] - (a * green[sw] + b);
            let r_se = cfa_data[se] - (a * green[se] + b);

            // Directional P (NE-SW) vs Q (NW-SE) residual interpolation
            let p_grad = (r_ne - r_sw).abs() + (green[ne] - green[sw]).abs();
            let q_grad = (r_nw - r_se).abs() + (green[nw] - green[se]).abs();
            let p_var = p_grad * p_grad;
            let q_var = q_grad * q_grad;
            let pq_w = p_var / (p_var + q_var + EPS);

            let res_p = 0.5 * (r_ne + r_sw);
            let res_q = 0.5 * (r_nw + r_se);
            let res = pq_w * res_q + (1.0 - pq_w) * res_p;

            rgb[i * 3 + opp_ch] = (a * green[i] + b + res).max(0.0);
            col += 2;
        }
    }

    // ── Stage 2b: Guided Residual Interpolation for R and B at Green sites ──
    for row in 5..(height - 5) {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let start_col = if tile[row & 1][5 & 1] == G { 5 } else { 6 };
        let r_row_has_red = tile[row & 1][0] == R || tile[row & 1][1] == R;
        let r_off = row * width;
        let mut col = start_col;
        while col < width - 5 {
            let i = r_off + col;
            let gc = green[i];
            let w_h = vh_weight[i];

            let n_idx = i - width;
            let s_idx = i + width;
            let w_idx = i - 1;
            let e_idx = i + 1;

            // Fit local linear guide over the 6 known same-color sites in the 5×5 window
            // (horizontal neighbors for the row-color channel, vertical for the col-color channel)
            let h_ch = if r_row_has_red { 0usize } else { 2usize };
            let v_ch = 2 - h_ch;

            // Horizontal-row channel known sites: (0, ±1), (±2, ±1)
            let h_samples = [
                (green[w_idx], cfa_data[w_idx]),
                (green[e_idx], cfa_data[e_idx]),
                (green[i - 2 * width - 1], cfa_data[i - 2 * width - 1]),
                (green[i - 2 * width + 1], cfa_data[i - 2 * width + 1]),
                (green[i + 2 * width - 1], cfa_data[i + 2 * width - 1]),
                (green[i + 2 * width + 1], cfa_data[i + 2 * width + 1]),
            ];
            let (ah, bh) = fit_local_linear_guide(&h_samples);
            let rh_h = 0.5
                * ((cfa_data[w_idx] - (ah * green[w_idx] + bh))
                    + (cfa_data[e_idx] - (ah * green[e_idx] + bh)));
            let rh_v = 0.5
                * ((rgb[n_idx * 3 + h_ch] - (ah * green[n_idx] + bh))
                    + (rgb[s_idx * 3 + h_ch] - (ah * green[s_idx] + bh)));
            rgb[i * 3 + h_ch] = (ah * gc + bh + w_h * rh_h + (1.0 - w_h) * rh_v).max(0.0);

            // Vertical-col channel known sites: (±1, 0), (±1, ±2)
            let v_samples = [
                (green[n_idx], cfa_data[n_idx]),
                (green[s_idx], cfa_data[s_idx]),
                (green[i - width - 2], cfa_data[i - width - 2]),
                (green[i - width + 2], cfa_data[i - width + 2]),
                (green[i + width - 2], cfa_data[i + width - 2]),
                (green[i + width + 2], cfa_data[i + width + 2]),
            ];
            let (av, bv) = fit_local_linear_guide(&v_samples);
            let rv_v = 0.5
                * ((cfa_data[n_idx] - (av * green[n_idx] + bv))
                    + (cfa_data[s_idx] - (av * green[s_idx] + bv)));
            let rv_h = 0.5
                * ((rgb[w_idx * 3 + v_ch] - (av * green[w_idx] + bv))
                    + (rgb[e_idx * 3 + v_ch] - (av * green[e_idx] + bv)));
            rgb[i * 3 + v_ch] = (av * gc + bv + w_h * rv_h + (1.0 - w_h) * rv_v).max(0.0);

            col += 2;
        }
    }
    drop(vh_weight);

    // ── Stage 3: Edge-gated 3×3 chroma-difference median suppression (O(width) scratch) ──
    suppress_false_color_median(rgb, &green, width, height, alloc_pref, pulse)?;

    Ok(())
}

/// Fit regularized linear guide `C ≈ a * G + b` with prior toward `a = 1.0`.
///
/// Exact on flat regions (`var = 0 -> a = 1, b = mean_c - mean_g`), exact on monochrome
/// edges (`cov = var -> a = 1, b = 0`), and tracks linear chromatic contrast slopes cleanly.
#[inline]
fn fit_local_linear_guide(samples: &[(f32, f32)]) -> (f32, f32) {
    let inv_n = 1.0 / (samples.len() as f32);
    let mut sum_g = 0.0f32;
    let mut sum_c = 0.0f32;
    for &(g, c) in samples {
        sum_g += g;
        sum_c += c;
    }
    let mean_g = sum_g * inv_n;
    let mean_c = sum_c * inv_n;

    let mut var_g = 0.0f32;
    let mut cov_gc = 0.0f32;
    for &(g, c) in samples {
        let dg = g - mean_g;
        let dc = c - mean_c;
        var_g += dg * dg;
        cov_gc += dg * dc;
    }
    var_g *= inv_n;
    cov_gc *= inv_n;

    let a = ((cov_gc + GUIDE_REG) / (var_g + GUIDE_REG)).clamp(0.15, 4.0);
    let b = mean_c - a * mean_g;
    (a, b)
}

/// Edge-gated 3×3 median filter on `(R - G)` and `(B - G)` in high-frequency detail zones.
///
/// Uses a 3-row rolling ring buffer (`6 * width` floats) so no full-frame copy is allocated.
pub(crate) fn suppress_false_color_median(
    rgb: &mut [f32],
    green: &[f32],
    width: usize,
    height: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if width < 6 || height < 6 {
        return Ok(());
    }
    let mut dr_ring: [Vec<f32>; 3] = [
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
    ];
    let mut db_ring: [Vec<f32>; 3] = [
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
        alloc_zeroed(alloc_pref, false, width)?,
    ];

    let load_row = |r: usize, rgb_s: &[f32], dr_dst: &mut [f32], db_dst: &mut [f32]| {
        let off = r * width;
        for c in 0..width {
            let o = (off + c) * 3;
            let g = rgb_s[o + 1];
            dr_dst[c] = rgb_s[o] - g;
            db_dst[c] = rgb_s[o + 2] - g;
        }
    };

    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
    load_row(1, rgb, &mut dr_ring[1], &mut db_ring[1]);
    load_row(2, rgb, &mut dr_ring[2], &mut db_ring[2]);

    for row in 2..(height - 2) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        load_row(
            row + 1,
            rgb,
            &mut dr_ring[(row + 1) % 3],
            &mut db_ring[(row + 1) % 3],
        );

        let dr_p = &dr_ring[(row - 1) % 3];
        let dr_0 = &dr_ring[row % 3];
        let dr_n = &dr_ring[(row + 1) % 3];
        let db_p = &db_ring[(row - 1) % 3];
        let db_0 = &db_ring[row % 3];
        let db_n = &db_ring[(row + 1) % 3];

        let r_off = row * width;
        for col in 2..(width - 2) {
            let i = r_off + col;
            let g0 = green[i];
            // Only engage in textured/edge regions where Nyquist false color can appear
            let g_grad =
                (green[i - 1] - green[i + 1]).abs() + (green[i - width] - green[i + width]).abs();
            if g_grad < 0.02 * (g0 + 0.05) {
                continue;
            }

            let med_r = median9([
                dr_p[col - 1],
                dr_p[col],
                dr_p[col + 1],
                dr_0[col - 1],
                dr_0[col],
                dr_0[col + 1],
                dr_n[col - 1],
                dr_n[col],
                dr_n[col + 1],
            ]);
            let med_b = median9([
                db_p[col - 1],
                db_p[col],
                db_p[col + 1],
                db_0[col - 1],
                db_0[col],
                db_0[col + 1],
                db_n[col - 1],
                db_n[col],
                db_n[col + 1],
            ]);

            // Soft-blend toward 3×3 chroma median proportional to edge strength (max 65%)
            let blend = ((g_grad / (g0 + 0.05) - 0.02) * 2.0).clamp(0.0, 0.65);
            let new_dr = dr_0[col] + (med_r - dr_0[col]) * blend;
            let new_db = db_0[col] + (med_b - db_0[col]) * blend;
            let o = i * 3;
            rgb[o] = (g0 + new_dr).max(0.0);
            rgb[o + 2] = (g0 + new_db).max(0.0);
        }
    }

    Ok(())
}

/// Branchless-friendly exact 9-element median via optimal sorting network swaps.
#[inline]
fn median9(mut v: [f32; 9]) -> f32 {
    #[inline]
    fn mm(a: &mut [f32; 9], i: usize, j: usize) {
        let x = a[i];
        let y = a[j];
        a[i] = x.min(y);
        a[j] = x.max(y);
    }
    mm(&mut v, 1, 2);
    mm(&mut v, 4, 5);
    mm(&mut v, 7, 8);
    mm(&mut v, 0, 1);
    mm(&mut v, 3, 4);
    mm(&mut v, 6, 7);
    mm(&mut v, 1, 2);
    mm(&mut v, 4, 5);
    mm(&mut v, 7, 8);
    mm(&mut v, 0, 3);
    mm(&mut v, 5, 8);
    mm(&mut v, 4, 7);
    mm(&mut v, 3, 6);
    mm(&mut v, 1, 4);
    mm(&mut v, 2, 5);
    mm(&mut v, 4, 7);
    mm(&mut v, 4, 2);
    mm(&mut v, 6, 4);
    mm(&mut v, 4, 2);
    v[4]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mlri_reconstructs_flat_sharp_and_chromatic_edges_better_than_bilinear() {
        let (w, h) = (48, 48);
        let cfa = CfaPattern::rggb();

        // 1. Flat patch -> exact recovery
        let target = [0.72f32, 0.41f32, 0.19f32];
        let mut flat = alloc::vec![0.0f32; w * h];
        for r in 0..h {
            for c in 0..w {
                flat[r * w + c] = target[cfa.color_at(r, c) as usize];
            }
        }
        let mut rgb = alloc::vec![0.0f32; w * h * 3];
        demosaic_bayer_mlri(
            &flat,
            w,
            h,
            &cfa,
            &mut rgb,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        for r in 5..(h - 5) {
            for c in 5..(w - 5) {
                let o = (r * w + c) * 3;
                for ch in 0..3 {
                    assert!(
                        (rgb[o + ch] - target[ch]).abs() < 1e-4,
                        "MLRI flat mismatch at ({r},{c}) ch={ch}: got {} expected {}",
                        rgb[o + ch],
                        target[ch]
                    );
                }
            }
        }

        // 2. Saturated warm step edge (R = 2.0 * G, B = 0.5 * G): MLRI linear guide
        //    must achieve substantially lower error than Bilinear AND competitive/better vs RCD!
        let mut cfa_img = alloc::vec![0.0f32; w * h];
        let mut gt = alloc::vec![0.0f32; w * h * 3];
        for r in 0..h {
            for c in 0..w {
                let lum = if c < w / 2 { 0.12f32 } else { 0.42f32 };
                let pix = [lum * 2.0, lum, lum * 0.5];
                let o = (r * w + c) * 3;
                gt[o] = pix[0];
                gt[o + 1] = pix[1];
                gt[o + 2] = pix[2];
                cfa_img[r * w + c] = pix[cfa.color_at(r, c) as usize];
            }
        }
        let mut rgb_mlri = alloc::vec![0.0f32; w * h * 3];
        let mut rgb_rcd = alloc::vec![0.0f32; w * h * 3];
        let mut rgb_bil = alloc::vec![0.0f32; w * h * 3];
        demosaic_bayer_mlri(
            &cfa_img,
            w,
            h,
            &cfa,
            &mut rgb_mlri,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        crate::demosaic::rcd::demosaic_bayer_rcd(
            &cfa_img,
            w,
            h,
            &cfa,
            &mut rgb_rcd,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        crate::demosaic::bilinear::demosaic_bayer_bilinear(
            &cfa_img,
            w,
            h,
            &cfa,
            &mut rgb_bil,
            &how_far::NoPulse,
        )
        .unwrap();

        let mse = |buf: &[f32]| -> f64 {
            let mut s = 0.0f64;
            let mut cnt = 0usize;
            for r in 6..(h - 6) {
                for c in 6..(w - 6) {
                    let o = (r * w + c) * 3;
                    for ch in 0..3 {
                        let d = f64::from(buf[o + ch] - gt[o + ch]);
                        s += d * d;
                        cnt += 1;
                    }
                }
            }
            s / cnt as f64
        };
        let e_mlri = mse(&rgb_mlri);
        let e_rcd = mse(&rgb_rcd);
        let e_bil = mse(&rgb_bil);
        assert!(
            e_mlri < e_bil * 0.15,
            "MLRI should dramatically beat bilinear on chromatic step edge: mlri={e_mlri:.6} rcd={e_rcd:.6} bil={e_bil:.6}"
        );
        assert!(
            e_mlri <= e_rcd * 1.05,
            "MLRI should match or outperform RCD on chromatic step edge: mlri={e_mlri:.6} rcd={e_rcd:.6}"
        );
    }
}
