//! Comprehensive Phase 1 vertical-slice tests for greenfield `zenraw`.
//!
//! 100% deterministic, zero external file dependencies — runs on every host & CI.

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use support::dng_builder::{self, Entry, build_tiff};
use zenpixels::PixelFormat;
use zenraw::{
    DecodeLimits, DemosaicMethod, FileFormat, HighlightMode, OutputMode, OutputPrimaries, RawData,
    RawDecodeConfig, RawError, SensorLayout, ToneCurveMode, classify, decode, parse_raw, probe,
};

fn rationals(tag: u16, pairs: &[(u32, u32)]) -> Entry {
    let mut value = Vec::with_capacity(pairs.len() * 8);
    for &(n, d) in pairs {
        value.extend_from_slice(&n.to_le_bytes());
        value.extend_from_slice(&d.to_le_bytes());
    }
    Entry {
        tag,
        kind: 5, // RATIONAL
        count: pairs.len() as u32,
        value,
    }
}

fn srationals(tag: u16, pairs: &[(i32, i32)]) -> Entry {
    let mut value = Vec::with_capacity(pairs.len() * 8);
    for &(n, d) in pairs {
        value.extend_from_slice(&n.to_le_bytes());
        value.extend_from_slice(&d.to_le_bytes());
    }
    Entry {
        tag,
        kind: 10, // SRATIONAL
        count: pairs.len() as u32,
        value,
    }
}

fn shorts(tag: u16, vals: &[u16]) -> Entry {
    let mut value = Vec::with_capacity(vals.len() * 2);
    for &v in vals {
        value.extend_from_slice(&v.to_le_bytes());
    }
    Entry {
        tag,
        kind: 3, // SHORT
        count: vals.len() as u32,
        value,
    }
}

fn longs(tag: u16, vals: &[u32]) -> Entry {
    let mut value = Vec::with_capacity(vals.len() * 4);
    for &v in vals {
        value.extend_from_slice(&v.to_le_bytes());
    }
    Entry {
        tag,
        kind: 4, // LONG
        count: vals.len() as u32,
        value,
    }
}

fn undef_bytes(tag: u16, data: &[u8]) -> Entry {
    Entry {
        tag,
        kind: 7, // UNDEFINED
        count: data.len() as u32,
        value: data.to_vec(),
    }
}

/// Build a calibrated synthetic 16-bit Bayer RGGB DNG with known camera color matrix.
fn build_synthetic_bayer_dng(
    w: u32,
    h: u32,
    bps: u16,
    compression: u16,
    predictor: u16,
    strip: &[u8],
    extra: Vec<Entry>,
) -> Vec<u8> {
    let mut entries = vec![
        dng_builder::long(0x00FE, 0),             // NewSubfileType = full-res
        dng_builder::long(0x0100, w),             // ImageWidth
        dng_builder::long(0x0101, h),             // ImageLength
        dng_builder::short(0x0102, bps),          // BitsPerSample
        dng_builder::short(0x0103, compression),  // Compression
        dng_builder::short(0x0106, 32803),        // Photometric = CFA
        dng_builder::ascii(0x010F, "ImazenTest"), // Make
        dng_builder::ascii(0x0110, "ZenCam 1"),   // Model
        dng_builder::long(0x0111, 0),             // StripOffsets (patched by build_tiff)
        dng_builder::short(0x0112, 1),            // Orientation = Normal
        dng_builder::short(0x0115, 1),            // SamplesPerPixel
        dng_builder::long(0x0116, h),             // RowsPerStrip
        dng_builder::long(0x0117, strip.len() as u32), // StripByteCounts
        dng_builder::short(0x011C, 1),            // PlanarConfiguration = Chunky
        dng_builder::short(0x013D, predictor),    // Predictor
        shorts(0x828D, &[2, 2]),                  // CFARepeatPatternDim
        dng_builder::bytes(0x828E, &[0, 1, 1, 2]), // CFAPattern = RGGB
        dng_builder::bytes(0xC612, &[1, 6, 0, 0]), // DNGVersion 1.6.0.0
        dng_builder::bytes(0xC613, &[1, 4, 0, 0]), // DNGBackwardVersion
        dng_builder::ascii(0xC614, "ImazenTest ZenCam 1"),
        shorts(0xC619, &[2, 2]), // BlackLevelRepeatDim
        rationals(0xC61A, &[(100, 1), (100, 1), (100, 1), (100, 1)]), // BlackLevel
        dng_builder::long(0xC61D, if bps >= 32 { 1 } else { (1u32 << bps) - 1 }), // WhiteLevel
        dng_builder::short(0xC65A, 21), // CalibrationIlluminant1 = D65
        // Identity-like XYZ->Cam matrix (sRGB D50 -> XYZ D50 inverted ≈ XYZ->sRGB)
        srationals(
            0xC621,
            &[
                (6972, 10000),
                (-2408, 10000),
                (-600, 10000),
                (-4330, 10000),
                (12101, 10000),
                (2515, 10000),
                (-388, 10000),
                (1277, 10000),
                (5847, 10000),
            ],
        ),
        rationals(0xC628, &[(4200, 10000), (10000, 10000), (5650, 10000)]), // AsShotNeutral
    ];
    entries.extend(extra);
    build_tiff(entries, strip, 0x0111)
}

