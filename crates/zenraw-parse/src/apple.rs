//! Hardened parsers for DNG 1.6/1.7 `ProfileGainTableMap` (Smart HDR)
//! And Apple ProRAW semantic mattes / MakerNotes (zero `kamadak-exif`, `no_std + alloc`).

use alloc::format;
use alloc::vec::Vec;
use whereat::at;

use crate::error::{AllocPref, LimitKind, ParseError, Result, vec_with_capacity};

/// Maximum float entries allowed in a `ProfileGainTableMap` (16M floats = 64 MiB).
const PGTM_MAX_ENTRIES: u64 = 16 * 1024 * 1024;

/// Parsed DNG 1.6 `ProfileGainTableMap` (tag `0xCD2D` / 52525).
///
/// Per Adobe DNG 1.6 Specification, stores a 3D spatially-varying gain table
/// indexed by `(normalized_y, normalized_x, tonal_weight)` in **big-endian** order.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileGainTableMap {
    map_points_v: u32,
    map_points_h: u32,
    map_spacing_v: f64,
    map_spacing_h: f64,
    map_origin_v: f64,
    map_origin_h: f64,
    map_points_n: u32,
    map_input_weights: [f32; 5],
    table: Vec<f32>,
}

impl ProfileGainTableMap {
    pub(crate) fn heap_bytes(&self) -> u64 {
        crate::dng::vec_bytes(&self.table)
    }

    /// Parse a big-endian DNG 1.6 `ProfileGainTableMap` binary payload.
    pub fn parse(data: &[u8], alloc_pref: AllocPref) -> Result<Self> {
        // Header: 2*u32 + 4*f64 + 1*u32 + 5*f32 = 8 + 32 + 4 + 20 = 64 bytes
        if data.len() < 64 {
            return Err(at!(ParseError::UnexpectedEof(
                "ProfileGainTableMap shorter than 64-byte header".into()
            )));
        }
        let u32_be = |off: usize| -> u32 {
            u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
        };
        let f32_be = |off: usize| -> f32 { f32::from_bits(u32_be(off)) };
        let f64_be = |off: usize| -> f64 {
            f64::from_bits(u64::from_be_bytes(data[off..off + 8].try_into().unwrap()))
        };

        let map_points_v = u32_be(0);
        let map_points_h = u32_be(4);
        let map_spacing_v = f64_be(8);
        let map_spacing_h = f64_be(16);
        let map_origin_v = f64_be(24);
        let map_origin_h = f64_be(32);
        let map_points_n = u32_be(40);
        let map_input_weights = [f32_be(44), f32_be(48), f32_be(52), f32_be(56), f32_be(60)];

        if map_points_v == 0 || map_points_h == 0 || map_points_n == 0 {
            return Err(at!(ParseError::Malformed(format!(
                "ProfileGainTableMap has zero grid dimension: {map_points_v}x{map_points_h}x{map_points_n}"
            ))));
        }

        let total = u64::from(map_points_v)
            .checked_mul(u64::from(map_points_h))
            .and_then(|v| v.checked_mul(u64::from(map_points_n)))
            .ok_or_else(|| {
                at!(ParseError::OutOfMemory(
                    "ProfileGainTableMap grid size overflow".into()
                ))
            })?;
        if total > PGTM_MAX_ENTRIES {
            return Err(at!(ParseError::LimitExceeded(
                LimitKind::Memory,
                format!("ProfileGainTableMap {total} entries exceeds limit {PGTM_MAX_ENTRIES}"),
            )));
        }

        let need_bytes = 64u64
            .checked_add(total.saturating_mul(4))
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| {
                at!(ParseError::OutOfMemory(
                    "ProfileGainTableMap byte length overflow".into()
                ))
            })?;
        if data.len() < need_bytes {
            return Err(at!(ParseError::UnexpectedEof(format!(
                "ProfileGainTableMap truncated: need {need_bytes} bytes, got {}",
                data.len()
            ))));
        }

        let total_usize = total as usize;
        let mut table = vec_with_capacity(alloc_pref, true, total_usize)?;
        for i in 0..total_usize {
            table.push(f32_be(64 + i * 4));
        }

