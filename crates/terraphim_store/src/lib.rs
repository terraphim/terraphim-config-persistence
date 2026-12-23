//! The Terraphim plain-file store (ADR-3756 revision 2, terraphim-ai#3756
//! comment 134090): one file per key, replaced atomically, with no locks
//! between processes or handles (within one handle, an in-process mutex
//! orders root creation; see below).
//!
//! # Layout
//!
//! ```text
//! <root>/FORMAT                     "terraphim-store 1\n"
//! <root>/kv/<bucket>/<name>         one record per key (terraphim_store_core::record)
//! <root>/kv/<bucket>/.<pid>.<nanos>.<n>.tmp   a write in progress
//! ```
//!
//! The bucket and name come from [`terraphim_store_core::key`].
//!
//! # Semantics
//!
//! - **Put** encodes the record, writes it to a temp file in the key's
//!   bucket, syncs it, renames it over the key's file and syncs the bucket
//!   directory. A reader sees the old file or the new one, never a mix. With
//!   [`Durability::Cache`] both syncs are skipped: a cache file damaged by a
//!   power loss fails its checksum and is rebuilt by its owner.
//! - **Get** reads the file through one descriptor and verifies the record:
//!   lengths, CRC-32C, and that it holds the key asked for. Damage is
//!   [`ErrorKind::Corrupt`], never a missing value.
//! - **Concurrent writers** need no lock: the last rename wins. Keeping one
//!   writer per key, where a caller needs that, is the caller's job.
//! - **Absent versus unavailable.** A key is absent (`Ok(None)`) when the
//!   store's directories are in place and its file is not. Before
//!   [`FileStore::probe`], a missing root also reads as absent (a fresh
//!   install's first read), and the first write creates it. After a probe, a
//!   missing, unreadable or non-directory root is [`ErrorKind::Unavailable`]
//!   to every operation that finds it so, and is never re-created behind the
//!   caller's back.
//! - **When availability is measured.** Each operation checks the store at
//!   one point during the call (opening the key's file, or reading `kv` for
//!   a listing), and its result is the store's state at that point. A store
//!   removed after an operation's check may still give that operation its
//!   result as of the check (an empty listing included); the next operation
//!   finds it missing and, after a probe, reports it `Unavailable`. So no
//!   operation on a probed handle that starts after the store has gone reads
//!   it as empty.
//! - **Per handle.** The probe state, and the lock that keeps a probed handle
//!   from re-creating its root, belong to one [`FileStore`] handle. Another
//!   handle on the same path that has not been probed, in this process or
//!   another, may create a new, empty store there: there are no locks
//!   between handles or processes. A probed handle then finds that new store
//!   present. A caller that relies on the probe must keep using the handle
//!   it probed.
//! - **Orphans.** A process killed mid-put leaves a temp file. [`FileStore::probe`]
//!   and the first write to each bucket in a process remove temp files older
//!   than [`ORPHAN_AGE`]; [`FileStore::sweep_older_than`] does it on demand.
//!
//! On Unix, directories are created with mode 0700 and files with 0600.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

pub use terraphim_store_core as store_core;
use terraphim_store_core::key::{self, Decoded, DecodedKey, KeyError};
use terraphim_store_core::record::{self, FLAG_CACHE, MAX_PAYLOAD_LEN, RecordError};

/// The name of the format marker file in the root.
pub const FORMAT_FILE: &str = "FORMAT";
/// The content of the format marker file.
pub const FORMAT_CONTENT: &str = "terraphim-store 1\n";
/// The directory, under the root, that holds the buckets.
pub const KV_DIR: &str = "kv";
/// Temp files older than this are taken to be orphans of a killed writer.
pub const ORPHAN_AGE: Duration = Duration::from_secs(600);

/// How hard a put or delete works to survive a power loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// Sync the file and its directory before returning.
    Durable,
    /// No syncs: the value is rebuildable, and a damaged copy fails its
    /// checksum.
    Cache,
}

