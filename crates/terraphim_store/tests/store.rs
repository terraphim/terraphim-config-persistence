//! Behaviour of `FileStore` (and `MemoryStore` where it applies) on a real
//! file system. No mocks: every test works in a fresh temp directory.

mod common;

use std::fs;
use std::time::{Duration, SystemTime};

use common::{TempDir, running_as_root};
use terraphim_store::store_core::record::{self, RecordError};
use terraphim_store::{Durability, Error, ErrorKind, FileStore, MemoryStore, Store, Value};

const KEYS: &[&str] = &[
    "embedded_config.json",
    "thesaurus_engineer.json",
    "usage/metrics/a.json",
    "usage/metrics/b.json",
    "usage/executions/agent/2026-12-14.json",
    "tinyclaw:inbound:Abc",
    "Mixed/Case",
    "mixed/case",
    "con",
    ".hidden",
];

/// The behaviour both backends share.
fn basic_contract(store: &dyn Store) {
    for key in KEYS {
        assert_eq!(store.get(key).unwrap(), None, "{key}");
        assert!(!store.exists(key).unwrap(), "{key}");
    }
    for (i, key) in KEYS.iter().enumerate() {
        store
            .put(key, format!("value-{i}").as_bytes(), Durability::Durable)
            .unwrap();
    }
    for (i, key) in KEYS.iter().enumerate() {
        let value = store.get(key).unwrap().unwrap();
        assert_eq!(value.payload, format!("value-{i}").as_bytes(), "{key}");
        assert!(!value.cache);
        assert!(store.exists(key).unwrap(), "{key}");
    }
    // Replace, and the cache flag round-trips.
    store
        .put("usage/metrics/a.json", b"new", Durability::Cache)
        .unwrap();
    assert_eq!(
        store.get("usage/metrics/a.json").unwrap(),
        Some(Value {
            payload: b"new".to_vec(),
            cache: true
        })
    );
    // Listing: directory prefix, bare prefix, nested, everything.
    assert_eq!(
        store.list("usage/metrics/").unwrap(),
        ["usage/metrics/a.json", "usage/metrics/b.json"]
    );
    assert_eq!(
        store.list("usage/").unwrap(),
        [
            "usage/executions/agent/2026-12-14.json",
            "usage/metrics/a.json",
            "usage/metrics/b.json"
        ]
    );
    assert_eq!(
        store.list("thesaurus_").unwrap(),
        ["thesaurus_engineer.json"]
    );
    assert_eq!(
        store.list("tinyclaw:inbound:").unwrap(),
        ["tinyclaw:inbound:Abc"]
    );
    assert_eq!(store.list("Mixed").unwrap(), ["Mixed/Case"]);
    let mut all: Vec<String> = KEYS.iter().map(|k| k.to_string()).collect();
    all.sort();
    assert_eq!(store.list("").unwrap(), all);
    assert!(store.list("nothing/").unwrap().is_empty());
    // Delete, twice.
    store.delete("con", Durability::Durable).unwrap();
    store.delete("con", Durability::Durable).unwrap();
    assert_eq!(store.get("con").unwrap(), None);
    // Invalid keys.
    for bad in ["", "/a", "a/"] {
        assert_eq!(
            store.get(bad).unwrap_err().kind(),
            ErrorKind::InvalidKey,
            "{bad:?}"
        );
        assert_eq!(
            store
                .put(bad, b"x", Durability::Durable)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidKey
        );
    }
}

#[test]
fn file_store_contract() {
    let dir = TempDir::new("contract");
    basic_contract(&FileStore::new(dir.path().join("store")));
}

#[test]
fn memory_store_contract() {
    basic_contract(&MemoryStore::new());
}

#[test]
fn values_survive_a_new_handle() {
    let dir = TempDir::new("reopen");
    let root = dir.path().join("store");
    FileStore::new(&root)
        .put("a/b", b"kept", Durability::Durable)
        .unwrap();
    let again = FileStore::new(&root);
    again.probe().unwrap();
    assert_eq!(again.get("a/b").unwrap().unwrap().payload, b"kept");
}

