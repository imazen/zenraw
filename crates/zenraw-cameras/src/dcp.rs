//! Runtime reader for Adobe DNG Camera Profile (`.dcp`) files.
//!
//! Per the public Adobe DNG Specification (Chapter 6, "Camera Profiles"), a `.dcp`
//! File is a standard TIFF container using magic `0x4352` (`"CR"` little-endian or
//! Big-endian) instead of `42`, whose IFD0 carries standard DNG profile tags
//! (`ColorMatrix1/2/3`, `ForwardMatrix1/2/3`, `CalibrationIlluminant1/2/3`,
//! `ProfileToneCurve`, `ProfileHueSatMap*`, `ProfileLookTable*`, `ProfileName`,
//! `UniqueCameraModel`).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;

use zenraw_parse::error::{ParseError, Result};
use zenraw_parse::limits::DecodeLimits;
use zenraw_parse::tags;
use zenraw_parse::tiff::{ByteOrder, TiffFile};
use zenraw_parse::{DngColorProfile, HueSatMap, Mat3};

/// Parsed Adobe DNG Camera Profile (`.dcp`).
#[derive(Clone, Debug, PartialEq)]
pub struct DcpProfile {
    pub unique_camera_model: String,
    pub profile_name: String,
    pub color_profile: DngColorProfile,
}

impl DcpProfile {
    /// Apply this `.dcp` camera profile onto a photo's [`DngColorProfile`],
    /// preserving shot-specific fields (`as_shot_neutral`, `as_shot_white_xy`,
    /// `analog_balance`, `baseline_exposure`, `gain_table_map`, `noise_profile`).
    pub fn apply_to(&self, dst: &mut DngColorProfile) {
        let src = &self.color_profile;
        if src.color_matrix_1.is_some() {
            dst.color_matrix_1 = src.color_matrix_1;
            dst.calibration_illuminant_1 = src.calibration_illuminant_1;
        }
        if src.color_matrix_2.is_some() {
            dst.color_matrix_2 = src.color_matrix_2;
            dst.calibration_illuminant_2 = src.calibration_illuminant_2;
        }
        if src.color_matrix_3.is_some() {
            dst.color_matrix_3 = src.color_matrix_3;
            dst.calibration_illuminant_3 = src.calibration_illuminant_3;
        }
        if src.forward_matrix_1.is_some() {
            dst.forward_matrix_1 = src.forward_matrix_1;
        }
        if src.forward_matrix_2.is_some() {
            dst.forward_matrix_2 = src.forward_matrix_2;
        }
        if src.forward_matrix_3.is_some() {
            dst.forward_matrix_3 = src.forward_matrix_3;
        }
        if src.camera_calibration_1.is_some() {
            dst.camera_calibration_1 = src.camera_calibration_1;
        }
        if src.camera_calibration_2.is_some() {
            dst.camera_calibration_2 = src.camera_calibration_2;
        }
        if src.camera_calibration_3.is_some() {
            dst.camera_calibration_3 = src.camera_calibration_3;
        }
        if src.profile_tone_curve.is_some() {
            dst.profile_tone_curve = src.profile_tone_curve.clone();
        }
        if src.hue_sat_map_1.is_some() {
            dst.hue_sat_map_1 = src.hue_sat_map_1.clone();
            dst.hue_sat_map_encoding = src.hue_sat_map_encoding;
        }
        if src.hue_sat_map_2.is_some() {
            dst.hue_sat_map_2 = src.hue_sat_map_2.clone();
        }
        if src.look_table.is_some() {
            dst.look_table = src.look_table.clone();
        }
        if src.profile_name.is_some() {
            dst.profile_name = src.profile_name.clone();
        }
    }
}

