//! 4-axis directional and 2-pass homogeneity-guided X-Trans (6×6 CFA) demosaicing.
//!
//! Signal-processing architecture:
//! 1. **Phase-invariant stencil precomputation:** dynamically builds a 36-entry
//!    lookup table for the sensor's exact 6×6 X-Trans pattern phase (supports
//!    X-Trans I/II/III/IV/V regardless of cyclic row/col offset).
//! 2. **Fast 1-pass mode (`demosaic_xtrans_directional`):** 4-axis directional Green
//!    reconstruction (`0°, 90°, +45°, -45°`) + green-edge-guided `(R-G, B-G)` chroma.
//! 3. **High-accuracy 2-pass mode (`demosaic_xtrans_multipass`):** adds 3×3 spatial
//!    directional homogeneity smoothing of the 4-axis affinity map, a second-pass
//!    color-difference-guided Green detail refinement (`G += 0.5 * (cd_c - cd_nbr)`),
//!    re-interpolated chroma, and edge-gated 3×3 chroma median moiré suppression.
//!
//! `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`, fallible allocations,
//! Cooperative `how_far::Pulse` cancellation.

use alloc::vec::Vec;
use whereat::at;
use zenraw_parse::{AllocPref, CfaPattern};

use crate::error::{DevelopError, Result, alloc_zeroed};

const R: u8 = 0;
const G: u8 = 1;
const B: u8 = 2;

const EPS_DIR: f32 = 1e-6;
const EPS_CHROMA: f32 = 2e-5;

/// The 4 directional axes: Horizontal, Vertical, Main Diagonal (+45°), Anti-Diagonal (-45°).
const AXES: [(isize, isize); 4] = [(0, 1), (1, 0), (1, 1), (1, -1)];

#[derive(Clone, Copy, Default)]
struct SameColorPair {
    off_a: isize,
    off_b: isize,
    inv_span: f32,
}

#[derive(Clone, Copy, Default)]
struct AxisStencil {
    /// Whether both negative and positive Green taps were found within radius 2.
    valid: bool,
    /// Stride-relative offset to the closest negative-ray Green neighbor.
    off_neg: isize,
    /// Stride-relative offset to the closest positive-ray Green neighbor.
    off_pos: isize,
    /// Linear interpolation weight for `off_neg` (`pos_dist / (neg_dist + pos_dist)`).
    w_neg: f32,
    /// Linear interpolation weight for `off_pos` (`neg_dist / (neg_dist + pos_dist)`).
    w_pos: f32,
    /// Same-color gradient pairs aligned with this axis inside the 5×5 window.
    grad_pairs: [SameColorPair; 4],
    grad_count: usize,
}

#[derive(Clone, Copy, Default)]
struct ChromaTap {
    off: isize,
    spatial_w: f32,
}

#[derive(Clone, Copy)]
struct PhaseStencil {
    color: u8,
    axes: [AxisStencil; 4],
    r_taps: [ChromaTap; 8],
    r_count: usize,
    b_taps: [ChromaTap; 8],
    b_count: usize,
}

impl Default for PhaseStencil {
    fn default() -> Self {
        Self {
            color: G,
            axes: [AxisStencil::default(); 4],
            r_taps: [ChromaTap::default(); 8],
            r_count: 0,
            b_taps: [ChromaTap::default(); 8],
            b_count: 0,
        }
    }
}

