// `resolve_relative_path` is a copy from the opendal cli config
// https://raw.githubusercontent.com/apache/incubator-opendal/main/bin/oli/src/config/mod.rs

// Licensed to the Apache Software Foundation (ASF) under one
// or more contributor license agreements.  See the NOTICE file
// distributed with this work for additional information
// regarding copyright ownership.  The ASF licenses this file
// to you under the Apache License, Version 2.0 (the
// "License"); you may not use this file except in compliance
// with the License.  You may obtain a copy of the License at
//
//   http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing,
// software distributed under the License is distributed on an
// "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
// KIND, either express or implied.  See the License for the
// specific language governing permissions and limitations
// under the License.

//! Building storage profiles from the settings file.
//!
//! From 3.0.0 (ADR-3756 revision 2, terraphim-ai#3756 comment 134090) a
//! profile is one of:
//!
//! - `type = "file"` (alias `fs`), with `root`: the plain-file store;
//! - `type = "memory"`: process memory, for tests;
//! - `type = "s3"`: an S3 bucket, only with the opt-in `s3` feature.
//!
//! Building a profile touches no disk: the file store is created and checked
//! on first use, or by [`crate::DeviceStorage::probe`]. A profile that cannot
//! be built is a start-up error naming it, never a silent in-memory store.

use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use terraphim_settings::DeviceSettings;
use terraphim_store::{FileStore, MemoryStore};

use crate::profile_store::{Backend, ProfileStore};
use crate::{Error, NamedProfile, Result};

/// The rank of a memory profile: read first.
pub const RANK_MEMORY: u128 = 0;
/// The rank of a file profile.
pub const RANK_FILE: u128 = 1;
/// The rank of an s3 profile: read last.
pub const RANK_S3: u128 = 2;

/// Expand tilde (~) in paths to the user's home directory
fn expand_tilde(path: &str) -> String {
    if path.starts_with("~/") {
        if let Ok(home) = env::var("HOME") {
            return format!("{}{}", home, &path[1..]);
        }
    } else if path == "~"
        && let Ok(home) = env::var("HOME")
    {
        return home;
    }
    path.to_string()
}

/// Expand `~` and [`crate::INSTANCE_PLACEHOLDER`] in all string values of a
/// profile.
fn expand_profile_paths(profile: &HashMap<String, String>) -> HashMap<String, String> {
    let instance = crate::instance_name();
    profile
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                expand_tilde(&v.replace(crate::INSTANCE_PLACEHOLDER, &instance)),
            )
        })
        .collect()
}

/// resolve_relative_path turns a relative path to a absolute path.
///
/// The reason why we don't use `fs::canonicalize` here is `fs::canonicalize`
/// will return an error if the path does not exist, which is unwanted.
pub fn resolve_relative_path(path: &Path) -> Cow<'_, Path> {
    // NOTE: `path.is_absolute()` cannot handle cases like "/tmp/../a"
    if path
        .components()
        .all(|e| e != Component::ParentDir && e != Component::CurDir)
    {
        // it is an absolute path
        return path.into();
    }

    let root = Component::RootDir.as_os_str();
    let mut result = env::current_dir().unwrap_or_else(|_| PathBuf::from(root));
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                if result.parent().is_none() {
                    continue;
                }
                result.pop();
            }
            Component::CurDir => (),
            Component::RootDir | Component::Normal(_) | Component::Prefix(_) => {
                result.push(comp.as_os_str());
            }
        }
    }
    result.into()
}

/// Builds the profile `profile_name` of `settings`, with its rank. Touches
/// no disk.
pub(crate) fn parse_profile(
    settings: &DeviceSettings,
    profile_name: &str,
) -> Result<(ProfileStore, u128)> {
    let profile = settings
        .profiles
        .get(profile_name)
        .ok_or_else(|| Error::Profile(format!("unknown profile: {}", profile_name)))?;
    let in_profile = |msg: String| Error::Profile(format!("profile `{profile_name}`: {msg}"));
    let scheme = profile
        .get("type")
        .ok_or_else(|| in_profile("type is required".to_string()))?
        .to_ascii_lowercase();
    log::debug!("Profile '{}' using scheme: {:?}", profile_name, scheme);
    match scheme.as_str() {
        "file" | "fs" => {
            let expanded = expand_profile_paths(profile);
            let root = expanded
                .get("root")
                .filter(|r| !r.is_empty())
                .ok_or_else(|| in_profile("a file profile needs `root`, the store's directory".to_string()))?;
            let root = resolve_relative_path(Path::new(root)).into_owned();
            Ok((
                ProfileStore::new(Backend::File(Arc::new(FileStore::new(root)))),
                RANK_FILE,
            ))
        }
        "memory" => Ok((
            ProfileStore::new(Backend::Memory(Arc::new(MemoryStore::new()))),
            RANK_MEMORY,
        )),
        #[cfg(feature = "s3")]
        "s3" => {
            let op = opendal::Operator::from_iter::<opendal::services::S3>(profile.clone())
                .map_err(|e| in_profile(e.to_string()))?;
            Ok((ProfileStore::new(Backend::S3(op)), RANK_S3))
        }
        // Removed backends: a start-up error that says what to do, never a
        // silent in-memory store (ADR-3756).
        "redb" | "sqlite" => Err(in_profile(format!(
            "the {scheme} backend was removed in 3.0.0; move its data once with terraphim-store-migrate and use a `file` profile"
        ))),
        "dashmap" => Err(in_profile(
            "the dashmap backend was removed in 3.0.0; use `type = \"memory\"` for a process-local store, or `file` to persist".to_string(),
        )),
        _ => Err(in_profile(format!(
            "storage type `{scheme}` is not compiled into this binary"
        ))),
    }
}