#[test]
fn synthetic_uncompressed_16bit_bayer_dng_end_to_end() {
    let w = 32u32;
    let h = 24u32;
    let mut strip = Vec::with_capacity((w * h * 2) as usize);
    // Mid-gray in camera neutral space: neutral = [0.42, 1.0, 0.565], scaled by 0.4 + black 100
    let white = 65535.0f64;
    let black = 100.0f64;
    let range = white - black;
    let neutral = [0.42, 1.0, 0.565];
    for r in 0..h {
        for c in 0..w {
            let ch = match (r & 1, c & 1) {
                (0, 0) => 0,
                (1, 1) => 2,
                _ => 1,
            };
            let adu = (black + neutral[ch] * 0.4 * range).round() as u16;
            strip.extend_from_slice(&adu.to_le_bytes());
        }
    }

    let dng = build_synthetic_bayer_dng(w, h, 16, 1, 1, &strip, vec![]);
    assert_eq!(classify(&dng), FileFormat::Dng);

    // O(header) probe
    let info = probe(&dng, None).expect("probe should succeed");
    assert_eq!(info.width(), w);
    assert_eq!(info.height(), h);
    assert_eq!(info.cfa_pattern(), "RGGB");
    assert_eq!(info.sensor_layout(), SensorLayout::Bayer);
    assert_eq!(info.make(), "ImazenTest");
    assert_eq!(info.model(), "ZenCam 1");
    assert!(info.is_dng());

    // Develop mode (default RCD + AgX -> RGB16_SRGB)
    let out = decode(&dng, &RawDecodeConfig::new(), None).expect("develop decode");
    assert_eq!(out.info().width(), w);
    assert_eq!(out.info().height(), h);
    assert_eq!(out.pixels().format(), &PixelFormat::RGB16_SRGB);

    // Check center pixel is neutral gray (R ≈ G ≈ B)
    let u16s = out
        .pixels()
        .as_contiguous_samples::<u16>()
        .expect("contiguous u16");
    let center = ((h / 2) * w + (w / 2)) as usize * 3;
    let (r, g, b) = (u16s[center], u16s[center + 1], u16s[center + 2]);
    assert!(r > 5000 && r < 60000, "unexpected brightness: r={r}");
    assert!(
        (r as i32 - g as i32).abs() < 400,
        "not neutral: R={r} G={g} B={b}"
    );
    assert!(
        (b as i32 - g as i32).abs() < 400,
        "not neutral: R={r} G={g} B={b}"
    );

    // Linear mode (RGBF32_LINEAR)
    let lin = decode(
        &dng,
        &RawDecodeConfig::new()
            .with_output(OutputMode::Linear)
            .with_target(OutputPrimaries::DisplayP3)
            .with_demosaic(DemosaicMethod::Bilinear),
        None,
    )
    .expect("linear P3 decode");
    assert_eq!(
        lin.pixels().format(),
        &PixelFormat::RGBF32_LINEAR
            .with_primaries(zenpixels::Primaries::DisplayP3)
            .unwrap()
    );
    assert!(
        lin.pixels().attached_claims().depth.is_none(),
        "float modes carry no ExactDepth"
    );

    // DevelopU8 mode
    let u8_out = decode(
        &dng,
        &RawDecodeConfig::new()
            .with_output(OutputMode::DevelopU8)
            .with_tone_curve(ToneCurveMode::FilmicSpline)
            .with_highlight_mode(HighlightMode::Reconstruct),
        None,
    )
    .expect("u8 decode");
    assert_eq!(u8_out.pixels().format(), &PixelFormat::RGB8_SRGB);
}

