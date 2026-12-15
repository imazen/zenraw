//! 0.4.0 qualification tests:
//! - `OpcodeList1` pre-linearization execution (U16 & F32)
//! - Odd `ActiveArea` CFA phase alignment, `BlackLevelDeltaV` offset, and D65 WB fallback
//! - Sony ARW2 zero-origin tone curve (`0x7010 = [0, 9824, 11512, 16362]`)
//! - `exif`, `xmp`, `apple` metadata & gain-map extraction
//! - Full `zencodec-testkit` contract suite (including `inventory`)
//! - Streaming (`RawIncremental`) vs `push_decoder` vs one-shot 0-LSB pixel parity
//! - `how-far-really` `DiagnosticPulse` <= 20 ms cancellation latency audit

mod support;

use support::dng_builder::{self, Entry, build_tiff};
use zenraw::{
    CfaPattern, DecodeLimits, DemosaicMethod, DenoiseConfig, FileFormat, HighlightMode, OutputMode,
    RawData, RawDecodeConfig, SensorLayout, ToneCurveMode, decode,
};

fn rationals(tag: u16, pairs: &[(u32, u32)]) -> Entry {
    let mut value = Vec::with_capacity(pairs.len() * 8);
    for &(n, d) in pairs {
        value.extend_from_slice(&n.to_le_bytes());
        value.extend_from_slice(&d.to_le_bytes());
    }
    Entry {
        tag,
        kind: 5,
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
        kind: 10,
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
        kind: 3,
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
        kind: 4,
        count: vals.len() as u32,
        value,
    }
}

fn undef_bytes(tag: u16, data: &[u8]) -> Entry {
    Entry {
        tag,
        kind: 7,
        count: data.len() as u32,
        value: data.to_vec(),
    }
}

fn build_calibrated_dng(w: u32, h: u32, strip: &[u8], extra: Vec<Entry>) -> Vec<u8> {
    let mut entries = vec![
        dng_builder::long(0x00FE, 0),
        dng_builder::long(0x0100, w),
        dng_builder::long(0x0101, h),
        dng_builder::short(0x0102, 16),
        dng_builder::short(0x0103, 1),
        dng_builder::short(0x0106, 32803),
        dng_builder::ascii(0x010F, "ZenCam"),
        dng_builder::ascii(0x0110, "QualTest"),
        dng_builder::long(0x0111, 0),
        dng_builder::short(0x0112, 1),
        dng_builder::short(0x0115, 1),
        dng_builder::long(0x0116, h),
        dng_builder::long(0x0117, strip.len() as u32),
        shorts(0x828D, &[2, 2]),
        dng_builder::bytes(0x828E, &[0, 1, 1, 2]),
        dng_builder::bytes(0xC612, &[1, 6, 0, 0]),
        shorts(0xC619, &[2, 2]),
        shorts(0xC61A, &[512, 512, 512, 512]),
        dng_builder::long(0xC61D, 16383),
        srationals(
            0xC621,
            &[
                (10000, 10000),
                (0, 10000),
                (0, 10000),
                (0, 10000),
                (10000, 10000),
                (0, 10000),
                (0, 10000),
                (0, 10000),
                (10000, 10000),
            ],
        ),
        rationals(0xC628, &[(1, 1), (1, 1), (1, 1)]),
        dng_builder::short(0xC65A, 21),
    ];
    for e in extra {
        entries.retain(|x| x.tag != e.tag);
        entries.push(e);
    }
    build_tiff(entries, strip, 0x0111)
}

#[test]
fn legacy_tiff_raw_variants_refuse_before_vendor_decode() {
    use zenraw_parse::ParseError;

    for (make, model, format, name) in [
        ("NIKON", "COOLPIX P330", FileFormat::Nrw, "Nikon NRW"),
        ("SONY", "DSC-F828", FileFormat::Srf, "Sony SRF"),
        ("SONY", "DSC-V3", FileFormat::Srf, "Sony SRF"),
        ("SONY", "DSC-R1", FileFormat::Sr2, "Sony SR2"),
    ] {
        let data = build_tiff(
            vec![
                dng_builder::ascii(0x010F, make),
                dng_builder::ascii(0x0110, model),
                dng_builder::short(0x0106, if make == "NIKON" { 32803 } else { 2 }),
            ],
            &[],
            0x0111,
        );
        let limits = DecodeLimits::default();
        assert_eq!(zenraw_parse::classify(&data), format);
        for error in [
            zenraw_parse::probe(&data, &limits, None).unwrap_err(),
            zenraw_parse::decode(&data, &limits, None).unwrap_err(),
        ] {
            assert!(
                matches!(error.error(), ParseError::UnsupportedType(message) if message.contains(name)),
                "{error}"
            );
        }
    }
}

#[test]
fn nikon_he_star_refuses_at_probe_and_decode() {
    use zenraw_parse::ParseError;

    let maker_note = build_tiff(
        vec![undef_bytes(
            0x0051,
            b"01020501\0\0\x0e\0\0\0\0\0\x06\0\0\0\0\0\0\0",
        )],
        &[],
        0x0111,
    );
    let data = build_tiff(
        vec![
            dng_builder::long(0x0100, 16),
            dng_builder::long(0x0101, 16),
            dng_builder::short(0x0103, 34718),
            dng_builder::short(0x0106, 32803),
            dng_builder::ascii(0x010F, "NIKON CORPORATION"),
            dng_builder::ascii(0x0110, "NIKON Z 9"),
            dng_builder::long(0x0111, 0),
            undef_bytes(
                0x927C,
                &[b"Nikon\0\x02\0\0\0".as_slice(), &maker_note].concat(),
            ),
        ],
        &[0xFF, 0x10, 0xFF, 0x50],
        0x0111,
    );
    let limits = DecodeLimits::default();
    for error in [
        zenraw_parse::probe(&data, &limits, None).unwrap_err(),
        zenraw_parse::decode(&data, &limits, None).unwrap_err(),
    ] {
        assert!(
            matches!(error.error(), ParseError::UnsupportedFeature(message) if message.contains("HE*")),
            "{error}"
        );
    }
}

