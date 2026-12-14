# zenraw-develop

Pure-Rust, `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc` 12-stage camera RAW image development pipeline producing `zenpixels::PixelBuf` outputs.

Part of the [`zenraw`](https://github.com/imazen/zenraw) workspace. Most applications should depend on the top-level [`zenraw`](https://crates.io/crates/zenraw) crate.

## Pipeline Stages

- `OpcodeList1/2/3` execution (`GainMap`, `FixVignetteRadial`, `FixBadPixels*`, `MapTable`, `MapPolynomial`, `Delta/ScalePerRow/Col`, `WarpRectilinear`, `WarpFisheye`)
- `LinearizationTable`, per-CFA `BlackLevel` + delta H/V, `WhiteLevel` SIMD normalization
- Pre-demosaic white balance
- Demosaicing: SIMD Bayer `Rcd` (default), Bayer `Mlri`, 6×6 X-Trans directional / 2-pass, `Bilinear`, and `LinearRaw`
- Opponent-color Gauss-Seidel highlight reconstruction & optional `NoiseProfile` wavelet denoising
- DNG 1.7.1 dual-illuminant color engine (`ForwardMatrix` / `ColorMatrix` + Bradford), `ProfileGainTableMap`, `ProfileHueSatMap` / `ProfileLookTable`
- `ProfileToneCurve` PCHIP spline or `zentone` (`AgX`, `FilmicSpline`, `Hable`, `Aces`) + `linear-srgb` transfer
- `ActiveArea` / `DefaultCrop`, EXIF orientation 1–8, and measured `ExactDepth` / `FloatClaims`

## AI-Generated Code Notice

Developed with AI coding assistance. Not all code has been manually line-reviewed; review critical paths before production use.

## License

Dual-licensed under [AGPL-3.0-only](https://github.com/imazen/zenraw/blob/main/LICENSE-AGPL3) or [Imazen Commercial](https://github.com/imazen/zenraw/blob/main/LICENSE-COMMERCIAL) (permissive commercial terms starting at $1 for qualifying startups, scaling by revenue/headcount — see [imazen.io/pricing](https://www.imazen.io/pricing)).
