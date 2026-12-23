//! [`ProfileStore`]: one storage profile behind an API that names no backend
//! type.
//!
//! Consumers that read and write raw keys (usage records, orchestrator
//! cursors, tinyclaw's durable bus) use this handle. From 3.0.0 a profile is
//! a [`terraphim_store::FileStore`] (`type = "file"`), a
//! [`terraphim_store::MemoryStore`] (`type = "memory"`), or, with the opt-in
//! `s3` feature, an S3 bucket (ADR-3756 revision 2, terraphim-ai#3756 comment
//! 134090).

use std::sync::Arc;

use terraphim_store::{Durability, FileStore, MemoryStore, Store};

use crate::{DeviceStorage, Error, Result};

#[derive(Debug, Clone)]
pub(crate) enum Backend {
    Memory(Arc<MemoryStore>),
    File(Arc<FileStore>),
    #[cfg(feature = "s3")]
    S3(opendal::Operator),
}

/// A handle on one configured storage profile, or on a key prefix within it
/// ([`ProfileStore::within`]).
///
/// Cheap to clone. Keys are UTF-8 strings that neither start nor end with
/// `/`; `/` separates levels, as in `usage/metrics/agent.json`.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    backend: Backend,
    prefix: Arc<str>,
}

/// Runs a synchronous store call on the blocking pool.
async fn blocking<T, F>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> terraphim_store::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?
        .map_err(Error::from)
}

impl ProfileStore {
    pub(crate) fn new(backend: Backend) -> Self {
        Self {
            backend,
            prefix: Arc::from(""),
        }
    }

    /// A view of this profile in which every key is prefixed with `prefix`
    /// and a `/`. Use it to keep one writer's keys apart, for example
    /// `within("instance/<name>")` for per-instance single-writer state.
    pub fn within(&self, prefix: &str) -> ProfileStore {
        let prefix = prefix.trim_matches('/');
        let joined = if prefix.is_empty() {
            self.prefix.to_string()
        } else {
            format!("{}{prefix}/", self.prefix)
        };
        ProfileStore {
            backend: self.backend.clone(),
            prefix: Arc::from(joined),
        }
    }

    fn full(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    /// Read the whole value stored at `key`.
    ///
    /// A missing key is an error for which [`crate::Error::is_not_found`]
    /// returns `true`. A damaged record is an error of kind
    /// [`crate::StorageErrorKind::Corrupt`], and an unreachable store one of
    /// kind [`crate::StorageErrorKind::Unavailable`]; neither is "not found".
    pub async fn read(&self, key: &str) -> Result<Vec<u8>> {
        let full = self.full(key);
        let value = match &self.backend {
            Backend::Memory(store) => store.get(&full)?.map(|v| v.payload),
            Backend::File(store) => {
                let store = Arc::clone(store);
                let k = full.clone();
                blocking(move || store.get(&k)).await?.map(|v| v.payload)
            }
            #[cfg(feature = "s3")]
            Backend::S3(op) => Some(op.read(&full).await.map_err(Error::from_opendal)?.to_vec()),
        };
        value.ok_or(Error::NotFound(full))
    }

    /// Store `bytes` at `key`, replacing any value, durably: on a file
    /// profile the record and its directory are synced before this returns.
    pub async fn write(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        self.put(key, bytes, Durability::Durable).await
    }

    /// Store a rebuildable value: like [`ProfileStore::write`] without the
    /// syncs. After a power loss the record may be damaged, which a read
    /// reports as corrupt.
    pub async fn write_cache(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        self.put(key, bytes, Durability::Cache).await
    }

    pub(crate) async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        durability: Durability,
    ) -> Result<()> {
        let full = self.full(key);
        match &self.backend {
            Backend::Memory(store) => store.put(&full, &bytes, durability)?,
            Backend::File(store) => {
                let store = Arc::clone(store);
                blocking(move || store.put(&full, &bytes, durability)).await?
            }
            #[cfg(feature = "s3")]
            Backend::S3(op) => {
                let _ = durability;
                op.write(&full, bytes).await.map_err(Error::from_opendal)?;
            }
        }
        Ok(())
    }

    /// Remove `key`. Removing a key that does not exist succeeds.
    pub async fn delete(&self, key: &str) -> Result<()> {
        let full = self.full(key);
        match &self.backend {
            Backend::Memory(store) => store.delete(&full, Durability::Durable)?,
            Backend::File(store) => {
                let store = Arc::clone(store);
                blocking(move || store.delete(&full, Durability::Durable)).await?
            }
            #[cfg(feature = "s3")]
            Backend::S3(op) => op.delete(&full).await.map_err(Error::from_opendal)?,
        }
        Ok(())
    }

