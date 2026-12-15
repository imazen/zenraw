//! `no_std + alloc` XMP packet locator using SIMD `memchr::memmem`.

use alloc::format;
use alloc::string::String;
use core::ops::Range;

use crate::{DecodeLimits, Result};

/// Locate the byte range of the first XMP packet (`<?xpacket ...?>` or `<x:xmpmeta>...</x:xmpmeta>`).
#[must_use]
pub fn extract_xmp_range(data: &[u8]) -> Option<Range<usize>> {
    if let Some(start) = memchr::memmem::find(data, b"<?xpacket begin=")
        && let Some(end_rel) = memchr::memmem::find(&data[start..], b"<?xpacket end=")
        && let Some(close_rel) = memchr::memmem::find(&data[start + end_rel..], b"?>")
    {
        let end = start + end_rel + close_rel + 2;
        if core::str::from_utf8(&data[start..end]).is_ok() {
            return Some(start..end);
        }
    }

    if let Some(start) = memchr::memmem::find(data, b"<x:xmpmeta") {
        let close_tag = b"</x:xmpmeta>";
        if let Some(end_rel) = memchr::memmem::find(&data[start..], close_tag) {
            let end = start + end_rel + close_tag.len();
            if core::str::from_utf8(&data[start..end]).is_ok() {
                return Some(start..end);
            }
        }
    }
    None
}

/// Extract the first valid UTF-8 XMP packet from any file format.
#[must_use]
pub fn extract_xmp(data: &[u8]) -> Option<String> {
    let range = extract_xmp_range(data)?;
    core::str::from_utf8(&data[range]).ok().map(String::from)
}

pub(crate) fn copy_xmp(packet: Option<&[u8]>, limits: &DecodeLimits) -> Result<Option<String>> {
    let Some(text) = packet.and_then(|bytes| core::str::from_utf8(bytes).ok()) else {
        return Ok(None);
    };
    limits.check_working_memory(text.len() as u64)?;
    Ok(Some(String::from(text)))
}

pub(crate) fn extract_xmp_checked(data: &[u8], limits: &DecodeLimits) -> Result<Option<String>> {
    copy_xmp(extract_xmp_range(data).map(|range| &data[range]), limits)
}

/// Extract a simple XMP property value by namespace prefix and property name.
///
/// Supports both attribute form (`ns:Name="value"`) and element form
/// (`<ns:Name>value</ns:Name>`).
#[must_use]
pub fn get_xmp_property(xmp_xml: &str, ns_prefix: &str, name: &str) -> Option<String> {
    let attr_pattern = format!("{ns_prefix}:{name}=\"");
    if let Some(pos) = xmp_xml.find(&attr_pattern) {
        let value_start = pos + attr_pattern.len();
        if let Some(end) = xmp_xml[value_start..].find('"') {
            return Some(String::from(&xmp_xml[value_start..value_start + end]));
        }
    }

    let open_tag = format!("<{ns_prefix}:{name}>");
    let close_tag = format!("</{ns_prefix}:{name}>");
    if let Some(pos) = xmp_xml.find(&open_tag) {
        let value_start = pos + open_tag.len();
        if let Some(end) = xmp_xml[value_start..].find(&close_tag) {
            return Some(String::from(xmp_xml[value_start..value_start + end].trim()));
        }
    }

    None
}
