//! Execution of Adobe DNG `OpcodeList1`, `OpcodeList2`, and `OpcodeList3`.
//!
//! Implements the essential DNG 1.3–1.7.1 opcodes used by modern cameras and smartphones:
//! - `WarpRectilinear` (Opcode 1 — radial/tangential distortion + per-plane lateral CA via Catmull-Rom)
//! - `WarpFisheye` (Opcode 2 — fisheye distortion + per-plane lateral CA via Catmull-Rom)
//! - `FixVignetteRadial` (Opcode 3)
//! - `FixBadPixelsConstant` (Opcode 4) & `FixBadPixelsList` (Opcode 5)
//! - `MapTable` (Opcode 7) & `MapPolynomial` (Opcode 8)
//! - `GainMap` (Opcode 9 — critical for Samsung/Pixel/iPhone lens shading correction)
//! - `DeltaPerRow` (10), `DeltaPerColumn` (11), `ScalePerRow` (12), `ScalePerColumn` (13)

use alloc::format;
use alloc::vec::Vec;
use whereat::at;
use zenraw_parse::{AllocPref, AreaSpec, DngOpcode, OpcodeEntry, WarpRectilinearPlane};

use crate::error::{DevelopError, Result, alloc_zeroed};

/// Apply DNG `OpcodeList1` in raw sensor domain (before `LinearizationTable` and black/white normalization).
///
/// For `RawData::U16`, bad-pixel opcodes operate directly on raw integer samples (comparing against
/// the raw integer `constant`), while continuous opcodes (`MapTable`, `MapPolynomial`, `GainMap`,
/// `FixVignetteRadial`, `Delta/ScalePerRow/Col`) run on raw values scaled by `1 / max_val` per DNG spec §7.
pub fn apply_opcode_list_1(
    raw: &zenraw_parse::RawImage,
    opcodes: &[OpcodeEntry],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<zenraw_parse::RawData> {
    use zenraw_parse::RawData;

    let w = raw.metadata.width as usize;
    let h = raw.metadata.height as usize;
    let spp = usize::from(raw.metadata.samples_per_pixel);
    let total = w
        .checked_mul(h)
        .and_then(|p| p.checked_mul(spp))
        .ok_or_else(|| {
            at!(DevelopError::OutOfMemory(
                "opcode_list_1 size overflow".into()
            ))
        })?;

    match &raw.data {
        RawData::U16(src) => {
            if src.len() < total {
                return Err(at!(DevelopError::InvalidBuffer(
                    "u16 sensor slice shorter than width*height*spp".into()
                )));
            }
            let bps = raw.metadata.bits_per_sample.clamp(1, 16);
            let max_code = ((1u32 << bps) - 1) as f32;
            let inv_max = 1.0 / max_code;
            let mut work: Vec<f32> = alloc_zeroed(alloc_pref, true, total)?;
            for (dst, &s) in work.iter_mut().zip(&src[..total]) {
                *dst = f32::from(s) * inv_max;
            }
            for entry in opcodes {
                pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
                match &entry.opcode {
                    DngOpcode::FixBadPixelsConstant { constant, .. } => {
                        let target = (*constant as f32) * inv_max;
                        apply_fix_bad_constant(&mut work, w, h, spp, target, pulse)?;
                    }
                    _ => {
                        apply_opcode_list(
                            &mut work,
                            w,
                            h,
                            spp,
                            core::slice::from_ref(entry),
                            alloc_pref,
                            pulse,
                        )?;
                    }
                }
            }
            let mut out_u16: Vec<u16> = alloc_zeroed(alloc_pref, true, total)?;
            for (dst, &v) in out_u16.iter_mut().zip(&work) {
                let scaled = (v * max_code).clamp(0.0, max_code) + 0.5;
                *dst = scaled as u16;
            }
            Ok(RawData::U16(out_u16))
        }
        RawData::F32(src) => {
            if src.len() < total {
                return Err(at!(DevelopError::InvalidBuffer(
                    "f32 sensor slice shorter than width*height*spp".into()
                )));
            }
            let mut work: Vec<f32> = alloc_zeroed(alloc_pref, true, total)?;
            work.copy_from_slice(&src[..total]);
            apply_opcode_list(&mut work, w, h, spp, opcodes, alloc_pref, pulse)?;
            Ok(RawData::F32(work))
        }
        _ => Err(at!(DevelopError::UnsupportedFeature(
            "unsupported RawData sample storage for OpcodeList1".into()
        ))),
    }
}

/// Apply a list of DNG opcodes in-place to a linear `f32` image (`width * height * spp`).
pub fn apply_opcode_list(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    opcodes: &[OpcodeEntry],
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    for entry in opcodes {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        match &entry.opcode {
            DngOpcode::GainMap {
                area,
                map_points_v,
                map_points_h,
                map_spacing_v,
                map_spacing_h,
                map_origin_v,
                map_origin_h,
                map_planes,
                gains,
            } => {
                apply_gain_map(
                    pixels,
                    width,
                    height,
                    spp,
                    area,
                    *map_points_v as usize,
                    *map_points_h as usize,
                    *map_spacing_v,
                    *map_spacing_h,
                    *map_origin_v,
                    *map_origin_h,
                    *map_planes as usize,
                    gains,
                    pulse,
                )?;
            }
            DngOpcode::FixVignetteRadial {
                coeffs,
                center_x,
                center_y,
            } => {
                apply_fix_vignette_radial(
                    pixels, width, height, spp, *coeffs, *center_x, *center_y, pulse,
                )?;
            }
            DngOpcode::MapTable { area, table } => {
                apply_map_table(pixels, width, height, spp, area, table, pulse)?;
            }
            DngOpcode::MapPolynomial { area, coeffs } => {
                apply_map_polynomial(pixels, width, height, spp, area, coeffs, pulse)?;
            }
            DngOpcode::DeltaPerRow { area, deltas } => {
                apply_row_op(pixels, width, height, spp, area, deltas, false, pulse)?;
            }
            DngOpcode::ScalePerRow { area, scales } => {
                apply_row_op(pixels, width, height, spp, area, scales, true, pulse)?;
            }
            DngOpcode::DeltaPerColumn { area, deltas } => {
                apply_col_op(pixels, width, height, spp, area, deltas, false, pulse)?;
            }
            DngOpcode::ScalePerColumn { area, scales } => {
                apply_col_op(pixels, width, height, spp, area, scales, true, pulse)?;
            }
            DngOpcode::FixBadPixelsConstant { constant, .. } => {
                // On normalized data, constant 0 bad pixels can be interpolated from same-phase neighbors.
                let target = (*constant as f32) / 65535.0;
                if *constant == 0 {
                    apply_fix_bad_constant(pixels, width, height, spp, target, pulse)?;
                }
            }
            DngOpcode::FixBadPixelsList {
                bad_points,
                bad_rects,
                ..
            } => {
                apply_fix_bad_list(pixels, width, height, spp, bad_points, bad_rects, pulse)?;
            }
            DngOpcode::WarpRectilinear {
                planes,
                center_x,
                center_y,
            } => {
                if !planes.is_empty() && spp >= 3 {
                    apply_warp_rectilinear(
                        pixels, width, height, spp, planes, *center_x, *center_y, alloc_pref, pulse,
                    )?;
                }
            }
            DngOpcode::WarpFisheye {
                planes,
                center_x,
                center_y,
            } => {
                if !planes.is_empty() && spp >= 3 {
                    apply_warp_fisheye(
                        pixels, width, height, spp, planes, *center_x, *center_y, alloc_pref, pulse,
                    )?;
                }
            }
            DngOpcode::Unknown { id, .. } if !entry.is_optional() => {
                return Err(at!(DevelopError::UnsupportedFeature(format!(
                    "required DNG opcode {id}"
                ))));
            }
            DngOpcode::TrimBounds { .. } => {
                return Err(at!(DevelopError::UnsupportedFeature(
                    "DNG TrimBounds opcode".into()
                )));
            }
            DngOpcode::Unknown { .. } => {}
            _ => {}
        }
    }
    Ok(())
}

type ClampedArea = (usize, usize, usize, usize, usize, usize, usize, usize);

fn clamp_area(area: &AreaSpec, width: usize, height: usize, spp: usize) -> Option<ClampedArea> {
    let top = (area.top as usize).min(height);
    let left = (area.left as usize).min(width);
    let bottom = (area.bottom as usize).min(height);
    let right = (area.right as usize).min(width);
    if bottom <= top || right <= left {
        return None;
    }
    let plane = (area.plane as usize).min(spp);
    let planes = (area.planes as usize).min(spp.saturating_sub(plane));
    if planes == 0 {
        return None;
    }
    let rp = (area.row_pitch as usize).max(1);
    let cp = (area.col_pitch as usize).max(1);
    Some((top, left, bottom, right, plane, planes, rp, cp))
}

#[allow(clippy::too_many_arguments)]
fn apply_gain_map(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    area: &AreaSpec,
    pts_v: usize,
    pts_h: usize,
    spacing_v: f64,
    spacing_h: f64,
    origin_v: f64,
    origin_h: f64,
    map_planes: usize,
    gains: &[f32],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if pts_v == 0 || pts_h == 0 || map_planes == 0 {
        return Ok(());
    }
    if gains.len() < pts_v * pts_h * map_planes {
        return Ok(());
    }
    let Some((top, left, bottom, right, plane, planes, rp, cp)) =
        clamp_area(area, width, height, spp)
    else {
        return Ok(());
    };

    let area_h = (bottom - top) as f64;
    let area_w = (right - left) as f64;
    let sv = if spacing_v.abs() > 1e-12 {
        spacing_v
    } else {
        1.0
    };
    let sh = if spacing_h.abs() > 1e-12 {
        spacing_h
    } else {
        1.0
    };
    let max_v = (pts_v - 1) as f64;
    let max_h = (pts_h - 1) as f64;

    let mut row = top;
    while row < bottom {
        if ((row - top) & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let ry = ((row - top) as f64) / area_h;
        let vf = ((ry - origin_v) / sv).clamp(0.0, max_v);
        let v0 = vf as usize;
        let v1 = (v0 + 1).min(pts_v - 1);
        let dv = (vf - v0 as f64) as f32;

        let mut col = left;
        while col < right {
            let rx = ((col - left) as f64) / area_w;
            let hf = ((rx - origin_h) / sh).clamp(0.0, max_h);
            let h0 = hf as usize;
            let h1 = (h0 + 1).min(pts_h - 1);
            let dh = (hf - h0 as f64) as f32;

            let base = (row * width + col) * spp;
            for p in 0..planes {
                let mp = p.min(map_planes - 1);
                let g00 = gains[(v0 * pts_h + h0) * map_planes + mp];
                let g01 = gains[(v0 * pts_h + h1) * map_planes + mp];
                let g10 = gains[(v1 * pts_h + h0) * map_planes + mp];
                let g11 = gains[(v1 * pts_h + h1) * map_planes + mp];
                let g0 = g00 + (g01 - g00) * dh;
                let g1 = g10 + (g11 - g10) * dh;
                let gain = g0 + (g1 - g0) * dv;
                if gain.is_finite() {
                    pixels[base + plane + p] *= gain;
                }
            }
            col += cp;
        }
        row += rp;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_fix_vignette_radial(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    k: [f64; 5],
    cx_norm: f64,
    cy_norm: f64,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if width == 0 || height == 0 {
        return Ok(());
    }
    let cx = cx_norm * width as f64;
    let cy = cy_norm * height as f64;
    let mx = cx.max(width as f64 - cx);
    let my = cy.max(height as f64 - cy);
    let inv_m2 = 1.0 / (mx * mx + my * my).max(1e-12);

    for row in 0..height {
        if (row & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let dy = row as f64 + 0.5 - cy;
        let dy2 = dy * dy;
        let row_off = row * width * spp;
        for col in 0..width {
            let dx = col as f64 + 0.5 - cx;
            let r2 = (dx * dx + dy2) * inv_m2;
            let gain =
                (1.0 + r2 * (k[0] + r2 * (k[1] + r2 * (k[2] + r2 * (k[3] + r2 * k[4]))))) as f32;
            if gain.is_finite() {
                let base = row_off + col * spp;
                for s in 0..spp {
                    pixels[base + s] *= gain;
                }
            }
        }
    }
    Ok(())
}

fn apply_map_table(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    area: &AreaSpec,
    table: &[u16],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if table.is_empty() {
        return Ok(());
    }
    let Some((top, left, bottom, right, plane, planes, rp, cp)) =
        clamp_area(area, width, height, spp)
    else {
        return Ok(());
    };
    let max_idx = (table.len() - 1) as f32;
    let mut row = top;
    while row < bottom {
        if ((row - top) & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let mut col = left;
        while col < right {
            let base = (row * width + col) * spp;
            for p in 0..planes {
                let x = pixels[base + plane + p].clamp(0.0, 1.0);
                let idx_f = x * max_idx;
                let idx = (idx_f as usize).min(table.len() - 1);
                let next = (idx + 1).min(table.len() - 1);
                let frac = idx_f - idx as f32;
                let v0 = f32::from(table[idx]) / 65535.0;
                let v1 = f32::from(table[next]) / 65535.0;
                pixels[base + plane + p] = v0 + (v1 - v0) * frac;
            }
            col += cp;
        }
        row += rp;
    }
    Ok(())
}

fn apply_map_polynomial(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    area: &AreaSpec,
    coeffs: &[f64],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if coeffs.is_empty() {
        return Ok(());
    }
    let Some((top, left, bottom, right, plane, planes, rp, cp)) =
        clamp_area(area, width, height, spp)
    else {
        return Ok(());
    };
    let mut row = top;
    while row < bottom {
        if ((row - top) & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let mut col = left;
        while col < right {
            let base = (row * width + col) * spp;
            for p in 0..planes {
                let x = f64::from(pixels[base + plane + p]);
                let mut acc = 0.0f64;
                for &c in coeffs.iter().rev() {
                    acc = acc * x + c;
                }
                pixels[base + plane + p] = acc as f32;
            }
            col += cp;
        }
        row += rp;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_row_op(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    area: &AreaSpec,
    vals: &[f32],
    is_scale: bool,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let Some((top, left, bottom, right, plane, planes, rp, cp)) =
        clamp_area(area, width, height, spp)
    else {
        return Ok(());
    };
    let mut row = top;
    let mut vi = 0usize;
    while row < bottom && vi < vals.len() {
        if (vi & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let v = vals[vi];
        let mut col = left;
        while col < right {
            let base = (row * width + col) * spp;
            for p in 0..planes {
                if is_scale {
                    pixels[base + plane + p] *= v;
                } else {
                    pixels[base + plane + p] += v;
                }
            }
            col += cp;
        }
        row += rp;
        vi += 1;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_col_op(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    area: &AreaSpec,
    vals: &[f32],
    is_scale: bool,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let Some((top, left, bottom, right, plane, planes, rp, cp)) =
        clamp_area(area, width, height, spp)
    else {
        return Ok(());
    };
    let mut row = top;
    while row < bottom {
        if ((row - top) & 31) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let mut col = left;
        let mut vi = 0usize;
        while col < right && vi < vals.len() {
            let v = vals[vi];
            let base = (row * width + col) * spp;
            for p in 0..planes {
                if is_scale {
                    pixels[base + plane + p] *= v;
                } else {
                    pixels[base + plane + p] += v;
                }
            }
            col += cp;
            vi += 1;
        }
        row += rp;
    }
    Ok(())
}

fn apply_fix_bad_constant(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    bad_val: f32,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let step = if spp == 1 { 2usize } else { 1usize };
    for row in 0..height {
        if (row & 63) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        for col in 0..width {
            let base = (row * width + col) * spp;
            for s in 0..spp {
                if pixels[base + s] == bad_val {
                    let mut sum = 0.0f32;
                    let mut cnt = 0u32;
                    if row >= step {
                        let v = pixels[((row - step) * width + col) * spp + s];
                        if v != bad_val {
                            sum += v;
                            cnt += 1;
                        }
                    }
                    if row + step < height {
                        let v = pixels[((row + step) * width + col) * spp + s];
                        if v != bad_val {
                            sum += v;
                            cnt += 1;
                        }
                    }
                    if col >= step {
                        let v = pixels[(row * width + col - step) * spp + s];
                        if v != bad_val {
                            sum += v;
                            cnt += 1;
                        }
                    }
                    if col + step < width {
                        let v = pixels[(row * width + col + step) * spp + s];
                        if v != bad_val {
                            sum += v;
                            cnt += 1;
                        }
                    }
                    if cnt > 0 {
                        pixels[base + s] = sum / cnt as f32;
                    }
                }
            }
        }
    }
    Ok(())
}

fn apply_fix_bad_list(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    bad_points: &[(u32, u32)],
    bad_rects: &[[u32; 4]],
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    let step = if spp == 1 { 2usize } else { 1usize };
    let fix_one = |pixels: &mut [f32], r: usize, c: usize| {
        if r >= height || c >= width {
            return;
        }
        let base = (r * width + c) * spp;
        for s in 0..spp {
            let mut sum = 0.0f32;
            let mut cnt = 0u32;
            if r >= step {
                sum += pixels[((r - step) * width + c) * spp + s];
                cnt += 1;
            }
            if r + step < height {
                sum += pixels[((r + step) * width + c) * spp + s];
                cnt += 1;
            }
            if c >= step {
                sum += pixels[(r * width + c - step) * spp + s];
                cnt += 1;
            }
            if c + step < width {
                sum += pixels[(r * width + c + step) * spp + s];
                cnt += 1;
            }
            if cnt > 0 {
                pixels[base + s] = sum / cnt as f32;
            }
        }
    };

    for &(r, c) in bad_points {
        fix_one(pixels, r as usize, c as usize);
    }
    for &[top, left, bottom, right] in bad_rects {
        pulse.check().map_err(|e| at!(DevelopError::from(e)))?;
        let t = (top as usize).min(height);
        let l = (left as usize).min(width);
        let b = (bottom as usize).min(height);
        let r_end = (right as usize).min(width);
        for row in t..b {
            for col in l..r_end {
                fix_one(pixels, row, col);
            }
        }
    }
    Ok(())
}

/// Pure `no_std` IEEE-754 double-precision `sqrt` (exact to < 1 ULP).
#[inline]
fn sqrt_f64(x: f64) -> f64 {
    if x <= 0.0 || !x.is_finite() {
        return 0.0;
    }
    let mut y = f64::from_bits((x.to_bits() >> 1) + 0x1ff8_0000_0000_0000);
    for _ in 0..5 {
        y = 0.5 * (y + x / y);
    }
    y
}

/// Pure `no_std` double-precision `atan(r)` for `r >= 0` (accurate to < 1e-10 across `[0, inf)`).
#[inline]
fn atan_pos_f64(r: f64) -> f64 {
    // Range reduction: atan(x) = pi/2 - atan(1/x) for x > 1;
    // further reduce [0, 1] via atan(x) = pi/6 + atan((sqrt(3)*x - 1) / (sqrt(3) + x)) for x > 0.268
    let (flipped, x) = if r > 1.0 { (true, 1.0 / r) } else { (false, r) };
    const TAN_PI_12: f64 = 0.2679491924311227;
    const SQRT3: f64 = 1.7320508075688772;
    const PI_6: f64 = core::f64::consts::FRAC_PI_6;
    const PI_2: f64 = core::f64::consts::FRAC_PI_2;

    let (shifted, t) = if x > TAN_PI_12 {
        (true, (SQRT3 * x - 1.0) / (SQRT3 + x))
    } else {
        (false, x)
    };
    let t2 = t * t;
    // Odd minimax Taylor series on |t| <= tan(pi/12) ≈ 0.268 (converges to < 1e-12 in 7 terms)
    let mut poly = t
        * (1.0
            + t2 * (-1.0 / 3.0
                + t2 * (1.0 / 5.0
                    + t2 * (-1.0 / 7.0
                        + t2 * (1.0 / 9.0 + t2 * (-1.0 / 11.0 + t2 * (1.0 / 13.0)))))));
    if shifted {
        poly += PI_6;
    }
    if flipped { PI_2 - poly } else { poly }
}

/// Catmull-Rom cubic interpolation weights (`a = -0.5`) for fractional offset `t in [0, 1]`.
#[inline]
fn catmull_rom_weights(t: f64) -> [f64; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    [
        -0.5 * t + t2 - 0.5 * t3,
        1.0 - 2.5 * t2 + 1.5 * t3,
        0.5 * t + 2.0 * t2 - 1.5 * t3,
        -0.5 * t2 + 0.5 * t3,
    ]
}

/// Sample a single channel `ch` from interleaved `src` (`width * height * spp`) at continuous
/// pixel coordinates `(sx, sy)` via Catmull-Rom 4×4 bicubic resampling with border clamping.
#[inline]
fn sample_catmull_rom(
    src: &[f32],
    width: usize,
    height: usize,
    spp: usize,
    ch: usize,
    sx: f64,
    sy: f64,
) -> f32 {
    let max_x = (width - 1) as isize;
    let max_y = (height - 1) as isize;
    let sx_c = sx.clamp(0.0, max_x as f64);
    let sy_c = sy.clamp(0.0, max_y as f64);
    let ix = sx_c as isize;
    let iy = sy_c as isize;
    let fx = sx_c - ix as f64;
    let fy = sy_c - iy as f64;

    let wx = catmull_rom_weights(fx);
    let wy = catmull_rom_weights(fy);

    let mut acc = 0.0f64;
    for (ky, &wy_k) in wy.iter().enumerate() {
        let ry = (iy + ky as isize - 1).clamp(0, max_y) as usize;
        let row_off = ry * width * spp;
        let mut row_acc = 0.0f64;
        for (kx, &wx_k) in wx.iter().enumerate() {
            let rx = (ix + kx as isize - 1).clamp(0, max_x) as usize;
            row_acc += wx_k * f64::from(src[row_off + rx * spp + ch]);
        }
        acc += wy_k * row_acc;
    }
    (acc as f32).max(0.0)
}

/// Execute DNG Opcode 1 (`WarpRectilinear`: radial + tangential distortion & per-plane lateral CA).
#[allow(clippy::too_many_arguments)]
fn apply_warp_rectilinear(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    planes: &[WarpRectilinearPlane],
    center_x: f64,
    center_y: f64,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if width < 2 || height < 2 {
        return Ok(());
    }
    // Check if warp is exact identity (kr0 == 1, all other coeffs == 0) -> zero-cost skip!
    let is_identity = planes.iter().all(|p| {
        (p.radial[0] - 1.0).abs() < 1e-9
            && p.radial[1].abs() < 1e-9
            && p.radial[2].abs() < 1e-9
            && p.radial[3].abs() < 1e-9
            && p.tangential[0].abs() < 1e-9
            && p.tangential[1].abs() < 1e-9
    });
    if is_identity {
        return Ok(());
    }

    let len = width * height * spp;
    let mut src: Vec<f32> = alloc_zeroed(alloc_pref, true, len)?;
    src.copy_from_slice(&pixels[..len]);

    let cx = center_x * width as f64;
    let cy = center_y * height as f64;
    let mx = cx.max(width as f64 - cx);
    let my = cy.max(height as f64 - cy);
    let m = sqrt_f64(mx * mx + my * my).max(1e-12);
    let inv_m = 1.0 / m;

    for row in 0..height {
        if (row & 15) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let dy = (row as f64 + 0.5 - cy) * inv_m;
        let dy2 = dy * dy;
        let row_off = row * width * spp;

        for col in 0..width {
            let dx = (col as f64 + 0.5 - cx) * inv_m;
            let dx2 = dx * dx;
            let r2 = dx2 + dy2;
            let dxy2 = 2.0 * dx * dy;
            let base = row_off + col * spp;

            for ch in 0..spp {
                let p = &planes[ch.min(planes.len() - 1)];
                let [kr0, kr1, kr2, kr3] = p.radial;
                let [kt0, kt1] = p.tangential;
                let f = kr0 + r2 * (kr1 + r2 * (kr2 + r2 * kr3));
                let dx_t = kt0 * dxy2 + kt1 * (r2 + 2.0 * dx2);
                let dy_t = kt1 * dxy2 + kt0 * (r2 + 2.0 * dy2);
                let sx = cx + m * (f * dx + dx_t) - 0.5;
                let sy = cy + m * (f * dy + dy_t) - 0.5;
                pixels[base + ch] = sample_catmull_rom(&src, width, height, spp, ch, sx, sy);
            }
        }
    }
    Ok(())
}

/// Execute DNG Opcode 2 (`WarpFisheye`: equidistant fisheye polynomial + per-plane lateral CA).
#[allow(clippy::too_many_arguments)]
fn apply_warp_fisheye(
    pixels: &mut [f32],
    width: usize,
    height: usize,
    spp: usize,
    planes: &[[f64; 4]],
    center_x: f64,
    center_y: f64,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<()> {
    if width < 2 || height < 2 {
        return Ok(());
    }
    let len = width * height * spp;
    let mut src: Vec<f32> = alloc_zeroed(alloc_pref, true, len)?;
    src.copy_from_slice(&pixels[..len]);

    let cx = center_x * width as f64;
    let cy = center_y * height as f64;
    let mx = cx.max(width as f64 - cx);
    let my = cy.max(height as f64 - cy);
    let m = sqrt_f64(mx * mx + my * my).max(1e-12);
    let inv_m = 1.0 / m;

    for row in 0..height {
        if (row & 15) == 0 {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        }
        let dy = (row as f64 + 0.5 - cy) * inv_m;
        let dy2 = dy * dy;
        let row_off = row * width * spp;

        for col in 0..width {
            let dx = (col as f64 + 0.5 - cx) * inv_m;
            let r = sqrt_f64(dx * dx + dy2);
            let theta = atan_pos_f64(r);
            let t2 = theta * theta;
            let base = row_off + col * spp;

            for ch in 0..spp {
                let [kr0, kr1, kr2, kr3] = planes[ch.min(planes.len() - 1)];
                let poly = kr0 + t2 * (kr1 + t2 * (kr2 + t2 * kr3));
                let scale = if r > 1e-12 { poly * theta / r } else { kr0 };
                let sx = cx + m * (scale * dx) - 0.5;
                let sy = cy + m * (scale * dy) - 0.5;
                pixels[base + ch] = sample_catmull_rom(&src, width, height, spp, ch, sx, sy);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warp_rectilinear_corrects_lateral_ca_and_fisheye_maps_smoothly() {
        let (w, h) = (48usize, 48usize);
        // Synthetic image with a sharp white ring at radius 14px in Green, shifted by
        // lateral CA (+3% radial scale in Red, -3% radial scale in Blue).
        let cx = 24.0f64;
        let cy = 24.0f64;
        let mut rgb = alloc::vec![0.0f32; w * h * 3];
        let scales = [1.03f64, 1.0, 0.97];
        for r in 0..h {
            for c in 0..w {
                let dx = c as f64 + 0.5 - cx;
                let dy = r as f64 + 0.5 - cy;
                let rad = sqrt_f64(dx * dx + dy * dy);
                let base = (r * w + c) * 3;
                for ch in 0..3 {
                    // Genuine radial magnification CA on bandlimited optical ring: I_ch(r) = I(r / scale_ch)
                    let d = (rad / scales[ch] - 14.0) / 2.5;
                    rgb[base + ch] = (1.0 / (1.0 + d * d)) as f32;
                }
            }
        }

        // Measure R-G mismatch before CA warp
        let ca_err = |buf: &[f32]| -> f32 {
            let mut s = 0.0f32;
            for i in 0..(w * h) {
                s += (buf[i * 3] - buf[i * 3 + 1]).abs() + (buf[i * 3 + 2] - buf[i * 3 + 1]).abs();
            }
            s
        };
        let err_before = ca_err(&rgb);

        // Apply WarpRectilinear with per-plane radial kr0 = [1.03, 1.0, 0.97]
        let op = OpcodeEntry {
            id: 1,
            dng_version: [1, 3, 0, 0],
            flags: 0,
            opcode: DngOpcode::WarpRectilinear {
                planes: alloc::vec![
                    WarpRectilinearPlane {
                        radial: [1.03, 0.0, 0.0, 0.0],
                        tangential: [0.0, 0.0]
                    },
                    WarpRectilinearPlane {
                        radial: [1.00, 0.0, 0.0, 0.0],
                        tangential: [0.0, 0.0]
                    },
                    WarpRectilinearPlane {
                        radial: [0.97, 0.0, 0.0, 0.0],
                        tangential: [0.0, 0.0]
                    },
                ],
                center_x: 0.5,
                center_y: 0.5,
            },
        };
        apply_opcode_list(
            &mut rgb,
            w,
            h,
            3,
            &[op],
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        let err_after = ca_err(&rgb);
        assert!(
            err_after < err_before * 0.12,
            "WarpRectilinear lateral CA correction should drop R/B-vs-G error > 8x: before={err_before:.2} after={err_after:.2}"
        );

        // Smoke test WarpFisheye on uniform gray -> stays uniform gray
        let mut gray = alloc::vec![0.5f32; w * h * 3];
        let fish = OpcodeEntry {
            id: 2,
            dng_version: [1, 3, 0, 0],
            flags: 0,
            opcode: DngOpcode::WarpFisheye {
                planes: alloc::vec![[1.0, 0.05, 0.0, 0.0]],
                center_x: 0.5,
                center_y: 0.5,
            },
        };
        apply_opcode_list(
            &mut gray,
            w,
            h,
            3,
            &[fish],
            AllocPref::Fallible,
            &how_far::NoPulse,
        )
        .unwrap();
        for &v in &gray {
            assert!((v - 0.5).abs() < 1e-5, "fisheye warped flat gray to {v}");
        }
    }
}
