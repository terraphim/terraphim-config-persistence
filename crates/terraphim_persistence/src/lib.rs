//! Storage abstraction layer for Terraphim AI.
//!
//! From 3.0.0 storage is the plain-file store (ADR-3756 revision 2,
//! terraphim-ai#3756 comment 134090): one checksummed file per key,
//! replaced atomically, with no locks anywhere ([`terraphim_store`]). A
//! settings profile is `type = "file"` (with `root`), `type = "memory"`, or,
//! with the opt-in `s3` feature, `type = "s3"`.
//!
//! - **Lazy.** [`DeviceStorage::instance`] reads the settings and touches no
//!   disk; the first read or write does. A command that needs no storage
//!   never opens it.
//! - **Probing.** [`DeviceStorage::from_settings`] and [`DeviceStorage::probe`]
//!   create and check every file store. After a probe, an operation that
//!   finds a store's directory gone reports it `Unavailable`, never an empty
//!   store. Availability is measured once per operation, so a removal after
//!   that point is reported by the next operation. The probe state is per
//!   handle (one `DeviceStorage` and its clones): another, unprobed handle,
//!   in this process or another, may re-create the path as a new, empty store.
//!   Long-running processes (server, orchestrator, tinyclaw) probe at start-up.
//! - **Concurrency.** Writers need no lock: the last write of a key wins.
//!   Keeping one writer per key, where a caller needs it, is the caller's job.
//! - **Data classes.** A [`Persistable`] is [`DataClass::Durable`] unless it
//!   says otherwise. Durable values are synced to disk before a save returns,
//!   and a damaged or unreadable durable value is an error, never deleted.
//!   [`DataClass::Cache`] values (thesauri, documents) are written without
//!   syncs; a damaged one is evicted and reported as missing, so its owner
//!   rebuilds it.
//!
//! # Key Types
//!
//! - [`DeviceStorage`] -- the configured profiles
//! - [`ProfileStore`] -- one profile, for raw keys
//! - [`Persistable`] -- blanket trait implemented by every serialisable type
//! - [`conversation::ConversationPersistence`] -- conversations
//! - [`selection`] -- the role selection every process on a host shares

pub mod conversation;
pub mod document;
pub mod error;
pub mod memory;
pub mod profile_store;
pub mod selection;
pub mod settings;
pub mod thesaurus;

use async_once_cell::OnceCell as AsyncOnceCell;
use async_trait::async_trait;
pub use error::{StorageError, StorageErrorKind};
pub use profile_store::ProfileStore;
use serde::{Serialize, de::DeserializeOwned};
use terraphim_settings::DeviceSettings;
use terraphim_store::Durability;
use tracing::{Instrument, debug_span};

use std::sync::Arc;
use terraphim_types::Document;

/// Expand tilde (~) in paths to the user's home directory
fn expand_tilde(path: &str) -> String {
    if path.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{}{}", home, &path[1..]);
        }
    } else if path == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return home;
    }
    path.to_string()
}

pub use error::{Error, Result};

/// In a profile value, replaced by [`instance_name`]. The shipped settings
/// no longer use it (every process on a host shares one store), but a
/// profile may, to keep an instance's data apart.
pub const INSTANCE_PLACEHOLDER: &str = "{instance}";

/// This process's instance name: `TERRAPHIM_INSTANCE` when set and not
/// empty, else the executable's file stem (`terraphim_server`,
/// `terraphim-agent`, ...), else `default`. Only ASCII letters, digits, `-`,
/// `_` and `.` are kept, so the name is one safe path component.
pub fn instance_name() -> String {
    let raw = std::env::var("TERRAPHIM_INSTANCE")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        })
        .unwrap_or_default();
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let clean = clean.trim_start_matches('.').to_string();
    if clean.is_empty() {
        "default".to_string()
    } else {
        clean
    }
}

/// The host's shared role selection directory for `settings`:
/// `<default_data_path>/selection` (see [`selection`]).
pub fn selection_dir(settings: &DeviceSettings) -> std::path::PathBuf {
    selection::dir_in(std::path::Path::new(&expand_tilde(
        &settings.default_data_path,
    )))
}

static DEVICE_STORAGE: AsyncOnceCell<DeviceStorage> = AsyncOnceCell::new();

/// One configured profile.
#[derive(Debug, Clone)]
pub(crate) struct NamedProfile {
    pub(crate) name: String,
    pub(crate) rank: u128,
    pub(crate) store: ProfileStore,
}

