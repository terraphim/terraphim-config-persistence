# Changelog
All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed (3.0.0, breaking)

- **Every shipped settings file, and `DeviceSettings::default_embedded`, has one `file` profile** at `<data path>/store` (ADR-3756 revision 2, terraphim-ai#3756 comment 134090). They no longer have the redb, dashmap, sled, s3 or atomicserver profiles. The file a first run writes (`settings_local_dev.toml`) no longer points under /tmp, so its data survives a reboot. (When neither the platform data directory nor a home directory can be found, `default_embedded` and the config path still fall back to /tmp, as before.)

## [1.20.6] - 2026-12-09

### Changed

- Published to crates.io and to the terraphim registry as the identical `.crate`, at a version above the maximum on either source (same-version copies on the two sources had different contents). Terraphim dependencies now resolve from crates.io: optional `terraphim_onepassword_cli` 1.0.1. No code change: `src/` is identical to the registry 1.20.5 release (terraphim-ai#3720, #34).

## [0.1.0](https://github.com/terraphim/terraphim-ai/releases/tag/terraphim_settings-v0.1.0) - 2024-04-29

### Other
- Prefix all crates with `terraphim_` for consistency