#[test]
fn layout_and_modes() {
    let dir = TempDir::new("layout");
    let root = dir.path().join("store");
    let store = FileStore::new(&root);
    assert!(!root.exists(), "new() must not touch the disk");
    store.put("x", b"1", Durability::Durable).unwrap();
    store.put("Usage/k", b"2", Durability::Durable).unwrap();
    assert_eq!(
        fs::read_to_string(root.join("FORMAT")).unwrap(),
        terraphim_store::FORMAT_CONTENT
    );
    assert!(root.join("kv/@/x").is_file());
    assert!(root.join("kv/%55sage/k").is_file());
    assert_eq!(store.path_of("Usage/k").unwrap(), root.join("kv/%55sage/k"));
    // The file is a record holding the key.
    let bytes = fs::read(root.join("kv/@/x")).unwrap();
    let rec = record::decode(&bytes).unwrap();
    assert_eq!((rec.key, rec.payload), ("x", &b"1"[..]));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join("kv")), 0o700);
        assert_eq!(mode(&root.join("kv/@")), 0o700);
        assert_eq!(mode(&root.join("kv/@/x")), 0o600);
        assert_eq!(mode(&root.join("FORMAT")), 0o600);
    }
    // No temp file is left behind.
    for bucket in fs::read_dir(root.join("kv")).unwrap() {
        for f in fs::read_dir(bucket.unwrap().path()).unwrap() {
            let name = f.unwrap().file_name().into_string().unwrap();
            assert!(!name.starts_with('.'), "leftover {name}");
        }
    }
}

#[test]
fn long_keys_use_hashed_names_and_list_their_full_key() {
    let dir = TempDir::new("long");
    let store = FileStore::new(dir.path().join("store"));
    let long_a = format!("docs/{}", "a".repeat(300));
    let long_b = format!("docs/{}", "a".repeat(299) + "b");
    let long_root = "R".repeat(260);
    for key in [&long_a, &long_b, &long_root] {
        store.put(key, key.as_bytes(), Durability::Durable).unwrap();
    }
    for key in [&long_a, &long_b, &long_root] {
        assert_eq!(store.get(key).unwrap().unwrap().payload, key.as_bytes());
        let name = store.path_of(key).unwrap();
        let name = name.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with('~') && name.len() < 255, "{name}");
    }
    assert_eq!(
        store.list("docs/").unwrap(),
        [long_a.clone(), long_b.clone()]
    );
    assert_eq!(store.list("RRR").unwrap(), [long_root]);
}

/// A hashed name that holds another key's record is never read as, or
/// overwritten by, this key.
#[test]
fn a_hashed_name_collision_is_refused_on_read_and_write() {
    let dir = TempDir::new("collide");
    let store = FileStore::new(dir.path().join("store"));
    let key = format!("docs/{}", "a".repeat(300));
    let other = format!("docs/{}", "z".repeat(300));
    store.put(&key, b"mine", Durability::Durable).unwrap();
    // Plant another key's record at this key's file, as a collision would.
    let path = store.path_of(&key).unwrap();
    fs::write(&path, record::encode(&other, 0, b"theirs").unwrap()).unwrap();
    let err = store.get(&key).unwrap_err();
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
    let err = store
        .put(&key, b"mine again", Durability::Durable)
        .unwrap_err();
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
    assert_eq!(
        record::decode(&fs::read(&path).unwrap()).unwrap().payload,
        b"theirs",
        "the other key's file must be left alone"
    );
}

#[test]
fn a_record_copied_to_another_key_is_a_key_mismatch() {
    let dir = TempDir::new("copied");
    let store = FileStore::new(dir.path().join("store"));
    store.put("a/one", b"1", Durability::Durable).unwrap();
    store.put("a/two", b"2", Durability::Durable).unwrap();
    fs::copy(
        store.path_of("a/one").unwrap(),
        store.path_of("a/two").unwrap(),
    )
    .unwrap();
    let err = store.get("a/two").unwrap_err();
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
}

