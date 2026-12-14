//! Structural byte inventory of camera RAW/DNG containers for
//! [`zencodec::decode::DecodeJob::inventory`].
//!
//! Built on [`zenmeta::ifd::walk`] to map TIFF-based RAW containers (DNG, CR2,
//! NEF, ARW, PEF, RW2, ORF, TIFF-EP) and Fujifilm RAF containers, matching the
//! Native `zenraw-parse` decoder's actual reads.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

use zencodec::ImageFormat;
use zencodec::inventory::{
    Disposition, Inventory, InventoryError, MetadataKind, PartKind, PartTag,
};
use zenmeta::ifd::walk::{
    Count, Entry, ExtentRule, Fate, GPS_IFD, Ifd, Kind, PartCandidate as Cand, Placed, Rules,
    STRIP_OFFSETS, TILE_OFFSETS, Walk, emit_top, get, place, union_fate, walk,
};

const NEW_SUBFILE_TYPE: u16 = 254;
const ORIENTATION: u16 = 274;
const PANA_OFFSETS: u16 = 0x0118;
const XMP: u16 = 700;
const DNG_PRIVATE_DATA: u16 = 0xC634;
const SONY_OFFSET: u16 = 0x7200;
const SONY_LENGTH: u16 = 0x7201;
const RAF_RAW_SUB_IFD: u16 = 0xF000;
const RAF_OFFSETS: u16 = 0xF007;
const RAF_BYTE_COUNTS: u16 = 0xF008;

/// Failure mode for [`inventory`].
pub(crate) enum Failed {
    Parts(InventoryError),
    Stopped(enough::StopReason),
}

impl From<InventoryError> for Failed {
    fn from(e: InventoryError) -> Self {
        Self::Parts(e)
    }
}

/// Captures the first stop reason observed during nested walks so non-sticky
/// tokens never lose a transient cancellation or timeout reason.
struct InventoryStop<'a> {
    token: &'a dyn enough::Stop,
    reason: Cell<Option<enough::StopReason>>,
}

impl<'a> InventoryStop<'a> {
    fn new(token: &'a dyn enough::Stop) -> Self {
        Self {
            token,
            reason: Cell::new(None),
        }
    }

    fn should_stop(&self) -> bool {
        if self.reason.get().is_none() {
            self.reason.set(self.token.check().err());
        }
        self.reason.get().is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Main,
    RafCfa,
}

struct NativeRawRules<'s> {
    role: Role,
    raw_ifd: Option<u64>,
    orientation_ifd: Option<u64>,
    sony_arw: bool,
    stop: &'s InventoryStop<'s>,
}

impl NativeRawRules<'_> {
    fn ifd_as(&self, kind: Kind, followed: bool) -> Fate {
        if !followed {
            return Fate::because(Disposition::Skipped, "IFD not followed by native parser");
        }
        match kind {
            Kind::Page(_) | Kind::Sub | Kind::Exif => Fate::new(Disposition::Structure),
            Kind::Gps | Kind::Interop => {
                Fate::because(Disposition::Skipped, "not used for pixel development")
            }
            _ => Fate::new(Disposition::Structure),
        }
    }
}