/// The configured storage profiles, lowest rank first (`memory`, then
/// `file`, then `s3`; ties by name).
///
/// Obtain the process-wide instance with [`DeviceStorage::instance`]. Use
/// [`DeviceStorage::init_memory_only`] in tests to avoid touching the
/// filesystem. Cheap to clone.
#[derive(Debug, Clone)]
pub struct DeviceStorage {
    profiles: Vec<NamedProfile>,
}

impl DeviceStorage {
    pub(crate) fn from_profiles(mut profiles: Vec<NamedProfile>) -> Result<Self> {
        if profiles.is_empty() {
            return Err(Error::NoOperator);
        }
        profiles.sort_by(|a, b| a.rank.cmp(&b.rank).then_with(|| a.name.cmp(&b.name)));
        Ok(Self { profiles })
    }

    /// Return the process-wide storage, building it from the settings file
    /// on first call. Lazy: nothing is read from or written to the stores
    /// until the first operation.
    pub async fn instance() -> Result<&'static DeviceStorage> {
        let storage = DEVICE_STORAGE
            .get_or_try_init(async {
                let settings = load_settings()?;
                DeviceStorage::from_settings_lazy(settings)
            })
            .await?;
        Ok(storage)
    }

    /// Initialise the process-wide storage with one memory profile, for
    /// tests. If the storage was already initialised, it is returned as is.
    pub async fn init_memory_only() -> Result<&'static DeviceStorage> {
        let storage = DEVICE_STORAGE
            .get_or_try_init(async {
                let settings = memory::create_memory_only_device_settings()?;
                DeviceStorage::from_settings_lazy(settings)
            })
            .await?;
        Ok(storage)
    }

    /// Builds storage from `settings` directly, outside the process-wide
    /// singleton, for a process that holds its own settings (terraphim-ai#3720
    /// decision 5, tinyclaw). Every profile is built and probed: a profile
    /// that cannot be built, or a file store that cannot be created or
    /// written, is an error here, so the caller fails closed at start-up.
    /// An `s3` profile is not contacted by the probe: an unreachable bucket
    /// or bad credentials surface at its first operation.
    pub async fn from_settings(settings: DeviceSettings) -> Result<DeviceStorage> {
        let storage = Self::from_settings_lazy(settings)?;
        storage.probe().await?;
        Ok(storage)
    }

    /// Builds storage from `settings` without touching any store. A
    /// profile that cannot be built (an unknown or removed scheme, a file
    /// profile without `root`) is still an error.
    pub fn from_settings_lazy(settings: DeviceSettings) -> Result<DeviceStorage> {
        log::debug!(
            "Building storage from {} profiles: {:?}",
            settings.profiles.len(),
            settings.profiles.keys().collect::<Vec<_>>()
        );
        Self::from_profiles(settings::parse_profiles(&settings)?)
    }

    /// Probes every profile (see [`ProfileStore::probe`]): file stores are
    /// created if missing, and checked. From then on an operation on this
    /// handle (or a clone) that finds a file store's directory gone reports it
    /// `Unavailable`, never an empty store; see the crate docs for the
    /// per-operation and per-handle limits. Call it at start-up in a process
    /// that must fail closed.
    pub async fn probe(&self) -> Result<()> {
        for profile in &self.profiles {
            // A storage error names the path at fault and keeps its kind
            // (Unavailable, Incompatible) for callers that match on it.
            if let Err(e) = profile.store.probe().await {
                log::error!("storage profile `{}` failed its probe: {e}", profile.name);
                return Err(e);
            }
        }
        Ok(())
    }

    /// The process-wide storage as an `Arc`, initialising it if needed.
    pub async fn arc_instance() -> Result<Arc<DeviceStorage>> {
        Ok(Arc::new(Self::instance().await?.clone()))
    }

    /// The process-wide storage as an `Arc`, initialised memory-only if it
    /// was not initialised yet.
    pub async fn arc_memory_only() -> Result<Arc<DeviceStorage>> {
        Ok(Arc::new(Self::init_memory_only().await?.clone()))
    }
}

/// The settings `DeviceStorage::instance` uses: `TERRAPHIM_SETTINGS_PATH`,
/// else the platform config directory.
fn load_settings() -> Result<DeviceSettings> {
    let settings_path = std::env::var("TERRAPHIM_SETTINGS_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| terraphim_settings::DeviceSettings::default_config_path());
    log::debug!("Loading settings from: {:?}", settings_path);
    Ok(DeviceSettings::load_from_env_and_file(Some(settings_path))?)
}

/// How a [`Persistable`] value is stored and what happens when it is damaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataClass {
    /// Synced to disk before a save returns. A damaged or unparseable value
    /// is an error, and is never deleted.
    Durable,
    /// Rebuildable: written without syncs. A damaged or unparseable value is
    /// evicted and reported as not found, so its owner rebuilds it.
    Cache,
}

