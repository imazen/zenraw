# zenraw-cameras

Pure-Rust, `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc` camera metadata registry (`CameraDb` dependency-injection trait), empirical sensor geometry facts (`BuiltinCameraDb`), runtime Adobe `.dcp` (DNG Camera Profile) parser (`parse_dcp`), and parametric lens correction descriptors.

Part of the [`zenraw`](https://github.com/imazen/zenraw) workspace. Most applications should depend on the top-level [`zenraw`](https://crates.io/crates/zenraw) crate.

## AI-Generated Code Notice

Developed with AI coding assistance. Not all code has been manually line-reviewed; review critical paths before production use.

## License

Dual-licensed under [AGPL-3.0-only](https://github.com/imazen/zenraw/blob/main/LICENSE-AGPL3) or [Imazen Commercial](https://github.com/imazen/zenraw/blob/main/LICENSE-COMMERCIAL) (permissive commercial terms starting at $1 for qualifying startups, scaling by revenue/headcount — see [imazen.io/pricing](https://www.imazen.io/pricing)).
