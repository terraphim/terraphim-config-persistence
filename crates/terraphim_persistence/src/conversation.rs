//! Conversation storage.
//!
//! From 3.0.0 (ADR-3756 revision 2) every conversation is two records: the
//! body at `conversations/<id>.json` and its summary at
//! `conversation-summaries/<id>.json`. There is no shared index document, so
//! no read-modify-write and no lost update: listing reads the summaries.
//! A save writes the body, then the summary; a delete removes the summary,
//! then the body. A crash between the two leaves a body without a summary
//! (not listed until the next save) or a summary without a body, which
//! listing skips and removes.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use terraphim_types::{Conversation, ConversationId, ConversationSummary};

use crate::{DeviceStorage, Error, Result};

/// Trait for conversation persistence operations
#[async_trait]
pub trait ConversationPersistence: Send + Sync {
    /// Save a conversation to storage
    async fn save(&self, conversation: &Conversation) -> Result<()>;

    /// Load a conversation by ID
    async fn load(&self, id: &ConversationId) -> Result<Conversation>;

    /// Delete a conversation by ID
    async fn delete(&self, id: &ConversationId) -> Result<()>;

    /// List all conversation IDs
    async fn list_ids(&self) -> Result<Vec<ConversationId>>;

    /// Check if a conversation exists
    async fn exists(&self, id: &ConversationId) -> Result<bool>;

    /// List conversations with summaries
    async fn list_summaries(&self) -> Result<Vec<ConversationSummary>>;
}

/// The index document 1.x and the 3.0 development line kept at `conversations/index.json`.
/// It is no longer stored or read (listing reads the per-conversation
/// summaries); the type stays for code that builds one in memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationIndex {
    /// Version of the index format
    pub version: String,
    /// Last updated timestamp
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// Map of conversation ID to summary
    pub conversations: HashMap<String, ConversationSummary>,
}

impl ConversationIndex {
    /// Create a new, empty index at schema version `1.0.0`.
    pub fn new() -> Self {
        Self {
            version: "1.0.0".to_string(),
            updated_at: chrono::Utc::now(),
            conversations: HashMap::new(),
        }
    }

    /// Insert or replace the summary for a conversation, updating `updated_at`.
    pub fn add(&mut self, summary: ConversationSummary) {
        self.conversations
            .insert(summary.id.as_str().to_string(), summary);
        self.updated_at = chrono::Utc::now();
    }

    /// Remove the conversation with `id` from the index, updating `updated_at`.
    pub fn remove(&mut self, id: &ConversationId) {
        self.conversations.remove(id.as_str());
        self.updated_at = chrono::Utc::now();
    }

    /// Return the summary for `id`, or `None` if not present.
    pub fn get(&self, id: &ConversationId) -> Option<&ConversationSummary> {
        self.conversations.get(id.as_str())
    }

    /// Return all conversation summaries as an unordered `Vec`.
    pub fn list(&self) -> Vec<ConversationSummary> {
        self.conversations.values().cloned().collect()
    }
}

impl Default for ConversationIndex {
    fn default() -> Self {
        Self::new()
    }
}

/// Key prefix of conversation bodies.
pub const BODY_PREFIX: &str = "conversations/";
/// Key prefix of conversation summaries.
pub const SUMMARY_PREFIX: &str = "conversation-summaries/";

/// Conversation persistence on the configured storage profiles.
#[derive(Debug, Default)]
pub struct FileConversationPersistence {
    storage: Option<Arc<DeviceStorage>>,
}

/// The name before 3.0.0, when storage went through opendal.
#[deprecated(since = "3.0.0", note = "renamed to FileConversationPersistence")]
pub type OpenDALConversationPersistence = FileConversationPersistence;

impl FileConversationPersistence {
    /// Persistence on the process-wide [`DeviceStorage::instance`].
    pub fn new() -> Self {
        Self { storage: None }
    }

    /// Persistence on the given storage.
    pub fn with_storage(storage: Arc<DeviceStorage>) -> Self {
        Self {
            storage: Some(storage),
        }
    }

    async fn storage(&self) -> Result<&DeviceStorage> {
        match &self.storage {
            Some(storage) => Ok(storage),
            None => DeviceStorage::instance().await,
        }
    }

    fn body_key(id: &ConversationId) -> String {
        format!("{BODY_PREFIX}{}.json", id.as_str())
    }

    fn summary_key(id: &ConversationId) -> String {
        format!("{SUMMARY_PREFIX}{}.json", id.as_str())
    }