impl DataClass {
    fn durability(self) -> Durability {
        match self {
            DataClass::Durable => Durability::Durable,
            DataClass::Cache => Durability::Cache,
        }
    }
}

/// A trait for persisting objects
///
/// Values are stored as JSON under [`Persistable::get_key`] in every
/// configured profile, and loaded from the lowest-ranked profile that holds
/// them.
#[async_trait]
pub trait Persistable: Serialize + DeserializeOwned {
    /// Create a new instance
    fn new(key: String) -> Self;

    /// Save to all profiles
    async fn save(&self) -> Result<()>;

    /// Save to a single profile
    async fn save_to_one(&self, profile_name: &str) -> Result<()>;

    /// Load a key from the fastest operator
    async fn load(&mut self) -> Result<Self>
    where
        Self: Sized;

    /// The process-wide storage, initialising it on first use.
    async fn storage(&self) -> Result<&'static DeviceStorage> {
        DeviceStorage::instance().await
    }

    /// Whether this value is durable state or a rebuildable cache. Durable
    /// unless an implementation says otherwise.
    fn data_class(&self) -> DataClass {
        DataClass::Durable
    }

    /// Save to all profiles
    async fn save_to_all(&self) -> Result<()> {
        let storage = self.storage().await?;
        let key = self.get_key();
        let bytes = serde_json::to_vec(&self)?;
        let durability = self.data_class().durability();
        for (name, store, _rank) in storage.profiles() {
            log::debug!("Saving '{}' to profile '{}'", key, name);
            store.put(&key, bytes.clone(), durability).await?;
        }
        Ok(())
    }

    /// Save to a single profile
    async fn save_to_profile(&self, profile_name: &str) -> Result<()> {
        let storage = self.storage().await?;
        let key = self.get_key();
        let bytes = serde_json::to_vec(&self)?;
        let store = storage.profile(profile_name).ok_or_else(|| {
            Error::Profile(format!(
                "Unknown profile name: {profile_name}. Available profiles: {}",
                storage.profile_names().collect::<Vec<&str>>().join(", ")
            ))
        })?;
        store.put(&key, bytes, self.data_class().durability()).await
    }

    /// Load `key` from the profiles in rank order.
    ///
    /// A profile that does not hold the key is skipped. What happens to a
    /// damaged or unparseable value depends on [`Persistable::data_class`]:
    /// a cache entry is evicted from that profile and the next profile is
    /// tried; a durable value is an error, and is left in place. Any other
    /// storage error (an unavailable store) is an error.
    ///
    /// The `profile` argument is not used: the load always tries the
    /// profiles in rank order.
    async fn load_from_profile(&self, key: &str, _profile: &ProfileStore) -> Result<Self>
    where
        Self: Sized,
    {
        let span = debug_span!("load_from_profile", key = %key);
        async {
            let storage = self.storage().await?;
            let class = self.data_class();
            for (name, store, _rank) in storage.profiles() {
                let bytes = match store.read(key).await {
                    Ok(bytes) => bytes,
                    Err(e) if e.is_not_found() => continue,
                    Err(e)
                        if class == DataClass::Cache
                            && e.storage_kind() == Some(StorageErrorKind::Corrupt) =>
                    {
                        log::warn!("Evicting damaged cache entry '{key}' from profile '{name}': {e}");
                        if let Err(e) = store.delete(key).await {
                            log::warn!("Could not evict '{key}' from profile '{name}': {e}");
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                // `Self` need not be `Send`, so the parsed value must not be
                // held across the eviction's await: return it, or keep only
                // the (Send) parse error.
                let parse_error = match serde_json::from_slice::<Self>(&bytes) {
                    Ok(obj) => {
                        log::debug!("Loaded '{}' from profile '{}'", key, name);
                        return Ok(obj);
                    }
                    Err(e) => e,
                };
                if class == DataClass::Durable {
                    return Err(Error::Json(parse_error));
                }
                log::info!(
                    "Evicting cache entry '{key}' from profile '{name}' that no longer parses: {parse_error}"
                );
                if let Err(e) = store.delete(key).await {
                    log::warn!("Could not evict '{key}' from profile '{name}': {e}");
                }
            }
            log::debug!("'{}' not found in any storage profile", key);
            Err(Error::NotFound(key.to_string()))
        }
        .instrument(span)
        .await
    }

    fn get_key(&self) -> String;

    /// Lower-case ASCII letters and digits, with every other run of
    /// characters replaced by one `_`, and no `_` at either end. A key with
    /// no letter or digit becomes `fallback_<FNV-1a-64 hex>` of the input
    /// (stable across Rust releases; it was `DefaultHasher` before 3.0.0).
    fn normalize_key(&self, key: &str) -> String {
        let mut normalized = String::with_capacity(key.len());
        let mut pending_separator = false;
        for c in key.chars() {
            if c.is_ascii_alphanumeric() {
                if pending_separator && !normalized.is_empty() {
                    normalized.push('_');
                }
                pending_separator = false;
                normalized.push(c.to_ascii_lowercase());
            } else {
                pending_separator = true;
            }
        }
        if normalized.is_empty() {
            log::warn!(
                "Key normalization resulted in empty string for input: '{}'",
                key
            );
            return format!(
                "fallback_{:016x}",
                terraphim_store::store_core::fnv::fnv1a64(key.as_bytes())
            );
        }
        if normalized.len() > 200 {
            log::warn!(
                "Normalized key is very long ({} chars) for input: '{}'",
                normalized.len(),
                key
            );
        }
        log::debug!("Key normalization: '{}' → '{}'", key, normalized);
        normalized
    }
}

/// Load multiple documents by their IDs
///
/// Loads the documents concurrently with `tokio::task::JoinSet`. Returns the
/// documents that loaded; a document that fails to load is logged and left
/// out.
pub async fn load_documents_by_ids(document_ids: &[String]) -> Result<Vec<Document>> {
    log::debug!(
        "Loading {} documents by IDs: {:?}",
        document_ids.len(),
        document_ids
    );

    let mut set = tokio::task::JoinSet::new();

    for doc_id in document_ids {
        let id = doc_id.clone();
        set.spawn(async move {
            let mut doc = Document::new(id.clone());
            match doc.load().await {
                Ok(loaded_doc) => {
                    log::trace!("Successfully loaded document: {}", id);
                    Some(loaded_doc)
                }
                Err(e) => {
                    log::warn!("Failed to load document '{}': {}", id, e);
                    None
                }
            }
        });
    }

    let mut documents = Vec::with_capacity(document_ids.len());
    while let Some(res) = set.join_next().await {
        match res {
            Ok(Some(doc)) => documents.push(doc),
            Ok(None) => {} // Document failed to load, already logged
            Err(e) => log::error!("Join error in load_documents_by_ids: {}", e),
        }
    }

    log::debug!(
        "Successfully loaded {} out of {} documents",
        documents.len(),
        document_ids.len()
    );
    Ok(documents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Dummy;

    #[async_trait]
    impl Persistable for Dummy {
        fn new(_: String) -> Self {
            Dummy
        }
        async fn save(&self) -> Result<()> {
            Ok(())
        }
        async fn save_to_one(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn load(&mut self) -> Result<Self> {
            Ok(Dummy)
        }
        fn get_key(&self) -> String {
            String::new()
        }
    }

    /// The loop gives what the 1.x regular expressions gave
    /// (`[^a-zA-Z0-9]+` to `_`, lower case, trim `_`, collapse `_+`).
    #[test]
    fn normalize_key_matches_the_previous_rules() {
        for (input, expected) in [
            ("Simple", "simple"),
            ("Test Name", "test_name"),
            ("Test-Name_123", "test_name_123"),
            ("TeSt NaMe", "test_name"),
            ("AI/ML Engineer", "ai_ml_engineer"),
            ("Data & Analytics", "data_analytics"),
            ("Role (v2.0)", "role_v2_0"),
            ("__lead__trail__", "lead_trail"),
            ("caf\u{e9} cr\u{e8}me", "caf_cr_me"),
            ("a___b", "a_b"),
        ] {
            assert_eq!(Dummy.normalize_key(input), expected, "{input:?}");
        }
        let fallback = Dummy.normalize_key("!!!");
        assert_eq!(
            fallback,
            format!(
                "fallback_{:016x}",
                terraphim_store::store_core::fnv::fnv1a64(b"!!!")
            )
        );
        assert_eq!(Dummy.normalize_key("!!!"), fallback, "stable");
    }
}
