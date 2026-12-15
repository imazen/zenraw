//! Hardened, zero-unsafe TIFF 6.0 / BigTIFF / TIFF-EP IFD parser.
//!
//! Supports classic 32-bit TIFF (`42`), BigTIFF (`43`), Olympus ORF (`RO`/`RS`),
//! And Panasonic RW2 (`0x0055`) headers, recursive SubIFDs, EXIF/GPS IFDs,
//! Cycle detection, and checked 64-bit bounds arithmetic.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;

use crate::error::{LimitKind, ParseError, Result, vec_with_capacity};
use crate::limits::DecodeLimits;
use crate::tags;

/// Byte order of a TIFF structure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ByteOrder {
    #[default]
    LittleEndian,
    BigEndian,
}

/// TIFF container variant detected from the header magic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TiffKind {
    /// Standard 32-bit TIFF (magic 42).
    Classic,
    /// 64-bit BigTIFF (magic 43, offset size 8).
    BigTiff,
    /// Olympus ORF (`IIRO` / `IIRS`).
    OlympusOrf,
    /// Panasonic RW2 (`II\x55\x00`).
    PanasonicRw2,
}

/// Logical role of an IFD in the directory tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IfdKind {
    /// Top-level IFD chain (IFD0, IFD1, ...).
    Main(usize),
    /// SubIFD referenced via tag `0x014A`.
    SubIfd,
    /// EXIF IFD referenced via tag `0x8769`.
    Exif,
    /// GPS IFD referenced via tag `0x8825`.
    Gps,
    /// MakerNote IFD embedded inside EXIF tag `0x927C`.
    MakerNote,
}

/// A single TIFF IFD entry (unified across Classic TIFF and BigTIFF).
#[derive(Clone, Debug)]
pub struct IfdEntry {
    tag: u16,
    dtype: u16,
    count: u64,
    /// Raw 8-byte value/offset slot (classic TIFF uses `0..4`, zero-padded in `4..8`).
    value_offset: [u8; 8],
    is_bigtiff: bool,
}

impl IfdEntry {
    #[inline]
    #[must_use]
    pub const fn tag(&self) -> u16 {
        self.tag
    }

    #[inline]
    #[must_use]
    pub const fn dtype(&self) -> u16 {
        self.dtype
    }

    #[inline]
    #[must_use]
    pub const fn count(&self) -> u64 {
        self.count
    }

    /// Total value payload size in bytes, or `None` on unknown type or overflow.
    #[inline]
    #[must_use]
    pub fn byte_size(&self) -> Option<u64> {
        let elem = tiff_type_size(self.dtype)?;
        self.count.checked_mul(elem)
    }

    #[inline]
    #[must_use]
    const fn inline_cap(&self) -> u64 {
        if self.is_bigtiff { 8 } else { 4 }
    }

    /// Slice the raw value bytes of this entry from the enclosing TIFF buffer.
    #[must_use]
    pub fn raw_bytes<'a>(&'a self, data: &'a [u8], byte_order: ByteOrder) -> Option<&'a [u8]> {
        let size = self.byte_size()?;
        if size == 0 {
            return None;
        }
        let size_usize = usize::try_from(size).ok()?;
        if size <= self.inline_cap() {
            Some(&self.value_offset[..size_usize])
        } else {
            let offset_u64 = if self.is_bigtiff {
                read_u64_arr(self.value_offset, byte_order)
            } else {
                u64::from(read_u32_arr(
                    [
                        self.value_offset[0],
                        self.value_offset[1],
                        self.value_offset[2],
                        self.value_offset[3],
                    ],
                    byte_order,
                ))
            };
            let offset = usize::try_from(offset_u64).ok()?;
            let end = offset.checked_add(size_usize)?;
            data.get(offset..end)
        }
    }
}

/// A parsed TIFF IFD.
#[derive(Clone, Debug)]
pub struct Ifd {
    offset: u64,
    kind: IfdKind,
    entries: Vec<IfdEntry>,
    next_ifd_offset: u64,
}

impl Ifd {
    pub(crate) fn heap_bytes(&self) -> u64 {
        heap_bytes(&self.entries)
    }

    #[inline]
    #[must_use]
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    #[inline]
    #[must_use]
    pub const fn kind(&self) -> IfdKind {
        self.kind
    }

