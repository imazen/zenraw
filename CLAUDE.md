# zenraw development notes

`zenraw` v0.4 is a 4-crate pure-Rust (`#![forbid(unsafe_code)]`, `#![no_std]` + `alloc`) camera RAW/DNG workspace:
- `crates/zenraw-parse`: TIFF/BigTIFF/DNG/CR2/NEF/ARW/RAF/PEF/RW2/ORF/TIFF-EP parsers, LJPEG-92, DNG opcodes, MakerNotes, EXIF/XMP/Apple gain-map helpers.
- `crates/zenraw-cameras`: `CameraDb` DI trait, `BuiltinCameraDb`, Adobe `.dcp` parser, parametric lens models.
- `crates/zenraw-develop`: 12-stage RAW development pipeline with `#[attune]` SIMD kernels.
- `src/` (`zenraw` facade): high-level API (`classify`, `probe`, `parse_raw`, `decode`, `decode_with_db`), `exif`/`xmp`/`apple` modules, `zencodec 0.2` adapter, optional `inventory` via `zenmeta`.

## Key Invariants & Regression Guards

- **Single white-balance guarantee**: Pre-demosaic WB is factored out of the solved color matrix so WB is applied strictly once.
- **Exact floating-point normalization parity**: `crates/zenraw-develop/src/normalize.rs` uses ordered SIMD comparisons (`simd_lt`/`simd_gt` + blend) so `-0.0` and NaN payloads match scalar `f32::clamp` bit-for-bit across x86-64-v3, NEON, WASM128, and scalar (`_dev` token-permutation tests).
- **ExactDepth & FloatClaims honesty**: `OutputMode::Develop` (`u16`) and `OutputMode::DevelopU8` (`u8`) measure `ExactDepth` on the developed pixel buffer; `Linear`, `LinearExtended`, and `CameraRaw` attach `FloatClaims` without integer depth claims.
- **Cooperative cancellation (`how-far`)**: Single-poll non-sticky stops (`StopReason::TimedOut`, `Cancelled`) are never swallowed; long-running decode/develop stages check `Pulse` at <= 20 ms intervals (verified with `how-far-really`).
- **Incremental input admission (`zencodec`)**: `RawIncremental` enforces `max_input_bytes` and `max_memory_bytes` before requesting additional prefix bytes, retains the job pulse across cached header probes and incremental steps, and matches one-shot decode output bit-for-bit.
- **0-LSB sensor oracle**: `ZENRAW_ORACLE_TEST=1 cargo test --test libraw_oracle` verifies 0-LSB raw sample parity against upstream LibRaw 0.22.3 (`unprocessed_raw` / `4channels -B`) and RGB ratio alignment against `dcraw_emu` across CC0 camera corpora.
- **No external subprocesses, no `unsafe`**: `#![forbid(unsafe_code)]` across all workspace crates; `std::process::Command` is test-only (oracle harness).
