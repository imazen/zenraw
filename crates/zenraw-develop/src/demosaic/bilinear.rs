//! Bilinear Bayer demosaic and pattern-agnostic 5×5 CFA demosaic (X-Trans / generic).

use whereat::at;
use zenraw_parse::CfaPattern;

use crate::error::{DevelopError, Result};

const R: u8 = 0;
const G: u8 = 1;
const B: u8 = 2;

/// Fast bilinear Bayer demosaicing into pre-allocated `rgb` (`width * height * 3`).
pub fn demosaic_bayer_bilinear(
    data: &[f32],
    width: usize,
    height: usize,
    cfa: &CfaPattern,
    rgb: &mut [f32],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let tile = [
        [cfa.color_at(0, 0), cfa.color_at(0, 1)],
        [cfa.color_at(1, 0), cfa.color_at(1, 1)],
    ];

    for row in 0..height {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let r_row_has_red = tile[row & 1][0] == R || tile[row & 1][1] == R;
        for col in 0..width {
            let color = tile[row & 1][col & 1];
            let val = data[row * width + col];
            let out = (row * width + col) * 3;

            match color {
                R => {
                    rgb[out] = val;
                    rgb[out + 1] = cross_avg(data, width, height, row, col);
                    rgb[out + 2] = diag_avg(data, width, height, row, col);
                }
                B => {
                    rgb[out] = diag_avg(data, width, height, row, col);
                    rgb[out + 1] = cross_avg(data, width, height, row, col);
                    rgb[out + 2] = val;
                }
                G => {
                    let h_avg = horiz_avg(data, width, row, col);
                    let v_avg = vert_avg(data, width, height, row, col);
                    if r_row_has_red {
                        rgb[out] = h_avg;
                        rgb[out + 1] = val;
                        rgb[out + 2] = v_avg;
                    } else {
                        rgb[out] = v_avg;
                        rgb[out + 1] = val;
                        rgb[out + 2] = h_avg;
                    }
                }
                _ => {
                    rgb[out] = val;
                    rgb[out + 1] = val;
                    rgb[out + 2] = val;
                }
            }
        }
    }
    Ok(())
}

/// Pattern-agnostic 5×5 same-color-neighbor interpolation for X-Trans (6×6) and non-Bayer CFAs.
///
/// Properly guards `known < 3` so 4-color sensors (e.g., RGBE with `E == 3`) never index OOB.
pub fn demosaic_generic_cfa(
    data: &[f32],
    width: usize,
    height: usize,
    cfa: &CfaPattern,
    rgb: &mut [f32],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    for row in 0..height {
        if (row & 15) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let r0 = row.saturating_sub(2);
        let r1 = (row + 2).min(height.saturating_sub(1));
        for col in 0..width {
            let c0 = col.saturating_sub(2);
            let c1 = (col + 2).min(width.saturating_sub(1));

            let mut sum = [0.0f32; 3];
            let mut wsum = [0.0f32; 3];

            for nr in r0..=r1 {
                let dr = nr.abs_diff(row);
                let nr_off = nr * width;
                for nc in c0..=c1 {
                    let dc = nc.abs_diff(col);
                    let ch = cfa.color_at(nr, nc) as usize;
                    let ch = if ch < 3 { ch } else { 1 }; // Map E/W to G safely
                    let d2 = (dr * dr + dc * dc) as f32;
                    let w = 1.0 / (d2 + 0.25);
                    sum[ch] += data[nr_off + nc] * w;
                    wsum[ch] += w;
                }
            }

            let out = (row * width + col) * 3;
            for ch in 0..3 {
                rgb[out + ch] = if wsum[ch] > 0.0 {
                    sum[ch] / wsum[ch]
                } else {
                    0.0
                };
            }
            // Preserve exact measured value at known R/G/B site
            let known = cfa.color_at(row, col) as usize;
            if known < 3 {
                rgb[out + known] = data[row * width + col];
            }
        }
    }
    Ok(())
}

#[inline]
pub(crate) fn cross_avg(data: &[f32], width: usize, height: usize, row: usize, col: usize) -> f32 {
    let mut sum = 0.0f32;
    let mut cnt = 0u32;
    if row > 0 {
        sum += data[(row - 1) * width + col];
        cnt += 1;
    }
    if row + 1 < height {
        sum += data[(row + 1) * width + col];
        cnt += 1;
    }
    if col > 0 {
        sum += data[row * width + col - 1];
        cnt += 1;
    }
    if col + 1 < width {
        sum += data[row * width + col + 1];
        cnt += 1;
    }
    if cnt > 0 { sum / cnt as f32 } else { 0.0 }
}

#[inline]
pub(crate) fn diag_avg(data: &[f32], width: usize, height: usize, row: usize, col: usize) -> f32 {
    let mut sum = 0.0f32;
    let mut cnt = 0u32;
    if row > 0 && col > 0 {
        sum += data[(row - 1) * width + col - 1];
        cnt += 1;
    }
    if row > 0 && col + 1 < width {
        sum += data[(row - 1) * width + col + 1];
        cnt += 1;
    }
    if row + 1 < height && col > 0 {
        sum += data[(row + 1) * width + col - 1];
        cnt += 1;
    }
    if row + 1 < height && col + 1 < width {
        sum += data[(row + 1) * width + col + 1];
        cnt += 1;
    }
    if cnt > 0 { sum / cnt as f32 } else { 0.0 }
}

#[inline]
pub(crate) fn horiz_avg(data: &[f32], width: usize, row: usize, col: usize) -> f32 {
    match (col > 0, col + 1 < width) {
        (true, true) => 0.5 * (data[row * width + col - 1] + data[row * width + col + 1]),
        (true, false) => data[row * width + col - 1],
        (false, true) => data[row * width + col + 1],
        (false, false) => 0.0,
    }
}

#[inline]
pub(crate) fn vert_avg(data: &[f32], width: usize, height: usize, row: usize, col: usize) -> f32 {
    match (row > 0, row + 1 < height) {
        (true, true) => 0.5 * (data[(row - 1) * width + col] + data[(row + 1) * width + col]),
        (true, false) => data[(row - 1) * width + col],
        (false, true) => data[(row + 1) * width + col],
        (false, false) => 0.0,
    }
}
