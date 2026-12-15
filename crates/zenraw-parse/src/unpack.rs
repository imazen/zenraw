//! Raw sample bit unpackers and TIFF/DNG predictor decoders.
//!
//! Handles uncompressed 8/10/12/14/16-bit integer samples (both packed MSB-first
//! Per TIFF 6.0 / DNG spec and aligned LE/BE 16-bit), 16/24/32-bit IEEE float
//! DNG samples, horizontal differencing (`Predictor = 2`), and DNG floating-point
//! Byte-plane predictors (`Predictor = 3, 34894, 34895`).

use alloc::format;
use alloc::vec;
use whereat::at;

use crate::error::{ParseError, Result};
use crate::tags;
use crate::tiff::ByteOrder;

/// Unpack a single row of `sample_count` integer samples into `dst`.
///
/// Per TIFF 6.0 / DNG spec, sub-16-bit samples (`8`, `10`, `12`, `14`) are packed
/// tightly MSB-first in big-endian byte streams, while 16-bit samples follow the
/// TIFF file's `byte_order`.
pub fn unpack_u16_row(
    src: &[u8],
    dst: &mut [u16],
    bits_per_sample: u16,
    byte_order: ByteOrder,
) -> Result<()> {
    let n = dst.len();
    match bits_per_sample {
        8 => {
            if src.len() < n {
                return Err(at!(ParseError::UnexpectedEof(format!(
                    "8-bit row needs {n} bytes, got {}",
                    src.len()
                ))));
            }
            for (d, &b) in dst.iter_mut().zip(&src[..n]) {
                *d = u16::from(b);
            }
            Ok(())
        }
        16 => {
            let need = n * 2;
            if src.len() < need {
                return Err(at!(ParseError::UnexpectedEof(format!(
                    "16-bit row needs {need} bytes, got {}",
                    src.len()
                ))));
            }
            match byte_order {
                ByteOrder::LittleEndian => {
                    for (d, &chunk) in dst.iter_mut().zip(src[..need].as_chunks::<2>().0) {
                        *d = u16::from_le_bytes(chunk);
                    }
                }
                ByteOrder::BigEndian => {
                    for (d, &chunk) in dst.iter_mut().zip(src[..need].as_chunks::<2>().0) {
                        *d = u16::from_be_bytes(chunk);
                    }
                }
            }
            Ok(())
        }
        1..=15 => {
            // Standard TIFF/DNG packed MSB-first bitstream
            let bps = usize::from(bits_per_sample);
            let total_bits = n
                .checked_mul(bps)
                .ok_or_else(|| at!(ParseError::OutOfMemory("row bit count overflow".into())))?;
            let need_bytes = total_bits.div_ceil(8);
            if src.len() < need_bytes {
                return Err(at!(ParseError::UnexpectedEof(format!(
                    "{bps}-bit packed row needs {need_bytes} bytes, got {}",
                    src.len()
                ))));
            }
            let mask: u32 = (1u32 << bps) - 1;
            let mut bit_buf: u64 = 0;
            let mut bit_cnt: usize = 0;
            let mut byte_idx: usize = 0;

            for d in dst.iter_mut() {
                while bit_cnt < bps {
                    bit_buf = (bit_buf << 8) | u64::from(src[byte_idx]);
                    byte_idx += 1;
                    bit_cnt += 8;
                }
                bit_cnt -= bps;
                *d = ((bit_buf >> bit_cnt) as u32 & mask) as u16;
            }
            Ok(())
        }
        _ => Err(at!(ParseError::UnsupportedType(format!(
            "unsupported integer BitsPerSample={bits_per_sample}"
        )))),
    }
}

/// Undo TIFF Predictor 2 (horizontal differencing) in-place on one `u16` row.
pub fn undo_horizontal_diff_u16(row: &mut [u16], spp: usize) {
    if spp == 0 || row.len() <= spp {
        return;
    }
    for i in spp..row.len() {
        row[i] = row[i].wrapping_add(row[i - spp]);
    }
}

