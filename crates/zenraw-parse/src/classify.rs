//! File format classification for RAW, DNG, and Apple container formats.
//!
//! Zero-allocation header inspection distinguishing standard DNG, BigTIFF DNG,
//! Apple APPLEDNG, Apple AMPF (processed JPEG + gain map, NOT raw), and vendor RAWs.

use crate::tags::DNG_VERSION;

/// Detected container format from file header bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FileFormat {
    /// Apple APPLEDNG container (iPhone ProRAW with `"APPLEDNG"` signature).
    AppleDng,
    /// Apple AMPF container (processed SDR JPEG + HDR gain map; NOT raw).
    AppleAmpf,
    /// Standard Adobe DNG (classic TIFF or BigTIFF carrying `DNGVersion`).
    Dng,
    /// Canon CR2 (TIFF + `"CR\x02\x00"` header at bytes 8..12).
    Cr2,
    /// Nikon NEF (TIFF container with Nikon Make + CFA/NEF SubIFD).
    Nef,
    /// Nikon COOLPIX NRW. Recognized, with sensor decoding unavailable.
    Nrw,
    /// Sony ARW (TIFF container with Sony Make and ARW metadata).
    Arw,
    /// Sony DSC-F828 or DSC-V3 SRF. Recognized, with sensor decoding unavailable.
    Srf,
    /// Sony DSC-R1 SR2. Recognized, with sensor decoding unavailable.
    Sr2,
    /// Pentax PEF (TIFF container with Pentax Make + CFA/Huffman RAW).
    Pef,
    /// TIFF-based proprietary or TIFF-EP RAW format (Leaf MOS, Hasselblad 3FR, etc.).
    TiffRaw,
    /// Canon CR3 (ISO BMFF container with `"crx "` brand).
    Cr3,
    /// Fujifilm RAF (`"FUJIFILM"` header).
    Raf,
    /// Panasonic/Leica RW2 (`"II\x55\x00"` header).
    Rw2,
    /// Olympus/OM System ORF (`"IIRO"` or `"IIRS"` header).
    Orf,
    /// Plain JPEG (not AMPF).
    Jpeg,
    /// Unknown or unsupported format.
    #[default]
    Unknown,
}

impl FileFormat {
    /// Whether this format contains decodable raw sensor data.
    #[must_use]
    pub const fn is_raw(self) -> bool {
        matches!(
            self,
            Self::AppleDng
                | Self::Dng
                | Self::Cr2
                | Self::Nef
                | Self::Arw
                | Self::Pef
                | Self::TiffRaw
                | Self::Cr3
                | Self::Raf
                | Self::Rw2
                | Self::Orf
        )
    }

    /// Whether this is an Apple-specific container.
    #[must_use]
    pub const fn is_apple(self) -> bool {
        matches!(self, Self::AppleDng | Self::AppleAmpf)
    }

    /// Whether this format may contain an HDR gain map.
    #[must_use]
    pub const fn has_gain_map(self) -> bool {
        matches!(self, Self::AppleDng | Self::AppleAmpf)
    }
}

impl core::fmt::Display for FileFormat {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::AppleDng => write!(f, "Apple DNG (ProRAW)"),
            Self::AppleAmpf => write!(f, "Apple AMPF (processed JPEG + gain map)"),
            Self::Dng => write!(f, "DNG"),
            Self::Cr2 => write!(f, "Canon CR2"),
            Self::Nef => write!(f, "Nikon NEF"),
            Self::Nrw => write!(f, "Nikon NRW"),
            Self::Arw => write!(f, "Sony ARW"),
            Self::Srf => write!(f, "Sony SRF"),
            Self::Sr2 => write!(f, "Sony SR2"),
            Self::Pef => write!(f, "Pentax PEF"),
            Self::TiffRaw => write!(f, "TIFF-based RAW"),
            Self::Cr3 => write!(f, "Canon CR3"),
            Self::Raf => write!(f, "Fujifilm RAF"),
            Self::Rw2 => write!(f, "Panasonic RW2"),
            Self::Orf => write!(f, "Olympus ORF"),
            Self::Jpeg => write!(f, "JPEG"),
            Self::Unknown => write!(f, "Unknown"),
        }
    }
}

