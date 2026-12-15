//! Unified error types for `zenraw` with `whereat::At` tracing and `zencodec::CategorizedError`.

use alloc::string::String;
use zenraw_develop::DevelopError;
use zenraw_parse::{LimitKind, ParseError};

/// Errors from RAW/DNG decode and development operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RawError {
    /// Corrupt or structurally invalid RAW/DNG bytes.
    #[error("malformed RAW/DNG data: {0}")]
    Malformed(String),

    /// Input ended before a complete header or image could be read.
    #[error("unexpected end of RAW/DNG data: {0}")]
    UnexpectedEof(String),

    /// Recognized-but-unsupported RAW dialect or compression codec.
    #[error("unsupported RAW/DNG variant: {0}")]
    UnsupportedType(String),

    /// Structurally valid RAW uses a feature not enabled or implemented.
    #[error("unsupported RAW/DNG feature: {0}")]
    UnsupportedFeature(String),

    /// Unsupported `zencodec` operation (e.g., streaming row decode, animation).
    #[cfg(feature = "zencodec")]
    #[error("{0}")]
    UnsupportedOperation(zencodec::UnsupportedOperation),

    /// Caller-supplied parameters are invalid.
    #[error("invalid parameters: {0}")]
    InvalidParameters(String),

    /// Caller-supplied pixel buffer size mismatch.
    #[error("invalid buffer: {0}")]
    InvalidBuffer(String),

    /// Configured resource ceiling exceeded.
    #[error("limit exceeded ({0}): {1}")]
    LimitExceeded(RawLimitKind, String),

    /// Fallible allocation failed or size computation overflowed `usize`.
    #[error("out of memory: {0}")]
    OutOfMemory(String),

    /// Sink / I/O failure.
    #[error("I/O error: {0}")]
    Io(String),

    /// Operation stopped by cooperative cancellation (`how-far`/`enough`).
    #[error("stopped: {0}")]
    Stopped(enough::StopReason),

    /// `zenpixels::PixelBuf` construction failure.
    #[error("buffer error: {0}")]
    Buffer(zenpixels::BufferError),
}

/// Which resource ceiling a [`RawError::LimitExceeded`] refers to.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RawLimitKind {
    Width,
    Height,
    Pixels,
    Memory,
    InputSize,
}

impl core::fmt::Display for RawLimitKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Width => f.write_str("width"),
            Self::Height => f.write_str("height"),
            Self::Pixels => f.write_str("pixels"),
            Self::Memory => f.write_str("memory"),
            Self::InputSize => f.write_str("input size"),
        }
    }
}

#[cfg(feature = "zencodec")]
impl RawLimitKind {
    pub(crate) fn to_zencodec(self) -> zencodec::errors::LimitKind {
        match self {
            Self::Width => zencodec::errors::LimitKind::Width,
            Self::Height => zencodec::errors::LimitKind::Height,
            Self::Pixels => zencodec::errors::LimitKind::Pixels,
            Self::Memory => zencodec::errors::LimitKind::Memory,
            Self::InputSize => zencodec::errors::LimitKind::InputSize,
        }
    }

    pub(crate) fn from_zencodec(k: zencodec::errors::LimitKind) -> Self {
        match k {
            zencodec::errors::LimitKind::Width => Self::Width,
            zencodec::errors::LimitKind::Height => Self::Height,
            zencodec::errors::LimitKind::Pixels => Self::Pixels,
            zencodec::errors::LimitKind::Memory => Self::Memory,
            zencodec::errors::LimitKind::InputSize => Self::InputSize,
            _ => Self::Memory,
        }
    }
}

impl From<enough::StopReason> for RawError {
    fn from(reason: enough::StopReason) -> Self {
        Self::Stopped(reason)
    }
}

impl enough::AsStopReason for RawError {
    fn as_stop_reason(&self) -> Option<enough::StopReason> {
        match self {
            Self::Stopped(r) => Some(*r),
            _ => None,
        }
    }
}

impl From<zenpixels::BufferError> for RawError {
    fn from(e: zenpixels::BufferError) -> Self {
        Self::Buffer(e)
    }
}

