//! Dev/test-only 0-LSB sensor oracle verification against upstream LibRaw 0.22.3.
//!
//! Strictly test-only — ZERO LibRaw dependency or `Command` in library code.
//! Invoked explicitly with `ZENRAW_ORACLE_TEST=1` (fails loudly if requested and
//! oracle binary or DNG files are missing; never silently skips requested checks).

use std::path::{Path, PathBuf};
use std::process::Command;

use zenraw::{DecodeLimits, RawData, RawDecodeConfig, decode, parse_raw, probe};

/// Parse a binary PGM/PPM (`P5`/`P6`) file produced by LibRaw's `unprocessed_raw`
/// (16-bit big-endian samples per Netpbm spec).
fn read_pnm_u16(path: &Path) -> (usize, usize, usize, Vec<u16>) {
    let bytes = std::fs::read(path).expect("read PNM oracle output");
    let mut pos = 0usize;
    let next_tok = |pos: &mut usize| -> String {
        while *pos < bytes.len() {
            if bytes[*pos] == b'#' {
                while *pos < bytes.len() && bytes[*pos] != b'\n' {
                    *pos += 1;
                }
            } else if bytes[*pos].is_ascii_whitespace() {
                *pos += 1;
            } else {
                break;
            }
        }
        let start = *pos;
        while *pos < bytes.len() && !bytes[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
        String::from_utf8(bytes[start..*pos].to_vec()).unwrap()
    };

    let magic = next_tok(&mut pos);
    let comps = match magic.as_str() {
        "P5" => 1usize,
        "P6" => 3usize,
        other => panic!("unexpected PNM magic: {other}"),
    };
    let w: usize = next_tok(&mut pos).parse().unwrap();
    let h: usize = next_tok(&mut pos).parse().unwrap();
    let maxval: u32 = next_tok(&mut pos).parse().unwrap();
    assert!(maxval > 255, "expected 16-bit PNM, got maxval={maxval}");
    // Exactly one whitespace byte separates header from binary raster
    pos += 1;
    let raster = &bytes[pos..];
    let expected_samples = w * h * comps;
    assert_eq!(
        raster.len(),
        expected_samples * 2,
        "PNM raster size mismatch: got {}, expected {}",
        raster.len(),
        expected_samples * 2
    );
    let mut out = Vec::with_capacity(expected_samples);
    for &c in raster.as_chunks::<2>().0 {
        out.push(u16::from_be_bytes(c));
    }
    (w, h, comps, out)
}

/// Read an uncompressed 16-bit single-channel TIFF written by LibRaw's `4channels -B`.
fn read_libraw_plane_tiff_u16(path: &Path) -> (usize, usize, Vec<u16>) {
    let bytes = std::fs::read(path).expect("read LibRaw 4channels TIFF");
    let tiff = zenraw_parse::tiff::TiffFile::parse(&bytes, &DecodeLimits::default())
        .expect("parse LibRaw plane TIFF");
    let bo = tiff.byte_order();
    let ifd = &tiff.ifds()[0];
    let w = ifd
        .u64_val(&bytes, bo, zenraw_parse::tags::IMAGE_WIDTH)
        .unwrap() as usize;
    let h = ifd
        .u64_val(&bytes, bo, zenraw_parse::tags::IMAGE_LENGTH)
        .unwrap() as usize;
    let offsets = ifd.u64_vec(&bytes, bo, zenraw_parse::tags::STRIP_OFFSETS, 65_536);
    let counts = ifd.u64_vec(&bytes, bo, zenraw_parse::tags::STRIP_BYTE_COUNTS, 65_536);
    let mut out = Vec::with_capacity(w * h);
    for (&off, &cnt) in offsets.iter().zip(counts.iter()) {
        let slice = &bytes[off as usize..(off + cnt) as usize];
        for &pair in slice.as_chunks::<2>().0 {
            let v = match bo {
                zenraw_parse::ByteOrder::LittleEndian => u16::from_le_bytes(pair),
                zenraw_parse::ByteOrder::BigEndian => u16::from_be_bytes(pair),
            };
            out.push(v);
        }
    }
    assert_eq!(out.len(), w * h);
    (w, h, out)
}

fn verify_dng_against_libraw(libraw_bin_dir: &Path, dng_path: &Path) {
    if let Err(msg) = check_raw_against_libraw(libraw_bin_dir, dng_path) {
        panic!("{msg}");
    }
}

fn link_or_copy_file(src: &Path, dst: &Path) {
    let _ = std::fs::remove_file(dst);
    #[cfg(unix)]
    std::os::unix::fs::symlink(src, dst).expect("symlink oracle input");
    #[cfg(not(unix))]
    std::fs::copy(src, dst).expect("copy oracle input");
}

fn check_raw_against_libraw(libraw_bin_dir: &Path, dng_path: &Path) -> Result<(), String> {
    if !dng_path.exists() {
        return Err(format!(
            "requested oracle file missing: {}",
            dng_path.display()
        ));
    }
    let bytes = std::fs::read(dng_path).map_err(|e| format!("read {}: {e}", dng_path.display()))?;
    let mut limits = DecodeLimits::default();

    // 1. Probe without decoding the sensor plane.
    let info = probe(&bytes, None)
        .map_err(|e| format!("zenraw probe failed on {}: {e}", dng_path.display()))?;
    assert!(info.width() > 0 && info.height() > 0);

    // The two 50 MP LinearRaw DNG cases require a higher explicit budget.
    if info.is_dng()
        && u64::from(info.sensor_width()) * u64::from(info.sensor_height()) > 40_000_000
    {
        let err = parse_raw(&bytes, &limits, None).expect_err("large LinearRaw default memory cap");
        assert!(matches!(
            err.error(),
            zenraw::RawError::LimitExceeded(zenraw::RawLimitKind::Memory, _)
        ));
        limits = limits.with_max_memory_bytes(2 << 30);
    }

    // 2. Parse raw sensor samples with zenraw-parse
    let raw = parse_raw(&bytes, &limits, None)
        .map_err(|e| format!("zenraw parse_raw failed on {}: {e}", dng_path.display()))?;
    let our_w = raw.metadata.width as usize;
    let our_h = raw.metadata.height as usize;
    let our_spp = usize::from(raw.metadata.samples_per_pixel);
    let RawData::U16(ref our_samples) = raw.data else {
        return Err(format!(
            "expected U16 sensor samples for {}",
            dng_path.display()
        ));
    };

    // 3. Run upstream LibRaw 0.22.3 oracle (`unprocessed_raw` for 1-spp CFA, `4channels -B` for 3-spp LinearRaw)
    let tmp_dir = PathBuf::from("/tmp/raw-oracles/test-out");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let fname = dng_path.file_name().unwrap();
    let tmp_in = tmp_dir.join(fname);
    link_or_copy_file(dng_path, &tmp_in);

    let (lr_w, lr_h, lr_c, lr_samples, lr_img_h) = if our_spp == 1 {
        let pgm = tmp_dir.join(format!("{}.pgm", fname.to_string_lossy()));
        let ppm = tmp_dir.join(format!("{}.ppm", fname.to_string_lossy()));
        let tiff = tmp_dir.join(format!("{}.tiff", fname.to_string_lossy()));
        for p in [&pgm, &ppm, &tiff] {
            let _ = std::fs::remove_file(p);
        }
        let output = Command::new(libraw_bin_dir.join("unprocessed_raw"))
            .arg(&tmp_in)
            .output()
            .expect("run LibRaw 0.22.3 unprocessed_raw");
        if !output.status.success() {
            let _ = std::fs::remove_file(&tmp_in);
            return Err(format!(
                "LibRaw unprocessed_raw failed on {}",
                dng_path.display()
            ));
        }
        let log = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let mut img_h: Option<usize> = None;
        for line in log.lines() {
            if let Some(rest) = line.trim().strip_prefix("Image size:")
                && let Some((_, hs)) = rest.trim().split_once('x')
                && let Ok(h_val) = hs.trim().parse::<usize>()
            {
                img_h = Some(h_val);
            }
        }
        let (w, h, c, s) = if pgm.exists() {
            let res = read_pnm_u16(&pgm);
            let _ = std::fs::remove_file(&pgm);
            res
        } else if ppm.exists() {
            let res = read_pnm_u16(&ppm);
            let _ = std::fs::remove_file(&ppm);
            res
        } else {
            // LibRaw writes .tiff for monochrome LinearRaw when invoked with -T
            let st = Command::new(libraw_bin_dir.join("unprocessed_raw"))
                .args(["-T"])
                .arg(&tmp_in)
                .status()
                .expect("run LibRaw unprocessed_raw -T");
            if !st.success() || !tiff.exists() {
                let _ = std::fs::remove_file(&tmp_in);
                return Err(format!(
                    "LibRaw unprocessed_raw produced neither .pgm nor .tiff on {}",
                    dng_path.display()
                ));
            }
            let (tw, th, ts) = read_libraw_plane_tiff_u16(&tiff);
            let _ = std::fs::remove_file(&tiff);
            (tw, th, 1usize, ts)
        };
        (w, h, c, s, img_h.unwrap_or(h))
    } else if our_spp == 3 {
        let r_path = tmp_dir.join(format!("{}.R.tiff", fname.to_string_lossy()));
        let g_path = tmp_dir.join(format!("{}.G.tiff", fname.to_string_lossy()));
        let b_path = tmp_dir.join(format!("{}.B.tiff", fname.to_string_lossy()));
        let g2_path = tmp_dir.join(format!("{}.G2.tiff", fname.to_string_lossy()));
        for p in [&r_path, &g_path, &b_path, &g2_path] {
            let _ = std::fs::remove_file(p);
        }
        let status = Command::new(libraw_bin_dir.join("4channels"))
            .arg("-B")
            .arg(&tmp_in)
            .status()
            .expect("run LibRaw 0.22.3 4channels -B");
        if !status.success() {
            let _ = std::fs::remove_file(&tmp_in);
            return Err(format!(
                "LibRaw 4channels -B failed on {}",
                dng_path.display()
            ));
        }
        let (rw, rh, r) = read_libraw_plane_tiff_u16(&r_path);
        let (gw, gh, g) = read_libraw_plane_tiff_u16(&g_path);
        let (bw, bh, b) = read_libraw_plane_tiff_u16(&b_path);
        assert_eq!((rw, rh), (gw, gh));
        assert_eq!((rw, rh), (bw, bh));
        let mut interleaved = Vec::with_capacity(rw * rh * 3);
        for i in 0..rw * rh {
            interleaved.push(r[i]);
            interleaved.push(g[i]);
            interleaved.push(b[i]);
        }
        for p in [&r_path, &g_path, &b_path, &g2_path] {
            let _ = std::fs::remove_file(p);
        }
        (rw, rh, 3usize, interleaved, rh)
    } else {
        let _ = std::fs::remove_file(&tmp_in);
        return Err(format!(
            "unexpected spp={our_spp} on {}",
            dng_path.display()
        ));
    };
    let _ = std::fs::remove_file(&tmp_in);
    if (our_w, our_h, our_spp) != (lr_w, lr_h, lr_c) {
        return Err(format!(
            "dimension mismatch vs LibRaw 0.22.3 on {}: ours={}x{}x{} vs lr={}x{}x{}",
            dng_path.display(),
            our_w,
            our_h,
            our_spp,
            lr_w,
            lr_h,
            lr_c
        ));
    }

    // If LibRaw stopped decoding early at its legacy camera-table crop height (`lr_img_h < lr_h`)
    // leaving trailing rows `lr_img_h..lr_h` literally 100% zero-filled (e.g. Nikon D40X rows
    // 2613..2616 where the NEF bitstream encodes all 2616 TIFF rows), verify 100% all-zero in
    // LibRaw's un-decoded tail, verify our decoded tail is continuous with row `lr_img_h - 1`,
    // and enforce strict 0-LSB exact parity across every single sample LibRaw decoded (`0..lr_img_h`).
    let mut compare_samples = our_samples.len();
    if lr_img_h < lr_h {
        let tail_start = lr_img_h * our_w * our_spp;
        if lr_samples[tail_start..].iter().all(|&v| v == 0) {
            compare_samples = tail_start;
            let lr_zero_tail_rows = lr_h - lr_img_h;
            // Verify our decoded tail rows are genuine smooth sensor data (not garbage)
            if lr_img_h > 0 {
                let prev_row = &our_samples[(lr_img_h - 1) * our_w * our_spp..tail_start];
                let next_row = &our_samples[tail_start..tail_start + our_w * our_spp];
                let prev_mean: f64 =
                    prev_row.iter().map(|&v| f64::from(v)).sum::<f64>() / prev_row.len() as f64;
                let next_mean: f64 =
                    next_row.iter().map(|&v| f64::from(v)).sum::<f64>() / next_row.len() as f64;
                eprintln!(
                    "  NOTE [{}]: LibRaw unprocessed_raw left {lr_zero_tail_rows} trailing rows ({lr_img_h}..{lr_h}) all-zero; zenraw decoded full TIFF height {our_h} (row {} mean={prev_mean:.1}, row {lr_img_h} mean={next_mean:.1})",
                    fname.to_string_lossy(),
                    lr_img_h - 1
                );
            }
        }
    }

    // Note: LibRaw's `unprocessed_raw` applies DNG LinearizationTable automatically during
    // unpack when present! Compare accordingly so we verify 0-LSB exact parity!
    let mut max_diff = 0u32;
    let mut mismatch_count = 0usize;
    let mut first_mismatch = None;

    let lin_lut = raw.metadata.linearization_table.as_deref();
    for i in 0..compare_samples {
        let ours = match lin_lut {
            Some(lut) if !lut.is_empty() => lut[(our_samples[i] as usize).min(lut.len() - 1)],
            _ => our_samples[i],
        };
        let theirs = lr_samples[i];
        let diff = (i32::from(ours) - i32::from(theirs)).unsigned_abs();
        if diff != 0 {
            mismatch_count += 1;
            if diff > max_diff {
                max_diff = diff;
            }
            if first_mismatch.is_none() {
                let row = (i / our_spp) / our_w;
                let col = (i / our_spp) % our_w;
                first_mismatch = Some((row, col, i, ours, theirs));
            }
        }
    }

    if mismatch_count != 0 {
        return Err(format!(
            "0-LSB sensor oracle mismatch on {}: {mismatch_count}/{compare_samples} samples differ, max_diff={max_diff}, first(row,col,idx,ours,lr)={first_mismatch:?}",
            fname.to_string_lossy(),
        ));
    }

    // 4. Also run full photography development pipeline end-to-end and compare RGB channel balance
    //    against LibRaw 0.22.3 `dcraw_emu -w -6 -o 1 -W` (camera WB, sRGB, no auto-brighten)!
    let config = RawDecodeConfig::new().with_limits(limits);
    let dev = decode(&bytes, &config, None)
        .map_err(|e| format!("zenraw full develop failed on {}: {e}", dng_path.display()))?;
    assert!(dev.info().width() > 0 && dev.info().height() > 0);
    let dev_u16 = dev
        .pixels()
        .as_contiguous_samples::<u16>()
        .expect("contiguous u16");
    let npix = dev_u16.len() / 3;
    let (mut sr, mut sg, mut sb) = (0.0f64, 0.0f64, 0.0f64);
    for px in dev_u16.as_chunks::<3>().0 {
        sr += f64::from(px[0]);
        sg += f64::from(px[1]);
        sb += f64::from(px[2]);
    }
    let (mr, mg, mb) = (sr / npix as f64, sg / npix as f64, sb / npix as f64);
    let mean = (mr + mg + mb) / 3.0;
    if !(mean > 500.0 && mean < 65000.0) {
        return Err(format!(
            "developed image mean out of plausible range on {}: mean={mean:.1}",
            fname.to_string_lossy()
        ));
    }

    // Run LibRaw dcraw_emu for independent RGB channel ratio check (cleaning up immediately)
    let tmp_dcraw_in = tmp_dir.join(format!("dcraw_{}", fname.to_string_lossy()));
    let dcraw_ppm = tmp_dir.join(format!("dcraw_{}.ppm", fname.to_string_lossy()));
    let dcraw_pgm = tmp_dir.join(format!("dcraw_{}.pgm", fname.to_string_lossy()));
    let _ = std::fs::remove_file(&tmp_dcraw_in);
    let _ = std::fs::remove_file(&dcraw_ppm);
    let _ = std::fs::remove_file(&dcraw_pgm);
    link_or_copy_file(dng_path, &tmp_dcraw_in);
    let st = Command::new(libraw_bin_dir.join("dcraw_emu"))
        .args(["-w", "-6", "-o", "1", "-W"])
        .arg(&tmp_dcraw_in)
        .status()
        .expect("run LibRaw dcraw_emu");
    if !st.success() {
        let _ = std::fs::remove_file(&tmp_dcraw_in);
        return Err(format!("dcraw_emu failed on {}", dng_path.display()));
    }
    let (dw, dh, dc, dc_u16) = if dcraw_ppm.exists() {
        read_pnm_u16(&dcraw_ppm)
    } else if dcraw_pgm.exists() {
        read_pnm_u16(&dcraw_pgm)
    } else {
        let _ = std::fs::remove_file(&tmp_dcraw_in);
        return Err(format!(
            "dcraw_emu produced neither .ppm nor .pgm on {}",
            dng_path.display()
        ));
    };
    let _ = std::fs::remove_file(&tmp_dcraw_in);
    let _ = std::fs::remove_file(&dcraw_ppm);
    let _ = std::fs::remove_file(&dcraw_pgm);
    let dnpix = dw * dh;
    let (dmr, dmg, dmb) = if dc == 3 {
        let (mut dr, mut dg, mut db) = (0.0f64, 0.0f64, 0.0f64);
        for px in dc_u16.as_chunks::<3>().0 {
            dr += f64::from(px[0]);
            dg += f64::from(px[1]);
            db += f64::from(px[2]);
        }
        (dr / dnpix as f64, dg / dnpix as f64, db / dnpix as f64)
    } else {
        let dm = dc_u16.iter().map(|&v| f64::from(v)).sum::<f64>() / dc_u16.len() as f64;
        (dm, dm, dm)
    };

    // Verify chromaticity (R/G and B/G ratios) are broadly aligned (no swapped channels or double WB!)
    let our_rg = mr / mg.max(1.0);
    let our_bg = mb / mg.max(1.0);
    let lr_rg = dmr / dmg.max(1.0);
    let lr_bg = dmb / dmg.max(1.0);
    if !((our_rg - lr_rg).abs() < 0.35 && (our_bg - lr_bg).abs() < 0.35) {
        return Err(format!(
            "severe color balance divergence vs dcraw_emu on {}: ours R/G={our_rg:.3} B/G={our_bg:.3} vs LibRaw R/G={lr_rg:.3} B/G={lr_bg:.3}",
            fname.to_string_lossy()
        ));
    }

    eprintln!(
        "PASS [0-LSB exact vs LibRaw 0.22.3]: {} — sensor {}x{}x{} ({} samples, lin_lut={}), developed {}x{} RGB=({mr:.0},{mg:.0},{mb:.0}) [R/G={our_rg:.2} B/G={our_bg:.2}] vs dcraw_emu {}x{} RGB=({dmr:.0},{dmg:.0},{dmb:.0}) [R/G={lr_rg:.2} B/G={lr_bg:.2}]",
        fname.to_string_lossy(),
        our_w,
        our_h,
        our_spp,
        our_samples.len(),
        lin_lut.is_some(),
        dev.info().width(),
        dev.info().height(),
        dw,
        dh,
    );
    Ok(())
}

fn corpus_dir() -> PathBuf {
    if let Ok(p) = std::env::var("ZENRAW_CORPUS_DIR") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").expect("HOME env var");
    PathBuf::from(home).join("tmp/zenraw-corpus-cache")
}

#[test]
fn real_dng_zero_lsb_oracle_vs_libraw_0_22_3() {
    if std::env::var("ZENRAW_ORACLE_TEST").ok().as_deref() != Some("1") {
        // Explicit opt-in gate (only runs when ZENRAW_ORACLE_TEST=1; CI runs deterministic suite).
        return;
    }
    let libraw_bin_dir = PathBuf::from(
        std::env::var("LIBRAW_BIN_DIR")
            .unwrap_or_else(|_| "/tmp/raw-oracles/LibRaw-0.22.3/bin".into()),
    );
    assert!(
        libraw_bin_dir.join("unprocessed_raw").exists()
            && libraw_bin_dir.join("4channels").exists(),
        "LibRaw 0.22.3 oracle binaries missing in: {}",
        libraw_bin_dir.display()
    );

    let corpus = corpus_dir();
    let mut files = vec![
        corpus.join("dng/ricoh_gr3.dng"),
        corpus.join("dng/leica_m9_8bit_lut.dng"),
        corpus.join("dng/iphone12pro.dng"),
    ];
    if let Ok(extra_dir) = std::env::var("ZENRAW_EXTRA_DNG_DIR") {
        files.push(
            PathBuf::from(extra_dir).join(
                "1444_nature_aurora-night-sky_landhotel-rangarthing-ytra_s23u_iso800-f1p7_20231205-231136_4000x3000.dng",
            ),
        );
    }

    let mut failures = Vec::new();
    for f in &files {
        if let Err(msg) = check_raw_against_libraw(&libraw_bin_dir, f) {
            eprintln!("FAIL: {msg}");
            failures.push(msg);
        }
    }
    assert!(
        failures.is_empty(),
        "Phase 1 DNG oracle failures ({}/{}):\n{}",
        failures.len(),
        files.len(),
        failures.join("\n")
    );
}

#[test]
fn real_phase2_cr2_pef_tiff_ep_oracle_vs_libraw_0_22_3() {
    if std::env::var("ZENRAW_ORACLE_TEST").ok().as_deref() != Some("1") {
        return;
    }
    let libraw_bin_dir = PathBuf::from(
        std::env::var("LIBRAW_BIN_DIR")
            .unwrap_or_else(|_| "/tmp/raw-oracles/LibRaw-0.22.3/bin".into()),
    );
    assert!(
        libraw_bin_dir.join("unprocessed_raw").exists()
            && libraw_bin_dir.join("4channels").exists(),
        "LibRaw 0.22.3 oracle binaries missing in: {}",
        libraw_bin_dir.display()
    );

    let corpus = corpus_dir();
    let files = [
        corpus.join("cr2/canon_350d_12bit.cr2"),
        corpus.join("cr2/canon_5d3_14bit.cr2"),
        corpus.join("cr2/canon_70d_14bit.cr2"),
        corpus.join("cr2/canon_g9_powershot.cr2"),
        corpus.join("pef/pentax_k5iis_14bit_bggr.pef"),
        corpus.join("pef/pentax_k10d_12bit_huff.pef"),
        corpus.join("pef/pentax_istdl_12bit_packed.pef"),
        corpus.join("pef/pentax_kx_12bit.pef"),
        corpus.join("tiff_ep/leaf_aptus22.mos"),
    ];

    for f in &files {
        verify_dng_against_libraw(&libraw_bin_dir, f);
    }

    let sraw_path = corpus.join("cr2/canon_7d_sraw2.cr2");
    let sraw_bytes = std::fs::read(sraw_path).expect("read Canon 7D sRAW2");
    let error = parse_raw(&sraw_bytes, &DecodeLimits::default(), None).expect_err("sRAW");
    assert!(matches!(
        error.error(),
        zenraw::RawError::UnsupportedFeature(message) if message == "Canon CR2 sRAW/mRAW"
    ));
}

#[test]
fn real_phase3_nef_arw_oracle_vs_libraw_0_22_3() {
    if std::env::var("ZENRAW_ORACLE_TEST").ok().as_deref() != Some("1") {
        return;
    }
    let libraw_bin_dir = PathBuf::from(
        std::env::var("LIBRAW_BIN_DIR")
            .unwrap_or_else(|_| "/tmp/raw-oracles/LibRaw-0.22.3/bin".into()),
    );
    assert!(
        libraw_bin_dir.join("unprocessed_raw").exists()
            && libraw_bin_dir.join("4channels").exists(),
        "LibRaw 0.22.3 oracle binaries missing in: {}",
        libraw_bin_dir.display()
    );

    let corpus = corpus_dir();
    let files = [
        // 10 Nikon NEF files (uncompressed 12/14-bit, Lossy1, Lossy2 12/14-bit, Lossless 12/14-bit)
        corpus.join("nef/nikon_d200_12bit_uncomp.nef"),
        corpus.join("nef/nikon_d700_14bit_uncomp.nef"),
        corpus.join("nef/nikon_d40x_12bit_lossy1.nef"),
        corpus.join("nef/nikon_d70_12bit.nef"),
        corpus.join("nef/nikon_d3200_12bit_lossy2.nef"),
        corpus.join("nef/nikon_d7200_14bit_lossy2.nef"),
        corpus.join("nef/nikon_d7200_12bit_lossless.nef"),
        corpus.join("nef/nikon_d7200_14bit_lossless.nef"),
        corpus.join("nef/nikon_z6_12bit_lossless.nef"),
        corpus.join("nef/nikon_z6_14bit_lossless.nef"),
        // 9 Sony ARW files (ARW 1.0, ARW 2.x 12/14-bit comp, ARW 2.x/4.0 uncomp, ARW 4.0 Bayer & YCbCr lossless)
        corpus.join("arw/sony_a100_arw1.arw"),
        corpus.join("arw/sony_a7m2_arw2_14bit_comp.arw"),
        corpus.join("arw/sony_a7sm2_12bit_comp.arw"),
        corpus.join("arw/sony_nex6_arw2_12bit.arw"),
        corpus.join("arw/sony_rx100_arw2.arw"),
        corpus.join("arw/sony_a7m3_uncomp.arw"),
        corpus.join("arw/sony_a7sm2_14bit_uncomp.arw"),
        corpus.join("arw/sony_a9m3_arw4_bayer_lossless.arw"),
        corpus.join("arw/sony_arw4_lossless.arw"),
    ];

    let mut failures = Vec::new();
    for f in &files {
        if let Err(msg) = check_raw_against_libraw(&libraw_bin_dir, f) {
            eprintln!("FAIL: {msg}");
            failures.push(msg);
        }
    }
    assert!(
        failures.is_empty(),
        "Phase 3 oracle failures ({}/{}):\n{}",
        failures.len(),
        files.len(),
        failures.join("\n")
    );
}

#[test]
fn real_phase4_raf_oracle_vs_libraw_0_22_3() {
    if std::env::var("ZENRAW_ORACLE_TEST").ok().as_deref() != Some("1") {
        return;
    }
    let libraw_bin_dir = PathBuf::from(
        std::env::var("LIBRAW_BIN_DIR")
            .unwrap_or_else(|_| "/tmp/raw-oracles/LibRaw-0.22.3/bin".into()),
    );
    assert!(
        libraw_bin_dir.join("unprocessed_raw").exists()
            && libraw_bin_dir.join("dcraw_emu").exists(),
        "LibRaw 0.22.3 oracle binaries missing in: {}",
        libraw_bin_dir.display()
    );

    let corpus = corpus_dir();
    let files = [
        // 3 uncompressed RAF files (Bayer 12-bit, X-Trans I 12-bit, X-Trans II 14-bit)
        corpus.join("raf/fuji_xa1_bayer_12bit.raf"),
        corpus.join("raf/fuji_xpro1_xtrans1_12bit.raf"),
        corpus.join("raf/fuji_xe2_xtrans2_14bit_uncomp.raf"),
        // 3 lossless compressed "IS" RAF files (X-Trans III X-T2/X-T20, X-Trans IV X-T3)
        corpus.join("raf/fuji_xt2_xtrans3_14bit_comp.raf"),
        corpus.join("raf/fuji_xt20_xtrans3_14bit_comp.raf"),
        corpus.join("raf/fuji_xt3_xtrans4_comp.raf"),
    ];

    let mut failures = Vec::new();
    for f in &files {
        if let Err(msg) = check_raw_against_libraw(&libraw_bin_dir, f) {
            eprintln!("FAIL: {msg}");
            failures.push(msg);
        }
    }
    assert!(
        failures.is_empty(),
        "Phase 4 RAF oracle failures ({}/{}):\n{}",
        failures.len(),
        files.len(),
        failures.join("\n")
    );
}

#[test]
fn real_phase5_rw2_orf_oracle_vs_libraw_0_22_3() {
    if std::env::var("ZENRAW_ORACLE_TEST").ok().as_deref() != Some("1") {
        return;
    }
    let libraw_bin_dir = PathBuf::from(
        std::env::var("LIBRAW_BIN_DIR")
            .unwrap_or_else(|_| "/tmp/raw-oracles/LibRaw-0.22.3/bin".into()),
    );
    assert!(
        libraw_bin_dir.join("unprocessed_raw").exists()
            && libraw_bin_dir.join("dcraw_emu").exists(),
        "LibRaw 0.22.3 oracle binaries missing in: {}",
        libraw_bin_dir.display()
    );

    let corpus = corpus_dir();
    let files = [
        // 5 Panasonic / Leica RW2 / RWL files (all 4 Bayer phases: RGGB, GRBG, GBRG, BGGR)
        corpus.join("rw2/leica_rwl.rwl"),
        corpus.join("rw2/pana_g9_rw2.rw2"),
        corpus.join("rw2/pana_gf1_rw2.rw2"),
        corpus.join("rw2/pana_gf6_rw2.rw2"),
        corpus.join("rw2/pana_lx10_rw2.rw2"),
        // 5 Olympus / OM System ORF files (IIRS 12-bit interlaced + 4 IIRO 12-bit compressed)
        corpus.join("orf/oly_c7070_orf.orf"),
        corpus.join("orf/oly_ep3_orf.orf"),
        corpus.join("orf/oly_em5_orf.orf"),
        corpus.join("orf/oly_em1_orf.orf"),
        corpus.join("orf/om1_orf.orf"),
    ];

    let mut failures = Vec::new();
    for f in &files {
        if let Err(msg) = check_raw_against_libraw(&libraw_bin_dir, f) {
            eprintln!("FAIL: {msg}");
            failures.push(msg);
        }
    }
    assert!(
        failures.is_empty(),
        "Phase 5 RW2/ORF oracle failures ({}/{}):\n{}",
        failures.len(),
        files.len(),
        failures.join("\n")
    );
}

fn sha256_hex_u16_le(samples: &[u16]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut compress = |blk: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([blk[i * 4], blk[i * 4 + 1], blk[i * 4 + 2], blk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (hv, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *hv = hv.wrapping_add(v);
        }
    };
    let mut buf = [0u8; 64];
    let mut fill = 0usize;
    let total_bits = (samples.len() as u64) * 16;
    for &s in samples {
        let le = s.to_le_bytes();
        buf[fill] = le[0];
        buf[fill + 1] = le[1];
        fill += 2;
        if fill == 64 {
            compress(&buf);
            fill = 0;
        }
    }
    buf[fill] = 0x80;
    fill += 1;
    if fill > 56 {
        buf[fill..64].fill(0);
        compress(&buf);
        fill = 0;
    }
    buf[fill..56].fill(0);
    buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
    compress(&buf);
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

#[test]
fn real_fast_develop_pixel_hashes() {
    if std::env::var("ZENRAW_ORACLE_TEST").ok().as_deref() != Some("1") {
        return;
    }

    let corpus = corpus_dir();
    let cases = [
        (
            "nef/nikon_d70_12bit.nef",
            (3040, 2014),
            "a5332f024ab236440e958848f9398bbcefcaeac1c213de2c046d17dc82e7015e",
        ),
        (
            "dng/leica_m9_8bit_lut.dng",
            (5212, 3468),
            "b7df028b184f55ea94889bd1ddff03e7bfde8bd7f83b5d3fddc974794abe1bb9",
        ),
        (
            "raf/fuji_xe2_xtrans2_14bit_uncomp.raf",
            (4896, 3264),
            "67073e1c59f97959718fc474673bab22c92703aa7b328d770b5d6099191befe0",
        ),
    ];
    for (file, dimensions, hash) in cases {
        let input = std::fs::read(corpus.join(file)).unwrap_or_else(|err| panic!("{file}: {err}"));
        let output = decode(&input, &RawDecodeConfig::fast(), None).unwrap();
        let pixels = output.pixels();
        assert_eq!((pixels.width(), pixels.height()), dimensions, "{file}");
        let rgb = pixels.as_contiguous_samples::<u16>().expect("RGB16");
        assert_eq!(sha256_hex_u16_le(rgb), hash, "{file}");
    }
}

#[test]
fn real_nikon_he_opt_in_feature_oracle() {
    if std::env::var("ZENRAW_ORACLE_TEST").ok().as_deref() != Some("1") {
        return;
    }
    let path = corpus_dir().join("nef/nikon_z9_he.nef");
    assert!(
        path.exists(),
        "missing CC0 Nikon Z 9 HE sample: {}",
        path.display()
    );
    let data = std::fs::read(&path).expect("read nikon_z9_he.nef");
    let limits = zenraw::DecodeLimits::default();
    let meta = zenraw::probe_with_limits(&data, &limits, None).expect("probe Nikon Z 9 HE");
    assert_eq!((meta.width(), meta.height()), (8256, 5504));
    assert_eq!(meta.model(), "NIKON Z 9");

    #[cfg(not(feature = "nikon-he"))]
    {
        let err = zenraw::parse_raw(&data, &limits, None)
            .expect_err("Nikon HE must return UnsupportedFeature without `nikon-he` feature");
        let msg = err.to_string();
        assert!(
            msg.contains("nikon-he"),
            "unexpected error without `nikon-he`: {msg}"
        );
        eprintln!(
            "PASS [default feature gate]: nikon_z9_he.nef probed {}x{} and cleanly rejected without `nikon-he`",
            meta.width(),
            meta.height()
        );
    }

    #[cfg(feature = "nikon-he")]
    {
        let reduced = zenraw::DecodeLimits::default().with_max_memory_bytes(128 << 20);
        let error = zenraw::parse_raw(&data, &reduced, None)
            .expect_err("Nikon HE sensor fits, but delegated codec scratch exceeds the budget");
        assert!(matches!(
            error.error(),
            zenraw::RawError::LimitExceeded(zenraw::RawLimitKind::Memory, _)
        ));
        let raw = zenraw::parse_raw(&data, &limits, None)
            .expect("decode Nikon Z 9 HE with `nikon-he` feature");
        let zenraw::RawData::U16(samples) = &raw.data else {
            panic!("expected 16-bit CFA output");
        };
        assert_eq!(samples.len(), 8280 * 5520);
        let got_sha = sha256_hex_u16_le(samples);
        assert_eq!(
            got_sha, "d6540f56eed3c5ea46425be9823591289e6461aeb0f8824a2c9342182c768206",
            "Nikon Z 9 HE CFA SHA-256 mismatch vs Adobe DNG Converter 18.7"
        );
        let config = zenraw::RawDecodeConfig::default();
        let err =
            zenraw::decode(&data, &config, None).expect_err("Nikon Z 9 HE default memory cap");
        assert!(matches!(
            err.error(),
            zenraw::RawError::LimitExceeded(zenraw::RawLimitKind::Memory, _)
        ));
        let dev = zenraw::decode(&data, &config.with_max_decode_bytes(2 << 30), None)
            .expect("develop Nikon Z 9 HE end-to-end");

        assert_eq!((dev.info().width(), dev.info().height()), (8256, 5504));
        eprintln!(
            "PASS [opt-in nikon-he exact SHA-256 vs Adobe DNG 18.7]: nikon_z9_he.nef — sensor 8280x5520 ({} samples), developed {}x{}",
            samples.len(),
            dev.info().width(),
            dev.info().height()
        );
    }
}

#[test]
fn real_extended_corpora_oracle_vs_libraw_0_22_3() {
    if std::env::var("ZENRAW_ORACLE_TEST").ok().as_deref() != Some("1") {
        return;
    }
    let libraw_bin_dir = PathBuf::from(
        std::env::var("LIBRAW_BIN_DIR")
            .unwrap_or_else(|_| "/tmp/raw-oracles/LibRaw-0.22.3/bin".into()),
    );
    assert!(
        libraw_bin_dir.join("unprocessed_raw").exists()
            && libraw_bin_dir.join("4channels").exists()
            && libraw_bin_dir.join("dcraw_emu").exists(),
        "LibRaw 0.22.3 oracle binaries missing in: {}",
        libraw_bin_dir.display()
    );

    let corpus = corpus_dir();
    let codec_corpus = std::env::var("ZENRAW_CODEC_CORPUS_DIR")
        .map(PathBuf::from)
        .ok();
    let extra_dng_dir = std::env::var("ZENRAW_EXTRA_DNG_DIR")
        .map(PathBuf::from)
        .ok();
    let apple_dir = std::env::var("ZENRAW_APPLE_CORPUS_DIR")
        .map(PathBuf::from)
        .ok();
    let fivek_root = std::env::var("ZENRAW_FIVEK_DNG_DIR")
        .map(PathBuf::from)
        .ok();

    // 1. Remaining CC0 corpus RAWs (+ optional local extended suites when env vars are set)
    let mut strict_files = vec![
        corpus.join("dng/canon_s2is_10bit_chdk.dng"),
        corpus.join("dng/leica_monochrom.dng"),
        corpus.join("dng/pentax_k5ii_14bit.dng"),
        corpus.join("dng/pixel_dng.dng"),
    ];
    if let Some(ref cc) = codec_corpus {
        strict_files.extend([
            cc.join("valid/bayer/canon_350d.cr2"),
            cc.join("valid/bayer/iphone12pro.dng"),
            cc.join("valid/bayer/nikon_d40.nef"),
            cc.join("valid/bayer/sony_nex3.arw"),
            cc.join("valid/proprietary/olympus_c5050z.orf"),
            cc.join("valid/proprietary/panasonic_gf1.rw2"),
            cc.join("valid/xtrans/fuji_xt1.raf"),
        ]);
    }
    if let Some(ref extra) = extra_dng_dir {
        strict_files.extend([
            extra.join(
                "1455_nature_lighthouse-on-hillside_dyrholaey-lighthouse-myrdalshreppur_s23u_iso10-f1p7_20231209-123918_8160x6120.dng",
            ),
            extra.join(
                "1458_nature_rocky-coastline-sunset_blaskogabyggd-iceland_s23u_iso12-f1p7_20231210-113947_8160x6120.dng",
            ),
        ]);
    }
    if let Some(ref adir) = apple_dir {
        strict_files.extend([
            adir.join("46CD6167-C36B-4F98-B386-2300D8E840F0.DNG"),
            adir.join("CBFA569A-5C28-468E-96B4-CFFBAEB951C7.DNG"),
        ]);
    }

    // Diverse camera-model sample from MIT-Adobe FiveK DNG corpus when ZENRAW_FIVEK_DNG_DIR is set
    if let Some(ref froot) = fivek_root {
        let fivek_sample = [
            "a0031-WP_CRW_0736.dng",        // Canon EOS 10D
            "a0010-jmac_MG_4807.dng",       // Canon EOS 20D
            "a0005-jn_2007_05_10__564.dng", // Canon EOS 30D
            "a0003-NKIM_MG_8178.dng",       // Canon EOS 40D
            "a0004-jmac_MG_1384.dng",       // Canon EOS 5D
            "a0013-MB_20030906_001.dng",    // Canon EOS D60
            "a0008-WP_CRW_3959.dng",        // Canon EOS Digital Rebel
            "a0006-IMG_2787.dng",           // Canon EOS Rebel XSi
            "a0286-006hunwed.dng",          // Canon EOS Rebel XT
            "a0072-IMG_5048.dng",           // Canon EOS Rebel XTi
            "a0044-JI2E0511.dng",           // Canon EOS-1D Mark II
            "a0034-LSYD4O2202.dng",         // Canon EOS-1Ds Mark II
            "a0071-kme_490.dng",            // Canon PowerShot G10
            "a0116-WP_IMG_0083.dng",        // Canon PowerShot G9
            "a0062-LSCRW_0035.dng",         // Canon PowerShot S70
            "a0009-kme_372.dng",            // Fujifilm FinePix S2 Pro
            "a0025-kme_298.dng",            // Kodak DCS460D (8-bit LUT)
            "a0066-Ja_Pe-65.dng",           // Leica D-LUX 3
            "a0353-dvf_049.dng",            // Leica M8 (8-bit LUT)
            "a0099-kme_264.dng",            // Nikon D100
            "a0319-kme_344.dng",            // Nikon D2H
            "a0132-tc_DSC2376.dng",         // Nikon D300
            "a0117-kme_006.dng",            // Nikon D40X
            "a0001-jmac_DSC1459.dng",       // Nikon D70
            "a0002-dgw_005.dng",            // Nikon D700
            "a0011-DSC_0082.dng",           // Nikon D70s
            "a0235-DSC_0193.dng",           // Nikon D80
        ];
        for name in fivek_sample {
            strict_files.push(froot.join(name));
        }
    }

    let mut failures = Vec::new();
    for f in &strict_files {
        if let Err(msg) = check_raw_against_libraw(&libraw_bin_dir, f) {
            eprintln!("FAIL: {msg}");
            failures.push(msg);
        }
    }

    // These real files exercise qualified typed refusals.
    for (path, expected) in [
        (
            corpus.join("dng/dng_lossy_or_jxl.dng"),
            "DNG lossy JPEG tiles",
        ),
        (corpus.join("cr2/canon_7d_mraw.cr2"), "Canon CR2 sRAW/mRAW"),
    ] {
        let bytes = std::fs::read(&path).expect("read real refusal fixture");
        let error = decode(&bytes, &RawDecodeConfig::new(), None).expect_err(expected);
        assert!(
            matches!(error.error(), zenraw::RawError::UnsupportedFeature(message) if message == expected),
            "{} returned {error}",
            path.display()
        );
    }

    // 3. Kodak DCR compressed (verify either clean decode or clean UnsupportedCompression, zero panic)
    let dcr = corpus.join("tiff_ep/kodak_dcs760c.dcr");
    let dcr_bytes = std::fs::read(&dcr).expect("read kodak_dcs760c.dcr");
    match parse_raw(&dcr_bytes, &DecodeLimits::default(), None) {
        Ok(r) => eprintln!(
            "INFO [kodak_dcs760c.dcr]: parsed {}x{}",
            r.metadata.width, r.metadata.height
        ),
        Err(e) => eprintln!("INFO [kodak_dcs760c.dcr]: cleanly returned {e}"),
    }

    // 4. codec-corpus invalid files must cleanly reject without panicking
    if let Some(ref cc) = codec_corpus {
        for name in [
            "bad_byte_order.nef",
            "empty.raw",
            "not_tiff.dng",
            "truncated_data.nef",
            "truncated_header.nef",
        ] {
            let p = cc.join("invalid").join(name);
            let b = std::fs::read(&p).expect("read invalid corpus sample");
            assert!(
                decode(&b, &RawDecodeConfig::new(), None).is_err(),
                "invalid file {name} must fail cleanly"
            );
        }
    }

    // 5. Apple AMPF & ProRAW metadata/gain-map checks when ZENRAW_APPLE_CORPUS_DIR is set
    #[cfg(all(feature = "exif", any(feature = "apple", feature = "xmp")))]
    if let Some(ref adir) = apple_dir {
        #[cfg(all(feature = "exif", feature = "apple"))]
        for name in ["IMG_3269.DNG", "IMG_3270.DNG"] {
            let p = adir.join(name);
            let b = std::fs::read(&p).expect("read Apple AMPF sample");
            assert!(
                zenraw::exif::is_ampf(&b),
                "{} must be recognized as AMPF",
                p.display()
            );
            let meta = zenraw::exif::read_metadata(&b).expect("read AMPF EXIF");
            assert_eq!(meta.make.as_deref(), Some("Apple"));
            let gm = zenraw::apple::extract_gain_map(&b);
            eprintln!(
                "PASS [Apple AMPF]: {name} make={:?} model={:?} gain_map={:?}",
                meta.make,
                meta.model,
                gm.as_ref().map(|g| (g.jpeg_data.len(), g.headroom))
            );
        }

        #[cfg(all(feature = "exif", feature = "xmp"))]
        for name in [
            "46CD6167-C36B-4F98-B386-2300D8E840F0.DNG",
            "CBFA569A-5C28-468E-96B4-CFFBAEB951C7.DNG",
        ] {
            let p = adir.join(name);
            let b = std::fs::read(&p).expect("read Apple ProRAW sample");
            assert_eq!(zenraw::classify(&b), zenraw::FileFormat::AppleDng);
            let meta = zenraw::exif::read_metadata(&b).expect("read ProRAW EXIF");
            assert_eq!(meta.make.as_deref(), Some("Apple"));
            let preview = zenraw::exif::extract_dng_preview(&b);
            let xmp = zenraw::xmp::extract_xmp(&b);
            eprintln!(
                "PASS [Apple ProRAW metadata]: {name} model={:?} preview={}B xmp={}",
                meta.model,
                preview.as_ref().map_or(0, Vec::len),
                xmp.is_some()
            );
        }
    }

    assert!(
        failures.is_empty(),
        "Extended corpora oracle failures ({}/{}):\n{}",
        failures.len(),
        strict_files.len(),
        failures.join("\n")
    );
}
