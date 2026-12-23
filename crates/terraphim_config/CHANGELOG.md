# Changelog
All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Removed

- With the `typescript` feature, `Role`, `ServiceType`, `Haystack`, `KnowledgeGraph`, `KnowledgeGraphLocal`, `ConfigId` and `Config` no longer implement `wasm_bindgen`'s `WasmDescribe`, `IntoWasmAbi` and `FromWasmAbi`. tsify 0.5.8 deprecates `tsify(into_wasm_abi, from_wasm_abi)` because those impls leak memory (madonoharu/tsify#65). `derive(Tsify)` stays, so the TypeScript declarations do not change. To pass these types through `#[wasm_bindgen]`, wrap them in `tsify::Ts<T>` (#70).

## [1.20.7] - 2026-12-09

### Changed

- Published to crates.io and to the terraphim registry as the identical `.crate`, at a version above the maximum on either source (same-version copies on the two sources had different contents). Terraphim dependencies now resolve from crates.io: `terraphim_automata` 2.2.3 (was the registry 1.21.2+), `terraphim_rolegraph` 2.0.2 (was the registry 1.x), `terraphim_types` 1.23.2, `terraphim_persistence` 1.21.2, `terraphim_settings` 1.20.6; dev `terraphim_test_utils` 1.20.3. The automata and rolegraph moves are major-version dependency changes; `src/` is unchanged from 1.20.6 (terraphim-ai#3720, #34).

## [0.1.0](https://github.com/terraphim/terraphim-ai/releases/tag/terraphim_config-v0.1.0) - 2024-04-29

### Other
- formatting
- Prefix all crates with `terraphim_` for consistency
- `config` -> `terraphim_config`
