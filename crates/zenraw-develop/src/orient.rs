//! Crop (`ActiveArea` + `DefaultCrop`) and EXIF orientation (1–8) transforms.
//!
//! Includes both tight-buffer `f32` RGB orientation and format-agnostic `PixelBuf`
//! Orientation that preserves `SampleClaims`, `ColorOrigin`, and HDR metadata.

use alloc::vec::Vec;
use whereat::{ResultAtExt, at};
use zenpixels::{PixelBuf, PixelFormat};
use zenraw_parse::AllocPref;

use crate::error::{DevelopError, Result, alloc_zeroed};

/// Crop interleaved 3-channel RGB `f32` buffer to `(x0, y0, crop_w, crop_h)`.
#[allow(clippy::too_many_arguments)]
pub fn crop_rgb_f32(
    rgb: Vec<f32>,
    width: usize,
    height: usize,
    x0: usize,
    y0: usize,
    crop_w: usize,
    crop_h: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<(Vec<f32>, usize, usize)> {
    let x0 = x0.min(width);
    let y0 = y0.min(height);
    let cw = crop_w.min(width - x0);
    let ch = crop_h.min(height - y0);
    if cw == 0 || ch == 0 {
        return Ok((rgb, width, height));
    }
    if x0 == 0 && y0 == 0 && cw == width && ch == height {
        return Ok((rgb, width, height));
    }

    let total = cw
        .checked_mul(ch)
        .and_then(|p| p.checked_mul(3))
        .ok_or_else(|| at!(DevelopError::OutOfMemory("crop buffer overflow".into())))?;
    let mut out: Vec<f32> = alloc_zeroed(alloc_pref, true, total)?;
    let row_elems = cw * 3;
    for r in 0..ch {
        if (r & 63) == 0 {
            pulse.check().map_err(|e| at!(DevelopError::from(e)))?;
        }
        let src_off = ((y0 + r) * width + x0) * 3;
        let dst_off = r * row_elems;
        out[dst_off..dst_off + row_elems].copy_from_slice(&rgb[src_off..src_off + row_elems]);
    }
    Ok((out, cw, ch))
}

/// Apply EXIF orientation (1..=8) to interleaved RGB `f32` pixels.
///
/// Orientations 2, 3, 4 operate in-place; orientations 5..=8 swap `(width, height)`.
pub fn apply_orientation_rgb_f32(
    mut rgb: Vec<f32>,
    width: usize,
    height: usize,
    orientation: u16,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<(Vec<f32>, usize, usize)> {
    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
    let w = width;
    let h = height;
    match orientation {
        0 | 1 => Ok((rgb, w, h)),
        2 => {
            // Horizontal flip
            for r in 0..h {
                if (r & 63) == 0 {
                    pulse.check().map_err(|e| at!(DevelopError::from(e)))?;
                }
                let row = &mut rgb[r * w * 3..(r + 1) * w * 3];
                for c in 0..(w / 2) {
                    let a = c * 3;
                    let b = (w - 1 - c) * 3;
                    row.swap(a, b);
                    row.swap(a + 1, b + 1);
                    row.swap(a + 2, b + 2);
                }
            }
            Ok((rgb, w, h))
        }
        3 => {
            // Rotate 180
            let npix = w * h;
            for i in 0..(npix / 2) {
                if (i & 65_535) == 0 {
                    pulse.check().map_err(|e| at!(DevelopError::from(e)))?;
                }
                let a = i * 3;
                let b = (npix - 1 - i) * 3;
                rgb.swap(a, b);
                rgb.swap(a + 1, b + 1);
                rgb.swap(a + 2, b + 2);
            }
            Ok((rgb, w, h))
        }
        4 => {
            // Vertical flip
            let row_len = w * 3;
            for r in 0..(h / 2) {
                if (r & 31) == 0 {
                    pulse.check().map_err(|e| at!(DevelopError::from(e)))?;
                }
                let (head, tail) = rgb.split_at_mut((h - 1 - r) * row_len);
                let top = &mut head[r * row_len..(r + 1) * row_len];
                let bot = &mut tail[..row_len];
                top.swap_with_slice(bot);
            }
            Ok((rgb, w, h))
        }
        5..=8 => {
            let new_w = h;
            let new_h = w;
            let mut out: Vec<f32> = alloc_zeroed(alloc_pref, true, rgb.len())?;
            for dr in 0..new_h {
                if (dr & 31) == 0 {
                    pulse.check().map_err(|e| at!(DevelopError::from(e)))?;
                }
                for dc in 0..new_w {
                    let (sr, sc) = match orientation {
                        5 => (dc, dr),
                        6 => (h - 1 - dc, dr),
                        7 => (h - 1 - dc, w - 1 - dr),
                        8 => (dc, w - 1 - dr),
                        _ => unreachable!(),
                    };
                    let src = (sr * w + sc) * 3;
                    let dst = (dr * new_w + dc) * 3;
                    out[dst] = rgb[src];
                    out[dst + 1] = rgb[src + 1];
                    out[dst + 2] = rgb[src + 2];
                }
            }
            Ok((out, new_w, new_h))
        }
        _ => Ok((rgb, w, h)),
    }
}

/// Apply EXIF orientation (1..=8) to any `zenpixels::PixelBuf`, preserving exact
/// pixel bytes, `PixelFormat`, `SampleClaims`, and `ColorOrigin`.
pub fn apply_orientation_pixelbuf(
    buf: PixelBuf,
    orientation: u16,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<PixelBuf> {
    if orientation <= 1 || orientation > 8 {
        return Ok(buf);
    }
    let w = buf.width() as usize;
    let h = buf.height() as usize;
    let fmt: PixelFormat = buf.format().clone();
    let bpp = fmt.bytes_per_pixel();
    let claims = buf.attached_claims();
    let origin = buf.origin().clone();

    let (new_w, new_h) = if orientation >= 5 { (h, w) } else { (w, h) };
    let total_bytes = new_w
        .checked_mul(new_h)
        .and_then(|p| p.checked_mul(bpp))
        .ok_or_else(|| {
            at!(DevelopError::OutOfMemory(
                "orientation buffer overflow".into()
            ))
        })?;
    let mut dst: Vec<u8> = alloc_zeroed(alloc_pref, true, total_bytes)?;

    let view = buf.as_view();
    for dr in 0..new_h {
        if (dr & 31) == 0 {
            pulse.check().map_err(|e| at!(DevelopError::from(e)))?;
        }
        let dst_row = &mut dst[dr * new_w * bpp..(dr + 1) * new_w * bpp];
        for dc in 0..new_w {
            let (sr, sc) = match orientation {
                2 => (dr, w - 1 - dc),
                3 => (h - 1 - dr, w - 1 - dc),
                4 => (h - 1 - dr, dc),
                5 => (dc, dr),
                6 => (h - 1 - dc, dr),
                7 => (h - 1 - dc, w - 1 - dr),
                8 => (dc, w - 1 - dr),
                _ => (dr, dc),
            };
            let src_row = view.row(sr as u32);
            let s_off = sc * bpp;
            let d_off = dc * bpp;
            dst_row[d_off..d_off + bpp].copy_from_slice(&src_row[s_off..s_off + bpp]);
        }
    }

    let mut out = PixelBuf::from_bytes(dst, new_w as u32, new_h as u32, fmt)
        .map_err_at(DevelopError::from)?
        .with_origin(origin);
    out.assume_claims(claims);
    Ok(out)
}
