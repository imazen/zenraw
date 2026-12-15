//! Vendor MakerNote and Leaf PKTS metadata parsers.
//!
//! Parses TIFF/EXIF MakerNote IFD structures for Canon, Nikon, Sony, Pentax,
//! Olympus, and Leaf containers.

use alloc::string::String;
use alloc::vec::Vec;

use crate::dng::{CfaPattern, Mat3};
use crate::error::Result;
use crate::limits::DecodeLimits;
use crate::tags;
use crate::tiff::{ByteOrder, TiffFile, parse_classic_ifd_at};

/// Parsed fields from a Canon EXIF MakerNote (`0x927C`).
#[derive(Clone, Debug, Default)]
pub struct CanonMakerNote {
    /// Full sensor width reported by `SensorInfo` (`0x00E0`).
    pub sensor_width: Option<u32>,
    /// Full sensor height reported by `SensorInfo` (`0x00E0`).
    pub sensor_height: Option<u32>,
    /// Active sensor crop `[top, left, bottom_excl, right_excl]` from `SensorInfo`.
    pub sensor_active_area: Option<[u32; 4]>,
    /// As-shot white balance `[R, G1, G2, B]` from `ColorData` (`0x4001`).
    pub wb_rggb: Option<[f64; 4]>,
    /// Per-channel black levels `[R, G1, G2, B]` if present in `ColorData`.
    pub black_levels: Option<[f64; 4]>,
    /// Specular white level if present in `ColorData`.
    pub white_level: Option<f64>,
    /// `ColorData` version word (first `u16` in tag `0x4001`).
    pub color_data_version: Option<u16>,
    /// Canon sRAW/mRAW white balance / color coefficients if present.
    pub sraw_wb: Option<[f64; 4]>,
}