#[test]
fn unfinished_dng_sensor_paths_return_unsupported() {
    for (compression, sample_format, expected) in [
        (8, 1, "DNG Deflate"),
        (1, 3, "floating-point DNG sensor samples"),
        (34892, 1, "DNG lossy JPEG tiles"),
        (52546, 1, "DNG JPEG XL tiles"),
    ] {
        let dng = build_synthetic_bayer_dng(
            16,
            16,
            16,
            compression,
            1,
            &[0; 512],
            vec![dng_builder::short(339, sample_format)],
        );
        let error = parse_raw(&dng, &DecodeLimits::default(), None).expect_err(expected);
        assert!(
            matches!(error.error(), RawError::UnsupportedFeature(message) if message == expected)
        );
    }
}

#[test]
fn synthetic_10bit_sensor_measures_developed_exact_depth_and_opcode_gainmap() {
    let w = 20u32;
    let h = 20u32;
    // Pack 10-bit samples MSB-first (20*20*10 = 4000 bits = 500 bytes)
    let mut bit_buf: u64 = 0;
    let mut bit_cnt: u32 = 0;
    let mut strip = Vec::new();
    for r in 0..h {
        for c in 0..w {
            let val = (200 + ((r * 13 + c * 17) % 600)) as u64;
            bit_buf = (bit_buf << 10) | (val & 0x3FF);
            bit_cnt += 10;
            while bit_cnt >= 8 {
                bit_cnt -= 8;
                strip.push(((bit_buf >> bit_cnt) & 0xFF) as u8);
            }
        }
    }
    if bit_cnt > 0 {
        strip.push(((bit_buf << (8 - bit_cnt)) & 0xFF) as u8);
    }

    // Build a 2x2 GainMap opcode in OpcodeList2 (big-endian) with uniform gain 1.5
    let mut op = Vec::new();
    op.extend_from_slice(&1u32.to_be_bytes()); // 1 opcode
    op.extend_from_slice(&9u32.to_be_bytes()); // id = 9 (GainMap)
    op.extend_from_slice(&[1, 3, 0, 0]); // version
    op.extend_from_slice(&1u32.to_be_bytes()); // flags = optional
    let mut params = Vec::new();
    for v in [0u32, 0, h, w, 0, 1, 1, 1, 2, 2] {
        params.extend_from_slice(&v.to_be_bytes());
    }
    for v in [1.0f64, 1.0, 0.0, 0.0] {
        params.extend_from_slice(&v.to_be_bytes());
    }
    params.extend_from_slice(&1u32.to_be_bytes()); // map_planes = 1
    for _ in 0..4 {
        params.extend_from_slice(&1.5f32.to_be_bytes());
    }
    op.extend_from_slice(&(params.len() as u32).to_be_bytes());
    op.extend_from_slice(&params);

    let dng = build_synthetic_bayer_dng(
        w,
        h,
        10,
        1,
        1,
        &strip,
        vec![
            undef_bytes(0xC741, &op), // OpcodeList2
            longs(0xC68D, &[0, 0, h, w]),
        ],
    );

    // Without vs with opcodes: GainMap=1.5 should brighten linear CameraRaw by 1.5x!
    let no_op = decode(
        &dng,
        &RawDecodeConfig::new()
            .with_output(OutputMode::CameraRaw)
            .with_opcodes(false),
        None,
    )
    .unwrap();
    let with_op = decode(
        &dng,
        &RawDecodeConfig::new()
            .with_output(OutputMode::CameraRaw)
            .with_opcodes(true),
        None,
    )
    .unwrap();
    let f0 = no_op.pixels().as_contiguous_samples::<f32>().unwrap();
    let f1 = with_op.pixels().as_contiguous_samples::<f32>().unwrap();
    let m0: f32 = f0.iter().sum::<f32>() / f0.len() as f32;
    let m1: f32 = f1.iter().sum::<f32>() / f1.len() as f32;
    assert!(
        ((m1 / m0) - 1.5).abs() < 0.05,
        "GainMap 1.5x should boost mean by ~1.5x (got m0={m0}, m1={m1}, ratio={})",
        m1 / m0
    );

    // Developed 10-bit sensor must measure ExactDepth > 10 (not falsely report 10-bit!)
    let dev = decode(&dng, &RawDecodeConfig::new(), None).unwrap();
    let claims = dev.pixels().attached_claims();
    let depth = claims
        .depth
        .expect("u16 Develop output must measure ExactDepth");
    assert!(
        depth.color_bits() > 10,
        "10-bit sensor developed onto u16 grid must report >10-bit measured depth, got {}",
        depth.color_bits()
    );
}