    #[inline]
    #[must_use]
    pub fn entries(&self) -> &[IfdEntry] {
        &self.entries
    }

    #[inline]
    #[must_use]
    pub const fn next_ifd_offset(&self) -> u64 {
        self.next_ifd_offset
    }

    /// Find the first entry with the given tag ID.
    #[must_use]
    pub fn entry(&self, tag: u16) -> Option<&IfdEntry> {
        self.entries.iter().find(|e| e.tag == tag)
    }

    /// Read a single unsigned integer (`BYTE`/`SHORT`/`LONG`/`IFD`/`LONG8`/`IFD8`).
    #[must_use]
    pub fn u64_val(&self, data: &[u8], bo: ByteOrder, tag: u16) -> Option<u64> {
        let e = self.entry(tag)?;
        let b = e.raw_bytes(data, bo)?;
        read_uint_at(b, 0, e.dtype, bo)
    }

    /// Read a single `u32` value.
    #[must_use]
    pub fn u32_val(&self, data: &[u8], bo: ByteOrder, tag: u16) -> Option<u32> {
        u32::try_from(self.u64_val(data, bo, tag)?).ok()
    }

    /// Read a single `u16` value.
    #[must_use]
    pub fn u16_val(&self, data: &[u8], bo: ByteOrder, tag: u16) -> Option<u16> {
        u16::try_from(self.u64_val(data, bo, tag)?).ok()
    }

    /// Read a vector of unsigned integers (capped at `max_count`).
    #[must_use]
    pub fn u64_vec(&self, data: &[u8], bo: ByteOrder, tag: u16, max_count: usize) -> Vec<u64> {
        let Some(e) = self.entry(tag) else {
            return Vec::new();
        };
        let Some(b) = e.raw_bytes(data, bo) else {
            return Vec::new();
        };
        let Some(elem) = tiff_type_size(e.dtype) else {
            return Vec::new();
        };
        let elem = elem as usize;
        let count = usize::try_from(e.count)
            .unwrap_or(usize::MAX)
            .min(b.len() / elem)
            .min(max_count);
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            if let Some(v) = read_uint_at(b, i * elem, e.dtype, bo) {
                out.push(v);
            }
        }
        out
    }

    /// Read a vector of numeric values as `f64` (handles `BYTE`/`SHORT`/`LONG`/`RATIONAL`/`SRATIONAL`/`FLOAT`/`DOUBLE`/`SBYTE`/`SSHORT`/`SLONG`).
    #[must_use]
    pub fn f64_vec(&self, data: &[u8], bo: ByteOrder, tag: u16, max_count: usize) -> Vec<f64> {
        let Some(e) = self.entry(tag) else {
            return Vec::new();
        };
        let Some(b) = e.raw_bytes(data, bo) else {
            return Vec::new();
        };
        let Some(elem) = tiff_type_size(e.dtype) else {
            return Vec::new();
        };
        let elem = elem as usize;
        let count = usize::try_from(e.count)
            .unwrap_or(usize::MAX)
            .min(b.len() / elem)
            .min(max_count);
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            if let Some(v) = read_f64_at(b, i * elem, e.dtype, bo) {
                out.push(v);
            }
        }
        out
    }

    /// Read a single numeric value as `f64`.
    #[must_use]
    pub fn f64_val(&self, data: &[u8], bo: ByteOrder, tag: u16) -> Option<f64> {
        self.f64_vec(data, bo, tag, 1).into_iter().next()
    }

    /// Read a NUL-terminated ASCII string tag.
    #[must_use]
    pub fn ascii_val(&self, data: &[u8], bo: ByteOrder, tag: u16) -> Option<String> {
        let e = self.entry(tag)?;
        if e.dtype != 2 && e.dtype != 1 && e.dtype != 7 {
            return None;
        }
        let b = e.raw_bytes(data, bo)?;
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        let s = core::str::from_utf8(&b[..end]).ok()?.trim();
        Some(String::from(s))
    }

    /// Read raw bytes of a tag (for `BYTE`/`UNDEFINED`/blobs).
    #[must_use]
    pub fn bytes_val<'a>(&'a self, data: &'a [u8], bo: ByteOrder, tag: u16) -> Option<&'a [u8]> {
        self.entry(tag)?.raw_bytes(data, bo)
    }
}

