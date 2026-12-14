# zenraw Architecture (v0.4)

`zenraw` v0.4 is a pure-Rust camera RAW/DNG parser and 12-stage photography development pipeline organized as a 4-crate Cargo workspace.

## Core Architectural Invariants

- **`#![forbid(unsafe_code)]`** across all workspace crates (zero `unsafe`).
- **Zero subprocesses**: pure in-process Rust parsing and development (no `std::process::Command` in library code).
- **`#![no_std]` + `alloc`** core across all 4 crates (`std` enabled by default and opt-out via `default-features = false`).
- **Strict resource limits & fallible allocations**: `DecodeLimits` checked before pixel/bitstream allocation; large buffers use `bytemuck::allocation::try_zeroed_vec`.
- **Cooperative cancellation & progress**: `how-far` / `enough` (`<= 20 ms` cancellation latency, single-poll stops never swallowed).
- **Traced errors**: `whereat::At<E>` with `define_at_crate_info!()`, `at!()`, `at_crate!()`, and `.map_err_at(...)`.
- **Zen supply chain**: built on `zenpixels 0.6`, `zencodec 0.2`, `linear-srgb 0.7`, `zentone 0.3`, `zenflate 0.6`, optional `zenjpeg 0.9` (`jpeg`), optional `zenjxl-decoder 0.3` (`jxl`), optional `zenmeta 0.1` (`inventory`), optional `ticoraw 0.2` (`nikon-he`), and internal `archmage` / `magetypes` / `magemath` (never exposed in public signatures).

## Workspace Crate Split

```text
zenraw (facade + EXIF/XMP/Apple helpers + zencodec 0.2 adapter)
├── crates/zenraw-parse     # Container, IFD, MakerNotes, XMP, DNG opcodes, LJPEG-92, sensor decoders
├── crates/zenraw-cameras   # CameraDb DI trait, empirical sensor facts, runtime .dcp reader, lens descriptors
└── crates/zenraw-develop   # 12-stage RAW development pipeline (normalize, opcodes, demosaic, highlight, denoise, color, tone, orient)
```

1. **`zenraw-parse`**: Hardened TIFF 6.0 / BigTIFF / ORF / RW2 IFD parser (cycle detection, 64-bit bounds checks), format classifier, ITU-T T.81 Annex H LJPEG-92 decoder (10-bit fast Huffman LUT, predictors 1..=7, `DRI`/RST markers, `Al` point transform, `ssss == 16`, 1×1 & subsampled MCUs), 1..=16-bit & f16/f24/f32 unpackers + predictors 2/3, DNG OpcodeList 1/2/3 parser, `ProfileGainTableMap` (DNG 1.6), `no_std` XMP extractor, EXIF/DNG tag reader & preview extractor, Apple MPF HDR gain-map extractor, and vendor RAW decoders:
   - Adobe DNG 1.0–1.7.1 (Uncompressed, LJPEG-92, Deflate via `zenflate`, optional Lossy JPEG via `zenjpeg`, optional JXL via `zenjxl-decoder`)
   - Canon CR2 (12/14-bit sliced LJPEG-92 Bayer + 4:2:2/4:2:0 sRAW/mRAW)
   - Nikon NEF (12/14-bit uncompressed, lossless Huffman, Lossy Type 1 & Type 2 curves, opt-in `nikon-he` via `ticoraw`)
   - Sony ARW (ARW 1.0, ARW 2.x compressed/uncompressed, ARW 4.0 tiled LJPEG-92 Bayer & 15-bit YCbCr, decrypted `SR2SubIFD`)
   - Fujifilm RAF (Bayer & 6×6 X-Trans, uncompressed & 14-bit lossless `"IS"` Golomb-Rice)
   - Pentax PEF (12/14-bit Huffman `65535` + packed `1`/`32773`)
   - Panasonic / Leica RW2 / RWL (`II\x55\x00` V4 rotated-chunk 14-pixel delta + uncompressed)
   - Olympus / OM System ORF (`IIRO` adaptive Rice-Golomb + `IIRS` interlaced 12-bit BE + uncompressed)
   - Generic TIFF-EP & Leaf `.mos` (`Compression` 1/6/7/99/32773 + `"PKTS"` metadata)
2. **`zenraw-cameras`**: Dependency-injected `CameraDb` trait, `BuiltinCameraDb` empirical sensor geometry table (e.g. BGGR overrides for tagless Pentax PEF / Olympus E-M1 bodies), runtime Adobe `.dcp` profile reader (`parse_dcp`), and parametric lens correction descriptors (`DistortionModel`, `VignetteModel`, `TcaModel`).
3. **`zenraw-develop`**: 12-stage photography development pipeline outputting `zenpixels::PixelBuf` with measured `ExactDepth` (integer modes) or `FloatClaims` (float modes) and `#[attune]` SIMD kernels.
4. **`zenraw` (root)**: Ergonomic public API (`classify`, `is_raw_file`, `probe`, `probe_with_limits`, `parse_raw`, `decode`, `decode_with_db`), `RawDecodeConfig` builder, `exif` / `xmp` / `apple` metadata helpers, `how-far` multi-stage progress, and optional `zencodec 0.2` adapter (`DNG_FORMAT`, `RAW_FORMAT`, `RawDecoderConfig`, `OrientationHint`, `RawIncremental`, `estimate_decode_resources`, optional `inventory`).

