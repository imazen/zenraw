//! Interleaved `zenbench` performance benchmarks for `zenraw` development kernels.

use std::sync::Arc;

use zenbench::prelude::*;
use zenraw_develop::{
    DemosaicMethod, DenoiseConfig, DevelopConfig, HighlightMode, OutputMode, demosaic, denoise,
    develop, highlight, normalize,
};
use zenraw_parse::{AllocPref, CfaPattern, DecodeLimits, RawImage, decode_dng};

/// Build a valid uncompressed 16-bit Bayer DNG in memory (with ColorMatrix1, WB, NoiseProfile).
fn build_synthetic_dng(w: u32, h: u32) -> Vec<u8> {
    let npix = (w * h) as usize;
    let mut raw_bytes = Vec::with_capacity(npix * 2);
    for r in 0..h as usize {
        for c in 0..w as usize {
            let edge = if c < (w as usize) / 2 {
                2500u16
            } else {
                9200u16
            };
            let grad = ((r * 3 + c * 5) % 900) as u16;
            raw_bytes.extend_from_slice(&(512 + edge + grad).to_le_bytes());
        }
    }

    // Minimal classic little-endian DNG TIFF container with 18 tags in IFD0
    let mut buf = Vec::new();
    buf.extend_from_slice(b"II");
    buf.extend_from_slice(&42u16.to_le_bytes());
    buf.extend_from_slice(&8u32.to_le_bytes());

    struct Entry {
        tag: u16,
        typ: u16,
        cnt: u32,
        inline_or_data: Vec<u8>,
    }
    let srational = |num: i32, den: i32| -> [u8; 8] {
        let mut a = [0u8; 8];
        a[..4].copy_from_slice(&num.to_le_bytes());
        a[4..].copy_from_slice(&den.to_le_bytes());
        a
    };
    let rational = |num: u32, den: u32| -> [u8; 8] {
        let mut a = [0u8; 8];
        a[..4].copy_from_slice(&num.to_le_bytes());
        a[4..].copy_from_slice(&den.to_le_bytes());
        a
    };

    let mut cm1 = Vec::new();
    for &v in &[6722, -635, -963, -4287, 12460, 2028, -908, 2162, 5668] {
        cm1.extend_from_slice(&srational(v, 10000));
    }
    let mut wb = Vec::new();
    for &(n, d) in &[(5200u32, 10000u32), (10000, 10000), (6500, 10000)] {
        wb.extend_from_slice(&rational(n, d));
    }
    let mut noise = Vec::new();
    noise.extend_from_slice(&0.00015f64.to_le_bytes());
    noise.extend_from_slice(&0.0001f64.to_le_bytes());

    let mut entries: Vec<Entry> = vec![
        Entry {
            tag: 254,
            typ: 4,
            cnt: 1,
            inline_or_data: 0u32.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 256,
            typ: 4,
            cnt: 1,
            inline_or_data: w.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 257,
            typ: 4,
            cnt: 1,
            inline_or_data: h.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 258,
            typ: 3,
            cnt: 1,
            inline_or_data: 16u32.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 259,
            typ: 3,
            cnt: 1,
            inline_or_data: 1u32.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 262,
            typ: 3,
            cnt: 1,
            inline_or_data: 32803u32.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 273,
            typ: 4,
            cnt: 1,
            inline_or_data: vec![0; 4],
        }, // StripOffsets patched below
        Entry {
            tag: 277,
            typ: 3,
            cnt: 1,
            inline_or_data: 1u32.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 278,
            typ: 4,
            cnt: 1,
            inline_or_data: h.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 279,
            typ: 4,
            cnt: 1,
            inline_or_data: (raw_bytes.len() as u32).to_le_bytes().to_vec(),
        },
        Entry {
            tag: 33421,
            typ: 3,
            cnt: 2,
            inline_or_data: [2u16.to_le_bytes(), 2u16.to_le_bytes()].concat(),
        },
        Entry {
            tag: 33422,
            typ: 1,
            cnt: 4,
            inline_or_data: vec![0, 1, 1, 2],
        },
        Entry {
            tag: 50706,
            typ: 1,
            cnt: 4,
            inline_or_data: vec![1, 4, 0, 0],
        },
        Entry {
            tag: 50714,
            typ: 3,
            cnt: 1,
            inline_or_data: 512u32.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 50717,
            typ: 4,
            cnt: 1,
            inline_or_data: 16383u32.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 50721,
            typ: 10,
            cnt: 9,
            inline_or_data: cm1,
        },
        Entry {
            tag: 50728,
            typ: 5,
            cnt: 3,
            inline_or_data: wb,
        },
        Entry {
            tag: 50778,
            typ: 3,
            cnt: 1,
            inline_or_data: 21u32.to_le_bytes().to_vec(),
        },
        Entry {
            tag: 51041,
            typ: 12,
            cnt: 2,
            inline_or_data: noise,
        },
    ];
    entries.sort_by_key(|e| e.tag);

    let ifd_size = 2 + entries.len() * 12 + 4;
    let mut data_off = 8 + ifd_size;
    let mut extra_data = Vec::new();
    let mut strip_entry_pos = 0usize;

    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for e in &entries {
        buf.extend_from_slice(&e.tag.to_le_bytes());
        buf.extend_from_slice(&e.typ.to_le_bytes());
        buf.extend_from_slice(&e.cnt.to_le_bytes());
        if e.tag == 273 {
            strip_entry_pos = buf.len();
            buf.extend_from_slice(&0u32.to_le_bytes());
        } else if e.inline_or_data.len() <= 4 {
            let mut val = [0u8; 4];
            val[..e.inline_or_data.len()].copy_from_slice(&e.inline_or_data);
            buf.extend_from_slice(&val);
        } else {
            buf.extend_from_slice(&(data_off as u32).to_le_bytes());
            extra_data.extend_from_slice(&e.inline_or_data);
            data_off += e.inline_or_data.len();
        }
    }
    buf.extend_from_slice(&0u32.to_le_bytes()); // next_ifd = 0
    buf.extend_from_slice(&extra_data);
    let strip_off = buf.len() as u32;
    buf[strip_entry_pos..strip_entry_pos + 4].copy_from_slice(&strip_off.to_le_bytes());
    buf.extend_from_slice(&raw_bytes);
    buf
}