/// Complete parsed TIFF directory tree.
#[derive(Clone, Debug)]
pub struct TiffFile {
    byte_order: ByteOrder,
    kind: TiffKind,
    ifds: Vec<Ifd>,
}

fn heap_bytes<T>(vec: &Vec<T>) -> u64 {
    (vec.capacity() as u64).saturating_mul(size_of::<T>() as u64)
}

#[derive(Default)]
struct IfdTraversal {
    ifds: Vec<Ifd>,
    visited: Vec<u64>,
    entry_bytes: u64,
}

impl IfdTraversal {
    fn read(
        &mut self,
        data: &[u8],
        offset: u64,
        bo: ByteOrder,
        is_bigtiff: bool,
        kind: IfdKind,
        limits: &DecodeLimits,
    ) -> Result<usize> {
        let retained = self.entry_bytes + heap_bytes(&self.ifds) + heap_bytes(&self.visited);
        // Exact-capacity growth, including the old allocation if realloc moves it.
        reserve_if_full(&mut self.visited, retained, limits)?;
        self.visited.push(offset);
        let retained = self.entry_bytes + heap_bytes(&self.ifds) + heap_bytes(&self.visited);
        reserve_if_full(&mut self.ifds, retained, limits)?;
        let retained = self.entry_bytes + heap_bytes(&self.ifds) + heap_bytes(&self.visited);
        let available = limits.after_reserving(retained)?;
        let ifd = parse_single_ifd(data, offset, bo, is_bigtiff, kind, &available)?;
        self.entry_bytes += ifd.heap_bytes();
        let index = self.ifds.len();
        self.ifds.push(ifd);
        Ok(index)
    }
}

fn reserve_if_full<T>(vec: &mut Vec<T>, retained: u64, limits: &DecodeLimits) -> Result<()> {
    if vec.len() == vec.capacity() {
        let new_bytes = (vec.len() as u64 + 1).saturating_mul(size_of::<T>() as u64);
        limits.check_working_memory(retained.saturating_add(new_bytes))?;
        vec.try_reserve_exact(1)
            .map_err(|_| at!(ParseError::OutOfMemory("TIFF traversal".into())))?;
    }
    Ok(())
}

impl TiffFile {
    /// Parse a TIFF/BigTIFF/ORF/RW2 container's IFD tree with strict resource bounds.
    pub fn parse(data: &[u8], limits: &DecodeLimits) -> Result<Self> {
        limits.check_input_len(data.len())?;
        if data.len() < 8 {
            return Err(at!(ParseError::UnexpectedEof(
                "TIFF header shorter than 8 bytes".into()
            )));
        }

        let byte_order = match (data[0], data[1]) {
            (b'I', b'I') => ByteOrder::LittleEndian,
            (b'M', b'M') => ByteOrder::BigEndian,
            _ => {
                return Err(at!(ParseError::Malformed(
                    "invalid TIFF byte-order marker".into()
                )));
            }
        };

        let magic = read_u16(data, 2, byte_order);
        let (kind, first_ifd) = match (byte_order, magic) {
            (_, 42) => (TiffKind::Classic, u64::from(read_u32(data, 4, byte_order))),
            (_, 43) => {
                if data.len() < 16 {
                    return Err(at!(ParseError::UnexpectedEof(
                        "BigTIFF header shorter than 16 bytes".into()
                    )));
                }
                let off_size = read_u16(data, 4, byte_order);
                let zero = read_u16(data, 6, byte_order);
                if off_size != 8 || zero != 0 {
                    return Err(at!(ParseError::Malformed(format!(
                        "unsupported BigTIFF offset size {off_size} / reserved {zero}"
                    ))));
                }
                (TiffKind::BigTiff, read_u64(data, 8, byte_order))
            }
            (ByteOrder::LittleEndian, 0x4F52 | 0x5352) => (
                TiffKind::OlympusOrf,
                u64::from(read_u32(data, 4, byte_order)),
            ),
            (ByteOrder::LittleEndian, 0x0055) => (
                TiffKind::PanasonicRw2,
                u64::from(read_u32(data, 4, byte_order)),
            ),
            _ => {
                return Err(at!(ParseError::Malformed(format!(
                    "unrecognized TIFF magic 0x{magic:04X}"
                ))));
            }
        };

        let is_bigtiff = kind == TiffKind::BigTiff;
        let mut traversal = IfdTraversal::default();

        // Walk top-level IFD chain
        let mut cur = first_ifd;
        let mut main_idx = 0usize;
        while cur != 0 {
            if traversal.visited.contains(&cur) {
                break; // cycle guard
            }
            if traversal.ifds.len() >= limits.max_ifd_count() {
                return Err(at!(ParseError::LimitExceeded(
                    LimitKind::Structure,
                    format!("IFD count exceeded limit {}", limits.max_ifd_count()),
                )));
            }
            let idx = traversal.read(
                data,
                cur,
                byte_order,
                is_bigtiff,
                IfdKind::Main(main_idx),
                limits,
            )?;
            let next = traversal.ifds[idx].next_ifd_offset;
            main_idx += 1;

            // Recursively parse SubIFDs / EXIF / GPS referenced from this IFD
            collect_child_ifds(data, byte_order, is_bigtiff, idx, 1, limits, &mut traversal)?;

            cur = next;
        }

        if traversal.ifds.is_empty() {
            return Err(at!(ParseError::Malformed(
                "TIFF file contains no IFDs".into()
            )));
        }

        Ok(Self {
            byte_order,
            kind,
            ifds: traversal.ifds,
        })
    }

