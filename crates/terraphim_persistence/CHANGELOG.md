# Changelog
All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

3.0.0 replaces redb with the plain-file store (ADR-3756 revision 2, terraphim-ai#3756 comments 134090 and the owner's decision record). The redb backend of the 3.0 development line never shipped.

### Removed (3.0.0, breaking)

- **The `sqlite`, `redb` and `dashmap` backends.** A settings profile of `type = "sqlite"` or `"redb"` is a start-up error that names the profile and the migrator. Move 1.x data (1.0.0 to 1.23.1) once with `terraphim-store-migrate`. `type = "dashmap"` is a start-up error that names `memory`. The `redb`, `dashmap`, `services-redb` and `services-dashmap` features remain, empty and deprecated, so manifests that enable them still resolve; `services-s3` remains an alias of `s3`.
- **opendal for local storage.** It is now used only by the opt-in `s3` feature.
- **The `compression` module and zstd.** Values are stored as written; caches are rebuildable. The migrator decompresses values that 1.x compressed.
- **The 1 MiB speed test** written on every start-up, and the measured latency it produced.
- **The detached cache write-back.** It copied a value loaded from a slower profile into the fastest one; it could write an old value after a newer save.
- **The `regex` and `tracing-subscriber` dependencies.** `Persistable::normalize_key` gives the same keys without regex. A key with no letter or digit now hashes with FNV-1a-64 instead of `DefaultHasher`, which is not stable across Rust releases.
- **`terraphim_persistence::atomic`** (`AtomicStore`, `AtomicBatch`, `SqliteAtomicStore`, `UnsupportedAtomicStore` and the rest of the module). It had only a SQLite implementation and no users in the release train; the owner chose removal at 3.0.0 (terraphim-ai#3756 comment 133081).
- **`selection::store` and `SelectionFile::set`**, the whole-file selection writes that could lose a concurrent change to another field.

### Added (3.0.0)

- **The `file` profile** (`type = "file"`, alias `fs`, with `root`), served by the new `terraphim_store` crate. It keeps one checksummed file per key and replaces each file atomically (temp file, fsync, rename, directory fsync). Every read verifies the record: its lengths, its CRC-32C and its key. There are no locks anywhere.
- **`DeviceStorage::probe`, `DeviceStorage::from_settings_lazy` and `ProfileStore::probe`.** `DeviceStorage::instance` is now lazy: it touches no disk until the first operation. `from_settings` still probes, so a process that holds its own settings fails closed at start-up when a file store cannot be used. An `s3` profile is not contacted by the probe; its errors surface at the first operation. After a probe, an operation on that handle that finds a store's directory gone reports `Unavailable`, never an empty store. This is measured once per operation and holds per handle: another, unprobed handle may re-create the path. The server, the orchestrator and tinyclaw probe at start-up; the CLI does not.
- **`StorageErrorKind::Corrupt` and `StorageErrorKind::Unavailable`**, and `Error::storage_kind`.
- **`Persistable::data_class` and `DataClass`.** Durable values (the default) are synced before a save returns. A damaged or unparseable durable value is an error, and is never deleted. Cache values (`Thesaurus`, `Document`) are written without syncs; a damaged one is evicted and reported as not found, so its owner rebuilds it.
- **`ProfileStore::within`**, a view that prefixes every key (for per-instance single-writer state); `ProfileStore::write_cache`, `scheme` and `is_durable`.
- **`conversation::FileConversationPersistence`**, with `with_storage`. Conversations keep a summary per conversation instead of a shared index, so concurrent saves lose nothing. `OpenDALConversationPersistence` is a deprecated alias.
- **Document content hash** (with terraphim_types' `Document::content_hash`, owner decision Q1). A save sets it to the lower-case hex SHA-256 of the body, with the store's pure-Rust SHA-256 (`document::content_hash`). A load checks it: a cached document whose body no longer matches is evicted from every profile and reported as not found, so its owner rebuilds it. A document without a hash (1.x) still loads.
- **`selection::SelectionFile`'s field API** (`role`, `set_role`, `project`, `set_project`, `clear_project`, `current`) and `selection_dir`. A project's choice is a role, an explicit "follow the host" (`set_project(hash, None)`, an empty record), or none (`clear_project`), so the caller's default applies.

### Changed (3.0.0, breaking)

- **Keys.** A thesaurus is cached at `thesaurus/<role>/<source hash>.json`, or `.../unhashed.json` when it has no source hash (was `thesaurus_<role>.json`). Callers set the hash before `load`; a save removes the role's entries for other hashes. A document is at `document/<id>.json` (was `document_<id>.json`). `thesaurus::role_prefix` gives a role's prefix.
- **`ProfileStore::list` is recursive** and returns keys only. Before, it listed one level and included directory entries ending in `/`.
- **`DeviceStorage::profiles`' third field** is a static rank (memory 0, file 1, s3 2), no longer a latency in nanoseconds. `fastest()` is the lowest rank.
- **A durable value that fails to load is an error**, not a miss. Loads try the profiles in rank order; only a missing key moves on to the next.
- **The role selection** is one record per field in `<default_data_path>/selection` (was the whole-file `selection.json` of the 3.0 development line). `selection_path` is now `selection_dir`.
- **`memory::create_multi_profile_device_settings`** takes the file profile's root and pairs `memory` with `file` (was `memory` with `dashmap`, behind the `dashmap` feature).
- **Default features are none.** `file` and `memory` are always compiled, and `s3` is opt-in.

### Single writer is the caller's job

The store has no locks. The last write of a key wins, which is what the configuration record, the role selection and the caches need. A consumer whose state must have one writer (the orchestrator's cursors, tinyclaw's durable bus) must run one process per data directory, or keep its keys apart with `ProfileStore::within`. Unlike redb, the store does not refuse a second process.

## [1.21.2] - 2026-12-09

### Changed

- Published to crates.io and to the terraphim registry as the identical `.crate`, at a version above the maximum on either source (same-version copies on the two sources had different contents). Terraphim dependencies now resolve from crates.io: `terraphim_settings` 1.20.6, `terraphim_types` 1.23.2. No code change: `src/` is identical to the registry 1.21.1 release (terraphim-ai#3720, #34).

## [1.21.1] - 2026-11-30

### Fixed
- 1.21.0 has been yanked from the terraphim registry. It was published from
  the crates.io-ready manifests, so its packaged `Cargo.toml` resolved
  `terraphim_settings` and `terraphim_types` from crates.io. A consumer that
  takes `terraphim_types` from the terraphim registry (terraphim-tinyclaw,
  for example) then built two copies of it, and `terraphim_middleware`
  failed with E0599 because the `Persistable` methods were implemented for
  the other copy of `Document` and `Thesaurus`. 1.21.1 is the same code,
  published with `scripts/publish-terraphim-registry.sh`, which points every
  terraphim dependency at the terraphim registry in the packaged manifest
  and checks that it does before uploading. See `RELEASING.md`.

## [1.21.0] - 2026-11-29

### Security
- Clear RUSTSEC-2026-0459 (CVE-2026-119375): move `rusqlite` from 0.32 to
  0.41, which pulls in `libsqlite3-sys` 0.39.1 and bundles SQLite 3.54.1.
  The vulnerable `libsqlite3-sys` 0.30.1 is no longer in the dependency graph.

### Changed
- The `sqlite` feature no longer enables `opendal/services-sqlite`. That
  service links SQLite through sqlx 0.8, which pins `libsqlite3-sys` ^0.30;
  no opendal release up to 0.59.5 moves off it, and because `libsqlite3-sys`
  declares `links = "sqlite3"` it cannot share a build with the fixed
  version. The `sqlite` profile is now served by an in-crate rusqlite adapter
  over the same OpenDAL kv interface. Profile keys (`connection_string`,
  `table`, `root`, `key_field`, `value_field`, `datadir`), the table layout
  and the stored BLOB values are unchanged. `connection_string` is parsed
  exactly as sqlx-sqlite 0.8.6 parsed it: the `sqlite://` or `sqlite:`
  prefix is stripped, the database path is percent-decoded (so
  `sqlite:data%20one.db` still opens `data one.db`, and a path that does not
  decode to UTF-8 is rejected), `:memory:` and `mode=memory` select an
  in-memory database, and only the `mode`, `cache`, `immutable` and `vfs`
  query parameters are accepted, with the same values and open flags.
  Existing databases therefore open from the same file as before.
- `rusqlite` now enables its `bundled` feature. sqlx used to switch it on for
  the whole build; without it the crate would link the system SQLite.
- Listing under a `sqlite` profile now matches the key prefix exactly. The
  previous service used `LIKE`, which folded ASCII case and treated `%` and
  `_` in paths as wildcards.
- Rows whose value is stored as TEXT rather than BLOB are read as their bytes.
- Table preparation for a `sqlite` profile now resolves `connection_string`
  with the same parser, so it prepares the file the operator opens. It used
  to drop only the query parameters and open the rest literally, creating a
  file whose name began with the `sqlite:` prefix or kept its percent
  escapes.
- Minimum supported Rust version rises to 1.89 (required by `rusqlite` 0.41).

### Migration notes
- The public Rust API of this crate is unchanged.
- A crate that used `opendal::services::Sqlite` only because this crate's
  `sqlite` feature switched it on must now enable `opendal/services-sqlite`
  itself. Doing so brings back sqlx and `libsqlite3-sys` 0.30, which cannot
  resolve alongside this release.
- Any crate in the same build that requires `rusqlite` below 0.41, or
  `libsqlite3-sys` below 0.39, fails to resolve with this release (one
  `sqlite3` link per build). It must move to `rusqlite` 0.41 at the same time.

## [0.1.0](https://github.com/terraphim/terraphim-ai/releases/tag/terraphim_persistence-v0.1.0) - 2024-04-29

### Other
- Prefix all crates with `terraphim_` for consistency
