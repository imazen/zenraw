# zenraw-parse

Pure-Rust, `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc` camera RAW and DNG container, metadata, and bitstream parser.

Part of the [`zenraw`](https://github.com/imazen/zenraw) workspace. Most applications should depend on the top-level [`zenraw`](https://crates.io/crates/zenraw) crate for full RAW development and `zencodec` integration.

## Supported Formats

- **Adobe DNG**: Integer uncompressed and lossless JPEG, Apple ProRAW / Samsung Expert RAW `LinearRaw`, `OpcodeList1/2/3`, `ProfileGainTableMap`.
- **Camera RAW**: Canon CR2 (sliced Bayer), Nikon NEF (uncompressed, lossless Huffman, lossy curves, opt-in `nikon-he` via `ticoraw`), Sony ARW (1.0/2.x/4.0), Fujifilm RAF (Bayer + X-Trans, uncompressed + `"IS"` compressed), Pentax PEF, Panasonic/Leica RW2/RWL, Olympus/OM System ORF (`IIRO`/`IIRS`), Leaf Aptus MOS.
- **Metadata**: EXIF/DNG tag reader & preview extractor, `no_std` XMP locator, MakerNotes, Apple MPF HDR gain-map extraction.

## AI-Generated Code Notice

Developed with AI coding assistance. Not all code has been manually line-reviewed; review critical paths before production use.

## License

Dual-licensed under [AGPL-3.0-only](https://github.com/imazen/zenraw/blob/main/LICENSE-AGPL3) or [Imazen Commercial](https://github.com/imazen/zenraw/blob/main/LICENSE-COMMERCIAL) (permissive commercial terms starting at $1 for qualifying startups, scaling by revenue/headcount — see [imazen.io/pricing](https://www.imazen.io/pricing)).