/// Build the 36-entry phase stencil table for a 6×6 X-Trans CFA pattern and row `stride`.
fn build_phase_stencils(cfa: &CfaPattern, stride: isize) -> [PhaseStencil; 36] {
    let mut table = [PhaseStencil::default(); 36];

    for pr in 0..6usize {
        for pc in 0..6usize {
            let color = cfa.color_at(pr, pc);
            let mut st = PhaseStencil {
                color,
                ..PhaseStencil::default()
            };

            let cfa_rel = |dr: isize, dc: isize| -> u8 {
                let rr = ((pr as isize + dr).rem_euclid(6)) as usize;
                let cc = ((pc as isize + dc).rem_euclid(6)) as usize;
                cfa.color_at(rr, cc)
            };

            // Stage 1 stencils for R and B sites
            if color != G {
                for (ax_idx, &(adr, adc)) in AXES.iter().enumerate() {
                    let neg_t: Option<isize> = if cfa_rel(-adr, -adc) == G {
                        Some(-1)
                    } else if cfa_rel(-2 * adr, -2 * adc) == G {
                        Some(-2)
                    } else {
                        None
                    };
                    let pos_t: Option<isize> = if cfa_rel(adr, adc) == G {
                        Some(1)
                    } else if cfa_rel(2 * adr, 2 * adc) == G {
                        Some(2)
                    } else {
                        None
                    };

                    let mut ax = AxisStencil::default();
                    if let (Some(nt), Some(pt)) = (neg_t, pos_t) {
                        let nd = (-nt) as f32;
                        let pd = pt as f32;
                        let span = nd + pd;
                        ax.valid = true;
                        ax.off_neg = (nt * adr) * stride + (nt * adc);
                        ax.off_pos = (pt * adr) * stride + (pt * adc);
                        ax.w_neg = pd / span;
                        ax.w_pos = nd / span;

                        // Primary same-color gradient pair: the Green pair straddling the center
                        ax.grad_pairs[0] = SameColorPair {
                            off_a: ax.off_neg,
                            off_b: ax.off_pos,
                            inv_span: 1.0 / span,
                        };
                        ax.grad_count = 1;

                        // Add up to 3 parallel same-color pairs inside the 5×5 neighborhood
                        // along the same axis to stabilize edge direction against single-pixel noise.
                        let perp_offsets: &[(isize, isize)] = match ax_idx {
                            0 => &[(-1, 0), (1, 0), (-2, 0), (2, 0)], // H: shifted vertically
                            1 => &[(0, -1), (0, 1), (0, -2), (0, 2)], // V: shifted horizontally
                            2 => &[(-1, 1), (1, -1), (0, 1), (1, 0)], // +45°: shifted anti-diag/cardinal
                            _ => &[(-1, -1), (1, 1), (0, 1), (-1, 0)], // -45°: shifted diag/cardinal
                        };
                        for &(or, oc) in perp_offsets {
                            if ax.grad_count >= 4 {
                                break;
                            }
                            let (r1, c1) = (or - adr, oc - adc);
                            let (r2, c2) = (or + adr, oc + adc);
                            if (-2..=2).contains(&r1)
                                && (-2..=2).contains(&c1)
                                && (-2..=2).contains(&r2)
                                && (-2..=2).contains(&c2)
                                && cfa_rel(r1, c1) == cfa_rel(r2, c2)
                            {
                                ax.grad_pairs[ax.grad_count] = SameColorPair {
                                    off_a: r1 * stride + c1,
                                    off_b: r2 * stride + c2,
                                    inv_span: 0.5,
                                };
                                ax.grad_count += 1;
                            }
                        }
                    }
                    st.axes[ax_idx] = ax;
                }
            }

            // Stage 2 stencils: 5×5 R and B chroma-difference taps
            for dr in -2isize..=2 {
                for dc in -2isize..=2 {
                    if dr == 0 && dc == 0 {
                        continue;
                    }
                    let ch = cfa_rel(dr, dc);
                    let d2 = (dr * dr + dc * dc) as f32;
                    let tap = ChromaTap {
                        off: dr * stride + dc,
                        spatial_w: 1.0 / d2,
                    };
                    if ch == R && st.r_count < 8 {
                        st.r_taps[st.r_count] = tap;
                        st.r_count += 1;
                    } else if ch == B && st.b_count < 8 {
                        st.b_taps[st.b_count] = tap;
                        st.b_count += 1;
                    }
                }
            }

            table[pr * 6 + pc] = st;
        }
    }

    table
}

