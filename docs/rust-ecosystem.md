# Rust RAW Processing Ecosystem

Overview of Rust crates in the camera RAW / DNG ecosystem and where `zenraw` fits.

## Peer Crates

- **`rawler` / `dnglab`** (https://github.com/dnglab/dnglab): Comprehensive pure-Rust RAW/DNG converter and decoder supporting 500+ cameras, CR3, DNG reading and writing, and a TOML camera database. Great choice when you want a full DNG converter CLI or broad legacy camera coverage.
- **`rawloader`** (https://github.com/pedrocr/rawloader): Focused, lightweight pure-Rust raw sensor sample extractor (~200 cameras) providing black/white levels, WB multipliers, color matrices, and CFA metadata without a full development pipeline.
- **`rsraw`** (https://crates.io/crates/rsraw): Safe Rust FFI bindings to the mature C++ LibRaw library for applications that can link native C++ and want LibRaw's extensive camera catalog.
- **`ticoraw`** (https://crates.io/crates/ticoraw): Compact `#![no_std]` `#![forbid(unsafe_code)]` decoder for Nikon High Efficiency (HE/HE\*) strips — used as an opt-in Cargo feature (`nikon-he`) in `zenraw`.
- **`bayer`** (https://github.com/wangds/libbayer): Small utility crate for basic Bayer demosaicing (bilinear / nearest-neighbor).
- **`quickraw`** (https://github.com/RawLabo/quickraw): Compact pure-Rust RAW render library focused on fast integer previews.
- **`dng`** (https://lib.rs/crates/dng): DNG file writing utilities.

## Where `zenraw` Fits

`zenraw` is built specifically for server-side, embedded, and WASM imaging pipelines inside the Imazen / Zen codec ecosystem:

- **End-to-end pure Rust with `#![forbid(unsafe_code)]`** and `#![no_std]` + `alloc` across parsing, camera profile loading, and 12-stage development.
- **Photography-grade development**: pre-demosaic white balance, SIMD RCD & MLRI Bayer + directional/2-pass X-Trans demosaicing, DNG `OpcodeList1/2/3` (`GainMap`, `FixVignetteRadial`, `WarpRectilinear`, `WarpFisheye`), opponent-color highlight reconstruction, `NoiseProfile`-driven wavelet denoising, full DNG 1.7.1 dual-illuminant color science, `ProfileGainTableMap`, `ProfileHueSatMap`/`LookTable`, and `zentone` tone curves.
- **Server & pipeline safety**: strict `DecodeLimits` checked before allocation, fallible allocations, cooperative `how-far` cancellation (`<= 20 ms`), `whereat` location-traced errors, `zenpixels::PixelBuf` output, and `zencodec 0.2` trait integration.
- **Dependency-injected camera metadata**: `CameraDb` trait + runtime Adobe `.dcp` loading rather than bundling a monolithic external camera database.
