# Demosaicing Algorithms

Bayer CFA patterns (`RGGB`, `BGGR`, `GRBG`, `GBRG`) and Fujifilm 6×6 X-Trans patterns sample one color channel per sensor site. Demosaicing reconstructs the missing two channels at each pixel.

## Implemented Algorithms in `zenraw`

`zenraw-develop` provides three `DemosaicMethod` choices, all implemented in pure `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc` Rust with cooperative `how_far::Pulse` cancellation:

| Method | Bayer Implementation | X-Trans (6×6) Implementation | Speed (1 MP, x86-64) | Best For |
|---|---|---|---|---|
| `DemosaicMethod::Bilinear` | 3×3 same-color neighbor average | 5×5 inverse-distance weighted average | ~500 Mpix/s | Fast thumbnails & previews |
| `DemosaicMethod::Rcd` *(default)* | Ratio Corrected Demosaicing (3-row/5-row rolling buffers + `#[attune]` `f32x8` SIMD) | 4-axis directional Green + green-edge-guided `(R-G, B-G)` interpolation | ~165 Mpix/s (Bayer), ~65 Mpix/s (X-Trans) | Default general photography |
| `DemosaicMethod::Mlri` | Directional LMMSE Green + Guided Residual Interpolation R/B + edge-gated 3×3 chroma median | 2-pass homogeneity-guided directional X-Trans + color-difference Green refinement + chroma median | ~14 Mpix/s (Bayer), ~25 Mpix/s (X-Trans) | Fine texture, aliasing/moiré resistance, high-ISO |

Non-CFA layouts (`SensorLayout::LinearRaw`, `SensorLayout::Monochrome`) bypass CFA demosaicing and extract linear RGB directly.

## Pre-Demosaic White Balance

For CFA sensors in all modes other than `OutputMode::CameraRaw`, `zenraw-develop` applies white balance multipliers **before** demosaicing (`sensor[y, x] *= wb[cfa_color]`, normalized so `min(wb) == 1.0`). Operating on white-balanced channels keeps cross-channel gradients consistent across neutral edges and reduces chromatic zipper and fringe artifacts.

## Algorithm Overview

### 1. Bayer RCD (`DemosaicMethod::Rcd`)
Ratio Corrected Demosaicing computes horizontal, vertical, and diagonal (`P`, `Q`) directional strengths from the raw Bayer plane:
1. Compute low-pass filtered local intensity (`LPF`) and directional horizontal/vertical raw differences (`VH_dir`) using a 5-row rolling ring buffer and `#[attune(_*_t, define(f32x8))]` SIMD horizontal passes.
2. Reconstruct missing Green values at R/B sites using ratio-corrected directional blending weighted by `VH_dir`.
3. Reconstruct R at B (and B at R) along diagonal `P`/`Q` directions using `(R - G)` and `(B - G)` color differences.
4. Reconstruct R and B at G sites using horizontal/vertical color differences guided by `VH_dir`.

Rolling 3-row/5-row buffers cut intermediate scratch allocations roughly in half compared to full-frame intermediate planes while keeping L1/L2 cache locality high.

### 2. Bayer MLRI (`DemosaicMethod::Mlri`)
Minimized-Laplacian Residual Interpolation targets maximum detail fidelity and moiré suppression:
1. **Directional LMMSE Green**: Estimates horizontal and vertical green candidates via second-order color-difference predictors, then blends them by local minimum-mean-square-error directional variance weights.
2. **Guided Residual Interpolation (R/B)**: Fits local linear guided-filter coefficients `(a, b)` relating each known chroma plane to the reconstructed green plane (`C ≈ a·G + b`) and interpolates the smooth residual `C - (a·G + b)`, eliminating false color along sharp chromatic transitions.
3. **Edge-Gated 3×3 Chroma Median**: Suppresses isolated single-pixel color moiré while preserving true chromatic edges.

### 3. Fujifilm 6×6 X-Trans (`Rcd` & `Mlri`)
Fujifilm's 6×6 X-Trans CFA repeats an irregular 36-site pattern with 20 Green, 8 Red, and 8 Blue pixels (and rotated phase offsets on models such as X-E2):
- **1-Pass Directional (`DemosaicMethod::Rcd`)**: Phase-invariant 4-axis (`H`, `V`, `D1`, `D2`) directional Green reconstruction over the 6×6 neighborhood followed by green-edge-guided `(R-G, B-G)` color-difference interpolation.
- **2-Pass Homogeneity-Guided (`DemosaicMethod::Mlri`)**: Evaluates directional hypotheses across all 4 axes, selects locally homogeneous directions, refines Green via color differences, and applies edge-gated chroma median filtering.

## SIMD Tier Parity

The SIMD passes in `crates/zenraw-develop/src/demosaic/rcd.rs` use `archmage` `#[attune(_*_t, define(f32x8))]` and `attuned!` across x86-64-v3, NEON, WASM128, and scalar backends. Under `--features _dev`, `for_each_token_permutation` verifies consistent output across every runtime SIMD tier permutation.
