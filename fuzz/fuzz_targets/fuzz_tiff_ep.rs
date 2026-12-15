#![no_main]
use libfuzzer_sys::fuzz_target;
use zenraw_parse::DecodeLimits;

fuzz_target!(|data: &[u8]| {
    let limits = DecodeLimits::default()
        .with_max_input_bytes(4 * 1024 * 1024)
        .with_max_pixels(1_000_000)
        .with_max_memory_bytes(16 * 1024 * 1024);
    let _ = zenraw_parse::probe_tiff_ep(data, &limits);
    let _ = zenraw_parse::decode_tiff_ep(data, &limits, &how_far::NoPulse);
});
