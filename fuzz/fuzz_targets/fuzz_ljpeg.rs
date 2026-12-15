#![no_main]
use libfuzzer_sys::fuzz_target;
use zenraw_parse::AllocPref;

fuzz_target!(|data: &[u8]| {
    let _ = zenraw_parse::ljpeg::parse_ljpeg_header(data);
    let _ = zenraw_parse::ljpeg::decode_ljpeg(
        data,
        None,
        1_000_000,
        AllocPref::Fallible,
        &how_far::NoPulse,
    );
});
