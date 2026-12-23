# terraphim_store

The Terraphim plain-file store (ADR-3756 revision 2): one checksummed file per key. Writes go through a temp file, fsync, rename and a directory fsync. There are no locks: the last writer wins, and keeping one writer per key, where that matters, is the caller's job.

- `FileStore`: the store, in a directory. It is lazy: nothing touches the disk until the first operation. `probe` creates and checks it, on the first probe only. After a probe, an operation that finds the store missing reports an error, not an empty store. Each operation measures availability at one point during the call, so a store removed after that point is reported by the next operation. The probe state belongs to one handle: another, unprobed handle on the same path (in any process) may create a new, empty store there, because there are no locks between handles or processes.
- `MemoryStore`: the same contract, in process memory.
- `Durability::Cache` skips the syncs for rebuildable values. A damaged cache file fails its checksum.

Synchronous, std only, no async runtime and no serde. The record format is in `terraphim_store_core`.