        Ok(Self {
            map_points_v,
            map_points_h,
            map_spacing_v,
            map_spacing_h,
            map_origin_v,
            map_origin_h,
            map_points_n,
            map_input_weights,
            table,
        })
    }

    #[inline]
    #[must_use]
    pub const fn map_points_v(&self) -> u32 {
        self.map_points_v
    }

    #[inline]
    #[must_use]
    pub const fn map_points_h(&self) -> u32 {
        self.map_points_h
    }

    #[inline]
    #[must_use]
    pub const fn map_points_n(&self) -> u32 {
        self.map_points_n
    }

    #[inline]
    #[must_use]
    pub const fn map_spacing_v(&self) -> f64 {
        self.map_spacing_v
    }

    #[inline]
    #[must_use]
    pub const fn map_spacing_h(&self) -> f64 {
        self.map_spacing_h
    }

    #[inline]
    #[must_use]
    pub const fn map_origin_v(&self) -> f64 {
        self.map_origin_v
    }

    #[inline]
    #[must_use]
    pub const fn map_origin_h(&self) -> f64 {
        self.map_origin_h
    }

    #[inline]
    #[must_use]
    pub const fn map_input_weights(&self) -> [f32; 5] {
        self.map_input_weights
    }

    #[inline]
    #[must_use]
    pub fn table(&self) -> &[f32] {
        &self.table
    }

    /// Evaluate the trilinear spatially- and tonally-varying gain factor for a pixel
    /// at normalized coordinates `(ny, nx)` in `[0, 1]` with linear camera RGB `[r, g, b]`.
    #[inline]
    #[must_use]
    pub fn sample_gain(&self, ny: f64, nx: f64, r: f32, g: f32, b: f32) -> f32 {
        let w = self.map_input_weights;
        let min_c = r.min(g).min(b);
        let max_c = r.max(g).max(b);
        let weight = (w[0] * r + w[1] * g + w[2] * b + w[3] * min_c + w[4] * max_c).clamp(0.0, 1.0);

        let sv = if self.map_spacing_v.abs() > 1e-12 {
            self.map_spacing_v
        } else {
            1.0
        };
        let sh = if self.map_spacing_h.abs() > 1e-12 {
            self.map_spacing_h
        } else {
            1.0
        };

        let mv = (self.map_points_v - 1) as f64;
        let mh = (self.map_points_h - 1) as f64;
        let mn = (self.map_points_n - 1) as f32;

        let vf = ((ny - self.map_origin_v) / sv).clamp(0.0, mv);
        let hf = ((nx - self.map_origin_h) / sh).clamp(0.0, mh);
        let nf = (weight * mn).clamp(0.0, mn);

        let v0 = vf as usize;
        let h0 = hf as usize;
        let n0 = nf as usize;
        let v1 = (v0 + 1).min(self.map_points_v as usize - 1);
        let h1 = (h0 + 1).min(self.map_points_h as usize - 1);
        let n1 = (n0 + 1).min(self.map_points_n as usize - 1);

        let dv = (vf - v0 as f64) as f32;
        let dh = (hf - h0 as f64) as f32;
        let dn = nf - n0 as f32;

        let pw = self.map_points_h as usize;
        let pn = self.map_points_n as usize;
        let at_g = |v: usize, h: usize, n: usize| -> f32 { self.table[(v * pw + h) * pn + n] };

        let g00 = at_g(v0, h0, n0) * (1.0 - dn) + at_g(v0, h0, n1) * dn;
        let g01 = at_g(v0, h1, n0) * (1.0 - dn) + at_g(v0, h1, n1) * dn;
        let g10 = at_g(v1, h0, n0) * (1.0 - dn) + at_g(v1, h0, n1) * dn;
        let g11 = at_g(v1, h1, n0) * (1.0 - dn) + at_g(v1, h1, n1) * dn;

        let g0 = g00 * (1.0 - dh) + g01 * dh;
        let g1 = g10 * (1.0 - dh) + g11 * dh;
        let gain = g0 * (1.0 - dv) + g1 * dv;
        if gain.is_finite() { gain } else { 1.0 }
    }
}

/// Maximum gain-map JPEG byte size accepted by [`extract_gain_map`] (64 MiB).
const MAX_GAIN_MAP_BYTES: usize = 64 * 1024 * 1024;
/// Maximum MPF entries scanned per file.
const MAX_MPF_ENTRIES: usize = 64;

