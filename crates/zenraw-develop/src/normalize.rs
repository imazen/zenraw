//! Sensor linearization, black/white level subtraction, and SIMD normalization.
//!
//! Uses `archmage` `#[attune]` + `magetypes` `f32x8` with ordered comparisons
//! (`simd_lt` / `simd_gt` + `blend`) so special values (`-0.0`, NaN payloads)
//! Match scalar `f32::clamp` bit-for-bit across x86-64-v3, NEON, WASM128, and scalar.

use alloc::vec::Vec;
use archmage::prelude::*;
use whereat::at;
use zenraw_parse::{AllocPref, RawData, RawImage, RawMetadata};

use crate::error::{DevelopError, Result, alloc_zeroed};

/// Normalize raw sensor samples (`u16` or `f32`) to linear `[0.0, 1.0]` (or unclamped
/// upper range when `clamp_upper == false` for highlight recovery / float HDR DNGs).
///
/// Applies in DNG specification order:
/// 1. `LinearizationTable` LUT (if present on integer raw data)
/// 2. Per-CFA-position `BlackLevel` + `BlackLevelDeltaV[row]` + `BlackLevelDeltaH[col]`
///    (with fallback to optical `MaskedAreas` median/mean if `BlackLevel` is zero and
///    masked areas exist — only when explicitly zero-defaulted)
/// 3. Division by `WhiteLevel[channel] - black_level`
pub fn normalize_sensor(
    raw: &RawImage,
    clamp_upper: bool,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<f32>> {
    normalize_samples(&raw.data, &raw.metadata, clamp_upper, alloc_pref, pulse)
}

pub(crate) fn normalize_samples(
    data: &RawData,
    meta: &RawMetadata,
    clamp_upper: bool,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<f32>> {
    let w = meta.width as usize;
    let h = meta.height as usize;
    let spp = usize::from(meta.samples_per_pixel);
    let total = w
        .checked_mul(h)
        .and_then(|p| p.checked_mul(spp))
        .ok_or_else(|| at!(DevelopError::OutOfMemory("sensor buffer overflow".into())))?;

    let mut out: Vec<f32> = alloc_zeroed(alloc_pref, true, total)?;
    let bl = &meta.black_level;
    let wl = &meta.white_level;
    let lin_lut = meta.linearization_table.as_deref();

    // Fast path: uniform black & white level, no deltas, no LUT, float input
    let is_uniform_bl = bl.delta_h.is_empty()
        && bl.delta_v.is_empty()
        && bl.levels.iter().all(|&v| v == bl.levels[0]);
    let is_uniform_wl = wl.iter().all(|&v| v == wl[0]);

    if let RawData::F32(src) = data
        && is_uniform_bl
        && is_uniform_wl
        && lin_lut.is_none()
        && clamp_upper
        && src.len() == total
    {
        let black = bl.levels.first().copied().unwrap_or(0.0) as f32;
        let white = wl.first().copied().unwrap_or(1.0) as f32;
        let range = (white - black).max(1e-6);
        let inv_range = 1.0 / range;
        normalize_uniform_f32_into(src, black, inv_range, &mut out, pulse)?;
        return Ok(out);
    }

    let rep_r = bl.repeat_dim[0].max(1);
    let rep_c = bl.repeat_dim[1].max(1);
    let default_wl = wl.first().copied().unwrap_or(65535.0);
    // Per DNG 1.7.1 spec, BlackLevelRepeatDim, BlackLevelDeltaV, and BlackLevelDeltaH
    // are anchored at the top-left corner of ActiveArea.
    let (aa_top, aa_left) = if meta.dng_version.is_some() {
        (meta.active_area[0] as usize, meta.active_area[1] as usize)
    } else {
        (0, 0)
    };
    let r_phase = (rep_r - (aa_top % rep_r)) % rep_r;
    let c_phase = (rep_c - (aa_left % rep_c)) % rep_c;

    // Fast SIMD path for 1-spp U16 Bayer/CFA with uniform or 2×2 BlackLevel, uniform WhiteLevel, no deltas/LUT.
    if let RawData::U16(src) = data
        && spp == 1
        && src.len() == total
        && lin_lut.is_none()
        && bl.delta_h.is_empty()
        && bl.delta_v.is_empty()
        && is_uniform_wl
        && (rep_r == 1 || rep_r == 2)
        && (rep_c == 1 || rep_c == 2)
    {
        let get_bl = |r: usize, c: usize| -> f32 {
            let idx = ((r + r_phase) % rep_r) * rep_c + ((c + c_phase) % rep_c);
            bl.levels
                .get(idx)
                .or_else(|| bl.levels.first())
                .copied()
                .unwrap_or(0.0) as f32
        };
        let wl0 = default_wl as f32;
        let bl_rows = [[get_bl(0, 0), get_bl(0, 1)], [get_bl(1, 0), get_bl(1, 1)]];
        let inv_rows = [
            [
                1.0 / (wl0 - bl_rows[0][0]).max(1.0),
                1.0 / (wl0 - bl_rows[0][1]).max(1.0),
            ],
            [
                1.0 / (wl0 - bl_rows[1][0]).max(1.0),
                1.0 / (wl0 - bl_rows[1][1]).max(1.0),
            ],
        ];
        normalize_u16_bayer_simd(src, w, h, bl_rows, inv_rows, clamp_upper, &mut out, pulse)?;
        return Ok(out);
    }

    match data {
        RawData::U16(src) => {
            if src.len() < total {
                return Err(at!(DevelopError::InvalidBuffer(
                    "u16 sensor slice shorter than width*height*spp".into()
                )));
            }
            for row in 0..h {
                if (row & 31) == 0 {
                    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                }
                let dv = row
                    .checked_sub(aa_top)
                    .and_then(|i| bl.delta_v.get(i))
                    .copied()
                    .unwrap_or(0.0);
                let br = (row + r_phase) % rep_r;
                let row_off = row * w * spp;

                for col in 0..w {
                    let dh = col
                        .checked_sub(aa_left)
                        .and_then(|i| bl.delta_h.get(i))
                        .copied()
                        .unwrap_or(0.0);
                    let bc = (col + c_phase) % rep_c;
                    let pix_off = row_off + col * spp;

                    for s in 0..spp {
                        let raw_u16 = src[pix_off + s];
                        let lin = match lin_lut {
                            Some(lut) if !lut.is_empty() => {
                                f64::from(lut[(raw_u16 as usize).min(lut.len() - 1)])
                            }
                            _ => f64::from(raw_u16),
                        };
                        let bl_idx = (br * rep_c + bc) * spp + s;
                        let base_bl = bl
                            .levels
                            .get(bl_idx)
                            .or_else(|| bl.levels.get(s))
                            .or_else(|| bl.levels.first())
                            .copied()
                            .unwrap_or(0.0);
                        let eff_bl = base_bl + dv + dh;
                        let eff_wl = wl.get(s).copied().unwrap_or(default_wl);
                        let denom = (eff_wl - eff_bl).max(1.0);
                        let norm = ((lin - eff_bl) / denom) as f32;
                        out[pix_off + s] = if clamp_upper {
                            norm.clamp(0.0, 1.0)
                        } else {
                            norm.max(0.0)
                        };
                    }
                }
            }
        }
        RawData::F32(src) => {
            if src.len() < total {
                return Err(at!(DevelopError::InvalidBuffer(
                    "f32 sensor slice shorter than width*height*spp".into()
                )));
            }
            for row in 0..h {
                if (row & 31) == 0 {
                    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                }
                let dv = row
                    .checked_sub(aa_top)
                    .and_then(|i| bl.delta_v.get(i))
                    .copied()
                    .unwrap_or(0.0);
                let br = (row + r_phase) % rep_r;
                let row_off = row * w * spp;

                for col in 0..w {
                    let dh = col
                        .checked_sub(aa_left)
                        .and_then(|i| bl.delta_h.get(i))
                        .copied()
                        .unwrap_or(0.0);
                    let bc = (col + c_phase) % rep_c;
                    let pix_off = row_off + col * spp;

                    for s in 0..spp {
                        let val = f64::from(src[pix_off + s]);
                        let bl_idx = (br * rep_c + bc) * spp + s;
                        let base_bl = bl
                            .levels
                            .get(bl_idx)
                            .or_else(|| bl.levels.get(s))
                            .or_else(|| bl.levels.first())
                            .copied()
                            .unwrap_or(0.0);
                        let eff_bl = base_bl + dv + dh;
                        let eff_wl = wl.get(s).copied().unwrap_or(1.0);
                        let denom = (eff_wl - eff_bl).max(1e-6);
                        let norm = ((val - eff_bl) / denom) as f32;
                        out[pix_off + s] = if clamp_upper {
                            norm.clamp(0.0, 1.0)
                        } else {
                            norm.max(0.0)
                        };
                    }
                }
            }
        }
        _ => {
            return Err(at!(DevelopError::UnsupportedFeature(
                "unsupported RawData sample storage variant".into()
            )));
        }
    }

    Ok(out)
}

/// Normalize uniform `f32` samples `(v - black) * inv_range` clamped to `[0, 1]`,
/// matching scalar `f32::clamp` bit-for-bit on `-0.0`, `±inf`, and NaN payloads.
pub fn normalize_uniform_f32_into(
    src: &[f32],
    black: f32,
    inv_range: f32,
    dst: &mut [f32],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    attuned!(normalize_uniform_kernel(src, black, inv_range, dst, pulse))
        .map_err(|r| at!(DevelopError::from(r)))
}

#[attune(_*_t, define(f32x8))]
fn normalize_uniform_kernel(
    token: Token,
    src: &[f32],
    black: f32,
    inv_range: f32,
    dst: &mut [f32],
    pulse: &dyn how_far::Pulse,
) -> core::result::Result<(), enough::StopReason> {
    let black_v = f32x8::splat_t(token, black);
    let inv_range_v = f32x8::splat_t(token, inv_range);
    let zero = f32x8::zero_t(token);
    let one = f32x8::splat_t(token, 1.0);

    let (src_chunks, src_tail) = f32x8::partition_slice_t(token, src);
    let (dst_chunks, dst_tail) = f32x8::partition_slice_mut_t(token, dst);

    for (sc, dc) in src_chunks
        .chunks(1 << 15)
        .zip(dst_chunks.chunks_mut(1 << 15))
    {
        pulse.check()?;
        for (s, d) in sc.iter().zip(dc.iter_mut()) {
            let v = f32x8::load_t(token, s);
            let norm = (v - black_v) * inv_range_v;
            // Ordered comparisons match scalar f32::clamp on -0.0 and NaN payloads.
            let lo = f32x8::blend(norm.simd_lt(zero), zero, norm);
            let clamped = f32x8::blend(lo.simd_gt(one), one, lo);
            clamped.store(d);
        }
    }
    if !src_tail.is_empty() {
        normalize_tail_scalar(src_tail, dst_tail, black, inv_range);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn normalize_tail_scalar(src: &[f32], dst: &mut [f32], black: f32, inv_range: f32) {
    for (s, d) in src.iter().zip(dst.iter_mut()) {
        *d = ((*s - black) * inv_range).clamp(0.0, 1.0);
    }
}

/// Compact parameter bundle for `normalize_u16_bayer_kernel`.
#[derive(Clone, Copy)]
struct U16NormParams {
    width: usize,
    height: usize,
    bl_rows: [[f32; 2]; 2],
    inv_rows: [[f32; 2]; 2],
    clamp_upper: bool,
}

/// Normalize 1-spp `u16` Bayer/CFA sensor data with per-2×2-phase black & inverse range via SIMD.
#[allow(clippy::too_many_arguments)]
fn normalize_u16_bayer_simd(
    src: &[u16],
    width: usize,
    height: usize,
    bl_rows: [[f32; 2]; 2],
    inv_rows: [[f32; 2]; 2],
    clamp_upper: bool,
    dst: &mut [f32],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let params = U16NormParams {
        width,
        height,
        bl_rows,
        inv_rows,
        clamp_upper,
    };
    attuned!(normalize_u16_bayer_kernel(src, params, dst, pulse))
        .map_err(|r| at!(DevelopError::from(r)))
}

#[attune(_*_t, define(f32x8))]
fn normalize_u16_bayer_kernel(
    token: Token,
    src: &[u16],
    params: U16NormParams,
    dst: &mut [f32],
    pulse: &dyn how_far::Pulse,
) -> core::result::Result<(), enough::StopReason> {
    let U16NormParams {
        width,
        height,
        bl_rows,
        inv_rows,
        clamp_upper,
    } = params;
    let zero = f32x8::zero_t(token);
    let one = f32x8::splat_t(token, 1.0);
    let bl_v = [
        f32x8::from_array_t(
            token,
            [
                bl_rows[0][0],
                bl_rows[0][1],
                bl_rows[0][0],
                bl_rows[0][1],
                bl_rows[0][0],
                bl_rows[0][1],
                bl_rows[0][0],
                bl_rows[0][1],
            ],
        ),
        f32x8::from_array_t(
            token,
            [
                bl_rows[1][0],
                bl_rows[1][1],
                bl_rows[1][0],
                bl_rows[1][1],
                bl_rows[1][0],
                bl_rows[1][1],
                bl_rows[1][0],
                bl_rows[1][1],
            ],
        ),
    ];
    let inv_v = [
        f32x8::from_array_t(
            token,
            [
                inv_rows[0][0],
                inv_rows[0][1],
                inv_rows[0][0],
                inv_rows[0][1],
                inv_rows[0][0],
                inv_rows[0][1],
                inv_rows[0][0],
                inv_rows[0][1],
            ],
        ),
        f32x8::from_array_t(
            token,
            [
                inv_rows[1][0],
                inv_rows[1][1],
                inv_rows[1][0],
                inv_rows[1][1],
                inv_rows[1][0],
                inv_rows[1][1],
                inv_rows[1][0],
                inv_rows[1][1],
            ],
        ),
    ];

    for row in 0..height {
        if (row & 63) == 0 {
            pulse.check()?;
        }
        let rp = row & 1;
        let b_vec = bl_v[rp];
        let i_vec = inv_v[rp];
        let off = row * width;
        let s_row = &src[off..off + width];
        let d_row = &mut dst[off..off + width];

        let mut col = 0usize;
        while col + 8 <= width {
            let v = f32x8::from_array_t(
                token,
                [
                    f32::from(s_row[col]),
                    f32::from(s_row[col + 1]),
                    f32::from(s_row[col + 2]),
                    f32::from(s_row[col + 3]),
                    f32::from(s_row[col + 4]),
                    f32::from(s_row[col + 5]),
                    f32::from(s_row[col + 6]),
                    f32::from(s_row[col + 7]),
                ],
            );
            let norm = (v - b_vec) * i_vec;
            let lo = f32x8::blend(norm.simd_lt(zero), zero, norm);
            let out_v = if clamp_upper {
                f32x8::blend(lo.simd_gt(one), one, lo)
            } else {
                lo
            };
            out_v.store((&mut d_row[col..col + 8]).try_into().unwrap());
            col += 8;
        }
        while col < width {
            let norm = (f32::from(s_row[col]) - bl_rows[rp][col & 1]) * inv_rows[rp][col & 1];
            d_row[col] = if clamp_upper {
                norm.clamp(0.0, 1.0)
            } else {
                norm.max(0.0)
            };
            col += 1;
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "_dev"))]
mod tests {
    use super::*;
    use archmage::testing::{CompileTimePolicy, for_each_token_permutation};

    #[test]
    fn normalize_simd_matches_scalar_bits_for_special_values() {
        let specials = [
            f32::NEG_INFINITY,
            -1.0,
            -0.0,
            0.0,
            0.25,
            1.0,
            2.0,
            f32::INFINITY,
            f32::NAN,
            f32::from_bits(0x7fc0_1234),
            f32::MIN_POSITIVE,
            f32::from_bits(1),
        ];
        let check = || {
            for len in 1..=35 {
                let input: Vec<f32> = (0..len).map(|i| specials[i % specials.len()]).collect();
                let expected: Vec<u32> = input
                    .iter()
                    .map(|&v| ((v - 0.0) * 1.0).clamp(0.0, 1.0).to_bits())
                    .collect();
                let mut out = alloc::vec![0.0f32; len];
                normalize_uniform_f32_into(&input, 0.0, 1.0, &mut out, &how_far::NoPulse).unwrap();
                let actual: Vec<u32> = out.iter().map(|v| v.to_bits()).collect();
                assert_eq!(actual, expected, "mismatch at len={len}");
            }
        };
        let report = for_each_token_permutation(CompileTimePolicy::WarnStderr, |_| check());
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        assert!(report.permutations_run >= 2);
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        assert!(report.permutations_run >= 1);
    }

    #[test]
    fn normalize_u16_bayer_simd_matches_scalar_exact() {
        let (w, h) = (35usize, 18usize);
        let src: Vec<u16> = (0..w * h)
            .map(|i| ((i * 257 + 13) % 16384) as u16)
            .collect();
        let bl = [[512.0f32, 513.0], [514.0, 511.0]];
        let wl = 14335.0f32;
        let inv = [
            [1.0 / (wl - bl[0][0]), 1.0 / (wl - bl[0][1])],
            [1.0 / (wl - bl[1][0]), 1.0 / (wl - bl[1][1])],
        ];
        for clamp_upper in [true, false] {
            let mut expected = alloc::vec![0.0f32; w * h];
            for r in 0..h {
                for c in 0..w {
                    let v = (f32::from(src[r * w + c]) - bl[r & 1][c & 1]) * inv[r & 1][c & 1];
                    expected[r * w + c] = if clamp_upper {
                        v.clamp(0.0, 1.0)
                    } else {
                        v.max(0.0)
                    };
                }
            }
            let report = for_each_token_permutation(CompileTimePolicy::WarnStderr, |_| {
                let mut out = alloc::vec![0.0f32; w * h];
                normalize_u16_bayer_simd(
                    &src,
                    w,
                    h,
                    bl,
                    inv,
                    clamp_upper,
                    &mut out,
                    &how_far::NoPulse,
                )
                .unwrap();
                for (i, (&a, &b)) in out.iter().zip(expected.iter()).enumerate() {
                    assert_eq!(
                        a.to_bits(),
                        b.to_bits(),
                        "u16 SIMD mismatch at {i} clamp={clamp_upper}"
                    );
                }
            });
            assert!(report.warnings.is_empty(), "{:?}", report.warnings);
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            assert!(report.permutations_run >= 2);
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            assert!(report.permutations_run >= 1);
        }
    }
}