/// Classify a file's container format from its leading bytes.
#[must_use]
pub fn classify(data: &[u8]) -> FileFormat {
    if data.len() < 4 {
        return FileFormat::Unknown;
    }

    // JPEG / Apple AMPF
    if data[0] == 0xFF && data[1] == 0xD8 {
        let search_len = 64.min(data.len());
        if data[..search_len].windows(4).any(|w| w == b"AMPF") {
            return FileFormat::AppleAmpf;
        }
        return FileFormat::Jpeg;
    }

    // Classic TIFF (magic 42)
    let is_tiff_le = data[0] == b'I' && data[1] == b'I' && data[2] == 42 && data[3] == 0;
    let is_tiff_be = data[0] == b'M' && data[1] == b'M' && data[2] == 0 && data[3] == 42;
    if is_tiff_le || is_tiff_be {
        if is_tiff_le && data.len() >= 16 && &data[8..12] == b"CR\x02\x00" {
            return FileFormat::Cr2;
        }
        if data.len() >= 16 && &data[8..16] == b"APPLEDNG" {
            return FileFormat::AppleDng;
        }
        if has_dng_version_classic(data, is_tiff_be) {
            return FileFormat::Dng;
        }
        if let Some(vendor) = classify_vendor_tiff_classic(data, is_tiff_be) {
            return vendor;
        }
        if is_tiff_raw_classic(data, is_tiff_be) {
            return FileFormat::TiffRaw;
        }
        return FileFormat::Unknown;
    }

    // BigTIFF (magic 43)
    let is_bigtiff_le = data[0] == b'I' && data[1] == b'I' && data[2] == 43 && data[3] == 0;
    let is_bigtiff_be = data[0] == b'M' && data[1] == b'M' && data[2] == 0 && data[3] == 43;
    if (is_bigtiff_le || is_bigtiff_be) && data.len() >= 16 {
        if has_dng_version_bigtiff(data, is_bigtiff_be) {
            return FileFormat::Dng;
        }
        if is_tiff_raw_bigtiff(data, is_bigtiff_be) {
            return FileFormat::TiffRaw;
        }
        return FileFormat::Unknown;
    }

    // Olympus ORF ("IIRO" / "IIRS")
    if data[0] == b'I' && data[1] == b'I' && data[2] == b'R' && (data[3] == b'O' || data[3] == b'S')
    {
        return FileFormat::Orf;
    }

    // Fujifilm RAF
    if data.len() >= 8 && &data[..8] == b"FUJIFILM" {
        return FileFormat::Raf;
    }

    // Panasonic RW2
    if data[0] == b'I' && data[1] == b'I' && data[2] == 0x55 && data[3] == 0x00 {
        return FileFormat::Rw2;
    }

    // Canon CR3 (ISO BMFF)
    if data.len() >= 12 && &data[4..8] == b"ftyp" && &data[8..12] == b"crx " {
        return FileFormat::Cr3;
    }

    FileFormat::Unknown
}

fn has_dng_version_classic(data: &[u8], be: bool) -> bool {
    if data.len() < 8 {
        return false;
    }
    let ifd_off = if be {
        u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as u64
    } else {
        u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as u64
    };
    let Ok(off) = usize::try_from(ifd_off) else {
        return false;
    };
    if off.checked_add(2).is_none_or(|end| end > data.len()) {
        return false;
    }
    let count = if be {
        u16::from_be_bytes([data[off], data[off + 1]]) as usize
    } else {
        u16::from_le_bytes([data[off], data[off + 1]]) as usize
    };
    let entries_start = off + 2;
    let max_entries = ((data.len() - entries_start) / 12).min(count).min(512);
    for i in 0..max_entries {
        let e = entries_start + i * 12;
        let tag = if be {
            u16::from_be_bytes([data[e], data[e + 1]])
        } else {
            u16::from_le_bytes([data[e], data[e + 1]])
        };
        if tag == DNG_VERSION {
            return true;
        }
    }
    false
}