    /// Whether a value is stored at `key`. The record is not verified: a
    /// damaged value still exists, and reading it is the error.
    pub async fn exists(&self, key: &str) -> Result<bool> {
        let full = self.full(key);
        match &self.backend {
            Backend::Memory(store) => Ok(store.exists(&full)?),
            Backend::File(store) => {
                let store = Arc::clone(store);
                blocking(move || store.exists(&full)).await
            }
            #[cfg(feature = "s3")]
            Backend::S3(op) => op.exists(&full).await.map_err(Error::from_opendal),
        }
    }

    /// Every key that starts with `prefix`, at any depth, sorted. In a
    /// [`ProfileStore::within`] view, keys are returned without the view's
    /// prefix.
    ///
    /// From 3.0.0 the listing is recursive and holds keys only; before, it
    /// listed one level and included directory entries ending in `/`.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let full = self.full(prefix);
        let keys = match &self.backend {
            Backend::Memory(store) => store.list(&full)?,
            Backend::File(store) => {
                let store = Arc::clone(store);
                blocking(move || store.list(&full)).await?
            }
            #[cfg(feature = "s3")]
            Backend::S3(op) => {
                let dir = match full.rfind('/') {
                    Some(i) => full[..=i].to_string(),
                    None => String::new(),
                };
                let mut keys: Vec<String> = op
                    .list_with(&dir)
                    .recursive(true)
                    .await
                    .map_err(Error::from_opendal)?
                    .into_iter()
                    .map(|entry| entry.path().to_string())
                    .filter(|path| !path.ends_with('/') && path.starts_with(&full))
                    .collect();
                keys.sort();
                keys
            }
        };
        Ok(keys
            .into_iter()
            .filter_map(|k| k.strip_prefix(&*self.prefix).map(str::to_string))
            .collect())
    }

    /// Checks that the profile is usable, creating a file store's directory
    /// if needed. Afterwards an operation on this handle that finds the
    /// directory gone is an error of kind
    /// [`crate::StorageErrorKind::Unavailable`], never an empty store
    /// (measured once per operation; per handle, see `terraphim_store`). Memory and s3 profiles always pass:
    /// the probe does not contact an s3 bucket, so its errors surface at the
    /// first operation.
    pub async fn probe(&self) -> Result<()> {
        match &self.backend {
            Backend::Memory(_) => Ok(()),
            Backend::File(store) => {
                let store = Arc::clone(store);
                blocking(move || store.probe()).await
            }
            #[cfg(feature = "s3")]
            Backend::S3(_) => Ok(()),
        }
    }

    /// The profile's scheme: `memory`, `file` or `s3`.
    pub fn scheme(&self) -> &'static str {
        match &self.backend {
            Backend::Memory(_) => "memory",
            Backend::File(_) => "file",
            #[cfg(feature = "s3")]
            Backend::S3(_) => "s3",
        }
    }

    /// Whether values written here survive the process: `file` and `s3`.
    pub fn is_durable(&self) -> bool {
        !matches!(self.backend, Backend::Memory(_))
    }
}