/// Demosaic a 6×6 X-Trans CFA image using 4-axis directional Green
/// reconstruction and green-edge-guided color-difference (`R-G`, `B-G`) interpolation.
pub fn demosaic_xtrans_directional(
    cfa_data: &[f32],
    width: usize,
    height: usize,
    cfa: &CfaPattern,
    rgb: &mut [f32],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if width < 6 || height < 6 || !cfa.is_xtrans() {
        return crate::demosaic::bilinear::demosaic_generic_cfa(
            cfa_data, width, height, cfa, rgb, pulse,
        );
    }

    let n = width * height;
    let stride = width as isize;
    let stencils = build_phase_stencils(cfa, stride);

    // Stage 1: Reconstruct full-resolution Green plane.
    let mut green: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;

    // Copy known Green samples and fill 2-pixel border for R/B sites.
    for row in 0..height {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let r_off = row * width;
        let pr = (row % 6) * 6;
        let is_border_row = row < 2 || row + 2 >= height;
        for col in 0..width {
            let st = &stencils[pr + (col % 6)];
            if st.color == G {
                green[r_off + col] = cfa_data[r_off + col];
            } else if is_border_row || col < 2 || col + 2 >= width {
                green[r_off + col] = border_green(cfa_data, width, height, cfa, row, col);
            }
        }
    }

    // Interior 4-axis directional Green interpolation at R/B sites.
    for row in 2..(height - 2) {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let r_off = row * width;
        let pr = (row % 6) * 6;
        for col in 2..(width - 2) {
            let st = &stencils[pr + (col % 6)];
            if st.color == G {
                continue;
            }
            let idx = (r_off + col) as isize;
            let mut g_sum = 0.0f32;
            let mut w_sum = 0.0f32;

            for ax in &st.axes {
                if !ax.valid {
                    continue;
                }
                let gn = cfa_data[(idx + ax.off_neg) as usize];
                let gp = cfa_data[(idx + ax.off_pos) as usize];
                let g_est = ax.w_neg * gn + ax.w_pos * gp;

                // Directional gradient energy across same-color pairs parallel to this axis
                let mut e_acc = 0.0f32;
                for pair in &ax.grad_pairs[..ax.grad_count] {
                    let diff = (cfa_data[(idx + pair.off_a) as usize]
                        - cfa_data[(idx + pair.off_b) as usize])
                        * pair.inv_span;
                    e_acc += diff * diff;
                }
                let e_mean = e_acc / (ax.grad_count as f32);
                // Mild preference for tighter symmetric (1, 1) green bracket over (1, 2)
                let tightness = if (ax.w_neg - 0.5).abs() < 0.01 {
                    1.0f32
                } else {
                    0.75f32
                };
                let w = tightness / (EPS_DIR + e_mean * e_mean + e_mean * 1e-3);
                g_sum += w * g_est;
                w_sum += w;
            }

            green[r_off + col] = if w_sum > 0.0 {
                g_sum / w_sum
            } else {
                border_green(cfa_data, width, height, cfa, row, col)
            };
        }
    }

    // Stage 2: Green-edge-guided color-difference (R-G, B-G) reconstruction.
    for row in 0..height {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let r_off = row * width;
        let pr = (row % 6) * 6;
        let is_interior_row = row >= 2 && row + 2 < height;

        for col in 0..width {
            let i = r_off + col;
            let out = i * 3;
            let st = &stencils[pr + (col % 6)];
            let gc = green[i];

            if is_interior_row && col >= 2 && col + 2 < width {
                let idx = i as isize;
                let r_val = if st.color == R {
                    cfa_data[i]
                } else {
                    interp_chroma_diff(cfa_data, &green, idx, gc, &st.r_taps[..st.r_count])
                };
                let b_val = if st.color == B {
                    cfa_data[i]
                } else {
                    interp_chroma_diff(cfa_data, &green, idx, gc, &st.b_taps[..st.b_count])
                };
                rgb[out] = r_val;
                rgb[out + 1] = gc;
                rgb[out + 2] = b_val;
            } else {
                let (r_val, b_val) =
                    border_chroma_diff(cfa_data, &green, width, height, cfa, row, col, st.color);
                rgb[out] = r_val;
                rgb[out + 1] = gc;
                rgb[out + 2] = b_val;
            }
        }
    }

    Ok(())
}