/// A stored value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value {
    /// The payload as written.
    pub payload: Vec<u8>,
    /// Whether it was written with [`Durability::Cache`].
    pub cache: bool,
}

/// The kind of a store error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The key is not valid.
    InvalidKey,
    /// The value cannot be stored (larger than the record format allows).
    InvalidValue,
    /// The store's directories are missing, unreadable or not directories.
    Unavailable,
    /// A stored record failed verification.
    Corrupt,
    /// The root holds a store of another format.
    Incompatible,
    /// Any other I/O failure (a full disk, a file size limit, ...).
    Io,
}

/// A store error. It names the key or path concerned.
#[derive(Debug)]
pub enum Error {
    /// The key is not valid.
    InvalidKey { key: String, source: KeyError },
    /// The value cannot be encoded.
    InvalidValue { key: String, source: RecordError },
    /// The store cannot be reached at `path`.
    Unavailable {
        path: PathBuf,
        reason: String,
        source: Option<io::Error>,
    },
    /// The file at `path`, read for `key`, failed verification.
    Corrupt {
        key: String,
        path: PathBuf,
        source: RecordError,
    },
    /// The format marker at `path` says `found`.
    Incompatible { path: PathBuf, found: String },
    /// `op` failed on `path`.
    Io {
        op: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

impl Error {
    /// The error's kind.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Error::InvalidKey { .. } => ErrorKind::InvalidKey,
            Error::InvalidValue { .. } => ErrorKind::InvalidValue,
            Error::Unavailable { .. } => ErrorKind::Unavailable,
            Error::Corrupt { .. } => ErrorKind::Corrupt,
            Error::Incompatible { .. } => ErrorKind::Incompatible,
            Error::Io { .. } => ErrorKind::Io,
        }
    }

    fn unavailable(path: &Path, reason: impl Into<String>, source: Option<io::Error>) -> Self {
        Error::Unavailable {
            path: path.to_path_buf(),
            reason: reason.into(),
            source,
        }
    }

