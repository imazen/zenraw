# zenraw benchmarks

`zenraw` uses [zenbench](https://github.com/imazen/zenbench) to track kernel and end-to-end development performance across releases.

## Running benchmarks

```sh
cargo bench --bench develop_pipeline
```

`benches/develop_pipeline.rs` synthesizes calibrated 1 MP Bayer and X-Trans frames in-process (zero external corpus required) and measures interleaved groups:

- `bayer_demosaic_1mp`: `Bilinear`, `Rcd` (SIMD), `Mlri`
- `xtrans_demosaic_1mp`: 1-pass directional (`Rcd`), 2-pass homogeneity-guided (`Mlri`)
- `develop_1mp_end_to_end`: `normalize_u16_simd`, full develop with RCD, full develop with RCD + `NoiseProfile` wavelet denoise, full develop with MLRI
- `highlight_and_denoise_1mp`: opponent-color highlight reconstruction, À-Trous wavelet denoise

Build **without** `-C target-cpu=native` so numbers reflect the runtime SIMD dispatch (`archmage`) that ships to users.

## Release baseline snapshot

`benchmarks/baseline.csv` holds the compact `zenbench --format=csv` snapshot for release regression checks (`cargo bench --bench develop_pipeline -- --format=csv > benchmarks/baseline.csv`). Raw `.json.gz` runs are kept out of Git.