/// Builds every profile of `settings`, lowest rank first, then by name.
/// One profile that cannot be built fails them all.
pub(crate) fn parse_profiles(settings: &DeviceSettings) -> Result<Vec<NamedProfile>> {
    let mut names: Vec<&String> = settings.profiles.keys().collect();
    names.sort();
    let mut profiles = Vec::with_capacity(names.len());
    for name in names {
        let (store, rank) = parse_profile(settings, name)?;
        profiles.push(NamedProfile {
            name: name.clone(),
            rank,
            store,
        });
    }
    if profiles.is_empty() {
        return Err(Error::NoOperator);
    }
    Ok(profiles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Persistable;
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct TestStruct {
        name: String,
        age: u8,
    }

    #[async_trait]
    impl Persistable for TestStruct {
        fn new(name: String) -> Self {
            TestStruct { name, age: 0 }
        }

        async fn save_to_one(&self, profile_name: &str) -> Result<()> {
            self.save_to_profile(profile_name).await
        }

        async fn save(&self) -> Result<()> {
            self.storage().await?;
            self.save_to_all().await
        }

        async fn load(&mut self) -> Result<Self> {
            let profile = self.storage().await?.fastest();
            let key = self.get_key();
            self.load_from_profile(&key, &profile).await
        }

        fn get_key(&self) -> String {
            self.normalize_key(&self.name)
        }
    }

    fn one_profile(name: &str, profile: &[(&str, &str)]) -> DeviceSettings {
        DeviceSettings {
            server_hostname: "localhost:8000".to_string(),
            api_endpoint: "http://localhost:8000/api".to_string(),
            initialized: false,
            default_data_path: String::new(),
            profiles: HashMap::from([(
                name.to_string(),
                profile
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )]),
            role_config: None,
            default_role: None,
        }
    }

    /// The process-wide singleton round-trips a value through every profile.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_save_and_load() -> Result<()> {
        crate::DeviceStorage::init_memory_only().await?;
        let test_obj = TestStruct {
            name: "Test Object".to_string(),
            age: 25,
        };
        test_obj.save().await?;
        let loaded_obj = TestStruct::new("Test Object".to_string()).load().await?;
        assert_eq!(test_obj, loaded_obj);
        Ok(())
    }

    /// A file profile round-trips values through real files, and a second
    /// storage built from the same settings reads them back.
    #[tokio::test]
    async fn a_file_profile_persists_across_storages() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let settings = one_profile(
            "file",
            &[("type", "file"), ("root", &root.to_string_lossy())],
        );
        let first = crate::DeviceStorage::from_settings(settings.clone())
            .await
            .unwrap();
        first
            .fastest()
            .write("a/b.json", b"{}".to_vec())
            .await
            .unwrap();
        let second = crate::DeviceStorage::from_settings(settings).await.unwrap();
        assert_eq!(second.fastest().read("a/b.json").await.unwrap(), b"{}");
        assert!(root.join("FORMAT").is_file());
    }

    /// Building a profile touches no disk: a root that does not exist is not
    /// created until something is written or the storage is probed.
    #[tokio::test]
    async fn building_a_file_profile_touches_no_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lazy/store");
        let settings = one_profile("file", &[("type", "fs"), ("root", &root.to_string_lossy())]);
        let storage = crate::DeviceStorage::from_settings_lazy(settings).unwrap();
        assert!(!root.exists());
        assert!(
            storage
                .fastest()
                .read("k")
                .await
                .unwrap_err()
                .is_not_found()
        );
        assert!(!root.exists(), "a read must not create the store");
        storage.probe().await.unwrap();
        assert!(root.join("kv").is_dir());
    }

    #[test]
    fn file_profiles_expand_the_home_directory_and_the_instance() {
        let home = std::env::var("HOME").unwrap();
        let settings = one_profile(
            "file",
            &[("type", "file"), ("root", "~/data/{instance}/store")],
        );
        let (store, rank) = parse_profile(&settings, "file").unwrap();
        assert_eq!(rank, RANK_FILE);
        assert_eq!(store.scheme(), "file");
        let expanded = expand_profile_paths(&settings.profiles["file"]);
        assert_eq!(
            expanded["root"],
            format!("{home}/data/{}/store", crate::instance_name())
        );
    }

    #[test]
    fn a_file_profile_needs_a_root() {
        for profile in [
            &[("type", "file")][..],
            &[("type", "file"), ("root", "")][..],
        ] {
            let settings = one_profile("f", profile);
            let err = parse_profile(&settings, "f").unwrap_err().to_string();
            assert!(
                err.contains("profile `f`") && err.contains("`root`"),
                "{err}"
            );
        }
    }

    /// ADR-3756: a removed or uncompiled scheme is a start-up error naming
    /// the profile, never a silent in-memory store.
    #[tokio::test]
    async fn removed_backends_are_startup_errors_that_say_what_to_do() {
        for scheme in ["sqlite", "redb"] {
            let settings = one_profile("old", &[("type", scheme), ("datadir", "/x")]);
            let err = parse_profile(&settings, "old").unwrap_err().to_string();
            assert!(err.contains("profile `old`"), "{err}");
            assert!(err.contains("terraphim-store-migrate"), "{err}");
            let err = crate::DeviceStorage::from_settings(settings)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("terraphim-store-migrate"), "{err}");
        }
        let settings = one_profile("cache", &[("type", "dashmap"), ("root", "/x")]);
        let err = parse_profile(&settings, "cache").unwrap_err().to_string();
        assert!(
            err.contains("profile `cache`") && err.contains("memory"),
            "{err}"
        );
    }

    #[test]
    fn an_uncompiled_scheme_is_a_startup_error() {
        #[cfg(not(feature = "s3"))]
        let schemes = ["azblob", "gcs", "no-such-store", "s3"];
        #[cfg(feature = "s3")]
        let schemes = ["azblob", "gcs", "no-such-store"];
        for scheme in schemes {
            let settings = one_profile("p", &[("type", scheme)]);
            let err = parse_profile(&settings, "p").unwrap_err().to_string();
            assert!(
                err.contains(&format!(
                    "storage type `{scheme}` is not compiled into this binary"
                )),
                "{scheme}: {err}"
            );
        }
    }

    /// One failing profile fails the whole start-up, even when another opens.
    #[test]
    fn one_failing_profile_fails_parse_profiles() {
        let mut settings = one_profile("mem", &[("type", "memory")]);
        settings.profiles.insert(
            "bad".to_string(),
            HashMap::from([("type".to_string(), "gcs".to_string())]),
        );
        let err = parse_profiles(&settings).unwrap_err().to_string();
        assert!(err.contains("profile `bad`"), "{err}");
    }

    /// A file root that cannot be a directory fails the probe that
    /// `from_settings` runs, naming the path.
    #[tokio::test]
    async fn an_unusable_file_root_fails_from_settings() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let root = blocker.join("sub");
        let settings = one_profile(
            "blocked",
            &[("type", "file"), ("root", &root.to_string_lossy())],
        );
        let err = crate::DeviceStorage::from_settings(settings)
            .await
            .unwrap_err();
        assert_eq!(
            err.storage_kind(),
            Some(crate::StorageErrorKind::Unavailable),
            "{err}"
        );
        assert!(err.to_string().contains("not-a-dir"), "{err}");
    }

    #[test]
    fn a_profile_without_a_type_names_itself() {
        let settings = one_profile("untyped", &[("root", "/x")]);
        let err = parse_profile(&settings, "untyped").unwrap_err().to_string();
        assert!(err.contains("profile `untyped`: type is required"), "{err}");
    }

    #[tokio::test]
    async fn a_memory_profile_still_opens() {
        let settings = one_profile("mem", &[("type", "memory")]);
        let (store, rank) = parse_profile(&settings, "mem").unwrap();
        assert_eq!(rank, RANK_MEMORY);
        store.write("k", b"v".to_vec()).await.unwrap();
        assert_eq!(store.read("k").await.unwrap(), b"v");
        assert!(!store.is_durable());
    }

    /// The shipped default profile is a file profile, and opens.
    #[tokio::test]
    async fn the_default_embedded_profile_is_a_file_store_and_opens() {
        let embedded = DeviceSettings::default_embedded();
        assert_eq!(embedded.profiles.len(), 1);
        let file = &embedded.profiles["file"];
        assert_eq!(file["type"], "file");
        assert!(file["root"].ends_with("/store"), "{}", file["root"]);
        let dir = tempfile::tempdir().unwrap();
        let mut settings = embedded.clone();
        settings.profiles.get_mut("file").unwrap().insert(
            "root".to_string(),
            dir.path().join("store").to_string_lossy().to_string(),
        );
        let storage = crate::DeviceStorage::from_settings(settings).await.unwrap();
        assert_eq!(storage.fastest().scheme(), "file");
    }
}