/// HDR gain map metadata extracted from Apple APPLEDNG or AMPF files.
///
/// Both APPLEDNG (via its embedded preview JPEG) and AMPF files can carry an
/// HDR gain map as a secondary image in an MPF (Multi-Picture Format) APP2
/// segment with `HDRGainMap:` / `HDRToneMap:` XMP metadata.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GainMapInfo {
    /// Raw JPEG bytes of the gain map image.
    pub jpeg_data: Vec<u8>,
    /// Gain map width in pixels.
    pub width: u32,
    /// Gain map height in pixels.
    pub height: u32,

    // ── Apple HDR gain map namespace ──
    /// `HDRGainMap:HDRGainMapHeadroom` — max brightness in stops.
    pub headroom: Option<f64>,
    /// `HDRGainMap:HDRGainMapVersion`.
    pub version: Option<u32>,

    // ── Adobe/ISO 21496 HDR tone map namespace ──
    /// `HDRToneMap:GainMapMax`.
    pub gain_map_max: Option<f64>,
    /// `HDRToneMap:GainMapMin`.
    pub gain_map_min: Option<f64>,
    /// `HDRToneMap:Gamma`.
    pub gamma: Option<f64>,
    /// `HDRToneMap:OffsetHDR`.
    pub offset_hdr: Option<f64>,
    /// `HDRToneMap:OffsetSDR`.
    pub offset_sdr: Option<f64>,
    /// `HDRToneMap:BaseRenditionIsHDR`.
    pub base_rendition_is_hdr: Option<bool>,
    /// `HDRToneMap:BaseHeadroom`.
    pub base_headroom: Option<f64>,
    /// `HDRToneMap:AlternateHeadroom`.
    pub alternate_headroom: Option<f64>,
}

/// Extract an HDR gain map from an Apple AMPF (JPEG) or APPLEDNG (TIFF/DNG) file.
#[must_use]
pub fn extract_gain_map(data: &[u8]) -> Option<GainMapInfo> {
    if data.len() < 4 {
        return None;
    }
    if data[0] == 0xFF && data[1] == 0xD8 {
        extract_gain_map_from_jpeg(data)
    } else if (data[0] == b'M' && data[1] == b'M') || (data[0] == b'I' && data[1] == b'I') {
        let preview = crate::exif::extract_dng_preview(data)?;
        extract_gain_map_from_jpeg(&preview)
    } else {
        None
    }
}

fn extract_gain_map_from_jpeg(jpeg_data: &[u8]) -> Option<GainMapInfo> {
    let mpf_offset = find_mpf_segment(jpeg_data)?;
    let mpf_entries = parse_mpf_entries(jpeg_data, mpf_offset)?;
    if mpf_entries.len() < 2 {
        return None;
    }

    let (gm_offset, gm_size) = mpf_entries[1];
    if !(4..=MAX_GAIN_MAP_BYTES).contains(&gm_size) {
        return None;
    }
    let end = gm_offset.checked_add(gm_size)?;
    let gm_jpeg = jpeg_data.get(gm_offset..end)?;
    if gm_jpeg[0] != 0xFF || gm_jpeg[1] != 0xD8 {
        return None;
    }

    let (width, height) = jpeg_sof_dimensions(gm_jpeg).unwrap_or((0, 0));

    let mut info = GainMapInfo {
        jpeg_data: gm_jpeg.to_vec(),
        width,
        height,
        headroom: None,
        version: None,
        gain_map_max: None,
        gain_map_min: None,
        gamma: None,
        offset_hdr: None,
        offset_sdr: None,
        base_rendition_is_hdr: None,
        base_headroom: None,
        alternate_headroom: None,
    };

    if let Some(xmp) = crate::xmp::extract_xmp(gm_jpeg) {
        parse_gain_map_xmp(&xmp, &mut info);
    }
    Some(info)
}

