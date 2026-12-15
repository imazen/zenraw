//! Parser for Adobe DNG `OpcodeList1`, `OpcodeList2`, and `OpcodeList3`.
//!
//! Per DNG Specification (Chapter 7, "Opcodes"), every opcode list is stored in
//! **big-endian** byte order regardless of the enclosing TIFF file's endianness.

use alloc::format;
use alloc::vec::Vec;
use whereat::at;

use crate::error::{AllocPref, LimitKind, ParseError, Result, vec_with_capacity};

/// Maximum opcodes accepted in a single list (DoS guard).
const MAX_OPCODES_PER_LIST: usize = 256;
/// Maximum scalar floats accepted in a single `GainMap` (16M entries = 64 MiB).
const MAX_GAIN_MAP_FLOATS: usize = 16 * 1024 * 1024;
/// Maximum entries in a `FixBadPixelsList` or `MapTable`.
const MAX_LIST_ENTRIES: usize = 1_048_576;

/// Rectangular sub-area + plane range shared by many DNG opcodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AreaSpec {
    pub top: u32,
    pub left: u32,
    pub bottom: u32,
    pub right: u32,
    pub plane: u32,
    pub planes: u32,
    pub row_pitch: u32,
    pub col_pitch: u32,
}

/// Per-plane distortion coefficients for `WarpRectilinear` (opcode 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WarpRectilinearPlane {
    /// Radial coefficients `[kr0, kr1, kr2, kr3]`.
    pub radial: [f64; 4],
    /// Tangential coefficients `[kt0, kt1]`.
    pub tangential: [f64; 2],
}

/// Parsed DNG Opcode (Adobe DNG Specification 1.3–1.7.1).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum DngOpcode {
    /// Opcode 1: Brown-Conrady rectilinear lens distortion + lateral CA warp.
    WarpRectilinear {
        planes: Vec<WarpRectilinearPlane>,
        center_x: f64,
        center_y: f64,
    },
    /// Opcode 2: Fisheye lens warp.
    WarpFisheye {
        planes: Vec<[f64; 4]>,
        center_x: f64,
        center_y: f64,
    },
    /// Opcode 3: Radial vignetting correction `g(r) = 1 + k0*r^2 + k1*r^4 + k2*r^6 + k3*r^8 + k4*r^10`.
    FixVignetteRadial {
        coeffs: [f64; 5],
        center_x: f64,
        center_y: f64,
    },
    /// Opcode 4: Replace pixels equal to `constant` with neighbor interpolation.
    FixBadPixelsConstant { constant: u32, bayer_phase: u32 },
    /// Opcode 5: Replace explicitly listed bad points and bad rectangles.
    FixBadPixelsList {
        bayer_phase: u32,
        bad_points: Vec<(u32, u32)>,
        bad_rects: Vec<[u32; 4]>,
    },
    /// Opcode 6: Trim image bounds to `[top, left, bottom, right]`.
    TrimBounds {
        top: u32,
        left: u32,
        bottom: u32,
        right: u32,
    },
    /// Opcode 7: 16-bit lookup table applied over `area`.
    MapTable { area: AreaSpec, table: Vec<u16> },
    /// Opcode 8: Polynomial mapping `sum(c[i] * x^i)` over `area`.
    MapPolynomial { area: AreaSpec, coeffs: Vec<f64> },
    /// Opcode 9: Spatially-varying per-plane multiplicative gain grid (lens shading).
    GainMap {
        area: AreaSpec,
        map_points_v: u32,
        map_points_h: u32,
        map_spacing_v: f64,
        map_spacing_h: f64,
        map_origin_v: f64,
        map_origin_h: f64,
        map_planes: u32,
        gains: Vec<f32>,
    },
    /// Opcode 10: Per-row additive delta.
    DeltaPerRow { area: AreaSpec, deltas: Vec<f32> },
    /// Opcode 11: Per-column additive delta.
    DeltaPerColumn { area: AreaSpec, deltas: Vec<f32> },
    /// Opcode 12: Per-row multiplicative scale.
    ScalePerRow { area: AreaSpec, scales: Vec<f32> },
    /// Opcode 13: Per-column multiplicative scale.
    ScalePerColumn { area: AreaSpec, scales: Vec<f32> },
    /// Unrecognized opcode ID (skipped if optional flag bit 0 is set).
    Unknown {
        id: u32,
        version: [u8; 4],
        flags: u32,
    },
}