/// Parse a `.dcp` binary profile supplied by the caller at runtime.
pub fn parse_dcp(data: &[u8], limits: &DecodeLimits) -> Result<DcpProfile> {
    limits.check_input_len(data.len())?;
    if data.len() < 8 {
        return Err(at!(ParseError::UnexpectedEof(
            "DCP file shorter than 8 bytes".into()
        )));
    }
    let bo = match (data[0], data[1]) {
        (b'I', b'I') => ByteOrder::LittleEndian,
        (b'M', b'M') => ByteOrder::BigEndian,
        _ => {
            return Err(at!(ParseError::Malformed(
                "DCP invalid byte-order marker".into()
            )));
        }
    };
    let magic = match bo {
        ByteOrder::LittleEndian => u16::from_le_bytes([data[2], data[3]]),
        ByteOrder::BigEndian => u16::from_be_bytes([data[2], data[3]]),
    };
    if magic != 0x4352 && magic != 42 {
        return Err(at!(ParseError::Malformed(format!(
            "DCP unexpected magic 0x{magic:04X} (expected 0x4352)"
        ))));
    }

    // DCP uses identical Classic TIFF IFD layout with magic 0x4352 instead of 42.
    // Normalize the 2-byte magic in a lightweight patched header view or parse directly.
    let mut normalized = data.to_vec();
    match bo {
        ByteOrder::LittleEndian => {
            normalized[2] = 42;
            normalized[3] = 0;
        }
        ByteOrder::BigEndian => {
            normalized[2] = 0;
            normalized[3] = 42;
        }
    }

    let tiff = TiffFile::parse(&normalized, limits)?;
    let ifd0 = tiff.ifd0();

    let read_m3 = |tag: u16| -> Option<Mat3> {
        let v = ifd0.f64_vec(&normalized, bo, tag, 9);
        if v.len() == 9 && v.iter().all(|x| x.is_finite()) {
            Some([[v[0], v[1], v[2]], [v[3], v[4], v[5]], [v[6], v[7], v[8]]])
        } else {
            None
        }
    };

    let read_hsm = |dims_tag: u16, data_tag: u16| -> Option<HueSatMap> {
        let dims = ifd0.u64_vec(&normalized, bo, dims_tag, 3);
        if dims.len() < 3 {
            return None;
        }
        let h = u32::try_from(dims[0]).ok()?;
        let s = u32::try_from(dims[1]).ok()?;
        let v = u32::try_from(dims[2]).ok()?;
        let total = u64::from(h)
            .checked_mul(u64::from(s))?
            .checked_mul(u64::from(v))?
            .checked_mul(3)?;
        if total == 0 || total > 4 * 1024 * 1024 {
            return None;
        }
        let vals = ifd0.f64_vec(&normalized, bo, data_tag, total as usize);
        if vals.len() < total as usize {
            return None;
        }
        Some(HueSatMap {
            hue_divs: h,
            sat_divs: s,
            val_divs: v,
            data: vals.into_iter().map(|x| x as f32).collect(),
        })
    };

    let profile_tone_curve = {
        let v = ifd0.f64_vec(&normalized, bo, tags::PROFILE_TONE_CURVE, 16_384);
        if v.len() >= 4 && v.len() % 2 == 0 {
            Some(v.into_iter().map(|x| x as f32).collect::<Vec<f32>>())
        } else {
            None
        }
    };

    let unique_camera_model = ifd0
        .ascii_val(&normalized, bo, tags::UNIQUE_CAMERA_MODEL)
        .unwrap_or_default();
    let profile_name = ifd0
        .ascii_val(&normalized, bo, tags::PROFILE_NAME)
        .unwrap_or_default();

    let color_profile = DngColorProfile {
        calibration_illuminant_1: ifd0.u16_val(&normalized, bo, tags::CALIBRATION_ILLUMINANT_1),
        calibration_illuminant_2: ifd0.u16_val(&normalized, bo, tags::CALIBRATION_ILLUMINANT_2),
        calibration_illuminant_3: ifd0.u16_val(&normalized, bo, tags::CALIBRATION_ILLUMINANT_3),
        color_matrix_1: read_m3(tags::COLOR_MATRIX_1),
        color_matrix_2: read_m3(tags::COLOR_MATRIX_2),
        color_matrix_3: read_m3(tags::COLOR_MATRIX_3),
        forward_matrix_1: read_m3(tags::FORWARD_MATRIX_1),
        forward_matrix_2: read_m3(tags::FORWARD_MATRIX_2),
        forward_matrix_3: read_m3(tags::FORWARD_MATRIX_3),
        camera_calibration_1: read_m3(tags::CAMERA_CALIBRATION_1),
        camera_calibration_2: read_m3(tags::CAMERA_CALIBRATION_2),
        camera_calibration_3: read_m3(tags::CAMERA_CALIBRATION_3),
        analog_balance: [1.0, 1.0, 1.0],
        baseline_noise: 1.0,
        baseline_sharpness: 1.0,
        linear_response_limit: 1.0,
        anti_alias_strength: 1.0,
        profile_name: if profile_name.is_empty() {
            None
        } else {
            Some(profile_name.clone())
        },
        profile_tone_curve,
        hue_sat_map_1: read_hsm(
            tags::PROFILE_HUE_SAT_MAP_DIMS,
            tags::PROFILE_HUE_SAT_MAP_DATA_1,
        ),
        hue_sat_map_2: read_hsm(
            tags::PROFILE_HUE_SAT_MAP_DIMS,
            tags::PROFILE_HUE_SAT_MAP_DATA_2,
        ),
        hue_sat_map_encoding: ifd0
            .u32_val(&normalized, bo, tags::PROFILE_HUE_SAT_MAP_ENCODING)
            .unwrap_or(0),
        look_table: read_hsm(tags::PROFILE_LOOK_TABLE_DIMS, tags::PROFILE_LOOK_TABLE_DATA),
        ..Default::default()
    };

    Ok(DcpProfile {
        unique_camera_model,
        profile_name,
        color_profile,
    })
}
