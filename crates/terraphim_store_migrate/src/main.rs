//! `terraphim-store-migrate`: moves a terraphim_persistence 1.x store
//! (1.0.0 to 1.23.1) into the 3.0 plain-file store, once (ADR-3756
//! revision 2, terraphim-ai#3756 comment 134090).
//!
//! ```text
//! terraphim-store-migrate (--sqlite FILE | --redb FILE) --store DIR
//!     [--table terraphim_kv] [--key-field key] [--value-field value]
//!     [--redb-table terraphim]
//! ```
//!
//! Sources:
//! - `--sqlite`: the `sqlite` profile, the default of every 1.x release
//!   (`table = "terraphim_kv"`, columns `key` and `value`). The SQLite file
//!   is never changed: a store runs in WAL mode, and a process that exits
//!   without a checkpoint leaves its rows in `<file>-wal`. So the store
//!   (`<file>`, `<file>-wal`, `<file>-shm`) is copied into a scratch
//!   directory beside the target, SQLite replays the log on the copy, and
//!   the copy is removed afterwards.
//! - `--redb`: a `redb` profile (opt-in in 1.x, and the 3.0 development
//!   line); one table of path to bytes. A redb 4 file (1.22.0 to 1.23.1) is
//!   opened read-only; a redb 2 file (1.0.0 to 1.21.x) is read from an
//!   upgraded scratch copy. The source is never changed.
//!
//! What is copied:
//! - durable entries, byte for byte under their own keys;
//! - cache entries under their 3.0 keys: `thesaurus_<role>.json` becomes
//!   `thesaurus/<role>/<source_hash or unhashed>.json`, and
//!   `document_<id>.json` becomes `document/<id>.json`;
//! - a summary for every conversation (`conversation-summaries/<id>.json`).
//!
//! What is skipped: `test` (the 1 MiB speed probe every 1.x start-up
//! wrote) and `conversations/index.json` (3.0 lists the summaries instead).
//! A value 1.x compressed (its `ZSTD` envelope around a zstd frame) is
//! decompressed. Two source rows that map to one key (`/k` and `k`, a 1.x
//! cache key and its 3.0 form) are kept only when their bytes are equal;
//! otherwise the migration stops, rather than drop either, and every row
//! that was not skipped is accounted for before the copy is checked.
//!
//! The target directory must not exist: it is reserved atomically, so a
//! store is never mixed into another, and two runs on one target cannot
//! both write. After copying, every key is read back through the store and
//! its SHA-256 compared; the report lists the count and a digest of all
//! pairs. Exit 0 on success, 1 on a check that failed, 2 on a usage error.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use redb::{ReadableDatabase, ReadableTable, TableDefinition};
use sha2::{Digest, Sha256};
use terraphim_store::{Durability, FileStore, Store};

enum Source {
    Sqlite(PathBuf),
    Redb(PathBuf),
}

struct Args {
    source: Source,
    store: PathBuf,
    table: String,
    key_field: String,
    value_field: String,
    redb_table: String,
}

fn parse_args() -> Result<Args, String> {
    let mut sqlite = None;
    let mut redb = None;
    let mut store = None;
    let mut table = "terraphim_kv".to_string();
    let mut key_field = "key".to_string();
    let mut value_field = "value".to_string();
    let mut redb_table = "terraphim".to_string();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--sqlite" => sqlite = Some(PathBuf::from(value()?)),
            "--redb" => redb = Some(PathBuf::from(value()?)),
            "--store" => store = Some(PathBuf::from(value()?)),
            "--table" => table = value()?,
            "--key-field" => key_field = value()?,
            "--value-field" => value_field = value()?,
            "--redb-table" => redb_table = value()?,
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    let ident = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    for (name, v) in [
        ("--table", &table),
        ("--key-field", &key_field),
        ("--value-field", &value_field),
    ] {
        if !ident(v) {
            return Err(format!(
                "{name} must be an SQL identifier of letters, digits and _"
            ));
        }
    }
    let source = match (sqlite, redb) {
        (Some(s), None) => Source::Sqlite(s),
        (None, Some(r)) => Source::Redb(r),
        (Some(_), Some(_)) => return Err("give one of --sqlite and --redb, not both".into()),
        (None, None) => return Err("--sqlite FILE or --redb FILE is required".into()),
    };
    Ok(Args {
        source,
        store: store.ok_or("--store is required")?,
        table,
        key_field,
        value_field,
        redb_table,
    })
}

