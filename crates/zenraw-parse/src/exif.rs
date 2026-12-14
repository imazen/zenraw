//! Pure-Rust `#![no_std]` + `alloc` EXIF/DNG metadata and preview extraction.
//!
//! Uses [`crate::tiff::TiffFile`] directly (zero external EXIF crates) for
//! TIFF-based RAW/DNG files as well as JPEG/AMPF containers with `APP1 Exif\0\0`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::limits::DecodeLimits;
use crate::tags;
use crate::tiff::{ByteOrder, Ifd, IfdKind, TiffFile};

/// Maximum preview JPEG byte length accepted by [`extract_dng_preview`] (64 MiB).
const MAX_PREVIEW_BYTES: usize = 64 * 1024 * 1024;

/// Structured EXIF and DNG metadata extracted from a RAW, DNG, or JPEG/AMPF file.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ExifMetadata {
    // ── Camera info ──
    pub make: Option<String>,
    pub model: Option<String>,
    pub software: Option<String>,
    pub date_time: Option<String>,

    // ── Exposure ──
    pub exposure_time: Option<(u32, u32)>,
    pub f_number: Option<(u32, u32)>,
    pub iso: Option<u32>,
    pub focal_length: Option<(u32, u32)>,
    pub lens_model: Option<String>,

    // ── Image ──
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub orientation: Option<u16>,
    pub bits_per_sample: Option<u16>,

    // ── GPS ──
    pub gps_latitude: Option<f64>,
    pub gps_longitude: Option<f64>,
    pub gps_altitude: Option<f64>,

    // ── DNG-specific ──
    pub dng_version: Option<[u8; 4]>,
    pub unique_camera_model: Option<String>,
    pub color_matrix_1: Option<Vec<f64>>,
    pub color_matrix_2: Option<Vec<f64>>,
    pub forward_matrix_1: Option<Vec<f64>>,
    pub forward_matrix_2: Option<Vec<f64>>,
    pub analog_balance: Option<Vec<f64>>,
    pub as_shot_neutral: Option<Vec<f64>>,
    pub as_shot_white_xy: Option<(f64, f64)>,
    pub baseline_exposure: Option<f64>,
    pub calibration_illuminant_1: Option<u16>,
    pub calibration_illuminant_2: Option<u16>,
}

/// Detect an Apple AMPF container (JPEG wrapper with HDR gain map).
#[must_use]
pub fn is_ampf(data: &[u8]) -> bool {
    if data.len() < 24 || data[0] != 0xFF || data[1] != 0xD8 {
        return false;
    }
    data[..64.min(data.len())].windows(4).any(|w| w == b"AMPF")
}

/// Extract the embedded JPEG preview from a DNG or TIFF-based RAW file.
///
/// Inspects IFD0 (and SubIFDs with JPEG compression if IFD0 has no JPEG strip)
/// for `StripOffsets`/`StripByteCounts` or `JPEGInterchangeFormat`/`Length`
/// pointing to a valid JPEG SOI (`0xFF 0xD8`).
#[must_use]
pub fn extract_dng_preview(data: &[u8]) -> Option<Vec<u8>> {
    let limits = DecodeLimits::default();
    let tiff = TiffFile::parse(data, &limits).ok()?;
    let bo = tiff.byte_order();

    // Check IFD0 first (standard DNG reduced-res or Apple ProRAW preview location),
    // then remaining main IFDs / SubIFDs as fallback.
    for ifd in tiff.ifds() {
        if let Some(preview) = preview_from_ifd(data, ifd, bo) {
            return Some(preview);
        }
    }
    None
}

fn preview_from_ifd(data: &[u8], ifd: &Ifd, bo: ByteOrder) -> Option<Vec<u8>> {
    let pair = (|| {
        let off = ifd.u64_val(data, bo, tags::STRIP_OFFSETS)?;
        let len = ifd.u64_val(data, bo, tags::STRIP_BYTE_COUNTS)?;
        Some((off, len))
    })()
    .or_else(|| {
        let off = ifd.u64_val(data, bo, tags::JPEG_INTERCHANGE_FORMAT)?;
        let len = ifd.u64_val(data, bo, tags::JPEG_INTERCHANGE_FORMAT_LENGTH)?;
        Some((off, len))
    })?;

    let off = usize::try_from(pair.0).ok()?;
    let len = usize::try_from(pair.1).ok()?;
    if off == 0 || !(4..=MAX_PREVIEW_BYTES).contains(&len) {
        return None;
    }
    let end = off.checked_add(len)?;
    let slice = data.get(off..end)?;
    if slice[0] != 0xFF || slice[1] != 0xD8 {
        return None;
    }
    // Reject Lossless JPEG SOF3 raw streams; previews are baseline/progressive DCT JPEGs.
    if is_lossless_jpeg(slice) {
        return None;
    }
    Some(slice.to_vec())
}

