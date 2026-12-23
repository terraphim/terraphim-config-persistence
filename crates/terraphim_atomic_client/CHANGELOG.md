# Changelog
All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Removed

- The `export_store` feature and the `#[wasm_bindgen]` constructor for `Store` that it enabled on wasm32. The feature did not compile (E0107, E0277, and "constructors are not supported" for `Store`), and no Terraphim repository enabled it. The `wasm` feature and the wasm32 library build do not change. A browser caller can build a `Store` with `Store::new(Config { .. })` from Rust (#74).
