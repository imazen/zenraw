//! CFA demosaicing (Bayer RCD/MLRI, directional X-Trans, Bilinear, generic 5×5, LinearRaw extract).
//!
//! Default Bayer algorithm is **RCD** (Ratio-Corrected Demosaicing),
//! Implemented from the 4-stage mathematical formulation for fast, sharp reconstruction.

pub mod bilinear;
pub mod mlri;
pub mod rcd;
pub mod xtrans;

use alloc::vec::Vec;
use whereat::at;
use zenraw_parse::{AllocPref, CfaPattern};

use crate::error::{DevelopError, Result, alloc_zeroed};

/// CFA demosaicing algorithm selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DemosaicMethod {
    /// Ratio-Corrected Demosaicing for Bayer and 4-axis directional for X-Trans
    /// (default: sharp, fast, low-overshoot).
    #[default]
    Rcd,
    /// High-accuracy LMMSE + Guided Residual Interpolation (MLRI) for Bayer
    /// and 2-pass homogeneity-guided directional for X-Trans, with edge-gated false-color
    /// median suppression (best detail and chromatic edge fidelity).
    Mlri,
    /// Fast bilinear interpolation (useful for rapid thumbnails/previews).
    Bilinear,
}

/// Demosaic normalized single-channel CFA data into interleaved RGB `f32` (`width * height * 3`).
pub fn demosaic_cfa(
    data: &[f32],
    width: usize,
    height: usize,
    cfa: &CfaPattern,
    method: DemosaicMethod,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<f32>> {
    if data.len() < width.saturating_mul(height) {
        return Err(at!(DevelopError::InvalidBuffer(
            "CFA input slice shorter than width * height".into()
        )));
    }
    let out_len = width
        .checked_mul(height)
        .and_then(|p| p.checked_mul(3))
        .ok_or_else(|| at!(DevelopError::OutOfMemory("RGB buffer overflow".into())))?;
    let mut rgb: Vec<f32> = alloc_zeroed(alloc_pref, true, out_len)?;

    if cfa.is_bayer() {
        match method {
            DemosaicMethod::Rcd => {
                rcd::demosaic_bayer_rcd(data, width, height, cfa, &mut rgb, alloc_pref, pulse)?;
            }
            DemosaicMethod::Mlri => {
                mlri::demosaic_bayer_mlri(data, width, height, cfa, &mut rgb, alloc_pref, pulse)?;
            }
            DemosaicMethod::Bilinear => {
                bilinear::demosaic_bayer_bilinear(data, width, height, cfa, &mut rgb, pulse)?;
            }
        }
    } else if cfa.is_xtrans() {
        match method {
            DemosaicMethod::Rcd => {
                xtrans::demosaic_xtrans_directional(
                    data, width, height, cfa, &mut rgb, alloc_pref, pulse,
                )?;
            }
            DemosaicMethod::Mlri => {
                xtrans::demosaic_xtrans_multipass(
                    data, width, height, cfa, &mut rgb, alloc_pref, pulse,
                )?;
            }
            DemosaicMethod::Bilinear => {
                bilinear::demosaic_generic_cfa(data, width, height, cfa, &mut rgb, pulse)?;
            }
        }
    } else {
        bilinear::demosaic_generic_cfa(data, width, height, cfa, &mut rgb, pulse)?;
    }

    pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
    Ok(rgb)
}

/// Extract interleaved 3-channel RGB from multi-sample LinearRaw (`spp >= 3`) or monochrome (`spp == 1`).
pub fn extract_linear_rgb(
    data: &[f32],
    width: usize,
    height: usize,
    spp: usize,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> Result<Vec<f32>> {
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| at!(DevelopError::OutOfMemory("pixel count overflow".into())))?;
    let out_len = pixels
        .checked_mul(3)
        .ok_or_else(|| at!(DevelopError::OutOfMemory("RGB length overflow".into())))?;
    let mut rgb: Vec<f32> = alloc_zeroed(alloc_pref, true, out_len)?;

    if spp == 3 && data.len() >= out_len {
        for (src_chunk, dst_chunk) in data[..out_len]
            .chunks(3 * (1 << 16))
            .zip(rgb.chunks_mut(3 * (1 << 16)))
        {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
            dst_chunk.copy_from_slice(src_chunk);
        }
        return Ok(rgb);
    }

    if spp == 1 && data.len() >= pixels {
        for batch_start in (0..pixels).step_by(1 << 16) {
            pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
            let end = pixels.min(batch_start + (1 << 16));
            for (i, &v) in data.iter().enumerate().take(end).skip(batch_start) {
                let o = i * 3;
                rgb[o] = v;
                rgb[o + 1] = v;
                rgb[o + 2] = v;
            }
        }
        return Ok(rgb);
    }

    // General spp >= 3 (drop extra channels beyond RGB)
    for batch_start in (0..pixels).step_by(1 << 16) {
        pulse.check().map_err(|r| at!(DevelopError::from(r)))?;
        let end = pixels.min(batch_start + (1 << 16));
        for i in batch_start..end {
            let s = i * spp;
            let o = i * 3;
            rgb[o] = data.get(s).copied().unwrap_or(0.0);
            rgb[o + 1] = data.get(s + 1).copied().unwrap_or(0.0);
            rgb[o + 2] = data.get(s + 2).copied().unwrap_or(0.0);
        }
    }
    Ok(rgb)
}