#[test]
fn cancellation_single_poll_never_swallowed_and_limits_enforced() {
    let w = 32u32;
    let h = 32u32;
    let strip = vec![0x20u8; (w * h * 2) as usize];
    let dng = build_synthetic_bayer_dng(w, h, 16, 1, 1, &strip, vec![]);

    // Single-poll non-sticky stop (fails once, then returns Ok)
    struct FireOnce(AtomicBool);
    impl how_far::Stop for FireOnce {
        fn check(&self) -> Result<(), how_far::StopReason> {
            if self.0.swap(false, Ordering::SeqCst) {
                Err(how_far::StopReason::TimedOut)
            } else {
                Ok(())
            }
        }
    }

    let stop = how_far::StopOnly::new(FireOnce(AtomicBool::new(true)));
    let err = decode(&dng, &RawDecodeConfig::new(), Some(&stop)).unwrap_err();
    assert!(
        matches!(
            err.error(),
            RawError::Stopped(how_far::StopReason::TimedOut)
        ),
        "expected TimedOut, got {err:?}"
    );

    // Pixel limit rejection before allocating
    let err = decode(&dng, &RawDecodeConfig::new().with_max_pixels(100), None).unwrap_err();
    assert!(
        matches!(err.error(), RawError::LimitExceeded(..)),
        "expected LimitExceeded, got {err:?}"
    );

    // Truncated / malformed rejection without panic
    assert!(decode(&dng[..12], &RawDecodeConfig::new(), None).is_err());
    assert!(decode(b"not a raw file", &RawDecodeConfig::new(), None).is_err());
}

#[test]
fn dcp_runtime_parser_roundtrip() {
    // Minimal synthetic Adobe .dcp (magic 0x4352 = "CR" LE)
    let mut dng = build_synthetic_bayer_dng(2, 2, 16, 1, 1, &[0u8; 8], vec![]);
    dng[2] = 0x52; // 'R'
    dng[3] = 0x43; // 'C' (0x4352 LE)
    let dcp = zenraw::parse_dcp(&dng, &DecodeLimits::default()).expect("parse DCP");
    assert_eq!(dcp.unique_camera_model, "ImazenTest ZenCam 1");
    assert!(dcp.color_profile.color_matrix_1.is_some());
}