    #[inline]
    #[must_use]
    pub const fn byte_order(&self) -> ByteOrder {
        self.byte_order
    }

    #[inline]
    #[must_use]
    pub const fn kind(&self) -> TiffKind {
        self.kind
    }

    /// All parsed IFDs (IFD0 first, followed by chained IFDs and SubIFDs/EXIF/GPS).
    #[inline]
    #[must_use]
    pub fn ifds(&self) -> &[Ifd] {
        &self.ifds
    }

    pub(crate) fn heap_bytes(&self) -> u64 {
        heap_bytes(&self.ifds) + self.ifds.iter().map(Ifd::heap_bytes).sum::<u64>()
    }

    /// Reserve the live directory tree and the bounded TIFF metadata and index copies.
    /// Tag values that remain borrowed do not consume the budget.
    pub(crate) fn decode_limits(
        &self,
        data: &[u8],
        limits: &DecodeLimits,
        fixed_scratch: u64,
    ) -> Result<DecodeLimits> {
        let mut bytes = self.heap_bytes().saturating_add(fixed_scratch);
        for ifd in self.ifds() {
            for entry in ifd.entries() {
                let count = entry.count();
                let size = match entry.tag() {
                    // Two copies of a directory's indexes may coexist (ORF).
                    tags::STRIP_OFFSETS
                    | tags::STRIP_BYTE_COUNTS
                    | tags::TILE_OFFSETS
                    | tags::TILE_BYTE_COUNTS => {
                        count.min(limits.max_tiles().max(65_536) as u64) * 16
                    }
                    // Numeric conversion and a destination vector may coexist.
                    tags::BLACK_LEVEL => count.min(1024) * 8,
                    tags::BLACK_LEVEL_DELTA_H | tags::BLACK_LEVEL_DELTA_V => {
                        count.min(u64::from(limits.max_dimension())) * 8
                    }
                    tags::MASKED_AREAS => count.min(64) * 16,
                    tags::LINEARIZATION_TABLE => count.min(65_536) * 10,
                    tags::PROFILE_TONE_CURVE => count.min(16_384) * 16,
                    tags::PROFILE_HUE_SAT_MAP_DATA_1
                    | tags::PROFILE_HUE_SAT_MAP_DATA_2
                    | tags::PROFILE_LOOK_TABLE_DATA => count.min(4 * 1024 * 1024) * 16,
                    tags::MAKE | tags::MODEL | tags::UNIQUE_CAMERA_MODEL | tags::PROFILE_NAME => {
                        entry.raw_bytes(data, self.byte_order).map_or(0, |raw| {
                            // Trim at the first NUL as ascii_val does. Allow for
                            // a combined model name and its growth while formatting.
                            raw.iter().position(|&b| b == 0).unwrap_or(raw.len()) as u64 * 4
                        })
                    }
                    tags::PROFILE_GAIN_TABLE_MAP => entry
                        .raw_bytes(data, self.byte_order)
                        .map_or(0, |raw| (raw.len() as u64).min(64 * 1024 * 1024)),
                    tags::OPCODE_LIST_1 | tags::OPCODE_LIST_2 | tags::OPCODE_LIST_3 => entry
                        .raw_bytes(data, self.byte_order)
                        .map_or(0, crate::opcodes::allocation_bound),
                    _ => 0,
                };
                bytes = bytes.saturating_add(size);
            }
        }
        limits.after_reserving(bytes)
    }