fn is_lossless_jpeg(jpeg: &[u8]) -> bool {
    let mut pos = 2usize;
    while pos + 4 <= jpeg.len() {
        if jpeg[pos] != 0xFF {
            pos += 1;
            continue;
        }
        let marker = jpeg[pos + 1];
        if marker == 0xC3 || marker == 0xC7 || marker == 0xCB || marker == 0xCF {
            return true;
        }
        if matches!(marker, 0xC0..=0xC2 | 0xDA) {
            return false;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        let seg_len = u16::from_be_bytes([jpeg[pos + 2], jpeg[pos + 3]]) as usize;
        if seg_len < 2 {
            return false;
        }
        let Some(next) = pos.checked_add(2).and_then(|v| v.checked_add(seg_len)) else {
            return false;
        };
        pos = next;
    }
    false
}

/// Extract structured EXIF and DNG metadata from RAW, DNG, or JPEG/AMPF bytes.
#[must_use]
pub fn read_metadata(data: &[u8]) -> Option<ExifMetadata> {
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        let tiff_slice = find_jpeg_exif_tiff(data)?;
        return read_metadata_from_tiff(tiff_slice);
    }
    // Fujifilm RAF embeds a JPEG preview starting at the big-endian u32 offset at byte 84.
    if data.len() >= 92 && data.starts_with(b"FUJIFILMCCD-RAW ") {
        let jpg_off = u32::from_be_bytes([data[84], data[85], data[86], data[87]]) as usize;
        let jpg_len = u32::from_be_bytes([data[88], data[89], data[90], data[91]]) as usize;
        if let Some(end) = jpg_off.checked_add(jpg_len)
            && let Some(jpg) = data.get(jpg_off..end)
            && let Some(tiff_slice) = find_jpeg_exif_tiff(jpg)
        {
            return read_metadata_from_tiff(tiff_slice);
        }
    }
    read_metadata_from_tiff(data)
}

fn find_jpeg_exif_tiff(jpeg: &[u8]) -> Option<&[u8]> {
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 4 <= jpeg.len() {
        if jpeg[pos] != 0xFF {
            pos += 1;
            continue;
        }
        let marker = jpeg[pos + 1];
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        let seg_len = u16::from_be_bytes([jpeg[pos + 2], jpeg[pos + 3]]) as usize;
        if seg_len < 2 {
            break;
        }
        let end = pos.checked_add(2)?.checked_add(seg_len)?;
        if end > jpeg.len() {
            break;
        }
        if marker == 0xE1 && seg_len >= 16 {
            let payload = &jpeg[pos + 4..end];
            if let Some(rest) = payload.strip_prefix(b"Exif\0\0") {
                return Some(rest);
            }
        }
        pos = end;
    }
    None
}