/// Wrapper carrying DNG opcode header flags alongside the parsed payload.
#[derive(Clone, Debug, PartialEq)]
pub struct OpcodeEntry {
    pub id: u32,
    pub dng_version: [u8; 4],
    pub flags: u32,
    pub opcode: DngOpcode,
}

impl OpcodeEntry {
    /// Whether bit 0 (`Optional`) is set in the opcode flags.
    #[inline]
    #[must_use]
    pub const fn is_optional(&self) -> bool {
        (self.flags & 1) != 0
    }

    pub(crate) fn heap_bytes(&self) -> u64 {
        match &self.opcode {
            DngOpcode::WarpRectilinear { planes, .. } => crate::dng::vec_bytes(planes),
            DngOpcode::WarpFisheye { planes, .. } => crate::dng::vec_bytes(planes),
            DngOpcode::FixBadPixelsList {
                bad_points,
                bad_rects,
                ..
            } => crate::dng::vec_bytes(bad_points) + crate::dng::vec_bytes(bad_rects),
            DngOpcode::MapTable { table, .. } => crate::dng::vec_bytes(table),
            DngOpcode::MapPolynomial { coeffs, .. } => crate::dng::vec_bytes(coeffs),
            DngOpcode::GainMap { gains, .. } => crate::dng::vec_bytes(gains),
            DngOpcode::DeltaPerRow { deltas, .. } | DngOpcode::DeltaPerColumn { deltas, .. } => {
                crate::dng::vec_bytes(deltas)
            }
            DngOpcode::ScalePerRow { scales, .. } | DngOpcode::ScalePerColumn { scales, .. } => {
                crate::dng::vec_bytes(scales)
            }
            _ => 0,
        }
    }
}

/// Upper bound for the entries and their materialized parameters.
pub(crate) fn allocation_bound(data: &[u8]) -> u64 {
    let count = data
        .first_chunk::<4>()
        .map_or(0, |b| u32::from_be_bytes(*b)) as usize;
    if count > MAX_OPCODES_PER_LIST || count > data.len().saturating_sub(4) / 16 {
        return 0; // Rejected before an allocation.
    }
    (data.len() as u64).saturating_add(count as u64 * size_of::<OpcodeEntry>() as u64)
}

/// Parse a big-endian DNG `OpcodeList` tag payload.
pub fn parse_opcode_list(data: &[u8], alloc_pref: AllocPref) -> Result<Vec<OpcodeEntry>> {
    if data.len() < 4 {
        return Err(at!(ParseError::UnexpectedEof(
            "DNG OpcodeList shorter than 4 bytes".into()
        )));
    }
    let count = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if count > MAX_OPCODES_PER_LIST {
        return Err(at!(ParseError::LimitExceeded(
            LimitKind::Structure,
            format!("DNG OpcodeList count {count} exceeds limit {MAX_OPCODES_PER_LIST}"),
        )));
    }
    if count > (data.len() - 4) / 16 {
        return Err(at!(ParseError::UnexpectedEof(
            "DNG Opcode header truncated".into()
        )));
    }

    let mut out = vec_with_capacity(alloc_pref, false, count)?;
    let mut pos = 4usize;

    for _ in 0..count {
        if pos.checked_add(16).is_none_or(|e| e > data.len()) {
            return Err(at!(ParseError::UnexpectedEof(
                "DNG Opcode header truncated".into()
            )));
        }
        let id = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let dng_version = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let flags =
            u32::from_be_bytes([data[pos + 8], data[pos + 9], data[pos + 10], data[pos + 11]]);
        let param_size = u32::from_be_bytes([
            data[pos + 12],
            data[pos + 13],
            data[pos + 14],
            data[pos + 15],
        ]) as usize;
        pos += 16;

        let end = pos
            .checked_add(param_size)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| {
                at!(ParseError::UnexpectedEof(format!(
                    "DNG Opcode {id} parameter size {param_size} exceeds list bounds"
                )))
            })?;
        let params = &data[pos..end];
        pos = end;

        let opcode = parse_single_opcode(id, dng_version, flags, params, alloc_pref)?;
        out.push(OpcodeEntry {
            id,
            dng_version,
            flags,
            opcode,
        });
    }

    Ok(out)
}