    fn io(op: &'static str, path: &Path, source: io::Error) -> Self {
        Error::Io {
            op,
            path: path.to_path_buf(),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidKey { key, source } => write!(f, "invalid key {key:?}: {source}"),
            Error::InvalidValue { key, source } => {
                write!(f, "cannot store the value of {key:?}: {source}")
            }
            Error::Unavailable {
                path,
                reason,
                source,
            } => {
                write!(f, "storage unavailable at {}: {reason}", path.display())?;
                if let Some(e) = source {
                    write!(f, ": {e}")?;
                }
                Ok(())
            }
            Error::Corrupt { key, path, source } => write!(
                f,
                "corrupt record for {key:?} at {}: {source}",
                path.display()
            ),
            Error::Incompatible { path, found } => write!(
                f,
                "{} holds an unsupported store format {found:?} (expected {:?})",
                path.display(),
                FORMAT_CONTENT.trim_end()
            ),
            Error::Io { op, path, source } => {
                write!(f, "{op} failed on {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::InvalidKey { source, .. } => Some(source),
            Error::InvalidValue { source, .. } => Some(source),
            Error::Unavailable { source, .. } => source
                .as_ref()
                .map(|e| e as &(dyn std::error::Error + 'static)),
            Error::Corrupt { source, .. } => Some(source),
            Error::Incompatible { .. } => None,
            Error::Io { source, .. } => Some(source),
        }
    }
}

/// A store result.
pub type Result<T> = std::result::Result<T, Error>;

/// The operations every store backend provides.
pub trait Store: Send + Sync + fmt::Debug {
    /// The value at `key`, or `None` when there is none.
    fn get(&self, key: &str) -> Result<Option<Value>>;
    /// Stores `payload` at `key`, replacing any value.
    fn put(&self, key: &str, payload: &[u8], durability: Durability) -> Result<()>;
    /// Removes `key`; removing a missing key succeeds.
    fn delete(&self, key: &str, durability: Durability) -> Result<()>;
    /// Whether a value is stored at `key` (its record is not verified).
    fn exists(&self, key: &str) -> Result<bool>;
    /// Every key that starts with `prefix`, at any depth, sorted.
    fn list(&self, prefix: &str) -> Result<Vec<String>>;
    /// Checks that the store is usable, creating it if needed (on the first
    /// probe only). From then on, an operation that finds the store missing
    /// reports it as an error rather than an empty store.
    fn probe(&self) -> Result<()>;
}

fn invalid_key(key: &str, source: KeyError) -> Error {
    Error::InvalidKey {
        key: key.to_string(),
        source,
    }
}

#[cfg(unix)]
fn dir_builder(recursive: bool) -> fs::DirBuilder {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(recursive).mode(0o700);
    builder
}

#[cfg(not(unix))]
fn dir_builder(recursive: bool) -> fs::DirBuilder {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(recursive);
    builder
}

fn create_new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Makes a rename or unlink in `dir` durable. Windows cannot open a
/// directory for syncing; there the rename is atomic for readers and its
/// durability is the file system's.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// A test-only pause: the named point, then the barriers the paused thread
/// meets on arrival and waits on for release.
#[cfg(test)]
type TestPause = (
    &'static str,
    std::sync::Arc<std::sync::Barrier>,
    std::sync::Arc<std::sync::Barrier>,
);

/// A store in a directory on the local file system.
#[derive(Debug)]
pub struct FileStore {
    root: PathBuf,
    probed: AtomicBool,
    ready: AtomicBool,
    /// Held by every step that may create the root (and by `probe`, which
    /// sets `probed` before releasing it), so the "not probed, so create"
    /// decision is made on a fresh read under the same lock as the probe:
    /// once a probe has returned, nothing re-creates the root.
    root_lock: Mutex<()>,
    swept: Mutex<HashSet<String>>,
    counter: AtomicU64,
    /// Test-only pause point, named: `prepare_bucket` (after the root is
    /// ready, before the bucket is created) or `list` (after the store's
    /// availability is checked, before the buckets are read).
    #[cfg(test)]
    pause: Mutex<Option<TestPause>>,
}

impl FileStore {
    /// A store rooted at `root`. Nothing is read or created until the first
    /// operation.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            probed: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            root_lock: Mutex::new(()),
            swept: Mutex::new(HashSet::new()),
            counter: AtomicU64::new(0),
            #[cfg(test)]
            pause: Mutex::new(None),
        }
    }

    /// The root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether [`Store::probe`] has succeeded on this handle.
    pub fn is_probed(&self) -> bool {
        self.probed.load(Ordering::Acquire)
    }

    fn kv(&self) -> PathBuf {
        self.root.join(KV_DIR)
    }

    /// The file that holds `key`.
    pub fn path_of(&self, key: &str) -> Result<PathBuf> {
        let path = key::key_path(key).map_err(|e| invalid_key(key, e))?;
        Ok(self.kv().join(&path.bucket.name).join(&path.name.name))
    }

    /// After a key's file was not found: `Ok` when that means the key is
    /// absent, `Unavailable` when the store itself is missing or broken.
    fn absent_or_unavailable(&self) -> Result<()> {
        let probed = self.is_probed();
        match fs::metadata(&self.root) {
            Ok(m) if m.is_dir() => {
                if !probed {
                    return Ok(());
                }
                let kv = self.kv();
                match fs::metadata(&kv) {
                    Ok(m) if m.is_dir() => Ok(()),
                    Ok(_) => Err(Error::unavailable(&kv, "not a directory", None)),
                    Err(e) => Err(Error::unavailable(&kv, "cannot read", Some(e))),
                }
            }
            Ok(_) => Err(Error::unavailable(&self.root, "not a directory", None)),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !probed => Ok(()),
            Err(e) => Err(Error::unavailable(&self.root, "cannot read", Some(e))),
        }
    }

    /// Maps an error from opening, reading or removing a key's file.
    fn file_error(&self, op: &'static str, path: &Path, e: io::Error) -> Error {
        if e.kind() == io::ErrorKind::NotADirectory {
            return Error::unavailable(&self.root, "a path component is not a directory", Some(e));
        }
        if let Err(store) = self.absent_or_unavailable() {
            return store;
        }
        Error::io(op, path, e)
    }

    /// Creates the root, `kv` and the format marker if missing, and checks
    /// the marker. Before a probe only; afterwards a missing root is an
    /// error, never re-created.
    fn ensure_root(&self, creating: bool) -> Result<()> {
        match fs::metadata(&self.root) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(Error::unavailable(&self.root, "not a directory", None)),
            Err(e) if e.kind() == io::ErrorKind::NotFound && creating => {
                dir_builder(true)
                    .create(&self.root)
                    .map_err(|e| Error::unavailable(&self.root, "cannot create", Some(e)))?;
            }
            Err(e) => return Err(Error::unavailable(&self.root, "cannot read", Some(e))),
        }
        let kv = self.kv();
        match fs::metadata(&kv) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(Error::unavailable(&kv, "not a directory", None)),
            Err(e) if e.kind() == io::ErrorKind::NotFound && creating => {
                match dir_builder(false).create(&kv) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(Error::unavailable(&kv, "cannot create", Some(e))),
                }
                sync_dir(&self.root).map_err(|e| Error::io("sync", &self.root, e))?;
            }
            Err(e) => return Err(Error::unavailable(&kv, "cannot read", Some(e))),
        }
        self.ensure_format(creating)
    }

    fn ensure_format(&self, creating: bool) -> Result<()> {
        let path = self.root.join(FORMAT_FILE);
        match fs::read(&path) {
            Ok(bytes) => {
                if bytes == FORMAT_CONTENT.as_bytes() {
                    Ok(())
                } else {
                    Err(Error::Incompatible {
                        path,
                        found: String::from_utf8_lossy(&bytes).trim_end().to_string(),
                    })
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && creating => {
                // Write the marker by temp file and rename, so a concurrent
                // reader never sees it half-written.
                let tmp = self.root.join(self.temp_name());
                let written = (|| {
                    let mut f = create_new_file(&tmp)?;
                    f.write_all(FORMAT_CONTENT.as_bytes())?;
                    f.sync_all()?;
                    drop(f);
                    fs::rename(&tmp, &path)?;
                    sync_dir(&self.root)
                })();
                if let Err(e) = written {
                    let _ = fs::remove_file(&tmp);
                    return Err(Error::unavailable(
                        &self.root,
                        "cannot write the format marker",
                        Some(e),
                    ));
                }
                Ok(())
            }
            Err(e) => Err(Error::unavailable(
                &path,
                "cannot read the format marker",
                Some(e),
            )),
        }
    }

    fn temp_name(&self) -> String {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!(".{}.{nanos}.{n}.tmp", std::process::id())
    }

    /// Before a write: the root is usable (created if this handle has not
    /// been probed), and the bucket directory exists.
    fn prepare_bucket(&self, bucket: &str) -> Result<PathBuf> {
        if !self.ready.load(Ordering::Acquire) {
            let _guard = self.lock_root();
            if !self.ready.load(Ordering::Acquire) {
                // A fresh read under the lock: a probe that has returned has
                // set `probed`, and then the root is never created here.
                self.ensure_root(!self.is_probed())?;
                self.ready.store(true, Ordering::Release);
            }
        }
        #[cfg(test)]
        self.test_pause("prepare_bucket");
        let kv = self.kv();
        let dir = kv.join(bucket);
        // Creating the bucket is not recursive: it never creates the root.
        match dir_builder(false).create(&dir) {
            Ok(()) => sync_dir(&kv).map_err(|e| Error::io("sync", &kv, e))?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // The root or kv went away after it was prepared. Re-create
                // it only if no probe has returned, decided under the lock.
                let _guard = self.lock_root();
                if self.is_probed() {
                    return Err(Error::unavailable(&kv, "missing", Some(e)));
                }
                self.ensure_root(true)?;
                match dir_builder(false).create(&dir) {
                    Ok(()) => sync_dir(&kv).map_err(|e| Error::io("sync", &kv, e))?,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(Error::unavailable(&dir, "cannot create", Some(e))),
                }
            }
            Err(e) => return Err(Error::unavailable(&dir, "cannot create", Some(e))),
        }
        let first_visit = self
            .swept
            .lock()
            .map(|mut seen| seen.insert(bucket.to_string()))
            .unwrap_or(false);
        if first_visit {
            let _ = sweep_dir(&dir, ORPHAN_AGE);
        }
        Ok(dir)
    }

    fn lock_root(&self) -> std::sync::MutexGuard<'_, ()> {
        // The lock guards no data, so a poisoned lock is still a lock.
        self.root_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    fn test_pause(&self, point: &str) {
        let barriers = self.pause.lock().unwrap().clone();
        if let Some((at, arrived, release)) = barriers
            && at == point
        {
            arrived.wait();
            release.wait();
        }
    }

    /// Removes temp files older than `age` from every bucket, and returns
    /// how many it removed. With `Duration::ZERO` every temp file goes, so
    /// call it that way only when no writer can be running.
    pub fn sweep_older_than(&self, age: Duration) -> Result<usize> {
        let kv = self.kv();
        let entries = match fs::read_dir(&kv) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.absent_or_unavailable()?;
                return Ok(0);
            }
            Err(e) => return Err(Error::unavailable(&kv, "cannot list", Some(e))),
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                removed += sweep_dir(&entry.path(), age)
                    .map_err(|e| Error::io("sweep", &entry.path(), e))?;
            }
        }
        Ok(removed)
    }

    /// Reads a record file whole through one descriptor. A file larger than
    /// any record could be is reported as a length mismatch without being
    /// read.
    fn read_record_file(&self, path: &Path) -> std::result::Result<Vec<u8>, ReadError> {
        let mut file = File::open(path).map_err(ReadError::Io)?;
        let limit = record::encoded_len(key::MAX_KEY_LEN, MAX_PAYLOAD_LEN);
        let len = file.metadata().map_err(ReadError::Io)?.len();
        if len > limit {
            return Err(ReadError::Oversized(RecordError::LengthMismatch {
                expected: limit,
                actual: len,
            }));
        }
        let mut bytes = Vec::with_capacity(len as usize);
        file.read_to_end(&mut bytes).map_err(ReadError::Io)?;
        Ok(bytes)
    }

    /// The key stored in the record at `path`, for a hashed file name.
    fn key_in(&self, path: &Path) -> Result<String> {
        let corrupt = |source| Error::Corrupt {
            key: String::new(),
            path: path.to_path_buf(),
            source,
        };
        let bytes = match self.read_record_file(path) {
            Ok(bytes) => bytes,
            Err(ReadError::Io(e)) => return Err(self.file_error("read", path, e)),
            Err(ReadError::Oversized(source)) => return Err(corrupt(source)),
        };
        let record = record::decode(&bytes).map_err(corrupt)?;
        Ok(record.key.to_string())
    }

    fn list_bucket(
        &self,
        bucket_dir: &Path,
        bucket: &str,
        prefix: &str,
        out: &mut Vec<String>,
    ) -> Result<()> {
        let entries = match fs::read_dir(bucket_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // A missing bucket is an empty one only while the store is
                // there: the same classification every operation uses.
                self.absent_or_unavailable()?;
                return Ok(());
            }
            Err(e) => return Err(self.file_error("list", bucket_dir, e)),
        };
        for entry in entries {
            let entry =
                entry.map_err(|e| Error::unavailable(bucket_dir, "cannot list", Some(e)))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let key = match key::decode_key(bucket, &name) {
                DecodedKey::Key(k) => k,
                DecodedKey::NeedsHeader => {
                    let path = entry.path();
                    let k = self.key_in(&path)?;
                    // Only a file at the place its key maps to is that key's.
                    match self.path_of(&k) {
                        Ok(expected) if expected == path => k,
                        _ => continue,
                    }
                }
                DecodedKey::Foreign => continue,
            };
            if key.starts_with(prefix) {
                out.push(key);
            }
        }
        Ok(())
    }
}

