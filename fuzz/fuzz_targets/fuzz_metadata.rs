#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = zenraw::exif::is_ampf(data);
    let _ = zenraw::exif::read_metadata(data);
    let _ = zenraw::exif::extract_dng_preview(data);
    if let Some(xmp) = zenraw::xmp::extract_xmp(data) {
        let _ = zenraw::xmp::get_xmp_property(&xmp, "HDRGainMap", "HDRGainMapHeadroom");
        let _ = zenraw::xmp::get_xmp_property(&xmp, "hdrgm", "GainMapMax");
    }
    let _ = zenraw::apple::extract_gain_map(data);
    let _ =
        zenraw_parse::apple::ProfileGainTableMap::parse(data, zenraw_parse::AllocPref::Fallible);
});