#[cfg(feature = "zencodec")]
#[test]
fn zencodec_adapter_orientation_and_incremental_honesty() {
    use std::borrow::Cow;
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
    use zencodec::{Orientation, OrientationHint};

    let w = 24u32;
    let h = 16u32;
    let strip = vec![0x30u8; (w * h * 2) as usize];
    // Set EXIF Orientation = 6 (Rotate 90 CW -> swaps 24x16 to 16x24 when baked!)
    let mut dng = build_synthetic_bayer_dng(w, h, 16, 1, 1, &strip, vec![]);
    // Patch Orientation tag 0x0112 inline value from 1 -> 6
    let orient_pos = dng
        .windows(6)
        .position(|win| win == [0x12, 0x01, 0x03, 0x00, 0x01, 0x00])
        .expect("find orientation entry");
    dng[orient_pos + 8] = 6;

    // Preserve (default): reports stored dims 24x16 + Rotate90 tag
    let job_preserve = zenraw::RawDecoderConfig::new().job();
    let info_p = job_preserve.probe(&dng).unwrap();
    assert_eq!((info_p.width, info_p.height), (24, 16));
    assert_eq!(info_p.orientation, Orientation::Rotate90);
    let out_p = job_preserve
        .decoder(Cow::Borrowed(&dng), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!((out_p.width(), out_p.height()), (24, 16));

    // Correct: bakes 90 CW -> reports 16x24 + Identity
    let job_correct = zenraw::RawDecoderConfig::new()
        .job()
        .with_orientation(OrientationHint::Correct);
    let info_c = job_correct.probe(&dng).unwrap();
    assert_eq!((info_c.width, info_c.height), (16, 24));
    assert_eq!(info_c.orientation, Orientation::Identity);
    let out_c = job_correct
        .decoder(Cow::Borrowed(&dng), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!((out_c.width(), out_c.height()), (16, 24));
    assert_eq!(out_c.info().orientation, Orientation::Identity);

    // zencodec-testkit incremental capability honesty check
    zencodec_testkit::check_incremental_capability_honesty(zenraw::RawDecoderConfig::new(), &dng)
        .expect("incremental capability honesty");
}

#[test]
fn synthetic_tiff_ep_and_pef_with_camera_db_and_runtime_dcp() {
    let w = 24u32;
    let h = 16u32;
    let mut strip = Vec::with_capacity((w * h * 2) as usize);
    for r in 0..h {
        for c in 0..w {
            let v: u16 = match ((r & 1), (c & 1)) {
                (0, 0) => 30000,
                (0, 1) | (1, 0) => 20000,
                _ => 12000,
            };
            strip.extend_from_slice(&v.to_le_bytes());
        }
    }

    // 1. Non-DNG TIFF-EP CFA file (no DNGVersion tag!) -> classify as FileFormat::TiffRaw
    let tiff_ep = build_tiff(
        vec![
            dng_builder::long(0x00FE, 0),
            dng_builder::long(0x0100, w),
            dng_builder::long(0x0101, h),
            dng_builder::short(0x0102, 16),
            dng_builder::short(0x0103, 1),     // Uncompressed
            dng_builder::short(0x0106, 32803), // CFA
            dng_builder::ascii(0x010F, "Hasselblad"),
            dng_builder::ascii(0x0110, "H6D Test"),
            dng_builder::long(0x0111, 0), // StripOffsets (patched by build_tiff)
            dng_builder::short(0x0112, 1),
            dng_builder::short(0x0115, 1),
            dng_builder::long(0x0116, h),
            dng_builder::long(0x0117, strip.len() as u32),
            shorts(0x828D, &[2, 2]),
            dng_builder::bytes(0x828E, &[0, 1, 1, 2]),
        ],
        &strip,
        0x0111,
    );
    assert_eq!(classify(&tiff_ep), FileFormat::TiffRaw);
    let info = probe(&tiff_ep, None).expect("probe TIFF-EP");
    assert_eq!((info.width(), info.height()), (w, h));
    assert!(!info.is_dng());

    // Build a runtime .dcp profile with a distinct green-boosted matrix and verify with_dcp applies it
    let mut dcp_bytes = build_tiff(
        vec![
            dng_builder::ascii(0xC614, "Hasselblad H6D Test"),
            dng_builder::ascii(0xC6F8, "Custom Test DCP"),
            dng_builder::short(0xC65A, 21), // D65
            srationals(
                0xC621,
                &[
                    (12000, 10000),
                    (0, 10000),
                    (0, 10000),
                    (0, 10000),
                    (8000, 10000),
                    (0, 10000),
                    (0, 10000),
                    (0, 10000),
                    (10000, 10000),
                ],
            ),
        ],
        &[],
        0,
    );
    dcp_bytes[2] = b'R';
    dcp_bytes[3] = b'C';
    let dcp = zenraw::parse_dcp(&dcp_bytes, &DecodeLimits::default()).expect("parse DCP");

    let out_no_dcp = decode(&tiff_ep, &RawDecodeConfig::new(), None).expect("decode TIFF-EP");
    let out_with_dcp = decode(&tiff_ep, &RawDecodeConfig::new().with_dcp(dcp), None)
        .expect("decode TIFF-EP with DCP");
    assert_eq!(
        (out_with_dcp.info().width(), out_with_dcp.info().height()),
        (w, h)
    );
    assert_ne!(
        out_no_dcp.pixels().as_contiguous_samples::<u16>().unwrap(),
        out_with_dcp
            .pixels()
            .as_contiguous_samples::<u16>()
            .unwrap(),
        "runtime .dcp profile must change developed output"
    );

    // 2. Pentax PEF (Make=PENTAX + CFA, uncompressed 12-bit packed)
    let mut pef_strip = Vec::with_capacity((w * h * 12 / 8) as usize);
    let mut bb: u64 = 0;
    let mut bc: u32 = 0;
    for r in 0..h {
        for c in 0..w {
            let v = ((r * 73 + c * 41 + 500) & 0x0FFF) as u64;
            bb = (bb << 12) | v;
            bc += 12;
            while bc >= 8 {
                bc -= 8;
                pef_strip.push(((bb >> bc) & 0xFF) as u8);
            }
        }
    }
    let pef = build_tiff(
        vec![
            dng_builder::long(0x0100, w),
            dng_builder::long(0x0101, h),
            dng_builder::short(0x0102, 12),
            dng_builder::short(0x0103, 1), // Uncompressed packed Pentax samples
            dng_builder::short(0x0106, 32803), // CFA
            dng_builder::ascii(0x010F, "PENTAX"),
            dng_builder::ascii(0x0110, "PENTAX K-5 II s"),
            dng_builder::long(0x0111, 0), // StripOffsets (patched by build_tiff)
            dng_builder::short(0x0112, 1),
            dng_builder::short(0x0115, 1),
            dng_builder::long(0x0116, h),
            dng_builder::long(0x0117, pef_strip.len() as u32),
        ],
        &pef_strip,
        0x0111,
    );
    assert_eq!(classify(&pef), FileFormat::Pef);
    let pef_out = decode(&pef, &RawDecodeConfig::new(), None).expect("decode synthetic PEF");
    assert_eq!((pef_out.info().width(), pef_out.info().height()), (w, h));
    // Verify BuiltinCameraDb supplied BGGR CFA override for PENTAX K-5 II s
    let spec = zenraw::CameraDb::lookup(
        &zenraw::BuiltinCameraDb,
        &zenraw::CameraQuery {
            make: "PENTAX",
            model: "PENTAX K-5 II s",
            mode: None,
            iso: None,
            bit_depth: Some(14),
        },
    )
    .expect("BuiltinCameraDb K-5 II s entry");
    assert_eq!(spec.cfa.unwrap().colors(), &[2, 1, 1, 0]);
}

#[test]
fn synthetic_phase6_mlri_denoise_and_highlights_end_to_end() {
    let (w, h) = (32u32, 32u32);
    let mut strip = Vec::with_capacity((w * h * 2) as usize);
    for _r in 0..h {
        for c in 0..w {
            let v: u16 = if c < w / 2 { 6000 } else { 22000 };
            strip.extend_from_slice(&v.to_le_bytes());
        }
    }
    let dng = build_synthetic_bayer_dng(w, h, 16, 1, 1, &strip, vec![]);

    let cfg_mlri = RawDecodeConfig::new()
        .with_demosaic(zenraw::DemosaicMethod::Mlri)
        .with_denoise(zenraw::DenoiseConfig::with_manual_sigma(0.01));
    let out = decode(&dng, &cfg_mlri, None).expect("Phase 6 MLRI + denoise end-to-end");
    assert_eq!((out.info().width(), out.info().height()), (w, h));
    let samples = out.pixels().as_contiguous_samples::<u16>().unwrap();
    let left_g = samples[(16 * w as usize + 6) * 3 + 1];
    let right_g = samples[(16 * w as usize + 26) * 3 + 1];
    assert!(
        right_g > left_g + 5000,
        "MLRI + denoise should preserve strong step contrast: left={left_g}, right={right_g}"
    );
}

#[test]
fn peak_limit_accounts_for_simultaneous_sensor_and_rgb_buffers() {
    let (w, h) = (16, 16);
    let strip = vec![0x20; (w * h * 2) as usize];
    let dng = build_synthetic_bayer_dng(w, h, 16, 1, 1, &strip, vec![]);
    let config = RawDecodeConfig::new()
        .with_demosaic(zenraw::DemosaicMethod::Bilinear)
        .with_output(OutputMode::Linear)
        .with_highlight_mode(zenraw::HighlightMode::Clip)
        .with_crop(false)
        .with_orientation(false);

    // The metadata, u16 sensor, f32 normalized CFA and f32 RGB allocations coexist.
    let raw = parse_raw(&dng, &DecodeLimits::default(), None).unwrap();
    let peak = raw.metadata.heap_bytes() + u64::from(w * h) * (2 + 4 + 12);
    let below = config.clone().with_max_decode_bytes(peak - 1);
    let error = decode(&dng, &below, None).expect_err("limit below combined buffers");
    assert!(matches!(
        error.error(),
        RawError::LimitExceeded(zenraw::RawLimitKind::Memory, _)
    ));

    let exact = config.clone().with_max_decode_bytes(peak);
    let admitted = decode(&dng, &exact, None).expect("exact combined buffer budget");
    let expected = decode(&dng, &config, None).expect("default budget");
    let actual = admitted.pixels().as_contiguous_samples::<f32>().unwrap();
    let expected = expected.pixels().as_contiguous_samples::<f32>().unwrap();
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
    assert_eq!(actual.len(), expected.len());
}

#[test]
fn parser_limit_includes_metadata_and_sensor_at_the_same_time() {
    let (w, h) = (64, 32);
    let strip = vec![0x20; (w * h * 2) as usize];
    let xmp = format!("<x:xmpmeta>{}</x:xmpmeta>", "x".repeat(8192));
    let dng = build_synthetic_bayer_dng(
        w,
        h,
        16,
        1,
        1,
        &strip,
        vec![dng_builder::bytes(700, xmp.as_bytes())],
    );
    let limits = DecodeLimits::default().with_max_memory_bytes(11 * 1024);
    let probe = zenraw::probe_with_limits(&dng, &limits, None).expect("metadata fits by itself");
    assert_eq!(probe.xmp(), Some(xmp.as_str()));
    let error =
        parse_raw(&dng, &limits, None).expect_err("metadata plus the sensor exceeds the budget");
    assert!(matches!(
        error.error(),
        RawError::LimitExceeded(zenraw::RawLimitKind::Memory, _)
    ));
    let raw = parse_raw(&dng, &limits.with_max_memory_bytes(16 * 1024), None).unwrap();
    assert_eq!(raw.metadata.xmp.as_deref(), Some(xmp.as_str()));
    assert!(matches!(raw.data, RawData::U16(samples) if samples == vec![0x2020; (w*h) as usize]));
}

#[test]
fn non_raw_baseline_tiff_is_rejected_by_classify_and_is_raw_file() {
    let strip = vec![128u8; 4 * 4 * 3];
    let rgb_tiff = build_tiff(
        vec![
            dng_builder::long(0x0100, 4),
            dng_builder::long(0x0101, 4),
            shorts(0x0102, &[8, 8, 8]),
            dng_builder::short(0x0103, 1), // Uncompressed
            dng_builder::short(0x0106, 2), // RGB
            dng_builder::long(0x0111, 0),
            dng_builder::short(0x0115, 3), // SamplesPerPixel = 3
            dng_builder::long(0x0116, 4),
            dng_builder::long(0x0117, strip.len() as u32),
        ],
        &strip,
        0x0111,
    );
    assert_eq!(classify(&rgb_tiff), FileFormat::Unknown);
    assert!(!zenraw::is_raw_file(&rgb_tiff));

    let rgba_strip = vec![255u8; 4 * 4 * 4];
    let rgba_tiff = build_tiff(
        vec![
            dng_builder::long(0x0100, 4),
            dng_builder::long(0x0101, 4),
            shorts(0x0102, &[8, 8, 8, 8]),
            dng_builder::short(0x0103, 5), // LZW
            dng_builder::short(0x0106, 2), // RGB
            dng_builder::long(0x0111, 0),
            dng_builder::short(0x0115, 4),
            dng_builder::long(0x0116, 4),
            dng_builder::long(0x0117, rgba_strip.len() as u32),
        ],
        &rgba_strip,
        0x0111,
    );
    assert_eq!(classify(&rgba_tiff), FileFormat::Unknown);
    assert!(!zenraw::is_raw_file(&rgba_tiff));

    let gray_strip = vec![64u8; 4 * 4 * 2];
    let gray16_tiff = build_tiff(
        vec![
            dng_builder::long(0x0100, 4),
            dng_builder::long(0x0101, 4),
            dng_builder::short(0x0102, 16),
            dng_builder::short(0x0103, 1),
            dng_builder::short(0x0106, 1), // BlackIsZero
            dng_builder::long(0x0111, 0),
            dng_builder::short(0x0115, 1),
            dng_builder::long(0x0116, 4),
            dng_builder::long(0x0117, gray_strip.len() as u32),
        ],
        &gray_strip,
        0x0111,
    );
    assert_eq!(classify(&gray16_tiff), FileFormat::Unknown);
    assert!(!zenraw::is_raw_file(&gray16_tiff));

    #[cfg(feature = "zencodec")]
    {
        assert!(!(zenraw::RAW_FORMAT.detect)(&rgb_tiff));
        assert!(!(zenraw::DNG_FORMAT.detect)(&rgb_tiff));
        assert!(!(zenraw::RAW_FORMAT.detect)(&rgba_tiff));
        assert!(!(zenraw::RAW_FORMAT.detect)(&gray16_tiff));
    }
}

#[cfg(feature = "zencodec")]
#[test]
fn raw_format_and_dng_format_align_with_builtin_image_format_variants() {
    use std::borrow::Cow;
    use zencodec::ImageFormat;
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};

    assert_eq!(zenraw::RAW_FORMAT.image_format, Some(ImageFormat::Raw));
    assert_eq!(zenraw::RAW_FORMAT.to_image_format(), ImageFormat::Raw);
    assert_eq!(zenraw::DNG_FORMAT.image_format, Some(ImageFormat::Dng));
    assert_eq!(zenraw::DNG_FORMAT.to_image_format(), ImageFormat::Dng);
    assert_eq!(
        zenraw::RawDecoderConfig::formats(),
        &[ImageFormat::Dng, ImageFormat::Raw]
    );

    let (w, h) = (16u32, 16u32);
    let strip = vec![0x30u8; (w * h * 2) as usize];
    let dng = build_synthetic_bayer_dng(w, h, 16, 1, 1, &strip, vec![]);
    let dng_info = zenraw::RawDecoderConfig::new().job().probe(&dng).unwrap();
    assert_eq!(dng_info.format, ImageFormat::Dng);
    let dng_out = zenraw::RawDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(&dng), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!(dng_out.info().format, ImageFormat::Dng);

    // Non-DNG TIFF-EP CFA classifies as FileFormat::TiffRaw -> ImageFormat::Raw
    let tiff_ep = build_tiff(
        vec![
            dng_builder::long(0x00FE, 0),
            dng_builder::long(0x0100, w),
            dng_builder::long(0x0101, h),
            dng_builder::short(0x0102, 16),
            dng_builder::short(0x0103, 1),
            dng_builder::short(0x0106, 32803),
            dng_builder::long(0x0111, 0),
            dng_builder::short(0x0112, 1),
            dng_builder::short(0x0115, 1),
            dng_builder::long(0x0116, h),
            dng_builder::long(0x0117, strip.len() as u32),
            shorts(0x828D, &[2, 2]),
            dng_builder::bytes(0x828E, &[0, 1, 1, 2]),
        ],
        &strip,
        0x0111,
    );
    assert!((zenraw::RAW_FORMAT.detect)(&tiff_ep));
    assert!(!(zenraw::DNG_FORMAT.detect)(&tiff_ep));
    let raw_info = zenraw::RawDecoderConfig::new()
        .job()
        .probe(&tiff_ep)
        .unwrap();
    assert_eq!(raw_info.format, ImageFormat::Raw);
}

#[cfg(feature = "zencodec")]
#[test]
fn orientation_hint_correct_rotates_pixels_and_resets_orientation_metadata() {
    use std::borrow::Cow;
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
    use zencodec::{Orientation, OrientationHint};

    // Asymmetric 24x16 image with bright top-left quadrant and dark elsewhere.
    let (w, h) = (24u32, 16u32);
    let mut strip = Vec::with_capacity((w * h * 2) as usize);
    for y in 0..h {
        for x in 0..w {
            let v: u16 = if x < 8 && y < 8 { 50_000 } else { 4_000 };
            strip.extend_from_slice(&v.to_le_bytes());
        }
    }

    // EXIF Orientation = 6 (Rotate 90 CW): top-left (0..8, 0..8) moves to top-right (8..16, 0..8).
    let mut dng = build_synthetic_bayer_dng(w, h, 16, 1, 1, &strip, vec![]);
    let orient_pos = dng
        .windows(6)
        .position(|win| win == [0x12, 0x01, 0x03, 0x00, 0x01, 0x00])
        .expect("find orientation entry");
    dng[orient_pos + 8] = 6;

    let preserve_out = zenraw::RawDecoderConfig::new()
        .job()
        .with_orientation(OrientationHint::Preserve)
        .decoder(Cow::Borrowed(&dng), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!((preserve_out.width(), preserve_out.height()), (24, 16));
    assert_eq!(preserve_out.info().orientation, Orientation::Rotate90);

    let correct_job = zenraw::RawDecoderConfig::new()
        .job()
        .with_orientation(OrientationHint::Correct);
    let out_info = correct_job.output_info(&dng).unwrap();
    assert_eq!((out_info.width, out_info.height), (16, 24));
    assert_eq!(out_info.orientation_applied, Orientation::Rotate90);

    let correct_out = correct_job
        .decoder(Cow::Borrowed(&dng), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!((correct_out.width(), correct_out.height()), (16, 24));
    assert_eq!(correct_out.info().orientation, Orientation::Identity);

    // Check pixel luminance in the 4 corners of the rotated 16x24 output (RGB16).
    let samples = correct_out.pixels().as_contiguous_samples::<u16>().unwrap();
    let luma = |x: u32, y: u32| -> u32 {
        let idx = ((y * 16 + x) * 3) as usize;
        u32::from(samples[idx]) + u32::from(samples[idx + 1]) + u32::from(samples[idx + 2])
    };
    let top_right = luma(12, 3);
    let top_left = luma(3, 3);
    let bottom_left = luma(3, 20);
    let bottom_right = luma(12, 20);
    assert!(
        top_right > top_left * 2 && top_right > bottom_left * 2 && top_right > bottom_right * 2,
        "expected bright quadrant rotated to top-right: tl={top_left} tr={top_right} bl={bottom_left} br={bottom_right}"
    );
}
