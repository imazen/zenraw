//! Error types and fallible allocation utilities for `zenraw-develop`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::{At, at};
use zenraw_parse::AllocPref;

/// Errors produced during RAW image development.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DevelopError {
    /// Invalid caller parameters (e.g., NaN exposure, zero WB multiplier).
    #[error("invalid develop parameters: {0}")]
    InvalidParameters(String),

    /// Buffer dimension mismatch.
    #[error("invalid pixel buffer: {0}")]
    InvalidBuffer(String),

    /// Unsupported sensor/CFA layout or opcode.
    #[error("unsupported RAW development feature: {0}")]
    UnsupportedFeature(String),

    /// Configured resource ceiling exceeded (`max_pixels` or `max_decode_bytes`).
    #[error("resource limit exceeded: {0}")]
    LimitExceeded(String),

    /// Fallible allocation failed or size overflowed `usize`.
    #[error("out of memory: {0}")]
    OutOfMemory(String),

    /// Cooperative cancellation via `how-far`/`enough`.
    #[error("stopped: {0}")]
    Stopped(enough::StopReason),

    /// `zenpixels::PixelBuf` construction error.
    #[error("pixel buffer error: {0}")]
    Buffer(zenpixels::BufferError),
}

impl From<enough::StopReason> for DevelopError {
    fn from(reason: enough::StopReason) -> Self {
        Self::Stopped(reason)
    }
}

impl enough::AsStopReason for DevelopError {
    fn as_stop_reason(&self) -> Option<enough::StopReason> {
        match self {
            Self::Stopped(r) => Some(*r),
            _ => None,
        }
    }
}

impl From<zenpixels::BufferError> for DevelopError {
    fn from(err: zenpixels::BufferError) -> Self {
        Self::Buffer(err)
    }
}

/// Crate result alias carrying `whereat` location traces.
pub type Result<T> = core::result::Result<T, At<DevelopError>>;

/// Allocate `n` zeroed POD elements via `bytemuck::allocation::try_zeroed_vec`.
pub fn alloc_zeroed<T: bytemuck::Zeroable>(
    pref: AllocPref,
    site_default_fallible: bool,
    n: usize,
) -> Result<Vec<T>> {
    bytemuck::allocation::try_zeroed_vec(n).map_err(|()| {
        if !pref.is_fallible(site_default_fallible) {
            let layout = core::alloc::Layout::array::<T>(n).expect("capacity overflow");
            alloc::alloc::handle_alloc_error(layout);
        }
        at!(DevelopError::OutOfMemory(format!(
            "out of memory allocating {n} elements of {} bytes",
            core::mem::size_of::<T>()
        )))
    })
}

/// Allocate an empty `Vec<T>` honoring `AllocPref`.
pub fn vec_with_capacity<T>(
    pref: AllocPref,
    site_default_fallible: bool,
    cap: usize,
) -> Result<Vec<T>> {
    if pref.is_fallible(site_default_fallible) {
        let mut v = Vec::new();
        v.try_reserve_exact(cap).map_err(|_| {
            at!(DevelopError::OutOfMemory(format!(
                "out of memory reserving {cap} elements of {} bytes",
                core::mem::size_of::<T>()
            )))
        })?;
        Ok(v)
    } else {
        Ok(Vec::with_capacity(cap))
    }
}
