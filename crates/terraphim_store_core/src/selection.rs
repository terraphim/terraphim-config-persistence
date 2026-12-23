//! The keys of the role selection every Terraphim process on a host shares.
//!
//! The selection is one record per field (ADR-3756 revision 2), so two
//! processes changing different fields never overwrite each other: there is
//! no read-modify-write of a shared file. On one field, the last write wins,
//! which is what "the role I chose last" means.
//!
//! - [`ROLE_KEY`] holds the host's selected role; its payload is the role
//!   name, UTF-8.
//! - [`project_key`] holds one project's choice, keyed by the SHA-256 (hex)
//!   of the project directory: a role name selects that role, an empty
//!   payload means the project explicitly follows the host, and no record
//!   means the project has made no choice.

/// The key of the host's selected role.
pub const ROLE_KEY: &str = "role";
/// The prefix of the per-project keys.
pub const PROJECT_PREFIX: &str = "project/";
/// Longest role name, in bytes.
pub const MAX_ROLE_LEN: usize = 1024;

/// Whether `role` is a role name a selection record may hold.
pub fn valid_role(role: &str) -> bool {
    !role.is_empty() && role.len() <= MAX_ROLE_LEN && !role.contains('\0')
}

/// Whether `hash` is a project key's hash: 64 lower-case hex characters.
pub fn valid_project_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The key of the project whose directory hashes to `hash`, or `None` when
/// `hash` is not 64 lower-case hex characters.
#[cfg(feature = "alloc")]
pub fn project_key(hash: &str) -> Option<alloc::string::String> {
    if !valid_project_hash(hash) {
        return None;
    }
    let mut key = alloc::string::String::from(PROJECT_PREFIX);
    key.push_str(hash);
    Some(key)
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use super::*;

    #[test]
    fn keys_and_values() {
        let hash = "0123456789abcdef".repeat(4);
        assert_eq!(
            project_key(&hash).unwrap(),
            alloc::format!("project/{hash}")
        );
        assert!(project_key("ABC").is_none());
        assert!(project_key(&hash.to_ascii_uppercase()).is_none());
        assert!(crate::key::validate(ROLE_KEY).is_ok());
        assert!(crate::key::validate(&project_key(&hash).unwrap()).is_ok());
        assert!(valid_role("Engineer"));
        assert!(!valid_role(""));
        assert!(!valid_role("a\0b"));
        assert!(!valid_role(&"r".repeat(MAX_ROLE_LEN + 1)));
    }
}
