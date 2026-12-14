# zenraw Roadmap

Current state: **v0.4.0** — pure-Rust, `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc` camera RAW and DNG workspace (`zenraw-parse`, `zenraw-cameras`, `zenraw-develop`, `zenraw`).

## Shipped in v0.4.0

### Container & Sensor Decoders (`zenraw-parse`)
- **TIFF 6.0 / BigTIFF / TIFF-EP** hardened IFD parser with cycle detection, 64-bit bounds checks, fallible allocations (`bytemuck::allocation`), and strict `DecodeLimits`.
- **Adobe DNG 1.0–1.7.1**: Uncompressed (8–16 bit packed & aligned, IEEE f16/f24/f32), LJPEG-92 (ITU-T T.81 Annex H, predictors 1..=7, `DRI`/RST markers, `Al` point transform, `ssss == 16`, 1×1 & subsampled MCUs), Deflate + Predictors 2/3 (`zenflate`), optional Lossy JPEG tiles (`jpeg` via `zenjpeg`), optional JPEG XL tiles (`jxl` via `zenjxl-decoder`), Apple ProRAW & Samsung Expert RAW `LinearRaw`, `OpcodeList1`/`2`/`3`, and `ProfileGainTableMap` (DNG 1.6).
- **Canon CR2**: 12/14-bit sliced LJPEG-92 Bayer with optical-black border measurement, 4:2:2/4:2:0 sRAW/mRAW, and Canon MakerNotes (`SensorInfo`, `ColorData`).
- **Nikon NEF**: 12/14-bit uncompressed packed & 16-bit LE/BE, 12/14-bit lossless Huffman, Lossy Type 1 & Type 2 curves, Nikon MakerNotes (`WB_RBLevels`, `ColorBalance`, `BlackLevel`, `CropHiSpeed`), and opt-in `nikon-he` feature (`ticoraw`) for Nikon High Efficiency (HE/HE\*).
- **Sony ARW**: ARW 1.0 column-major Huffman + Minolta `\0MRI`, ARW 2.x 16-pixel block-delta + `SonyToneCurve` + 14-bit uncompressed, ARW 4.0 tiled LJPEG-92 Bayer 4-component & 15-bit 4:2:0 YCbCr, and decrypted `SR2SubIFD` tags including embedded `0x7800` camera-to-sRGB matrix.
- **Fujifilm RAF**: Bayer & 6×6 X-Trans, 12/14-bit LSB-packed & 16-bit uncompressed, 14-bit lossless `"IS"` Golomb-Rice compressed X-Trans & Bayer, `FujiIFD` black/WB/CFA extraction.
- **Pentax PEF**: 12/14-bit lossless Huffman (`65535`) + packed (`1`/`32773`), `"AOC\0"` / `"PENTAX \0"` MakerNotes.
- **Panasonic / Leica RW2 / RWL**: `II\x55\x00`, V4 rotated 16 KiB chunk 14-pixel delta bitstream + uncompressed fallback, all 4 Bayer phases, `+15` pedestal-corrected black levels.
- **Olympus / OM System ORF**: `IIRO` 12-bit adaptive Rice-Golomb + 2D gradient-switched Bayer predictor, `IIRS` two-field interlaced 12-bit BE packed strips, modern `0x2040` `ImageProcessing` & legacy `OLYMP` MakerNotes with embedded camera-to-sRGB matrix.
- **Generic TIFF-EP / Leaf MOS**: Strips & tiles (`Compression` 1/6/7/99/32773) and recursive Leaf `"PKTS"` metadata.
- **Metadata & Previews**: Pure-Rust EXIF/DNG tag reader & embedded JPEG preview extractor (`exif`), `no_std` XMP locator (`xmp`), Apple ProRAW/AMPF HDR gain-map extractor (`apple`), and optional structural byte inventory (`inventory` via `zenmeta`).

### Camera Profiles (`zenraw-cameras`)
- Dependency-injected `CameraDb` trait, `BuiltinCameraDb` empirical sensor geometry facts, runtime Adobe `.dcp` (DNG Camera Profile) reader (`parse_dcp` / `RawDecodeConfig::with_dcp`), and parametric lens correction descriptors.

