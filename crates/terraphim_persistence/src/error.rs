use terraphim_settings;

/// Errors arising from persistence layer operations.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Error with profile: {0}")]
    Profile(String),

    #[error("Storage error: {0}")]
    Storage(StorageError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("No operator found")]
    NoOperator,

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Settings error: {0}")]
    Settings(#[from] terraphim_settings::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Serialization error: {0}")]
    Serde(String),
}

/// An error from a storage backend.
///
/// Opaque: the backend is an implementation detail of this crate, so its
/// error type is not part of the public API (terraphim-ai#3720). Inspect it
/// with [`StorageError::kind`].
#[derive(Debug)]
pub struct StorageError {
    inner: Inner,
}

#[derive(Debug)]
enum Inner {
    Store(terraphim_store::Error),
    #[cfg(feature = "s3")]
    Opendal(Box<opendal::Error>),
}

/// What kind of storage failure a [`StorageError`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StorageErrorKind {
    /// The key or object does not exist.
    NotFound,
    /// The backend does not support the operation.
    Unsupported,
    /// The backend refused the operation.
    PermissionDenied,
    /// The profile configuration, a key or a value is invalid.
    ConfigInvalid,
    /// A stored record failed verification (checksum, length or key).
    Corrupt,
    /// The store cannot be reached: its directory is missing, unreadable or
    /// not a directory.
    Unavailable,
    /// Any other failure.
    Other,
}

impl StorageError {
    /// What kind of failure this is.
    pub fn kind(&self) -> StorageErrorKind {
        match &self.inner {
            Inner::Store(e) => match e.kind() {
                terraphim_store::ErrorKind::InvalidKey
                | terraphim_store::ErrorKind::InvalidValue => StorageErrorKind::ConfigInvalid,
                terraphim_store::ErrorKind::Unavailable
                | terraphim_store::ErrorKind::Incompatible => StorageErrorKind::Unavailable,
                terraphim_store::ErrorKind::Corrupt => StorageErrorKind::Corrupt,
                terraphim_store::ErrorKind::Io => StorageErrorKind::Other,
            },
            #[cfg(feature = "s3")]
            Inner::Opendal(e) => match e.kind() {
                opendal::ErrorKind::NotFound => StorageErrorKind::NotFound,
                opendal::ErrorKind::Unsupported => StorageErrorKind::Unsupported,
                opendal::ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
                opendal::ErrorKind::ConfigInvalid => StorageErrorKind::ConfigInvalid,
                _ => StorageErrorKind::Other,
            },
        }
    }
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Inner::Store(e) => e.fmt(f),
            #[cfg(feature = "s3")]
            Inner::Opendal(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.inner {
            Inner::Store(e) => Some(e),
            #[cfg(feature = "s3")]
            Inner::Opendal(e) => Some(e.as_ref()),
        }
    }
}

impl From<terraphim_store::Error> for Error {
    fn from(error: terraphim_store::Error) -> Self {
        Error::Storage(StorageError {
            inner: Inner::Store(error),
        })
    }
}

impl Error {
    #[cfg(feature = "s3")]
    pub(crate) fn from_opendal(error: opendal::Error) -> Self {
        if error.kind() == opendal::ErrorKind::NotFound {
            return Error::NotFound(error.to_string());
        }
        Error::Storage(StorageError {
            inner: Inner::Opendal(Box::new(error)),
        })
    }

    /// Whether this error reports that the requested key or object does not
    /// exist, from a storage backend or from this crate.
    pub fn is_not_found(&self) -> bool {
        match self {
            Error::Storage(error) => error.kind() == StorageErrorKind::NotFound,
            Error::NotFound(_) => true,
            _ => false,
        }
    }

    /// Whether a storage backend reported that it does not support the
    /// operation.
    pub fn is_unsupported(&self) -> bool {
        matches!(self, Error::Storage(error) if error.kind() == StorageErrorKind::Unsupported)
    }

    /// The storage failure kind, when this is a storage error.
    pub fn storage_kind(&self) -> Option<StorageErrorKind> {
        match self {
            Error::Storage(error) => Some(error.kind()),
            Error::NotFound(_) => Some(StorageErrorKind::NotFound),
            _ => None,
        }
    }
}

/// Convenience alias for `Result<T, Error>` used throughout this crate.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;
    use terraphim_store::{Durability, FileStore, Store};

    /// Real store failures, not constructed ones: a corrupt record, an
    /// unavailable root and an invalid key.
    #[test]
    fn storage_error_kinds_map_from_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path().join("store"));
        store.put("k", b"v", Durability::Durable).unwrap();
        std::fs::write(store.path_of("k").unwrap(), b"damaged").unwrap();
        let corrupt: Error = store.get("k").unwrap_err().into();
        assert_eq!(corrupt.storage_kind(), Some(StorageErrorKind::Corrupt));
        assert!(!corrupt.is_not_found());

        let file_root = dir.path().join("plain");
        std::fs::write(&file_root, b"x").unwrap();
        let unavailable: Error = FileStore::new(&file_root).get("k").unwrap_err().into();
        assert_eq!(
            unavailable.storage_kind(),
            Some(StorageErrorKind::Unavailable)
        );

        let invalid: Error = store.get("/k").unwrap_err().into();
        assert_eq!(
            invalid.storage_kind(),
            Some(StorageErrorKind::ConfigInvalid)
        );

        let text = corrupt.to_string();
        assert!(text.starts_with("Storage error: "), "{text}");
        assert!(text.contains("corrupt record"), "{text}");
    }

    #[test]
    fn not_found_and_unsupported_predicates() {
        assert!(Error::NotFound("key".into()).is_not_found());
        assert!(!Error::NoOperator.is_unsupported());
        assert!(!Error::NoOperator.is_not_found());
        assert_eq!(Error::NoOperator.storage_kind(), None);
    }
}