/// One stored entry: the root-relative path and its bytes.
type Row = (String, Vec<u8>);

/// A failure: the exit code and the message.
type Failure = (u8, String);

/// The outcome of a migration.
#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    pub rows: usize,
    /// Source rows copied (every row but the skipped ones).
    pub sources: usize,
    pub caches: usize,
    pub skipped: usize,
    pub summaries: usize,
    pub unsummarised: Vec<String>,
    /// SHA-256 over every (key, value) pair written, in key order.
    pub digest: String,
}

fn source_path(a: &Args) -> &Path {
    match &a.source {
        Source::Sqlite(p) | Source::Redb(p) => p,
    }
}

/// Reads every row, maps it to the 3.0 layout, writes and checks the copy.
fn migrate(a: &Args) -> Result<Report, Failure> {
    let env = |e: String| (2u8, e);
    let source = source_path(a);
    if !source.is_file() {
        return Err(env(format!("{}: no such file", source.display())));
    }
    let rows = match &a.source {
        Source::Sqlite(sqlite) => {
            let scratch = Scratch::create(&a.store).map_err(env)?;
            let copied = scratch.copy_store(sqlite).map_err(env);
            let result = copied.and_then(|()| sqlite_rows(a, &scratch.dir.join("store.db")));
            // The copy of the user's store is removed before anything else
            // happens; a failure to remove it is an error, never a silent
            // success.
            scratch.remove().map_err(|e| (1u8, e))?;
            result?
        }
        Source::Redb(redb) => redb_rows(a, redb)?,
    };
    let plan = plan(rows)?;
    write_and_check(a, plan)
}

/// The scratch directory holding a copy of a SQLite store. Removed by
/// [`Scratch::remove`] on every path that reaches it, and by `Drop` (best
/// effort) on any other way out.
struct Scratch {
    dir: PathBuf,
    removed: bool,
}

impl Scratch {
    /// A new, empty directory beside the target, named by process id and
    /// time so a reused process id cannot collide with a leftover.
    fn create(target: &Path) -> Result<Self, String> {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = parent.join(format!(
            ".terraphim-store-migrate.{}.{nanos}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Self {
            dir,
            removed: false,
        })
    }

    /// Copies `<sqlite>` and, when present, its `-wal` and `-shm` files.
    fn copy_store(&self, sqlite: &Path) -> Result<(), String> {
        for suffix in ["", "-wal", "-shm"] {
            let mut from = sqlite.as_os_str().to_owned();
            from.push(suffix);
            let from = PathBuf::from(from);
            if from.is_file() {
                std::fs::copy(&from, self.dir.join(format!("store.db{suffix}")))
                    .map_err(|e| format!("{}: {e}", from.display()))?;
            }
        }
        Ok(())
    }