    /// Convenience accessor for IFD0.
    #[inline]
    #[must_use]
    pub fn ifd0(&self) -> &Ifd {
        &self.ifds[0]
    }

    /// Find the first IFD carrying `tag`.
    #[must_use]
    pub fn find_entry(&self, tag: u16) -> Option<(&Ifd, &IfdEntry)> {
        for ifd in &self.ifds {
            if let Some(e) = ifd.entry(tag) {
                return Some((ifd, e));
            }
        }
        None
    }

    /// Convenience accessor for the EXIF IFD if present.
    #[must_use]
    pub fn exif_ifd(&self) -> Option<&Ifd> {
        self.ifds.iter().find(|i| i.kind == IfdKind::Exif)
    }

    /// Find the `MakerNote` entry (`0x927C`) offset and length in file coordinates.
    #[must_use]
    pub fn makernote_range(&self, data: &[u8]) -> Option<(usize, usize)> {
        let e = self
            .exif_ifd()
            .and_then(|ifd| ifd.entry(tags::MAKER_NOTE))
            .or_else(|| self.find_entry(tags::MAKER_NOTE).map(|(_, e)| e))?;
        let byte_len = usize::try_from(e.count).ok()?;
        if byte_len <= 4 {
            return None;
        }
        let off = if e.is_bigtiff {
            usize::try_from(read_u64(&e.value_offset, 0, self.byte_order)).ok()?
        } else {
            usize::try_from(read_u32(&e.value_offset, 0, self.byte_order)).ok()?
        };
        if off
            .checked_add(byte_len)
            .is_some_and(|end| end <= data.len())
        {
            Some((off, byte_len))
        } else {
            None
        }
    }
}

/// Parse a single classic 32-bit TIFF IFD at `offset` (e.g. a MakerNote IFD).
///
/// Value offsets inside the returned [`Ifd`] are resolved relative to `data`.
pub fn parse_classic_ifd_at(
    data: &[u8],
    offset: u64,
    bo: ByteOrder,
    limits: &DecodeLimits,
) -> Result<Ifd> {
    parse_single_ifd(data, offset, bo, false, IfdKind::MakerNote, limits)
}

#[allow(clippy::too_many_arguments)]
fn collect_child_ifds(
    data: &[u8],
    bo: ByteOrder,
    is_bigtiff: bool,
    parent_idx: usize,
    depth: usize,
    limits: &DecodeLimits,
    traversal: &mut IfdTraversal,
) -> Result<()> {
    if depth > limits.max_ifd_depth() {
        return Ok(());
    }

    let mut children = [(0, IfdKind::SubIfd); 34];
    {
        let parent = &traversal.ifds[parent_idx];
        if let Some(entry) = parent.entry(tags::SUB_IFDS)
            && let Some(bytes) = entry.raw_bytes(data, bo)
            && let Some(size) = tiff_type_size(entry.dtype)
        {
            for (child, value) in children
                .iter_mut()
                .zip(bytes.chunks_exact(size as usize))
                .take(32)
            {
                child.0 = read_uint_at(value, 0, entry.dtype, bo).unwrap_or(0);
            }
        }
        children[32] = (
            parent.u64_val(data, bo, tags::EXIF_IFD).unwrap_or(0),
            IfdKind::Exif,
        );
        children[33] = (
            parent.u64_val(data, bo, tags::GPS_IFD).unwrap_or(0),
            IfdKind::Gps,
        );
    }

    for (start_off, kind) in children {
        let mut cur = start_off;
        while cur != 0 {
            if traversal.visited.contains(&cur) || traversal.ifds.len() >= limits.max_ifd_count() {
                break;
            }
            let idx = match traversal.read(data, cur, bo, is_bigtiff, kind, limits) {
                Ok(idx) => idx,
                Err(error)
                    if matches!(
                        error.error(),
                        ParseError::LimitExceeded(LimitKind::Memory, _)
                            | ParseError::OutOfMemory(_)
                    ) =>
                {
                    return Err(error);
                }
                // Corrupt optional SubIFD/EXIF pointer should not break valid siblings.
                Err(_) => break,
            };
            let next = traversal.ifds[idx].next_ifd_offset;

            if kind == IfdKind::SubIfd {
                collect_child_ifds(data, bo, is_bigtiff, idx, depth + 1, limits, traversal)?;
            }
            cur = if kind == IfdKind::SubIfd { next } else { 0 };
        }
    }

    Ok(())
}