/// Unpack a single row of floating-point DNG samples (`16`, `24`, or `32` bits per sample),
/// optionally undoing DNG floating-point byte-plane predictors (`3`, `34894`, `34895`).
pub fn unpack_f32_row(
    src: &[u8],
    dst: &mut [f32],
    bits_per_sample: u16,
    byte_order: ByteOrder,
    predictor: u16,
    spp: usize,
) -> Result<()> {
    let bytes_per_sample = match bits_per_sample {
        16 => 2usize,
        24 => 3usize,
        32 => 4usize,
        _ => {
            return Err(at!(ParseError::UnsupportedType(format!(
                "unsupported float BitsPerSample={bits_per_sample}"
            ))));
        }
    };
    let n = dst.len();
    let row_bytes = n
        .checked_mul(bytes_per_sample)
        .ok_or_else(|| at!(ParseError::OutOfMemory("float row byte overflow".into())))?;
    if src.len() < row_bytes {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "float row needs {row_bytes} bytes, got {}",
            src.len()
        ))));
    }

    let raw_row = &src[..row_bytes];
    let unpredicted;
    let bytes: &[u8] = match predictor {
        tags::PREDICTOR_NONE => raw_row,
        tags::PREDICTOR_FLOATING_POINT
        | tags::PREDICTOR_FLOATING_POINT_2X
        | tags::PREDICTOR_FLOATING_POINT_4X => {
            let factor = match predictor {
                tags::PREDICTOR_FLOATING_POINT_2X => 2usize,
                tags::PREDICTOR_FLOATING_POINT_4X => 4usize,
                _ => 1usize,
            };
            let stride = spp.max(1) * factor;
            let mut tmp = raw_row.to_vec();
            // Horizontal byte-delta decode across the entire planar-byte row
            for i in stride..tmp.len() {
                tmp[i] = tmp[i].wrapping_add(tmp[i - stride]);
            }
            // Re-interleave MSB..LSB byte planes into big-endian sample bytes
            let mut interleaved = vec![0u8; row_bytes];
            for s in 0..n {
                for b in 0..bytes_per_sample {
                    interleaved[s * bytes_per_sample + b] = tmp[b * n + s];
                }
            }
            unpredicted = interleaved;
            &unpredicted
        }
        other => {
            return Err(at!(ParseError::UnsupportedFeature(format!(
                "unsupported float predictor {other}"
            ))));
        }
    };

    // Floating-point predictor outputs big-endian byte planes per TIFF Tech Note 3 / DNG 1.4 spec.
    let eff_bo = if predictor == tags::PREDICTOR_NONE {
        byte_order
    } else {
        ByteOrder::BigEndian
    };

    match bits_per_sample {
        32 => {
            for (d, &c) in dst.iter_mut().zip(bytes.as_chunks::<4>().0) {
                let bits = match eff_bo {
                    ByteOrder::LittleEndian => u32::from_le_bytes(c),
                    ByteOrder::BigEndian => u32::from_be_bytes(c),
                };
                *d = f32::from_bits(bits);
            }
        }
        16 => {
            for (d, &c) in dst.iter_mut().zip(bytes.as_chunks::<2>().0) {
                let bits = match eff_bo {
                    ByteOrder::LittleEndian => u16::from_le_bytes(c),
                    ByteOrder::BigEndian => u16::from_be_bytes(c),
                };
                *d = f16_bits_to_f32(bits);
            }
        }
        24 => {
            for (d, &c) in dst.iter_mut().zip(bytes.as_chunks::<3>().0) {
                let bits = match eff_bo {
                    ByteOrder::LittleEndian => {
                        u32::from(c[0]) | (u32::from(c[1]) << 8) | (u32::from(c[2]) << 16)
                    }
                    ByteOrder::BigEndian => {
                        (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2])
                    }
                };
                *d = f24_bits_to_f32(bits);
            }
        }
        _ => unreachable!(),
    }

    Ok(())
}

/// Convert IEEE 754 binary16 (half float) bits to `f32`.
#[inline]
#[must_use]
pub fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let mant = u32::from(bits & 0x3FF);
    let out_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal half-float
            let mut m = mant;
            let mut e: i32 = -14;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x3FF;
            sign | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | (0xFF << 23) | (mant << 13)
    } else {
        sign | ((exp + 112) << 23) | (mant << 13)
    };
    f32::from_bits(out_bits)
}

/// Convert DNG 24-bit floating-point (1 sign, 7 exponent bias 63, 16 mantissa) to `f32`.
#[inline]
#[must_use]
pub fn f24_bits_to_f32(bits: u32) -> f32 {
    let sign = (bits >> 23) << 31;
    let exp = (bits >> 16) & 0x7F;
    let mant = bits & 0xFFFF;
    let out_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e: i32 = -62;
            while (m & 0x10000) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0xFFFF;
            sign | (((e + 127) as u32) << 23) | (m << 7)
        }
    } else if exp == 127 {
        sign | (0xFF << 23) | (mant << 7)
    } else {
        sign | ((exp + 64) << 23) | (mant << 7)
    };
    f32::from_bits(out_bits)
}
