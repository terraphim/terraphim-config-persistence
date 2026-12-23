# terraphim_store_core

The `no_std` core of the Terraphim plain-file store (ADR-3756 revision 2). It has no dependencies.

- `key`: key validation, and the key-to-file-name codec. It is injective for names up to 200 encoded bytes, safe on case-insensitive file systems and on Windows, and collision-resistant (SHA-256, 128 bits) for longer names, whose key the store compares on every read, write and delete.
- `record`: the versioned record format. Each record is framed by its lengths and ends in a CRC-32C, so torn, truncated or damaged files are detected.
- `crc32c`, `sha256`, `fnv`: the checksum, the long-name hash and a small key hash.
- `selection`: the keys of the role selection's per-field records.

Without the default `alloc` feature, the crate validates keys, decodes records in place and computes checksums. The file I/O is in `terraphim_store`.
