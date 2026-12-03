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

Camera RAW and DNG decoder in pure Rust (`#![forbid(unsafe_code)]`).
Display-ready sRGB output by default (`OutputMode::Develop`, u16); scene-referred
linear f32 is opt-in (`OutputMode::Linear`). Three swappable backends trade camera
coverage against dependency weight.

## Quick start

```toml
[dependencies]
zenraw = "0.2.0"
# Helper crates the zenraw API hands you types from — add the ones you touch:
how-far = "0.1.0"   # optional: progress and cancellation via `Pulse`
zenpixels = "0.2.10" # `PixelBuffer` (what `output.pixels` is)
bytemuck = "1.25.0"  # only for the `cast_slice` byte→f32/u16 views shown below
```

```rust
use zenraw::{decode, RawDecodeConfig};

let data: &[u8] = &[/* RAW file bytes */];
let output = decode(data, &RawDecodeConfig::default(), None)?;
println!("{}x{} {} {}", output.info.width, output.info.height,
    output.info.make, output.info.model);
// output.pixels is a `zenpixels::PixelBuffer`. The default OutputMode::Develop
// produces display-ready u16 sRGB (3×u16 per pixel) — NOT 8-bit and NOT linear.
```

Pick the output representation with `with_output` (`RawDecodeConfig` is
`#[non_exhaustive]`, so configure it with the `with_*` builders, not a struct
literal):

```rust
use zenraw::OutputMode;

// Scene-referred linear f32 (white-balanced, color-matrixed):
let config = RawDecodeConfig::default().with_output(OutputMode::Linear);
let output = decode(data, &config, None)?;
// output.pixels is now f32 linear RGB. (OutputMode::Develop = u16 sRGB [default],
//  OutputMode::CameraRaw = raw camera values as f32, no color processing.)
```

## Output modes

| `OutputMode` | Pixel format (`PixelDescriptor`) | Bytes/channel | Values |
|---|---|---|---|
| `Develop` (default) | `RGB16_SRGB` — display-ready sRGB-encoded | **2 (u16)** | `[0, 65535]`, gamma-encoded, in `with_target` primaries |
| `Linear` | `RGBF32_LINEAR` — scene-referred linear | 4 (f32) | white-balanced + colour-matrixed, clamped to `[0, 1]` (see below) |
| `CameraRaw` | `RGBF32_LINEAR` (primaries `Unknown`) | 4 (f32) | raw camera values, no WB / matrix, **not** clamped to `1.0` |

There is **no 8-bit output mode**: `Develop` is `u16`, so a thumbnail/web
pipeline that wants `u8` sRGB must narrow the u16 samples itself (`v >> 8`, or
`(v as u32 * 255 + 32767) / 65535` for rounding). The
`darktable` backend is the one exception — it returns whatever `darktable-cli`
wrote (`RGB8_SRGB` for its sRGB profile, f32 linear otherwise).

## Reading the pixels out