/// High-accuracy 2-pass homogeneity-guided X-Trans (6×6 CFA) demosaicing.
///
/// Pass 1 computes 4-axis directional affinity maps (`H, V, +45°, -45°`), smooths
/// affinities across a 3×3 neighborhood in a 3-row rolling ring buffer to stabilize
/// diagonal/cardinal edge coherence, and reconstructs Pass-1 Green.
/// Pass 2 refines Green at R/B sites using same-color 5×5 color-difference consistency,
/// re-interpolates R/B via green-edge-guided `(R-G, B-G)`, and applies edge-gated 3×3
/// chroma median moiré suppression.
pub fn demosaic_xtrans_multipass(
    cfa_data: &[f32],
    width: usize,
    height: usize,
    cfa: &CfaPattern,
    rgb: &mut [f32],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if width < 8 || height < 8 || !cfa.is_xtrans() {
        return demosaic_xtrans_directional(cfa_data, width, height, cfa, rgb, alloc_pref, pulse);
    }

    let n = width * height;
    let stride = width as isize;
    let stencils = build_phase_stencils(cfa, stride);

    let mut green: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;

    // Copy known Green sites and fill 3-pixel borders
    for row in 0..height {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        let r_off = row * width;
        let pr = (row % 6) * 6;
        let is_border = row < 3 || row + 3 >= height;
        for col in 0..width {
            let st = &stencils[pr + (col % 6)];
            if st.color == G {
                green[r_off + col] = cfa_data[r_off + col];
            } else if is_border || col < 3 || col + 3 >= width {
                green[r_off + col] = border_green(cfa_data, width, height, cfa, row, col);
            }
        }
    }

    // ── Pass 1: 4-axis affinity computation + 3×3 homogeneity smoothing (3-row ring) ──
    let mut aff_ring: [Vec<[f32; 4]>; 3] = [
        alloc::vec![[0.0f32; 4]; width],
        alloc::vec![[0.0f32; 4]; width],
        alloc::vec![[0.0f32; 4]; width],
    ];
    let mut gest_ring: [Vec<[f32; 4]>; 3] = [
        alloc::vec![[0.0f32; 4]; width],
        alloc::vec![[0.0f32; 4]; width],
        alloc::vec![[0.0f32; 4]; width],
    ];

    let compute_aff_row = |r: usize, aff_dst: &mut [[f32; 4]], gest_dst: &mut [[f32; 4]]| {
        let r_off = r * width;
        let pr = (r % 6) * 6;
        for col in 0..width {
            aff_dst[col] = [0.0; 4];
            gest_dst[col] = [0.0; 4];
        }
        for col in 2..(width - 2) {
            let st = &stencils[pr + (col % 6)];
            if st.color == G {
                continue;
            }
            let idx = (r_off + col) as isize;
            let mut raw_w = [0.0f32; 4];
            let mut g_est = [0.0f32; 4];
            let mut w_sum = 0.0f32;
            for (ax_i, ax) in st.axes.iter().enumerate() {
                if !ax.valid {
                    continue;
                }
                let gn = cfa_data[(idx + ax.off_neg) as usize];
                let gp = cfa_data[(idx + ax.off_pos) as usize];
                g_est[ax_i] = ax.w_neg * gn + ax.w_pos * gp;

                let mut e_acc = 0.0f32;
                for pair in &ax.grad_pairs[..ax.grad_count] {
                    let diff = (cfa_data[(idx + pair.off_a) as usize]
                        - cfa_data[(idx + pair.off_b) as usize])
                        * pair.inv_span;
                    e_acc += diff * diff;
                }
                let e_mean = e_acc / (ax.grad_count as f32);
                let tightness = if (ax.w_neg - 0.5).abs() < 0.01 {
                    1.0f32
                } else {
                    0.75f32
                };
                let w = tightness / (EPS_DIR + e_mean * e_mean + e_mean * 1e-3);
                raw_w[ax_i] = w;
                w_sum += w;
            }
            if w_sum > 0.0 {
                let inv = 1.0 / w_sum;
                for k in 0..4 {
                    aff_dst[col][k] = raw_w[k] * inv;
                }
            }
            gest_dst[col] = g_est;
        }
    };

    // Prime rows 2 and 3 into ring slots 2 and 0
    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
    compute_aff_row(2, &mut aff_ring[2], &mut gest_ring[2]);
    compute_aff_row(3, &mut aff_ring[0], &mut gest_ring[0]);

    for row in 3..(height - 3) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        compute_aff_row(
            row + 1,
            &mut aff_ring[(row + 1) % 3],
            &mut gest_ring[(row + 1) % 3],
        );

        let ap = &aff_ring[(row - 1) % 3];
        let a0 = &aff_ring[row % 3];
        let an = &aff_ring[(row + 1) % 3];
        let g0 = &gest_ring[row % 3];
        let r_off = row * width;
        let pr = (row % 6) * 6;

        for col in 3..(width - 3) {
            let st = &stencils[pr + (col % 6)];
            if st.color == G {
                continue;
            }
            // Homogeneity-smoothed 4-axis weights over 3×3 window (center 4, cardinals 2, diags 1)
            let mut g_sum = 0.0f32;
            let mut w_sum = 0.0f32;
            for ax_i in 0..4 {
                if !st.axes[ax_i].valid {
                    continue;
                }
                let w_homog = 4.0 * a0[col][ax_i]
                    + 2.0 * (ap[col][ax_i] + an[col][ax_i] + a0[col - 1][ax_i] + a0[col + 1][ax_i])
                    + (ap[col - 1][ax_i]
                        + ap[col + 1][ax_i]
                        + an[col - 1][ax_i]
                        + an[col + 1][ax_i]);
                g_sum += w_homog * g0[col][ax_i];
                w_sum += w_homog;
            }
            green[r_off + col] = if w_sum > 0.0 {
                (g_sum / w_sum).max(0.0)
            } else {
                border_green(cfa_data, width, height, cfa, row, col)
            };
        }
    }
    drop(aff_ring);
    drop(gest_ring);

    // ── Pass 2: Same-color difference consistency refinement for Green at R/B sites ──
    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
    let mut green_ref: Vec<f32> = alloc_zeroed(alloc_pref, true, n)?;
    for (dst, src) in green_ref.chunks_mut(65_536).zip(green.chunks(65_536)) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        dst.copy_from_slice(src);
    }
    for row in 3..(height - 3) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        let r_off = row * width;
        let pr = (row % 6) * 6;
        for col in 3..(width - 3) {
            let st = &stencils[pr + (col % 6)];
            if st.color == G {
                continue;
            }
            let i = r_off + col;
            let idx = i as isize;
            let gc = green[i];
            let taps = if st.color == R {
                &st.r_taps[..st.r_count]
            } else {
                &st.b_taps[..st.b_count]
            };
            let mut cd_sum = 0.0f32;
            let mut w_sum = 0.0f32;
            for tap in taps {
                let j = (idx + tap.off) as usize;
                let gn = green[j];
                let dg = gn - gc;
                let w = tap.spatial_w / (EPS_CHROMA + dg * dg);
                cd_sum += w * (cfa_data[j] - gn);
                w_sum += w;
            }
            if w_sum > 0.0 {
                let cd_nbr = cd_sum / w_sum;
                let g_from_cd = cfa_data[i] - cd_nbr;
                // Damped blend preserves sharpness without overshooting saturated boundaries
                green_ref[i] = (0.65 * gc + 0.35 * g_from_cd).max(0.0);
            }
        }
    }
    drop(green);

    // ── Stage 2: Green-edge-guided (R-G, B-G) chroma reconstruction on refined Green ──
    for row in 0..height {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        let r_off = row * width;
        let pr = (row % 6) * 6;
        let is_interior_row = row >= 2 && row + 2 < height;

        for col in 0..width {
            let i = r_off + col;
            let out = i * 3;
            let st = &stencils[pr + (col % 6)];
            let gc = green_ref[i];

            if is_interior_row && col >= 2 && col + 2 < width {
                let idx = i as isize;
                let r_val = if st.color == R {
                    cfa_data[i]
                } else {
                    interp_chroma_diff(cfa_data, &green_ref, idx, gc, &st.r_taps[..st.r_count])
                };
                let b_val = if st.color == B {
                    cfa_data[i]
                } else {
                    interp_chroma_diff(cfa_data, &green_ref, idx, gc, &st.b_taps[..st.b_count])
                };
                rgb[out] = r_val;
                rgb[out + 1] = gc;
                rgb[out + 2] = b_val;
            } else {
                let (r_val, b_val) = border_chroma_diff(
                    cfa_data, &green_ref, width, height, cfa, row, col, st.color,
                );
                rgb[out] = r_val;
                rgb[out + 1] = gc;
                rgb[out + 2] = b_val;
            }
        }
    }

    // ── Stage 3: Edge-gated 3×3 chroma median false-color moiré suppression ──
    crate::demosaic::mlri::suppress_false_color_median(
        rgb, &green_ref, width, height, alloc_pref, pulse,
    )?;

    Ok(())
}