impl Rules for NativeRawRules<'_> {
    fn magic(&self, magic: u16) -> bool {
        // Olympus ORF ("IIRO"/"IIRS") and Panasonic RW2 ("IIU\0").
        matches!(magic, 0x4F52 | 0x5352 | 0x0055)
    }

    fn header_extension(&self, w: &Walk<'_>) -> Option<(u64, Fate)> {
        if self.role == Role::Main
            && !w.layout.is_big_tiff
            && get(w.data, w.base + 8, 2) == Some(b"CR")
        {
            Some((
                8,
                Fate::because(
                    Disposition::Structure,
                    "Canon CR2 header extension (version and RAW IFD offset)",
                ),
            ))
        } else {
            None
        }
    }

    fn pointer(&self, kind: Kind, e: &Entry) -> Option<(Kind, &'static str)> {
        match (e.tag, kind) {
            (330, _) => Some((Kind::Sub, "SubIFD")),
            (RAF_RAW_SUB_IFD, _) => Some((Kind::Sub, "FujiIFD")),
            (34665, _) => Some((Kind::Exif, "EXIF IFD")),
            (GPS_IFD, Kind::Page(_) | Kind::Sub) => Some((Kind::Gps, "GPS IFD")),
            (40965, Kind::Exif) => Some((Kind::Interop, "Interop IFD")),
            (DNG_PRIVATE_DATA, Kind::Page(_) | Kind::Sub)
                if self.sony_arw
                    && ((e.count == 1 && matches!(e.field_type, 4 | 13))
                        || (e.count == 4 && matches!(e.field_type, 1 | 7))) =>
            {
                Some((Kind::Sub, "SR2Private IFD"))
            }
            _ => None,
        }
    }

    fn pointer_offsets(&self, w: &Walk<'_>, e: &Entry, max: usize) -> Vec<u64> {
        if e.tag == DNG_PRIVATE_DATA && e.count == 4 && matches!(e.field_type, 1 | 7) {
            return w
                .entry_bytes(e)
                .and_then(|b| w.layout.u32(b, 0))
                .map(|v| alloc::vec![u64::from(v)])
                .unwrap_or_default();
        }
        w.entry_uints(e, max)
    }

    fn follows(&self, _w: &Walk<'_>, parent: &Ifd, _kind: Kind, e: &Entry) -> bool {
        if parent.depth >= 8 {
            return false;
        }
        if e.tag == DNG_PRIVATE_DATA {
            return self.sony_arw;
        }
        matches!(e.tag, 330 | 34665 | RAF_RAW_SUB_IFD)
    }

    fn follows_next(&self, _w: &Walk<'_>, _ifd: &Ifd, kind: Kind) -> bool {
        matches!(kind, Kind::Page(n) if n < 64)
    }

    fn cancelled(&self) -> bool {
        self.stop.should_stop()
    }

    fn ifd(&self, _w: &Walk<'_>, ifd: &Ifd) -> Fate {
        union_fate(ifd, |kind, followed| self.ifd_as(kind, followed))
    }

    fn entry(&self, _w: &Walk<'_>, ifd: &Ifd, index: usize) -> Fate {
        let Some(e) = ifd.entries.get(index) else {
            return Fate::new(Disposition::Skipped);
        };
        if !ifd.followed {
            return Fate::because(Disposition::Skipped, "entry in unfollowed IFD");
        }
        if e.tag == ORIENTATION && self.orientation_ifd == Some(ifd.offset) {
            return Fate::because(
                Disposition::Metadata(MetadataKind::Orientation),
                "EXIF orientation read into RawInfo / ImageInfo",
            );
        }
        if e.tag == XMP {
            return Fate::because(
                Disposition::Metadata(MetadataKind::Xmp),
                "XMP metadata packet",
            );
        }
        Fate::new(Disposition::Structure)
    }

    fn image_data(&self, _w: &Walk<'_>, ifd: &Ifd) -> Fate {
        if self.raw_ifd == Some(ifd.offset) {
            Fate::because(
                Disposition::ImageData,
                "raw sensor sample data decoded by zenraw",
            )
        } else {
            Fate::because(
                Disposition::Skipped,
                "preview or thumbnail image, not decoded by pixel pipeline",
            )
        }
    }

    fn jpeg_stream(&self, _w: &Walk<'_>, _ifd: &Ifd) -> Fate {
        Fate::because(Disposition::Skipped, "embedded JPEG preview, not decoded")
    }

    fn extents(&self, w: &Walk<'_>, ifd: &Ifd) -> Vec<ExtentRule> {
        if !ifd.holds_image() {
            return Vec::new();
        }
        let mut rules = Vec::new();
        if w.magic == 0x55 && ifd.page() == Some(0) && w.find_entry(ifd, PANA_OFFSETS).is_some() {
            rules.push(ExtentRule {
                offsets: PANA_OFFSETS,
                counts: Count::ToEnd,
                what: "Panasonic RW2 raw data",
                kind: PartKind::Extent,
                fate: self.image_data(w, ifd),
            });
        }
        if self.sony_arw
            && w.find_entry(ifd, SONY_OFFSET).is_some()
            && w.find_entry(ifd, SONY_LENGTH).is_some()
        {
            rules.push(ExtentRule {
                offsets: SONY_OFFSET,
                counts: Count::Tag(SONY_LENGTH),
                what: "encrypted SR2SubIFD",
                kind: PartKind::Extent,
                fate: Fate::because(
                    Disposition::Structure,
                    "decrypted by ARW parser for white balance, levels, and matrix",
                ),
            });
        }
        if self.role == Role::RafCfa && w.find_entry(ifd, RAF_OFFSETS).is_some() {
            rules.push(ExtentRule {
                offsets: RAF_OFFSETS,
                counts: Count::Tag(RAF_BYTE_COUNTS),
                what: "Fujifilm RAF raw data",
                kind: PartKind::Extent,
                fate: self.image_data(w, ifd),
            });
        }
        if w.find_entry(ifd, STRIP_OFFSETS).is_some() {
            rules.push(ExtentRule {
                offsets: STRIP_OFFSETS,
                counts: Count::Tag(279),
                what: "strip image data",
                kind: PartKind::Extent,
                fate: self.image_data(w, ifd),
            });
        }
        if w.find_entry(ifd, TILE_OFFSETS).is_some() {
            rules.push(ExtentRule {
                offsets: TILE_OFFSETS,
                counts: Count::Tag(325),
                what: "tile image data",
                kind: PartKind::Extent,
                fate: self.image_data(w, ifd),
            });
        }
        rules
    }
}