struct BeCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BeCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn require_bytes(&self, bytes: usize) -> Result<()> {
        if bytes > self.buf.len() - self.pos {
            return Err(at!(ParseError::UnexpectedEof(
                "DNG opcode parameters truncated".into()
            )));
        }
        Ok(())
    }
    fn read_u16(&mut self) -> Result<u16> {
        let s = self
            .buf
            .get(self.pos..self.pos + 2)
            .ok_or_else(|| at!(ParseError::UnexpectedEof("opcode u16 truncated".into())))?;
        self.pos += 2;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }
    fn read_u32(&mut self) -> Result<u32> {
        let s = self
            .buf
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| at!(ParseError::UnexpectedEof("opcode u32 truncated".into())))?;
        self.pos += 4;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn read_f32(&mut self) -> Result<f32> {
        Ok(f32::from_bits(self.read_u32()?))
    }
    fn read_f64(&mut self) -> Result<f64> {
        let s = self
            .buf
            .get(self.pos..self.pos + 8)
            .ok_or_else(|| at!(ParseError::UnexpectedEof("opcode f64 truncated".into())))?;
        self.pos += 8;
        Ok(f64::from_bits(u64::from_be_bytes(s.try_into().unwrap())))
    }
    fn read_area_spec(&mut self) -> Result<AreaSpec> {
        Ok(AreaSpec {
            top: self.read_u32()?,
            left: self.read_u32()?,
            bottom: self.read_u32()?,
            right: self.read_u32()?,
            plane: self.read_u32()?,
            planes: self.read_u32()?,
            row_pitch: self.read_u32()?,
            col_pitch: self.read_u32()?,
        })
    }
}