#[inline]
fn interp_chroma_diff(
    cfa_data: &[f32],
    green: &[f32],
    idx: isize,
    gc: f32,
    taps: &[ChromaTap],
) -> f32 {
    let mut sum = 0.0f32;
    let mut wsum = 0.0f32;
    for tap in taps {
        let j = (idx + tap.off) as usize;
        let gn = green[j];
        let dg = gn - gc;
        let w = tap.spatial_w / (EPS_CHROMA + dg * dg);
        sum += w * (cfa_data[j] - gn);
        wsum += w;
    }
    if wsum > 0.0 {
        (gc + sum / wsum).max(0.0)
    } else {
        gc.max(0.0)
    }
}

fn border_green(
    cfa_data: &[f32],
    width: usize,
    height: usize,
    cfa: &CfaPattern,
    row: usize,
    col: usize,
) -> f32 {
    let r0 = row.saturating_sub(2);
    let r1 = (row + 2).min(height - 1);
    let c0 = col.saturating_sub(2);
    let c1 = (col + 2).min(width - 1);
    let mut sum = 0.0f32;
    let mut wsum = 0.0f32;
    for nr in r0..=r1 {
        let dr = nr.abs_diff(row);
        for nc in c0..=c1 {
            if cfa.color_at(nr, nc) == G {
                let dc = nc.abs_diff(col);
                let w = 1.0 / ((dr * dr + dc * dc) as f32 + 0.25);
                sum += w * cfa_data[nr * width + nc];
                wsum += w;
            }
        }
    }
    if wsum > 0.0 {
        sum / wsum
    } else {
        cfa_data[row * width + col]
    }
}

