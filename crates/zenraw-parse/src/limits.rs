//! Resource limits and checked geometry bounds for untrusted RAW/DNG inputs.

use alloc::format;
use whereat::at;

use crate::error::{AllocPref, LimitKind, ParseError, Result};

/// Strict resource limits enforced BEFORE allocating sensor or tile buffers.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodeLimits {
    max_input_bytes: u64,
    max_dimension: u32,
    max_pixels: u64,
    max_memory_bytes: u64,
    max_ifd_count: usize,
    max_ifd_entries: usize,
    max_ifd_depth: usize,
    max_tiles: usize,
    alloc_pref: AllocPref,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 512 * 1024 * 1024, // 512 MiB
            max_dimension: 65_536,
            max_pixels: 200_000_000,              // 200 MP
            max_memory_bytes: 1024 * 1024 * 1024, // 1 GiB
            max_ifd_count: 64,
            max_ifd_entries: 4096,
            max_ifd_depth: 8,
            max_tiles: 65_536,
            alloc_pref: AllocPref::CodecDefault,
        }
    }
}

impl DecodeLimits {
    /// Create default resource limits.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Maximum allowed input file byte length.
    #[must_use]
    pub fn with_max_input_bytes(mut self, bytes: u64) -> Self {
        self.max_input_bytes = bytes;
        self
    }

    /// Maximum allowed width or height in pixels.
    #[must_use]
    pub fn with_max_dimension(mut self, dim: u32) -> Self {
        self.max_dimension = dim;
        self
    }

    /// Maximum allowed total pixel count (`width * height`).
    #[must_use]
    pub fn with_max_pixels(mut self, pixels: u64) -> Self {
        self.max_pixels = pixels;
        self
    }

    /// Maximum combined working memory in bytes, excluding borrowed input.
    #[must_use]
    pub fn with_max_memory_bytes(mut self, bytes: u64) -> Self {
        self.max_memory_bytes = bytes;
        self
    }

    /// Maximum total IFDs parsed from a single container.
    #[must_use]
    pub fn with_max_ifd_count(mut self, count: usize) -> Self {
        self.max_ifd_count = count;
        self
    }

    /// Maximum entries allowed in any single IFD.
    #[must_use]
    pub fn with_max_ifd_entries(mut self, entries: usize) -> Self {
        self.max_ifd_entries = entries;
        self
    }

    /// Maximum SubIFD nesting depth.
    #[must_use]
    pub fn with_max_ifd_depth(mut self, depth: usize) -> Self {
        self.max_ifd_depth = depth;
        self
    }

    /// Maximum number of strips or tiles in a single image.
    #[must_use]
    pub fn with_max_tiles(mut self, tiles: usize) -> Self {
        self.max_tiles = tiles;
        self
    }

    /// Override fallible vs infallible allocation preference.
    #[must_use]
    pub fn with_alloc_pref(mut self, pref: AllocPref) -> Self {
        self.alloc_pref = pref;
        self
    }

    #[must_use]
    pub fn max_input_bytes(&self) -> u64 {
        self.max_input_bytes
    }

    #[must_use]
    pub fn max_dimension(&self) -> u32 {
        self.max_dimension
    }

    #[must_use]
    pub fn max_pixels(&self) -> u64 {
        self.max_pixels
    }

    #[must_use]
    pub fn max_memory_bytes(&self) -> u64 {
        self.max_memory_bytes
    }

    #[must_use]
    pub fn max_ifd_count(&self) -> usize {
        self.max_ifd_count
    }

    #[must_use]
    pub fn max_ifd_entries(&self) -> usize {
        self.max_ifd_entries
    }

    #[must_use]
    pub fn max_ifd_depth(&self) -> usize {
        self.max_ifd_depth
    }

    #[must_use]
    pub fn max_tiles(&self) -> usize {
        self.max_tiles
    }

    #[must_use]
    pub fn alloc_pref(&self) -> AllocPref {
        self.alloc_pref
    }

    /// Validate input length against `max_input_bytes`.
    pub fn check_input_len(&self, len: usize) -> Result<()> {
        if (len as u64) > self.max_input_bytes {
            return Err(at!(ParseError::LimitExceeded(
                LimitKind::InputBytes,
                format!(
                    "input length {} exceeds limit {}",
                    len, self.max_input_bytes
                ),
            )));
        }
        Ok(())
    }

    pub(crate) fn check_working_memory(&self, bytes: u64) -> Result<()> {
        if bytes > self.max_memory_bytes {
            return Err(at!(ParseError::LimitExceeded(
                LimitKind::Memory,
                format!(
                    "RAW parser working set {bytes} bytes exceeds limit {}",
                    self.max_memory_bytes
                ),
            )));
        }
        Ok(())
    }

    /// Return the budget available while another allocation remains live.
    pub(crate) fn after_reserving(&self, bytes: u64) -> Result<Self> {
        self.check_working_memory(bytes)?;
        Ok(self
            .clone()
            .with_max_memory_bytes(self.max_memory_bytes - bytes))
    }

    /// Validate dimensions, pixel count, and raw sample buffer byte size.
    pub fn check_image_allocation(
        &self,
        width: u32,
        height: u32,
        samples_per_pixel: u32,
        bytes_per_sample: u64,
    ) -> Result<usize> {
        if width == 0 || height == 0 || samples_per_pixel == 0 {
            return Err(at!(ParseError::Malformed(format!(
                "zero image dimension: {width}x{height} spp={samples_per_pixel}"
            ))));
        }
        if width > self.max_dimension || height > self.max_dimension {
            return Err(at!(ParseError::LimitExceeded(
                LimitKind::Dimension,
                format!(
                    "image dimensions {width}x{height} exceed max_dimension {}",
                    self.max_dimension
                ),
            )));
        }
        let pixels = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or_else(|| at!(ParseError::OutOfMemory("pixel count overflow".into())))?;
        if pixels > self.max_pixels {
            return Err(at!(ParseError::LimitExceeded(
                LimitKind::Pixels,
                format!(
                    "pixel count {pixels} exceeds max_pixels {}",
                    self.max_pixels
                ),
            )));
        }
        let samples = pixels
            .checked_mul(u64::from(samples_per_pixel))
            .ok_or_else(|| at!(ParseError::OutOfMemory("sample count overflow".into())))?;
        let bytes = samples
            .checked_mul(bytes_per_sample)
            .ok_or_else(|| at!(ParseError::OutOfMemory("buffer byte size overflow".into())))?;
        if bytes > self.max_memory_bytes {
            return Err(at!(ParseError::LimitExceeded(
                LimitKind::Memory,
                format!(
                    "sensor buffer {} bytes exceeds max_memory_bytes {}",
                    bytes, self.max_memory_bytes
                ),
            )));
        }
        usize::try_from(samples)
            .map_err(|_| at!(ParseError::OutOfMemory("sample count exceeds usize".into())))
    }
}
