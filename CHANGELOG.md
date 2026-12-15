# Changelog

[![commits since latest release](https://img.shields.io/github/commits-since/imazen/zenraw/latest?style=flat-square)](https://github.com/imazen/zenraw/releases)

## [Unreleased]

## [0.4.0] - 2026-12-14

Complete pure-Rust rewrite into a 4-crate `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc` workspace, replacing all third-party RAW decoder backends (`rawloader`, `rawler`, `darktable-cli`, `kamadak-exif`) with native in-process format parsers and a DNG-aware photography development pipeline.

### Highlights & Architecture

- **Four-crate modular workspace:**
  - `zenraw-parse` — `#![no_std]` + `alloc` TIFF/BigTIFF/RAF/MakerNote container, LJPEG-92, DNG opcode, EXIF, XMP, Apple gain-map, and manufacturer bitstream decoders.
  - `zenraw-cameras` — Dependency-injected `CameraDb` trait, built-in camera matrix/black-level/crop specs, parametric lens correction descriptors, and runtime Adobe `.dcp` profile reader (`parse_dcp`).
  - `zenraw-develop` — `#![no_std]` + `alloc` SIMD photography development pipeline (`archmage` `#[attune]` + `magetypes` + `magemath` + `zentone` 0.3 + `linear-srgb` 0.7).
  - `zenraw` — High-level facade (`probe`, `parse_raw`, `decode`, `decode_with_db`), feature-gated metadata (`exif`, `xmp`, `apple`), and `zencodec` 0.2 / `inventory` integration.
- **Native camera format parsers (90 zero-LSB sensor comparisons against LibRaw 0.22.3):**
  - **Adobe DNG:** Uncompressed 8–16-bit, LJPEG-92 (8–16-bit tiled/striped, 1/3-spp including Apple ProRAW 10-bit), monochrome `LinearRaw`, `ProfileGainTableMap`, `OpcodeList1/2/3`, odd `ActiveArea` CFA/black-level alignment, and D65 daylight fallback when `AsShotNeutral`/`AsShotWhiteXY` are absent.
  - **Canon CR2:** 12/14-bit sliced LJPEG-92 Bayer, optical black and Canon MakerNote WB.
  - **Nikon NEF:** 12/14-bit uncompressed, Lossy1, Lossy2, and Lossless Huffman; opt-in Nikon High Efficiency HE behind default-off `nikon-he` feature (`ticoraw`).
  - **Sony ARW:** ARW 1.0 (DSLR-A100 MRW), ARW 2.x 12/14-bit lossy (including zero-origin `0x7010` tone curve knots) & uncompressed, ARW 4.0 lossless tiled Bayer & YCbCr, encrypted SR2SubIFD.
  - **Fujifilm RAF:** 12/14-bit uncompressed Bayer & X-Trans I/II, lossless compressed IS X-Trans III/IV.
  - **Panasonic/Leica RW2/RWL:** V4 block compression.
  - **Olympus/OM System ORF:** 12-bit interlaced (`IIRS`) and 12-bit predictive compressed (`IIRO`).
  - **Pentax PEF & TIFF-EP/Leaf MOS:** 12/14-bit packed and lossless Huffman PEF; Leaf Aptus MOS lossless JPEG sensor data and PKTS metadata.
- **Photography development pipeline (`zenraw-develop`):**
  - Supports selected operations in `OpcodeList1` (pre-linearization), `OpcodeList2` (linear sensor), and `OpcodeList3` (post-demosaic), including `WarpRectilinear`, `WarpFisheye`, `GainMap`, `FixVignetteRadial` and bad-pixel corrections.
  - Demosaic algorithms: SIMD **Ratio-Corrected Demosaicing (`DemosaicMethod::Rcd`, default)** and **LMMSE + Guided Residual Interpolation (`DemosaicMethod::Mlri`)** for Bayer; 4-axis directional and 2-pass homogeneity-guided demosaic for 6×6 Fujifilm X-Trans; fast `Bilinear`.
  - Opponent-color highlight reconstruction (`HighlightMode::Reconstruct` / `Clip` / `Unclip`) and `NoiseProfile`-driven undecimated À-Trous wavelet denoiser (`DenoiseConfig`).
  - `RawDecodeConfig::fast()` and `DevelopConfig::fast()` use highlight clipping and a linear tone response before the output transfer. The default retains highlight reconstruction and uses AgX when no DNG profile curve is available.
  - DNG 1.7.1 dual-illuminant mired solver with preferred `ForwardMatrix` and fallback `ColorMatrix` + Bradford chromatic adaptation, `ProfileHueSatMap` & `ProfileLookTable` 3D HSV LUTs, `ProfileGainTableMap`, `zentone` 0.3 tone mapping (`AgX`, `FilmicSpline`, `Hable`, `Narkowicz`, PCHIP `ProfileToneCurve`), and `OutputMode::DevelopU8` (8-bit sRGB) alongside `Develop` (16-bit sRGB), `Linear`, `LinearExtended`, and `CameraRaw`.
- **Metadata, `zencodec`, cancellation & verification:**
  - Pure-Rust `#![no_std]` + `alloc` `zenraw::exif` (`read_metadata`, `extract_dng_preview`, `is_ampf`), `zenraw::xmp`, and hardened `zenraw::apple::extract_gain_map` (eliminating `kamadak-exif`).
  - Native `zenraw::inventory` walker on `zenmeta::ifd::walk` (`DecodeJob::inventory`), `zencodec` 0.2 `At<CodecError>` error envelope preserving `ErrorCategory` across `dyn` erasure, `estimate_decode_resources` for frame-buffer memory and serial decode time, and 0-LSB pixel parity across one-shot, `push_decoder`, and chunked `RawIncremental`.
  - Cooperative `how-far` cancellation with a 20 ms checkpoint test on 1 MP Bayer and X-Trans fixtures. The error types implement `enough::AsStopReason`.
  - The 1 GiB default working-memory budget includes TIFF directories, copied metadata, codec scratch, and live sensor, RGB and output buffers. Nikon NRW, Nikon HE*, Sony SRF/SR2 and Fujifilm compressed Bayer RAF return typed unsupported errors.
  - **Performance:** Nikon NEF word refills and Huffman prefix decoding reduce sensor latency. Full-width DNG rows unpack directly into the sensor buffer. Highlight reconstruction uses SIMD while preserving the original sweep order and pixel values. See the [development preset comparison](https://github.com/imazen/zenraw#development-presets).
  - **Fuzzing & portability:** 15 ASAN `libFuzzer` targets covering every parser, metadata extractor, and `inventory` (6.6M+ runs, 0 crashes/panics); verified on `wasm32-unknown-unknown` (+`simd128`), bare-metal `aarch64-unknown-none`, `thumbv7em-none-eabihf`, `i686`, and `s390x`.

### Breaking changes from 0.3.0

- **Removed features & legacy backends:** `rawloader`, `rawler`, `darktable`, and `ultrahdr` features are removed. The default feature is `std`. Nikon High Efficiency decoding uses the opt-in `nikon-he` feature. Canon CR3 is no longer decoded by `zenraw`. `xmp` is now `no_std` and no longer implies `std`.
- **Encapsulated structs (private fields + accessors):** `RawInfo` and `RawDecodeOutput` fields are now private with getter methods (`output.pixels()`, `output.into_pixels()`, `output.info()`, `info.width()`, `info.height()`, `info.make()`, `info.model()`, `info.noise_profile()`, etc.).
- **Demosaic enum variants:** `DemosaicMethod::MalvarHeCutler` is replaced by `DemosaicMethod::Rcd` (default) and `DemosaicMethod::Mlri` (`DemosaicMethod::Bilinear` remains).
- **Removed legacy modules & error variant:** `zenraw::darktable`, `zenraw::demosaic`, `zenraw::decode`, `zenraw::dng_render`, and `RawError::Dependency` are removed; domain types are re-exported cleanly at the `zenraw` root (`OutputMode`, `OutputPrimaries`, `DemosaicMethod`, `SensorLayout`, `FileFormat`, `DecodeLimits`, `DcpProfile`, `CameraDb`, etc.).
- **`zencodec` associated error type:** `RawDecoderConfig::Error` / `RawDecodeJob::Error` / `RawDecoder::Error` is now `At<zencodec::CodecError>` (Pattern B) so `ErrorCategory` survives `dyn`-dispatch erasure.

## [0.3.0] - 2026-12-09

- Adopt published crates.io `zenpixels 0.6`, `zenpixels-convert 0.6.1`, `zencodec 0.2`, `zenmeta 0.1`, `linear-srgb 0.7.1`, `whereat 0.1.5`, `how-far 0.1.0`, and `enough 0.4.5`, dropping all `[patch.crates-io]` git pins.
- Upgrade `archmage` and `magetypes` minimums to `0.9.33`.

- Bump dependency minimums (`enough`, `bytemuck`, `thiserror`, `zenbench`, `zenutils-apidoc`), refresh fuzz/apidoc lockfiles, and set `--security-opt seccomp=unconfined` on CI `i686` cross containers.

- Fix `OutputMode::Develop` colour for non-DNG RAW: the camera-to-output matrix applied white balance twice (Bradford adaptation, then a column division by the neutral), which kept greys neutral but shifted every saturated colour (blue skies rendered purple, reds magenta) and darkened the image.
- RAW demosaic, orientation and conversion buffers explicitly request zeroed allocation while preserving allocation-error policy and nonzero-fill semantics.

### QUEUED BREAKING CHANGES

- Native decode returns `zenpixels` 0.6 `PixelBuf` with `PixelFormat` and
  `SampleClaims`. Read typed samples through `pixels.as_view()`. The optional
  zencodec adapter shares the 0.6 / 0.2 types and adopts the native buffer directly.
- The `ultrahdr` feature remains a compatibility flag. Apple gain-map metadata
  extraction is available through `apple`.

### Added

- `OutputMode::LinearExtended` retains highlights above one and negative
  out-of-gamut components through the camera color matrix and exposure stage.

### Dependency integration

- Use version requirements for the shared zencodec/zenmeta dependencies so a
  consuming application can select one core revision. Standalone development
  keeps the existing pinned root patches. Codec behavior is unchanged.

### Fixed

- Document the XYZ-to-camera direction of `RawInfo::color_matrix`.
  A shared DNG fixture checks the direction and the renderer's inverse
  with both RAW backends.
- Report unknown primaries for camera-space pixels from rawler's
  non-Bayer path.

- Measure the delivered U8/U16 grid after RAW development and retain its
  `ExactDepth` through byte-only orientation. Sensor depth stays separate;
  Linear and CameraRaw floating outputs carry no integer-grid statement.

- Pulse follow-up: RAW adapter preflight forwards the complete
  observer to the unplanned native probe instead of constructing StopOnly;
  cached headers and every incremental step check the retained job pulse.
  Owned pulse/stop combinations retain sharing as well as planning/reporting.
  Timeout after header discovery refuses before sink effects. Existing native
  progress/pixel assertions remain unchanged. Both backend progress/admission
  suites and default all-target strict Clippy pass; see
  `benchmarks/optional_pulse_2026-10-29.md`.
- Accept `Option<&dyn Pulse>` in incremental decoding (`f5e8b964`), retaining
  job controls when None is supplied; migrate the request name to InputRequest.

### Dependency compatibility

- Admit archmage/magetypes 0.9.31-beta.1 in the current-main tool graph while retaining compatible stable requirements (`969423be`). Strict library lint and all 86 library tests pass.

### Dependency integration

- Use shared contract revision `d327434b` in the library and standalone fuzz graph so inventory dispatch unifies with streaming consumers. The rawloader/rawler policy and inventory suites, default inventory build and fuzz compilation pass (`just contract-pin-check`).

- Align temporary zencodec/zenmeta/testkit pins with the checked fidelity and operation-matrix contracts (`4fda4391`). Replace coordinated git pins with released versions before publication.


### Added

- zencodec `with_pulse` retains shared progress through native decode and
  final output orientation, including whole-file incremental decoding.
  Metadata probes preserve the decode plan; an explicit stop token combines
  with the pulse's cancellation policy. Output orientation reads strided rows.

- Incremental decode: `dyn_incremental_decoder` returns zencodec's `WholeFileIncremental` and the decode capabilities declare `incremental`, so the zencodec-io drivers (files, streams, async sources) serve RAW/DNG. `HeaderReady` comes as soon as a prefix probes; rows come from `push_decoder` once the whole file is offered. `tests/synthetic_dng.rs` runs the testkit's incremental contract on synthetic Bayer and X-Trans DNGs (CI zencodec step). Pins zencodec/testkit/zenmeta `fa49f7ce`.
- Shared checked-policy and inventory tests reuse the existing decodable DNG fixture across rawloader and rawler, with inventory enabled and disabled. Dependencies are pinned to the unreleased testkit.

### Fixed

- Incremental RAW admission rejects announced oversized sources before requesting
  more bytes, including nonzero windows. Unknown prefix growth is bounded to an
  input-cap EOF lookahead within the memory budget. Resource failures and stops
  are terminal; preflight memory includes compressed input and decoded output.
  Header availability remains separate from whole-file pixel availability
  (`1e41cd5b`, `3c1fdb63`).
- Inventory part-cap and invariant failures retain the typed `InventoryError`
  and its shared category (`c1c3292f`), instead of becoming memory-limit strings.
- Inventory retains the first cancellation reason across nested TIFF, RAF and
  CR3 traversal; generic and dynamic errors no longer re-query the token.
- Fallible-allocation test inputs now exceed the address space on both pointer
  widths; the old count could successfully allocate on i686. Assertions and
  production allocation behavior are unchanged.

### Added
- Default-off `inventory` feature reusing zenmeta's shared IFD walker and the
  RAW-specific container rules, fixtures, oracle checks and regressions from
  PR 20 (`3f8bc711`). Neither zenpipe nor zencodecs is required. Disabled calls
  return the zencodec-owned unsupported-inventory error. Existing associated
  `At<RawError>` types remain unchanged; no public signature exposes zenmeta.
- Temporary pinned zencodec/zenmeta review dependencies for integration; replace
  with released versions before publishing.

### QUEUED BREAKING CHANGES

- `decode` and `probe` now take `Option<&dyn how_far::Pulse>` instead of
  `&dyn enough::Stop`. Use `None`, `Some(&pulse)`, or
  `Some(&how_far::StopOnly::borrowed(&token))` (`095a7dda`).
<!-- Breaking changes that will ship together in the next major (or minor for 0.x) release.
     Add items here as you discover them. Do NOT ship these piecemeal — batch them. -->
- `RawError`'s variant set was reshaped for the zencodec `ErrorCategory` taxonomy (see the
  `### Changed` entry below): `Decode`, `InvalidInput`, `Unsupported(String)`, and the
  single-field `LimitExceeded(String)` no longer exist — matching code must be updated to the
  new variant names. No known in-workspace consumer pattern-matched `RawError` directly.

### Added

- Native decode progress through equal-weight child phases and completed
  batches on both RAW backends. Probing reports one completed operation.
  The caller retains completion of its borrowed pulse; failed/cancelled
  stages classify their outcomes and prevent later stages from running.
  The external parser calls remain indivisible.

### Changed

- Accept the archmage and magetypes 0.9.31 stable release.

- **Third-party dependency pass.** zenraw gitignores its root `Cargo.lock`, so a
  fresh resolve already picks the newest compatible third-party versions and
  there was nothing to commit for it; the two **tracked** nested lockfiles were
  refreshed under a third-party-only constraint (`cargo update -p` over each
  third-party package, every zen-family crate excluded):
  `fuzz/Cargo.lock` (29 packages) and `apidoc/Cargo.lock` (14 packages —
  `rustdoc-types` 0.57.4, `serde` 1.0.229, `syn` 3.0.4, `thiserror` 2.0.20).
  The fuzz workspace still `cargo check --all-targets` clean.

  Verified the refreshed third-party graph with the CI feature set
  (`rawler,darktable,exif,xmp,apple,zencodec,ultrahdr`): **234 tests pass, 0
  fail**, including `bayer_cfa_is_bit_identical_to_rawloader_cfa` — the
  bit-identity check against rawloader, which is the gate that matters because
  this pass moved **`rawloader` 0.37.1 → 0.37.2** along with the SIMD
  primitives **`wide` 1.5.0 → 1.7.0** and **`safe_arch` 1.1.0 → 1.2.0**.
  Clippy (CI invocation), `cargo fmt --all --check` and
  `cargo hack check --rust-version` (MSRV 1.93) are clean. No third-party
  manifest requirement needed widening.

  Note for whoever bumps the zen-family deps (out of scope here):
  `ultrahdr-core` 0.3.4 → 0.6.0 is available, and `cargo outdated` warns its
  `transfer` feature — which this manifest selects — is obsolete in 0.6.0, so
  that bump needs a feature-list edit rather than a version-only change.

### Fixed

- **`stop` is now polled inside every O(pixels) post-parse pass on both decode
  backends.** Measured with `almost_enough::PollMeter` on a real 12 MP DNG
  (decode ≈ 700 ms), the gaps between `stop.check()` calls exceeded 50 ms in
  three places, so a cancellation request could go unobserved for that long:
  ~157 ms inside the normalize + demosaic span, ~89 ms inside the EXIF
  orientation permutation (orientation 3 hits the in-place `rotate_180`
  whole-image swap), and ~78 ms inside `apply_crop`'s rejected-crop fallback
  (a single unpolled `slice::to_vec` of the full 144 MB f32 buffer). Normalize
  (scalar + SIMD tiers, per-256K elements / per-32K vectors), the Malvar /
  bilinear / X-Trans demosaic kernels (per-32 rows), crop row loops
  (per-256 rows), the orientation permutations (per-64 rows), the colour
  pipeline / sigmoid / gamma / quantisation passes (per-64K–256K elements),
  and the full-buffer copies (`alloc_util::copy_with_stop`, per-8M elements)
  now check the token at bounded intervals; cancellation surfaces as
  `RawError::Stopped` and early-exited partial buffers are never returned —
  each interior pass is followed by a propagating check before its output is
  consumed. The `rawler` backend received the same treatment end-to-end
  (normalize, demosaic, crop, orientation, and the `DngPipeline` develop
  chain: EV multiply, camera→output matrix, `dt_sigmoid`, `linear_to_srgb_u16`,
  and the basic-pipeline fallback). New pinned behaviour:
  `decode_with_non_firing_stop_is_byte_identical` (a never-firing counting
  token produces byte-identical output) and
  `decode_cancelled_mid_pipeline_returns_stopped` (budgets landing inside
  normalize/demosaic surface `Stopped(Cancelled)`). The remaining ~170 ms gap
  in the same measurement is upstream `rawloader::decode` itself — the
  container parse + sensor decompress is a single unpolled call inside the
  third-party crate; the rawler backend has the identical structural bound
  inside `rawler::decode`.

- **Every non-Bayer CFA was demosaiced with the 2×2 Bayer kernel, corrupting
  colour on the default backend.** `demosaic_malvar` precomputed a 2×2
  `cfa_tile` and the interior loop read it as `cfa_tile[row & 1][col & 1]`,
  while the border path used the sensor's true `cfa.color_at(row, col)`. On a
  Fujifilm X-Trans sensor (a 6×6 CFA) the two halves of one image therefore
  disagreed: interior sites were assigned the colour a Bayer sensor would have
  had at that parity, so the measured sample was written into the wrong output
  channel. The default feature set is `["std", "rawloader", "ultrahdr"]` and
  `decode::decode` routed every `cpp == 1` image into the Bayer kernels with no
  CFA-dimension check, so the correct pattern-agnostic kernel was reachable only
  from the non-default `rawler` backend. `CfaColorAt` now carries
  `tile_dims()`, and both demosaic entry points dispatch on it: `(2, 2)` keeps
  the Bayer kernels (bit-identical output for every Bayer sensor — pinned by
  `bayer_dispatch_still_selects_the_requested_kernel`), any other described tile
  routes to the same same-colour-neighbour kernel the rawler backend has always
  used for X-Trans, and a CFA the backend could not describe at all is now a
  typed `RawError::UnsupportedFeature` instead of pixels demosaiced against a
  fabricated pattern. Mutation-verified: forcing the Bayer branch back on makes
  `xtrans_known_channel_survives_top_level_dispatch` fail at interior pixel
  (2, 3) with "measured channel 1 clobbered … got 0.5125, sensor said 0.5" while
  the border pixels still pass — the interior/border split, reproduced.
  Reproduced end to end through the public API as well: with the dispatch
  reverted, `zenraw::decode` on the default backend writes `0.549` into the red
  channel of a 6×6-CFA DNG at interior pixel (2, 4) where the sensor measured
  `0.732` (`decode_preserves_measured_channel_for_xtrans_cfa`, using
  `OutputMode::CameraRaw` so the demosaic output is observed directly), while
  `decode_preserves_measured_channel_for_bayer_cfa` keeps passing under the same
  mutation — the change is scoped to non-2×2 CFAs. Real-world reach, measured
  from rawloader 0.37.2's own camera database: **19 models carry a 36-character
  (6×6) `color_pattern`** — every X-Trans Fujifilm it supports (X-Pro1/2,
  X-T1/T2/T10/T20, X-E1/E2/E2S/E3, X-M1, X100S/T/F, X20, X30, X70, XQ1, XQ2) —
  plus one 16-character (2×8) oddball (Canon PowerShot Pro70), against 488
  ordinary 4-character Bayer entries. (0a30693, 3a41b37)
- **`probe` was the one RAW entry point without panic isolation.**
  `decode::decode` and both `rawler_backend` entry points wrap their parse call
  in `std::panic::catch_unwind`; `decode::probe` called `rawloader::decode`
  directly, on the metadata-only path callers reach for precisely because it is
  meant to be the cheap, safe one. Now wrapped to match. **Corrected claim:**
  this is defense-in-depth, not a live host crash — rawloader 0.37.2 wraps its
  own `decode_unsafe` in `catch_unwind`, so a panicking decoder already
  surfaced as an `Err`; `Buffer::new` runs outside that guard and the behaviour
  is not part of rawloader's documented contract (the same reasoning
  `tests/rawler_panic.rs` already records for rawler). Verified live on the
  probe path by injecting a `panic!` inside the guard: with it, the new tests
  return `RawError::Malformed`; without it, they unwind through the caller
  while the `decode` case keeps passing. (17c3cb4)
- **The rawloader backend reported `SensorLayout::Bayer` for every
  single-channel sensor**, so an X-Trans file was described to callers as
  Bayer. Now derived from the CFA tile: 2×2 → `Bayer`, 6×6 → `XTrans`,
  anything else → `Unknown`. Mutation-verified against the new
  `sensor_layout_distinguishes_bayer_from_xtrans`. (17c3cb4)
- **New `tests/synthetic_dng.rs`** builds valid DNGs in-process (little-endian
  TIFF, one IFD, uncompressed 16-bit strip), so panic isolation, output-mode
  ranges, and sensor-layout reporting are all covered with no external corpus
  and no runtime file-existence skips. (17c3cb4, 3a41b37)
- **Pushes to `main` now cancel their superseded CI runs.** `ci.yml` keyed its
  concurrency group on `${{ github.head_ref || github.run_id }}`.
  `github.head_ref` is populated only for `pull_request` events, so on a push it
  was empty and the group fell through to `github.run_id` — unique per run, so no
  two pushes ever shared a group and `cancel-in-progress` could never fire. Every
  push started a full matrix that ran to completion even when several commits
  landed seconds apart. Now keyed on `${{ github.ref }}`, which is set for both
  event types, so PR cancellation is unchanged and consecutive pushes supersede
  each other.
- **The `Fuzz regression` CI job could not fail.** It ran
  `cargo test --test fuzz_regression 2>/dev/null || echo "No regression test
  found…"` inside an `if [ -d fuzz/regression ]` guard, so a genuinely failing
  suite, a missing corpus, and a missing harness all reported green.
  `tests/fuzz_regression.rs` has existed the whole time, so the fallback was
  masking real failures rather than covering a missing target. The step is now
  a bare `cargo test --test fuzz_regression`, and the harness asserts at least
  `MIN_SEEDS` (1) replayable seeds are present — `zenutils_fuzz::RegressionSuite`
  treats a missing or empty seed dir as a clean no-op, so an emptied or renamed
  `fuzz/regression/` previously passed without replaying anything.
  Mutation-verified: removing the corpus and injecting a panic into the
  `classify` target each fail the test with exit code 101, the latter on the
  `x3f-oob-panic-issue12.bin` seed.

- **Probe/decode dimension parity on the rawler backend** (issue #5). `rawler_backend::probe`
  reported the camera `crop_area` / `active_area` size unconditionally, while the decode path's
  `apply_rawler_crop` fell back to the full sensor when that rectangle was empty or extended
  past the sensor — so a DNG with a malformed crop made `probe` and `decode(crop = true,
  orientation = false)` disagree exactly like the rawloader case fixed in ffb026f. Both now
  share one `rawler_cropped_dims` helper (checked arithmetic; an absurd header offset can no
  longer overflow in `apply_rawler_crop`). Unit tests pin the helper and the rawloader
  `cropped_dims`/`apply_crop` pair (D70-shaped 3040→3008 crop, absent crop, three malformed
  shapes) — the first direct tests of the crop math, so the parity can't silently regress
  without the FiveK corpus present.
- `tests/probe_parity.rs` no longer reads a hard-coded `/mnt/v/input/fivek/dng`: the FiveK DNG
  tests are gated on `ZENRAW_FIVEK_DIR` (set by `just test-raw-parity`), the same caller-visible
  skip chain as `ZENRAW_RAW_SAMPLES_DIR`. Unset → skip with a message; set → a directory
  without a `.dng` is a hard failure, not a silent pass.
- **CI Clippy job green again under stable 1.98**: nine `chunks_exact`-with-constant-size
  sites in `tests/{formats,integration,regression}.rs` moved to `as_chunks::<N>()`, and
  `--all-features` (`_dev`) no longer errors with `private_interfaces` — the two
  `simd::*_fallible` kernels (only ever called from the rawler backend) are `pub(crate)`
  now, so the crate-local `AllocPref` stays private. Also cleared two `_dev`-only lints in
  `benches/kernel_tiers.rs`. No behaviour change.
- **rawler-only builds compile again** (`--no-default-features --features "std,rawler"`,
  with or without `ultrahdr`) — issue #10 item 1 (df92ff50). The Bayer demosaic kernels
  were `#[cfg(feature = "rawloader")]` and the rawler backend called `rawloader::CFA::new`,
  so selecting `rawler` without `rawloader` failed with E0432/E0433. The kernels are now
  generic over a crate-internal CFA lookup (`BayerCfa`, a 2×2 tile) and the rawler backend
  builds that tile from rawler's own `color_at`. Output bytes are unchanged: a unit test
  asserts bit-exact parity between the `rawloader::CFA` and `BayerCfa` lookups for all four
  Bayer patterns and both demosaic methods. The public
  `demosaic::demosaic_to_rgb_f32(.., &rawloader::CFA, ..)` signature is untouched.
- **Latent panic in the rawler backend removed** (df92ff50): `rawloader::CFA::new` panics
  on any pattern string whose length is not 0/4/16/36/144, and the rawler backend called it
  outside `catch_unwind` for every ≤4-character CFA. Sampling rawler's `color_at` instead
  cannot panic.
- CI now tests the rawler backend without rawloader (`rawler-only` job) and checks the two
  feature combinations from #10 in the `feature-perms` job; `just check` mirrors them
  (df92ff50).

### Changed

- **`zencodec` / `zencodec-testkit` / `zenpixels` requirements now span the
  published minor and the next one**: `zencodec >=0.1.26, <0.3.0`,
  `zencodec-testkit >=0.1.0, <0.3.0`, `zenpixels >=0.2.10, <0.4.0`. For a `0.x`
  crate Cargo treats the minor as the major, so a plain `"0.1.26"` meant
  `^0.1.26` = `>=0.1.26, <0.2.0` and a `zencodec 0.2.0` release would have been
  invisible until this manifest was hand-edited — the coordinated wave the
  0.1.26 rollout already cost this repo. Floors are unchanged and nothing newer
  is published, so resolution is identical (`cargo metadata --all-features`: one
  copy of each). Caveat: the *published* `zencodec-testkit 0.1.0` still declares
  `zencodec ^0.1.26`, so testkit must republish with its own widened range before
  `zencodec 0.2.0` ships, or this dev-dep graph would carry two `zencodec`
  copies. The standing current-plus-next rule is documented in the zencodec
  repo's `CLAUDE.md`.
- **`OutputMode::Linear` was documented "not clamped to `[0, 1]`" but is
  clamped.** `color::apply_color_pipeline` → `apply_color_matrix` clamps every
  component as it writes it, and it runs for `Develop` *and* `Linear`. **Chose
  to correct the documentation, not the behaviour**, because
  `apply_color_pipeline` is public API shared by both modes: making the clamp
  conditional needs either a signature change or a new public function, and
  removing it outright changes rendering for every `Linear` decode — both are
  public-API decisions that need the maintainer's approval, not a bug fix.
  Removing the clamp is also not obviously right on its own: with it deleted,
  the new `linear_output_is_clamped_to_unit_range` reports `Linear sample 0 =
  -2.6078527`, i.e. deeply negative out-of-gamut components, so an unclamped
  `Linear` needs a deliberate gamut policy rather than a deletion. Flagged for a
  maintainer decision. (17c3cb4)
- **`CameraRaw` is the mode that is genuinely unclamped above `1.0`** — and the
  docs said the opposite of that too. Found by measurement while pinning the
  above: sensor samples are normalised with `clamp(0.0, 1.0)`, but demosaicing
  runs next and the Malvar-He-Cutler Laplacian correction floors at zero with no
  ceiling, so high-contrast neighbourhoods overshoot; `Linear`/`Develop` lose the
  overshoot to the colour matrix, `CameraRaw` keeps it. The "not clamped" /
  "unclamped" / "highlights routinely exceed 1.0" claims were repeated in
  `README.md`, `README.crates.md`, `docs/architecture.md` and the `OutputMode`
  rustdoc; all four are corrected, and the ranges are pinned by
  `linear_output_is_clamped_to_unit_range`,
  `camera_raw_preserves_demosaic_overshoot_above_one` and
  `exposure_ev_multiplies_after_the_clamp`. (17c3cb4)

### Documentation

- **README docs audit, issue #7 (remaining items after 8bc3de8).** New "Output modes" table
  states the pixel format and bytes-per-channel per `OutputMode` (`Develop` = `RGB16_SRGB`
  u16 — there is no 8-bit mode; `Linear` / `CameraRaw` = f32) and how to narrow to u8; the
  "Reading the pixels out" section now says `PixelBuffer` is untyped and that the meaning of
  `into_vec()` / `as_contiguous_bytes()` bytes follows the mode. Quick start lists the helper
  crates the API hands you types from (`enough`, `zenpixels`, `bytemuck`). New "Resource
  limits & server error handling" section: `with_max_pixels` / `with_max_decode_bytes`
  defaults, the `RawLimitKind` each rejects with, and a `whereat::At<RawError>` match
  example (`.error()` / `.decompose()`). The `color::apply_srgb_gamma` /
  `color::f32_to_u8_srgb` footgun is documented in both the README and the doc comments:
  `f32_to_u8_srgb` is a pure quantiser that applies **no** transfer function, so the pair
  composes to exactly one sRGB encode (a unit test now pins that). `docs/architecture.md` no
  longer describes the removed `apply_gamma` / `auto_develop` fields or an RGB8 default;
  `OutputMode` doc comments no longer claim `Develop` can yield f32. `README.crates.md`
  regenerated (it had drifted: still named `RawError::Decode`).
- README backend table + note: iPhone ProRAW / 10-bit lossless-JPEG DNGs need the `rawler`
  backend — the default `rawloader` backend panics upstream on `sof.precision 10` (contained
  by zenraw as `RawError::Malformed`, but the file does not decode). Issue #10 item 2
  (df92ff50).

### Changed

- deps: `zencodec = "0.1.26"` and `zencodec-testkit = "0.1.0"` now come from crates.io; the
  `[patch.crates-io]` git-rev pin (44ca7927) that carried the pre-release two-level
  `ErrorCategory` taxonomy, and the git-rev testkit dev-dep, are removed. No source change —
  `RawError`'s `CategorizedError` impl already matched the published 0.1.26 API.
- **`RawError` reshaped onto zencodec's two-level origin-first `ErrorCategory` taxonomy**
  (`Image`/`Request`/`Resource`/`Io`/`Internal`/`Stopped` — named `Lifecycle` in the PR #116
  pre-release, `Stopped` in the published 0.1.26). Every variant
  now maps to exactly one category via a new `#[cfg(feature = "zencodec")] impl
  CategorizedError for RawError` (0fb00912):
  - `Decode(String)` split into `Malformed` (corrupt/invalid bitstream), `UnexpectedEof`
    (truncated input, including the pre-existing `data.len() < 64` guard), and `Io` (temp-file
    I/O, darktable-cli subprocess spawn/wait/timeout).
  - `InvalidInput(String)` split into `InvalidParameters` (caller-supplied path/config),
    `InvalidBuffer` (a caller pixel buffer with the wrong size — `dng_render::render*`), and
    `Malformed`/`UnexpectedEof` for PFM-content parse failures.
  - `Unsupported(String)` split three ways by origin: `UnsupportedFeature` (an image-bytes
    fault — an unrecognized CFA/sensor layout `rawler_backend.rs` can't demosaic), the new
    `#[cfg(feature = "zencodec")] UnsupportedOperation(zencodec::UnsupportedOperation)` (a
    caller-request fault — `streaming_decoder`/`animation_frame_decoder` in
    `zencodec_impl.rs`), and `Dependency` (an unclassified environment/external-tool fault —
    `darktable-cli` missing from `PATH`, or no decode backend feature compiled in).
  - `LimitExceeded(String)` split into `LimitExceeded(RawLimitKind, String)` (a configured or
    built-in ceiling — pixel count, decode working-set bytes, input size, PFM dimension/byte
    budgets) and a new `OutOfMemory(String)` (genuine `try_reserve` failure or an arithmetic
    size-computation overflow that could never be allocated). New crate-local
    `RawLimitKind` enum (`Width`/`Height`/`Pixels`/`Memory`/`InputSize`) carries which ceiling,
    without requiring the optional `zencodec` feature to be enabled.
  - `rawler::RawlerError` now routes through a new `From` impl distinguishing
    `Unsupported{..}` (→ `UnsupportedType`, a new image-bytes-unsupported-dialect variant) from
    `DecoderFailed` (→ `Malformed`), instead of collapsing both into one `Decode` string.
  - `Buffer(zenpixels::BufferError)` categorizes `AllocationFailed` as `Resource::OutOfMemory`
    and every other shape (`InvalidDimensions`, `StrideTooSmall`, ...) as `Internal::Bug`, since
    every call site computes both the byte buffer and its dimensions itself.
  - New `From<RawError> for At<zencodec::CodecError>` convenience bridge for a consumer that
    wants the shared envelope. zenraw's own zencodec trait impls (`RawDecoderConfig` /
    `RawDecodeJob` / `RawDecoder`) deliberately keep `type Error = At<RawError>` — not changed
    to `At<CodecError>` — so `RawError`'s category is recoverable by downcasting `At<RawError>`
    directly (or via the `From` bridge above), but does **not** survive erasure through a
    type-erased `Box<dyn Error>` boundary (e.g. `zencodec-testkit`'s
    `check_decode_error_envelope` / `check_decode_truncation_series`, both of which are
    designed to fail for exactly this "Pattern A" `type Error` shape — not wired up here for
    that reason, and because zenraw has no `EncoderConfig` for the testkit's other checks,
    which all require an encode/decode pair).
  - Bumped the optional `zencodec` dependency to `0.1.25` (pending release; `[patch.crates-io]`
    pins the unpublished two-level `ErrorCategory` reshape at a commit rev), and added the
    `zencodec-testkit` dev-dependency at the same rev (currently unused — see above).

### Added

- **`AllocPreference` honoured at untrusted decode allocations.** The decode
  pipeline's large, sensor-dimension-sized buffers (the normalized sensor
  buffer, the demosaic / non-Bayer `RGB f32` output, and the crop copy) now
  route through a per-call-site fallibility policy (`src/alloc_util.rs`): big
  untrusted buffers default to the fallible `try_reserve` path (graceful
  `RawError::LimitExceeded` instead of an abort), small bounded scratch stays
  infallible (`vec!`). The zencodec decode boundary sets it from
  `ResourceLimits::prefer_fallible_allocations`; the direct `decode()` API
  leaves it `CodecDefault` (each site keeps its default → behaviour unchanged).
  Explicit `Fallible` / `Infallible` override every site. No public API change.
- **`RawDecoderConfig::estimate_decode_resources`** (the `zencodec::decode::
  DecoderConfig` trait method): predicts peak memory (≈ 3× the `RGB f32`
  working set + fixed overhead, matching the measured 245.9 MiB / 6.12 MP
  develop anchor), serial threading, and wall-time, scaled to the
  `ComputeEnvironment` core count.
- Bumped the optional `zencodec` dependency to `0.1.24` (adds `AllocPreference`,
  `ResourceLimits::prefer_fallible_allocations`, and the
  `estimate_decode_resources` trait method).

### Changed

- **README overhaul + split crates.io README.** Full shields.io badge row
  (CI/crates.io/lib.rs/docs.rs/MSRV/license, `flat-square`), a `## Quick start`
  dependency block, a fallible-allocation note in the untrusted-input section,
  `with_target`/`with_exposure_ev`/`with_wb` and `estimate_decode_resources`
  documented, absolute license links, and the rendered crosslink footer. Added a
  generated `README.crates.md` (`readme = "README.crates.md"` in `Cargo.toml`)
  and `benchmarks/README.md` documenting the decode/heaptrack harness repro.

### Fixed

- **Untrusted-input hardening (no API change):**
  - `dng_render::eval_lut` no longer panics on an empty `ProfileToneCurve` LUT —
    `lut.len() - 1` underflowed/indexed out of bounds; now an empty curve is
    treated as identity and a single point as constant.
  - The default **rawler** backend (`rawler_backend::{decode,probe}`) now wraps
    `rawler::decode` in `catch_unwind`, matching the rawloader path, so an
    upstream panic on a malformed file is a typed `RawError`, not a process abort.
  - 32-bit (i686/wasm32): the attacker-controlled IFD/value offsets in
    `tiff_ifd::{read_entry_bytes,parse_ifd}` and `classify` now use `checked_add`
    so `offset + len` cannot overflow `usize` and wrap past the bounds check.

### Added

- `examples/heaptrack_decode.rs`: a reusable heaptrack/valgrind harness that
  decodes a camera RAW / DNG file from bytes via `zenraw::decode(.., Develop)` in a
  loop, for profiling heap-allocation behaviour. There is no committed RAW fixture
  (RAW files are large + licensing-encumbered), so it defaults to the block-storage
  `/mnt/v/input/raw-samples/nikon_d40.nef` (fetch via `just fetch-samples`) decoded
  8×; a path + iteration count can be passed. Driven by `just heaptrack-decode`.
  Profiled result is **healthy**: the develop pipeline is allocation-efficient —
  only ~65 allocations per *additional* decode (raw/RGB-f32/output buffers are
  reused; the decode loop barely allocates). The ~67k total allocations and ~6,751
  "leaked" / 19.7 MiB are a **one-time** cost: the `rawloader` backend deserializes
  its bundled `cameras.toml` camera-metadata database on first decode and retains it
  as a process-global cache (iteration-constant at 2/8/16 iterations — not a
  per-decode leak). Peak heap is 245.9 MiB for the 6.12 MP NEF (~3.3× the 73 MiB
  RGB-f32 intermediate; O(image) develop working set, no per-pixel/per-block churn).
- The `zencodec` decode adapter now honors `OrientationHint` (default `Preserve`): `with_orientation()` is overridden on `RawDecodeJob`, and `probe` / `output_info` / `decode` report dimensions and the EXIF Orientation tag consistently for the resolved hint. `Preserve` returns stored-orientation pixels + stored dims + the intrinsic tag; `Correct` / `CorrectAndTransform` / `ExactTransform` physically bake the resolved orientation into the decoded buffer and report display dims + `Orientation::Identity`. Adapter-only — the native `RawDecodeConfig` API and its `apply_orientation` default are unchanged. (`src/zencodec_impl.rs`)
- `orient::apply_orientation_bytes` (`pub(crate)`): a format-agnostic, whole-pixel byte-level orientation baker used by the adapter to bake arbitrary resolved orientations onto the decoded `RGB16`/`RGBF32` buffer. Verified bit-for-bit against the existing f32 baker for all 8 EXIF orientations. (`src/orient.rs`)
- `tests/orientation.rs`: end-to-end orientation tests over real RAW files (corpus-gated on `ZENRAW_RAW_SAMPLES_DIR` / FiveK DNG dir, caller-controlled skip), plus deterministic in-crate pixel-oracle and adapter-contract tests in `src/orient.rs` and `src/zencodec_impl.rs`.

### Changed

- Docs: clarified that DNG OpcodeList2 opcode-9 `GainMap` is a *lens shading table* (per-channel spatially-varying gain for vignette correction), distinct from the ISO 21496-1 / Apple HDR gain map (`apple::GainMapInfo`); disambiguating phrasing added across `docs/dng-format.md`, `docs/lens-corrections.md`, `docs/roadmap.md`, `docs/color-pipeline.md`, and `docs/reference-research.md` while retaining the spec name `GainMap`. (closes #2)
- Public-API snapshots migrated to the `zenutils-apidoc` 0.1.0 runner package
  at `apidoc/` (self-contained, CI-free): three snapshot files under
  `docs/public-api/`, regenerated via `just api-doc`. Replaces the in-crate
  `tests/public_api_doc.rs` copy, its `serde_json` dev-dep, and every
  `ZEN_API_DOC` / cargo-public-api trace in CI (ci.yml + fuzz.yml).
- Bumped `zencodec` 0.1.13 → 0.1.21 (required for `OrientationHint` + the `DecodeJob::with_orientation` trait method; the adapter compiled against the new version with no other API changes needed). (`Cargo.toml`)
- Removed `tests/` and `benches/` from the published package `include` list; downstream consumers no longer receive test code they cannot use.

### Removed

- The internal `pub(crate)` `IntoBufferError` trait (`src/error.rs`) and its two
  impls. Its rationale ("zenpixels 0.1.0 returns bare `BufferError`, local
  versions return `At<BufferError>`") was obsolete — `Cargo.toml` pins
  `zenpixels` 0.2.10, which always returns `At<BufferError>` — and the
  `At<BufferError>` impl flattened the trace via `.decompose().0`. Not a
  public-API change (the trait was crate-private). The two trait-only unit tests
  (`into_buffer_error_bare`, `into_buffer_error_at`) were removed with it (they
  tested the deleted trait); `from_buffer_error` (covering the retained bare
  `From<BufferError>`) stays.

### Fixed

- **Preserve the `BufferError` trace across the `PixelBuffer` boundary.** The 11
  decode sites that build a `PixelBuffer` (6 in `decode.rs`, 3 in
  `rawler_backend.rs`, 2 in `darktable.rs`) used
  `.map_err(|e| at!(RawError::Buffer(e.into_buffer_error())))`, where
  `e: At<BufferError>` was flattened by `into_buffer_error()` (`.decompose().0`
  dropped the frames) and then re-wrapped in a fresh single-frame `at!`. They now
  use `.map_err_at(RawError::Buffer)`, which applies the `RawError::Buffer` tuple
  constructor to the inner bare `BufferError` while keeping the original `At`
  trace frames (`RawError::Buffer` holds a bare `BufferError`). The callee's
  location frames now survive into `At<RawError>`.
- The rawler decode backend is now panic-isolated: `rawler_backend::decode`
  wraps the `rawler::decode` call in `std::panic::catch_unwind`, mirroring the
  rawloader backend, so a malformed/crafted RAW routed to rawler returns
  `RawError::Decode` instead of unwinding through and crashing the host process.
  Also hardened `dng_render::bradford_adapt`'s Bradford-matrix inversion
  `.unwrap()` into `.expect(...)`. Regression coverage in
  `tests/rawler_panic.rs` (rawler-feature-gated; defensive malformed-input cases
  always run, the good-decode path is corpus-gated on `ZENRAW_RAW_CORPUS`).
  Closes #12. (`src/rawler_backend.rs`, `src/dng_render.rs`)
- docs(readme): show how to read f32 pixels from the `PixelBuffer` (+ channel
  layout / value range), document `Stop` construction (`Unstoppable` no-op and a
  cancellable `almost_enough::Stopper`), and add an honest untrusted-input
  panic-safety note (rawloader catches backend panics via `catch_unwind`; rawler
  does not — isolate hostile decodes on a thread). The README previously named
  `output.pixels` as a `zenpixels::PixelBuffer` but documented no accessor to get
  the linear-f32 RGB slice out — found by an insulated external-developer test.
- `probe` now reports the same dimensions `decode` produces under default
  settings (crop applied). The rawloader backend's `probe` previously reported
  the full uncropped sensor size while `decode` applied the camera's crop, so
  `probe` and a default `decode` disagreed on the output width/height (e.g. a
  Nikon NEF probed as 3040×2014 but decoded to 3038×2014). `probe` and
  `apply_crop` now share a single `cropped_dims` helper so they can never
  diverge on the post-crop geometry; `sensor_width`/`sensor_height` still report
  the full uncropped sensor. The rawler backend already reported crop-applied
  dims and is unchanged. (`src/decode.rs`)
- `tests/probe_parity.rs` now compares `probe` against `decode(crop = true,
  orientation = false)` — the config whose geometry `probe` actually represents
  (crop-applied, stored sensor orientation) — instead of the uncropped
  `decode(crop = false, …)`, which encoded the wrong contract and asserted
  `probe == uncropped decode`. The two parity tests now pass on both the rawler
  and rawloader backends. (`tests/probe_parity.rs`)
- `tests/probe_parity.rs` RAW-corpus tests are now gated on the
  `ZENRAW_RAW_SAMPLES_DIR` env var instead of a hard-coded local-only
  `/mnt/v/input/raw-samples` path with a buried file-missing skip. CI
  leaves the var unset, so the corpus-dependent tests skip cleanly with a
  visible message rather than reaching `assert!(tested > 0)` with zero
  samples (which panicked in CI). When the var IS set, missing listed
  samples are hard failures. Added a `test-raw-parity` justfile target
  that sets the var to the canonical local corpus path, documenting the
  CI -> justfile -> test skip chain.

### Changed

- `tests/fuzz_regression.rs` now uses the shared `zen-fuzz-regress`
  test-helper crate (DEDUP-J2). Behaviour is unchanged — same
  `fuzz/regression/` seeds, same two targets (`classify`, `decode`),
  same panic-propagation failure semantics. The in-file `collect_seeds`
  scaffolding is now provided by `RegressionSuite`.

### Added

- `tests/fuzz_regression.rs` regression-harness template ported from
  zenwebp (DEDUP-J). Walks `fuzz/regression/` (incl. per-target subdirs)
  and runs every seed through `classify` and `decode` (with the same
  format-filtering the fuzz target uses) on the stable toolchain — no
  nightly required. Created `fuzz/regression/README.md` documenting how
  to add minimized crash seeds.

## [0.2.0] - 2026-04-17

### BREAKING CHANGES
- `apply_color_pipeline()` gained a 4th parameter

### Added
- Thread `OutputPrimaries` through color pipelines and `PixelDescriptor` so callers can request sRGB, Display P3, or BT.2020 output from both the rawloader-backed and rawler-backed decode paths (6ada651)
- Probe-vs-decode parity tests verifying `classify`, `is_raw_file`, and `probe` agree with actual decode capability across DNG, NEF, CR2, ARW, ORF, RW2, and RAF (41bb363)

### Changed
- Use `memchr::memmem` for the DNG header scan and XMP packet marker search; large multi-MB DNG XMP-miss scans drop from ~3 ms to ~65 us on a 5 MB FiveK DNG (8c78cf6)
- Improve test coverage from 74% to 78% across `simd`, `error`, and `zencodec_impl`, and add a rawloader-only CI job so `decode.rs` is exercised without the rawler feature (2ee8ef8)

### Fixed
- Detect Olympus ORF `IIRS` magic variant (`0x52 0x53`) alongside the existing `IIRO` so `classify()` and `is_raw_file()` correctly recognize cameras like the C5050Z (116b2b7)
- Collapse nested `if` statements to satisfy `clippy::collapsible_if` on Rust 1.94 (0dc1c51)

## [0.1.2] - 2026-04-10

### Added
- cargo-fuzz infrastructure; harden decode against upstream panics from rawloader/rawler backends (d0db15f)
- Nightly fuzz workflow (60s on push, 5min nightly) (206b1cc)

### Changed
- Collapse duplicate `normalize_uniform` into a `#[magetypes]` generic (14b0bfb)
- Bump zencodec to 0.1.13 (948bdbf)
- Gitignore tooling noise and exclude from published package (6112aa8)
- Commit `fuzz/Cargo.lock` for reproducible fuzz builds (6431bc8)
- Gitignore `fuzz/corpus/` (2b14cf2)
- `cargo fmt` (5cfb5cb)

## [0.1.1] - 2026-04-01

### Changed
- Update dependencies: archmage 0.9.16, magetypes 0.9.16, linear-srgb 0.6.7, ultrahdr-core 0.3.4, zencodec 0.1.12, zenbench 0.1.3

## [0.1.0] - 2026-03-04

### Added
- Initial release