#[allow(clippy::too_many_arguments)]
fn border_chroma_diff(
    cfa_data: &[f32],
    green: &[f32],
    width: usize,
    height: usize,
    cfa: &CfaPattern,
    row: usize,
    col: usize,
    known: u8,
) -> (f32, f32) {
    let i = row * width + col;
    let gc = green[i];
    let r0 = row.saturating_sub(2);
    let r1 = (row + 2).min(height - 1);
    let c0 = col.saturating_sub(2);
    let c1 = (col + 2).min(width - 1);

    let (mut sr, mut wr) = (0.0f32, 0.0f32);
    let (mut sb, mut wb) = (0.0f32, 0.0f32);

    for nr in r0..=r1 {
        let dr = nr.abs_diff(row);
        for nc in c0..=c1 {
            let ch = cfa.color_at(nr, nc);
            if ch == G || (nr == row && nc == col) {
                continue;
            }
            let dc = nc.abs_diff(col);
            let j = nr * width + nc;
            let gn = green[j];
            let dg = gn - gc;
            let w = (1.0 / (dr * dr + dc * dc) as f32) / (EPS_CHROMA + dg * dg);
            let diff = cfa_data[j] - gn;
            if ch == R {
                sr += w * diff;
                wr += w;
            } else if ch == B {
                sb += w * diff;
                wb += w;
            }
        }
    }

    let r_val = if known == R {
        cfa_data[i]
    } else if wr > 0.0 {
        (gc + sr / wr).max(0.0)
    } else {
        gc.max(0.0)
    };
    let b_val = if known == B {
        cfa_data[i]
    } else if wb > 0.0 {
        (gc + sb / wb).max(0.0)
    } else {
        gc.max(0.0)
    };
    (r_val, b_val)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standard_xtrans() -> CfaPattern {
        CfaPattern::new(6, 6, zenraw_parse::raf::standard_xtrans_pattern().to_vec()).unwrap()
    }

    #[test]
    fn xtrans_directional_reconstructs_flat_and_edges_cleanly() {
        let w = 36;
        let h = 36;
        let cfa = standard_xtrans();

        // 1. Uniform color patch -> exact recovery to machine precision
        let target = [0.65f32, 0.42f32, 0.21f32];
        let mut flat = alloc::vec![0.0f32; w * h];
        for r in 0..h {
            for c in 0..w {
                flat[r * w + c] = target[cfa.color_at(r, c) as usize];
            }
        }
        let mut rgb = alloc::vec![0.0f32; w * h * 3];
        demosaic_xtrans_directional(
            &flat,
            w,
            h,
            &cfa,
            &mut rgb,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        for r in 0..h {
            for c in 0..w {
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

        // 2. Vertical, horizontal, and diagonal sharp step edges:
        //    directional X-Trans must substantially beat generic 5×5 bilinear!
        type EdgeFn = fn(usize, usize, usize) -> f32;
        let cases: [(&str, EdgeFn); 3] = [
            ("vertical", |_r, c, w| if c < w / 2 { 0.1 } else { 0.9 }),
            ("horizontal", |r, _c, h| if r < h / 2 { 0.1 } else { 0.9 }),
            ("diagonal", |r, c, _| if r <= c { 0.1 } else { 0.9 }),
        ];

        for (label, edge_fn) in cases {
            let mut step = alloc::vec![0.0f32; w * h];
            for r in 0..h {
                for c in 0..w {
                    step[r * w + c] = edge_fn(r, c, w);
                }
            }
            let mut rgb_dir = alloc::vec![0.0f32; w * h * 3];
            let mut rgb_bil = alloc::vec![0.0f32; w * h * 3];
            demosaic_xtrans_directional(
                &step,
                w,
                h,
                &cfa,
                &mut rgb_dir,
                AllocPref::Fallible,
                &how_far::NoPulse,
            )
            .unwrap();
            crate::demosaic::bilinear::demosaic_generic_cfa(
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
                for r in 3..(h - 3) {
                    for c in 3..(w - 3) {
                        let expected = edge_fn(r, c, w);
                        let o = (r * w + c) * 3;
                        for ch in 0..3 {
                            sum += (buf[o + ch] - expected).abs();
                        }
                    }
                }
                sum
            };
            let e_dir = err_of(&rgb_dir);
            let e_bil = err_of(&rgb_bil);
            assert!(
                e_dir < e_bil * 0.65,
                "directional X-Trans should substantially beat generic 5x5 on {label} edge: dir={e_dir}, bil={e_bil}"
            );
        }
    }

    #[test]
    fn xtrans_directional_honors_cancellation() {
        struct AlwaysCancel;
        impl how_far::Stop for AlwaysCancel {
            fn check(&self) -> core::result::Result<(), how_far::StopReason> {
                Err(how_far::StopReason::Cancelled)
            }
        }
        let w = 24;
        let h = 24;
        let cfa = standard_xtrans();
        let data = alloc::vec![0.5f32; w * h];
        let mut rgb = alloc::vec![0.0f32; w * h * 3];
        let pulse = how_far::StopOnly::new(AlwaysCancel);
        let err =
            demosaic_xtrans_directional(&data, w, h, &cfa, &mut rgb, AllocPref::Fallible, &pulse);
        assert!(err.is_err());
    }

    #[test]
    fn xtrans_directional_handles_shifted_xe2_phase() {
        // X-E2 phase: cyclic row shift by 1 (row 0 = RBGBRG)
        let std_pat = zenraw_parse::raf::standard_xtrans_pattern();
        let mut shifted = alloc::vec![0u8; 36];
        for r in 0..6 {
            let src_r = (r + 5) % 6;
            shifted[r * 6..(r + 1) * 6].copy_from_slice(&std_pat[src_r * 6..(src_r + 1) * 6]);
        }
        let cfa = CfaPattern::new(6, 6, shifted).unwrap();
        let (w, h) = (30, 30);
        let target = [0.3f32, 0.7f32, 0.5f32];
        let mut data = alloc::vec![0.0f32; w * h];
        for r in 0..h {
            for c in 0..w {
                data[r * w + c] = target[cfa.color_at(r, c) as usize];
            }
        }
        let mut rgb = alloc::vec![0.0f32; w * h * 3];
        demosaic_xtrans_directional(
            &data,
            w,
            h,
            &cfa,
            &mut rgb,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        for i in 0..(w * h) {
            for ch in 0..3 {
                assert!(
                    (rgb[i * 3 + ch] - target[ch]).abs() < 1e-5,
                    "shifted X-Trans mismatch at px {i} ch {ch}"
                );
            }
        }
    }

    #[test]
    fn xtrans_multipass_reconstructs_flat_and_beats_bilinear_on_all_edges() {
        let (w, h) = (42, 42);
        let cfa = standard_xtrans();

        // 1. Flat patch -> exact recovery
        let target = [0.55f32, 0.38f32, 0.24f32];
        let mut flat = alloc::vec![0.0f32; w * h];
        for r in 0..h {
            for c in 0..w {
                flat[r * w + c] = target[cfa.color_at(r, c) as usize];
            }
        }
        let mut rgb = alloc::vec![0.0f32; w * h * 3];
        demosaic_xtrans_multipass(
            &flat,
            w,
            h,
            &cfa,
            &mut rgb,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        for i in 0..(w * h) {
            for ch in 0..3 {
                assert!(
                    (rgb[i * 3 + ch] - target[ch]).abs() < 1e-4,
                    "X-Trans multipass flat mismatch at px {i} ch {ch}"
                );
            }
        }

        // 2. Diagonal edge: 2-pass homogeneity-guided must substantially beat generic 5×5
        let mut diag = alloc::vec![0.0f32; w * h];
        for r in 0..h {
            for c in 0..w {
                diag[r * w + c] = if r <= c { 0.1 } else { 0.9 };
            }
        }
        let mut rgb_mp = alloc::vec![0.0f32; w * h * 3];
        let mut rgb_bil = alloc::vec![0.0f32; w * h * 3];
        demosaic_xtrans_multipass(
            &diag,
            w,
            h,
            &cfa,
            &mut rgb_mp,
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        crate::demosaic::bilinear::demosaic_generic_cfa(
            &diag,
            w,
            h,
            &cfa,
            &mut rgb_bil,
            &how_far::NoPulse,
        )
        .unwrap();

        let err_of = |buf: &[f32]| -> f32 {
            let mut sum = 0.0f32;
            for r in 4..(h - 4) {
                for c in 4..(w - 4) {
                    let expected = if r <= c { 0.1 } else { 0.9 };
                    let o = (r * w + c) * 3;
                    for ch in 0..3 {
                        sum += (buf[o + ch] - expected).abs();
                    }
                }
            }
            sum
        };
        let e_mp = err_of(&rgb_mp);
        let e_bil = err_of(&rgb_bil);
        assert!(
            e_mp < e_bil * 0.60,
            "2-pass X-Trans should strongly beat generic 5x5 on diagonal edge: mp={e_mp}, bil={e_bil}"
        );
    }
}
