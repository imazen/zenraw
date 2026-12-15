#![no_main]
use libfuzzer_sys::fuzz_target;
use zenraw_parse::{AllocPref, DecodeLimits};

fuzz_target!(|data: &[u8]| {
    let limits = DecodeLimits::default()
        .with_max_input_bytes(4 * 1024 * 1024)
        .with_max_pixels(1_000_000)
        .with_max_memory_bytes(16 * 1024 * 1024);
    let _ = zenraw_parse::tiff::TiffFile::parse(data, &limits);
    let _ = zenraw_parse::opcodes::parse_opcode_list(data, AllocPref::Fallible);
    let _ = zenraw_cameras::parse_dcp(data, &limits);
});