fn pick_raw_ifd(w: &Walk<'_>) -> Option<u64> {
    let mut best: Option<(u64, u64, u32)> = None;
    for ifd in &w.ifds {
        if !ifd.followed {
            continue;
        }
        let has_data = w.find_entry(ifd, STRIP_OFFSETS).is_some()
            || w.find_entry(ifd, TILE_OFFSETS).is_some()
            || w.find_entry(ifd, PANA_OFFSETS).is_some()
            || w.find_entry(ifd, RAF_OFFSETS).is_some();
        if !has_data {
            continue;
        }
        let subfile = w
            .find_entry(ifd, NEW_SUBFILE_TYPE)
            .and_then(|e| w.entry_uints(e, 1).first().copied());
        let width = w
            .find_entry(ifd, 256)
            .or_else(|| w.find_entry(ifd, 0x0002))
            .or_else(|| w.find_entry(ifd, 0xF001))
            .and_then(|e| w.entry_uints(e, 1).first().copied())
            .unwrap_or(0);
        let height = w
            .find_entry(ifd, 257)
            .or_else(|| w.find_entry(ifd, 0x0003))
            .or_else(|| w.find_entry(ifd, 0xF002))
            .and_then(|e| w.entry_uints(e, 1).first().copied())
            .unwrap_or(0);
        let area = width.saturating_mul(height);
        let prio = if subfile == Some(0) { 2 } else { 1 };
        if best.is_none_or(|(_, ba, bp)| (prio, area) > (bp, ba)) {
            best = Some((ifd.offset, area, prio));
        }
    }
    best.map(|(off, _, _)| off)
}

fn xmp_cand(data: &[u8]) -> Option<Cand> {
    let r = zenraw_parse::xmp::extract_xmp_range(data)?;
    Some(Cand::new(
        r.start as u64..r.end as u64,
        PartKind::Extent,
        PartTag::None,
        Disposition::Metadata(MetadataKind::Xmp),
        String::from("first XMP packet located by zenraw_parse::xmp::extract_xmp"),
    ))
}

fn not_decoded(c: &mut Cand, why: &str) {
    if c.disposition.is_consumed() {
        c.disposition = Disposition::Skipped;
        zenmeta::ifd::walk::push_note(&mut c.detail, why);
    }
    for ch in &mut c.children {
        not_decoded(ch, why);
    }
}

struct TiffPlacement {
    parts: Vec<Cand>,
    logical_end: u64,
    ifd0_ok: bool,
    fatal: Option<String>,
    budget_hit: bool,
}

fn place_tiff(
    data: &[u8],
    base: u64,
    limit: u64,
    role: Role,
    stop: &InventoryStop<'_>,
    first: Vec<Cand>,
) -> TiffPlacement {
    let mut rules = NativeRawRules {
        role,
        raw_ifd: None,
        orientation_ifd: None,
        sony_arw: false,
        stop,
    };
    let mut w = walk(data, base, limit, &rules);
    let make = w
        .ifds
        .first()
        .and_then(|i| w.find_entry(i, 0x010F))
        .and_then(|e| w.entry_bytes(e))
        .and_then(|b| core::str::from_utf8(b).ok())
        .map(|s| s.trim_end_matches('\0').trim());
    rules.sony_arw = role == Role::Main
        && make.is_some_and(|m| m.eq_ignore_ascii_case("SONY"))
        && w.ifds
            .first()
            .and_then(|i| w.find_entry(i, 0xC612))
            .is_none();
    if rules.sony_arw {
        w = walk(data, base, limit, &rules);
    }
    if matches!(role, Role::Main | Role::RafCfa) {
        rules.raw_ifd = pick_raw_ifd(&w);
    }
    if role == Role::Main {
        rules.orientation_ifd = w
            .ifds
            .iter()
            .find(|i| i.followed && w.find_entry(i, ORIENTATION).is_some())
            .map(|i| i.offset);
    }
    let p = place(&mut w, &rules, first);
    TiffPlacement {
        parts: p.parts,
        logical_end: p.logical_end,
        ifd0_ok: p.ifd0_ok,
        fatal: w.fatal.clone(),
        budget_hit: p.budget_hit,
    }
}