#[cfg(feature = "zencodec")]
impl From<zencodec::UnsupportedOperation> for RawError {
    fn from(op: zencodec::UnsupportedOperation) -> Self {
        Self::UnsupportedOperation(op)
    }
}

impl From<ParseError> for RawError {
    fn from(e: ParseError) -> Self {
        match e {
            ParseError::Malformed(s) => Self::Malformed(s),
            ParseError::UnexpectedEof(s) => Self::UnexpectedEof(s),
            ParseError::UnsupportedType(s) => Self::UnsupportedType(s),
            ParseError::UnsupportedFeature(s) => Self::UnsupportedFeature(s),
            ParseError::LimitExceeded(kind, s) => {
                let rk = match kind {
                    LimitKind::InputBytes => RawLimitKind::InputSize,
                    LimitKind::Pixels => RawLimitKind::Pixels,
                    LimitKind::Dimension => RawLimitKind::Width,
                    LimitKind::Memory | LimitKind::Structure => RawLimitKind::Memory,
                    _ => RawLimitKind::Memory,
                };
                Self::LimitExceeded(rk, s)
            }
            ParseError::OutOfMemory(s) => Self::OutOfMemory(s),
            ParseError::Stopped(r) => Self::Stopped(r),
            other => Self::Malformed(alloc::format!("{other}")),
        }
    }
}

impl From<DevelopError> for RawError {
    fn from(e: DevelopError) -> Self {
        match e {
            DevelopError::InvalidParameters(s) => Self::InvalidParameters(s),
            DevelopError::InvalidBuffer(s) => Self::InvalidBuffer(s),
            DevelopError::UnsupportedFeature(s) => Self::UnsupportedFeature(s),
            DevelopError::LimitExceeded(s) => Self::LimitExceeded(RawLimitKind::Memory, s),
            DevelopError::OutOfMemory(s) => Self::OutOfMemory(s),
            DevelopError::Stopped(r) => Self::Stopped(r),
            DevelopError::Buffer(b) => Self::Buffer(b),
            other => Self::Malformed(alloc::format!("{other}")),
        }
    }
}

/// Result type alias carrying `whereat::At<RawError>` location traces.
pub type Result<T> = core::result::Result<T, whereat::At<RawError>>;

#[cfg(feature = "zencodec")]
impl From<RawError> for whereat::At<zencodec::CodecError> {
    #[track_caller]
    fn from(e: RawError) -> Self {
        use whereat::ErrorAtExt;
        zencodec::CodecError::of(e.start_at())
    }
}

#[cfg(feature = "zencodec")]
impl zencodec::errors::CategorizedError for RawError {
    fn codec_name(&self) -> Option<&'static str> {
        Some("zenraw")
    }

    fn category(&self) -> zencodec::ErrorCategory {
        use zencodec::errors::{
            ImageError, InternalKind, RequestError, ResourceError, UnsupportedImageKind,
        };
        match self {
            RawError::Malformed(_) => ImageError::Malformed.into(),
            RawError::UnexpectedEof(_) => ImageError::UnexpectedEof.into(),
            RawError::UnsupportedType(_) => {
                ImageError::Unsupported(UnsupportedImageKind::Type).into()
            }
            RawError::UnsupportedFeature(_) => {
                ImageError::Unsupported(UnsupportedImageKind::Feature).into()
            }
            RawError::UnsupportedOperation(op) => op.category(),
            RawError::InvalidParameters(_) => {
                RequestError::Invalid(zencodec::errors::InvalidKind::Parameters).into()
            }
            RawError::InvalidBuffer(_) => {
                RequestError::Invalid(zencodec::errors::InvalidKind::Buffer).into()
            }
            RawError::LimitExceeded(kind, _) => ResourceError::Limits(kind.to_zencodec()).into(),
            RawError::OutOfMemory(_) => ResourceError::OutOfMemory.into(),
            RawError::Io(_) => zencodec::ErrorCategory::Io(zencodec::errors::CodecIoKind::opaque()),
            RawError::Stopped(r) => (*r).into(),
            RawError::Buffer(zenpixels::BufferError::AllocationFailed) => {
                ResourceError::OutOfMemory.into()
            }
            RawError::Buffer(_) => InternalKind::Bug.into(),
        }
    }
}
