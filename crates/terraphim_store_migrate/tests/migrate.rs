//! The migrator on real stores:
//! - `tests/fixtures/persistence-1.23.1.sqlite` was written by the published
//!   terraphim_persistence 1.23.1 through `Persistable::save` (see
//!   `fixture-gen/` and `tests/fixtures/README.md`);
//! - a redb store is built here with the layout the redb profile used (one
//!   table of path to bytes).
//!
//! The migrated store is then read back through the 3.0 `DeviceStorage`, as
//! a 3.0 binary would read it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use terraphim_persistence::{DeviceStorage, Persistable};
use terraphim_settings::DeviceSettings;
use terraphim_types::{Conversation, ConversationSummary, Document, RoleName, Thesaurus};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/persistence-1.23.1.sqlite"
);
/// The 1.23.1 process exited without a checkpoint, as a real one may: its
/// rows are in the write-ahead log beside the database file.
const FIXTURE_WAL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/persistence-1.23.1.sqlite-wal"
);
const BIN: &str = env!("CARGO_BIN_EXE_terraphim-store-migrate");

fn run(args: &[&std::ffi::OsStr]) -> (i32, String) {
    let out = Command::new(BIN).args(args).output().unwrap();
    (
        out.status.code().unwrap(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn migrate_sqlite(sqlite: &Path, store: &Path, extra: &[&str]) -> (i32, String) {
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "--sqlite".as_ref(),
        sqlite.as_os_str(),
        "--store".as_ref(),
        store.as_os_str(),
    ];
    args.extend(extra.iter().map(std::ffi::OsStr::new));
    run(&args)
}

fn file_settings(root: &Path) -> DeviceSettings {
    DeviceSettings {
        server_hostname: "127.0.0.1:8000".to_string(),
        api_endpoint: "http://localhost:8000/api".to_string(),
        initialized: true,
        default_data_path: root.parent().unwrap().to_string_lossy().into_owned(),
        profiles: HashMap::from([(
            "file".to_string(),
            HashMap::from([
                ("type".to_string(), "file".to_string()),
                ("root".to_string(), root.to_string_lossy().into_owned()),
            ]),
        )]),
        role_config: None,
        default_role: None,
    }
}

fn copy_fixture(dir: &Path) -> PathBuf {
    let sqlite = dir.join("terraphim.db");
    std::fs::copy(FIXTURE, &sqlite).unwrap();
    std::fs::copy(FIXTURE_WAL, dir.join("terraphim.db-wal")).unwrap();
    sqlite
}

/// The store's files and their bytes, to prove the migration changes none.
fn store_bytes(sqlite: &Path) -> Vec<(String, Vec<u8>)> {
    ["", "-wal", "-shm"]
        .iter()
        .filter_map(|suffix| {
            let p = PathBuf::from(format!("{}{suffix}", sqlite.display()));
            std::fs::read(&p).ok().map(|b| (suffix.to_string(), b))
        })
        .collect()
}

#[tokio::test]
async fn a_1_23_1_sqlite_store_migrates_and_reads_back_through_3_0() {
    let dir = tempfile::tempdir().unwrap();
    let sqlite = copy_fixture(dir.path());
    let before = store_bytes(&sqlite);
    let target = dir.path().join("data/store");

    let (code, out) = migrate_sqlite(&sqlite, &target, &[]);
    assert_eq!(code, 0, "{out}");
    // The Document and the Thesaurus, under their 3.0 keys; `test`, the
    // 1 MiB speed probe every 1.x start-up wrote, is skipped.
    assert!(
        out.contains("migrated 2 entries from 2 source rows (2 cache entries"),
        "{out}"
    );
    assert!(out.contains("skipped 1"), "{out}");
    assert_eq!(
        store_bytes(&sqlite),
        before,
        "the SQLite store is never changed"
    );
    let leftovers: Vec<_> = std::fs::read_dir(target.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(".terraphim-store-migrate"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "scratch copy left behind: {leftovers:?}"
    );

    let storage = DeviceStorage::from_settings(file_settings(&target))
        .await
        .unwrap();
    let store = storage.profile("file").unwrap();

    let doc_key = Document::new("fixture-document".to_string()).get_key();
    let doc: Document = serde_json::from_slice(&store.read(&doc_key).await.unwrap()).unwrap();
    assert_eq!(doc.id, "fixture-document");
    assert_eq!(doc.title, "Fixture written by terraphim_persistence 1.23.1");
    assert_eq!(doc.body, "Body of the fixture document.");

    let keys = store.list("").await.unwrap();
    let th_key = keys
        .iter()
        .find(|k| k.starts_with("thesaurus/fixture_thesaurus/"))
        .unwrap_or_else(|| panic!("no thesaurus in {keys:?}"))
        .clone();
    let th: Thesaurus = serde_json::from_slice(&store.read(&th_key).await.unwrap()).unwrap();
    assert_eq!(th.name(), "Fixture Thesaurus");
    assert_eq!(th.len(), 1);
    // The key the 3.0 Thesaurus computes for itself is the migrated one.
    assert_eq!(th.get_key(), th_key);

    let mut expected = vec![doc_key, th_key];
    expected.sort();
    assert_eq!(keys, expected);
}

#[test]
fn an_existing_target_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let sqlite = copy_fixture(dir.path());
    let target = dir.path().join("store");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("mine"), b"keep me").unwrap();
    let (code, out) = migrate_sqlite(&sqlite, &target, &[]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("already exists"), "{out}");
    assert_eq!(std::fs::read(target.join("mine")).unwrap(), b"keep me");
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
}

/// Eight migrations race for one target: exactly one reserves it and
/// writes; every other one is refused with "already exists" and none of
/// them adds to the winner's store.
#[test]
fn concurrent_migrations_to_one_target_let_exactly_one_write() {
    let dir = tempfile::tempdir().unwrap();
    let sqlite = copy_fixture(dir.path());
    let target = dir.path().join("raced");
    let children: Vec<_> = (0..8)
        .map(|_| {
            Command::new(BIN)
                .arg("--sqlite")
                .arg(&sqlite)
                .arg("--store")
                .arg(&target)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let outs: Vec<_> = children
        .into_iter()
        .map(|c| c.wait_with_output().unwrap())
        .collect();
    let winners = outs.iter().filter(|o| o.status.code() == Some(0)).count();
    assert_eq!(winners, 1, "exactly one migration writes");
    for o in outs.iter().filter(|o| o.status.code() != Some(0)) {
        assert_eq!(o.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&o.stderr).contains("already exists"));
    }
    use terraphim_store::Store;
    let keys = terraphim_store::FileStore::new(&target).list("").unwrap();
    assert_eq!(
        keys.len(),
        2,
        "the winner's entries, nothing mixed in: {keys:?}"
    );
}

#[test]
fn a_missing_source_or_table_is_an_error_and_leaves_no_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("t");
    let (code, out) = migrate_sqlite(&dir.path().join("none.db"), &target, &[]);
    assert_eq!(code, 2, "{out}");
    let sqlite = copy_fixture(dir.path());
    let (code, out) = migrate_sqlite(&sqlite, &target, &["--table", "no_such_table"]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("no_such_table"), "{out}");
    assert!(!target.exists());
    let (code, out) = run(&["--store".as_ref(), target.as_os_str()]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("--sqlite FILE or --redb FILE"), "{out}");
}

/// A redb store with every kind of entry: durable keys (one with a leading
/// `/`, as opendal paths may have), a thesaurus and a zstd-compressed
/// document under their 1.x keys, conversations, the old conversation index
/// and the speed probe.
#[tokio::test]
async fn a_redb_store_migrates_every_kind_of_entry() {
    let dir = tempfile::tempdir().unwrap();
    let redb_path = dir.path().join("terraphim.redb");
    let conversation = Conversation::new("Talk".to_string(), RoleName::new("Engineer"));
    let conv_id = conversation.id.as_str().to_string();
    let config = br#"{"id":"Embedded","roles":{}}"#.to_vec();
    let metrics = br#"{"agent":"a","calls":3}"#.to_vec();
    let thesaurus = serde_json::to_vec(
        &Thesaurus::new("Engineer".to_string()).with_source_hash("h1".to_string()),
    )
    .unwrap();
    let big_doc = serde_json::to_vec(&Document {
        id: "big".to_string(),
        body: "x".repeat(2 << 20),
        ..Default::default()
    })
    .unwrap();
    // Exactly what 1.x's `compression::maybe_compress` wrote: the ASCII
    // `ZSTD` envelope, then a zstd frame at its level, 3.
    let compressed = [
        b"ZSTD".as_slice(),
        &zstd::encode_all(big_doc.as_slice(), 3).unwrap(),
    ]
    .concat();
    {
        let db = redb::Database::create(&redb_path).unwrap();
        let def: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("terraphim");
        let txn = db.begin_write().unwrap();
        {
            let mut t = txn.open_table(def).unwrap();
            t.insert("embedded_config.json", config.as_slice()).unwrap();
            t.insert("/usage/metrics/a.json", metrics.as_slice())
                .unwrap();
            t.insert("thesaurus_engineer.json", thesaurus.as_slice())
                .unwrap();
            t.insert("document_big.json", compressed.as_slice())
                .unwrap();
            let body = serde_json::to_vec(&conversation).unwrap();
            t.insert(
                format!("conversations/{conv_id}.json").as_str(),
                body.as_slice(),
            )
            .unwrap();
            t.insert(
                "conversations/broken.json",
                b"{\"not\":\"a conversation\"}".as_slice(),
            )
            .unwrap();
            t.insert("conversations/index.json", b"{}".as_slice())
                .unwrap();
            t.insert("test", vec![0u8; 64].as_slice()).unwrap();
        }
        txn.commit().unwrap();
    }
    let before = std::fs::read(&redb_path).unwrap();
    let target = dir.path().join("store");
    let (code, out) = run(&[
        "--redb".as_ref(),
        redb_path.as_os_str(),
        "--store".as_ref(),
        target.as_os_str(),
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("skipped 2"), "{out}");
    assert!(out.contains("1 conversation summaries"), "{out}");
    assert!(
        out.contains("warning: conversations/broken.json"),
        "an unparseable conversation is reported: {out}"
    );
    assert_eq!(
        std::fs::read(&redb_path).unwrap(),
        before,
        "the redb store is never changed"
    );

    let storage = DeviceStorage::from_settings(file_settings(&target))
        .await
        .unwrap();
    let store = storage.fastest();
    let mut expected = vec![
        format!("conversation-summaries/{conv_id}.json"),
        "conversations/broken.json".to_string(),
        format!("conversations/{conv_id}.json"),
        "document/big.json".to_string(),
        "embedded_config.json".to_string(),
        "thesaurus/engineer/h1.json".to_string(),
        "usage/metrics/a.json".to_string(),
    ];
    expected.sort();
    assert_eq!(store.list("").await.unwrap(), expected);
    assert_eq!(store.read("embedded_config.json").await.unwrap(), config);
    assert_eq!(store.read("usage/metrics/a.json").await.unwrap(), metrics);
    assert_eq!(
        store.read("document/big.json").await.unwrap(),
        big_doc,
        "decompressed"
    );
    let th = Thesaurus::new("Engineer".to_string()).with_source_hash("h1".to_string());
    assert_eq!(th.get_key(), "thesaurus/engineer/h1.json");
    let summary: ConversationSummary = serde_json::from_slice(
        &store
            .read(&format!("conversation-summaries/{conv_id}.json"))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(summary.title, "Talk");
    use terraphim_persistence::conversation::{
        ConversationPersistence, FileConversationPersistence,
    };
    let conversations =
        FileConversationPersistence::with_storage(std::sync::Arc::new(storage.clone()));
    let listed = conversations.list_summaries().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        conversations.load(&conversation.id).await.unwrap().title,
        "Talk"
    );
}

/// A store in the redb 2 file format, as terraphim_persistence 1.0.0 to
/// 1.21.x wrote through opendal 0.54 (written here with redb 2.6.4, the
/// version those releases resolve to). redb 4 refuses the format, so the
/// migrator reads an upgraded scratch copy; the source is never changed and
/// no scratch copy is left.
#[tokio::test]
async fn a_redb_2_store_is_read_through_an_upgraded_copy() {
    let dir = tempfile::tempdir().unwrap();
    let redb_path = dir.path().join("old.redb");
    let config = br#"{"id":"Embedded"}"#.to_vec();
    {
        let db = redb2::Database::create(&redb_path).unwrap();
        let def: redb2::TableDefinition<&str, &[u8]> = redb2::TableDefinition::new("terraphim");
        let txn = db.begin_write().unwrap();
        {
            let mut t = txn.open_table(def).unwrap();
            t.insert("embedded_config.json", config.as_slice()).unwrap();
            t.insert("test", vec![0u8; 16].as_slice()).unwrap();
        }
        txn.commit().unwrap();
    }
    assert!(
        matches!(
            redb::ReadOnlyDatabase::open(&redb_path),
            Err(redb::DatabaseError::UpgradeRequired(_))
        ),
        "redb 4 must refuse the redb 2 format, or this test proves nothing"
    );
    let before = std::fs::read(&redb_path).unwrap();
    let target = dir.path().join("store");
    let (code, out) = run(&[
        "--redb".as_ref(),
        redb_path.as_os_str(),
        "--store".as_ref(),
        target.as_os_str(),
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("migrated 1 entries"), "{out}");
    assert_eq!(
        std::fs::read(&redb_path).unwrap(),
        before,
        "the source is never changed"
    );
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(".terraphim-store-migrate"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "scratch copy left behind: {leftovers:?}"
    );
    let storage = DeviceStorage::from_settings(file_settings(&target))
        .await
        .unwrap();
    assert_eq!(
        storage
            .fastest()
            .read("embedded_config.json")
            .await
            .unwrap(),
        config
    );
}

fn redb_store(path: &Path, rows: &[(&str, &[u8])]) {
    let db = redb::Database::create(path).unwrap();
    let def: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("terraphim");
    let txn = db.begin_write().unwrap();
    {
        let mut t = txn.open_table(def).unwrap();
        for (k, v) in rows {
            t.insert(*k, *v).unwrap();
        }
    }
    txn.commit().unwrap();
}

fn migrate_redb(redb_path: &Path, target: &Path) -> (i32, String) {
    run(&[
        "--redb".as_ref(),
        redb_path.as_os_str(),
        "--store".as_ref(),
        target.as_os_str(),
    ])
}

/// Two source rows that map to one key with different contents stop the
/// migration, and no store is left behind: neither value is dropped.
#[test]
fn colliding_sources_with_different_contents_are_refused() {
    for rows in [
        [
            ("/usage/a.json", &b"one"[..]),
            ("usage/a.json", &b"two"[..]),
        ],
        [
            ("document_x.json", &b"{\"id\":\"1\"}"[..]),
            ("document/x.json", &b"{\"id\":\"2\"}"[..]),
        ],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let redb_path = dir.path().join("s.redb");
        redb_store(&redb_path, &rows);
        let target = dir.path().join("store");
        let (code, out) = migrate_redb(&redb_path, &target);
        assert_eq!(code, 1, "{out}");
        assert!(
            out.contains("both map to") && out.contains("refusing to drop either"),
            "{out}"
        );
        assert!(!target.exists(), "a refused migration leaves no store");
    }
}

/// Two source rows that map to one key with the same contents lose
/// nothing: both are accounted for, and the key is written once.
#[test]
fn colliding_sources_with_equal_contents_are_one_key() {
    let dir = tempfile::tempdir().unwrap();
    let redb_path = dir.path().join("s.redb");
    redb_store(
        &redb_path,
        &[("/usage/a.json", b"same"), ("usage/a.json", b"same")],
    );
    let target = dir.path().join("store");
    let (code, out) = migrate_redb(&redb_path, &target);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("migrated 1 entries from 2 source rows"),
        "{out}"
    );
    use terraphim_store::Store;
    let store = terraphim_store::FileStore::new(&target);
    assert_eq!(store.list("").unwrap(), ["usage/a.json"]);
    assert_eq!(store.get("usage/a.json").unwrap().unwrap().payload, b"same");
}