fn be32(d: &[u8], at: u64) -> Option<u64> {
    let b: [u8; 4] = get(d, at, 4)?.try_into().ok()?;
    Some(u64::from(u32::from_be_bytes(b)))
}

fn raf_parts(
    data: &[u8],
    stop: &InventoryStop<'_>,
) -> (Vec<Cand>, u64, (Disposition, Option<String>)) {
    let len = data.len() as u64;
    let mut placed = Placed::default();
    if len < 108 {
        return (
            Vec::new(),
            len,
            (
                Disposition::Malformed,
                Some(String::from("RAF header shorter than 108 bytes")),
            ),
        );
    }
    placed.insert(Cand::new(
        0..108,
        PartKind::Header,
        PartTag::None,
        Disposition::Structure,
        String::from("Fujifilm RAF file header"),
    ));
    let jpg_off = be32(data, 84).unwrap_or(0);
    let jpg_len = be32(data, 88).unwrap_or(0);
    let hdr_off = be32(data, 92).unwrap_or(0);
    let hdr_len = be32(data, 96).unwrap_or(0);
    let cfa_off = be32(data, 100).unwrap_or(0);
    let cfa_len = be32(data, 104).unwrap_or(0);

    let add_span =
        |placed: &mut Placed, off: u64, sz: u64, kind: PartKind, disp: Disposition, desc: &str| {
            if off > 0 && sz > 0 && off < len {
                let end = off.saturating_add(sz).min(len);
                placed.insert(Cand::new(
                    off..end,
                    kind,
                    PartTag::None,
                    disp,
                    String::from(desc),
                ));
            }
        };
    add_span(
        &mut placed,
        jpg_off,
        jpg_len,
        PartKind::Extent,
        Disposition::Skipped,
        "RAF embedded JPEG preview (APP1 EXIF read for orientation/make/model)",
    );
    add_span(
        &mut placed,
        hdr_off,
        hdr_len,
        PartKind::Extent,
        Disposition::Structure,
        "RAF CFA header directory",
    );
    if cfa_off > 0 && cfa_len > 0 && cfa_off < len {
        let cfa_end = cfa_off.saturating_add(cfa_len).min(len);
        if matches!(get(data, cfa_off, 2), Some(b"II" | b"MM")) {
            let t = place_tiff(data, cfa_off, cfa_end, Role::RafCfa, stop, Vec::new());
            for part in t.parts {
                placed.insert(part);
            }
        } else {
            add_span(
                &mut placed,
                cfa_off,
                cfa_len,
                PartKind::Extent,
                Disposition::ImageData,
                "RAF raw CFA sensor payload",
            );
        }
    }
    if let Some(x) = xmp_cand(data) {
        placed.insert(x);
    }
    (placed.into_sorted(), len, (Disposition::Unreferenced, None))
}

/// Inventory `data` according to native `zenraw` decoding rules.
pub(crate) fn inventory(
    data: &[u8],
    format: ImageFormat,
    stop: &dyn enough::Stop,
) -> Result<Inventory, Failed> {
    let captured_stop = InventoryStop::new(stop);
    let stop = &captured_stop;
    let len = data.len() as u64;
    let mut inv = Inventory::new(format, len);

    let (mut parts, logical_end, gap) = if data.starts_with(b"FUJIFILMCCD-RAW ") {
        raf_parts(data, stop)
    } else if matches!(data.get(..2), Some(b"II" | b"MM")) {
        let first: Vec<Cand> = xmp_cand(data).into_iter().collect();
        let t = place_tiff(data, 0, len, Role::Main, stop, first);
        let gap = if t.ifd0_ok && t.budget_hit {
            (
                Disposition::Unknown,
                Some(String::from(zenmeta::ifd::walk::BUDGET_GAP)),
            )
        } else if t.ifd0_ok {
            (Disposition::Unreferenced, None)
        } else {
            (Disposition::Malformed, t.fatal)
        };
        (t.parts, t.logical_end, gap)
    } else {
        (
            Vec::new(),
            len,
            (
                Disposition::Malformed,
                Some(String::from("not a TIFF-based RAW/DNG or RAF container")),
            ),
        )
    };

    stop.should_stop();
    if let Some(reason) = stop.reason.get() {
        return Err(Failed::Stopped(reason));
    }

    // Native O(header) container check: if zenraw-parse rejects the header, nothing is consumed.
    if let Err(err) = zenraw_parse::probe(data, &zenraw_parse::DecodeLimits::default(), None) {
        let why = format!("native zenraw parser rejects this container: {err}");
        for c in &mut parts {
            not_decoded(c, &why);
        }
    }

    emit_top(&mut inv, data, parts, logical_end, gap)?;
    inv.fill_gaps(None, Disposition::Trailing)?;
    Ok(inv)
}
