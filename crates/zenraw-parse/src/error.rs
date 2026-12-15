//! Error types and fallible allocation utilities for `zenraw-parse`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::{At, at};

/// Which resource ceiling was exceeded during RAW/DNG parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LimitKind {
    /// Input byte length exceeded `max_input_bytes`.
    InputBytes,
    /// Image pixel count (`width * height`) exceeded `max_pixels`.
    Pixels,
    /// Width or height exceeded `max_dimension`.
    Dimension,
    /// Working-set or allocation size exceeded `max_memory_bytes`.
    Memory,
    /// Structural container ceiling (IFD count, entries, nesting, tiles) exceeded.
    Structure,
}

/// Errors produced by `zenraw-parse`.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseError {
    /// Input bytes are corrupt or violate container/bitstream syntax.
    #[error("malformed RAW/DNG data: {0}")]
    Malformed(String),

    /// Input ended before a required header, IFD, or bitstream finished.
    #[error("unexpected end of RAW/DNG data: {0}")]
    UnexpectedEof(String),

    /// Recognized RAW/DNG variant or compression codec not supported by this build.
    #[error("unsupported RAW/DNG variant: {0}")]
    UnsupportedType(String),

    /// Specific feature (e.g., tile compression feature flag disabled) unavailable.
    #[error("unsupported RAW/DNG feature: {0}")]
    UnsupportedFeature(String),

    /// Caller-configured resource limit exceeded.
    #[error("limit exceeded ({0:?}): {1}")]
    LimitExceeded(LimitKind, String),

    /// Fallible allocation failed or size computation overflowed `usize`.
    #[error("out of memory: {0}")]
    OutOfMemory(String),

    /// Cooperative cancellation via `how-far`/`enough`.
    #[error("stopped: {0}")]
    Stopped(enough::StopReason),
}

impl From<enough::StopReason> for ParseError {
    fn from(reason: enough::StopReason) -> Self {
        Self::Stopped(reason)
    }
}

/// Crate result alias carrying `whereat` location traces.
pub type Result<T> = core::result::Result<T, At<ParseError>>;

impl ParseError {
    pub(crate) fn is_allocation_error(&self) -> bool {
        matches!(
            self,
            Self::LimitExceeded(LimitKind::Memory, _) | Self::OutOfMemory(_)
        )
    }
}

impl enough::AsStopReason for ParseError {
    fn as_stop_reason(&self) -> Option<enough::StopReason> {
        match self {
            Self::Stopped(r) => Some(*r),
            _ => None,
        }
    }
}

/// Caller preference for allocation fallibility.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AllocPref {
    /// Big untrusted-sized buffers fallible; tiny fixed scratch infallible.
    #[default]
    CodecDefault,
    /// Force fallible allocation everywhere.
    Fallible,
    /// Force infallible allocation everywhere.
    Infallible,
}

impl AllocPref {
    #[inline]
    #[must_use]
    pub fn is_fallible(self, site_default_fallible: bool) -> bool {
        match self {
            Self::Fallible => true,
            Self::Infallible => false,
            Self::CodecDefault => site_default_fallible,
        }
    }
}

/// Allocate `n` zero-initialized elements of a `bytemuck::Zeroable` type.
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
        at!(ParseError::OutOfMemory(format!(
            "out of memory allocating {n} elements of {} bytes",
            core::mem::size_of::<T>()
        )))
    })
}

/// Allocate an empty `Vec<T>` with fallible `try_reserve_exact`.
pub fn vec_with_capacity<T>(
    pref: AllocPref,
    site_default_fallible: bool,
    cap: usize,
) -> Result<Vec<T>> {
    if pref.is_fallible(site_default_fallible) {
        let mut v = Vec::new();
        v.try_reserve_exact(cap).map_err(|_| {
            at!(ParseError::OutOfMemory(format!(
                "out of memory reserving {cap} elements of {} bytes",
                core::mem::size_of::<T>()
            )))
        })?;
        Ok(v)
    } else {
        Ok(Vec::with_capacity(cap))
    }
}