### Development Pipeline (`zenraw-develop`)
- **Normalization**: `LinearizationTable`, per-CFA `BlackLevel` + `BlackLevelDeltaH`/`V`, `WhiteLevel`, and `#[attune]` SIMD `u16` Bayer / uniform `f32` fast paths.
- **DNG Opcodes**: `OpcodeList1`, `OpcodeList2`, and `OpcodeList3` execution including `GainMap`, `FixVignetteRadial`, `FixBadPixelsConstant`/`List`, `MapTable`, `MapPolynomial`, `Delta/ScalePerRow/Col`, `WarpRectilinear`, and `WarpFisheye` (4×4 Catmull-Rom bicubic with per-plane lateral CA).
- **Pre-demosaic White Balance & Demosaic**: SIMD Bayer `Rcd` (default, 3-row/5-row rolling buffers), Bayer `Mlri` (LMMSE directional Green + Guided Residual Interpolation + edge-gated chroma median), 6×6 X-Trans 4-axis directional (`Rcd`) and 2-pass homogeneity-guided (`Mlri`), `Bilinear`, and `LinearRaw` pass-through.
- **Highlights & Denoising**: Opponent-color (`Y, C1, C2`) Gauss-Seidel highlight reconstruction (`HighlightMode::Reconstruct`) and optional `NoiseProfile`-driven 2-level B3 À-Trous wavelet denoiser (`DenoiseConfig`).
- **Color & Tone**: DNG 1.7.1 dual-illuminant mired interpolation, `ForwardMatrix` (preferred) / `ColorMatrix` + Bradford chromatic adaptation, `ProfileGainTableMap`, `ProfileHueSatMap` & `ProfileLookTable` (3D ProPhoto HSV LUT), `BaselineExposure` + user EV, `ProfileToneCurve` PCHIP spline or `zentone` (`AgX`, `FilmicSpline`, `Hable`, `Aces`), gamut soft-clip, `OutputPrimaries` (`Srgb`, `DisplayP3`, `Bt2020`), `linear-srgb` transfer, crop, EXIF orientation 1–8, and `zenpixels::PixelBuf` with measured `ExactDepth` / `FloatClaims`.

### Integration & Quality
- `zencodec 0.2` adapter (`DNG_FORMAT`, `RAW_FORMAT`, `RawDecoderConfig`, `OrientationHint`, `RawIncremental` admission, `estimate_decode_resources`, optional `inventory`).
- Cooperative cancellation & progress via `how-far` (`<= 20 ms` latency), traced errors via `whereat::At`, `wasm32` (`+simd128`) support, and `zenbench` benchmark suite.

## Planned / Future

### Additional Camera Formats & Variants
- Additional TIFF-EP variants (Hasselblad `.3fr`, Phase One `.iiq`, Kodak `.dcr`, Epson `.erf`, Sigma, Samsung SRW).
- Nikon Lossy/Lossless 14-bit edge cases and newer split-compressed vendor variants as verified CC0 samples become available.
- Expanded `BuiltinCameraDb` empirical sensor geometry and optional ColorChecker-calibrated camera profiles.

### Streaming & Memory Footprint
- Bounded-memory row/strip streaming decode for very large (100+ MP) medium-format files where the container layout permits sequential strip reads without buffering the entire sensor plane.

### Performance & SIMD
- `#[attune]` SIMD vectorization for `Mlri`, 6×6 X-Trans directional passes, wavelet denoising, and 4×4 Catmull-Rom warp resampling.
- Cross-ISA profiling and tuning on Apple Silicon (NEON), Linux aarch64 (Neoverse), AVX-512 (`+v4`), and WASM relaxed SIMD.

### Output & Authoring
- Linear DNG writer for lossless archival export.
- Optional dual-demosaic blending (detail-preserving directional demosaic in high-contrast regions blended with smoother interpolation in flat regions).
- External lens-profile adapter hooks over `zenraw_cameras::LensCorrection` for non-DNG cameras that omit embedded distortion/vignette opcodes.
