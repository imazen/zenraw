#![no_main]
use libfuzzer_sys::fuzz_target;
use zenraw::{DecodeLimits, RawDecodeConfig};

fuzz_target!(|data: &[u8]| {
    let limits = DecodeLimits::default()
        .with_max_input_bytes(4 * 1024 * 1024)
        .with_max_pixels(1_000_000)
        .with_max_memory_bytes(16 * 1024 * 1024);
    let _ = zenraw::classify(data);
    let _ = zenraw::probe_with_limits(data, &limits, None);
    let _ = zenraw::parse_raw(data, &limits, None);
    let config = RawDecodeConfig::new().with_limits(limits);
    let _ = zenraw::decode(data, &config, None);
});
