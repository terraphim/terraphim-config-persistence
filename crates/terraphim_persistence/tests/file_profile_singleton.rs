//! The process-wide storage on a real `file` profile, built from a settings
//! file as a binary builds it (ADR-3756 revision 2). One test per binary,
//! because the singleton lives for the process.
//!
//! - Laziness: `DeviceStorage::instance` touches no disk.
//! - Data classes: a damaged cache entry (thesaurus, document) is evicted and
//!   reads as missing; a damaged durable value is an error and stays on disk.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use terraphim_persistence::{DataClass, DeviceStorage, Persistable, Result, StorageErrorKind};
use terraphim_store::{FileStore, Store};
use terraphim_types::{Document, NormalizedTerm, NormalizedTermValue, Thesaurus};

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Setting {
    name: String,
    value: u32,
}

#[async_trait]
impl Persistable for Setting {
    fn new(name: String) -> Self {
        Setting { name, value: 0 }
    }
    async fn save(&self) -> Result<()> {
        self.save_to_all().await
    }
    async fn save_to_one(&self, profile: &str) -> Result<()> {
        self.save_to_profile(profile).await
    }
    async fn load(&mut self) -> Result<Self> {
        let fastest = self.storage().await?.fastest();
        self.load_from_profile(&self.get_key(), &fastest).await
    }
    fn get_key(&self) -> String {
        format!("settings/{}.json", self.normalize_key(&self.name))
    }
}

#[tokio::test]
async fn the_singleton_on_a_file_profile() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let root = data.join("store");
    std::fs::write(
        dir.path().join("settings.toml"),
        format!(
            "server_hostname = \"127.0.0.1:8000\"\n\
             api_endpoint = \"http://localhost:8000/api\"\n\
             initialized = \"true\"\n\
             default_data_path = \"{}\"\n\
             [profiles.file]\n\
             type = \"file\"\n\
             root = \"{}\"\n",
            data.display(),
            root.display()
        ),
    )
    .unwrap();
    // SAFETY: set before any other thread reads the environment; this is
    // the only test in this binary.
    unsafe { std::env::set_var("TERRAPHIM_SETTINGS_PATH", dir.path()) };

    let storage = DeviceStorage::instance().await?;
    assert_eq!(storage.profile_names().collect::<Vec<_>>(), ["file"]);
    assert!(!root.exists(), "instance() must not touch the disk");

    // Durable values are written as durable records.
    let setting = Setting {
        name: "Theme".to_string(),
        value: 7,
    };
    setting.save().await?;
    let files = FileStore::new(&root);
    let stored = files.get("settings/theme.json").unwrap().unwrap();
    assert!(!stored.cache);
    assert_eq!(Setting::new("Theme".into()).load().await?, setting);

    // Caches are written as cache records.
    let mut thesaurus = Thesaurus::new("Engineer".to_string()).with_source_hash("abc".into());
    thesaurus.insert(
        NormalizedTermValue::from("ml"),
        NormalizedTerm::new(1, NormalizedTermValue::from("machine learning")),
    );
    thesaurus.save().await?;
    assert_eq!(thesaurus.data_class(), DataClass::Cache);
    assert!(
        files
            .get("thesaurus/engineer/abc.json")
            .unwrap()
            .unwrap()
            .cache
    );
    let doc = Document {
        id: "Doc 1".to_string(),
        body: "text".to_string(),
        ..Default::default()
    };
    doc.save().await?;
    assert!(files.get("document/doc_1.json").unwrap().unwrap().cache);

    // A damaged cache entry is evicted and reads as missing.
    std::fs::write(
        files.path_of("thesaurus/engineer/abc.json").unwrap(),
        b"torn",
    )
    .unwrap();
    let err = Thesaurus::new("Engineer".to_string())
        .with_source_hash("abc".into())
        .load()
        .await
        .unwrap_err();
    assert!(err.is_not_found(), "{err}");
    assert!(!files.exists("thesaurus/engineer/abc.json").unwrap());

    // A damaged durable value is an error, and is left on disk.
    let path = files.path_of("settings/theme.json").unwrap();
    std::fs::write(&path, b"torn").unwrap();
    let err = Setting::new("Theme".into()).load().await.unwrap_err();
    assert_eq!(err.storage_kind(), Some(StorageErrorKind::Corrupt), "{err}");
    assert!(path.exists(), "a durable value is never deleted");

    // A durable value that no longer parses is an error too, not a miss.
    std::fs::remove_file(&path).unwrap();
    storage
        .fastest()
        .write("settings/theme.json", b"{\"name\":1}".to_vec())
        .await?;
    let err = Setting::new("Theme".into()).load().await.unwrap_err();
    assert!(!err.is_not_found(), "{err}");
    assert!(storage.fastest().exists("settings/theme.json").await?);

    // After a probe, a store whose directory is removed fails closed.
    storage.probe().await?;
    std::fs::remove_dir_all(&root).unwrap();
    let err = Setting::new("Theme".into()).load().await.unwrap_err();
    assert_eq!(
        err.storage_kind(),
        Some(StorageErrorKind::Unavailable),
        "{err}"
    );
    Ok(())
}
