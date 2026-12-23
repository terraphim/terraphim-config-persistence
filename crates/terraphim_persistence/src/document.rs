use crate::{DataClass, Error, Persistable, Result};
use async_trait::async_trait;
use terraphim_types::Document;

/// The content hash of a document body: the lower-case hex SHA-256 of its
/// UTF-8 bytes (`Document::content_hash`, terraphim-ai#3756 decision Q1),
/// computed with the store's pure-Rust, no_std SHA-256.
pub fn content_hash(body: &str) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in terraphim_store::store_core::sha256::sha256(body.as_bytes()) {
        // Writing into a String cannot fail.
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Whether `doc` matches the hash it was saved with. A document with no
/// hash (written by 1.x, or never saved through persistence) cannot be
/// checked and is accepted.
pub fn content_hash_matches(doc: &Document) -> bool {
    doc.content_hash
        .as_deref()
        .is_none_or(|hash| hash == content_hash(&doc.body))
}

/// `doc` with its content hash set from its body.
fn hashed(doc: &Document) -> Document {
    doc.clone().with_content_hash(content_hash(&doc.body))
}

/// Provide `Persistable` implementation for Terraphim [`Document`].
///
/// Each document is one record in every configured profile, keyed by its
/// normalised `id`: `document/<id>.json` (`document_<id>.json` before
/// 3.0.0). Documents are a rebuildable cache ([`DataClass::Cache`]): written
/// without syncs, and a damaged one is evicted and reloaded from its source.
/// Concurrent writers of one id replace the whole record, and the last write
/// wins (ADR-3756 revision 2, decision Q1).
///
/// A save sets [`Document::content_hash`] from the body; a load checks it. A
/// cached document whose body no longer matches its hash is stale or
/// damaged: it is evicted from every profile and reported as not found, so
/// its owner rebuilds it. If a profile cannot be evicted from, the load
/// returns that storage error instead.
#[async_trait]
impl Persistable for Document {
    /// Create a new, *empty* document instance using the provided key as the
    /// `id`.  All other fields are initialised with their default values.
    fn new(key: String) -> Self {
        Document {
            id: key,
            ..Default::default()
        }
    }

    fn data_class(&self) -> DataClass {
        DataClass::Cache
    }

    /// Save to a single profile.
    async fn save_to_one(&self, profile_name: &str) -> Result<()> {
        hashed(self).save_to_profile(profile_name).await
    }

    /// Save to *all* profiles, with the content hash set.
    async fn save(&self) -> Result<()> {
        hashed(self).save_to_all().await
    }

    /// Load this document (identified by `id`) from the profiles in rank
    /// order, and check its content hash.
    async fn load(&mut self) -> Result<Self> {
        let profile = self.storage().await?.fastest();
        let key = self.get_key();
        let obj = self.load_from_profile(&key, &profile).await?;
        if content_hash_matches(&obj) {
            return Ok(obj);
        }
        log::warn!(
            "Cached document '{}' does not match its content hash; evicting it to be rebuilt",
            obj.id
        );
        // Try every profile; a profile that cannot be evicted from (an
        // unavailable store) is that error, never a miss, so the caller does
        // not rebuild into a store it cannot write.
        let mut eviction_error = None;
        for (name, store, _) in self.storage().await?.profiles() {
            if let Err(e) = store.delete(&key).await {
                log::warn!("Could not evict '{key}' from profile '{name}': {e}");
                eviction_error.get_or_insert(e);
            }
        }
        match eviction_error {
            Some(e) => Err(e),
            None => Err(Error::NotFound(key)),
        }
    }

    /// Compute the storage key – `document/<normalized-id>.json`.
    fn get_key(&self) -> String {
        let normalized = self.normalize_key(&self.id);
        let key = format!("document/{}.json", normalized);

        log::debug!("Document key generation: id='{}' → key='{}'", self.id, key);

        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    async fn init_test_persistence() -> Result<()> {
        crate::DeviceStorage::init_memory_only().await?;
        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn test_document_save_and_load() -> Result<()> {
        init_test_persistence().await?;

        // Create a test document
        let test_doc = Document {
            id: "test-document-123".to_string(),
            title: "Test Document".to_string(),
            body: "This is a test document for persistence validation.".to_string(),
            url: "https://example.com/test-document".to_string(),
            description: Some("Test document description".to_string()),
            summarization: Some("Test document AI-generated summary".to_string()),
            tags: Some(vec!["test".to_string(), "persistence".to_string()]),
            rank: Some(100),
            ..Default::default()
        };

        // Save the document
        test_doc.save_to_one("memory").await?;

        // Load the document
        let mut loaded_doc = Document::new("test-document-123".to_string());
        loaded_doc = loaded_doc.load().await?;

        // Verify all fields match
        assert_eq!(loaded_doc.id, test_doc.id, "Document IDs should match");
        assert_eq!(
            loaded_doc.title, test_doc.title,
            "Document titles should match"
        );
        assert_eq!(
            loaded_doc.body, test_doc.body,
            "Document bodies should match"
        );
        assert_eq!(loaded_doc.url, test_doc.url, "Document URLs should match");
        assert_eq!(
            loaded_doc.description, test_doc.description,
            "Document descriptions should match"
        );
        assert_eq!(
            loaded_doc.summarization, test_doc.summarization,
            "Document summarizations should match"
        );
        assert_eq!(loaded_doc.tags, test_doc.tags, "Document tags should match");
        assert_eq!(
            loaded_doc.rank, test_doc.rank,
            "Document ranks should match"
        );

        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn test_document_save_and_load_all() -> Result<()> {
        init_test_persistence().await?;

        // Create a test document
        let test_doc = Document {
            id: "test-document-all-backends".to_string(),
            title: "Test Document All Backends".to_string(),
            body: "This document tests saving to all backends.".to_string(),
            url: "https://example.com/all-backends".to_string(),
            description: Some("Testing all backends".to_string()),
            summarization: Some("Summary for all backends test".to_string()),
            ..Default::default()
        };

        // Save the document to all backends
        test_doc.save().await?;

        // Load the document from fastest backend
        let mut loaded_doc = Document::new("test-document-all-backends".to_string());
        loaded_doc = loaded_doc.load().await?;

        // Verify loaded document matches original
        assert_eq!(loaded_doc.id, test_doc.id, "Document IDs should match");
        assert_eq!(
            loaded_doc.title, test_doc.title,
            "Document titles should match"
        );
        assert_eq!(
            loaded_doc.body, test_doc.body,
            "Document bodies should match"
        );
        assert_eq!(loaded_doc.url, test_doc.url, "Document URLs should match");
        assert_eq!(
            loaded_doc.description, test_doc.description,
            "Document descriptions should match"
        );
        assert_eq!(
            loaded_doc.summarization, test_doc.summarization,
            "Document summarizations should match"
        );

        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn test_document_with_special_character_ids() -> Result<()> {
        init_test_persistence().await?;

        let test_ids = vec![
            "simple-id",
            "ID_WITH_UNDERSCORES",
            "id with spaces",
            "id-with-special@chars#123",
            "http://example.com/document/456",
            "file:///path/to/document.txt",
            "a33bd45bece9c7cb", // Hash format
            "Document ID (v2.0)",
        ];

        for id in test_ids {
            println!("Testing document persistence for ID: '{}'", id);

            // Create document
            let test_doc = Document {
                id: id.to_string(),
                title: format!("Test Document {}", id),
                body: format!("Body content for document {}", id),
                url: format!("https://example.com/{}", id),
                ..Default::default()
            };

            // Save document
            test_doc.save_to_one("memory").await?;

            // Load document with same ID
            let mut loaded_doc = Document::new(id.to_string());
            loaded_doc = loaded_doc.load().await?;

            // Verify
            assert_eq!(loaded_doc.id, id, "Document ID should match for '{}'", id);
            assert_eq!(
                loaded_doc.title,
                format!("Test Document {}", id),
                "Document title should match for '{}'",
                id
            );
            assert_eq!(
                loaded_doc.body,
                format!("Body content for document {}", id),
                "Document body should match for '{}'",
                id
            );

            println!("  ✅ Successfully persisted document with ID: '{}'", id);
        }

        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn test_document_memory_backend() -> Result<()> {
        init_test_persistence().await?;

        // Create a test document
        let test_doc = Document {
            id: "memory-test-document".to_string(),
            title: "Memory Backend Test".to_string(),
            body: "Testing memory backend persistence.".to_string(),
            url: "memory://test".to_string(),
            ..Default::default()
        };

        // Save to memory backend
        test_doc.save_to_one("memory").await?;

        // Load from memory backend
        let mut loaded_doc = Document::new("memory-test-document".to_string());
        loaded_doc = loaded_doc.load().await?;

        // Verify
        assert_eq!(
            loaded_doc.id, test_doc.id,
            "Memory backend document ID should match"
        );
        assert_eq!(
            loaded_doc.title, test_doc.title,
            "Memory backend document title should match"
        );
        assert_eq!(
            loaded_doc.body, test_doc.body,
            "Memory backend document body should match"
        );
        assert_eq!(
            loaded_doc.url, test_doc.url,
            "Memory backend document URL should match"
        );

        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn test_document_key_normalization() -> Result<()> {
        let test_cases = vec![
            ("simple", "document/simple.json"),
            ("Simple Document", "document/simple_document.json"),
            ("Document with Spaces", "document/document_with_spaces.json"),
            ("Doc-with-Dashes_123", "document/doc_with_dashes_123.json"),
            ("Doc@Special#Chars!", "document/doc_special_chars.json"),
            ("UPPERCASE_DOC", "document/uppercase_doc.json"),
            (
                "http://example.com/doc",
                "document/http_example_com_doc.json",
            ),
        ];

        for (id, expected_key) in test_cases {
            let document = Document {
                id: id.to_string(),
                ..Default::default()
            };
            let actual_key = document.get_key();

            assert_eq!(
                actual_key, expected_key,
                "Key normalization failed for ID '{}': got '{}', expected '{}'",
                id, actual_key, expected_key
            );
        }

        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn test_empty_document_persistence() -> Result<()> {
        init_test_persistence().await?;

        // Test saving and loading a minimal document
        let empty_doc = Document {
            id: "empty-document".to_string(),
            ..Default::default()
        };
        // All other fields remain default/empty

        // Save empty document
        empty_doc.save_to_one("memory").await?;

        // Load empty document
        let mut loaded_doc = Document::new("empty-document".to_string());
        loaded_doc = loaded_doc.load().await?;

        // Verify
        assert_eq!(
            loaded_doc.id, "empty-document",
            "Empty document ID should match"
        );
        assert_eq!(loaded_doc.title, "", "Empty document title should be empty");
        assert_eq!(loaded_doc.body, "", "Empty document body should be empty");
        assert_eq!(loaded_doc.url, "", "Empty document URL should be empty");
        assert_eq!(
            loaded_doc.description, None,
            "Empty document description should be None"
        );
        assert_eq!(loaded_doc.tags, None, "Empty document tags should be None");
        assert_eq!(loaded_doc.rank, None, "Empty document rank should be None");

        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn test_document_with_large_content() -> Result<()> {
        init_test_persistence().await?;

        // Create a document with large content
        let large_body = "Lorem ipsum ".repeat(1000); // ~11KB of text
        let large_doc = Document {
            id: "large-document".to_string(),
            title: "Large Document Test".to_string(),
            body: large_body.clone(),
            url: "https://example.com/large-doc".to_string(),
            description: Some("A document with large body content".to_string()),
            ..Default::default()
        };

        // Save large document
        large_doc.save_to_one("memory").await?;

        // Load large document
        let mut loaded_doc = Document::new("large-document".to_string());
        loaded_doc = loaded_doc.load().await?;

        // Verify large content is preserved
        assert_eq!(
            loaded_doc.id, large_doc.id,
            "Large document ID should match"
        );
        assert_eq!(
            loaded_doc.title, large_doc.title,
            "Large document title should match"
        );
        assert_eq!(
            loaded_doc.body, large_body,
            "Large document body should match"
        );
        assert_eq!(
            loaded_doc.body.len(),
            large_body.len(),
            "Large document body length should match"
        );

        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn test_document_unicode_content() -> Result<()> {
        init_test_persistence().await?;

        // Create document with unicode content
        let unicode_doc = Document {
            id: "unicode-document".to_string(),
            title: "Unicode Test: 🚀 café naïve résumé".to_string(),
            body: "Content with unicode: 中文, العربية, 🎉, математика".to_string(),
            url: "https://example.com/unicode".to_string(),
            description: Some("Testing unicode in documents: ñoño".to_string()),
            ..Default::default()
        };

        // Save unicode document
        unicode_doc.save_to_one("memory").await?;

        // Load unicode document
        let mut loaded_doc = Document::new("unicode-document".to_string());
        loaded_doc = loaded_doc.load().await?;

        // Verify unicode content is preserved
        assert_eq!(
            loaded_doc.id, unicode_doc.id,
            "Unicode document ID should match"
        );
        assert_eq!(
            loaded_doc.title, unicode_doc.title,
            "Unicode document title should match"
        );
        assert_eq!(
            loaded_doc.body, unicode_doc.body,
            "Unicode document body should match"
        );
        assert_eq!(
            loaded_doc.description, unicode_doc.description,
            "Unicode document description should match"
        );

        Ok(())
    }

    /// Save sets the content hash; a document whose body no longer matches
    /// it (a planted stale entry) is evicted and must be rebuilt; a document
    /// with no hash (1.x) still loads.
    #[tokio::test]
    #[serial]
    async fn content_hash_is_set_on_save_and_checked_on_load() -> Result<()> {
        init_test_persistence().await?;
        let doc = Document {
            id: "hash-checked-doc".to_string(),
            body: "original body".to_string(),
            ..Default::default()
        };
        doc.save().await?;
        let loaded = Document::new("hash-checked-doc".to_string()).load().await?;
        assert_eq!(
            loaded.content_hash.as_deref(),
            Some(content_hash("original body").as_str())
        );
        assert_eq!(
            content_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // Planted stale entry: the body changed, the hash did not.
        let storage = crate::DeviceStorage::instance().await?;
        let key = doc.get_key();
        let mut stale = loaded.clone();
        stale.body = "a different body".to_string();
        storage
            .fastest()
            .write(&key, serde_json::to_vec(&stale)?)
            .await?;
        let err = Document::new("hash-checked-doc".to_string())
            .load()
            .await
            .unwrap_err();
        assert!(err.is_not_found(), "a stale document must be a miss: {err}");
        assert!(
            !storage.fastest().exists(&key).await?,
            "the stale entry is evicted"
        );

        // A 1.x document, with no hash, still loads.
        let mut old = doc.clone();
        old.content_hash = None;
        storage
            .fastest()
            .write(&key, serde_json::to_vec(&old)?)
            .await?;
        let loaded = Document::new("hash-checked-doc".to_string()).load().await?;
        assert_eq!(loaded.body, "original body");
        assert_eq!(loaded.content_hash, None);
        Ok(())
    }
}