fn classify_vendor_tiff_classic(data: &[u8], be: bool) -> Option<FileFormat> {
    if data.len() < 8 {
        return None;
    }
    let ifd_off = if be {
        u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as u64
    } else {
        u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as u64
    };
    let Ok(off) = usize::try_from(ifd_off) else {
        return None;
    };
    if off.checked_add(2).is_none_or(|end| end > data.len()) {
        return None;
    }
    let count = if be {
        u16::from_be_bytes([data[off], data[off + 1]]) as usize
    } else {
        u16::from_le_bytes([data[off], data[off + 1]]) as usize
    };
    let entries_start = off + 2;
    let max_entries = ((data.len() - entries_start) / 12).min(count).min(256);

    let mut is_pentax = false;
    let mut is_nikon = false;
    let mut is_sony = false;
    let mut has_sub_ifds = false;
    let mut has_dng_private = false;
    let mut is_cfa_or_pentax_comp = false;
    let mut is_nikon_comp = false;
    let mut model = &[][..];

    for i in 0..max_entries {
        let e = entries_start + i * 12;
        let tag = if be {
            u16::from_be_bytes([data[e], data[e + 1]])
        } else {
            u16::from_le_bytes([data[e], data[e + 1]])
        };
        let dtype = if be {
            u16::from_be_bytes([data[e + 2], data[e + 3]])
        } else {
            u16::from_le_bytes([data[e + 2], data[e + 3]])
        };
        let cnt = if be {
            u32::from_be_bytes([data[e + 4], data[e + 5], data[e + 6], data[e + 7]]) as usize
        } else {
            u32::from_le_bytes([data[e + 4], data[e + 5], data[e + 6], data[e + 7]]) as usize
        };
        match tag {
            crate::tags::MAKE | crate::tags::MODEL if dtype == 2 && cnt >= 4 => {
                let val_off = if cnt <= 4 {
                    e + 8
                } else if be {
                    u32::from_be_bytes([data[e + 8], data[e + 9], data[e + 10], data[e + 11]])
                        as usize
                } else {
                    u32::from_le_bytes([data[e + 8], data[e + 9], data[e + 10], data[e + 11]])
                        as usize
                };
                let len = cnt.min(32);
                if val_off
                    .checked_add(len)
                    .is_some_and(|end| end <= data.len())
                {
                    let s = &data[val_off..val_off + len];
                    if tag == crate::tags::MODEL {
                        model = s.split(|&b| b == 0).next().unwrap_or_default().trim_ascii();
                    } else if s.windows(6).any(|w| w.eq_ignore_ascii_case(b"PENTAX"))
                        || s.windows(5).any(|w| w.eq_ignore_ascii_case(b"RICOH"))
                        || s.windows(5).any(|w| w.eq_ignore_ascii_case(b"ASAHI"))
                    {
                        is_pentax = true;
                    } else if s.windows(5).any(|w| w.eq_ignore_ascii_case(b"NIKON")) {
                        is_nikon = true;
                    } else if s.windows(4).any(|w| w.eq_ignore_ascii_case(b"SONY")) {
                        is_sony = true;
                    }
                }
            }
            crate::tags::SUB_IFDS => {
                has_sub_ifds = true;
            }
            crate::tags::DNG_PRIVATE_DATA => {
                has_dng_private = true;
            }
            crate::tags::PHOTOMETRIC_INTERPRETATION | crate::tags::COMPRESSION => {
                let v16 = if be {
                    u16::from_be_bytes([data[e + 8], data[e + 9]])
                } else {
                    u16::from_le_bytes([data[e + 8], data[e + 9]])
                };
                if tag == crate::tags::PHOTOMETRIC_INTERPRETATION
                    && v16 == crate::tags::PHOTOMETRIC_CFA
                {
                    is_cfa_or_pentax_comp = true;
                } else if tag == crate::tags::COMPRESSION {
                    if v16 == crate::tags::COMPRESSION_PENTAX_HUFFMAN {
                        is_cfa_or_pentax_comp = true;
                    } else if v16 == crate::tags::COMPRESSION_NIKON_NEF
                        || v16 == crate::tags::COMPRESSION_NIKON_HE
                    {
                        is_nikon_comp = true;
                    }
                }
            }
            _ => {}
        }
    }

    if is_pentax && is_cfa_or_pentax_comp {
        return Some(FileFormat::Pef);
    }
    if is_nikon && (has_sub_ifds || is_cfa_or_pentax_comp || is_nikon_comp) {
        const NRW_MODELS: &[&[u8]] = &[
            b"COOLPIX A1000",
            b"COOLPIX B700",
            b"COOLPIX P330",
            b"COOLPIX P340",
            b"COOLPIX P6000",
            b"COOLPIX P7000",
            b"COOLPIX P7100",
            b"COOLPIX P7700",
            b"COOLPIX P7800",
            b"COOLPIX P950",
            b"COOLPIX P1000",
            b"COOLPIX P1100",
        ];
        return Some(
            if NRW_MODELS
                .iter()
                .any(|name| model.eq_ignore_ascii_case(name))
            {
                FileFormat::Nrw
            } else {
                FileFormat::Nef
            },
        );
    }
    if is_sony {
        // The SR2 private directory is shared by newer ARW cameras.
        // The model identifies the legacy container, including SRF without a CFA IFD.
        if model.eq_ignore_ascii_case(b"DSC-F828") || model.eq_ignore_ascii_case(b"DSC-V3") {
            return Some(FileFormat::Srf);
        }
        if model.eq_ignore_ascii_case(b"DSC-R1") {
            return Some(FileFormat::Sr2);
        }
        if has_sub_ifds || has_dng_private || is_cfa_or_pentax_comp {
            return Some(FileFormat::Arw);
        }
    }
    None
}