#[test]
fn fuji_compressed_bayer_refuses_at_probe_and_decode() {
    use zenraw_parse::ParseError;

    let mut data = vec![0u8; 108];
    data[..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
    let cfa = [0, 0, 0, 1, 1, 0, 0, 4, 0, 16, 0, 16];
    data[92..96].copy_from_slice(&108u32.to_be_bytes());
    data[96..100].copy_from_slice(&(cfa.len() as u32).to_be_bytes());
    data[100..104].copy_from_slice(&(108 + cfa.len() as u32).to_be_bytes());
    data[104..108].copy_from_slice(&32u32.to_be_bytes());
    data.extend_from_slice(&cfa);
    data.extend_from_slice(b"IS\x01\x00\x0e\x00\x10\x00\x10\x00\x10\x00\x10\x01\x00\x08");
    data.extend_from_slice(&[0; 16]);
    let limits = DecodeLimits::default();
    for error in [
        zenraw_parse::probe(&data, &limits, None).unwrap_err(),
        zenraw_parse::decode(&data, &limits, None).unwrap_err(),
    ] {
        assert!(
            matches!(error.error(), ParseError::UnsupportedFeature(message) if message.contains("compressed Bayer")),
            "{error}"
        );
    }
}

fn make_gradient_bayer_strip(w: u32, h: u32) -> Vec<u8> {
    let mut strip = Vec::with_capacity((w * h * 2) as usize);
    for r in 0..h {
        for c in 0..w {
            let base = 2000u32 + (r * 11 + c * 7) % 9000;
            let v: u16 = match (r & 1, c & 1) {
                (0, 0) => (base + 2500).min(16383) as u16,
                (0, 1) | (1, 0) => base as u16,
                _ => (base.saturating_sub(800) + 1000).min(16383) as u16,
            };
            strip.extend_from_slice(&v.to_le_bytes());
        }
    }
    strip
}

#[test]
fn fast_preset_matches_the_explicit_develop_settings() {
    let (w, h) = (32, 28);
    let input = build_calibrated_dng(w, h, &make_gradient_bayer_strip(w, h), vec![]);
    let explicit = RawDecodeConfig::new()
        .with_highlight_mode(HighlightMode::Clip)
        .with_tone_curve(ToneCurveMode::None);
    let default = decode(&input, &RawDecodeConfig::new(), None).unwrap();
    let fast = decode(&input, &RawDecodeConfig::fast(), None).unwrap();
    let explicit = decode(&input, &explicit, None).unwrap();
    let fast_pixels = fast.pixels();
    let fast_rgb = fast_pixels.as_contiguous_samples::<u16>().unwrap();
    assert_eq!(fast_pixels.format(), default.pixels().format());
    assert_eq!((fast_pixels.width(), fast_pixels.height()), (w, h));
    assert_eq!(
        fast_rgb,
        explicit.pixels().as_contiguous_samples::<u16>().unwrap()
    );
    assert_ne!(
        fast_rgb,
        default.pixels().as_contiguous_samples::<u16>().unwrap()
    );
}

/// Build an OpcodeList1 blob containing a single `ScalePerRow` (ID 12) opcode scaling all rows by 0.5.
fn build_opcode_list_scale_per_row(w: u32, h: u32, factor: f32) -> Vec<u8> {
    let mut op = Vec::new();
    // OpcodeList header: 1 opcode (big-endian)
    op.extend_from_slice(&1u32.to_be_bytes());
    // Opcode ID = 12 (ScalePerRow), DNG version = 1.3.0.0, flags = 0
    op.extend_from_slice(&12u32.to_be_bytes());
    op.extend_from_slice(&[1u8, 3, 0, 0]);
    op.extend_from_slice(&0u32.to_be_bytes());

    // Parameter block: AreaSpec (8 * u32 = 32 bytes) + count (u32) + count * f32
    let mut params = Vec::new();
    params.extend_from_slice(&0u32.to_be_bytes()); // top
    params.extend_from_slice(&0u32.to_be_bytes()); // left
    params.extend_from_slice(&h.to_be_bytes()); // bottom
    params.extend_from_slice(&w.to_be_bytes()); // right
    params.extend_from_slice(&0u32.to_be_bytes()); // plane
    params.extend_from_slice(&1u32.to_be_bytes()); // planes
    params.extend_from_slice(&1u32.to_be_bytes()); // row_pitch
    params.extend_from_slice(&1u32.to_be_bytes()); // col_pitch
    params.extend_from_slice(&h.to_be_bytes()); // count
    for _ in 0..h {
        params.extend_from_slice(&factor.to_be_bytes());
    }
    op.extend_from_slice(&(params.len() as u32).to_be_bytes());
    op.extend_from_slice(&params);
    op
}

#[test]
fn opcode_list_1_pre_linearization_modifies_raw_before_develop() {
    let (w, h) = (32u32, 32u32);
    let strip = make_gradient_bayer_strip(w, h);
    let op1 = build_opcode_list_scale_per_row(w, h, 0.5);

    let dng = build_calibrated_dng(w, h, &strip, vec![undef_bytes(0xC740, &op1)]);

    let with_op = decode(
        &dng,
        &RawDecodeConfig::new()
            .with_output(OutputMode::Linear)
            .with_opcodes(true),
        None,
    )
    .expect("decode with OpcodeList1");
    let without_op = decode(
        &dng,
        &RawDecodeConfig::new()
            .with_output(OutputMode::Linear)
            .with_opcodes(false),
        None,
    )
    .expect("decode without OpcodeList1");

    let a = with_op.pixels().as_contiguous_samples::<f32>().unwrap();
    let b = without_op.pixels().as_contiguous_samples::<f32>().unwrap();
    let mean_a: f64 = a.iter().map(|&v| f64::from(v)).sum::<f64>() / a.len() as f64;
    let mean_b: f64 = b.iter().map(|&v| f64::from(v)).sum::<f64>() / b.len() as f64;

    assert!(
        mean_a < mean_b * 0.65,
        "OpcodeList1 ScalePerRow(0.5) must darken output significantly: mean_a={mean_a:.4}, mean_b={mean_b:.4}"
    );
}

#[test]
fn dng_development_respects_optional_opcode_flag() {
    let (w, h) = (32, 32);
    let strip = make_gradient_bayer_strip(w, h);
    let config = RawDecodeConfig::new();
    let reference = build_calibrated_dng(w, h, &strip, vec![]);
    let expected = decode(&reference, &config, None).expect("reference DNG");
    let opcode = |flags: u32| {
        let mut blob = Vec::new();
        blob.extend_from_slice(&1u32.to_be_bytes());
        blob.extend_from_slice(&1000u32.to_be_bytes());
        blob.extend_from_slice(&[1, 6, 0, 0]);
        blob.extend_from_slice(&flags.to_be_bytes());
        blob.extend_from_slice(&0u32.to_be_bytes());
        build_calibrated_dng(w, h, &strip, vec![undef_bytes(0xC741, &blob)])
    };

    let unsupported = decode(&opcode(0), &config, None).expect_err("required opcode");
    assert!(matches!(
        unsupported.error(),
        zenraw::RawError::UnsupportedFeature(_)
    ));
    let optional = decode(&opcode(1), &config, None).expect("optional opcode");
    assert_eq!(
        optional.pixels().as_contiguous_samples::<u16>().unwrap(),
        expected.pixels().as_contiguous_samples::<u16>().unwrap(),
    );
}

#[test]
fn dng_odd_active_area_cfa_phase_and_d65_default_wb() {
    // Sensor is 64x48 with ActiveArea = [13, 11, 45, 59] (ODD top=13, ODD left=11).
    // Per DNG spec, CFAPattern RGGB starts at (13, 11), so inside ActiveArea:
    //   (13, 11) is R, (13, 12) is G, (14, 11) is G, (14, 12) is B.
    // Fill R with bright signal (12000), G with medium (4000), B with low (2000).
    let (w, h) = (64u32, 48u32);
    let (aa_top, aa_left, aa_bot, aa_right) = (13u32, 11u32, 45u32, 59u32);
    let mut strip = Vec::with_capacity((w * h * 2) as usize);
    for r in 0..h {
        for c in 0..w {
            let rel_r = (r + 2 - (aa_top % 2)) & 1;
            let rel_c = (c + 2 - (aa_left % 2)) & 1;
            let v: u16 = match (rel_r, rel_c) {
                (0, 0) => 12000,         // R
                (0, 1) | (1, 0) => 4000, // G
                _ => 2000,               // B
            };
            strip.extend_from_slice(&v.to_le_bytes());
        }
    }

    // Build DNG WITHOUT AsShotNeutral (tests D65 fallback) and WITH odd ActiveArea + BlackLevelDeltaV
    let active_h = (aa_bot - aa_top) as usize;
    let delta_v_pairs: Vec<(i32, i32)> = vec![(100, 1); active_h];
    let mut dng_entries = vec![
        dng_builder::long(0x00FE, 0),
        dng_builder::long(0x0100, w),
        dng_builder::long(0x0101, h),
        dng_builder::short(0x0102, 16),
        dng_builder::short(0x0103, 1),
        dng_builder::short(0x0106, 32803),
        dng_builder::ascii(0x010F, "ZenCam"),
        dng_builder::ascii(0x0110, "OddAA"),
        dng_builder::long(0x0111, 0),
        dng_builder::short(0x0112, 1),
        dng_builder::short(0x0115, 1),
        dng_builder::long(0x0116, h),
        dng_builder::long(0x0117, strip.len() as u32),
        shorts(0x828D, &[2, 2]),
        dng_builder::bytes(0x828E, &[0, 1, 1, 2]), // RGGB at (aa_top, aa_left)
        dng_builder::bytes(0xC612, &[1, 4, 0, 0]),
        longs(0xC68D, &[aa_top, aa_left, aa_bot, aa_right]),
        shorts(0xC619, &[1, 1]),
        shorts(0xC61A, &[500]),
        srationals(0xC61C, &delta_v_pairs),
        dng_builder::long(0xC61D, 16383),
        // Strong red-attenuating / blue-attenuating camera matrix (like real sensors)
        srationals(
            0xC621,
            &[
                (10000, 10000),
                (-2000, 10000),
                (0, 10000),
                (-3000, 10000),
                (13000, 10000),
                (1000, 10000),
                (0, 10000),
                (1000, 10000),
                (5000, 10000),
            ],
        ),
        dng_builder::short(0xC65A, 21), // D65
    ];
    dng_entries.sort_by_key(|e| e.tag);
    let dng = build_tiff(dng_entries, &strip, 0x0111);

    let out = decode(
        &dng,
        &RawDecodeConfig::new().with_output(OutputMode::Linear),
        None,
    )
    .expect("decode odd ActiveArea DNG");
    assert_eq!(
        (out.info().width(), out.info().height()),
        (aa_right - aa_left, aa_bot - aa_top)
    );
    let rgb = out.pixels().as_contiguous_samples::<f32>().unwrap();
    // Center pixel must be strongly RED (R >> G > B), NOT swapped to green or blue!
    let cw = (aa_right - aa_left) as usize;
    let ch = (aa_bot - aa_top) as usize;
    let idx = ((ch / 2) * cw + (cw / 2)) * 3;
    let (r, g, b) = (rgb[idx], rgb[idx + 1], rgb[idx + 2]);
    assert!(
        r > g * 1.5 && r > b * 1.5,
        "odd ActiveArea CFA phase mismatch: expected R >> G,B, got R={r:.4} G={g:.4} B={b:.4}"
    );
}

#[test]
fn sony_arw2_zero_first_knot_tone_curve_regression() {
    // Sony NEX-3 stores 0x7010 = [0, 9824, 11512, 16362]: segment 0 is empty [0..0],
    // so segment 1 [0..2456] starts immediately with step = 2 (curve[k] = 2 * k).
    let raw_meta_knots = [0u16, 9824, 11512, 16362];
    // Build a minimal synthetic Sony ARW2 TIFF with 0x7010 = [0, 9824, 11512, 16362]
    // and all-constant 32x2 ARW2 block stream where every pixel has val11 = 183 (idx = 366).
    let w = 32u32;
    let h = 2u32;
    let mut stream = Vec::with_capacity((w * h) as usize);
    for _ in 0..h {
        for _blk in 0..2 {
            // max11 = 183, min11 = 183, imax = 0, imin = 1, all deltas = 0 -> every sample val11 = 183
            let word: u128 = 183u128 | (183u128 << 11) | (1u128 << 26);
            stream.extend_from_slice(&word.to_le_bytes());
        }
    }
    let arw = build_tiff(
        vec![
            dng_builder::long(0x00FE, 0),
            dng_builder::long(0x0100, w),
            dng_builder::long(0x0101, h),
            dng_builder::short(0x0102, 12),
            dng_builder::short(0x0103, 32767), // COMPRESSION_SONY_ARW2
            dng_builder::short(0x0106, 32803),
            dng_builder::ascii(0x010F, "SONY"),
            dng_builder::ascii(0x0110, "NEX-3"),
            dng_builder::long(0x0111, 0),
            dng_builder::short(0x0112, 1),
            dng_builder::short(0x0115, 1),
            dng_builder::long(0x0116, h),
            dng_builder::long(0x0117, stream.len() as u32),
            shorts(0x7010, &raw_meta_knots),
            shorts(0x828D, &[2, 2]),
            dng_builder::bytes(0x828E, &[0, 1, 1, 2]),
        ],
        &stream,
        0x0111,
    );
    assert_eq!(zenraw::classify(&arw), FileFormat::Arw);
    let parsed = zenraw::parse_raw(&arw, &DecodeLimits::default(), None).expect("parse ARW2");
    let RawData::U16(samples) = parsed.data else {
        panic!("expected U16");
    };
    assert_eq!(samples.len(), (w * h) as usize);
    // idx = 183 << 1 = 366; with knot[0]=0, segment 1 step=2 => 366 * 2 = 732!
    assert!(
        samples.iter().all(|&s| s == 732),
        "expected 732 for NEX-3 zero-origin tone curve, got first={}",
        samples[0]
    );
}

#[cfg(all(feature = "exif", feature = "xmp", feature = "apple"))]
#[test]
fn exif_xmp_apple_metadata_and_gain_map_extraction() {
    let (w, h) = (16u32, 16u32);
    let strip = make_gradient_bayer_strip(w, h);
    let fake_preview_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02, 0xFF, 0xD9];
    let xmp_xml = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" hdrgm:GainMapMax="2.5"><hdrgm:BaseRenditionIsHDR>False</hdrgm:BaseRenditionIsHDR></rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end="w"?>"#;

    // 1. DNG with XMP + embedded JPEG preview via JPEGInterchangeFormat/Length
    let mut dng = build_calibrated_dng(
        w,
        h,
        &strip,
        vec![
            dng_builder::bytes(0x02BC, xmp_xml.as_bytes()),
            dng_builder::short(0x0112, 6),
        ],
    );
    // Append a minimal TIFF with JPEG preview at end so extract_dng_preview finds it cleanly
    let preview_dng = {
        let mut t = build_tiff(
            vec![
                dng_builder::long(0x00FE, 1),
                dng_builder::short(0x0103, 6),
                dng_builder::ascii(0x010F, "Apple"),
                dng_builder::ascii(0x0110, "iPhone Test"),
                dng_builder::short(0x0112, 6),
                dng_builder::long(0x0201, 0), // patched to payload offset
                dng_builder::long(0x0202, fake_preview_jpeg.len() as u32),
                dng_builder::bytes(0xC612, &[1, 6, 0, 0]),
            ],
            &fake_preview_jpeg,
            0x0201,
        );
        t.extend_from_slice(xmp_xml.as_bytes());
        t
    };
    let meta = zenraw::exif::read_metadata(&preview_dng).expect("read_metadata DNG");
    assert_eq!(meta.make.as_deref(), Some("Apple"));
    assert_eq!(meta.model.as_deref(), Some("iPhone Test"));
    assert_eq!(meta.orientation, Some(6));
    let preview = zenraw::exif::extract_dng_preview(&preview_dng).expect("extract_dng_preview");
    assert_eq!(preview, fake_preview_jpeg);

    let extracted_xmp = zenraw::xmp::extract_xmp(&dng).expect("extract_xmp");
    assert_eq!(
        zenraw::xmp::get_xmp_property(&extracted_xmp, "hdrgm", "GainMapMax").as_deref(),
        Some("2.5")
    );
    assert_eq!(
        zenraw::xmp::get_xmp_property(&extracted_xmp, "hdrgm", "BaseRenditionIsHDR").as_deref(),
        Some("False")
    );
    assert!(!zenraw::exif::is_ampf(&dng));

    // 2. Synthetic Apple AMPF container with APP2 MPF pointing to gain map JPEG containing XMP
    let gm_xmp = br#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:HDRGainMap="http://ns.apple.com/HDRGainMap/1.0/" HDRGainMap:HDRGainMapHeadroom="3.25"/></rdf:RDF></x:xmpmeta><?xpacket end="w"?>"#;
    let mut gain_map_jpeg = Vec::new();
    gain_map_jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
    let app1_body_len = 29 + gm_xmp.len(); // "http://ns.adobe.com/xap/1.0/\0" (29 B) + XMP
    gain_map_jpeg.extend_from_slice(&((app1_body_len + 2) as u16).to_be_bytes());
    gain_map_jpeg.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
    gain_map_jpeg.extend_from_slice(gm_xmp);
    gain_map_jpeg.extend_from_slice(&[0xFF, 0xD9]);
    let mut ampf = Vec::new();
    // SOI + APP0 JFIF + "AMPF"
    ampf.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x14]);
    ampf.extend_from_slice(b"JFIF\0\x01\x01\x01\x01,\x01,\0\0AMPF");
    // APP2 MPF segment: "MPF\0" + LE TIFF header (offset 8) + 2 entries (0xB001 NumberOfImages=2, 0xB002 MPEntry=32 bytes)
    let mpf_tiff_start = ampf.len() + 4 + 4; // after FF E2 len_hi len_lo "MPF\0"
    let mut mpf_tiff = Vec::new();
    mpf_tiff.extend_from_slice(b"II*\0");
    mpf_tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
    mpf_tiff.extend_from_slice(&2u16.to_le_bytes()); // 2 entries
    // Tag 0xB001 (NumberOfImages) = 2
    mpf_tiff.extend_from_slice(&0xB001u16.to_le_bytes());
    mpf_tiff.extend_from_slice(&4u16.to_le_bytes());
    mpf_tiff.extend_from_slice(&1u32.to_le_bytes());
    mpf_tiff.extend_from_slice(&2u32.to_le_bytes());
    // Tag 0xB002 (MPEntry): 2 * 16 = 32 bytes at offset 8 + 2 + 24 + 4 = 38
    mpf_tiff.extend_from_slice(&0xB002u16.to_le_bytes());
    mpf_tiff.extend_from_slice(&7u16.to_le_bytes());
    mpf_tiff.extend_from_slice(&32u32.to_le_bytes());
    mpf_tiff.extend_from_slice(&38u32.to_le_bytes());
    mpf_tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
    let entry_patch_pos = mpf_tiff.len();
    mpf_tiff.extend_from_slice(&[0u8; 32]); // placeholder for 2 MP entries

    let app2_payload_len = 4 + mpf_tiff.len();
    let app2_seg_len = (app2_payload_len + 2) as u16;
    let primary_eoi_end = ampf.len() + 2 + usize::from(app2_seg_len) + 2; // + FF D9
    let gm_rel_offset = (primary_eoi_end - mpf_tiff_start) as u32;
    let gm_size = gain_map_jpeg.len() as u32;

    // Entry 0 (primary image): attr=0x030000, size=primary_eoi_end, offset=0
    mpf_tiff[entry_patch_pos..entry_patch_pos + 4].copy_from_slice(&0x0003_0000u32.to_le_bytes());
    mpf_tiff[entry_patch_pos + 4..entry_patch_pos + 8]
        .copy_from_slice(&(primary_eoi_end as u32).to_le_bytes());
    // Entry 1 (gain map image): attr=0, size=gm_size, offset=gm_rel_offset
    mpf_tiff[entry_patch_pos + 16..entry_patch_pos + 20].copy_from_slice(&0u32.to_le_bytes());
    mpf_tiff[entry_patch_pos + 20..entry_patch_pos + 24].copy_from_slice(&gm_size.to_le_bytes());
    mpf_tiff[entry_patch_pos + 24..entry_patch_pos + 28]
        .copy_from_slice(&gm_rel_offset.to_le_bytes());

    ampf.extend_from_slice(&[0xFF, 0xE2]);
    ampf.extend_from_slice(&app2_seg_len.to_be_bytes());
    ampf.extend_from_slice(b"MPF\0");
    ampf.extend_from_slice(&mpf_tiff);
    ampf.extend_from_slice(&[0xFF, 0xD9]);
    ampf.extend_from_slice(&gain_map_jpeg);

    assert!(zenraw::exif::is_ampf(&ampf));
    assert_eq!(zenraw::classify(&ampf), FileFormat::AppleAmpf);
    let gm = zenraw::apple::extract_gain_map(&ampf).expect("extract_gain_map from synthetic AMPF");
    assert_eq!(gm.jpeg_data, gain_map_jpeg);
    assert_eq!(gm.headroom, Some(3.25));

    // Malformed / truncated MPF must return None cleanly, never panic
    dng.truncate(16);
    assert!(zenraw::apple::extract_gain_map(&dng).is_none());
    assert!(zenraw::apple::extract_gain_map(&ampf[..ampf.len() - 5]).is_none());
}

