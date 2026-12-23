# terraphim_persistence

The storage layer for Terraphim. From 3.0.0 it sits on the plain-file store, `terraphim_store` (ADR-3756 revision 2): one checksummed file per key, replaced atomically, with no locks. Every process on a host shares one store. See `examples/simple_struct.rs`.

- `save_to_one` saves to a single profile.
- `save` saves to every configured profile.
- `load` reads from the profiles in rank order (memory, then file, then s3).

Profiles come from the settings file (`terraphim_settings`), with the `TERRAPHIM_` prefix for environment overrides:

```toml
# The plain-file store; `root` is its directory.
[profiles.file]
type = "file"
root = "${TERRAPHIM_DATA_PATH:-~/.terraphim}/store"

# Process memory, for tests.
[profiles.memory]
type = "memory"

# Only with the opt-in `s3` feature.
# [profiles.s3]
# type = "s3"
# bucket = "terraphim"
```

`DeviceStorage::instance` is lazy: nothing touches the disk until the first operation. A process that must fail closed calls `DeviceStorage::probe` at start-up, or builds its storage with `DeviceStorage::from_settings`, which probes.

A 1.x `sqlite` or `redb` profile is a start-up error. Move its data once with `terraphim-store-migrate`.
