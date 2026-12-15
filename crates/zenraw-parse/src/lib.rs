//! Pure-Rust camera RAW and DNG container, metadata, and bitstream decoder.
//!
//! - `#![no_std]` + `alloc` (default features enable `std` and `deflate`; `jpeg`, `jxl`, `nikon-he` are opt-in)
//! - `#![forbid(unsafe_code)]`
//! - Zero shelling out (`std::process::Command` forbidden)
//! - Fallible allocations (`bytemuck::allocation::try_zeroed_vec`), strict `DecodeLimits`
//! - Cooperative cancellation via `how_far::Pulse` and traced errors via `whereat::At`

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

whereat::define_at_crate_info!(path = "crates/zenraw-parse/");

pub mod apple;
pub mod arw;
pub mod classify;
pub mod cr2;
pub mod dng;
pub mod error;
pub mod exif;
pub mod limits;
pub mod ljpeg;
pub mod makernote;
pub mod nef;
pub mod opcodes;
pub mod orf;
pub mod pef;
pub mod raf;
pub mod rw2;
pub mod tags;
pub mod tiff;
pub mod tiff_ep;
pub mod unpack;
pub mod xmp;

pub use apple::{GainMapInfo, ProfileGainTableMap, extract_gain_map};
pub use arw::{decode_arw, probe_arw};
pub use classify::{FileFormat, classify};
pub use cr2::{decode_cr2, probe_cr2};
pub use dng::{
    BlackLevelSpec, CfaPattern, DngColorProfile, HueSatMap, Mat3, RawData, RawImage, RawMetadata,
    SensorLayout, decode_dng, probe_dng,
};
pub use error::{AllocPref, LimitKind, ParseError, Result};
pub use limits::DecodeLimits;
pub use ljpeg::{LjpegHeader, LjpegImage, decode_ljpeg, parse_ljpeg_header};
pub use nef::{decode_nef, probe_nef};
pub use opcodes::{AreaSpec, DngOpcode, OpcodeEntry, WarpRectilinearPlane, parse_opcode_list};
pub use orf::{decode_orf, probe_orf};
pub use pef::{decode_pef, probe_pef};
pub use raf::{decode_raf, probe_raf};
pub use rw2::{decode_rw2, probe_rw2};
pub use tiff::{ByteOrder, Ifd, IfdEntry, IfdKind, TiffFile, TiffKind};
pub use tiff_ep::{decode_tiff_ep, probe_tiff_ep};

use alloc::format;
use whereat::at;

/// Probe any supported RAW/DNG file's metadata without decoding pixel data.
pub fn probe(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: Option<&dyn how_far::Pulse>,
) -> Result<RawMetadata> {
    let pulse = pulse.unwrap_or(&how_far::NoPulse);
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    limits.check_input_len(data.len())?;

    let fmt = classify(data);
    let meta = match fmt {
        FileFormat::Dng | FileFormat::AppleDng => probe_dng(data, limits)?,
        FileFormat::Cr2 => probe_cr2(data, limits)?,
        FileFormat::Nef => probe_nef(data, limits)?,
        FileFormat::Arw => probe_arw(data, limits)?,
        FileFormat::Pef => probe_pef(data, limits)?,
        FileFormat::Raf => probe_raf(data, limits)?,
        FileFormat::Rw2 => probe_rw2(data, limits)?,
        FileFormat::Orf => probe_orf(data, limits)?,
        FileFormat::TiffRaw => probe_tiff_ep(data, limits)?,
        FileFormat::AppleAmpf => {
            return Err(at!(ParseError::UnsupportedType(
                "Apple AMPF is a processed JPEG + HDR gain map, not a RAW sensor file".into()
            )));
        }
        FileFormat::Cr3 | FileFormat::Nrw | FileFormat::Srf | FileFormat::Sr2 => {
            return Err(unsupported_format(fmt));
        }
        FileFormat::Jpeg | FileFormat::Unknown => {
            return Err(at!(ParseError::Malformed(format!(
                "input is not a recognized RAW/DNG format ({fmt})"
            ))));
        }
    };

    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    Ok(meta)
}

/// Decode any supported RAW/DNG file into raw sensor samples (`RawImage`).
pub fn decode(
    data: &[u8],
    limits: &DecodeLimits,
    pulse: Option<&dyn how_far::Pulse>,
) -> Result<RawImage> {
    let pulse = pulse.unwrap_or(&how_far::NoPulse);
    pulse.check().map_err(|r| at!(ParseError::from(r)))?;
    limits.check_input_len(data.len())?;

    let fmt = classify(data);
    match fmt {
        FileFormat::Dng | FileFormat::AppleDng => decode_dng(data, limits, pulse),
        FileFormat::Cr2 => decode_cr2(data, limits, pulse),
        FileFormat::Nef => decode_nef(data, limits, pulse),
        FileFormat::Arw => decode_arw(data, limits, pulse),
        FileFormat::Pef => decode_pef(data, limits, pulse),
        FileFormat::Raf => decode_raf(data, limits, pulse),
        FileFormat::Rw2 => decode_rw2(data, limits, pulse),
        FileFormat::Orf => decode_orf(data, limits, pulse),
        FileFormat::TiffRaw => decode_tiff_ep(data, limits, pulse),
        FileFormat::AppleAmpf => Err(at!(ParseError::UnsupportedType(
            "Apple AMPF is a processed JPEG + HDR gain map, not a RAW sensor file".into()
        ))),
        FileFormat::Cr3 | FileFormat::Nrw | FileFormat::Srf | FileFormat::Sr2 => {
            Err(unsupported_format(fmt))
        }
        FileFormat::Jpeg | FileFormat::Unknown => Err(at!(ParseError::Malformed(format!(
            "input is not a recognized RAW/DNG format ({fmt})"
        )))),
    }
}

fn unsupported_format(fmt: FileFormat) -> whereat::At<ParseError> {
    at!(ParseError::UnsupportedType(format!(
        "{fmt} is not supported by zenraw"
    )))
}