/// A failed read of a record file.
enum ReadError {
    Io(io::Error),
    Oversized(RecordError),
}

/// Removes `.*.tmp` files older than `age` from `dir`.
fn sweep_dir(dir: &Path, age: Duration) -> io::Result<usize> {
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !(name.starts_with('.') && name.ends_with(".tmp")) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|modified| now.duration_since(modified).unwrap_or(Duration::ZERO) >= age)
            .unwrap_or(false);
        if old {
            match fs::remove_file(entry.path()) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(removed)
}

impl Store for FileStore {
    fn get(&self, key: &str) -> Result<Option<Value>> {
        let path = self.path_of(key)?;
        let bytes = match self.read_record_file(&path) {
            Ok(bytes) => bytes,
            Err(ReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                self.absent_or_unavailable()?;
                return Ok(None);
            }
            Err(ReadError::Io(e)) => return Err(self.file_error("read", &path, e)),
            Err(ReadError::Oversized(source)) => {
                return Err(Error::Corrupt {
                    key: key.to_string(),
                    path,
                    source,
                });
            }
        };
        let record = record::decode_for(&bytes, key).map_err(|source| Error::Corrupt {
            key: key.to_string(),
            path: path.clone(),
            source,
        })?;
        Ok(Some(Value {
            cache: record.is_cache(),
            payload: record.payload.to_vec(),
        }))
    }