`output.pixels` is a
[`zenpixels::PixelBuffer`](https://docs.rs/zenpixels/latest/zenpixels/struct.PixelBuffer.html)
— an *untyped* buffer: the element type is not in the Rust type, it is decided
by the `OutputMode` you asked for (table above) and reported by
`output.pixels.descriptor()`. So `into_vec()` / `as_contiguous_bytes()` give you
`u8` bytes whose meaning changes with the mode: pairs of bytes per `u16` sample
under `Develop`, four bytes per `f32` under `Linear` / `CameraRaw`. Reinterpret
them for the channel type the mode produced — interleaved **f32 RGB** for
`Linear` (and `CameraRaw`), interleaved **u16 sRGB** for the default `Develop`.

```rust
use zenraw::{decode, OutputMode, RawDecodeConfig};

let data: &[u8] = &[/* RAW file bytes */];
let config = RawDecodeConfig::default().with_output(OutputMode::Linear);
let output = decode(data, &config, None)?;

let w = output.pixels.width() as usize;
let h = output.pixels.height() as usize;

// The RGB-f32 buffer is tightly packed (stride == width * 12 bytes), so the
// zero-copy `as_contiguous_bytes()` always returns `Some` for this format.
let bytes: &[u8] = output.pixels.as_contiguous_bytes().unwrap();
let rgb: &[f32] = bytemuck::cast_slice(bytes); // 3 floats per pixel, R,G,B

assert_eq!(rgb.len(), w * h * 3);

// Pixel (x, y), channel order R, G, B:
let pixel = |x: usize, y: usize| {
    let i = (y * w + x) * 3;
    (rgb[i], rgb[i + 1], rgb[i + 2])
};
let (r, g, b) = pixel(0, 0);
```

Key facts about the layout and value range (verified against the decode path):

- **Channel order is interleaved `R, G, B`** — three samples per pixel, no
  alpha, in `width * height * 3` order (row-major, top-to-bottom). The pixel
  format is `PixelDescriptor::RGBF32_LINEAR` (`ChannelType::F32`,
  `ChannelLayout::Rgb`, `TransferFunction::Linear`).
- **`OutputMode::Linear` is scene-referred in its transfer function, not in
  its dynamic range** — white-balanced and colour-matrixed, with no tone curve
  and no gamma, but **clamped to `[0, 1]`**. Sensor samples are normalised with
  `clamp(0.0, 1.0)` against the black/white levels, and the combined WB +
  camera→output matrix clamps every component again as it writes it, so
  highlights above the sensor's white level are not preserved and negative
  out-of-gamut components are floored at zero. Values above `1.0` reach the
  output only via `exposure_ev`, which multiplies after the clamp.
- **`OutputMode::CameraRaw` is the mode that keeps values above `1.0`.** Sensor
  samples are normalised with `clamp(0.0, 1.0)`, but demosaicing runs next and
  the Malvar-He-Cutler Laplacian correction floors at zero without a ceiling, so
  high-contrast neighbourhoods overshoot. `Linear` and `Develop` lose that
  overshoot to the colour matrix's clamp; `CameraRaw` skips the colour pipeline
  and keeps it. Samples are always finite and never negative.
- **`OutputMode::Develop` (the default)** is display-ready **u16 sRGB**: read it
  the same way but `bytemuck::cast_slice::<u8, u16>(bytes)` for 3×`u16` per pixel
  in `[0, 65535]`.
- **Don't re-apply gamma.** `Develop` output is already sRGB-encoded. The two
  public helpers in `zenraw::color` split the job in two: `apply_srgb_gamma`
  (linear f32 → sRGB-encoded f32, still `[0, 1]`) and `f32_to_u8_srgb` (a
  plain clamp-and-scale of *already-encoded* `[0, 1]` f32 to `u8` — it applies
  **no** transfer function). Run them in that order on `Linear` output; running
  `apply_srgb_gamma` on `Develop` output double-encodes.

If you'd rather own the bytes (e.g. to hand off to a thread or FFI), use
`output.pixels.copy_to_contiguous_bytes()` for a fresh `Vec<u8>` with stride
padding stripped, or `output.pixels.into_vec()` to consume the buffer. To walk
row by row, `output.pixels.as_slice().row(y)` returns one row's
`width * bytes_per_pixel` bytes. (`width()` / `height()` / `stride()` /
`descriptor()` / `as_contiguous_bytes()` / `copy_to_contiguous_bytes()` /
`as_slice()` are all on `PixelBuffer`.)

## Progress and cancellation

`decode` and `probe` accept
[`Option<&dyn how_far::Pulse>`](https://docs.rs/how-far/0.1.0/how_far/trait.Pulse.html).
Pass `None` when you do not need observation. To keep an existing
[`enough::Stop`](https://docs.rs/enough/latest/enough/trait.Stop.html), pass
`Some(&how_far::StopOnly::borrowed(&token))` instead of `&token`.
Cancellation and deadlines still return `RawError::Stopped`; inspect a
`whereat::At<RawError>` with `.error()`.

For progress, add `how-far = "0.1.0"` and `how-far-along = "0.1.0"`:

```rust
use how_far::{Complete, Total, Unstoppable};
use how_far_along::{Phase, PulseTree};
use zenraw::{decode, RawDecodeConfig, RawError};

let pulse = PulseTree::new(Phase::new("RAW decode", Total::Unknown), Unstoppable);
let observer = pulse.observer(); // Send this to your UI before decoding.
let result = decode(data, &RawDecodeConfig::default(), Some(&pulse));
let output = pulse.complete_classified(result, |e| {
    matches!(e.error(), RawError::Stopped(_))
})?;
```

Read `observer.summary()` while decoding, or use
[`FnPulse`](https://docs.rs/how-far-along/0.1.0/how_far_along/struct.FnPulse.html)
for checkpoint callbacks. Replace `Unstoppable` with your own stop token for
cancellation. The caller owns the final result handoff: zenraw completes its
child phases and leaves the borrowed input pulse open.

Decode phases cover parsing, normalization, RGB reconstruction, color, crop,
orientation and rendering. Completed batches are counted, including partial
final batches; optional work is marked skipped. Equal phase weights give
approximate work progress, not elapsed time or an ETA. Progress reporting does
not change pixel values. The external `rawloader` and `rawler` parsers expose
no interior hook: each parser call is indivisible for cancellation and progress.
`probe` reports one completed operation after parsing and validation.

The zencodec adapter forwards `DecodeJob::with_pulse` to native decode and
its final output-orientation pass, including whole-file incremental decode.
Repeated metadata probes check cancellation without consuming the decode's
progress plan. Cached headers and incremental polls still check the retained
job pulse before output effects. Owned job policies retain child sharing; an
explicit stop is cloned into the combined observer. `with_stop` and `with_pulse` preserve both stop policies.

See the [how-far integration guide](https://github.com/imazen/how-far/blob/main/docs/how-far-integration.md)
for observers, callbacks and result ownership.

## Resource limits & server error handling

Two caps on `RawDecodeConfig` bound what a single decode may cost, and both are
checked against the header *before* any sensor-sized allocation:

| Builder | Default | Rejects with |
|---|---|---|
| `with_max_pixels(n)` | 200,000,000 (200 MP) | `RawError::LimitExceeded(RawLimitKind::Pixels, _)` |
| `with_max_decode_bytes(n)` | 1 GiB | `RawError::LimitExceeded(RawLimitKind::Memory, _)` — the intermediate `RGB f32` working set is `width × height × 12` bytes |

`probe` applies the default 200 MP cap too, so a hostile header can't make even
a metadata-only call report absurd dimensions.

Every fallible call returns `Result<_, whereat::At<RawError>>`: `At` wraps the
error with the source location it was raised at. Call `.error()` to borrow the
`RawError` and match on it (it is `#[non_exhaustive]`, so keep a `_` arm):

```rust
use zenraw::{decode, RawDecodeConfig, RawError, RawLimitKind};

let config = RawDecodeConfig::default()
    .with_max_pixels(50_000_000)
    .with_max_decode_bytes(600 * 1024 * 1024);

match decode(data, &config, None) {
    Ok(output) => { /* … */ }
    Err(e) => match e.error() {
        // Too big for this server's per-request budget — a 413-style reply.
        RawError::LimitExceeded(RawLimitKind::Pixels, msg)
        | RawError::LimitExceeded(RawLimitKind::Memory, msg) => eprintln!("rejected: {msg}"),
        // Bad / truncated / unknown-dialect upload — a 4xx, not a server bug.
        RawError::Malformed(_) | RawError::UnexpectedEof(_)
        | RawError::UnsupportedType(_) | RawError::UnsupportedFeature(_) => eprintln!("bad input: {e}"),
        // Allocation actually failed (distinct from a configured cap).
        RawError::OutOfMemory(_) => eprintln!("out of memory: {e}"),
        // Cancelled via the pulse (see above).
        RawError::Stopped(_) => eprintln!("cancelled"),
        _ => eprintln!("decode failed: {e}"), // Io / Dependency / Buffer / …
    },
}
```

`e.to_string()` includes the location; `e.decompose()` gives you the owned
`RawError` back. With the `zencodec` feature every variant also maps onto
zencodec's `ErrorCategory` (`Image` / `Request` / `Resource` / `Io` /
`Internal` / `Stopped`) via `CategorizedError`, so a format-agnostic pipeline can
classify without matching zenraw's variants.

## Decoding untrusted input (panic safety)

`decode` returns `Result`, and **both backends are panic-isolated**: each wraps
its underlying parser in `std::panic::catch_unwind` and converts a backend panic
into `RawError::Malformed(...)` (and the decode path also rejects inputs shorter
than 64 bytes up front, as `RawError::UnexpectedEof(...)`). So with either backend
a malformed file is *expected* to come back as `Err`, not a host crash.

That guard is not total, and you should not rely on it alone for hostile uploads:

- `catch_unwind` cannot stop an *abort* (a `panic = "abort"` profile, a
  double-panic, or an allocation failure under that profile), and the broader
  decode path has not been exhaustively proven panic-free on adversarial input.

The big sensor-sized allocations (the normalized sensor buffer, the demosaiced
`RGB f32` buffer, and the crop copy) go through a **fallible** allocation path:
an out-of-memory allocation returns `RawError::OutOfMemory` rather than
aborting. Combined with the up-front `with_max_pixels` / `with_max_decode_bytes`
caps (which reject with `RawError::LimitExceeded(RawLimitKind::Pixels | Memory, _)`),
a crafted header that demands gigabytes is rejected before allocating, or fails
gracefully if it slips past. (With the `zencodec` feature, the fallibility is
driven by `ResourceLimits::prefer_fallible_allocations`.)

For a server decoding untrusted RAW, wrap the call so a panic can't take down the
worker — run it on an isolated thread (a panicking thread unwinds without killing
the process) or in your own `std::panic::catch_unwind`, and keep the resource
caps (`with_max_pixels` / `with_max_decode_bytes`) tight:

```rust
let result = std::thread::spawn(move || {
    decode(&data, &config, None)
})
.join(); // `Err(_)` here means the decode thread panicked
```

## Decode pipeline

1. Parse camera RAW/DNG file (via rawloader or rawler)
2. Normalize sensor values using per-channel black/white levels
3. Demosaic Bayer CFA → RGB (Malvar-He-Cutler by default, bilinear available)
4. Demosaic X-Trans 6×6 CFA → RGB (bilinear, rawler backend only)
5. Apply white balance coefficients
6. Apply camera → XYZ → sRGB color matrix
7. Crop to active area (from camera metadata)
8. Apply EXIF orientation (rotation/flip)
9. `Develop` only: sRGB transfer function + quantise to u16

## Backends

| Backend | Feature | Cameras | Formats | Notes |
|---------|---------|---------|---------|-------|
| **rawloader** | `rawloader` (default) | ~200 | Bayer only | Lightweight, LGPL-2.1. No 10-bit lossless-JPEG DNGs (iPhone ProRAW) — see below |
| **rawler** | `rawler` | ~300+ | Bayer + X-Trans, CR3, JXL DNG, 10-bit LJPEG DNG | Broader support, LGPL-2.1 |
| **darktable** | `darktable` | 900+ | Everything darktable handles | Shells out to darktable-cli |

When both `rawloader` and `rawler` are enabled, `rawler` takes priority.
The darktable backend is independent — it delegates the entire pipeline to
darktable-cli and returns its processed output.

**iPhone ProRAW / 10-bit lossless-JPEG DNGs need `rawler`.** The default
`rawloader` backend does not decode DNGs whose lossless-JPEG tiles use a
10-bit sample precision (`sof.precision 10`) — the common iPhone 15/16 Pro
ProRAW case. zenraw contains the resulting upstream panic and returns
`RawError::Malformed`, so nothing crashes, but the file does not decode.
Build with `--features rawler` for those files; rawler can also be used
**without** rawloader (`--no-default-features --features "std,rawler"`) to
drop the extra dependency.

## Supported formats

| Format | Extensions | Backend |
|--------|-----------|---------|
| Adobe DNG | `.dng` | rawloader, rawler |
| Canon | `.cr2`, `.cr3` | rawloader (CR2), rawler (CR2+CR3) |
| Nikon | `.nef`, `.nrw` | rawloader, rawler |
| Sony | `.arw`, `.srf`, `.sr2` | rawloader, rawler |
| Fujifilm | `.raf` | rawler (X-Trans + Bayer) |
| Panasonic/Leica | `.rw2` | rawloader, rawler |
| Pentax | `.pef` | rawloader, rawler |
| Olympus | `.orf` | rawloader, rawler |
| Hasselblad | `.3fr` | rawloader, rawler |
| Phase One | `.iiq` | rawloader, rawler |
| Epson | `.erf` | rawloader, rawler |

Plus many more via rawler. Detection works on file content, not extension.

## Features

| Feature | Default | Description |
|---------|---------|-------------|
| `std` | yes | Enable std (required for darktable, rawler) |
| `rawloader` | yes | rawloader decode backend |
| `ultrahdr` | yes | UltraHDR gain map support via ultrahdr-core |
| `rawler` | no | rawler decode backend (broader camera support) |
| `darktable` | no | darktable-cli backend (requires darktable installed) |
| `exif` | no | EXIF metadata extraction via kamadak-exif |
| `xmp` | no | XMP metadata extraction |
| `apple` | no | Apple APPLEDNG/AMPF metadata (implies `exif` + `xmp`) |
| `zencodec` | no | zencodec trait integration (DecoderConfig, ImageInfo) |
| `inventory` | no | Structural byte inventory using zenmeta; includes `zencodec` |

## Configuration

`RawDecodeConfig` is `#[non_exhaustive]`; build it with the `with_*` builders:

```rust
use zenraw::{RawDecodeConfig, DemosaicMethod, OutputMode, OutputPrimaries};

let config = RawDecodeConfig::default()
    .with_demosaic(DemosaicMethod::MalvarHeCutler) // or Bilinear
    .with_output(OutputMode::Linear)               // Develop (u16 sRGB, default) | Linear (f32) | CameraRaw (f32)
    .with_target(OutputPrimaries::DisplayP3)       // Srgb (default) | DisplayP3 | Bt2020 (Develop/Linear only)
    .with_exposure_ev(0.0)                          // exposure compensation in stops (2^ev); Develop/Linear only
    .with_wb([1.0, 1.0, 1.0])                       // override the as-shot white balance (RGB multipliers)
    .with_crop(true)                               // use the camera's crop / active area
    .with_orientation(true)                        // apply the EXIF rotation/flip
    .with_max_pixels(120_000_000)                  // reject images above this (width × height); default 200 MP
    .with_max_decode_bytes(1024 * 1024 * 1024);    // cap the intermediate RGB-f32 working set; default 1 GiB
```

## zencodec integration

With the `zencodec` feature, zenraw implements `DecoderConfig` for use in
format-agnostic decode pipelines. Two format definitions are exported:
`DNG_FORMAT` and `RAW_FORMAT`.

```rust
use zenraw::RawDecoderConfig;
use zencodec::decode::DecoderConfig;

let config = RawDecoderConfig::new();
let job = config.job();
let info = job.probe(data)?;
println!("{}x{}, orientation={}", info.width, info.height, info.orientation());
```

The zencodec integration populates `ImageInfo` with orientation, bit depth, and
XMP metadata (when the `xmp` feature is enabled), honors `OrientationHint`
(default `Preserve`), and routes allocations through
`ResourceLimits::prefer_fallible_allocations`. The adapter also implements
`estimate_decode_resources`, predicting peak memory (≈ 3× the `RGB f32` working
set plus fixed overhead), serial threading, and wall-time for resource-aware
schedulers.

Incremental decode separates header availability from pixel availability:
`HeaderReady` can arrive from a prefix, while all pixels wait for the complete
compressed source. The driver retains that source; this is whole-file buffering,
not bounded-memory row streaming. Known lengths are admitted before further
requests. Unknown-length requests stop at the input cap plus one EOF lookahead
byte, subject to the memory ceiling; driver read-ahead needs its own buffer
policy. If EOF cannot be established within the memory budget, decoding refuses
instead of asking for a larger buffer. Admission estimates the compressed input
plus decoded output together; backend temporaries are not a tracked allocation
total. `max_output_bytes` applies to encoded output and is not a decoded-pixel cap.

<!-- crates.io:skip-start -->
## Benchmarks

zenraw ships two profiling harnesses rather than a cross-codec comparison:
`benches/decode_bench.rs` (decode + probe throughput, via [zenbench]) and
`examples/heaptrack_decode.rs` (heap-allocation profile). Both run against a
local RAW corpus that isn't committed — RAW files are large and licensing-
encumbered — so fetch one public sample per format with `just fetch-samples`
(pulls from [raw.pixls.us](https://raw.pixls.us)), then `just bench` or
`just heaptrack-decode`. Methodology and exact repro live in
[benchmarks/README.md](https://github.com/imazen/zenraw/blob/main/benchmarks/README.md).

No throughput numbers are committed here — they are hardware-dependent; reproduce
them locally with the commands above.
<!-- crates.io:skip-end -->

## AI-Generated Code Notice

Developed with Claude (Anthropic). Not all code manually reviewed.
Review critical paths before production use.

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
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · [zenavif] · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [zentiff] · **zenraw** · [ultrahdr] |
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
[ultrahdr]: https://github.com/imazen/ultrahdr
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