## 12-Stage RAW Development Pipeline

1. **DNG OpcodeList 1** (`opcodes.rs`): Pre-linearization sensor opcodes when present (`FixBadPixels*`, `MapTable`, `MapPolynomial`, `GainMap`, `Delta/ScalePerRow/Col`).
2. **Linearization & Normalization** (`normalize.rs`): `LinearizationTable`, per-CFA `BlackLevel` + `BlackLevelDeltaH`/`V`, `WhiteLevel`, `#[attune]` SIMD normalization for uniform `f32` and 2×2-phase `u16` Bayer/CFA (bit-exact across x86-64-v3, NEON, WASM128, scalar).
3. **DNG OpcodeList 2** (`opcodes.rs`): Sensor-space linear opcodes before demosaic (`GainMap` lens shading, `FixVignetteRadial`, `FixBadPixels*`, `MapTable`, `MapPolynomial`, `Delta/ScalePerRow/Col`).
4. **Pre-Demosaic White Balance**: Scaled `1 / cam_neutral` (normalized `min == 1.0`) for neutral CFA gradients.
5. **Demosaic** (`demosaic/`): SIMD Bayer `Rcd` (default), high-accuracy LMMSE + Guided Residual Interpolation Bayer `Mlri`, 4-axis directional (`Rcd`) and 2-pass homogeneity-guided (`Mlri`) 6×6 X-Trans, `Bilinear`, and direct `LinearRaw`/`Monochrome` passthrough.
6. **DNG OpcodeList 3** (`opcodes.rs`): Post-demosaic opcodes including `WarpRectilinear` (Brown-Conrady radial/tangential + per-plane lateral CA) and `WarpFisheye` via 4×4 Catmull-Rom bicubic resampling.
7. **Highlight Reconstruction** (`highlight.rs`): `Clip`, `Unclip`, or `Reconstruct` (opponent-color `Y, C1, C2` 12-pass Gauss-Seidel chroma diffusion from unclipped boundaries + unclipped-channel luminance recovery).
8. **Wavelet Denoising** (`denoise.rs`): Optional `DenoiseConfig` (`Off` default, `Auto` via DNG `NoiseProfile` `0xC761`, or manual sigma) — in-place opponent-color 2-level B3 À-Trous wavelet with non-negative Garrote shrinkage.
9. **DNG 1.7.1 Color Engine** (`color.rs`): Dual-illuminant iterative CCT/mired interpolation, `AnalogBalance`, `CameraCalibration1/2`, `ForwardMatrix1/2` (preferred) or `ColorMatrix1/2` + Bradford chromatic adaptation (single-WB guarantee, cleanly factoring out pre-demosaic WB), `ProfileGainTableMap` (DNG 1.6), `ProfileHueSatMap` & `ProfileLookTable` (3D ProPhoto HSV trilinear LUT), and `BaselineExposure` + user EV.
10. **Gamut Mapping & Tone Curve** (`tone.rs`): `zentone` gamut soft-clip, embedded DNG `ProfileToneCurve` (4097-entry Fritsch-Carlson PCHIP spline) or `zentone` linearized `AgX` / `FilmicSpline` / `Hable` / `Aces`.
11. **ActiveArea / DefaultCrop & EXIF Orientation** (`orient.rs`): Exact `ActiveArea` + `DefaultCropOrigin`/`Size` crop and EXIF 1..=8 orientation.
12. **Display Encoding & Claims**: `linear-srgb` SIMD sRGB encoding into `zenpixels::PixelBuf` with measured `ExactDepth` (u8/u16) or `FloatClaims` (f32).

## Verification Strategy

- **Deterministic CI suite**: Synthetic DNG/TIFF-EP/PEF/DCP round-trips, Deflate + Predictor 2/3, 10-bit packed + `ExactDepth` + `GainMap`, `OpcodeList1/2/3`, `how-far-really` <= 20 ms cancellation latency audit, streaming (`RawIncremental`) vs one-shot parity, SIMD token-permutation parity (`_dev`), `zencodec-testkit` contract checks, and fuzz regression seeds.
- **Dev/test-only sensor oracle**: Out-of-process LibRaw 0.22.3 (`unprocessed_raw` / `4channels -B` / `dcraw_emu`) invoked explicitly via `ZENRAW_ORACLE_TEST=1 cargo test --test libraw_oracle` enforcing 0-LSB raw sample parity across CC0 camera corpora (zero LibRaw dependency or `Command` in library code).
- **Fuzzing**: Dedicated `cargo-fuzz` targets under `fuzz/` covering every container, bitstream, metadata, and development parser with bounded `DecodeLimits`.