    fn remove(mut self) -> Result<(), String> {
        self.removed = true;
        std::fs::remove_dir_all(&self.dir).map_err(|e| {
            format!(
                "could not remove the scratch copy of the store at {}: {e}",
                self.dir.display()
            )
        })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.removed {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Every row of the copied SQLite store, in key order.
fn sqlite_rows(a: &Args, store: &Path) -> Result<Vec<Row>, Failure> {
    let source = source_path(a);
    let env = |e: String| (2u8, e);
    let conn =
        rusqlite::Connection::open(store).map_err(|e| env(format!("{}: {e}", source.display())))?;
    let sql = format!(
        "SELECT `{}`, `{}` FROM `{}` ORDER BY `{}`",
        a.key_field, a.value_field, a.table, a.key_field
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| env(format!("{}: {e}", source.display())))?;
    stmt.query_map([], |row| {
        let key: String = row.get(0)?;
        let value = match row.get_ref(1)? {
            rusqlite::types::ValueRef::Blob(b) | rusqlite::types::ValueRef::Text(b) => b.to_vec(),
            other => {
                return Err(rusqlite::Error::InvalidColumnType(
                    1,
                    "value".to_string(),
                    other.data_type(),
                ));
            }
        };
        Ok((key, value))
    })
    .and_then(|r| r.collect())
    .map_err(|e| (1u8, format!("reading {}: {e}", source.display())))
}

/// Every row of a redb store's table.
///
/// A store in the redb 4 file format (terraphim_persistence 1.22.0 to 1.23.1,
/// and the 3.0 development line) is opened read-only. One in the redb 2
/// format (1.0.0 to 1.21.x, opendal 0.54) is copied into a scratch
/// directory, the copy is upgraded with redb 2.6's `Database::upgrade`, and
/// the copy is read; the source file is never changed.
fn redb_rows(a: &Args, redb: &Path) -> Result<Vec<Row>, Failure> {
    let env = |e: String| (2u8, format!("{}: {e}", redb.display()));
    match redb::ReadOnlyDatabase::open(redb) {
        Ok(db) => read_redb_table(a, redb, &db),
        Err(redb::DatabaseError::UpgradeRequired(version)) => {
            let scratch = Scratch::create(&a.store).map_err(env)?;
            let result = upgraded_copy(&scratch, redb, version).and_then(|copy| {
                // Read-write: redb 4 repairs the upgraded copy on open, which
                // a read-only open refuses. It is our scratch copy, never
                // the source.
                let db = redb::Database::open(&copy).map_err(|e| env(e.to_string()))?;
                read_redb_table(a, redb, &db)
            });
            scratch.remove().map_err(|e| (1u8, e))?;
            result
        }
        Err(e) => Err(env(e.to_string())),
    }
}

/// Copies a redb 2 file into `scratch` and upgrades the copy.
fn upgraded_copy(scratch: &Scratch, redb: &Path, version: u8) -> Result<PathBuf, Failure> {
    let env = |e: String| (2u8, format!("{}: {e}", redb.display()));
    let copy = scratch.dir.join("store.redb");
    std::fs::copy(redb, &copy).map_err(|e| env(e.to_string()))?;
    let mut old = redb2::Database::open(&copy).map_err(|e| {
        env(format!(
            "file format version {version}, and redb 2 cannot open it: {e}"
        ))
    })?;
    old.upgrade().map_err(|e| {
        env(format!(
            "cannot upgrade a copy from file format version {version}: {e}"
        ))
    })?;
    Ok(copy)
}

fn read_redb_table(a: &Args, redb: &Path, db: &impl ReadableDatabase) -> Result<Vec<Row>, Failure> {
    let env = |e: String| (2u8, format!("{}: {e}", redb.display()));
    let def: TableDefinition<&str, &[u8]> = TableDefinition::new(&a.redb_table);
    let txn = db.begin_read().map_err(|e| env(e.to_string()))?;
    let table = txn.open_table(def).map_err(|e| env(e.to_string()))?;
    let mut rows = Vec::new();
    for entry in table.iter().map_err(|e| env(e.to_string()))? {
        let (k, v) = entry.map_err(|e| (1u8, format!("reading {}: {e}", redb.display())))?;
        rows.push((k.value().to_string(), v.value().to_vec()));
    }
    Ok(rows)
}

/// The envelope 1.x's `compression::maybe_compress` put in front of a zstd
/// frame (terraphim_persistence 1.x `compression.rs`, `COMPRESSED_MAGIC`).
const COMPRESSED_MAGIC: &[u8; 4] = b"ZSTD";

/// Undoes 1.x's `maybe_compress`, exactly as its `maybe_decompress` did:
/// a value that starts with the `ZSTD` envelope (and has more after it) is
/// the rest decompressed; any other value is as stored. JSON never starts
/// with `Z`, so a stored JSON value is never mistaken for an envelope.
fn maybe_decompress(key: &str, value: Vec<u8>) -> Result<Vec<u8>, Failure> {
    if value.len() > COMPRESSED_MAGIC.len() && value.starts_with(COMPRESSED_MAGIC) {
        zstd::decode_all(&value[COMPRESSED_MAGIC.len()..])
            .map_err(|e| (1u8, format!("{key}: cannot decompress: {e}")))
    } else {
        Ok(value)
    }
}

/// One key to write, and every source it represents.
struct Entry {
    bytes: Vec<u8>,
    /// The source keys (or `derived from <key>`) that map to this key.
    sources: Vec<String>,
}

/// What will be written: key to entry, plus the counts for the report.
struct Plan {
    entries: BTreeMap<String, Entry>,
    /// Source rows that were not skipped: each must be represented.
    source_rows: usize,
    caches: usize,
    skipped: usize,
    summaries: usize,
    unsummarised: Vec<String>,
}

impl Plan {
    /// Adds `bytes` at `target` for `source`. Two sources that map to one
    /// key (`/k` and `k`, `document_x.json` and `document/x.json`) are kept
    /// only when their bytes are equal; otherwise the migration stops
    /// rather than drop either.
    fn put(&mut self, target: String, bytes: Vec<u8>, source: String) -> Result<(), Failure> {
        if terraphim_store::store_core::key::validate(&target).is_err() {
            return Err((
                1,
                format!("{source:?} maps to {target:?}, which is not a valid 3.0 key"),
            ));
        }
        match self.entries.entry(target) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(Entry {
                    bytes,
                    sources: vec![source],
                });
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                if slot.get().bytes != bytes {
                    return Err((
                        1,
                        format!(
                            "{} and {source} both map to {} with different contents; refusing to drop either",
                            slot.get().sources.join(", "),
                            slot.key()
                        ),
                    ));
                }
                slot.get_mut().sources.push(source);
            }
        }
        Ok(())
    }
}

fn cache_key(key: &str, value: &[u8]) -> Option<String> {
    if let Some(name) = key
        .strip_prefix("thesaurus_")
        .and_then(|k| k.strip_suffix(".json"))
    {
        let hash = serde_json::from_slice::<serde_json::Value>(value)
            .ok()
            .and_then(|v| {
                v.get("source_hash")
                    .and_then(|h| h.as_str())
                    .map(str::to_string)
            })
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "unhashed".to_string());
        return Some(format!("thesaurus/{name}/{hash}.json"));
    }
    key.strip_prefix("document_")
        .and_then(|k| k.strip_suffix(".json"))
        .map(|name| format!("document/{name}.json"))
}

