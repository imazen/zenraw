//! Benchmarks for zenraw decode pipeline.
//!
//! Set `ZENRAW_RAW_SAMPLES_DIR` to benchmark a local RAW sample corpus.
//! Run: `cargo bench --features rawler`

use std::fs;
use std::path::Path;

use zenbench::criterion_compat::*;
use zenbench::{criterion_group, criterion_main};
use zenraw::{DemosaicMethod, RawDecodeConfig};

const SAMPLES_DIR: &str = "/mnt/v/input/raw-samples";

struct Sample {
    name: &'static str,
    file: &'static str,
}

#[cfg(feature = "rawler")]
const DNG_SAMPLE: Sample = Sample {
    name: "DNG/iPhone12",
    file: "iphone12pro.dng",
};

// rawloader cannot decode the lossless JPEG predictor used by this ProRAW.
#[cfg(not(feature = "rawler"))]
const DNG_SAMPLE: Sample = Sample {
    name: "DNG/FiveK-NikonD70",
    file: "a0001-jmac_DSC1459.dng",
};

const SAMPLES: &[Sample] = &[
    DNG_SAMPLE,
    Sample {
        name: "CR2/Canon350D",
        file: "canon_350d.cr2",
    },
    Sample {
        name: "NEF/NikonD40",
        file: "nikon_d40.nef",
    },
    Sample {
        name: "ARW/SonyNEX3",
        file: "sony_nex3.arw",
    },
    Sample {
        name: "RW2/PanasonicGF1",
        file: "panasonic_gf1.rw2",
    },
    Sample {
        name: "ORF/OlympusC5050",
        file: "olympus_c5050z.orf",
    },
];

fn load_sample(name: &str) -> Option<Vec<u8>> {
    if let Some(directory) = std::env::var_os("ZENRAW_RAW_SAMPLES_DIR") {
        let path = Path::new(&directory).join(name);
        return Some(fs::read(&path).unwrap_or_else(|error| {
            panic!("could not read RAW fixture {}: {error}", path.display())
        }));
    }

    let path = Path::new(SAMPLES_DIR).join(name);
    fs::read(&path).ok()
}

fn bench_full_decode(c: &mut Criterion) {
    let mut group = c.benchmark_group("decode");
    group.sample_size(10);

    let config = RawDecodeConfig::default();

    for sample in SAMPLES {
        let Some(data) = load_sample(sample.file) else {
            eprintln!("skipping {}: file not found", sample.name);
            continue;
        };

        group.throughput(Throughput::Bytes(data.len() as u64));
        group.bench_with_input(BenchmarkId::new("full", sample.name), &data, |b, data| {
            b.iter(|| zenraw::decode(data, &config, None).unwrap());
        });
    }

    group.finish();
}

fn bench_decode_gamma(c: &mut Criterion) {
    let mut group = c.benchmark_group("decode");
    group.sample_size(10);

    let config = RawDecodeConfig::default(); // Develop mode (default) applies gamma

    // Just use the DNG — it's a good representative
    let Some(data) = load_sample(DNG_SAMPLE.file) else {
        eprintln!("skipping gamma bench: {} not found", DNG_SAMPLE.file);
        return;
    };

    group.throughput(Throughput::Bytes(data.len() as u64));
    group.bench_with_input(
        BenchmarkId::new("gamma", DNG_SAMPLE.name),
        &data,
        |b, data| {
            b.iter(|| zenraw::decode(data, &config, None).unwrap());
        },
    );

    group.finish();
}

fn bench_demosaic_methods(c: &mut Criterion) {
    let mut group = c.benchmark_group("demosaic");
    group.sample_size(10);

    let Some(data) = load_sample("nikon_d40.nef") else {
        eprintln!("skipping demosaic bench: nikon_d40.nef not found");
        return;
    };

    group.throughput(Throughput::Bytes(data.len() as u64));

    for (name, method) in [
        ("bilinear", DemosaicMethod::Bilinear),
        ("malvar", DemosaicMethod::MalvarHeCutler),
    ] {
        let config = RawDecodeConfig::default().with_demosaic(method);
        group.bench_with_input(BenchmarkId::new(name, "NEF/NikonD40"), &data, |b, data| {
            b.iter(|| zenraw::decode(data, &config, None).unwrap());
        });
    }

    group.finish();
}

fn bench_probe(c: &mut Criterion) {
    let mut group = c.benchmark_group("probe");

    for sample in SAMPLES {
        let Some(data) = load_sample(sample.file) else {
            continue;
        };

        group.throughput(Throughput::Bytes(data.len() as u64));
        group.bench_with_input(
            BenchmarkId::new("metadata", sample.name),
            &data,
            |b, data| {
                b.iter(|| zenraw::probe(data, None).unwrap());
            },
        );
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_full_decode,
    bench_decode_gamma,
    bench_demosaic_methods,
    bench_probe,
);
criterion_main!(benches);