fn make_synthetic_bayer_raw(w: u32, h: u32) -> RawImage {
    let dng = build_synthetic_dng(w, h);
    decode_dng(&dng, &DecodeLimits::default(), &how_far::NoPulse).unwrap()
}

fn bench_bayer_demosaic(suite: &mut Suite) {
    const W: usize = 1024;
    const H: usize = 1024;
    let cfa = Arc::new(CfaPattern::rggb());
    let sensor: Arc<Vec<f32>> = Arc::new(
        (0..W * H)
            .map(|i| (((i * 19 + (i / W) * 31) % 1024) as f32) * (1.0 / 1024.0))
            .collect(),
    );

    suite.group("bayer_demosaic_1mp", |g| {
        g.throughput(Throughput::Elements((W * H) as u64));
        {
            let sensor = Arc::clone(&sensor);
            let cfa = Arc::clone(&cfa);
            g.bench("bilinear", move |b| {
                b.iter(|| {
                    demosaic::demosaic_cfa(
                        &sensor,
                        W,
                        H,
                        &cfa,
                        DemosaicMethod::Bilinear,
                        AllocPref::Fallible,
                        &how_far::NoPulse,
                    )
                    .unwrap()
                })
            });
        }
        {
            let sensor = Arc::clone(&sensor);
            let cfa = Arc::clone(&cfa);
            g.bench("rcd_simd", move |b| {
                b.iter(|| {
                    demosaic::demosaic_cfa(
                        &sensor,
                        W,
                        H,
                        &cfa,
                        DemosaicMethod::Rcd,
                        AllocPref::Fallible,
                        &how_far::NoPulse,
                    )
                    .unwrap()
                })
            });
        }
        {
            let sensor = Arc::clone(&sensor);
            let cfa = Arc::clone(&cfa);
            g.bench("mlri", move |b| {
                b.iter(|| {
                    demosaic::demosaic_cfa(
                        &sensor,
                        W,
                        H,
                        &cfa,
                        DemosaicMethod::Mlri,
                        AllocPref::Fallible,
                        &how_far::NoPulse,
                    )
                    .unwrap()
                })
            });
        }
    });
}