impl DeviceStorage {
    /// The configured profile named `name`, if there is one.
    pub fn profile(&self, name: &str) -> Option<ProfileStore> {
        self.profiles
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.store.clone())
    }

    /// Every configured profile with its rank, lowest first; ties go to the
    /// profile name that sorts first.
    ///
    /// The third field was the measured latency in nanoseconds before 3.0.0.
    /// It is now a static rank: `memory` 0, `file` 1, `s3` 2. The speed test
    /// that measured latency wrote 1 MiB on every start-up and is gone.
    pub fn profiles(&self) -> impl Iterator<Item = (&str, ProfileStore, u128)> + '_ {
        self.profiles
            .iter()
            .map(|p| (p.name.as_str(), p.store.clone(), p.rank))
    }

    /// The configured profile names, in [`DeviceStorage::profiles`] order.
    pub fn profile_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.profiles.iter().map(|p| p.name.as_str())
    }

    /// The lowest-ranked profile (ties go to the profile name that sorts
    /// first).
    pub fn fastest(&self) -> ProfileStore {
        // `DeviceStorage` is only built with at least one profile.
        self.profiles[0].store.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NamedProfile;

    fn memory() -> ProfileStore {
        ProfileStore::new(Backend::Memory(Arc::new(MemoryStore::new())))
    }

    fn storage_with(profiles: &[(&str, u128)]) -> DeviceStorage {
        DeviceStorage::from_profiles(
            profiles
                .iter()
                .map(|(name, rank)| NamedProfile {
                    name: name.to_string(),
                    rank: *rank,
                    store: memory(),
                })
                .collect(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn round_trips_bytes_through_a_named_profile() {
        let storage = storage_with(&[("memory", 0)]);
        let store = storage.profile("memory").expect("profile exists");

        assert!(!store.exists("a/key.json").await.unwrap());
        store
            .write("a/key.json", b"{\"n\":1}".to_vec())
            .await
            .unwrap();
        assert!(store.exists("a/key.json").await.unwrap());
        assert_eq!(store.read("a/key.json").await.unwrap(), b"{\"n\":1}");

        store.delete("a/key.json").await.unwrap();
        assert!(!store.exists("a/key.json").await.unwrap());
        // Deleting again is not an error.
        store.delete("a/key.json").await.unwrap();
    }

    #[tokio::test]
    async fn reading_a_missing_key_is_a_not_found_error() {
        let storage = storage_with(&[("memory", 0)]);
        let err = storage.fastest().read("absent").await.unwrap_err();
        assert!(err.is_not_found(), "expected not-found, got {err:?}");
    }

    #[tokio::test]
    async fn list_returns_every_key_under_a_prefix() {
        let storage = storage_with(&[("memory", 0)]);
        let store = storage.fastest();
        store.write("usage/metrics/a.json", vec![1]).await.unwrap();
        store.write("usage/metrics/b.json", vec![2]).await.unwrap();
        store.write("usage/other/c.json", vec![3]).await.unwrap();
        store
            .write("usage/metrics/deep/d.json", vec![4])
            .await
            .unwrap();

        assert_eq!(
            store.list("usage/metrics/").await.unwrap(),
            [
                "usage/metrics/a.json",
                "usage/metrics/b.json",
                "usage/metrics/deep/d.json"
            ]
        );
    }

    #[tokio::test]
    async fn within_prefixes_keys_and_lists_relative_keys() {
        let storage = storage_with(&[("memory", 0)]);
        let base = storage.fastest();
        let mine = base.within("instance/orchestrator");
        let theirs = base.within("/instance/other/");
        mine.write("cursor", b"1".to_vec()).await.unwrap();
        theirs.write("cursor", b"2".to_vec()).await.unwrap();
        assert_eq!(
            base.read("instance/orchestrator/cursor").await.unwrap(),
            b"1"
        );
        assert_eq!(base.read("instance/other/cursor").await.unwrap(), b"2");
        assert_eq!(mine.list("").await.unwrap(), ["cursor"]);
        assert_eq!(
            mine.within("deeper").list("").await.unwrap(),
            Vec::<String>::new()
        );
        let err = mine.read("absent").await.unwrap_err();
        assert!(err.is_not_found());
    }

    #[tokio::test]
    async fn profile_lookup_is_by_name_and_fastest_is_the_lowest_rank() {
        let storage = storage_with(&[("slow", 2), ("fast", 0)]);
        assert!(storage.profile("missing").is_none());
        storage
            .profile("slow")
            .unwrap()
            .write("k", vec![9])
            .await
            .unwrap();
        // Separate memory stores: the write to "slow" is not visible through
        // "fast", which has the lower rank and so is the fastest.
        assert!(!storage.fastest().exists("k").await.unwrap());
        storage.fastest().write("k", vec![7]).await.unwrap();
        assert_eq!(
            storage.profile("fast").unwrap().read("k").await.unwrap(),
            [7]
        );
        assert_eq!(
            storage.profile("slow").unwrap().read("k").await.unwrap(),
            [9]
        );
    }

    #[tokio::test]
    async fn profiles_are_listed_by_rank_then_name() {
        let storage = storage_with(&[("slow", 2), ("b", 1), ("a", 1), ("mem", 0)]);
        let names: Vec<&str> = storage.profile_names().collect();
        assert_eq!(names, ["mem", "a", "b", "slow"]);
        let ranks: Vec<u128> = storage.profiles().map(|(_, _, r)| r).collect();
        assert_eq!(ranks, [0, 1, 1, 2]);
        for (name, store, _) in storage.profiles() {
            store.write("who", name.as_bytes().to_vec()).await.unwrap();
        }
        for name in ["mem", "a", "b", "slow"] {
            let seen = storage.profile(name).unwrap().read("who").await.unwrap();
            assert_eq!(seen, name.as_bytes());
        }
    }

    #[test]
    fn no_profiles_is_an_error() {
        assert!(matches!(
            DeviceStorage::from_profiles(Vec::new()),
            Err(crate::Error::NoOperator)
        ));
    }

    #[tokio::test]
    async fn a_file_profile_reports_corruption_and_unavailability() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let file = Arc::new(FileStore::new(&root));
        let store = ProfileStore::new(Backend::File(Arc::clone(&file)));
        store.probe().await.unwrap();
        store.write("a/k", b"v".to_vec()).await.unwrap();
        std::fs::write(file.path_of("a/k").unwrap(), b"torn").unwrap();
        let err = store.read("a/k").await.unwrap_err();
        assert_eq!(err.storage_kind(), Some(crate::StorageErrorKind::Corrupt));
        assert!(!err.is_not_found());
        std::fs::remove_dir_all(&root).unwrap();
        let err = store.read("a/k").await.unwrap_err();
        assert_eq!(
            err.storage_kind(),
            Some(crate::StorageErrorKind::Unavailable)
        );
        assert!(!err.is_not_found());
        assert_eq!(store.scheme(), "file");
        assert!(store.is_durable());
    }
}
