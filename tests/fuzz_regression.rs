//! Regression test replaying all committed crash/OOB seeds under `fuzz/regression/`.
//!
//! Ensures no parser, decoder, metadata extractor, or inventory walker panics on
//! historical or newly discovered malformed inputs.

use std::path::PathBuf;
use zenraw::{DecodeLimits, RawDecodeConfig, classify, decode, parse_raw, probe};

#[test]
fn replay_fuzz_regression_corpus_without_panics() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/regression/fuzz_decode");
    assert!(
        dir.is_dir(),
        "fuzz regression directory missing: {}",
        dir.display()
    );

    let mut count = 0usize;
    let limits = DecodeLimits::default()
        .with_max_pixels(4_000_000)
        .with_max_memory_bytes(32 * 1024 * 1024);
    let cfg = RawDecodeConfig::new().with_limits(limits.clone());

    for entry in std::fs::read_dir(&dir).expect("read fuzz/regression/fuzz_decode") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let data = std::fs::read(&path).expect("read regression seed");
        let _ = classify(&data);
        let _ = probe(&data, None);
        let _ = parse_raw(&data, &limits, None);
        let _ = decode(&data, &cfg, None);

        #[cfg(feature = "exif")]
        {
            let _ = zenraw::exif::is_ampf(&data);
            let _ = zenraw::exif::read_metadata(&data);
            let _ = zenraw::exif::extract_dng_preview(&data);
        }
        #[cfg(feature = "xmp")]
        {
            let _ = zenraw::xmp::extract_xmp(&data);
        }
        #[cfg(feature = "apple")]
        {
            let _ = zenraw::apple::extract_gain_map(&data);
        }
        #[cfg(feature = "inventory")]
        {
            use zencodec::decode::{DecodeJob, DecoderConfig};
            let inv = zenraw::RawDecoderConfig::new()
                .job()
                .inventory(&data)
                .expect("inventory must not fail on small malformed inputs");
            inv.validate().expect("inventory must validate");
        }
        count += 1;
    }

    assert!(
        count >= 1,
        "expected at least 1 regression seed in {}",
        dir.display()
    );
}