pub(crate) fn parse_single_ifd(
    data: &[u8],
    offset_u64: u64,
    bo: ByteOrder,
    is_bigtiff: bool,
    kind: IfdKind,
    limits: &DecodeLimits,
) -> Result<Ifd> {
    let offset = usize::try_from(offset_u64)
        .map_err(|_| at!(ParseError::Malformed("IFD offset overflows usize".into())))?;
    let count_size = if is_bigtiff { 8usize } else { 2usize };
    let entry_size = if is_bigtiff { 20usize } else { 12usize };
    let next_size = if is_bigtiff { 8usize } else { 4usize };

    if offset
        .checked_add(count_size)
        .is_none_or(|end| end > data.len())
    {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "IFD offset {offset_u64} out of bounds (file len {})",
            data.len()
        ))));
    }

    let count_u64 = if is_bigtiff {
        read_u64(data, offset, bo)
    } else {
        u64::from(read_u16(data, offset, bo))
    };
    let count = usize::try_from(count_u64)
        .map_err(|_| at!(ParseError::Malformed("IFD entry count overflow".into())))?;
    if count > limits.max_ifd_entries() {
        return Err(at!(ParseError::LimitExceeded(
            LimitKind::Structure,
            format!(
                "IFD entry count {count} exceeds limit {}",
                limits.max_ifd_entries()
            ),
        )));
    }

    let entries_start = offset + count_size;
    let entries_bytes = count
        .checked_mul(entry_size)
        .ok_or_else(|| at!(ParseError::Malformed("IFD byte size overflow".into())))?;
    let entries_end = entries_start
        .checked_add(entries_bytes)
        .ok_or_else(|| at!(ParseError::Malformed("IFD end offset overflow".into())))?;
    if entries_end > data.len() {
        return Err(at!(ParseError::UnexpectedEof(format!(
            "IFD entries [{entries_start}..{entries_end}] exceed file length {}",
            data.len()
        ))));
    }

    limits.check_working_memory((count as u64).saturating_mul(size_of::<IfdEntry>() as u64))?;
    let mut entries = vec_with_capacity(limits.alloc_pref(), true, count)?;
    for i in 0..count {
        let e = entries_start + i * entry_size;
        let tag = read_u16(data, e, bo);
        let dtype = read_u16(data, e + 2, bo);
        let (val_count, mut value_offset) = if is_bigtiff {
            let mut vo = [0u8; 8];
            vo.copy_from_slice(&data[e + 12..e + 20]);
            (read_u64(data, e + 4, bo), vo)
        } else {
            let mut vo = [0u8; 8];
            vo[..4].copy_from_slice(&data[e + 8..e + 12]);
            (u64::from(read_u32(data, e + 4, bo)), vo)
        };
        let _ = &mut value_offset;
        entries.push(IfdEntry {
            tag,
            dtype,
            count: val_count,
            value_offset,
            is_bigtiff,
        });
    }

    let next_ifd_offset = if entries_end
        .checked_add(next_size)
        .is_some_and(|end| end <= data.len())
    {
        if is_bigtiff {
            read_u64(data, entries_end, bo)
        } else {
            u64::from(read_u32(data, entries_end, bo))
        }
    } else {
        0
    };

    Ok(Ifd {
        offset: offset_u64,
        kind,
        entries,
        next_ifd_offset,
    })
}

