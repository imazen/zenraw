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
        return FileFormat::TiffRaw;
    }

    // BigTIFF (magic 43)
    let is_bigtiff_le = data[0] == b'I' && data[1] == b'I' && data[2] == 43 && data[3] == 0;
    let is_bigtiff_be = data[0] == b'M' && data[1] == b'M' && data[2] == 0 && data[3] == 43;
    if (is_bigtiff_le || is_bigtiff_be) && data.len() >= 16 {
        if has_dng_version_bigtiff(data, is_bigtiff_be) {
            return FileFormat::Dng;
        }
        return FileFormat::TiffRaw;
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
