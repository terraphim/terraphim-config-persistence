//! The thesaurus cache, content-addressed by its knowledge-graph source hash
//! (ADR-3756 revision 2, terraphim-ai#3756 comment 134090).
//!
//! A thesaurus is stored at `thesaurus/<normalised role>/<source hash>.json`,
//! or `.../unhashed.json` when it has no source hash (no local knowledge
//! graph). Set the hash before loading
//! (`Thesaurus::new(role).with_source_hash(hash).load()`): a miss means the
//! cache for that source does not exist yet, and the caller rebuilds it.
//! Concurrent builders of one source write equivalent files, so the last
//! write winning is harmless. A save removes the role's entries for other
//! hashes; a reader that loses that race sees a miss and rebuilds.
//!
//! Before 3.0.0 the key was `thesaurus_<normalised role>.json`, whatever the
//! source, and staleness was checked after loading.

use crate::{DataClass, Persistable, Result};
use async_trait::async_trait;
use terraphim_types::Thesaurus;

/// The key segment used when a thesaurus has no source hash.
pub const UNHASHED: &str = "unhashed";

/// The key prefix under which every cached thesaurus lives.
pub const PREFIX: &str = "thesaurus/";

/// The key prefix of one role's cached thesauri:
/// `thesaurus/<normalised role>/`.
pub fn role_prefix(role_name: &str) -> String {
    format!(
        "{PREFIX}{}/",
        Thesaurus::new(role_name.to_string()).normalize_key(role_name)
    )
}

#[async_trait]
impl Persistable for Thesaurus {
    fn new(key: String) -> Self {
        Thesaurus::new(key)
    }

    fn data_class(&self) -> DataClass {
        DataClass::Cache
    }

    /// Save to a single profile
    async fn save_to_one(&self, profile_name: &str) -> Result<()> {
        self.save_to_profile(profile_name).await
    }

    /// Saves to all profiles, then removes the role's entries for other
    /// source hashes (best effort: a failure there is logged).
    async fn save(&self) -> Result<()> {
        self.save_to_all().await?;
        let key = self.get_key();
        let prefix = role_prefix(self.name());
        for (name, store, _) in self.storage().await?.profiles() {
            let stale = match store.list(&prefix).await {
                Ok(keys) => keys,
                Err(e) => {
                    log::warn!("Could not list '{prefix}' in profile '{name}': {e}");
                    continue;
                }
            };
            for old in stale.into_iter().filter(|k| *k != key) {
                if let Err(e) = store.delete(&old).await {
                    log::warn!("Could not remove superseded thesaurus '{old}' from '{name}': {e}");
                }
            }
        }
        Ok(())
    }

    /// Load key from the profiles in rank order.
    async fn load(&mut self) -> Result<Self> {
        let profile = self.storage().await?.fastest();
        let key = self.get_key();
        self.load_from_profile(&key, &profile).await
    }

    /// `thesaurus/<normalised role>/<source hash or "unhashed">.json`
    fn get_key(&self) -> String {
        let hash = self
            .source_hash
            .as_deref()
            .filter(|h| !h.is_empty())
            .unwrap_or(UNHASHED);
        let key = format!("{}{hash}.json", role_prefix(self.name()));
        log::debug!("Thesaurus key: name='{}' → key='{}'", self.name(), key);
        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use terraphim_types::{NormalizedTerm, NormalizedTermValue};

    async fn memory() -> Result<()> {
        crate::DeviceStorage::init_memory_only().await?;
        Ok(())
    }

    fn with_term(name: &str, term: &str) -> Thesaurus {
        let mut t = Thesaurus::new(name.to_string());
        t.insert(
            NormalizedTermValue::from(term.to_string()),
            NormalizedTerm::new(1, NormalizedTermValue::from("concept".to_string())),
        );
        t
    }

    #[test]
    fn keys_are_content_addressed() {
        let plain = Thesaurus::new("Test Engineer".to_string());
        assert_eq!(plain.get_key(), "thesaurus/test_engineer/unhashed.json");
        let hashed = plain.clone().with_source_hash("abc123".to_string());
        assert_eq!(hashed.get_key(), "thesaurus/test_engineer/abc123.json");
        assert_eq!(role_prefix("Test Engineer"), "thesaurus/test_engineer/");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_save_and_load() -> Result<()> {
        memory().await?;
        let test_obj = with_term("Test Thesaurus", "a");
        test_obj.save_to_one("memory").await?;
        let loaded = Thesaurus::new("Test Thesaurus".to_string()).load().await?;
        assert_eq!(test_obj, loaded);
        Ok(())
    }

    /// A thesaurus for another source hash is a miss, and a save removes
    /// the role's entries for older hashes.
    #[tokio::test]
    #[serial_test::serial]
    async fn another_source_hash_is_a_miss_and_a_save_prunes_old_hashes() -> Result<()> {
        memory().await?;
        let old = with_term("Pruned Role", "old").with_source_hash("h1".to_string());
        old.save().await?;
        let miss = Thesaurus::new("Pruned Role".to_string())
            .with_source_hash("h2".to_string())
            .load()
            .await
            .unwrap_err();
        assert!(miss.is_not_found(), "{miss}");

        let new = with_term("Pruned Role", "new").with_source_hash("h2".to_string());
        new.save().await?;
        let storage = crate::DeviceStorage::instance().await?;
        assert_eq!(
            storage.fastest().list(&role_prefix("Pruned Role")).await?,
            ["thesaurus/pruned_role/h2.json"]
        );
        let loaded = Thesaurus::new("Pruned Role".to_string())
            .with_source_hash("h2".to_string())
            .load()
            .await?;
        assert_eq!(loaded, new);
        Ok(())
    }

    /// A cache entry that no longer parses is evicted and reported as a
    /// miss, so the caller rebuilds it.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_unparseable_cache_entry_is_evicted() -> Result<()> {
        memory().await?;
        let t = Thesaurus::new("Evicted Role".to_string());
        let storage = crate::DeviceStorage::instance().await?;
        storage
            .fastest()
            .write(&t.get_key(), b"{not json".to_vec())
            .await?;
        let err = Thesaurus::new("Evicted Role".to_string())
            .load()
            .await
            .unwrap_err();
        assert!(err.is_not_found(), "{err}");
        assert!(!storage.fastest().exists(&t.get_key()).await?);
        Ok(())
    }
}
