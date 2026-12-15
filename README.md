# <img src="https://raw.githubusercontent.com/imazen/zenraw/main/assets/icon.svg" width="32" height="32" align="absmiddle" alt=""> zenraw

<!-- crates.io:skip-start -->
[![CI](https://img.shields.io/github/actions/workflow/status/imazen/zenraw/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/imazen/zenraw/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/zenraw?style=flat-square)](https://crates.io/crates/zenraw)
[![docs.rs](https://img.shields.io/docsrs/zenraw/latest?style=flat-square)](https://docs.rs/zenraw/latest/zenraw/)
[![MSRV](https://img.shields.io/badge/MSRV-1.93-52525b?style=flat-square)](https://github.com/imazen/zenraw/blob/main/Cargo.toml)
<!-- crates.io:skip-end -->

<a href="#license--support">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.imazen.io/badges/zenraw-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.imazen.io/badges/zenraw-light.svg">
    <img alt="Imazen Support zenraw spec plate" src="https://www.imazen.io/badges/zenraw.svg">
  </picture>
</a>

Pure-Rust, `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc` camera RAW and Adobe DNG decoder and photography development pipeline. Produces display-ready 16-bit sRGB by default, with optional 8-bit sRGB, scene-referred linear `f32`, and raw camera sensor output.

## Quick start

```toml
[dependencies]
zenraw = "0.4.0"
# Optional helper crates exposed in the API:
how-far = "0.1.0"   # progress and cooperative cancellation via `Pulse`
zenpixels = "0.6"   # `PixelBuf` returned by `output.pixels()`
```

```rust,no_run
use zenraw::{decode, RawDecodeConfig};

fn run(data: &[u8]) -> zenraw::Result<()> {
    let output = decode(data, &RawDecodeConfig::new(), None)?;
    let info = output.info();
    println!("{}x{} {} {}", info.width(), info.height(), info.make(), info.model());
    // Default OutputMode::Develop produces display-ready RGB16 sRGB (3×u16 per pixel).
    let rgb16: &[u16] = output.pixels().as_contiguous_samples::<u16>().unwrap();
    assert_eq!(rgb16.len(), info.width() as usize * info.height() as usize * 3);
    Ok(())
}
```

Select an alternative output representation or demosaic algorithm with builders on `RawDecodeConfig`:

```rust,no_run
use zenraw::{decode, DemosaicMethod, OutputMode, OutputPrimaries, RawDecodeConfig};

fn develop_linear(data: &[u8]) -> zenraw::Result<()> {
    let config = RawDecodeConfig::new()
        .with_demosaic(DemosaicMethod::Mlri)
        .with_output(OutputMode::LinearExtended)
        .with_target(OutputPrimaries::DisplayP3);
    let output = decode(data, &config, None)?;
    let rgb_f32: &[f32] = output.pixels().as_contiguous_samples::<f32>().unwrap();
    let _ = rgb_f32;
    Ok(())
}
```

## Development presets

`RawDecodeConfig::new()` uses opponent-color highlight reconstruction. For display output it applies the embedded DNG profile curve when one is present, and AgX otherwise.

`RawDecodeConfig::fast()` clips highlights and uses a linear tone response before the output transfer. It skips reconstruction and tone mapping to give a look closer to 0.3.0. It keeps the same demosaic, color conversion, crop, and orientation as the default. Use `DevelopConfig::fast()` when calling `zenraw-develop` directly. Both presets accept the usual builders.

```rust,no_run
use zenraw::{decode, RawDecodeConfig};

fn quick_preview(data: &[u8]) -> zenraw::Result<zenraw::RawDecodeOutput> {
    decode(data, &RawDecodeConfig::fast(), None)
}
```

Zenbench measured full decode from in-memory RAW bytes to 16-bit sRGB on one
idle AMD Ryzen 9 9950X3D, with default crate features and one pinned measuring
thread. Each row is the mean from three fresh processes with clean resource
observations.

| Fixture | Default | Fast |
| --- | ---: | ---: |
| Nikon D70 NEF | 247.2 ms | 123.0 ms |
| Leica M9 DNG | 654.0 ms | 450.2 ms |
| Fujifilm X-E2 RAF | 649.8 ms | 504.0 ms |

## Output modes

| `OutputMode` | Pixel format | Channel type | Range & processing |
|---|---|---|---|
| `Develop` (default) | `RGB16_SRGB` (or P3 / BT.2020) | `u16` | `[0, 65535]`, DNG color transform, tone curve and transfer |
| `DevelopU8` | `RGB8_SRGB` (or P3 / BT.2020) | `u8` | `[0, 255]`, DNG color transform, tone curve and transfer |
| `Linear` | `RGBF32_LINEAR` | `f32` | Scene-referred linear RGB clamped to `[0.0, 1.0]` |
| `LinearExtended` | `RGBF32_LINEAR` | `f32` | Unclamped scene-referred linear RGB (preserves HDR `>1.0` & wide-gamut negatives) |
| `CameraRaw` | `RGBF32_LINEAR` (unknown primaries) | `f32` | Demosaiced camera-space linear values (no WB, matrix, or tone curve) |

Access decoded samples via `output.pixels()` (`&zenpixels::PixelBuf`), `output.into_pixels()`, `as_view().row(y)`, or `as_contiguous_samples::<T>()`. `Develop` and `DevelopU8` output is already display transfer-encoded — do not apply sRGB gamma a second time.

## Supported formats

The pure-Rust parsers in [`zenraw-parse`](https://github.com/imazen/zenraw/tree/main/crates/zenraw-parse) detect formats from container bytes. The LibRaw 0.22.3 oracle checks raw sensor samples at 0 LSB on its supported fixtures and checks developed images for overall channel balance.

| Format | Extensions | Decoded variants |
|---|---|---|
| **Adobe DNG** | `.dng` | Integer 8–16-bit uncompressed and lossless JPEG Bayer, monochrome and RGB LinearRaw. Apple ProRAW and Samsung Expert RAW with supported development operations |
| **Canon** | `.cr2` | 12/14-bit LJPEG-92 sliced Bayer, optical black & MakerNote WB |
| **Nikon** | `.nef` | 12/14-bit uncompressed, Lossy1/Lossy2, Lossless Huffman; opt-in Nikon High Efficiency HE (`nikon-he` feature, disabled by default) |
| **Sony** | `.arw` | ARW 1.0 (DSLR-A100), ARW 2.x 12/14-bit lossy & uncompressed, ARW 4.0 lossless tiled Bayer & YCbCr, encrypted SR2SubIFD |
| **Fujifilm** | `.raf` | 12/14-bit uncompressed Bayer & X-Trans I/II, lossless compressed IS X-Trans III/IV |
| **Panasonic / Leica** | `.rw2`, `.rwl` | V4 block compression |
| **Olympus / OM System** | `.orf` | 12-bit interlaced (`IIRS`) and 12-bit predictive compressed (`IIRO`) |
| **Pentax** | `.pef` | 12/14-bit packed and lossless Huffman |
| **Leaf Aptus MOS** | `.mos` | Lossless JPEG sensor data and PKTS metadata |

## Workspace architecture

- **`zenraw`** — High-level facade (`probe`, `parse_raw`, `decode`, `decode_with_db`), feature-gated `exif`/`xmp`/`apple` metadata helpers, optional `zencodec` 0.2 adapter & `inventory` walker.
- **`zenraw-parse`** — `#![no_std]` + `alloc` container, TIFF/BigTIFF/RAF/MakerNote, LJPEG-92, DNG opcode, EXIF, XMP, Apple gain-map, and manufacturer bitstream decoders.
- **`zenraw-cameras`** — `CameraDb` dependency-injection trait, built-in camera matrix/crop/black-level specs, parametric lens descriptors, and runtime Adobe `.dcp` profile reader.
- **`zenraw-develop`** — `#![no_std]` + `alloc` photography pipeline: `OpcodeList1/2/3`, SIMD normalization, Bayer RCD (SIMD) & MLRI, X-Trans 4-axis directional & 2-pass homogeneity-guided demosaic, opponent-color highlight reconstruction, `NoiseProfile`-driven À-Trous wavelet denoise, DNG 1.7.1 dual-illuminant color solver (`ForwardMatrix`, `ColorMatrix`, `ProfileHueSatMap`, `ProfileLookTable`, `ProfileGainTableMap`), `zentone` tone mapping (`AgX`, `FilmicSpline`, `Hable`, `Narkowicz`, `ProfileToneCurve` PCHIP), crop, EXIF orientation, and `linear-srgb` SIMD transfer encoding.

## Features

| Feature | Default | Description |
|---|---|---|
| `std` | yes | Standard library integration (core crates work in `no_std + alloc` without it) |
| `avx512` | no | Enable the x86 V4 tier for opponent-color highlight reconstruction on supported CPUs |
| `nikon-he` | no | Opt-in Nikon Z8/Z9 High Efficiency (HE) decoding via `ticoraw` |
| `exif` | no | Pure-Rust `no_std` EXIF/DNG metadata & embedded JPEG preview extraction (`zenraw::exif`) |
| `xmp` | no | Pure-Rust `no_std` XMP packet locator and property extraction (`zenraw::xmp`) |
| `apple` | no | Apple `APPLEDNG` / `AMPF` HDR gain-map extraction (`zenraw::apple`, implies `exif` + `xmp`) |
| `zencodec` | no | `zencodec` 0.2 `DecoderConfig` / `DecodeJob` / `IncrementalDecode` (`DNG_FORMAT`, `RAW_FORMAT`, `RawDecoderConfig`) |
| `inventory` | no | Structural byte inventory via `zenmeta` (`DecodeJob::inventory`, implies `zencodec`) |

## Progress, cancellation, errors & resource limits

- Native `probe`, `parse_raw` and `decode` accept `Option<&dyn how_far::Pulse>`. Pass `None` or adapt an `enough::Stop` with `how_far::StopOnly::borrowed(&stop)`. Codec jobs accept a shared pulse. The `how-far-really` test applies a 20 ms checkpoint budget to its 1 MP Bayer and X-Trans fixtures.
- **Location-traced errors (`whereat`):** Fallible calls return `Result<T, whereat::At<RawError>>`. `RawError` is `#[non_exhaustive]`, implements `enough::AsStopReason`, and (with `zencodec`) maps to `zencodec::ErrorCategory` via `At<zencodec::CodecError>`.
- `DecodeLimits` / `RawDecodeConfig` cap input bytes, image dimensions, pixels (default 200 MP) and IFD depth/count. The 1 GiB default budget covers live TIFF directories, copied metadata, codec scratch, sensor and development buffers, and output orientation. The zencodec adapter counts owned input and incremental input windows. Borrowed input, caller-owned buffers and process overhead are outside the budget. Large sensor and RGB buffers use fallible allocation by default.

```rust,no_run
use zenraw::{decode, RawDecodeConfig, RawError, RawLimitKind};

fn decode_bounded(data: &[u8]) -> Result<(), String> {
    let config = RawDecodeConfig::new()
        .with_max_input_bytes(100 * 1024 * 1024)
        .with_max_pixels(50_000_000)
        .with_max_decode_bytes(600 * 1024 * 1024);
    match decode(data, &config, None) {
        Ok(_out) => Ok(()),
        Err(e) => match e.error() {
            RawError::LimitExceeded(RawLimitKind::Pixels | RawLimitKind::Memory, msg) => {
                Err(format!("limit exceeded: {msg}"))
            }
            RawError::Stopped(_) => Err("cancelled".into()),
            _ => Err(e.to_string()),
        },
    }
}
```

## `zencodec` integration

With `--features zencodec`, `RawDecoderConfig` implements `zencodec::decode::DecoderConfig` for `DNG_FORMAT` and `RAW_FORMAT`, supporting:
- Metadata-only `probe` and `output_info`, with `OrientationHint` (`Preserve` default, `Correct`, `ExactTransform`, `CorrectAndTransform`)
- `push_decoder` and whole-file `dyn_incremental_decoder` with preflight admission and pixel-exact parity with one-shot decode
- `estimate_decode_resources` for frame-buffer memory and serial decode time
- Optional `DecodeJob::inventory` (`--features inventory`)
- For camera EXIF fields, use the native `zenraw::exif::read_metadata` helper with `--features exif`.

<!-- crates.io:skip-start -->
## Benchmarks

Run the synthetic 1 MP kernel & end-to-end suite via [zenbench](https://github.com/imazen/zenbench):

```sh
cargo bench --bench develop_pipeline
```

See [benchmarks/README.md](https://github.com/imazen/zenraw/blob/main/benchmarks/README.md) and [benchmarks/baseline.csv](https://github.com/imazen/zenraw/blob/main/benchmarks/baseline.csv).
<!-- crates.io:skip-end -->

### Production Supply Chain

Non-dev (`[dependencies]`) graph for The production graph uses the `std` feature by default. The adapter, inventory and Nikon HE features add `zencodec`, `zenmeta` and `ticoraw`, respectively.

- **Imazen-maintained:** `enough`, `how-far`, `whereat`, `zenpixels`, `zenraw-cameras`, `zenraw-develop`, `zenraw-parse`; transitive: `archmage`, `archmage-macros`, `garb`, `linear-srgb`, `magemath`, `magetypes`, `winarm-cpufeatures`, `zenhash`, `zenpixels-convert`, `zentone` — maintained under the same security, semver, and `#![forbid(unsafe_code)]` standards (only low-level SIMD/CPU-feature primitives use audited `unsafe`).
- **Audited external (11):** `bytemuck` / `bytemuck_derive` (POD casting & fallible zeroed allocs), `libm` (Rust-lang `no_std` math), `num-traits` (numeric traits), `safe_unaligned_simd` (safe unaligned SIMD load/store wrappers), `thiserror` / `proc-macro2` / `quote` / `syn` / `rustversion` / `unicode-ident` (dtolnay compile-time proc-macro infrastructure; zero runtime code).
- **Additional external transitive crates (3):**
  - `memchr` 2.8.4 *(transitive, `Unlicense OR MIT`)* — widely audited BurntSushi byte-search crate used across Rust/std tooling.
  - `thiserror-impl` 2.0.21 *(transitive, `MIT OR Apache-2.0`)* — dtolnay proc-macro companion to `thiserror` (compile-time only).
  - `once_cell` 1.21.4 *(transitive via Imazen `zenpixels-convert` 0.6.1, `default-features = false, features = ["race", "alloc"]`)* — used strictly for `no_std + alloc` lock-free `OnceBox` where `std::sync::OnceLock` is unavailable; not a direct dependency of `zenraw`.

## AI-Generated Code Notice

Developed with AI assistance (Claude / Gemini). Not all code has been manually line-by-line reviewed; review critical paths before production use.

## License & Support

Dual-licensed: [AGPL-3.0](https://github.com/imazen/zenraw/blob/main/LICENSE-AGPL3)
or [commercial](https://github.com/imazen/zenraw/blob/main/LICENSE-COMMERCIAL).

I've maintained and developed open-source image server software — and the 40+
library ecosystem it depends on — full-time since 2011. Fifteen years of
continual maintenance, backwards compatibility, support, and the (very rare)
security patch. That kind of stability requires sustainable funding, and
dual-licensing is how we make it work without venture capital or rug-pulls.
Support sustainable and secure software; swap patch tuesday for patch leap-year.

[Our open-source products](https://www.imazen.io/open-source)

**Your options:**

- **Startup license** — $1 if your company has under $1M revenue and fewer
  than 5 employees. [Get a key →](https://www.imazen.io/pricing)
- **Commercial subscription** — Governed by the Imazen Site-wide Subscription
  License v1.1 or later. Apache 2.0-like terms, no source-sharing requirement.
  Sliding scale by company size.
  [Pricing & 60-day free trial →](https://www.imazen.io/pricing)
- **AGPL v3** — Free and open. Share your source if you distribute.

See [LICENSE-COMMERCIAL](https://github.com/imazen/zenraw/blob/main/LICENSE-COMMERCIAL)
for details.

## Part of the Imazen Ecosystem

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · [zenavif] · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [zentiff] · **zenraw** |
| Internals & compression | [rav1d-safe] · [zenavif-parse] · [zenavif-serialize] · [zenav1-svt] · [zenflate] · [zenzstd] · [zenhash] |
| Processing & color | [zenresize] · [zenquant] · [zenblend] · [zenfilters] · [zensally] · [zentone] · [zenpixels] · [zenpixels-convert] · [linear-srgb] · [garb] · [zenyuv] · [lcms] |
| Pipeline, metrics & ML | [zenpipe] · [zencodec] · [zencodecs] · [zenlayout] · [zennode] · [zenwasm] · [zensim] · [zensim-regress] · [fast-ssim2] · [butteraugli] · [zenanalyze] · [zenpredict] · [zenpicker] · [zenanalyze-api] · [imazen-26] |
| Rust foundations | [archmage] · [magetypes] · [magemath] · [enough] · [how-far] · [how-far-really] · [whereat] · [zenbench] · [winarm-cpufeatures] · [cargo-copter] · [cargo-read] |
| Products & catalog | [Imageflow] ([.NET][imageflow-dotnet] · [Node][imageflow-node] · [Go][imageflow-go]) · [Imageflow Server] · [ImageResizer] (C#) · [All 80+ crates & support tiers](https://www.imazen.io/open-source) · [All Products Pack](https://www.imazen.io/pricing) |

<sub>¹ 100% safe, pure-Rust codecs</sub>

[Imazen Open Source](https://www.imazen.io/open-source) · [All Products Pack ($1+)](https://www.imazen.io/pricing) · [@imazen](https://github.com/imazen) · [@lilith](https://github.com/lilith) · [lib.rs/~lilith](https://lib.rs/~lilith)

[zenjpeg]: https://github.com/imazen/zenjpeg
[zenpng]: https://github.com/imazen/zenpng
[zenwebp]: https://github.com/imazen/zenwebp
[zengif]: https://github.com/imazen/zengif
[zenavif]: https://github.com/imazen/zenavif
[zenjxl]: https://github.com/imazen/zenjxl
[zenjxl-decoder]: https://github.com/imazen/zenjxl-decoder
[jxl-encoder]: https://github.com/imazen/jxl-encoder
[zenbitmaps]: https://github.com/imazen/zenbitmaps
[zentiff]: https://github.com/imazen/zenextras
[rav1d-safe]: https://github.com/imazen/rav1d-safe
[zenavif-parse]: https://github.com/imazen/zenavif
[zenavif-serialize]: https://github.com/imazen/zenavif
[zenav1-svt]: https://github.com/imazen/zenav1-svt
[zenflate]: https://github.com/imazen/zenflate
[zenzstd]: https://github.com/imazen/zenzstd
[zenhash]: https://github.com/imazen/zenhash
[zenresize]: https://github.com/imazen/zenresize
[zenquant]: https://github.com/imazen/zenquant
[zenblend]: https://github.com/imazen/zenblend
[zenfilters]: https://github.com/imazen/zenpipe
[zensally]: https://github.com/imazen/zensally
[zentone]: https://github.com/imazen/zentone
[zenpixels]: https://github.com/imazen/zenpixels
[zenpixels-convert]: https://github.com/imazen/zenpixels
[linear-srgb]: https://github.com/imazen/linear-srgb
[garb]: https://github.com/imazen/garb
[zenyuv]: https://github.com/imazen/zenjpeg
[lcms]: https://github.com/imazen/lcms
[zenpipe]: https://github.com/imazen/zenpipe
[zencodec]: https://github.com/imazen/zencodec
[zencodecs]: https://github.com/imazen/zenpipe
[zenlayout]: https://github.com/imazen/zenpipe
[zennode]: https://github.com/imazen/zennode
[zenwasm]: https://github.com/imazen/zenwasm
[zensim]: https://github.com/imazen/zensim
[zensim-regress]: https://github.com/imazen/zensim
[fast-ssim2]: https://github.com/imazen/fast-ssim2
[butteraugli]: https://github.com/imazen/butteraugli
[zenanalyze]: https://github.com/imazen/zenanalyze
[zenpredict]: https://github.com/imazen/zenanalyze
[zenpicker]: https://github.com/imazen/zenanalyze
[zenanalyze-api]: https://github.com/imazen/zenanalyze
[imazen-26]: https://github.com/imazen/imazen-26
[archmage]: https://github.com/imazen/archmage
[magetypes]: https://github.com/imazen/archmage
[magemath]: https://github.com/imazen/archmage
[enough]: https://github.com/imazen/enough
[how-far]: https://github.com/imazen/how-far
[how-far-really]: https://github.com/imazen/how-far
[whereat]: https://github.com/lilith/whereat
[zenbench]: https://github.com/imazen/zenbench
[winarm-cpufeatures]: https://github.com/imazen/winarm-cpufeatures
[cargo-copter]: https://github.com/imazen/cargo-copter
[cargo-read]: https://github.com/imazen/cargo-read
[Imageflow]: https://github.com/imazen/imageflow
[Imageflow Server]: https://github.com/imazen/imageflow-dotnet-server
[ImageResizer]: https://github.com/imazen/resizer
[imageflow-dotnet]: https://github.com/imazen/imageflow-dotnet
[imageflow-node]: https://github.com/imazen/imageflow-node
[imageflow-go]: https://github.com/imazen/imageflow-go