#[cfg(feature = "zencodec")]
#[test]
fn zencodec_testkit_full_conformance_and_streaming_parity() {
    use std::borrow::Cow;
    use zencodec::OrientationHint;
    use zencodec::decode::{
        BatchMeta, Decode, DecodeJob, DecodeRowSink, DecoderConfig, Event, Input, SinkError,
    };
    use zenpixels::{PixelFormat, PixelView, PixelViewMut};
    use zenraw::RawDecoderConfig;

    let (w, h) = (48u32, 32u32);
    let strip = make_gradient_bayer_strip(w, h);
    let dng = build_calibrated_dng(w, h, &strip, vec![dng_builder::short(0x0112, 6)]);

    // 1. Official zencodec-testkit contracts
    zencodec_testkit::check_decode_error_envelope(RawDecoderConfig::new(), b"not a raw file")
        .expect("check_decode_error_envelope");
    zencodec_testkit::check_decode_truncation_series(RawDecoderConfig::new(), &dng)
        .expect("check_decode_truncation_series");
    zencodec_testkit::check_incremental_capability_honesty(RawDecoderConfig::new(), &dng)
        .expect("check_incremental_capability_honesty");
    zencodec_testkit::check_incremental_contract(RawDecoderConfig::new(), &dng)
        .expect("check_incremental_contract");

    // 2. Explicit 0-LSB pixel parity: decode() == RawDecoder::decode() == push_decoder() == chunked RawIncremental
    struct CollectSink {
        w: u32,
        h: u32,
        fmt: Option<PixelFormat>,
        bytes: Vec<u8>,
        scratch: Vec<u8>,
    }
    impl DecodeRowSink for CollectSink {
        fn begin(&mut self, w: u32, h: u32, format: PixelFormat) -> Result<(), SinkError> {
            self.w = w;
            self.h = h;
            self.fmt = Some(format);
            self.bytes.clear();
            Ok(())
        }
        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            format: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let stride = self.w as usize * format.bytes_per_pixel();
            self.scratch.resize(stride * strip.height as usize, 0);
            PixelViewMut::from_bytes(&mut self.scratch, self.w, strip.height, format.clone())
                .map_err(|e| Box::new(e) as SinkError)
        }
        fn push_rows(&mut self, _meta: BatchMeta, rows: PixelView<'_>) -> Result<(), SinkError> {
            for row in rows.rows() {
                self.bytes.extend_from_slice(row);
            }
            Ok(())
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
    }

    for (hint, mode, preferred) in [
        (
            OrientationHint::Correct,
            OutputMode::Develop,
            &[PixelFormat::RGB16_SRGB][..],
        ),
        (
            OrientationHint::Preserve,
            OutputMode::DevelopU8,
            &[PixelFormat::RGB8_SRGB][..],
        ),
        (
            OrientationHint::Correct,
            OutputMode::Linear,
            &[PixelFormat::RGBF32_LINEAR][..],
        ),
    ] {
        let cfg = RawDecodeConfig::new()
            .with_output(mode)
            .with_orientation(matches!(hint, OrientationHint::Correct));
        let direct = decode(&dng, &cfg, None).expect("direct decode");

        let one_shot = RawDecoderConfig::from_config(RawDecodeConfig::new().with_output(mode))
            .job()
            .with_orientation(hint)
            .decoder(Cow::Borrowed(&dng), preferred)
            .expect("decoder")
            .decode()
            .expect("one-shot decode");

        let mut push_sink = CollectSink {
            w: 0,
            h: 0,
            fmt: None,
            bytes: Vec::new(),
            scratch: Vec::new(),
        };
        let push_info = RawDecoderConfig::from_config(RawDecodeConfig::new().with_output(mode))
            .job()
            .with_orientation(hint)
            .push_decoder(Cow::Borrowed(&dng), &mut push_sink, preferred)
            .expect("push_decoder");

        // Chunked incremental decode (128-byte chunks)
        let mut inc = RawDecoderConfig::from_config(RawDecodeConfig::new().with_output(mode))
            .job()
            .with_orientation(hint)
            .dyn_incremental_decoder(preferred)
            .expect("dyn_incremental_decoder");
        let mut inc_sink = CollectSink {
            w: 0,
            h: 0,
            fmt: None,
            bytes: Vec::new(),
            scratch: Vec::new(),
        };
        let mut filled = 128usize.min(dng.len());
        loop {
            let total_len = if filled == dng.len() {
                Some(dng.len() as u64)
            } else {
                None
            };
            let input = Input::new(0, &dng[..filled]).with_total_len_opt(total_len);
            let p = inc
                .step(input, &mut inc_sink, None)
                .expect("incremental step");
            match p.event {
                Event::Done(_) => break,
                Event::Need => {
                    assert!(
                        filled < dng.len(),
                        "incremental requested more bytes past EOF"
                    );
                    filled = (filled + 128).min(dng.len());
                }
                _ => {}
            }
        }

        let view_bytes = |v: PixelView<'_>| -> Vec<u8> {
            let mut out = Vec::with_capacity(v.tight_byte_len());
            for row in v.rows() {
                out.extend_from_slice(row);
            }
            out
        };
        let b_direct = view_bytes(direct.pixels().as_view());
        let b_oneshot = view_bytes(one_shot.pixels());
        assert_eq!(
            (direct.info().width(), direct.info().height()),
            (push_info.width, push_info.height)
        );
        assert_eq!(b_direct, b_oneshot, "0-LSB parity: direct vs RawDecoder");
        assert_eq!(
            b_direct, push_sink.bytes,
            "0-LSB parity: direct vs push_decoder"
        );
        assert_eq!(
            b_direct, inc_sink.bytes,
            "0-LSB parity: direct vs RawIncremental"
        );
    }
}

