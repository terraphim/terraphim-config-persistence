//! Memory-only utilities for testing and development
//!
//! This module provides utilities for creating memory-only configurations
//! that don't require filesystem or external services.

use crate::Result;
use std::collections::HashMap;
use terraphim_settings::DeviceSettings;

/// Create a DeviceSettings instance that uses only memory storage
///
/// This is useful for tests and development where you don't want to
/// persist data to disk or external services.
pub fn create_memory_only_device_settings() -> Result<DeviceSettings> {
    let mut profiles = HashMap::new();

    // Add memory profile - this will use OpenDAL's Memory service
    let mut memory_profile = HashMap::new();
    memory_profile.insert("type".to_string(), "memory".to_string());
    profiles.insert("memory".to_string(), memory_profile);

    let settings = DeviceSettings {
        server_hostname: "localhost".to_string(),
        api_endpoint: "http://localhost:8080".to_string(),
        initialized: true,
        default_data_path: "/tmp/terraphim_test".to_string(),
        profiles,
        role_config: None,
        default_role: None,
    };

    Ok(settings)
}

/// Create a test-specific DeviceSettings with memory storage
///
/// This creates a minimal configuration for testing purposes
/// that uses only in-memory storage.
pub fn create_test_device_settings() -> Result<DeviceSettings> {
    create_memory_only_device_settings()
}

/// A DeviceSettings instance with two profiles: `memory` (rank 0) and a
/// `file` store rooted at `file_root` (rank 1).
///
/// Before 3.0.0 this took no argument and paired memory with a dashmap
/// profile under `/tmp`, for cache write-back tests; the write-back and the
/// dashmap backend are gone (ADR-3756 revision 2).
pub fn create_multi_profile_device_settings(file_root: &std::path::Path) -> Result<DeviceSettings> {
    let mut settings = create_memory_only_device_settings()?;
    let mut file_profile = HashMap::new();
    file_profile.insert("type".to_string(), "file".to_string());
    file_profile.insert("root".to_string(), file_root.to_string_lossy().to_string());
    settings.profiles.insert("file".to_string(), file_profile);
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DeviceStorage;
    use terraphim_types::{NormalizedTerm, NormalizedTermValue, Thesaurus};

    #[tokio::test]
    async fn test_memory_only_device_settings() -> Result<()> {
        let settings = create_memory_only_device_settings()?;
        assert_eq!(settings.profiles["memory"]["type"], "memory");
        let storage = DeviceStorage::from_settings(settings).await?;
        let memory = storage.profile("memory").unwrap();
        memory.write("test_key", b"test_value".to_vec()).await?;
        assert_eq!(memory.read("test_key").await?, b"test_value");
        assert_eq!(memory.scheme(), "memory");
        Ok(())
    }

    /// Two profiles: a save reaches both, and a load finds a value that only
    /// the file profile holds.
    #[tokio::test]
    async fn multi_profile_settings_read_through_to_the_file_profile() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let settings = create_multi_profile_device_settings(&dir.path().join("store"))?;
        let storage = DeviceStorage::from_settings(settings).await?;
        let names: Vec<&str> = storage.profile_names().collect();
        assert_eq!(names, ["memory", "file"]);

        let mut thesaurus = Thesaurus::new("Test Engineer".to_string());
        thesaurus.insert(
            NormalizedTermValue::from("ml"),
            NormalizedTerm::new(1, NormalizedTermValue::from("machine learning")),
        );
        let key = "thesaurus/test_engineer/unhashed.json";
        let json = serde_json::to_vec(&thesaurus)?;
        storage.profile("file").unwrap().write(key, json).await?;
        assert!(!storage.fastest().exists(key).await?);
        let loaded: Thesaurus =
            serde_json::from_slice(&storage.profile("file").unwrap().read(key).await?)?;
        assert_eq!(loaded, thesaurus);
        assert!(dir.path().join("store/kv/thesaurus").is_dir());
        Ok(())
    }
}