    fn id_of_summary_key(key: &str) -> Option<ConversationId> {
        key.strip_prefix(SUMMARY_PREFIX)
            .and_then(|rest| rest.strip_suffix(".json"))
            .filter(|id| !id.is_empty() && !id.contains('/'))
            .map(|id| ConversationId::from_string(id.to_string()))
    }

    /// Whether any profile holds the body of `id`.
    async fn body_exists(&self, id: &ConversationId) -> Result<bool> {
        for (_, store, _) in self.storage().await?.profiles() {
            if store.exists(&Self::body_key(id)).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The summaries in every profile, read in rank order and merged by id
    /// (the lowest-ranked copy wins), skipping and removing any summary
    /// whose body no profile holds. A memory profile, empty after a restart,
    /// therefore never hides what a file profile holds.
    async fn summaries(&self) -> Result<Vec<ConversationSummary>> {
        let storage = self.storage().await?;
        let mut merged: std::collections::BTreeMap<String, ConversationSummary> =
            std::collections::BTreeMap::new();
        for (_, store, _) in storage.profiles() {
            for key in store.list(SUMMARY_PREFIX).await? {
                let Some(id) = Self::id_of_summary_key(&key) else {
                    continue;
                };
                if merged.contains_key(id.as_str()) {
                    continue;
                }
                if !self.body_exists(&id).await? {
                    log::warn!(
                        "Removing the summary of conversation {} whose body is gone",
                        id.as_str()
                    );
                    for (_, profile, _) in storage.profiles() {
                        profile.delete(&key).await?;
                    }
                    continue;
                }
                let bytes = match store.read(&key).await {
                    Ok(bytes) => bytes,
                    // Deleted since the listing.
                    Err(e) if e.is_not_found() => continue,
                    Err(e) => return Err(e),
                };
                let summary: ConversationSummary =
                    serde_json::from_slice(&bytes).map_err(|e| Error::Serde(e.to_string()))?;
                merged.insert(id.as_str().to_string(), summary);
            }
        }
        Ok(merged.into_values().collect())
    }
}

#[async_trait]
impl ConversationPersistence for FileConversationPersistence {
    async fn save(&self, conversation: &Conversation) -> Result<()> {
        log::debug!("Saving conversation: {}", conversation.id.as_str());
        let body = serde_json::to_vec(conversation).map_err(|e| Error::Serde(e.to_string()))?;
        let summary = serde_json::to_vec(&ConversationSummary::from(conversation))
            .map_err(|e| Error::Serde(e.to_string()))?;
        let storage = self.storage().await?;
        for (_, store, _) in storage.profiles() {
            store
                .write(&Self::body_key(&conversation.id), body.clone())
                .await?;
        }
        for (_, store, _) in storage.profiles() {
            store
                .write(&Self::summary_key(&conversation.id), summary.clone())
                .await?;
        }
        Ok(())
    }

    async fn load(&self, id: &ConversationId) -> Result<Conversation> {
        log::debug!("Loading conversation: {}", id.as_str());
        let key = Self::body_key(id);
        for (_, store, _) in self.storage().await?.profiles() {
            match store.read(&key).await {
                Ok(data) => {
                    return serde_json::from_slice(&data).map_err(|e| Error::Serde(e.to_string()));
                }
                Err(e) if e.is_not_found() => continue,
                Err(e) => return Err(e),
            }
        }
        Err(Error::NotFound(key))
    }

    async fn delete(&self, id: &ConversationId) -> Result<()> {
        log::debug!("Deleting conversation: {}", id.as_str());
        let storage = self.storage().await?;
        for (_, store, _) in storage.profiles() {
            store.delete(&Self::summary_key(id)).await?;
        }
        for (_, store, _) in storage.profiles() {
            store.delete(&Self::body_key(id)).await?;
        }
        Ok(())
    }

    async fn list_ids(&self) -> Result<Vec<ConversationId>> {
        Ok(self.summaries().await?.into_iter().map(|s| s.id).collect())
    }

    async fn exists(&self, id: &ConversationId) -> Result<bool> {
        self.body_exists(id).await
    }

    async fn list_summaries(&self) -> Result<Vec<ConversationSummary>> {
        let mut summaries = self.summaries().await?;
        // Most recent first.
        summaries.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        Ok(summaries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use terraphim_types::{ChatMessage, RoleName};

    #[test]
    fn test_conversation_index() {
        let mut index = ConversationIndex::new();
        let conversation =
            Conversation::new("Test Conversation".to_string(), RoleName::new("Test Role"));
        index.add(ConversationSummary::from(&conversation));
        assert!(index.get(&conversation.id).is_some());
        index.remove(&conversation.id);
        assert!(index.get(&conversation.id).is_none());
    }

    #[tokio::test]
    #[serial]
    async fn test_conversation_persistence_save_and_load() {
        DeviceStorage::init_memory_only().await.unwrap();
        let persistence = FileConversationPersistence::new();
        let mut conversation =
            Conversation::new("Test Conversation".to_string(), RoleName::new("Test Role"));
        conversation.add_message(ChatMessage::user("Hello, world!".to_string()));
        persistence.save(&conversation).await.unwrap();
        let loaded = persistence.load(&conversation.id).await.unwrap();
        assert_eq!(loaded.id, conversation.id);
        assert_eq!(loaded.title, conversation.title);
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.messages[0].content, "Hello, world!");
    }

    fn file_storage(dir: &std::path::Path) -> Arc<DeviceStorage> {
        let settings = crate::memory::create_memory_only_device_settings().unwrap();
        let mut settings = settings;
        settings.profiles.clear();
        settings.profiles.insert(
            "file".to_string(),
            HashMap::from([
                ("type".to_string(), "file".to_string()),
                (
                    "root".to_string(),
                    dir.join("store").to_string_lossy().to_string(),
                ),
            ]),
        );
        Arc::new(DeviceStorage::from_settings_lazy(settings).unwrap())
    }

    /// On real files: list, delete, and the per-conversation summaries.
    #[tokio::test]
    async fn conversations_on_a_file_store() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = FileConversationPersistence::with_storage(file_storage(dir.path()));
        let mut ids = Vec::new();
        for i in 0..3 {
            let c = Conversation::new(format!("Conversation {i}"), RoleName::new("Role"));
            persistence.save(&c).await.unwrap();
            ids.push(c.id);
        }
        assert_eq!(persistence.list_summaries().await.unwrap().len(), 3);
        let mut listed = persistence.list_ids().await.unwrap();
        listed.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        assert_eq!(listed, ids);

        persistence.delete(&ids[0]).await.unwrap();
        assert!(!persistence.exists(&ids[0]).await.unwrap());
        assert!(persistence.exists(&ids[1]).await.unwrap());
        assert_eq!(persistence.list_summaries().await.unwrap().len(), 2);
    }

    /// Two writers saving different conversations at once both survive:
    /// there is no shared index to lose an update in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_saves_lose_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let storage = file_storage(dir.path());
        let mut tasks = Vec::new();
        for w in 0..4 {
            // A separate persistence per writer, as separate processes have.
            let p = FileConversationPersistence::with_storage(Arc::new((*storage).clone()));
            tasks.push(tokio::spawn(async move {
                for i in 0..25 {
                    let c = Conversation::new(format!("w{w}-{i}"), RoleName::new("Role"));
                    p.save(&c).await.unwrap();
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let persistence = FileConversationPersistence::with_storage(storage);
        assert_eq!(persistence.list_ids().await.unwrap().len(), 100);
    }

    /// With a memory profile ranked before the file profile, a new process
    /// (empty memory) still lists and loads what the file profile holds.
    #[tokio::test]
    async fn a_memory_profile_in_front_never_hides_the_file_profile() {
        let dir = tempfile::tempdir().unwrap();
        let settings =
            crate::memory::create_multi_profile_device_settings(&dir.path().join("store")).unwrap();
        let first = FileConversationPersistence::with_storage(Arc::new(
            DeviceStorage::from_settings_lazy(settings.clone()).unwrap(),
        ));
        let c = Conversation::new("Kept".to_string(), RoleName::new("Role"));
        first.save(&c).await.unwrap();
        // A restart: a new storage, whose memory profile is empty.
        let second = FileConversationPersistence::with_storage(Arc::new(
            DeviceStorage::from_settings_lazy(settings).unwrap(),
        ));
        assert!(second.exists(&c.id).await.unwrap());
        assert_eq!(second.load(&c.id).await.unwrap().title, "Kept");
        assert_eq!(second.list_ids().await.unwrap(), vec![c.id.clone()]);
    }

    /// A summary whose body is gone (a crash during delete) is skipped and
    /// removed.
    #[tokio::test]
    async fn an_orphaned_summary_is_skipped_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let storage = file_storage(dir.path());
        let persistence = FileConversationPersistence::with_storage(Arc::clone(&storage));
        let c = Conversation::new("Orphan".to_string(), RoleName::new("Role"));
        persistence.save(&c).await.unwrap();
        storage
            .fastest()
            .delete(&FileConversationPersistence::body_key(&c.id))
            .await
            .unwrap();
        assert!(persistence.list_summaries().await.unwrap().is_empty());
        assert!(
            !storage
                .fastest()
                .exists(&FileConversationPersistence::summary_key(&c.id))
                .await
                .unwrap()
        );
    }
}