#[cfg(feature = "inventory")]
#[test]
fn zencodec_testkit_inventory_conformance() {
    use zencodec::decode::{DecodeJob, DecoderConfig};
    use zenraw::RawDecoderConfig;

    let (w, h) = (32u32, 24u32);
    let strip = make_gradient_bayer_strip(w, h);
    let dng = build_calibrated_dng(w, h, &strip, vec![]);

    zencodec_testkit::check_inventory(RawDecoderConfig::new(), &dng).expect("check_inventory");
    zencodec_testkit::check_inventory_dispatch(RawDecoderConfig::new(), &dng)
        .expect("check_inventory_dispatch");
    zencodec_testkit::check_inventory_input_limit(RawDecoderConfig::new(), &dng)
        .expect("check_inventory_input_limit");

    // Pre-cancelled pulse must be respected cleanly (never swallowed)
    struct AlwaysCancelled;
    impl enough::Stop for AlwaysCancelled {
        fn check(&self) -> Result<(), enough::StopReason> {
            Err(enough::StopReason::Cancelled)
        }
    }
    let pulse =
        how_far::SharedPulse::new(how_far::WithStop::new(&how_far::NoPulse, AlwaysCancelled));
    let err = RawDecoderConfig::new()
        .job()
        .with_pulse(pulse)
        .inventory(&dng)
        .expect_err("cancelled inventory must fail with Stopped");
    assert!(
        matches!(
            zencodec::errors::CategorizedError::category(err.error()),
            zencodec::errors::ErrorCategory::Stopped(enough::StopReason::Cancelled)
        ),
        "expected Stopped(Cancelled), got {:?}",
        zencodec::errors::CategorizedError::category(err.error())
    );
}