fn parse_single_opcode(
    id: u32,
    version: [u8; 4],
    flags: u32,
    params: &[u8],
    alloc_pref: AllocPref,
) -> Result<DngOpcode> {
    let mut c = BeCursor::new(params);
    match id {
        1 => {
            let n_planes = c.read_u32()? as usize;
            if n_planes == 0 || n_planes > 8 {
                return Err(at!(ParseError::Malformed(format!(
                    "WarpRectilinear invalid plane count {n_planes}"
                ))));
            }
            c.require_bytes(n_planes * 48 + 16)?;
            let mut planes = Vec::with_capacity(n_planes);
            for _ in 0..n_planes {
                let radial = [c.read_f64()?, c.read_f64()?, c.read_f64()?, c.read_f64()?];
                let tangential = [c.read_f64()?, c.read_f64()?];
                planes.push(WarpRectilinearPlane { radial, tangential });
            }
            let center_x = c.read_f64()?;
            let center_y = c.read_f64()?;
            Ok(DngOpcode::WarpRectilinear {
                planes,
                center_x,
                center_y,
            })
        }
        2 => {
            let n_planes = c.read_u32()? as usize;
            if n_planes == 0 || n_planes > 8 {
                return Err(at!(ParseError::Malformed(format!(
                    "WarpFisheye invalid plane count {n_planes}"
                ))));
            }
            c.require_bytes(n_planes * 32 + 16)?;
            let mut planes = Vec::with_capacity(n_planes);
            for _ in 0..n_planes {
                planes.push([c.read_f64()?, c.read_f64()?, c.read_f64()?, c.read_f64()?]);
            }
            let center_x = c.read_f64()?;
            let center_y = c.read_f64()?;
            Ok(DngOpcode::WarpFisheye {
                planes,
                center_x,
                center_y,
            })
        }
        3 => {
            let coeffs = [
                c.read_f64()?,
                c.read_f64()?,
                c.read_f64()?,
                c.read_f64()?,
                c.read_f64()?,
            ];
            let center_x = c.read_f64()?;
            let center_y = c.read_f64()?;
            Ok(DngOpcode::FixVignetteRadial {
                coeffs,
                center_x,
                center_y,
            })
        }
        4 => Ok(DngOpcode::FixBadPixelsConstant {
            constant: c.read_u32()?,
            bayer_phase: c.read_u32()?,
        }),
        5 => {
            let bayer_phase = c.read_u32()?;
            let n_pts = c.read_u32()? as usize;
            let n_rects = c.read_u32()? as usize;
            if n_pts > MAX_LIST_ENTRIES || n_rects > MAX_LIST_ENTRIES {
                return Err(at!(ParseError::LimitExceeded(
                    LimitKind::Structure,
                    format!("FixBadPixelsList too large: {n_pts} pts, {n_rects} rects"),
                )));
            }
            c.require_bytes(n_pts * 8 + n_rects * 16)?;
            let mut bad_points = vec_with_capacity(alloc_pref, true, n_pts)?;
            for _ in 0..n_pts {
                bad_points.push((c.read_u32()?, c.read_u32()?));
            }
            let mut bad_rects = vec_with_capacity(alloc_pref, true, n_rects)?;
            for _ in 0..n_rects {
                bad_rects.push([c.read_u32()?, c.read_u32()?, c.read_u32()?, c.read_u32()?]);
            }
            Ok(DngOpcode::FixBadPixelsList {
                bayer_phase,
                bad_points,
                bad_rects,
            })
        }
        6 => Ok(DngOpcode::TrimBounds {
            top: c.read_u32()?,
            left: c.read_u32()?,
            bottom: c.read_u32()?,
            right: c.read_u32()?,
        }),
        7 => {
            let area = c.read_area_spec()?;
            let count = c.read_u32()? as usize;
            if count > MAX_LIST_ENTRIES {
                return Err(at!(ParseError::LimitExceeded(
                    LimitKind::Structure,
                    format!("MapTable count {count} exceeds limit"),
                )));
            }
            c.require_bytes(count * 2)?;
            let mut table = vec_with_capacity(alloc_pref, true, count)?;
            for _ in 0..count {
                table.push(c.read_u16()?);
            }
            Ok(DngOpcode::MapTable { area, table })
        }
        8 => {
            let area = c.read_area_spec()?;
            let degree = c.read_u32()? as usize;
            if degree > 8 {
                return Err(at!(ParseError::Malformed(format!(
                    "MapPolynomial degree {degree} exceeds DNG max 8"
                ))));
            }
            c.require_bytes((degree + 1) * 8)?;
            let mut coeffs = Vec::with_capacity(degree + 1);
            for _ in 0..=degree {
                coeffs.push(c.read_f64()?);
            }
            Ok(DngOpcode::MapPolynomial { area, coeffs })
        }
        9 => {
            let area = c.read_area_spec()?;
            let map_points_v = c.read_u32()?;
            let map_points_h = c.read_u32()?;
            let map_spacing_v = c.read_f64()?;
            let map_spacing_h = c.read_f64()?;
            let map_origin_v = c.read_f64()?;
            let map_origin_h = c.read_f64()?;
            let map_planes = c.read_u32()?;

            let total = u64::from(map_points_v)
                .checked_mul(u64::from(map_points_h))
                .and_then(|v| v.checked_mul(u64::from(map_planes)))
                .ok_or_else(|| at!(ParseError::OutOfMemory("GainMap size overflow".into())))?;
            if total > MAX_GAIN_MAP_FLOATS as u64 {
                return Err(at!(ParseError::LimitExceeded(
                    LimitKind::Memory,
                    format!("GainMap {total} floats exceeds limit {MAX_GAIN_MAP_FLOATS}"),
                )));
            }
            let total_usize = total as usize;
            c.require_bytes(total_usize * 4)?;
            let mut gains = vec_with_capacity(alloc_pref, true, total_usize)?;
            for _ in 0..total_usize {
                gains.push(c.read_f32()?);
            }
            Ok(DngOpcode::GainMap {
                area,
                map_points_v,
                map_points_h,
                map_spacing_v,
                map_spacing_h,
                map_origin_v,
                map_origin_h,
                map_planes,
                gains,
            })
        }
        10..=13 => {
            let area = c.read_area_spec()?;
            let count = c.read_u32()? as usize;
            if count > MAX_LIST_ENTRIES {
                return Err(at!(ParseError::LimitExceeded(
                    LimitKind::Structure,
                    format!("Row/Col opcode {id} count {count} exceeds limit"),
                )));
            }
            c.require_bytes(count * 4)?;
            let mut vals = vec_with_capacity(alloc_pref, true, count)?;
            for _ in 0..count {
                vals.push(c.read_f32()?);
            }
            Ok(match id {
                10 => DngOpcode::DeltaPerRow { area, deltas: vals },
                11 => DngOpcode::DeltaPerColumn { area, deltas: vals },
                12 => DngOpcode::ScalePerRow { area, scales: vals },
                13 => DngOpcode::ScalePerColumn { area, scales: vals },
                _ => unreachable!(),
            })
        }
        _ => Ok(DngOpcode::Unknown { id, version, flags }),
    }
}