    fn put(&self, key: &str, payload: &[u8], durability: Durability) -> Result<()> {
        let key_path = key::key_path(key).map_err(|e| invalid_key(key, e))?;
        let flags = match durability {
            Durability::Durable => 0,
            Durability::Cache => FLAG_CACHE,
        };
        let bytes = record::encode(key, flags, payload).map_err(|source| Error::InvalidValue {
            key: key.to_string(),
            source,
        })?;
        let dir = self.prepare_bucket(&key_path.bucket.name)?;
        let path = dir.join(&key_path.name.name);
        if key_path.hashed() {
            // A hashed name may collide: never replace another key's file.
            if let Ok(existing) = self.read_record_file(&path).map_err(|_| ())
                && let Ok(record) = record::decode(&existing)
                && record.key != key
            {
                return Err(Error::Corrupt {
                    key: key.to_string(),
                    path,
                    source: RecordError::KeyMismatch,
                });
            }
        }
        let tmp = dir.join(self.temp_name());
        let durable = durability == Durability::Durable;
        let written = (|| -> io::Result<()> {
            let mut file = create_new_file(&tmp)?;
            file.write_all(&bytes)?;
            if durable {
                file.sync_all()?;
            }
            drop(file);
            fs::rename(&tmp, &path)?;
            if durable {
                sync_dir(&dir)?;
            }
            Ok(())
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(self.file_error("write", &path, e));
        }
        Ok(())
    }

    fn delete(&self, key: &str, durability: Durability) -> Result<()> {
        let key_path = key::key_path(key).map_err(|e| invalid_key(key, e))?;
        let path = self
            .kv()
            .join(&key_path.bucket.name)
            .join(&key_path.name.name);
        if key_path.hashed() {
            // A hashed name may in principle hold another key's record:
            // never delete a value that is readable and is not this key's.
            if let Ok(existing) = self.read_record_file(&path).map_err(|_| ())
                && let Ok(record) = record::decode(&existing)
                && record.key != key
            {
                return Err(Error::Corrupt {
                    key: key.to_string(),
                    path,
                    source: RecordError::KeyMismatch,
                });
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                if durability == Durability::Durable
                    && let Some(dir) = path.parent()
                {
                    sync_dir(dir).map_err(|e| Error::io("sync", dir, e))?;
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.absent_or_unavailable(),
            Err(e) => Err(self.file_error("delete", &path, e)),
        }
    }

    fn exists(&self, key: &str) -> Result<bool> {
        let path = self.path_of(key)?;
        match fs::metadata(&path) {
            Ok(m) => Ok(m.is_file()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.absent_or_unavailable()?;
                Ok(false)
            }
            Err(e) => Err(self.file_error("stat", &path, e)),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let kv = self.kv();
        let mut keys = Vec::new();
        // Availability first, whatever the prefix: a missing store is empty
        // before a probe and unavailable after one, as for every operation.
        let entries = match fs::read_dir(&kv) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.absent_or_unavailable()?;
                return Ok(keys);
            }
            Err(e) => return Err(self.file_error("list", &kv, e)),
        };
        #[cfg(test)]
        self.test_pause("list");
        if prefix.starts_with('/') {
            // No key starts with `/`.
            return Ok(keys);
        }
        if let Some((first, _)) = prefix.split_once('/') {
            let bucket = key::encode_component(first).name;
            self.list_bucket(&kv.join(&bucket), &bucket, prefix, &mut keys)?;
        } else {
            for entry in entries {
                let entry = entry.map_err(|e| self.file_error("list", &kv, e))?;
                let Ok(bucket) = entry.file_name().into_string() else {
                    continue;
                };
                let wanted = bucket == key::ROOT_BUCKET
                    || match key::decode_component(&bucket) {
                        Decoded::Plain(b) => b.starts_with(prefix),
                        Decoded::Hashed => true,
                        Decoded::Foreign => false,
                    };
                if wanted {
                    self.list_bucket(&entry.path(), &bucket, prefix, &mut keys)?;
                }
            }
        }
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    fn probe(&self) -> Result<()> {
        // Held until `probed` is set, so no writer can be between deciding
        // to create the root and creating it when the probe returns.
        let _guard = self.lock_root();
        // Only a first probe may create the store: once one has succeeded,
        // a missing root is unavailable to every operation, a later probe
        // included.
        self.ensure_root(!self.is_probed())?;
        let kv = self.kv();
        let probe = kv.join(self.temp_name());
        let written = (|| -> io::Result<()> {
            let mut file = create_new_file(&probe)?;
            file.write_all(b"probe")?;
            drop(file);
            fs::remove_file(&probe)
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&probe);
            return Err(Error::unavailable(&kv, "cannot write", Some(e)));
        }
        self.sweep_older_than(ORPHAN_AGE)?;
        self.ready.store(true, Ordering::Release);
        self.probed.store(true, Ordering::Release);
        Ok(())
    }
}

/// A store in process memory, with the same key rules as [`FileStore`].
/// For tests and for profiles of `type = "memory"`.
#[derive(Debug, Default)]
pub struct MemoryStore {
    map: Mutex<BTreeMap<String, Value>>,
}

impl MemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn map(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Value>> {
        // A panic while holding the lock cannot leave the map half-changed:
        // every operation is one map call.
        self.map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Store for MemoryStore {
    fn get(&self, key: &str) -> Result<Option<Value>> {
        key::validate(key).map_err(|e| invalid_key(key, e))?;
        Ok(self.map().get(key).cloned())
    }

    fn put(&self, key: &str, payload: &[u8], durability: Durability) -> Result<()> {
        key::validate(key).map_err(|e| invalid_key(key, e))?;
        if payload.len() as u64 > MAX_PAYLOAD_LEN {
            return Err(Error::InvalidValue {
                key: key.to_string(),
                source: RecordError::PayloadTooLarge {
                    len: payload.len() as u64,
                },
            });
        }
        self.map().insert(
            key.to_string(),
            Value {
                payload: payload.to_vec(),
                cache: durability == Durability::Cache,
            },
        );
        Ok(())
    }

    fn delete(&self, key: &str, _durability: Durability) -> Result<()> {
        key::validate(key).map_err(|e| invalid_key(key, e))?;
        self.map().remove(key);
        Ok(())
    }

    fn exists(&self, key: &str) -> Result<bool> {
        key::validate(key).map_err(|e| invalid_key(key, e))?;
        Ok(self.map().contains_key(key))
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self
            .map()
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| k.clone())
            .collect())
    }

    fn probe(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    /// A write that had prepared the root before a probe, and reaches the
    /// bucket after the probe returned and the root was removed, fails
    /// closed and does not re-create the root. (Before the root lock, it
    /// re-created the root from a `probed` value read before the probe.)
    #[test]
    fn a_write_overlapping_a_probe_never_recreates_a_removed_root() {
        let dir = std::env::temp_dir().join(format!(
            "terraphim-store-unit-race-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = dir.join("store");
        let store = Arc::new(FileStore::new(&root));
        let arrived = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        *store.pause.lock().unwrap() =
            Some(("prepare_bucket", Arc::clone(&arrived), Arc::clone(&release)));

        let writer = {
            let store = Arc::clone(&store);
            std::thread::spawn(move || store.put("bucket/k", b"v", Durability::Durable))
        };
        // The writer has prepared the root (before any probe) and paused
        // before creating its bucket.
        arrived.wait();
        *store.pause.lock().unwrap() = None;
        store.probe().unwrap();
        fs::remove_dir_all(&root).unwrap();
        release.wait();

        let err = writer.join().unwrap().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unavailable, "{err}");
        assert!(!root.exists(), "the root was re-created after the probe");
        let _ = fs::remove_dir_all(&dir);
    }

    /// After a probe, a listing fails closed whatever its prefix, and also
    /// when the store disappears while the listing runs.
    #[test]
    fn a_probed_listing_never_reads_a_removed_store_as_empty() {
        let dir = std::env::temp_dir().join(format!(
            "terraphim-store-unit-list-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = dir.join("store");
        let store = Arc::new(FileStore::new(&root));
        store.probe().unwrap();
        store.put("a/k", b"v", Durability::Durable).unwrap();

        // Removed while a listing is between its availability check and
        // reading the buckets.
        let arrived = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        *store.pause.lock().unwrap() = Some(("list", Arc::clone(&arrived), Arc::clone(&release)));
        let lister = {
            let store = Arc::clone(&store);
            std::thread::spawn(move || store.list("a/"))
        };
        arrived.wait();
        *store.pause.lock().unwrap() = None;
        fs::remove_dir_all(&root).unwrap();
        release.wait();
        let err = lister.join().unwrap().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unavailable, "{err}");

        // Any prefix, a leading `/` included, once the store is gone.
        for prefix in ["", "a/", "a", "/a", "/"] {
            let err = store.list(prefix).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Unavailable, "{prefix:?}: {err}");
        }
        assert!(!root.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A second probe after the root was removed fails closed too, and does
    /// not re-create it.
    #[test]
    fn a_second_probe_never_recreates_a_removed_root() {
        let dir = std::env::temp_dir().join(format!(
            "terraphim-store-unit-reprobe-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = dir.join("store");
        let store = FileStore::new(&root);
        store.probe().unwrap();
        store.probe().unwrap(); // probing a present store again succeeds
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(store.probe().unwrap_err().kind(), ErrorKind::Unavailable);
        assert!(!root.exists(), "a second probe re-created the root");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A delete through a hashed name refuses to remove another key's
    /// readable record.
    #[test]
    fn a_hashed_delete_never_removes_another_keys_record() {
        let dir = std::env::temp_dir().join(format!(
            "terraphim-store-unit-delete-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = FileStore::new(dir.join("store"));
        let key = format!("docs/{}", "a".repeat(300));
        let other = format!("docs/{}", "z".repeat(300));
        store.put(&key, b"mine", Durability::Durable).unwrap();
        let path = store.path_of(&key).unwrap();
        fs::write(&path, record::encode(&other, 0, b"theirs").unwrap()).unwrap();
        let err = store.delete(&key, Durability::Durable).unwrap_err();
        assert!(
            matches!(
                err,
                Error::Corrupt {
                    source: RecordError::KeyMismatch,
                    ..
                }
            ),
            "{err}"
        );
        assert!(path.exists(), "another key's record must not be deleted");
        // A damaged file at the path is not a readable record: it is removed.
        fs::write(&path, b"damaged").unwrap();
        store.delete(&key, Durability::Durable).unwrap();
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