/// Planted negative for the atomic put: a writer that writes in place
/// (half a record at the key's own path, as a non-atomic store would leave
/// it on a crash) is detected by the reader as a length mismatch.
#[test]
fn half_a_record_written_in_place_is_detected() {
    let dir = TempDir::new("torn");
    let store = FileStore::new(dir.path().join("store"));
    store.put("k", b"old value", Durability::Durable).unwrap();
    let path = store.path_of("k").unwrap();
    let full = record::encode("k", 0, &vec![7u8; 4096]).unwrap();
    fs::write(&path, &full[..full.len() / 2]).unwrap();
    let err = store.get("k").unwrap_err();
    assert!(
        matches!(
            err,
            Error::Corrupt {
                source: RecordError::LengthMismatch { .. },
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn truncated_extended_and_damaged_files_are_corrupt() {
    let dir = TempDir::new("damage");
    let store = FileStore::new(dir.path().join("store"));
    store
        .put("k", b"some payload", Durability::Durable)
        .unwrap();
    let path = store.path_of("k").unwrap();
    let good = fs::read(&path).unwrap();
    let mut cases: Vec<(Vec<u8>, &str)> = vec![
        (good[..good.len() - 1].to_vec(), "truncated"),
        ([good.as_slice(), &[0]].concat(), "extended"),
        (Vec::new(), "empty"),
    ];
    let mut flipped = good.clone();
    let mid = good.len() - 6;
    flipped[mid] ^= 0x01;
    cases.push((flipped, "payload flip"));
    for (bytes, what) in cases {
        fs::write(&path, &bytes).unwrap();
        let err = store.get("k").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Corrupt, "{what}: {err}");
    }
    // Damage is never reported as a missing value, and a good write heals it.
    store.put("k", b"healed", Durability::Durable).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().payload, b"healed");
}

#[test]
fn an_unprobed_store_with_no_root_is_empty_and_writable() {
    let dir = TempDir::new("fresh");
    let root = dir.path().join("does/not/exist/yet");
    let store = FileStore::new(&root);
    assert_eq!(store.get("k").unwrap(), None);
    assert!(!store.exists("k").unwrap());
    assert!(store.list("").unwrap().is_empty());
    store.delete("k", Durability::Durable).unwrap();
    assert!(!root.exists(), "reads must not create the store");
    store.put("k", b"v", Durability::Durable).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().payload, b"v");
}

/// After a probe, a store whose root disappears fails closed on every
/// operation and is not re-created. Without the probe the same layout reads
/// as empty: that difference is what the probe is for.
#[test]
fn a_probed_store_whose_root_is_removed_is_unavailable() {
    let dir = TempDir::new("removed");
    let root = dir.path().join("store");
    let store = FileStore::new(&root);
    store.probe().unwrap();
    store.put("a/k", b"v", Durability::Durable).unwrap();
    fs::remove_dir_all(&root).unwrap();
    assert_eq!(store.get("a/k").unwrap_err().kind(), ErrorKind::Unavailable);
    assert_eq!(
        store.exists("a/k").unwrap_err().kind(),
        ErrorKind::Unavailable
    );
    assert_eq!(store.list("").unwrap_err().kind(), ErrorKind::Unavailable);
    assert_eq!(store.list("a/").unwrap_err().kind(), ErrorKind::Unavailable);
    assert_eq!(
        store.delete("a/k", Durability::Durable).unwrap_err().kind(),
        ErrorKind::Unavailable
    );
    assert_eq!(
        store
            .put("a/k", b"v", Durability::Durable)
            .unwrap_err()
            .kind(),
        ErrorKind::Unavailable
    );
    assert!(!root.exists(), "a probed store must not re-create its root");

    // The planted negative: the same layout, unprobed, reads as empty.
    let unprobed = FileStore::new(&root);
    assert_eq!(unprobed.get("a/k").unwrap(), None);
}

#[test]
fn a_regular_file_at_the_root_is_unavailable_probed_or_not() {
    let dir = TempDir::new("rootfile");
    let root = dir.path().join("store");
    fs::write(&root, b"not a directory").unwrap();
    let store = FileStore::new(&root);
    assert_eq!(store.get("k").unwrap_err().kind(), ErrorKind::Unavailable);
    assert_eq!(store.list("").unwrap_err().kind(), ErrorKind::Unavailable);
    assert_eq!(
        store
            .put("k", b"v", Durability::Durable)
            .unwrap_err()
            .kind(),
        ErrorKind::Unavailable
    );
    assert_eq!(store.probe().unwrap_err().kind(), ErrorKind::Unavailable);
}

#[cfg(unix)]
#[test]
fn read_only_directories_fail_the_probe() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        println!("SKIPPED read_only_directories_fail_the_probe: running as root");
        return;
    }
    // An empty root the process cannot write.
    let dir = TempDir::new("ro-root");
    let root = dir.path().join("store");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).unwrap();
    let err = FileStore::new(&root).probe().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unavailable, "{err}");

    // An existing store whose kv directory the process cannot write.
    let dir = TempDir::new("ro-kv");
    let root = dir.path().join("store");
    FileStore::new(&root).probe().unwrap();
    fs::set_permissions(root.join("kv"), fs::Permissions::from_mode(0o500)).unwrap();
    let err = FileStore::new(&root).probe().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unavailable, "{err}");
}