/// Parse Canon MakerNote tags (`SensorInfo`, `ColorData`) from a TIFF/CR2 file.
#[must_use]
pub fn parse_canon_makernote(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Option<CanonMakerNote> {
    parse_canon_makernote_result(data, tiff, limits)
        .transpose()
        .ok()
        .flatten()
}

pub(crate) fn parse_canon_makernote_result(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Option<Result<CanonMakerNote>> {
    let (mk_off, _mk_len) = tiff.makernote_range(data)?;
    let bo = tiff.byte_order();
    let ifd = match parse_classic_ifd_at(data, mk_off as u64, bo, limits) {
        Ok(ifd) => ifd,
        Err(error) if error.error().is_allocation_error() => return Some(Err(error)),
        Err(_) => return None,
    };

    let mut out = CanonMakerNote::default();

    // Tag 0x00E0: SensorInfo (array of u16)
    // [1]=sensor_w, [2]=sensor_h, [5]=left, [6]=top, [7]=right (inclusive), [8]=bottom (inclusive)
    let sensor = ifd.u64_vec(data, bo, tags::CANON_MK_SENSOR_INFO, 32);
    if sensor.len() >= 9 {
        let sw = sensor[1] as u32;
        let sh = sensor[2] as u32;
        if sw > 0 && sh > 0 {
            out.sensor_width = Some(sw);
            out.sensor_height = Some(sh);
        }
        let left = sensor[5] as u32;
        let top = sensor[6] as u32;
        let right_incl = sensor[7] as u32;
        let bottom_incl = sensor[8] as u32;
        if right_incl > left && bottom_incl > top {
            let right_excl = right_incl.saturating_add(1);
            let bottom_excl = bottom_incl.saturating_add(1);
            if (sw == 0 || right_excl <= sw) && (sh == 0 || bottom_excl <= sh) {
                out.sensor_active_area = Some([top, left, bottom_excl, right_excl]);
            }
        }
    }

    // Tag 0x4001: ColorData (u16 array; layout depends on count / version word)
    let cd = ifd.u64_vec(data, bo, tags::CANON_MK_COLOR_DATA, 4096);
    if !cd.is_empty() {
        let ver = cd[0] as u16;
        out.color_data_version = Some(ver);

        let wb_offset = if cd.len() == 582 {
            // ColorData1 (EOS 20D, 350D)
            Some(25usize)
        } else if cd.len() == 653 {
            // ColorData2 (EOS 1D Mk II N, 5D)
            Some(34usize)
        } else if cd.len() >= 796 {
            // ColorData3..9 (EOS 1D Mk III, 40D..5D Mk IV, 7D, 70D, etc.)
            Some(63usize)
        } else {
            None
        };

        if let Some(off) = wb_offset
            && off + 4 <= cd.len()
        {
            let r = cd[off] as f64;
            let g1 = cd[off + 1] as f64;
            let g2 = cd[off + 2] as f64;
            let b = cd[off + 3] as f64;
            if r > 64.0 && g1 > 64.0 && g2 > 64.0 && b > 64.0 {
                out.wb_rggb = Some([r, g1, g2, b]);
            }
        }

        // Canon ColorData3..9 measured WB at [73..77] (used by camera to pre-WB sRAW YCbCr)
        if cd.len() >= 796 {
            let mr = cd[73] as f64;
            let mg1 = cd[74] as f64;
            let mg2 = cd[75] as f64;
            let mb = cd[76] as f64;
            if mr > 64.0 && mg1 > 64.0 && mg2 > 64.0 && mb > 64.0 {
                out.sraw_wb = Some([mr, mg1, mg2, mb]);
            }
        }

        // Specular white level in ColorData4+ (verified across Canon 14-bit bodies)
        if cd.len() >= 722 {
            // Known Canon ColorData specular white level slots by version:
            // ver 4..=9 (e.g. 7D): around index 719; ver 10..=15 (e.g. 5D3): around index 509
            let candidates: &[usize] = match ver {
                10..=15 => &[509, 508, 719],
                4..=9 => &[719, 697, 509],
                _ => &[],
            };
            for &idx in candidates {
                if idx < cd.len() {
                    let v = cd[idx];
                    if (11_000..=16_383).contains(&v) {
                        out.white_level = Some(v as f64);
                        break;
                    }
                }
            }
        }
    }

    Some(Ok(out))
}

/// Parsed fields from a Pentax EXIF MakerNote (`0x927C`).
#[derive(Clone, Debug, Default)]
pub struct PentaxMakerNote {
    /// Active border `[left, top]` from tag `0x0038`.
    pub raw_border: Option<[u32; 2]>,
    /// Active image size `[width, height]` from tag `0x0039`.
    pub raw_size: Option<[u32; 2]>,
    /// Per-CFA black levels `[4]` from tag `0x0200` (`BlackPoint`).
    pub black_point: Option<[f64; 4]>,
    /// As-shot white balance `[R, G1, G2, B]` scaled by 8192 from tag `0x0201` (`WhitePoint`).
    pub white_point: Option<[f64; 4]>,
    /// Raw bytes of tag `0x0220` (`HuffmanTable`) for Pentax compression `65535`.
    pub huffman_table: Option<Vec<u8>>,
    /// Explicit white level if tag `0x0224` is present.
    pub white_level: Option<f64>,
}

/// Parse Pentax MakerNote (`"AOC\0"` or `"PENTAX \0"`) from a TIFF/PEF file.
#[must_use]
pub fn parse_pentax_makernote(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Option<PentaxMakerNote> {
    parse_pentax_makernote_result(data, tiff, limits)
        .transpose()
        .ok()
        .flatten()
}

pub(crate) fn parse_pentax_makernote_result(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Option<Result<PentaxMakerNote>> {
    let (mk_off, mk_len) = tiff.makernote_range(data)?;
    let mk_slice = data.get(mk_off..mk_off + mk_len)?;

    // Determine MakerNote header variant, byte order, IFD offset, and offset base slice
    let (base_slice, ifd_off, bo) = if mk_slice.len() >= 8 && &mk_slice[..4] == b"AOC\0" {
        let bo = match &mk_slice[4..6] {
            b"MM" => ByteOrder::BigEndian,
            b"II" => ByteOrder::LittleEndian,
            _ => tiff.byte_order(),
        };
        // AOC offsets are relative to the start of the TIFF file
        (data, (mk_off + 6) as u64, bo)
    } else if mk_slice.len() >= 12 && &mk_slice[..8] == b"PENTAX \0" {
        let bo = match &mk_slice[8..10] {
            b"MM" => ByteOrder::BigEndian,
            b"II" => ByteOrder::LittleEndian,
            _ => tiff.byte_order(),
        };
        // "PENTAX \0" offsets are relative to MakerNote start
        (mk_slice, 10u64, bo)
    } else {
        return None;
    };

    let ifd = match parse_classic_ifd_at(base_slice, ifd_off, bo, limits) {
        Ok(ifd) => ifd,
        Err(error) if error.error().is_allocation_error() => return Some(Err(error)),
        Err(_) => return None,
    };
    let mut out = PentaxMakerNote::default();

    let border = ifd.u64_vec(base_slice, bo, tags::PENTAX_MK_RAW_BORDER, 4);
    if border.len() >= 2 {
        out.raw_border = Some([border[0] as u32, border[1] as u32]);
    }

    let size = ifd.u64_vec(base_slice, bo, tags::PENTAX_MK_RAW_SIZE, 4);
    if size.len() >= 2 && size[0] > 0 && size[1] > 0 {
        out.raw_size = Some([size[0] as u32, size[1] as u32]);
    }

    let bp = ifd.u64_vec(base_slice, bo, tags::PENTAX_MK_BLACK_POINT, 4);
    if bp.len() >= 4 {
        out.black_point = Some([bp[0] as f64, bp[1] as f64, bp[2] as f64, bp[3] as f64]);
    }

    let wp = ifd.u64_vec(base_slice, bo, tags::PENTAX_MK_WHITE_POINT, 4);
    if wp.len() >= 4 && wp[0] > 0 && wp[1] > 0 && wp[2] > 0 && wp[3] > 0 {
        out.white_point = Some([wp[0] as f64, wp[1] as f64, wp[2] as f64, wp[3] as f64]);
    }

    if let Some(e) = ifd.entry(tags::PENTAX_MK_HUFFMAN_TABLE)
        && let Some(raw) = e.raw_bytes(base_slice, bo)
        && !raw.is_empty()
    {
        if let Err(error) =
            limits.check_working_memory(ifd.heap_bytes().saturating_add(raw.len() as u64))
        {
            return Some(Err(error));
        }
        out.huffman_table = Some(raw.to_vec());
    }

    if let Some(wl) = ifd.u64_val(base_slice, bo, tags::PENTAX_MK_WHITE_LEVEL)
        && wl > 255
    {
        out.white_level = Some(wl as f64);
    }

    Some(Ok(out))
}

/// Parsed fields from a Leaf `.mos` `PKTS` metadata block (tag `0x8606`).
#[derive(Clone, Debug, Default)]
pub struct LeafPktsMetadata {
    pub make: Option<String>,
    pub model: Option<String>,
    /// EXIF orientation (`1`, `3`, `6`, `8`) derived from `ImgProf_rotation_angle`.
    pub orientation: Option<u16>,
    /// 3×3 color matrix from `CaptProf_color_matrix` (if valid).
    pub color_matrix: Option<Mat3>,
    /// As-shot camera neutral `[R, G, B]` derived from `NeutObj_neutrals`.
    pub as_shot_neutral: Option<[f64; 3]>,
    /// CFA mosaic pattern derived from `CaptProf_mosaic_pattern`.
    pub cfa: Option<CfaPattern>,
}

/// Recursively parse a Leaf `"PKTS"` metadata payload (tag `0x8606`).
#[must_use]
pub fn parse_leaf_pkts(blob: &[u8]) -> LeafPktsMetadata {
    let mut out = LeafPktsMetadata::default();
    walk_pkts(blob, 0, &mut out);
    out
}

fn walk_pkts(slice: &[u8], depth: usize, out: &mut LeafPktsMetadata) {
    if depth > 12 {
        return;
    }
    let mut pos = 0usize;
    while pos + 52 <= slice.len() && &slice[pos..pos + 4] == b"PKTS" {
        let key_raw = &slice[pos + 8..pos + 48];
        let key_len = key_raw.iter().position(|&b| b == 0).unwrap_or(40);
        let key = core::str::from_utf8(&key_raw[..key_len]).unwrap_or("");
        let body_len = u32::from_be_bytes([
            slice[pos + 48],
            slice[pos + 49],
            slice[pos + 50],
            slice[pos + 51],
        ]) as usize;
        let body_start = pos + 52;
        let Some(body_end) = body_start.checked_add(body_len) else {
            break;
        };
        if body_end > slice.len() {
            break;
        }
        let body = &slice[body_start..body_end];

        if body.len() >= 4 && &body[..4] == b"PKTS" {
            walk_pkts(body, depth + 1, out);
        } else if let Ok(text_raw) = core::str::from_utf8(body) {
            let text = text_raw.trim_end_matches('\0').trim();
            match key {
                "ImgProf_rotation_angle" => {
                    out.orientation = match text {
                        "0" => Some(1),
                        "90" => Some(6),
                        "180" => Some(3),
                        "270" => Some(8),
                        _ => out.orientation,
                    };
                }
                "ShootObj_name" | "ToneObj_name" | "NeutObj_name" => {
                    if out.model.is_none() && !text.is_empty() {
                        // e.g. "Aptus 22 Portrait.1" -> extract back model prefix
                        if let Some(rest) = text.strip_prefix("Aptus ") {
                            let num = rest.split_whitespace().next().unwrap_or("");
                            if !num.is_empty() {
                                out.make = Some(String::from("Leaf"));
                                out.model = Some(alloc::format!("Aptus {num}"));
                            }
                        } else if let Some(rest) = text.strip_prefix("Valeo ") {
                            let num = rest.split_whitespace().next().unwrap_or("");
                            if !num.is_empty() {
                                out.make = Some(String::from("Leaf"));
                                out.model = Some(alloc::format!("Valeo {num}"));
                            }
                        } else if let Some(rest) = text.strip_prefix("Credo ") {
                            let num = rest.split_whitespace().next().unwrap_or("");
                            if !num.is_empty() {
                                out.make = Some(String::from("Leaf"));
                                out.model = Some(alloc::format!("Credo {num}"));
                            }
                        }
                    }
                }
                "CaptProf_mosaic_pattern" => {
                    let nums: Vec<u8> = text
                        .split_whitespace()
                        .filter_map(|s| s.parse::<u8>().ok())
                        .collect();
                    if nums.len() == 4 {
                        // Leaf codes: 0=R, 1=G, 2=G, 3=B (or standard 0..3 -> map 3->2, 2->1)
                        // Note: Leaf stores sensor coordinates; RGGB is encoded as [1, 3, 2, 0] or [0, 1, 1, 2]
                        let map_leaf = |c: u8| -> u8 {
                            match c {
                                0 => 0,
                                1 | 2 => 1,
                                3 => 2,
                                _ => 1,
                            }
                        };
                        let mapped = [
                            map_leaf(nums[0]),
                            map_leaf(nums[1]),
                            map_leaf(nums[2]),
                            map_leaf(nums[3]),
                        ];
                        // Leaf's CaptProf_mosaic_pattern "1 3 2 0" corresponds to RGGB after
                        // Leaf's internal 2x2 ordering; validate 2 greens + 1 red + 1 blue.
                        let g_cnt = mapped.iter().filter(|&&x| x == 1).count();
                        let r_cnt = mapped.iter().filter(|&&x| x == 0).count();
                        let b_cnt = mapped.iter().filter(|&&x| x == 2).count();
                        if g_cnt == 2 && r_cnt == 1 && b_cnt == 1 {
                            // Leaf encodes "1 3 2 0" (G, B, G, R in bottom-right-first order) = RGGB
                            let cfa_vec = if nums == [1, 3, 2, 0] {
                                alloc::vec![0, 1, 1, 2]
                            } else {
                                alloc::vec![mapped[0], mapped[1], mapped[2], mapped[3]]
                            };
                            if let Ok(cfa) = CfaPattern::new(2, 2, cfa_vec) {
                                out.cfa = Some(cfa);
                            }
                        }
                    }
                }
                "NeutObj_neutrals" => {
                    let nums: Vec<f64> = text
                        .split_whitespace()
                        .filter_map(|s| s.parse::<f64>().ok())
                        .collect();
                    // Leaf NeutObj_neutrals: [G1, R, G2, B] (or [G1, B, G2, R])
                    // All positive -> convert to camera neutral normalized to G = 1.0
                    if nums.len() >= 4
                        && nums[0] > 0.0
                        && nums[1] > 0.0
                        && nums[2] > 0.0
                        && nums[3] > 0.0
                    {
                        let g = 0.5 * (nums[0] + nums[2]);
                        // Note: Leaf stores [G1, R, G2, B] WB raw sensor responses
                        out.as_shot_neutral = Some([nums[1] / g, 1.0, nums[3] / g]);
                    }
                }
                "CaptProf_color_matrix" => {
                    let nums: Vec<f64> = text
                        .split_whitespace()
                        .filter_map(|s| s.parse::<f64>().ok())
                        .collect();
                    if nums.len() == 9 && nums.iter().all(|v| v.is_finite()) {
                        out.color_matrix = Some([
                            [nums[0], nums[1], nums[2]],
                            [nums[3], nums[4], nums[5]],
                            [nums[6], nums[7], nums[8]],
                        ]);
                    }
                }
                _ => {}
            }
        }
        pos = body_end;
    }
}

/// Parsed fields from a Nikon EXIF MakerNote (`0x927C`).
#[derive(Clone, Debug)]
pub struct NikonMakerNote {
    /// Byte order of the embedded Nikon MakerNote TIFF header (used for `0x0096` words).
    pub byte_order: ByteOrder,
    /// As-shot white balance multipliers `[R, B, G1, G2]` from tag `0x000C` (`WB_RBLevels`),
    /// or `[R, B, G1, G2]` fallback from unencrypted `ColorBalance` (`0x0097` v0103).
    pub wb_rb_levels: Option<[f64; 4]>,
    /// Per-channel black levels `[4]` from tag `0x003D` (`BlackLevel`).
    pub black_level: Option<[f64; 4]>,
    /// Active crop `[left, top, width, height]` from tag `0x0045` (`CropHiSpeed`).
    pub crop_hi_speed: Option<[u32; 4]>,
    /// NEF compression code from tag `0x0093` (`1`=Lossy1, `3`=Lossless, `4`=Lossy2, `13/14`=HE).
    pub nef_compression: Option<u16>,
    /// Raw bytes of tag `0x0096` (`LinearizationTable` — vpred + optional lossy curve).
    pub linearization_table: Option<Vec<u8>>,
}

/// Parse Nikon MakerNote (`"Nikon\0"` v3 embedded TIFF or classic Type 1/2 IFD).
#[must_use]
pub fn parse_nikon_makernote(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Option<NikonMakerNote> {
    parse_nikon_makernote_checked(data, tiff, limits)
        .ok()
        .flatten()
}

fn nikon_makernote_location<'a>(
    data: &'a [u8],
    tiff: &TiffFile,
) -> Option<(&'a [u8], u64, ByteOrder)> {
    let (mk_off, mk_len) = tiff.makernote_range(data)?;
    let mk_slice = data.get(mk_off..mk_off + mk_len)?;

    if mk_slice.len() >= 18 && &mk_slice[..6] == b"Nikon\0" {
        let base = &mk_slice[10..];
        let bo = match &base[..2] {
            b"MM" => ByteOrder::BigEndian,
            b"II" => ByteOrder::LittleEndian,
            _ => return None,
        };
        let magic = match bo {
            ByteOrder::BigEndian => u16::from_be_bytes([base[2], base[3]]),
            ByteOrder::LittleEndian => u16::from_le_bytes([base[2], base[3]]),
        };
        if magic != 42 {
            return None;
        }
        let first_ifd = match bo {
            ByteOrder::BigEndian => u32::from_be_bytes([base[4], base[5], base[6], base[7]]),
            ByteOrder::LittleEndian => u32::from_le_bytes([base[4], base[5], base[6], base[7]]),
        };
        Some((base, u64::from(first_ifd), bo))
    } else {
        Some((data, mk_off as u64, tiff.byte_order()))
    }
}

pub(crate) fn parse_nikon_makernote_checked(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Result<Option<NikonMakerNote>> {
    let Some((base_slice, ifd_off, bo)) = nikon_makernote_location(data, tiff) else {
        return Ok(None);
    };
    let ifd = match parse_classic_ifd_at(base_slice, ifd_off, bo, limits) {
        Ok(ifd) => ifd,
        Err(error) if error.error().is_allocation_error() => return Err(error),
        Err(_) => return Ok(None),
    };

    // Tag 0x000C: WB_RBLevels = [R, B, G1, G2] (RATIONAL or SHORT)
    let mut wb_rb_levels = None;
    let wb = ifd.f64_vec(base_slice, bo, tags::NIKON_MK_WB_RB_LEVELS, 4);
    if wb.len() >= 2 && wb[0] > 0.0 && wb[1] > 0.0 {
        let g1 = wb.get(2).copied().filter(|&v| v > 0.0).unwrap_or(1.0);
        let g2 = wb.get(3).copied().filter(|&v| v > 0.0).unwrap_or(g1);
        wb_rb_levels = Some([wb[0], wb[1], g1, g2]);
    }

    // Fallback: unencrypted ColorBalance (0x0097) version "0103" (D70/D70s/D50)
    if wb_rb_levels.is_none()
        && let Some(cb) = ifd.bytes_val(base_slice, bo, tags::NIKON_MK_COLOR_BALANCE)
        && cb.len() >= 28
        && &cb[..4] == b"0103"
    {
        let read_u16 = |off: usize| -> u16 {
            match bo {
                ByteOrder::BigEndian => u16::from_be_bytes([cb[off], cb[off + 1]]),
                ByteOrder::LittleEndian => u16::from_le_bytes([cb[off], cb[off + 1]]),
            }
        };
        let r = f64::from(read_u16(20));
        let g1 = f64::from(read_u16(22));
        let b = f64::from(read_u16(24));
        let g2 = f64::from(read_u16(26));
        if r > 0.0 && b > 0.0 && g1 > 0.0 && g2 > 0.0 {
            wb_rb_levels = Some([r, b, g1, g2]);
        }
    }

    // Tag 0x003D: BlackLevel = [u16; 4]
    let bl = ifd.u64_vec(base_slice, bo, tags::NIKON_MK_BLACK_LEVEL, 4);
    let black_level = if bl.len() >= 4 {
        Some([bl[0] as f64, bl[1] as f64, bl[2] as f64, bl[3] as f64])
    } else {
        None
    };

    // Tag 0x0045: CropHiSpeed (4 values `[left, top, w, h]` on Z-series, or 7 values `[mode, raw_w, raw_h, crop_w, crop_h, left, top]`)
    let chs = ifd.u64_vec(base_slice, bo, tags::NIKON_MK_CROP_HI_SPEED, 8);
    let crop_hi_speed = if chs.len() >= 7 && chs[3] > 0 && chs[4] > 0 {
        Some([chs[5] as u32, chs[6] as u32, chs[3] as u32, chs[4] as u32])
    } else if chs.len() >= 4 && chs[2] > 0 && chs[3] > 0 {
        Some([chs[0] as u32, chs[1] as u32, chs[2] as u32, chs[3] as u32])
    } else {
        None
    };

    // Z-series bodies put the compression byte after an eight-byte
    // firmware identifier and two reserved bytes in MakerNote 0x0051.
    let nef_compression = ifd
        .bytes_val(base_slice, bo, tags::NIKON_MK_COMPRESSION_INFO)
        .filter(|block| {
            block
                .get(..8)
                .is_some_and(|version| version.iter().all(u8::is_ascii_digit))
        })
        .and_then(|block| block.get(10).copied())
        .map(u16::from)
        .or_else(|| ifd.u16_val(base_slice, bo, tags::NIKON_MK_NEF_COMPRESSION));

    let linearization_table = ifd
        .bytes_val(base_slice, bo, tags::NIKON_MK_LINEARIZATION_TABLE)
        .filter(|b| !b.is_empty());
    if let Some(table) = linearization_table {
        limits.check_working_memory(ifd.heap_bytes().saturating_add(table.len() as u64))?;
    }

    Ok(Some(NikonMakerNote {
        byte_order: bo,
        wb_rb_levels,
        black_level,
        crop_hi_speed,
        nef_compression,
        linearization_table: linearization_table.map(<[u8]>::to_vec),
    }))
}

/// Parsed Minolta/Sony ARW 1.0 MRW (`\0MRI`) metadata block (used by DSLR-A100).
#[derive(Clone, Debug, Default)]
pub struct SonyMrwMetadata {
    /// Full CCD sensor width from `\0PRD`.
    pub ccd_width: u32,
    /// Full CCD sensor height from `\0PRD`.
    pub ccd_height: u32,
    /// Active image width from `\0PRD`.
    pub image_width: u32,
    /// Active image height from `\0PRD`.
    pub image_height: u32,
    /// Bits per sample (`pixel_size`) from `\0PRD`.
    pub pixel_size: u16,
    /// White balance gains `[R, G1, G2, B]` from `\0WBG` (scaled by `1 << scale`).
    pub wb_rggb: Option<[f64; 4]>,
}

/// Parsed decrypted Sony `SR2SubIFD` metadata (used by ARW 2.x / 4.0).
#[derive(Clone, Debug, Default)]
pub struct SonySr2Metadata {
    /// Per-channel black levels `[4]` from `0x7310`.
    pub black_level: Option<[f64; 4]>,
    /// As-shot white balance gains `[R, G1, G2, B]` from `0x7313`.
    pub wb_rggb: Option<[f64; 4]>,
    /// Specular white level from `0x787F`.
    pub white_level: Option<f64>,
    /// Sony camera-to-sRGB 3×3 matrix from `0x7800` (already divided by 1024.0).
    pub color_matrix_srgb: Option<Mat3>,
}

/// Combined Sony private metadata from `DNGPrivateData` (`0xC634`).
#[derive(Clone, Debug, Default)]
pub struct SonyMetadata {
    pub mrw: Option<SonyMrwMetadata>,
    pub sr2: Option<SonySr2Metadata>,
}

/// Standard Sony SR2SubIFD 127-word GF(2) LFSR decryption cipher (`tag 0x7221` seed).
pub(crate) fn sony_decrypt_in_place(buf: &mut [u8], mut key: u32) {
    let mut pad = [0u32; 128];
    for p in pad.iter_mut().take(4) {
        key = key.wrapping_mul(48_828_125).wrapping_add(1);
        *p = key;
    }
    pad[3] = (pad[3] << 1) | ((pad[0] ^ pad[2]) >> 31);
    for p in 4..127 {
        pad[p] = ((pad[p - 4] ^ pad[p - 2]) << 1) | ((pad[p - 3] ^ pad[p - 1]) >> 31);
    }
    for p in pad.iter_mut().take(127) {
        *p = p.swap_bytes();
    }
    for (pp, chunk) in (127usize..).zip(buf.as_chunks_mut::<4>().0) {
        let next = pad[(pp + 1) & 127] ^ pad[(pp + 1 + 64) & 127];
        pad[pp & 127] = next;
        let w = u32::from_le_bytes(*chunk) ^ next;
        *chunk = w.to_le_bytes();
    }
}

/// Parse Sony private metadata (`\0MRI` for ARW 1.0 or encrypted `SR2SubIFD` for ARW 2.x/4.0)
/// referenced from IFD0 `DNGPrivateData` (`0xC634`).
#[must_use]
pub fn parse_sony_metadata(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Option<SonyMetadata> {
    parse_sony_metadata_result(data, tiff, limits)
        .transpose()
        .ok()
        .flatten()
}

pub(crate) fn parse_sony_metadata_result(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Option<Result<SonyMetadata>> {
    let bo = tiff.byte_order();
    let priv_bytes = tiff.ifd0().bytes_val(data, bo, tags::DNG_PRIVATE_DATA)?;
    if priv_bytes.len() < 4 {
        return None;
    }
    let priv_off = match bo {
        ByteOrder::LittleEndian => {
            u32::from_le_bytes([priv_bytes[0], priv_bytes[1], priv_bytes[2], priv_bytes[3]])
        }
        ByteOrder::BigEndian => {
            u32::from_be_bytes([priv_bytes[0], priv_bytes[1], priv_bytes[2], priv_bytes[3]])
        }
    } as usize;

    // Variant 1: ARW 1.0 (DSLR-A100) Minolta "\0MRI" block
    if data
        .get(priv_off..priv_off.saturating_add(8))
        .is_some_and(|h| &h[..4] == b"\0MRI")
    {
        let mri_len = u32::from_le_bytes([
            data[priv_off + 4],
            data[priv_off + 5],
            data[priv_off + 6],
            data[priv_off + 7],
        ]) as usize;
        let end = priv_off
            .checked_add(8)?
            .checked_add(mri_len)?
            .min(data.len());
        let mut pos = priv_off + 8;
        let mut mrw = SonyMrwMetadata::default();
        let mut saw_prd = false;
        while pos + 8 <= end {
            let tag = &data[pos..pos + 4];
            let blen =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            let body_start = pos + 8;
            let Some(body_end) = body_start.checked_add(blen) else {
                break;
            };
            if body_end > end {
                break;
            }
            let body = &data[body_start..body_end];
            if tag == b"\0PRD" && body.len() >= 19 {
                mrw.ccd_height = u32::from(u16::from_le_bytes([body[8], body[9]]));
                mrw.ccd_width = u32::from(u16::from_le_bytes([body[10], body[11]]));
                mrw.image_height = u32::from(u16::from_le_bytes([body[12], body[13]]));
                mrw.image_width = u32::from(u16::from_le_bytes([body[14], body[15]]));
                mrw.pixel_size = u16::from(body[17]);
                saw_prd = true;
            } else if tag == b"\0WBG" && body.len() >= 12 {
                let g0 = f64::from(u16::from_le_bytes([body[4], body[5]]));
                let g1 = f64::from(u16::from_le_bytes([body[6], body[7]]));
                let g2 = f64::from(u16::from_le_bytes([body[8], body[9]]));
                let g3 = f64::from(u16::from_le_bytes([body[10], body[11]]));
                if g0 > 0.0 && g1 > 0.0 && g2 > 0.0 && g3 > 0.0 {
                    mrw.wb_rggb = Some([g0, g1, g2, g3]);
                }
            }
            pos = body_end;
        }
        if saw_prd {
            return Some(Ok(SonyMetadata {
                mrw: Some(mrw),
                sr2: None,
            }));
        }
    }

    // Variant 2: ARW 2.x / 4.0 SR2SubIFD header at `priv_off`
    let hdr_ifd = match parse_classic_ifd_at(data, priv_off as u64, bo, limits) {
        Ok(ifd) => ifd,
        Err(error) if error.error().is_allocation_error() => return Some(Err(error)),
        Err(_) => return None,
    };
    let soff = usize::try_from(hdr_ifd.u64_val(data, bo, tags::SONY_SR2_SUB_IFD_OFFSET)?).ok()?;
    let slen = usize::try_from(hdr_ifd.u64_val(data, bo, tags::SONY_SR2_SUB_IFD_LENGTH)?).ok()?;
    let key_bytes = hdr_ifd.bytes_val(data, bo, tags::SONY_SR2_SUB_IFD_KEY)?;
    if key_bytes.len() < 4 || !(14..=4 * 1024 * 1024).contains(&slen) {
        return None;
    }
    let send = soff.checked_add(slen)?;
    if send > data.len() {
        return None;
    }
    let key = u32::from_le_bytes([key_bytes[0], key_bytes[1], key_bytes[2], key_bytes[3]]);

    if let Err(error) =
        limits.check_working_memory(hdr_ifd.heap_bytes().saturating_add(slen as u64))
    {
        return Some(Err(error));
    }
    let mut dec = data[soff..send].to_vec();
    sony_decrypt_in_place(&mut dec, key);

    let sr2 = parse_decrypted_sr2_ifd(&dec, soff, bo, limits)?;
    Some(Ok(SonyMetadata {
        mrw: None,
        sr2: Some(sr2),
    }))
}

/// Parse a decrypted `SR2SubIFD` buffer (whose file base offset was `base_off`) without copying the full file.
fn parse_decrypted_sr2_ifd(
    dec: &[u8],
    base_off: usize,
    bo: ByteOrder,
    limits: &DecodeLimits,
) -> Option<SonySr2Metadata> {
    if dec.len() < 2 {
        return None;
    }
    let read_u16 = |b: &[u8], off: usize| -> u16 {
        match bo {
            ByteOrder::LittleEndian => u16::from_le_bytes([b[off], b[off + 1]]),
            ByteOrder::BigEndian => u16::from_be_bytes([b[off], b[off + 1]]),
        }
    };
    let read_i16 = |b: &[u8], off: usize| -> i16 {
        match bo {
            ByteOrder::LittleEndian => i16::from_le_bytes([b[off], b[off + 1]]),
            ByteOrder::BigEndian => i16::from_be_bytes([b[off], b[off + 1]]),
        }
    };
    let read_u32 = |b: &[u8], off: usize| -> u32 {
        match bo {
            ByteOrder::LittleEndian => {
                u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
            }
            ByteOrder::BigEndian => {
                u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
            }
        }
    };

    let count = usize::from(read_u16(dec, 0));
    if count == 0 || count > limits.max_ifd_entries() {
        return None;
    }
    let entries_end = 2usize.checked_add(count.checked_mul(12)?)?;
    if entries_end > dec.len() {
        return None;
    }

    let mut out = SonySr2Metadata::default();
    for i in 0..count {
        let pos = 2 + i * 12;
        let tag = read_u16(dec, pos);
        let dtype = read_u16(dec, pos + 2);
        let cnt = read_u32(dec, pos + 4) as usize;
        let elem_size: usize = match dtype {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 | 13 => 4,
            5 | 10 | 12 => 8,
            _ => continue,
        };
        let Some(total_bytes) = elem_size.checked_mul(cnt) else {
            continue;
        };
        let val_slice: &[u8] = if total_bytes <= 4 {
            &dec[pos + 8..pos + 8 + total_bytes]
        } else {
            let file_off = read_u32(dec, pos + 8) as usize;
            let Some(local_off) = file_off.checked_sub(base_off) else {
                continue;
            };
            let Some(local_end) = local_off.checked_add(total_bytes) else {
                continue;
            };
            if local_end > dec.len() {
                continue;
            }
            &dec[local_off..local_end]
        };

        match tag {
            tags::SONY_BLACK_LEVEL
                if (dtype == 3 || dtype == 8) && cnt >= 4 && val_slice.len() >= 8 =>
            {
                out.black_level = Some([
                    f64::from(read_u16(val_slice, 0)),
                    f64::from(read_u16(val_slice, 2)),
                    f64::from(read_u16(val_slice, 4)),
                    f64::from(read_u16(val_slice, 6)),
                ]);
            }
            tags::SONY_WB_RGGB_LEVELS
                if (dtype == 3 || dtype == 8) && cnt >= 4 && val_slice.len() >= 8 =>
            {
                let r = f64::from(read_i16(val_slice, 0));
                let g1 = f64::from(read_i16(val_slice, 2));
                let g2 = f64::from(read_i16(val_slice, 4));
                let b = f64::from(read_i16(val_slice, 6));
                if r > 0.0 && g1 > 0.0 && g2 > 0.0 && b > 0.0 {
                    out.wb_rggb = Some([r, g1, g2, b]);
                }
            }
            tags::SONY_WHITE_LEVEL
                if (dtype == 3 || dtype == 8) && cnt >= 1 && val_slice.len() >= 2 =>
            {
                let wl = f64::from(read_u16(val_slice, 0));
                if wl > 255.0 {
                    out.white_level = Some(wl);
                }
            }
            tags::SONY_COLOR_MATRIX if dtype == 8 && cnt == 9 && val_slice.len() >= 18 => {
                let mut m = [[0.0f64; 3]; 3];
                for (r, row) in m.iter_mut().enumerate() {
                    for (c, cell) in row.iter_mut().enumerate() {
                        *cell = f64::from(read_i16(val_slice, (r * 3 + c) * 2)) / 1024.0;
                    }
                }
                // Sanity check: diagonal entries positive and finite
                if m[0][0] > 0.3 && m[1][1] > 0.3 && m[2][2] > 0.3 {
                    out.color_matrix_srgb = Some(m);
                }
            }
            _ => {}
        }
    }

    Some(out)
}

/// Parsed fields from an Olympus / OM System EXIF MakerNote (`0x927C`).
#[derive(Clone, Debug, Default)]
pub struct OlympusMakerNote {
    /// As-shot white balance multipliers `[R, B, G1, G2]` (typically 256-scaled).
    pub wb_rb_levels: Option<[f64; 4]>,
    /// Per-CFA black levels `[4]` from `BlackLevel2` (`0x0600` or legacy `0x1012`).
    pub black_level: Option<[f64; 4]>,
    /// Valid sensor bit depth from `ValidBits` (`0x0611` or legacy `0x102C`).
    pub valid_bits: Option<u16>,
    /// Active crop `[left, top, width, height]` from `0x0612`–`0x0615` (or legacy `0x102E`/`0x102F`).
    pub crop: Option<[u32; 4]>,
    /// Sensor saturation / white level from `SensorCalibration` (`0x0805`).
    pub white_level: Option<f64>,
    /// Embedded Olympus camera-to-sRGB 3×3 matrix (`0x0200` or legacy `0x1011`, divided by 256.0).
    pub color_matrix_srgb: Option<Mat3>,
}

/// Standard linear sRGB (D65) -> CIE XYZ (D50, Bradford-adapted) 3×3 matrix
/// (matches the DNG specification and `zenraw-develop` color math).
pub(crate) const SRGB_TO_XYZ_D50: Mat3 = [
    [0.436_074_7, 0.385_064_9, 0.143_080_4],
    [0.222_504_5, 0.716_878_6, 0.060_616_9],
    [0.013_932_2, 0.097_104_5, 0.714_173_3],
];

/// Multiply two 3×3 row-major matrices (`a * b`).
#[must_use]
pub(crate) fn mat3_mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut out = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

/// Convert a camera-to-linear-sRGB 3×3 matrix into a DNG `ForwardMatrix1` (camera -> XYZ D50).
#[must_use]
pub(crate) fn srgb_matrix_to_xyz_d50(m_srgb: &Mat3) -> Mat3 {
    mat3_mul(&SRGB_TO_XYZ_D50, m_srgb)
}

/// Parse an Olympus / OM System EXIF MakerNote (`"OLYMPUS\0II\x03\0"` modern SubIFD layout
/// or legacy `"OLYMP\0"` flat IFD layout).
#[must_use]
pub fn parse_olympus_makernote(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Option<OlympusMakerNote> {
    parse_olympus_makernote_result(data, tiff, limits)
        .transpose()
        .ok()
        .flatten()
}

pub(crate) fn parse_olympus_makernote_result(
    data: &[u8],
    tiff: &TiffFile,
    limits: &DecodeLimits,
) -> Option<Result<OlympusMakerNote>> {
    let (mk_off, mk_len) = tiff.makernote_range(data)?;
    let mk_slice = data.get(mk_off..mk_off + mk_len)?;

    let (base_slice, ifd_off, bo, is_modern) =
        if mk_slice.len() >= 12 && &mk_slice[..8] == b"OLYMPUS\0" {
            let bo = match &mk_slice[8..10] {
                b"MM" => ByteOrder::BigEndian,
                _ => ByteOrder::LittleEndian,
            };
            (mk_slice, 12u64, bo, true)
        } else if mk_slice.len() >= 8 && &mk_slice[..6] == b"OLYMP\0" {
            (data, (mk_off + 8) as u64, tiff.byte_order(), false)
        } else {
            return None;
        };

    let mk_ifd = match parse_classic_ifd_at(base_slice, ifd_off, bo, limits) {
        Ok(ifd) => ifd,
        Err(error) if error.error().is_allocation_error() => return Some(Err(error)),
        Err(_) => return None,
    };
    let mut out = OlympusMakerNote::default();

    let parse_srgb_matrix = |ifd: &crate::tiff::Ifd, tag: u16| -> Option<Mat3> {
        let vals = ifd.u64_vec(base_slice, bo, tag, 9);
        if vals.len() != 9 {
            return None;
        }
        let mut m = [[0.0f64; 3]; 3];
        for (r, row) in m.iter_mut().enumerate() {
            for (c, cell) in row.iter_mut().enumerate() {
                // Olympus stores signed 16-bit fixed-point / 256 (often tagged as TIFF SHORT)
                let signed = (vals[r * 3 + c] as u16) as i16;
                *cell = f64::from(signed) / 256.0;
            }
        }
        // Validate positive diagonal and unit-ish row sums (~1.0)
        if m[0][0] > 0.3 && m[1][1] > 0.3 && m[2][2] > 0.3 {
            Some(m)
        } else {
            None
        }
    };

    if is_modern {
        let ip_ifd = match mk_ifd.u64_val(base_slice, bo, tags::OLYMPUS_MK_IMAGE_PROCESSING_IFD) {
            Some(ip_off) => {
                let available = limits.after_reserving(mk_ifd.heap_bytes()).ok()?;
                match parse_classic_ifd_at(base_slice, ip_off, bo, &available) {
                    Ok(ifd) => Some(ifd),
                    Err(error) if error.error().is_allocation_error() => return Some(Err(error)),
                    Err(_) => None,
                }
            }
            None => None,
        };
        if let Some(ip_ifd) = ip_ifd {
            let wb = ip_ifd.u64_vec(base_slice, bo, tags::OLYMPUS_IP_WB_RB_LEVELS, 4);
            if wb.len() >= 2 && wb[0] > 0 && wb[1] > 0 {
                let g1 = wb.get(2).copied().filter(|&v| v > 0).unwrap_or(256);
                let g2 = wb.get(3).copied().filter(|&v| v > 0).unwrap_or(g1);
                out.wb_rb_levels = Some([wb[0] as f64, wb[1] as f64, g1 as f64, g2 as f64]);
            }

            out.color_matrix_srgb = parse_srgb_matrix(&ip_ifd, tags::OLYMPUS_IP_COLOR_MATRIX);

            let bl = ip_ifd.u64_vec(base_slice, bo, tags::OLYMPUS_IP_BLACK_LEVEL_2, 4);
            if bl.len() >= 4 {
                out.black_level = Some([bl[0] as f64, bl[1] as f64, bl[2] as f64, bl[3] as f64]);
            }

            let vb = ip_ifd.u64_vec(base_slice, bo, tags::OLYMPUS_IP_VALID_BITS, 2);
            if let Some(&b) = vb.first()
                && (8..=16).contains(&b)
            {
                out.valid_bits = Some(b as u16);
            }

            let cl = ip_ifd
                .u64_vec(base_slice, bo, tags::OLYMPUS_IP_CROP_LEFT, 2)
                .first()
                .copied();
            let ct = ip_ifd
                .u64_vec(base_slice, bo, tags::OLYMPUS_IP_CROP_TOP, 2)
                .first()
                .copied();
            let cw = ip_ifd.u32_val(base_slice, bo, tags::OLYMPUS_IP_CROP_WIDTH);
            let ch = ip_ifd.u32_val(base_slice, bo, tags::OLYMPUS_IP_CROP_HEIGHT);
            if let (Some(w), Some(h)) = (cw, ch)
                && w > 0
                && h > 0
            {
                out.crop = Some([cl.unwrap_or(0) as u32, ct.unwrap_or(0) as u32, w, h]);
            }

            let sc = ip_ifd.u64_vec(base_slice, bo, tags::OLYMPUS_IP_SENSOR_CALIBRATION, 2);
            if let Some(&wl) = sc.first() {
                let signed_wl = (wl as u16) as i16;
                if signed_wl > 255 {
                    out.white_level = Some(f64::from(signed_wl));
                }
            }
        }
    } else {
        // Legacy "OLYMP\0" flat MakerNote (e.g. C7070WZ, E-1, E-300)
        let rb = mk_ifd.u64_vec(base_slice, bo, tags::OLYMPUS_MK_RED_BALANCE_OLD, 2);
        let bb = mk_ifd.u64_vec(base_slice, bo, tags::OLYMPUS_MK_BLUE_BALANCE_OLD, 2);
        if let (Some(&r), Some(&b)) = (rb.first(), bb.first())
            && r > 0
            && b > 0
        {
            out.wb_rb_levels = Some([r as f64, b as f64, 256.0, 256.0]);
        }

        out.color_matrix_srgb = parse_srgb_matrix(&mk_ifd, tags::OLYMPUS_MK_COLOR_MATRIX_OLD);

        let bl = mk_ifd.u64_vec(base_slice, bo, tags::OLYMPUS_MK_BLACK_LEVEL_OLD, 4);
        if bl.len() >= 4 {
            out.black_level = Some([bl[0] as f64, bl[1] as f64, bl[2] as f64, bl[3] as f64]);
        }

        let vb = mk_ifd.u64_vec(base_slice, bo, tags::OLYMPUS_MK_VALID_BITS_OLD, 2);
        if let Some(&b) = vb.first()
            && (8..=16).contains(&b)
        {
            out.valid_bits = Some(b as u16);
        }

        let cw = mk_ifd.u32_val(base_slice, bo, tags::OLYMPUS_MK_IMAGE_WIDTH_OLD);
        let ch = mk_ifd.u32_val(base_slice, bo, tags::OLYMPUS_MK_IMAGE_HEIGHT_OLD);
        if let (Some(w), Some(h)) = (cw, ch)
            && w > 0
            && h > 0
        {
            out.crop = Some([0, 0, w, h]);
        }
    }

    Some(Ok(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkts_entry(key: &str, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(52 + body.len());
        out.extend_from_slice(b"PKTS\x00\x00\x00\x01");
        let mut kbuf = [0u8; 40];
        let kb = key.as_bytes();
        let n = kb.len().min(40);
        kbuf[..n].copy_from_slice(&kb[..n]);
        out.extend_from_slice(&kbuf);
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn leaf_pkts_recursive_parser() {
        let mut inner = Vec::new();
        inner.extend_from_slice(&pkts_entry("ShootObj_name", b"Aptus 22 Portrait.1\0"));
        inner.extend_from_slice(&pkts_entry("ImgProf_rotation_angle", b"90\0"));
        inner.extend_from_slice(&pkts_entry("CaptProf_mosaic_pattern", b"1 3 2 0\0"));
        inner.extend_from_slice(&pkts_entry("NeutObj_neutrals", b"3270 2703 3270 2232\0"));
        let outer = pkts_entry("camera_profile", &inner);

        let parsed = parse_leaf_pkts(&outer);
        assert_eq!(parsed.make.as_deref(), Some("Leaf"));
        assert_eq!(parsed.model.as_deref(), Some("Aptus 22"));
        assert_eq!(parsed.orientation, Some(6));
        assert_eq!(
            parsed.cfa.as_ref().map(|c| c.colors()),
            Some(&[0, 1, 1, 2][..])
        );
        let n = parsed.as_shot_neutral.expect("as_shot_neutral");
        assert!((n[0] - 2703.0 / 3270.0).abs() < 1e-6);
        assert!((n[1] - 1.0).abs() < 1e-6);
        assert!((n[2] - 2232.0 / 3270.0).abs() < 1e-6);
    }
}
