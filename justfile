# zenraw development tasks

# Run deterministic workspace tests (all features)
test:
    cargo test --workspace --all-features

# Run unit tests only (fast)
unit:
    cargo test --workspace --lib --all-features

# Run LibRaw 0.22.3 0-LSB oracle suite (requires LIBRAW_BIN_DIR + ZENRAW_CORPUS_DIR)
oracle:
    ZENRAW_ORACLE_TEST=1 cargo test --release --test libraw_oracle --features nikon-he,jpeg,jxl,exif,xmp,apple -- --nocapture

# Check key feature permutations & no_std/wasm32 builds
check:
    cargo check --workspace --no-default-features
    cargo check --workspace --no-default-features --features deflate
    cargo check --workspace
    cargo check --workspace --all-features
    cargo check --workspace --lib --no-default-features --features deflate --target wasm32-unknown-unknown

# Clippy across default, no-default, and all features
lint:
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo clippy --workspace --no-default-features -- -D warnings

# Format and regenerate public-API snapshots (docs/public-api/)
fmt:
    cargo fmt
    cargo test --manifest-path apidoc/Cargo.toml

# Regenerate public-API surface snapshots (docs/public-api/)
api-doc:
    cargo test --manifest-path apidoc/Cargo.toml

# Verify committed public-API surface snapshots are current
api-doc-check:
    ZEN_API_DOC=check cargo test --manifest-path apidoc/Cargo.toml

# Verify rustdoc builds with zero warnings
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features

# Run zenbench development pipeline benchmarks
bench:
    cargo bench --bench develop_pipeline

# Run SIMD tier parity tests
simd-parity:
    cargo test --workspace --features _dev

# Verify workspace crate packaging (no publish)
package-check:
    cargo package --workspace --no-verify --allow-dirty

# Local CI sanity check
ci: fmt lint doc test api-doc-check
