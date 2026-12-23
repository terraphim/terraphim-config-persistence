//! A stale cached document is evicted from every profile, and a failed
//! eviction is an error, not a miss (Document content hash, terraphim-ai#3756
//! decision Q1). One test: the process-wide storage is built from a settings
//! file with a memory profile and a file profile.

use terraphim_persistence::{DeviceStorage, Persistable, StorageErrorKind};
use terraphim_types::Document;

#[tokio::test]
async fn a_stale_document_is_evicted_from_every_profile_or_the_failure_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data/store");
    std::fs::write(
        dir.path().join("settings.toml"),
        format!(
            "server_hostname = \"127.0.0.1:8000\"\n\
             api_endpoint = \"http://localhost:8000/api\"\n\
             initialized = \"true\"\n\
             default_data_path = \"{}\"\n\
             [profiles.memory]\n\
             type = \"memory\"\n\
             [profiles.file]\n\
             type = \"file\"\n\
             root = \"{}\"\n",
            dir.path().join("data").display(),
            root.display()
        ),
    )
    .unwrap();
    // SAFETY: set before any other thread reads the environment; this is the
    // only test in this binary.
    unsafe { std::env::set_var("TERRAPHIM_SETTINGS_PATH", dir.path()) };
    let storage = DeviceStorage::instance().await.unwrap();
    assert_eq!(
        storage.profile_names().collect::<Vec<_>>(),
        ["memory", "file"]
    );

    let doc = Document {
        id: "multi-profile-doc".to_string(),
        body: "original".to_string(),
        ..Default::default()
    };
    doc.save().await.unwrap();
    let key = doc.get_key();

    // Plant the same stale copy (body changed, hash not) in both profiles.
    let mut stale = Document::new("multi-profile-doc".to_string())
        .load()
        .await
        .unwrap();
    stale.body = "changed".to_string();
    let bytes = serde_json::to_vec(&stale).unwrap();
    for (_, store, _) in storage.profiles() {
        store.write(&key, bytes.clone()).await.unwrap();
    }
    let err = Document::new("multi-profile-doc".to_string())
        .load()
        .await
        .unwrap_err();
    assert!(err.is_not_found(), "{err}");
    for (name, store, _) in storage.profiles() {
        assert!(
            !store.exists(&key).await.unwrap(),
            "still in profile {name}"
        );
    }

    // A failed eviction: the file store is probed, then removed. The stale
    // copy left in memory is found, and evicting it from the file profile
    // fails, so the load reports the storage error, not a miss.
    storage.probe().await.unwrap();
    storage
        .profile("memory")
        .unwrap()
        .write(&key, bytes)
        .await
        .unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    let err = Document::new("multi-profile-doc".to_string())
        .load()
        .await
        .unwrap_err();
    assert!(
        !err.is_not_found(),
        "a failed eviction must not be a miss: {err}"
    );
    assert_eq!(
        err.storage_kind(),
        Some(StorageErrorKind::Unavailable),
        "{err}"
    );
}