fn read_metadata_from_tiff(data: &[u8]) -> Option<ExifMetadata> {
    let limits = DecodeLimits::default();
    let tiff = TiffFile::parse(data, &limits).ok()?;
    let bo = tiff.byte_order();
    let ifd0 = tiff.ifd0();
    let exif_ifd = tiff.ifds().iter().find(|i| i.kind() == IfdKind::Exif);
    let gps_ifd = tiff.ifds().iter().find(|i| i.kind() == IfdKind::Gps);

    const TAG_SOFTWARE: u16 = 0x0131;
    const TAG_DATE_TIME: u16 = 0x0132;
    const TAG_EXPOSURE_TIME: u16 = 0x829A;
    const TAG_F_NUMBER: u16 = 0x829D;
    const TAG_ISO: u16 = 0x8827;
    const TAG_FOCAL_LENGTH: u16 = 0x920A;
    const TAG_PIXEL_X_DIM: u16 = 0xA002;
    const TAG_PIXEL_Y_DIM: u16 = 0xA003;
    const TAG_LENS_MODEL: u16 = 0xA434;
    const TAG_GPS_LAT_REF: u16 = 0x0001;
    const TAG_GPS_LAT: u16 = 0x0002;
    const TAG_GPS_LON_REF: u16 = 0x0003;
    const TAG_GPS_LON: u16 = 0x0004;
    const TAG_GPS_ALT_REF: u16 = 0x0005;
    const TAG_GPS_ALT: u16 = 0x0006;

    let dng_version = ifd0
        .bytes_val(data, bo, tags::DNG_VERSION)
        .filter(|b| b.len() >= 4)
        .map(|b| [b[0], b[1], b[2], b[3]]);

    let vec_nonempty = |ifd: &Ifd, tag: u16, max: usize| -> Option<Vec<f64>> {
        let v = ifd.f64_vec(data, bo, tag, max);
        if v.is_empty() { None } else { Some(v) }
    };

    let as_shot_white_xy = {
        let v = ifd0.f64_vec(data, bo, tags::AS_SHOT_WHITE_XY, 2);
        if v.len() >= 2 {
            Some((v[0], v[1]))
        } else {
            None
        }
    };

    let gps_altitude = gps_ifd.and_then(|g| {
        let mut alt = g.f64_val(data, bo, TAG_GPS_ALT)?;
        if g.u64_val(data, bo, TAG_GPS_ALT_REF) == Some(1) {
            alt = -alt;
        }
        Some(alt)
    });

    Some(ExifMetadata {
        make: ifd0.ascii_val(data, bo, tags::MAKE),
        model: ifd0.ascii_val(data, bo, tags::MODEL),
        software: ifd0.ascii_val(data, bo, TAG_SOFTWARE),
        date_time: ifd0.ascii_val(data, bo, TAG_DATE_TIME),

        exposure_time: exif_ifd.and_then(|i| read_rational_pair(data, i, bo, TAG_EXPOSURE_TIME)),
        f_number: exif_ifd.and_then(|i| read_rational_pair(data, i, bo, TAG_F_NUMBER)),
        iso: exif_ifd.and_then(|i| i.u32_val(data, bo, TAG_ISO)),
        focal_length: exif_ifd.and_then(|i| read_rational_pair(data, i, bo, TAG_FOCAL_LENGTH)),
        lens_model: exif_ifd.and_then(|i| i.ascii_val(data, bo, TAG_LENS_MODEL)),

        width: ifd0
            .u32_val(data, bo, tags::IMAGE_WIDTH)
            .or_else(|| exif_ifd.and_then(|i| i.u32_val(data, bo, TAG_PIXEL_X_DIM))),
        height: ifd0
            .u32_val(data, bo, tags::IMAGE_LENGTH)
            .or_else(|| exif_ifd.and_then(|i| i.u32_val(data, bo, TAG_PIXEL_Y_DIM))),
        orientation: ifd0.u16_val(data, bo, tags::ORIENTATION),
        bits_per_sample: ifd0.u16_val(data, bo, tags::BITS_PER_SAMPLE),

        gps_latitude: gps_ifd
            .and_then(|g| read_gps_coord(data, g, bo, TAG_GPS_LAT, TAG_GPS_LAT_REF)),
        gps_longitude: gps_ifd
            .and_then(|g| read_gps_coord(data, g, bo, TAG_GPS_LON, TAG_GPS_LON_REF)),
        gps_altitude,

        dng_version,
        unique_camera_model: ifd0.ascii_val(data, bo, tags::UNIQUE_CAMERA_MODEL),
        color_matrix_1: vec_nonempty(ifd0, tags::COLOR_MATRIX_1, 16),
        color_matrix_2: vec_nonempty(ifd0, tags::COLOR_MATRIX_2, 16),
        forward_matrix_1: vec_nonempty(ifd0, tags::FORWARD_MATRIX_1, 16),
        forward_matrix_2: vec_nonempty(ifd0, tags::FORWARD_MATRIX_2, 16),
        analog_balance: vec_nonempty(ifd0, tags::ANALOG_BALANCE, 8),
        as_shot_neutral: vec_nonempty(ifd0, tags::AS_SHOT_NEUTRAL, 8),
        as_shot_white_xy,
        baseline_exposure: ifd0.f64_val(data, bo, tags::BASELINE_EXPOSURE),
        calibration_illuminant_1: ifd0.u16_val(data, bo, tags::CALIBRATION_ILLUMINANT_1),
        calibration_illuminant_2: ifd0.u16_val(data, bo, tags::CALIBRATION_ILLUMINANT_2),
    })
}

fn read_rational_pair(data: &[u8], ifd: &Ifd, bo: ByteOrder, tag: u16) -> Option<(u32, u32)> {
    let e = ifd.entry(tag)?;
    if e.dtype() != 5 {
        return None;
    }
    let b = e.raw_bytes(data, bo)?;
    if b.len() < 8 {
        return None;
    }
    let (num, den) = match bo {
        ByteOrder::LittleEndian => (
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        ),
        ByteOrder::BigEndian => (
            u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
            u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        ),
    };
    Some((num, den))
}

fn read_gps_coord(
    data: &[u8],
    ifd: &Ifd,
    bo: ByteOrder,
    coord_tag: u16,
    ref_tag: u16,
) -> Option<f64> {
    let dms = ifd.f64_vec(data, bo, coord_tag, 3);
    if dms.len() < 3 {
        return None;
    }
    let mut coord = dms[0] + dms[1] / 60.0 + dms[2] / 3600.0;
    if let Some(dir) = ifd.ascii_val(data, bo, ref_tag)
        && (dir.contains('S') || dir.contains('W'))
    {
        coord = -coord;
    }
    Some(coord)
}
