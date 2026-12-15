# zenraw roadmap

The 0.4 candidate uses native Rust RAW parsers, a development pipeline, and a zencodec adapter. The verified camera formats and variants are in the [README](../README.md#supported-formats).

## Not yet supported

| Format or operation | Work remaining |
| --- | --- |
| Panasonic and Leica V5 | Implement V5 decoding and qualify a real sensor plane. [#41](https://github.com/imazen/zenraw/issues/41) |
| Panasonic and Leica uncompressed RAW | Qualify older packed and unpacked layouts with independent sensor comparisons. [#42](https://github.com/imazen/zenraw/issues/42) |
| Pentax and TIFF-EP PackBits | Implement standard byte-run decompression. The verified Pentax *ist DL uses the same tag for an ordinary packed 12-bit strip. [#43](https://github.com/imazen/zenraw/issues/43) |
| DNG second hue/saturation map | Interpolate the two maps by illuminant and verify the developed color. [#44](https://github.com/imazen/zenraw/issues/44) |
| DNG TrimBounds | Crop in opcode order and carry the resulting origin into later operations. [#45](https://github.com/imazen/zenraw/issues/45) |
| DNG lossy JPEG | Qualify real RAW tiles against independently decoded samples. [#46](https://github.com/imazen/zenraw/issues/46) |
| DNG JPEG XL | Qualify real DNG tiles across component layouts and image edges. [#47](https://github.com/imazen/zenraw/issues/47) |
| Floating-point DNG | Qualify real files and bit-exact floating-point samples. [#48](https://github.com/imazen/zenraw/issues/48) |
| DNG Deflate | Qualify real sensor rows with the horizontal and floating-point predictors. [#49](https://github.com/imazen/zenraw/issues/49) |
| Canon CR2 sRAW and mRAW | Verify camera RGB samples and slice handling in both subsampling layouts. [#50](https://github.com/imazen/zenraw/issues/50) |
| Nikon NRW and HE* | The decoder recognizes and refuses these variants. Qualify both sensor paths against independent samples. [#51](https://github.com/imazen/zenraw/issues/51) |
| Sony SRF and SR2 | The decoder recognizes the legacy models and refuses their RAW files. Qualify their sensor samples independently of the ARW corpus. [#52](https://github.com/imazen/zenraw/issues/52) |
| Fujifilm compressed Bayer RAF | The decoder refuses Bayer IS streams. Qualify decoded samples and CFA layout against an independent reader. [#53](https://github.com/imazen/zenraw/issues/53) |
| Additional TIFF-EP camera formats | Qualify each format and compression beyond the Leaf Aptus MOS witness. [#54](https://github.com/imazen/zenraw/issues/54) |

## Later work

- Stream rows or strips with bounded memory on large sensors where the container permits sequential reads.
- Expand camera-profile coverage and qualify external lens profiles.
- Profile demosaicing, denoising and warp kernels across supported SIMD targets.
- Add a linear DNG writer and optional dual-demosaic blending.