fn plan(rows: Vec<Row>) -> Result<Plan, Failure> {
    let mut plan = Plan {
        entries: BTreeMap::new(),
        source_rows: 0,
        caches: 0,
        skipped: 0,
        summaries: 0,
        unsummarised: Vec::new(),
    };
    for (raw_key, raw_value) in rows {
        // 1.x opendal paths are root-relative; tolerate a leading `/`.
        let key = raw_key.trim_start_matches('/').to_string();
        if key == "test" || key == "conversations/index.json" {
            plan.skipped += 1;
            continue;
        }
        plan.source_rows += 1;
        let value = maybe_decompress(&key, raw_value)?;
        if let Some(new_key) = cache_key(&key, &value) {
            plan.caches += 1;
            plan.put(new_key, value, raw_key)?;
            continue;
        }
        if let Some(id) = key
            .strip_prefix("conversations/")
            .and_then(|k| k.strip_suffix(".json"))
            .filter(|id| !id.contains('/'))
        {
            match serde_json::from_slice::<terraphim_types::Conversation>(&value) {
                Ok(conversation) => {
                    let summary = terraphim_types::ConversationSummary::from(&conversation);
                    let bytes =
                        serde_json::to_vec(&summary).map_err(|e| (1u8, format!("{key}: {e}")))?;
                    plan.put(
                        format!("conversation-summaries/{id}.json"),
                        bytes,
                        format!("derived from {raw_key}"),
                    )?;
                    plan.summaries += 1;
                }
                Err(_) => plan.unsummarised.push(key.clone()),
            }
        }
        plan.put(key, value, raw_key)?;
    }
    Ok(plan)
}

/// Removes a target this run created unless the run kept it.
struct Created<'a>(&'a Path, bool);