fn parse_gain_map_xmp(xmp: &str, info: &mut GainMapInfo) {
    use crate::xmp::get_xmp_property;

    info.headroom =
        get_xmp_property(xmp, "HDRGainMap", "HDRGainMapHeadroom").and_then(|s| s.parse().ok());
    info.version =
        get_xmp_property(xmp, "HDRGainMap", "HDRGainMapVersion").and_then(|s| s.parse().ok());

    info.gain_map_max =
        get_xmp_property(xmp, "HDRToneMap", "GainMapMax").and_then(|s| s.parse().ok());
    info.gain_map_min =
        get_xmp_property(xmp, "HDRToneMap", "GainMapMin").and_then(|s| s.parse().ok());
    info.gamma = get_xmp_property(xmp, "HDRToneMap", "Gamma").and_then(|s| s.parse().ok());
    info.offset_hdr = get_xmp_property(xmp, "HDRToneMap", "OffsetHDR").and_then(|s| s.parse().ok());
    info.offset_sdr = get_xmp_property(xmp, "HDRToneMap", "OffsetSDR").and_then(|s| s.parse().ok());
    info.base_rendition_is_hdr = get_xmp_property(xmp, "HDRToneMap", "BaseRenditionIsHDR")
        .map(|s| s.eq_ignore_ascii_case("true") || s == "1");
    info.base_headroom =
        get_xmp_property(xmp, "HDRToneMap", "BaseHeadroom").and_then(|s| s.parse().ok());
    info.alternate_headroom =
        get_xmp_property(xmp, "HDRToneMap", "AlternateHeadroom").and_then(|s| s.parse().ok());
}

fn find_mpf_segment(data: &[u8]) -> Option<usize> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            pos += 1;
            continue;
        }
        let marker = data[pos + 1];
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        let seg_len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        if seg_len < 2 {
            break;
        }
        let end = pos.checked_add(2)?.checked_add(seg_len)?;
        if end > data.len() {
            break;
        }
        if marker == 0xE2 && seg_len >= 6 && data.get(pos + 4..pos + 8) == Some(b"MPF\0") {
            return Some(pos + 8);
        }
        pos = end;
    }
    None
}

fn parse_mpf_entries(jpeg_data: &[u8], mpf_data_offset: usize) -> Option<Vec<(usize, usize)>> {
    let mpf_data = jpeg_data.get(mpf_data_offset..)?;
    if mpf_data.len() < 8 {
        return None;
    }
    let le = match (mpf_data[0], mpf_data[1]) {
        (b'I', b'I') => true,
        (b'M', b'M') => false,
        _ => return None,
    };
    let rd16 = |off: usize| -> Option<u16> {
        let b = mpf_data.get(off..off.checked_add(2)?)?;
        Some(if le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let rd32 = |off: usize| -> Option<u32> {
        let b = mpf_data.get(off..off.checked_add(4)?)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };

    if rd16(2)? != 42 {
        return None;
    }
    let ifd_offset = usize::try_from(rd32(4)?).ok()?;
    let entry_count = usize::from(rd16(ifd_offset)?).min(128);
    let entries_start = ifd_offset.checked_add(2)?;

    let mut mp_entry_offset = 0usize;
    let mut mp_entry_bytes = 0u32;

    for i in 0..entry_count {
        let e = entries_start.checked_add(i.checked_mul(12)?)?;
        if e.checked_add(12)? > mpf_data.len() {
            break;
        }
        if rd16(e)? == 0xB002 {
            mp_entry_bytes = rd32(e + 4)?;
            mp_entry_offset = if mp_entry_bytes <= 4 {
                e + 8
            } else {
                usize::try_from(rd32(e + 8)?).ok()?
            };
            break;
        }
    }

    if mp_entry_bytes < 16 {
        return None;
    }

    let num_images = (usize::try_from(mp_entry_bytes / 16).ok()?).min(MAX_MPF_ENTRIES);
    let mut entries = Vec::with_capacity(num_images);

    for i in 0..num_images {
        let e = mp_entry_offset.checked_add(i.checked_mul(16)?)?;
        if e.checked_add(16)? > mpf_data.len() {
            break;
        }
        let size = usize::try_from(rd32(e + 4)?).ok()?;
        let offset = usize::try_from(rd32(e + 8)?).ok()?;
        let abs_offset = if i == 0 || offset == 0 {
            0
        } else {
            mpf_data_offset.checked_add(offset)?
        };
        entries.push((abs_offset, size));
    }

    Some(entries)
}

fn jpeg_sof_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            pos += 1;
            continue;
        }
        let marker = data[pos + 1];
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF)
            && pos + 9 <= data.len()
        {
            let height = u32::from(u16::from_be_bytes([data[pos + 5], data[pos + 6]]));
            let width = u32::from(u16::from_be_bytes([data[pos + 7], data[pos + 8]]));
            return Some((width, height));
        }
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        let seg_len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        if seg_len < 2 {
            break;
        }
        pos = pos.checked_add(2)?.checked_add(seg_len)?;
    }
    None
}