/// Element byte size for standard TIFF 6.0 and BigTIFF field types.
#[inline]
#[must_use]
pub const fn tiff_type_size(dtype: u16) -> Option<u64> {
    match dtype {
        1 | 2 | 6 | 7 => Some(1),              // BYTE, ASCII, SBYTE, UNDEFINED
        3 | 8 => Some(2),                      // SHORT, SSHORT
        4 | 9 | 11 | 13 => Some(4),            // LONG, SLONG, FLOAT, IFD
        5 | 10 | 12 | 16 | 17 | 18 => Some(8), // RATIONAL, SRATIONAL, DOUBLE, LONG8, SLONG8, IFD8
        _ => None,
    }
}

#[inline]
fn read_uint_at(bytes: &[u8], off: usize, dtype: u16, bo: ByteOrder) -> Option<u64> {
    match dtype {
        1 | 7 => bytes.get(off).map(|&b| u64::from(b)),
        3 => bytes
            .get(off..off + 2)
            .map(|s| u64::from(read_u16(s, 0, bo))),
        4 | 13 => bytes
            .get(off..off + 4)
            .map(|s| u64::from(read_u32(s, 0, bo))),
        16 | 18 => bytes.get(off..off + 8).map(|s| read_u64(s, 0, bo)),
        _ => None,
    }
}

#[inline]
fn read_f64_at(bytes: &[u8], off: usize, dtype: u16, bo: ByteOrder) -> Option<f64> {
    match dtype {
        1 | 7 => bytes.get(off).map(|&b| f64::from(b)),
        6 => bytes.get(off).map(|&b| f64::from(b as i8)),
        3 => bytes
            .get(off..off + 2)
            .map(|s| f64::from(read_u16(s, 0, bo))),
        8 => bytes
            .get(off..off + 2)
            .map(|s| f64::from(read_u16(s, 0, bo) as i16)),
        4 | 13 => bytes
            .get(off..off + 4)
            .map(|s| f64::from(read_u32(s, 0, bo))),
        9 => bytes
            .get(off..off + 4)
            .map(|s| f64::from(read_u32(s, 0, bo) as i32)),
        5 => {
            let s = bytes.get(off..off + 8)?;
            let num = read_u32(s, 0, bo);
            let den = read_u32(s, 4, bo);
            Some(if den == 0 {
                0.0
            } else {
                f64::from(num) / f64::from(den)
            })
        }
        10 => {
            let s = bytes.get(off..off + 8)?;
            let num = read_u32(s, 0, bo) as i32;
            let den = read_u32(s, 4, bo) as i32;
            Some(if den == 0 {
                0.0
            } else {
                f64::from(num) / f64::from(den)
            })
        }
        11 => bytes
            .get(off..off + 4)
            .map(|s| f64::from(f32::from_bits(read_u32(s, 0, bo)))),
        12 => bytes
            .get(off..off + 8)
            .map(|s| f64::from_bits(read_u64(s, 0, bo))),
        16 | 18 => bytes.get(off..off + 8).map(|s| read_u64(s, 0, bo) as f64),
        17 => bytes
            .get(off..off + 8)
            .map(|s| (read_u64(s, 0, bo) as i64) as f64),
        _ => None,
    }
}

#[inline]
pub(crate) fn read_u16(data: &[u8], offset: usize, bo: ByteOrder) -> u16 {
    let arr = [data[offset], data[offset + 1]];
    match bo {
        ByteOrder::LittleEndian => u16::from_le_bytes(arr),
        ByteOrder::BigEndian => u16::from_be_bytes(arr),
    }
}

#[inline]
pub(crate) fn read_u32(data: &[u8], offset: usize, bo: ByteOrder) -> u32 {
    read_u32_arr(
        [
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ],
        bo,
    )
}

#[inline]
fn read_u32_arr(arr: [u8; 4], bo: ByteOrder) -> u32 {
    match bo {
        ByteOrder::LittleEndian => u32::from_le_bytes(arr),
        ByteOrder::BigEndian => u32::from_be_bytes(arr),
    }
}

#[inline]
pub(crate) fn read_u64(data: &[u8], offset: usize, bo: ByteOrder) -> u64 {
    read_u64_arr(
        [
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ],
        bo,
    )
}

#[inline]
fn read_u64_arr(arr: [u8; 8], bo: ByteOrder) -> u64 {
    match bo {
        ByteOrder::LittleEndian => u64::from_le_bytes(arr),
        ByteOrder::BigEndian => u64::from_be_bytes(arr),
    }
}