fn bench_xtrans_demosaic(suite: &mut Suite) {
    const W: usize = 1020;
    const H: usize = 1020;
    let cfa = Arc::new(
        CfaPattern::new(6, 6, zenraw_parse::raf::standard_xtrans_pattern().to_vec()).unwrap(),
    );
    let sensor: Arc<Vec<f32>> = Arc::new(
        (0..W * H)
            .map(|i| (((i * 23 + (i / W) * 29) % 1024) as f32) * (1.0 / 1024.0))
            .collect(),
    );

    suite.group("xtrans_demosaic_1mp", |g| {
        g.throughput(Throughput::Elements((W * H) as u64));
        {
            let sensor = Arc::clone(&sensor);
            let cfa = Arc::clone(&cfa);
            g.bench("directional_1pass", move |b| {
                b.iter(|| {
                    demosaic::demosaic_cfa(
                        &sensor,
                        W,
                        H,
                        &cfa,
                        DemosaicMethod::Rcd,
                        AllocPref::Fallible,
                        &how_far::NoPulse,
                    )
                    .unwrap()
                })
            });
        }
        {
            let sensor = Arc::clone(&sensor);
            let cfa = Arc::clone(&cfa);
            g.bench("multipass_2pass", move |b| {
                b.iter(|| {
                    demosaic::demosaic_cfa(
                        &sensor,
                        W,
                        H,
                        &cfa,
                        DemosaicMethod::Mlri,
                        AllocPref::Fallible,
                        &how_far::NoPulse,
                    )
                    .unwrap()
                })
            });
        }
    });
}

fn bench_normalize_and_stages(suite: &mut Suite) {
    const W: usize = 1024;
    const H: usize = 1024;
    let raw = Arc::new(make_synthetic_bayer_raw(W as u32, H as u32));
    suite.group("develop_1mp_end_to_end", |g| {
        g.throughput(Throughput::Elements((W * H) as u64));
        {
            let raw = Arc::clone(&raw);
            g.bench("normalize_u16_simd", move |b| {
                b.iter(|| {
                    normalize::normalize_sensor(&raw, true, AllocPref::Fallible, &how_far::NoPulse)
                        .unwrap()
                })
            });
        }
        {
            let raw = Arc::clone(&raw);
            g.bench("full_develop_rcd_u16", move |b| {
                let cfg = DevelopConfig::new()
                    .with_demosaic(DemosaicMethod::Rcd)
                    .with_output(OutputMode::Develop);
                b.iter(|| develop(&raw, &cfg, None).unwrap())
            });
        }
        {
            let raw = Arc::clone(&raw);
            g.bench("full_develop_mlri_u16", move |b| {
                let cfg = DevelopConfig::new()
                    .with_demosaic(DemosaicMethod::Mlri)
                    .with_output(OutputMode::Develop);
                b.iter(|| develop(&raw, &cfg, None).unwrap())
            });
        }
        {
            let raw = Arc::clone(&raw);
            g.bench("full_develop_rcd_denoise", move |b| {
                let cfg = DevelopConfig::new()
                    .with_demosaic(DemosaicMethod::Rcd)
                    .with_denoise(DenoiseConfig::auto())
                    .with_output(OutputMode::Develop);
                b.iter(|| develop(&raw, &cfg, None).unwrap())
            });
        }
    });

    let mut clipped_rgb = vec![0.45f32; W * H * 3];
    for r in 400..620 {
        for c in 400..620 {
            let o = (r * W + c) * 3;
            clipped_rgb[o] = 1.6;
            clipped_rgb[o + 1] = 1.0;
            clipped_rgb[o + 2] = 1.25;
        }
    }
    let clipped_rgb = Arc::new(clipped_rgb);
    suite.group("highlight_and_denoise_1mp", |g| {
        g.throughput(Throughput::Elements((W * H) as u64));
        {
            let clipped_rgb = Arc::clone(&clipped_rgb);
            g.bench("highlight_opponent_inpaint_5pct", move |b| {
                let src = Arc::clone(&clipped_rgb);
                b.with_input(move || (*src).clone()).run(|mut buf| {
                    highlight::apply_highlights(
                        &mut buf,
                        W,
                        H,
                        [2.0, 1.0, 1.5],
                        HighlightMode::Reconstruct,
                        AllocPref::Fallible,
                        &how_far::NoPulse,
                    )
                    .unwrap();
                    buf
                })
            });
        }
        {
            let clipped_rgb = Arc::clone(&clipped_rgb);
            g.bench("wavelet_denoise_auto", move |b| {
                let src = Arc::clone(&clipped_rgb);
                b.with_input(move || (*src).clone()).run(|mut buf| {
                    denoise::apply_wavelet_denoise(
                        &mut buf,
                        W,
                        H,
                        &[(0.00015, 0.0001)],
                        DenoiseConfig::auto(),
                        AllocPref::Fallible,
                        &how_far::NoPulse,
                    )
                    .unwrap();
                    buf
                })
            });
        }
    });
}

zenbench::main!(
    bench_bayer_demosaic,
    bench_xtrans_demosaic,
    bench_normalize_and_stages
);