#[test]
fn another_format_is_incompatible() {
    let dir = TempDir::new("format");
    let root = dir.path().join("store");
    FileStore::new(&root).probe().unwrap();
    fs::write(root.join("FORMAT"), "terraphim-store 2\n").unwrap();
    let err = FileStore::new(&root).probe().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Incompatible, "{err}");
    let err = FileStore::new(&root)
        .put("k", b"v", Durability::Durable)
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Incompatible, "{err}");
}

#[test]
fn temp_files_are_never_listed_and_old_ones_are_swept() {
    let dir = TempDir::new("sweep");
    let root = dir.path().join("store");
    let store = FileStore::new(&root);
    store.put("b/k", b"v", Durability::Durable).unwrap();
    let bucket = root.join("kv/b");
    let old = bucket.join(".999.1.0.tmp");
    let young = bucket.join(".999.2.0.tmp");
    fs::write(&old, b"orphan").unwrap();
    fs::write(&young, b"in flight").unwrap();
    let an_hour_ago = SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(an_hour_ago)
        .unwrap();
    assert_eq!(store.list("").unwrap(), ["b/k"]);
    FileStore::new(&root).probe().unwrap();
    assert!(!old.exists(), "an orphan older than ORPHAN_AGE is swept");
    assert!(young.exists(), "a young temp file may be a live write");
    assert_eq!(store.sweep_older_than(Duration::ZERO).unwrap(), 1);
    assert!(!young.exists());
}

#[test]
fn stray_files_are_not_keys() {
    let dir = TempDir::new("stray");
    let root = dir.path().join("store");
    let store = FileStore::new(&root);
    store.put("b/k", b"v", Durability::Durable).unwrap();
    fs::create_dir(root.join("kv/@")).unwrap();
    fs::write(root.join("kv/b/UPPER"), b"x").unwrap();
    fs::write(root.join("kv/b/%61"), b"x").unwrap();
    fs::write(root.join("kv/@/a%2Fb"), b"x").unwrap();
    assert_eq!(store.list("").unwrap(), ["b/k"]);
}

/// Every error names what it concerns, so a start-up failure points at the
/// path or key to fix, and keeps its cause.
#[test]
fn errors_name_their_key_or_path_and_keep_their_cause() {
    use std::error::Error as _;
    let dir = TempDir::new("messages");
    let root = dir.path().join("store");

    let err = FileStore::new(&root).get("/bad").unwrap_err();
    assert!(err.to_string().contains("\"/bad\""), "{err}");
    assert!(err.source().is_some());

    let store = FileStore::new(&root);
    store.put("k", b"v", Durability::Durable).unwrap();
    fs::write(store.path_of("k").unwrap(), b"junk").unwrap();
    let err = store.get("k").unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("\"k\"") && text.contains(&root.display().to_string()),
        "{text}"
    );
    assert!(err.source().is_some());

    fs::write(root.join("FORMAT"), "other 9\n").unwrap();
    let err = FileStore::new(&root).probe().unwrap_err();
    assert!(err.to_string().contains("other 9"), "{err}");
    assert!(err.source().is_none());

    let file_root = dir.path().join("plain-file");
    fs::write(&file_root, b"x").unwrap();
    let err = FileStore::new(&file_root).probe().unwrap_err();
    assert!(
        err.to_string().contains(&file_root.display().to_string()),
        "{err}"
    );

    let big = vec![0u8; (terraphim_store::store_core::record::MAX_PAYLOAD_LEN + 1) as usize];
    let err = MemoryStore::new()
        .put("k", &big, Durability::Cache)
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidValue);
    assert!(err.to_string().contains("\"k\""), "{err}");
    let err = FileStore::new(&root)
        .put("k", &big, Durability::Cache)
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidValue, "{err}");
}