#[cfg(feature = "zencodec")]
#[test]
fn adapter_preflight_respects_crop_and_configured_input_limit() {
    use std::borrow::Cow;
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
    use zencodec::{ErrorCategory, ResourceLimits};
    use zenraw::RawDecoderConfig;

    let (w, h) = (48, 32);
    let dng = build_calibrated_dng(
        w,
        h,
        &make_gradient_bayer_strip(w, h),
        vec![longs(0xC68D, &[2, 2, h - 2, w - 2])],
    );
    let cfg = RawDecoderConfig::from_config(RawDecodeConfig::new().with_crop(false));
    let job = cfg.clone().job();
    let info = job.probe(&dng).unwrap();
    assert_eq!((info.width, info.height), (w, h));
    let output_info = job.output_info(&dng).unwrap();
    assert_eq!((output_info.width, output_info.height), (w, h));
    let decoded = job
        .decoder(Cow::Borrowed(&dng), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!(
        (decoded.pixels().width(), decoded.pixels().height()),
        (w, h)
    );

    let job_limits = ResourceLimits::none().with_max_input_bytes(dng.len() as u64 + 1);
    let cfg = RawDecoderConfig::from_config(
        RawDecodeConfig::new().with_max_input_bytes(dng.len() as u64 - 1),
    );
    let job = cfg.job().with_limits(job_limits);
    for err in [
        job.probe(&dng).unwrap_err(),
        job.output_info(&dng).unwrap_err(),
        job.decoder(Cow::Borrowed(&dng), &[])
            .err()
            .expect("input limit"),
    ] {
        assert!(matches!(err.error().category(), ErrorCategory::Resource(_)));
    }
}

#[test]
fn how_far_really_cancellation_latency_under_20ms() {
    use how_far::{Complete, Total, Unstoppable};
    use how_far_along::{Phase, PulseTree};
    use how_far_really::diagnostics::{DiagnosticPulse, Options};
    use how_far_really::profile::{Profiler, StdClock};

    // Realistic 1 MP (1024x1024) synthetic Bayer DNG
    let (w, h) = (1024u32, 1024u32);
    let strip = make_gradient_bayer_strip(w, h);
    let dng = build_calibrated_dng(w, h, &strip, vec![]);

    let cases: [(&str, RawDecodeConfig); 3] = [
        (
            "bayer_rcd",
            RawDecodeConfig::new().with_demosaic(DemosaicMethod::Rcd),
        ),
        (
            "bayer_mlri_denoise_hl",
            RawDecodeConfig::new()
                .with_demosaic(DemosaicMethod::Mlri)
                .with_highlight_mode(HighlightMode::Reconstruct)
                .with_denoise(DenoiseConfig::default().with_chroma_strength(1.0)),
        ),
        (
            "bayer_bilinear",
            RawDecodeConfig::new().with_demosaic(DemosaicMethod::Bilinear),
        ),
    ];

    for (name, cfg) in cases {
        let profiler = Profiler::new(StdClock::new(), 256);
        let pulse = DiagnosticPulse::new(
            PulseTree::new(Phase::new(name, Total::Exact(1)), Unstoppable),
            &profiler,
        );
        let observer = pulse.observer();
        let res = decode(&dng, &cfg, Some(&pulse));
        assert!(res.is_ok(), "{name} decode failed: {:?}", res.err());
        let _ = pulse.complete(Ok::<(), enough::StopReason>(()));
        profiler.operation_returned();
        let trace = profiler.snapshot().with_progress(observer.snapshot());
        let max_gap_ms = trace
            .spans
            .iter()
            .map(|s| s.stats.max_check_gap.as_secs_f64() * 1000.0)
            .fold(0.0f64, f64::max);
        let total_checks: u64 = trace.spans.iter().map(|s| s.stats.checks).sum();
        let findings = trace.diagnose(&Options::default());
        eprintln!(
            "how-far-really [{name}]: 1MP checks={total_checks}, max_check_gap={max_gap_ms:.2}ms, incidents={}, findings={}",
            trace.incidents.len(),
            findings.len()
        );
        for f in &findings {
            eprintln!("  finding: {f}");
        }
        assert!(
            trace.incidents.is_empty(),
            "{name} reported how-far protocol incidents: {:?}",
            trace.incidents
        );
        assert!(
            max_gap_ms <= 20.0,
            "{name} max checkpoint gap {max_gap_ms:.2}ms exceeded 20ms cancellation budget"
        );
    }

    // Also audit 1 MP X-Trans (6x6 CFA) under both directional RCD and 2-pass MLRI!
    let xtrans_cfa = CfaPattern::new(
        6,
        6,
        vec![
            1, 2, 1, 1, 0, 1, 0, 1, 0, 2, 1, 2, 1, 2, 1, 1, 0, 1, 1, 0, 1, 1, 2, 1, 2, 1, 2, 0, 1,
            0, 1, 0, 1, 1, 2, 1,
        ],
    )
    .unwrap();
    let mut xtrans_raw =
        zenraw::parse_raw(&dng, &DecodeLimits::default(), None).expect("parse template DNG");
    xtrans_raw.metadata.sensor_layout = SensorLayout::XTrans;
    xtrans_raw.metadata.cfa = Some(xtrans_cfa);

    for (name, method) in [
        ("xtrans_directional", DemosaicMethod::Rcd),
        ("xtrans_multipass", DemosaicMethod::Mlri),
    ] {
        let profiler = Profiler::new(StdClock::new(), 256);
        let pulse = DiagnosticPulse::new(
            PulseTree::new(Phase::new(name, Total::Exact(1)), Unstoppable),
            &profiler,
        );
        let observer = pulse.observer();
        let dev_cfg = zenraw::DevelopConfig::new().with_demosaic(method);
        let res = zenraw_develop::develop(&xtrans_raw, &dev_cfg, Some(&pulse));
        assert!(res.is_ok(), "{name} develop failed: {:?}", res.err());
        let _ = pulse.complete(Ok::<(), enough::StopReason>(()));
        profiler.operation_returned();
        let trace = profiler.snapshot().with_progress(observer.snapshot());
        let max_gap_ms = trace
            .spans
            .iter()
            .map(|s| s.stats.max_check_gap.as_secs_f64() * 1000.0)
            .fold(0.0f64, f64::max);
        let total_checks: u64 = trace.spans.iter().map(|s| s.stats.checks).sum();
        eprintln!(
            "how-far-really [{name}]: 1MP checks={total_checks}, max_check_gap={max_gap_ms:.2}ms, incidents={}",
            trace.incidents.len()
        );
        assert!(
            trace.incidents.is_empty(),
            "{name} reported how-far protocol incidents: {:?}",
            trace.incidents
        );
        assert!(
            max_gap_ms <= 20.0,
            "{name} max checkpoint gap {max_gap_ms:.2}ms exceeded 20ms cancellation budget"
        );
    }
}

#[test]
fn synthetic_multi_format_containers_and_error_taxonomy() {
    use enough::AsStopReason;
    use zenraw::{RawError, RawLimitKind};

    let (w, h) = (16u32, 16u32);
    let strip = make_gradient_bayer_strip(w, h);

    // 1. Synthetic Nikon NEF (uncompressed 16-bit Bayer)
    let nef = build_tiff(
        vec![
            dng_builder::long(0x00FE, 0),
            dng_builder::long(0x0100, w),
            dng_builder::long(0x0101, h),
            dng_builder::short(0x0102, 16),
            dng_builder::short(0x0103, 1),
            dng_builder::short(0x0106, 32803),
            dng_builder::ascii(0x010F, "NIKON CORPORATION"),
            dng_builder::ascii(0x0110, "NIKON D700"),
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
    assert_eq!(zenraw::classify(&nef), FileFormat::Nef);
    let nef_out = decode(&nef, &RawDecodeConfig::new(), None).expect("decode synthetic NEF");
    assert_eq!((nef_out.info().width(), nef_out.info().height()), (w, h));

    // 2. Synthetic Olympus ORF (`IIRO` magic, uncompressed 16-bit Bayer)
    let mut orf = build_tiff(
        vec![
            dng_builder::long(0x00FE, 0),
            dng_builder::long(0x0100, w),
            dng_builder::long(0x0101, h),
            dng_builder::short(0x0102, 16),
            dng_builder::short(0x0103, 1),
            dng_builder::short(0x0106, 32803),
            dng_builder::ascii(0x010F, "OLYMPUS IMAGING CORP."),
            dng_builder::ascii(0x0110, "E-M1"),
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
    orf[2] = b'R';
    orf[3] = b'O';
    assert_eq!(zenraw::classify(&orf), FileFormat::Orf);
    let orf_info = zenraw::probe(&orf, None).expect("probe synthetic ORF");
    assert_eq!((orf_info.width(), orf_info.height()), (w, h));

    // 3. Synthetic Fujifilm RAF container (header + embedded JPEG + CFA header + 16-bit LE Bayer)
    let mut raf = Vec::new();
    raf.extend_from_slice(b"FUJIFILMCCD-RAW ");
    raf.extend_from_slice(b"0201"); // format version
    raf.extend_from_slice(b"FF123456"); // camera ID
    let mut cam_name = [0u8; 32];
    cam_name[..6].copy_from_slice(b"X-Test");
    raf.extend_from_slice(&cam_name);
    raf.extend_from_slice(b"0100"); // directory version
    raf.extend_from_slice(&[0u8; 20]); // reserved -> offset 84
    let fake_jpg = [0xFFu8, 0xD8, 0xFF, 0xD9];
    let jpg_off = 160u32;
    let jpg_len = fake_jpg.len() as u32;
    // CFA header at offset 164: 4-byte count (2 tags) + tag 0x0100 (raw size H,W) + tag 0x0131 (CFA)
    let mut cfa_hdr = Vec::new();
    cfa_hdr.extend_from_slice(&2u32.to_be_bytes());
    // Tag 0x0100: sensor height (u16 BE), width (u16 BE)
    cfa_hdr.extend_from_slice(&0x0100u16.to_be_bytes());
    cfa_hdr.extend_from_slice(&4u16.to_be_bytes());
    cfa_hdr.extend_from_slice(&(h as u16).to_be_bytes());
    cfa_hdr.extend_from_slice(&(w as u16).to_be_bytes());
    // Tag 0x0131: 2x2 Bayer pattern (reversed order as stored in RAF)
    cfa_hdr.extend_from_slice(&0x0131u16.to_be_bytes());
    cfa_hdr.extend_from_slice(&4u16.to_be_bytes());
    cfa_hdr.extend_from_slice(&[2, 1, 1, 0]);
    let cfa_hdr_off = jpg_off + jpg_len;
    let cfa_hdr_len = cfa_hdr.len() as u32;
    let cfa_data_off = cfa_hdr_off + cfa_hdr_len;
    let cfa_data_len = strip.len() as u32;
    raf.extend_from_slice(&jpg_off.to_be_bytes());
    raf.extend_from_slice(&jpg_len.to_be_bytes());
    raf.extend_from_slice(&cfa_hdr_off.to_be_bytes());
    raf.extend_from_slice(&cfa_hdr_len.to_be_bytes());
    raf.extend_from_slice(&cfa_data_off.to_be_bytes());
    raf.extend_from_slice(&cfa_data_len.to_be_bytes());
    raf.resize(jpg_off as usize, 0);
    raf.extend_from_slice(&fake_jpg);
    raf.extend_from_slice(&cfa_hdr);
    raf.extend_from_slice(&strip);

    assert_eq!(zenraw::classify(&raf), FileFormat::Raf);
    let raf_out = decode(&raf, &RawDecodeConfig::new(), None).expect("decode synthetic RAF");
    assert_eq!((raf_out.info().width(), raf_out.info().height()), (w, h));

    #[cfg(feature = "inventory")]
    {
        use zencodec::decode::{DecodeJob, DecoderConfig};
        for blob in [&nef, &orf, &raf] {
            let inv = zenraw::RawDecoderConfig::new()
                .job()
                .inventory(blob)
                .expect("inventory on multi-format blob");
            inv.validate().expect("validate multi-format inventory");
            assert_eq!(inv.input_len(), blob.len() as u64);
        }
    }

    // 4. Error taxonomy, Display, AsStopReason, and CategorizedError mappings
    let errs: Vec<RawError> = vec![
        RawError::Malformed("bad".into()),
        RawError::UnexpectedEof("eof".into()),
        RawError::UnsupportedType("type".into()),
        RawError::UnsupportedFeature("feat".into()),
        RawError::InvalidParameters("params".into()),
        RawError::InvalidBuffer("buf".into()),
        RawError::LimitExceeded(RawLimitKind::Width, "w".into()),
        RawError::LimitExceeded(RawLimitKind::Height, "h".into()),
        RawError::LimitExceeded(RawLimitKind::Pixels, "p".into()),
        RawError::LimitExceeded(RawLimitKind::Memory, "m".into()),
        RawError::LimitExceeded(RawLimitKind::InputSize, "i".into()),
        RawError::OutOfMemory("oom".into()),
        RawError::Io("io".into()),
        RawError::Stopped(enough::StopReason::Cancelled),
        RawError::Stopped(enough::StopReason::TimedOut),
        RawError::from(zenpixels::BufferError::AllocationFailed),
    ];
    for e in &errs {
        assert!(!e.to_string().is_empty());
        let expected_stop = matches!(e, RawError::Stopped(_));
        assert_eq!(e.as_stop_reason().is_some(), expected_stop);
        #[cfg(feature = "zencodec")]
        {
            let _ = zencodec::errors::CategorizedError::category(e);
        }
    }
}

#[test]
fn unfinished_panasonic_and_packbits_paths_return_unsupported() {
    use zenraw::RawError;

    let dimensions = || {
        vec![
            dng_builder::long(0x0100, 16),
            dng_builder::long(0x0101, 16),
            dng_builder::short(0x0102, 12),
            dng_builder::short(0x0106, 32803),
            dng_builder::long(0x0111, 0),
            dng_builder::long(0x0116, 16),
            dng_builder::long(0x0117, 384),
        ]
    };
    let pixels = [0; 384];

    let mut rw2 = dimensions();
    rw2.push(dng_builder::short(0x002D, 5));
    let mut rw2 = build_tiff(rw2, &pixels, 0x0111);
    rw2[2..4].copy_from_slice(&[0x55, 0x00]);
    let limits = zenraw::DecodeLimits::default();
    let error = zenraw::parse_raw(&rw2, &limits, None).expect_err("RW2 V5");
    assert!(
        matches!(error.error(), RawError::UnsupportedFeature(msg) if msg.contains("RawFormat 5"))
    );

    for (make, model, expected) in [
        ("PENTAX", "PackBits fixture", "Pentax PEF PackBits"),
        ("Leaf", "PackBits fixture", "TIFF-EP PackBits"),
    ] {
        let mut entries = dimensions();
        entries.extend([
            dng_builder::ascii(0x010F, make),
            dng_builder::ascii(0x0110, model),
            dng_builder::short(0x0103, 32773),
        ]);
        let image = build_tiff(entries, &pixels, 0x0111);
        let error = zenraw::parse_raw(&image, &limits, None).expect_err(expected);
        assert!(matches!(error.error(), RawError::UnsupportedFeature(msg) if msg == expected));
    }
}

#[test]
fn unfinished_dng_development_paths_return_unsupported() {
    use zenraw::RawError;

    let (w, h) = (16, 16);
    let strip = make_gradient_bayer_strip(w, h);
    let mut opcode = Vec::new();
    for word in [1u32, 6, 0x0103_0000, 0, 16, 1, 1, h - 1, w - 1] {
        opcode.extend_from_slice(&word.to_be_bytes());
    }
    let trim_bounds = build_calibrated_dng(w, h, &strip, vec![undef_bytes(0xC741, &opcode)]);
    let error = decode(&trim_bounds, &RawDecodeConfig::new(), None).expect_err("TrimBounds");
    assert!(
        matches!(error.error(), RawError::UnsupportedFeature(msg) if msg.contains("TrimBounds"))
    );

    let map = Entry {
        tag: 0xC6FB,
        kind: 11,
        count: 6,
        value: [0.0f32, 1.0, 1.0, 0.0, 1.0, 1.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect(),
    };
    let second_map = build_calibrated_dng(w, h, &strip, vec![longs(0xC6F9, &[1, 2, 1]), map]);
    let error = decode(&second_map, &RawDecodeConfig::new(), None).expect_err("second HueSat map");
    assert!(
        matches!(error.error(), RawError::UnsupportedFeature(msg) if msg.contains("hue/saturation map"))
    );
}