impl Created<'_> {
    fn keep(mut self) {
        self.1 = false;
    }
}

impl Drop for Created<'_> {
    fn drop(&mut self) {
        if self.1 {
            let _ = std::fs::remove_dir_all(self.0);
        }
    }
}

/// Writes the plan into a new store directory (an existing one is
/// refused), then checks the copy.
fn write_and_check(a: &Args, plan: Plan) -> Result<Report, Failure> {
    let env = |e: String| (2u8, e);
    if let Some(parent) = a.store.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| env(format!("{}: {e}", parent.display())))?;
    }
    // The target must be new. `create_dir` is atomic: an existing directory,
    // or one another run creates at the same moment, is refused and left as
    // it was, so a store is never mixed into another.
    match std::fs::create_dir(&a.store) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(env(format!(
                "{} already exists; migrate into a new directory",
                a.store.display()
            )));
        }
        Err(e) => return Err(env(format!("{}: {e}", a.store.display()))),
    }
    // From here the target is ours: a failure removes it again.
    let created = Created(&a.store, true);
    let store = FileStore::new(&a.store);
    store
        .probe()
        .map_err(|e| env(format!("{}: {e}", a.store.display())))?;
    for (k, entry) in &plan.entries {
        store
            .put(k, &entry.bytes, Durability::Durable)
            .map_err(|e| (1u8, format!("{k}: {e}")))?;
    }

    // Every source row that was not skipped is represented by exactly one
    // key: `Plan::put` refused any that would have been dropped.
    let represented = plan
        .entries
        .values()
        .flat_map(|e| &e.sources)
        .filter(|s| !s.starts_with("derived from "))
        .count();
    if represented != plan.source_rows {
        return Err((
            1,
            format!(
                "{} source rows, but {represented} are represented in the plan",
                plan.source_rows
            ),
        ));
    }
    // Check, through a fresh handle: every key reads back with the same
    // bytes, and nothing else is there.
    let check = FileStore::new(&a.store);
    let listed = check.list("").map_err(|e| (1u8, e.to_string()))?;
    let expected: Vec<&String> = plan.entries.keys().collect();
    if listed.iter().collect::<Vec<_>>() != expected {
        return Err((
            1,
            format!(
                "the store holds {} keys, {} were written",
                listed.len(),
                plan.entries.len()
            ),
        ));
    }
    let mut all = Sha256::new();
    for (k, entry) in &plan.entries {
        let v = &entry.bytes;
        let got = check
            .get(k)
            .map_err(|e| (1u8, format!("{k}: {e}")))?
            .ok_or_else(|| (1u8, format!("{k}: missing after the copy")))?;
        if Sha256::digest(&got.payload) != Sha256::digest(v) {
            return Err((1, format!("{k}: bytes differ after the copy")));
        }
        all.update((k.len() as u64).to_le_bytes());
        all.update(k.as_bytes());
        all.update((v.len() as u64).to_le_bytes());
        all.update(v);
    }
    created.keep();
    Ok(Report {
        rows: plan.entries.len(),
        sources: plan.source_rows,
        caches: plan.caches,
        skipped: plan.skipped,
        summaries: plan.summaries,
        unsummarised: plan.unsummarised,
        digest: format!("{:x}", all.finalize()),
    })
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("terraphim-store-migrate: {e}");
            return ExitCode::from(2);
        }
    };
    match migrate(&args) {
        Ok(r) => {
            println!(
                "migrated {} entries from {} source rows ({} cache entries under 3.0 keys, {} conversation summaries) from {} to {}; skipped {}; sha256 of all pairs {}",
                r.rows,
                r.sources,
                r.caches,
                r.summaries,
                source_path(&args).display(),
                args.store.display(),
                r.skipped,
                r.digest
            );
            for key in &r.unsummarised {
                println!(
                    "warning: {key} is copied but does not parse as a 3.0 conversation, so it has no summary and is not listed"
                );
            }
            ExitCode::SUCCESS
        }
        Err((code, e)) => {
            eprintln!("terraphim-store-migrate: {e}");
            ExitCode::from(code)
        }
    }
}