fn has_dng_version_bigtiff(data: &[u8], be: bool) -> bool {
    if data.len() < 16 {
        return false;
    }
    let off_size = if be {
        u16::from_be_bytes([data[4], data[5]])
    } else {
        u16::from_le_bytes([data[4], data[5]])
    };
    if off_size != 8 {
        return false;
    }
    let ifd_off = if be {
        u64::from_be_bytes(data[8..16].try_into().unwrap())
    } else {
        u64::from_le_bytes(data[8..16].try_into().unwrap())
    };
    let Ok(off) = usize::try_from(ifd_off) else {
        return false;
    };
    if off.checked_add(8).is_none_or(|end| end > data.len()) {
        return false;
    }
    let count = if be {
        u64::from_be_bytes(data[off..off + 8].try_into().unwrap())
    } else {
        u64::from_le_bytes(data[off..off + 8].try_into().unwrap())
    };
    let entries_start = off + 8;
    let max_entries = ((data.len() - entries_start) / 20)
        .min(usize::try_from(count).unwrap_or(usize::MAX))
        .min(512);
    for i in 0..max_entries {
        let e = entries_start + i * 20;
        let tag = if be {
            u16::from_be_bytes([data[e], data[e + 1]])
        } else {
            u16::from_le_bytes([data[e], data[e + 1]])
        };
        if tag == DNG_VERSION {
            return true;
        }
    }
    false
}

fn read_u16(data: &[u8], off: usize, be: bool) -> Option<u16> {
    let b: [u8; 2] = data.get(off..off.checked_add(2)?)?.try_into().ok()?;
    Some(if be {
        u16::from_be_bytes(b)
    } else {
        u16::from_le_bytes(b)
    })
}

fn read_u32(data: &[u8], off: usize, be: bool) -> Option<u32> {
    let b: [u8; 4] = data.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(if be {
        u32::from_be_bytes(b)
    } else {
        u32::from_le_bytes(b)
    })
}

fn read_u64(data: &[u8], off: usize, be: bool) -> Option<u64> {
    let b: [u8; 8] = data.get(off..off.checked_add(8)?)?.try_into().ok()?;
    Some(if be {
        u64::from_be_bytes(b)
    } else {
        u64::from_le_bytes(b)
    })
}

const fn is_raw_photometric(photo: u16) -> bool {
    matches!(
        photo,
        crate::tags::PHOTOMETRIC_CFA | crate::tags::PHOTOMETRIC_LINEAR_RAW
    )
}

const fn is_raw_compression(comp: u16) -> bool {
    matches!(
        comp,
        crate::tags::COMPRESSION_LEAF_KODAK_JPEG
            | crate::tags::COMPRESSION_SONY_ARW2
            | crate::tags::COMPRESSION_NIKON_NEF
            | crate::tags::COMPRESSION_NIKON_HE
            | crate::tags::COMPRESSION_PENTAX_HUFFMAN
    )
}

struct IfdRawSignals {
    has_raw_indicator: bool,
    sub_ifds: [u64; 8],
    sub_ifd_count: usize,
    has_unreadable_sub_ifd: bool,
    next_ifd: u64,
}

fn inspect_classic_ifd(data: &[u8], be: bool, ifd_off: usize) -> Option<IfdRawSignals> {
    let count = usize::from(read_u16(data, ifd_off, be)?);
    let entries_start = ifd_off.checked_add(2)?;
    let max_entries = ((data.len().saturating_sub(entries_start)) / 12)
        .min(count)
        .min(512);

    let mut signals = IfdRawSignals {
        has_raw_indicator: false,
        sub_ifds: [0; 8],
        sub_ifd_count: 0,
        has_unreadable_sub_ifd: false,
        next_ifd: 0,
    };

    for i in 0..max_entries {
        let e = entries_start + i * 12;
        let tag = read_u16(data, e, be)?;
        let dtype = read_u16(data, e + 2, be)?;
        let cnt = read_u32(data, e + 4, be)? as usize;

        match tag {
            crate::tags::DNG_VERSION
            | crate::tags::DNG_PRIVATE_DATA
            | crate::tags::CFA_REPEAT_PATTERN_DIM
            | crate::tags::CFA_PATTERN
            | crate::tags::LEAF_MOS_METADATA => {
                signals.has_raw_indicator = true;
            }
            crate::tags::PHOTOMETRIC_INTERPRETATION if dtype == 3 && cnt >= 1 => {
                if read_u16(data, e + 8, be).is_some_and(is_raw_photometric) {
                    signals.has_raw_indicator = true;
                }
            }
            crate::tags::COMPRESSION if dtype == 3 && cnt >= 1 => {
                if read_u16(data, e + 8, be).is_some_and(is_raw_compression) {
                    signals.has_raw_indicator = true;
                }
            }
            crate::tags::SUB_IFDS if matches!(dtype, 4 | 13) && cnt >= 1 => {
                if cnt == 1 {
                    if let Some(off) = read_u32(data, e + 8, be) {
                        if signals.sub_ifd_count < signals.sub_ifds.len() {
                            signals.sub_ifds[signals.sub_ifd_count] = u64::from(off);
                            signals.sub_ifd_count += 1;
                        } else {
                            signals.has_unreadable_sub_ifd = true;
                        }
                    }
                } else if let Some(arr_off) = read_u32(data, e + 8, be) {
                    let to_read = cnt.min(signals.sub_ifds.len() - signals.sub_ifd_count);
                    if cnt > to_read {
                        signals.has_unreadable_sub_ifd = true;
                    }
                    let Ok(arr_off_usize) = usize::try_from(arr_off) else {
                        signals.has_unreadable_sub_ifd = true;
                        continue;
                    };
                    for j in 0..to_read {
                        let Some(elem_off) =
                            j.checked_mul(4).and_then(|d| arr_off_usize.checked_add(d))
                        else {
                            signals.has_unreadable_sub_ifd = true;
                            break;
                        };
                        if let Some(off) = read_u32(data, elem_off, be) {
                            signals.sub_ifds[signals.sub_ifd_count] = u64::from(off);
                            signals.sub_ifd_count += 1;
                        } else {
                            signals.has_unreadable_sub_ifd = true;
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if count <= 512
        && let Some(next_off) = count
            .checked_mul(12)
            .and_then(|delta| entries_start.checked_add(delta))
        && let Some(next) = read_u32(data, next_off, be)
    {
        signals.next_ifd = u64::from(next);
    }

    Some(signals)
}

/// Returns `true` only when a Classic TIFF carries camera RAW indicators
/// (CFA/LinearRaw photometric, CFA pattern tags, Leaf MOS metadata, RAW
/// compression methods, `DNGPrivateData`, or `SubIFDs` containing RAW
/// indicators or lying beyond a truncated header probe).
///
/// Ordinary baseline RGB/Gray/RGBA/Palette/CMYK/YCbCr TIFFs return `false`.
fn is_tiff_raw_classic(data: &[u8], be: bool) -> bool {
    let Some(first_ifd) = read_u32(data, 4, be) else {
        return false;
    };
    let mut visited = [0u64; 8];
    let mut visited_count = 0usize;
    let mut cur = u64::from(first_ifd);
    let mut saw_unreadable_sub_ifd = false;

    while cur != 0 && visited_count < visited.len() {
        if visited[..visited_count].contains(&cur) {
            break;
        }
        visited[visited_count] = cur;
        visited_count += 1;

        let Ok(off) = usize::try_from(cur) else {
            break;
        };
        let Some(signals) = inspect_classic_ifd(data, be, off) else {
            break;
        };
        if signals.has_raw_indicator {
            return true;
        }
        if signals.has_unreadable_sub_ifd {
            saw_unreadable_sub_ifd = true;
        }
        for &sub_off in &signals.sub_ifds[..signals.sub_ifd_count] {
            if sub_off == 0 {
                continue;
            }
            if let Ok(sub_usize) = usize::try_from(sub_off)
                && let Some(sub_sig) = inspect_classic_ifd(data, be, sub_usize)
            {
                if sub_sig.has_raw_indicator {
                    return true;
                }
            } else {
                saw_unreadable_sub_ifd = true;
            }
        }
        cur = signals.next_ifd;
    }

    saw_unreadable_sub_ifd
}

fn inspect_bigtiff_ifd(data: &[u8], be: bool, ifd_off: usize) -> Option<IfdRawSignals> {
    let count_u64 = read_u64(data, ifd_off, be)?;
    let entries_start = ifd_off.checked_add(8)?;
    let count = usize::try_from(count_u64).unwrap_or(usize::MAX);
    let max_entries = ((data.len().saturating_sub(entries_start)) / 20)
        .min(count)
        .min(512);

    let mut signals = IfdRawSignals {
        has_raw_indicator: false,
        sub_ifds: [0; 8],
        sub_ifd_count: 0,
        has_unreadable_sub_ifd: false,
        next_ifd: 0,
    };

    for i in 0..max_entries {
        let e = entries_start + i * 20;
        let tag = read_u16(data, e, be)?;
        let dtype = read_u16(data, e + 2, be)?;
        let cnt = usize::try_from(read_u64(data, e + 4, be)?).unwrap_or(usize::MAX);

        match tag {
            crate::tags::DNG_VERSION
            | crate::tags::DNG_PRIVATE_DATA
            | crate::tags::CFA_REPEAT_PATTERN_DIM
            | crate::tags::CFA_PATTERN
            | crate::tags::LEAF_MOS_METADATA => {
                signals.has_raw_indicator = true;
            }
            crate::tags::PHOTOMETRIC_INTERPRETATION if dtype == 3 && cnt >= 1 => {
                if read_u16(data, e + 12, be).is_some_and(is_raw_photometric) {
                    signals.has_raw_indicator = true;
                }
            }
            crate::tags::COMPRESSION if dtype == 3 && cnt >= 1 => {
                if read_u16(data, e + 12, be).is_some_and(is_raw_compression) {
                    signals.has_raw_indicator = true;
                }
            }
            crate::tags::SUB_IFDS if matches!(dtype, 4 | 13 | 16 | 18) && cnt >= 1 => {
                let elem_size = if matches!(dtype, 16 | 18) { 8 } else { 4 };
                if cnt == 1 {
                    let off = if elem_size == 8 {
                        read_u64(data, e + 12, be)
                    } else {
                        read_u32(data, e + 12, be).map(u64::from)
                    };
                    if let Some(off) = off {
                        if signals.sub_ifd_count < signals.sub_ifds.len() {
                            signals.sub_ifds[signals.sub_ifd_count] = off;
                            signals.sub_ifd_count += 1;
                        } else {
                            signals.has_unreadable_sub_ifd = true;
                        }
                    }
                } else if let Some(arr_off) = read_u64(data, e + 12, be) {
                    let to_read = cnt.min(signals.sub_ifds.len() - signals.sub_ifd_count);
                    if cnt > to_read {
                        signals.has_unreadable_sub_ifd = true;
                    }
                    let Ok(arr_off_usize) = usize::try_from(arr_off) else {
                        signals.has_unreadable_sub_ifd = true;
                        continue;
                    };
                    for j in 0..to_read {
                        let Some(elem_off) = j
                            .checked_mul(elem_size)
                            .and_then(|d| arr_off_usize.checked_add(d))
                        else {
                            signals.has_unreadable_sub_ifd = true;
                            break;
                        };
                        let off = if elem_size == 8 {
                            read_u64(data, elem_off, be)
                        } else {
                            read_u32(data, elem_off, be).map(u64::from)
                        };
                        if let Some(off) = off {
                            signals.sub_ifds[signals.sub_ifd_count] = off;
                            signals.sub_ifd_count += 1;
                        } else {
                            signals.has_unreadable_sub_ifd = true;
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if count <= 512
        && let Some(next_off) = count
            .checked_mul(20)
            .and_then(|delta| entries_start.checked_add(delta))
        && let Some(next) = read_u64(data, next_off, be)
    {
        signals.next_ifd = next;
    }

    Some(signals)
}

fn is_tiff_raw_bigtiff(data: &[u8], be: bool) -> bool {
    if read_u16(data, 4, be) != Some(8) {
        return false;
    }
    let Some(first_ifd) = read_u64(data, 8, be) else {
        return false;
    };
    let mut visited = [0u64; 8];
    let mut visited_count = 0usize;
    let mut cur = first_ifd;
    let mut saw_unreadable_sub_ifd = false;

    while cur != 0 && visited_count < visited.len() {
        if visited[..visited_count].contains(&cur) {
            break;
        }
        visited[visited_count] = cur;
        visited_count += 1;

        let Ok(off) = usize::try_from(cur) else {
            break;
        };
        let Some(signals) = inspect_bigtiff_ifd(data, be, off) else {
            break;
        };
        if signals.has_raw_indicator {
            return true;
        }
        if signals.has_unreadable_sub_ifd {
            saw_unreadable_sub_ifd = true;
        }
        for &sub_off in &signals.sub_ifds[..signals.sub_ifd_count] {
            if sub_off == 0 {
                continue;
            }
            if let Ok(sub_usize) = usize::try_from(sub_off)
                && let Some(sub_sig) = inspect_bigtiff_ifd(data, be, sub_usize)
            {
                if sub_sig.has_raw_indicator {
                    return true;
                }
            } else {
                saw_unreadable_sub_ifd = true;
            }
        }
        cur = signals.next_ifd;
    }

    saw_unreadable_sub_ifd
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    fn classic_tiff_le(entries: &[(u16, u16, u32, [u8; 4])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(tag, dtype, count, val) in entries {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&dtype.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(&val);
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    fn short_val_le(v: u16) -> [u8; 4] {
        let b = v.to_le_bytes();
        [b[0], b[1], 0, 0]
    }

    #[test]
    fn baseline_non_raw_tiffs_are_not_classified_as_tiff_raw() {
        // Minimal baseline RGB8 TIFF (Photometric = 2, Compression = 1)
        let rgb_tiff = classic_tiff_le(&[
            (crate::tags::IMAGE_WIDTH, 4, 1, 4u32.to_le_bytes()),
            (crate::tags::IMAGE_LENGTH, 4, 1, 4u32.to_le_bytes()),
            (crate::tags::BITS_PER_SAMPLE, 3, 1, short_val_le(8)),
            (crate::tags::COMPRESSION, 3, 1, short_val_le(1)),
            (
                crate::tags::PHOTOMETRIC_INTERPRETATION,
                3,
                1,
                short_val_le(crate::tags::PHOTOMETRIC_RGB),
            ),
            (crate::tags::SAMPLES_PER_PIXEL, 3, 1, short_val_le(3)),
        ]);
        assert_eq!(classify(&rgb_tiff), FileFormat::Unknown);
        assert!(!classify(&rgb_tiff).is_raw());

        // Minimal baseline Grayscale 16-bit LZW TIFF (Photometric = 1, Compression = 5)
        let gray_tiff = classic_tiff_le(&[
            (crate::tags::IMAGE_WIDTH, 4, 1, 8u32.to_le_bytes()),
            (crate::tags::IMAGE_LENGTH, 4, 1, 8u32.to_le_bytes()),
            (crate::tags::BITS_PER_SAMPLE, 3, 1, short_val_le(16)),
            (crate::tags::COMPRESSION, 3, 1, short_val_le(5)),
            (
                crate::tags::PHOTOMETRIC_INTERPRETATION,
                3,
                1,
                short_val_le(crate::tags::PHOTOMETRIC_BLACK_IS_ZERO),
            ),
            (crate::tags::SAMPLES_PER_PIXEL, 3, 1, short_val_le(1)),
        ]);
        assert_eq!(classify(&gray_tiff), FileFormat::Unknown);

        // Bare 8-byte TIFF header with no IFD
        let bare_tiff = b"II\x2a\x00\x08\x00\x00\x00";
        assert_eq!(classify(bare_tiff), FileFormat::Unknown);

        // Minimal BigTIFF RGB (no DNG/CFA/RAW tags)
        let mut bigtiff = Vec::new();
        bigtiff.extend_from_slice(b"II");
        bigtiff.extend_from_slice(&43u16.to_le_bytes());
        bigtiff.extend_from_slice(&8u16.to_le_bytes());
        bigtiff.extend_from_slice(&0u16.to_le_bytes());
        bigtiff.extend_from_slice(&16u64.to_le_bytes());
        bigtiff.extend_from_slice(&2u64.to_le_bytes()); // 2 entries
        // Photometric = RGB (2)
        bigtiff.extend_from_slice(&crate::tags::PHOTOMETRIC_INTERPRETATION.to_le_bytes());
        bigtiff.extend_from_slice(&3u16.to_le_bytes());
        bigtiff.extend_from_slice(&1u64.to_le_bytes());
        bigtiff.extend_from_slice(&2u16.to_le_bytes());
        bigtiff.extend_from_slice(&[0u8; 6]);
        // Compression = Uncompressed (1)
        bigtiff.extend_from_slice(&crate::tags::COMPRESSION.to_le_bytes());
        bigtiff.extend_from_slice(&3u16.to_le_bytes());
        bigtiff.extend_from_slice(&1u64.to_le_bytes());
        bigtiff.extend_from_slice(&1u16.to_le_bytes());
        bigtiff.extend_from_slice(&[0u8; 6]);
        bigtiff.extend_from_slice(&0u64.to_le_bytes());
        assert_eq!(classify(&bigtiff), FileFormat::Unknown);
    }

    #[test]
    fn pyramidal_rgb_tiff_with_rgb_subifd_is_not_classified_as_tiff_raw() {
        // IFD0 at offset 8 (2 entries: Photometric=RGB, SubIFDs -> offset 38)
        let sub_off = 8u32 + 2 + 2 * 12 + 4;
        let mut out = classic_tiff_le(&[
            (
                crate::tags::PHOTOMETRIC_INTERPRETATION,
                3,
                1,
                short_val_le(crate::tags::PHOTOMETRIC_RGB),
            ),
            (crate::tags::SUB_IFDS, 4, 1, sub_off.to_le_bytes()),
        ]);
        assert_eq!(out.len(), sub_off as usize);
        // SubIFD: 1 entry (Photometric=RGB)
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&crate::tags::PHOTOMETRIC_INTERPRETATION.to_le_bytes());
        out.extend_from_slice(&3u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&short_val_le(crate::tags::PHOTOMETRIC_RGB));
        out.extend_from_slice(&0u32.to_le_bytes());

        assert_eq!(classify(&out), FileFormat::Unknown);
    }

    #[test]
    fn tiff_ep_cfa_and_subifd_cfa_and_leaf_mos_classify_as_tiff_raw() {
        // Direct CFA IFD0
        let cfa = classic_tiff_le(&[(
            crate::tags::PHOTOMETRIC_INTERPRETATION,
            3,
            1,
            short_val_le(crate::tags::PHOTOMETRIC_CFA),
        )]);
        assert_eq!(classify(&cfa), FileFormat::TiffRaw);

        // Leaf MOS metadata tag
        let mos = classic_tiff_le(&[(crate::tags::LEAF_MOS_METADATA, 7, 4, *b"PKTS")]);
        assert_eq!(classify(&mos), FileFormat::TiffRaw);

        // Thumbnail IFD0 pointing to CFA SubIFD
        let sub_off = 8u32 + 2 + 2 * 12 + 4;
        let mut sub_cfa = classic_tiff_le(&[
            (
                crate::tags::PHOTOMETRIC_INTERPRETATION,
                3,
                1,
                short_val_le(crate::tags::PHOTOMETRIC_RGB),
            ),
            (crate::tags::SUB_IFDS, 4, 1, sub_off.to_le_bytes()),
        ]);
        sub_cfa.extend_from_slice(&1u16.to_le_bytes());
        sub_cfa.extend_from_slice(&crate::tags::PHOTOMETRIC_INTERPRETATION.to_le_bytes());
        sub_cfa.extend_from_slice(&3u16.to_le_bytes());
        sub_cfa.extend_from_slice(&1u32.to_le_bytes());
        sub_cfa.extend_from_slice(&short_val_le(crate::tags::PHOTOMETRIC_CFA));
        sub_cfa.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(classify(&sub_cfa), FileFormat::TiffRaw);

        // Truncated prefix where SubIFD offset lies past buffer (e.g. 1024-byte probe)
        let prefix_sub = classic_tiff_le(&[
            (
                crate::tags::PHOTOMETRIC_INTERPRETATION,
                3,
                1,
                short_val_le(crate::tags::PHOTOMETRIC_RGB),
            ),
            (crate::tags::SUB_IFDS, 4, 1, 65536u32.to_le_bytes()),
        ]);
        assert_eq!(classify(&prefix_sub), FileFormat::TiffRaw);

        // Crafted self-looping IFD chain must terminate cleanly without panic
        let mut loop_tiff = vec![b'I', b'I', 42, 0, 8, 0, 0, 0, 0, 0, 8, 0, 0, 0];
        assert_eq!(classify(&loop_tiff), FileFormat::Unknown);
        loop_tiff[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(classify(&loop_tiff), FileFormat::Unknown);
    }
}
