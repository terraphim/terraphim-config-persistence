//! Keys and their file names.
//!
//! A key is a non-empty UTF-8 string of at most [`MAX_KEY_LEN`] bytes that
//! neither starts nor ends with `/`. On disk it lives at
//! `kv/<bucket>/<name>`:
//!
//! - the **bucket** is the key's first `/` segment, encoded; a key with no
//!   `/` goes in [`ROOT_BUCKET`] (`@`), which the encoding never produces
//!   because `@` is always escaped;
//! - the **name** is the rest of the key, `/` included, encoded as one file
//!   name.
//!
//! The encoding keeps the bytes `[a-z0-9_.-]` and writes every other byte as
//! `%XX` (upper-case hex), so upper case is escaped and two keys that differ
//! only in case never share a file on a case-insensitive file system (APFS,
//! NTFS). A leading or trailing `.` is escaped (no temp-file or `..` names,
//! and Windows does not strip a trailing dot), and so is the first character
//! of a Windows device name (`con`, `nul`, `com1`, ...). An encoded name
//! longer than [`MAX_PLAIN_NAME_LEN`] bytes becomes `~`, the first
//! [`HASHED_PREFIX_LEN`] encoded bytes, `~`, and the first 128 bits of the
//! component's SHA-256 in lower-case hex. It starts with `~`, which is always
//! escaped in a plain name, so the two forms never meet, and it ends with a
//! hex digit, never a dot.
//!
//! Plain names are injective: a file name decodes only if encoding the result
//! gives the same name back, so a file this codec did not write is reported
//! as foreign. Hashed names are collision-resistant, not injective (a
//! collision needs the same first 100 encoded bytes and the same 128-bit
//! SHA-256 prefix). Their key is in the record, and the store compares it on
//! every read, write and delete, and in a listing checks that the key maps
//! back to the name.

use core::fmt;

/// Longest key, in bytes.
pub const MAX_KEY_LEN: usize = 4096;
/// The bucket of keys that contain no `/`.
pub const ROOT_BUCKET: &str = "@";
/// Longest plain (unhashed) encoded component, in bytes.
pub const MAX_PLAIN_NAME_LEN: usize = 200;
/// How many encoded bytes a hashed name keeps, for people reading a listing.
pub const HASHED_PREFIX_LEN: usize = 100;
/// How many hex digits of SHA-256 a hashed name ends with (128 bits).
pub const HASH_HEX_LEN: usize = 32;
/// The first byte of a hashed name.
pub const HASH_MARK: char = '~';

/// Why a key is not valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// The key is empty.
    Empty,
    /// The key is longer than [`MAX_KEY_LEN`] bytes.
    TooLong { len: usize },
    /// The key starts with `/`, so its bucket would be empty.
    LeadingSlash,
    /// The key ends with `/`, so it names a directory, not a value.
    TrailingSlash,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::Empty => write!(f, "the key is empty"),
            KeyError::TooLong { len } => {
                write!(f, "the key is {len} bytes; the limit is {MAX_KEY_LEN}")
            }
            KeyError::LeadingSlash => write!(f, "the key starts with `/`"),
            KeyError::TrailingSlash => write!(f, "the key ends with `/`"),
        }
    }
}

impl core::error::Error for KeyError {}

/// Checks that `key` is a valid key.
pub fn validate(key: &str) -> Result<(), KeyError> {
    if key.is_empty() {
        return Err(KeyError::Empty);
    }
    if key.len() > MAX_KEY_LEN {
        return Err(KeyError::TooLong { len: key.len() });
    }
    if key.starts_with('/') {
        return Err(KeyError::LeadingSlash);
    }
    if key.ends_with('/') {
        return Err(KeyError::TrailingSlash);
    }
    Ok(())
}

/// Splits a valid key into its bucket segment (`None` for the root bucket)
/// and the rest.
pub fn split(key: &str) -> (Option<&str>, &str) {
    match key.split_once('/') {
        Some((bucket, rest)) => (Some(bucket), rest),
        None => (None, key),
    }
}

/// Bytes kept as they are; every other byte is escaped.
fn is_plain(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'.' | b'-')
}

/// Windows device names, which no file stem may equal.
const DEVICE_NAMES: [&str; 24] = [
    "con", "prn", "aux", "nul", "com0", "com1", "com2", "com3", "com4", "com5", "com6", "com7",
    "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Whether `component`'s stem (up to the first `.`) is a Windows device name.
/// Only plain bytes are compared: an escaped byte is never part of one.
fn is_device_stem(component: &[u8]) -> bool {
    let stem_len = component
        .iter()
        .position(|&b| b == b'.')
        .unwrap_or(component.len());
    let stem = &component[..stem_len];
    DEVICE_NAMES.iter().any(|d| d.as_bytes() == stem)
}

/// Whether byte `i` of `component` is written as `%XX`.
fn is_escaped_at(component: &[u8], i: usize) -> bool {
    let byte = component[i];
    if !is_plain(byte) {
        return true;
    }
    if byte == b'.' && (i == 0 || i == component.len() - 1) {
        return true;
    }
    i == 0 && is_device_stem(component)
}

/// The length of `component`'s plain encoding (before the long-name rule),
/// without allocating.
pub fn plain_encoded_len(component: &str) -> usize {
    let bytes = component.as_bytes();
    (0..bytes.len())
        .map(|i| if is_escaped_at(bytes, i) { 3 } else { 1 })
        .sum()
}

/// Whether `component` gets a hashed name.
pub fn is_hashed(component: &str) -> bool {
    plain_encoded_len(component) > MAX_PLAIN_NAME_LEN
}

#[cfg(feature = "alloc")]
pub use encoding::*;

#[cfg(feature = "alloc")]
mod encoding {
    use super::*;
    use alloc::string::String;
    use alloc::vec::Vec;
    use core::fmt::Write;

    const HEX: &[u8; 16] = b"0123456789ABCDEF";

    /// One encoded path component.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct FileName {
        /// The file or directory name.
        pub name: String,
        /// Whether the name is the hashed form, so the key must be read from
        /// the record header.
        pub hashed: bool,
    }

    /// Where a key lives, under the store's `kv` directory.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct KeyPath {
        /// The bucket directory name.
        pub bucket: FileName,
        /// The file name within the bucket.
        pub name: FileName,
    }

    impl KeyPath {
        /// Whether either component is hashed.
        pub fn hashed(&self) -> bool {
            self.bucket.hashed || self.name.hashed
        }
    }

    fn plain_encode(component: &str) -> String {
        let bytes = component.as_bytes();
        let mut out = String::with_capacity(plain_encoded_len(component));
        for i in 0..bytes.len() {
            if is_escaped_at(bytes, i) {
                out.push('%');
                out.push(HEX[usize::from(bytes[i] >> 4)] as char);
                out.push(HEX[usize::from(bytes[i] & 0x0F)] as char);
            } else {
                out.push(bytes[i] as char);
            }
        }
        out
    }

    /// Encodes one non-empty component as a file name.
    pub fn encode_component(component: &str) -> FileName {
        let plain = plain_encode(component);
        if plain.len() <= MAX_PLAIN_NAME_LEN {
            return FileName {
                name: plain,
                hashed: false,
            };
        }
        let mut name = String::with_capacity(2 + HASH_HEX_LEN + HASHED_PREFIX_LEN);
        name.push(HASH_MARK);
        // The plain encoding is ASCII, so any byte offset is a char boundary.
        name.push_str(&plain[..HASHED_PREFIX_LEN]);
        name.push(HASH_MARK);
        // The hash comes last, so the name never ends with a dot (Windows
        // strips a trailing dot). Writing into a String cannot fail.
        for byte in &crate::sha256::sha256(component.as_bytes())[..HASH_HEX_LEN / 2] {
            let _ = write!(name, "{byte:02x}");
        }
        FileName { name, hashed: true }
    }

    /// The bucket and file name of a valid key.
    pub fn key_path(key: &str) -> Result<KeyPath, KeyError> {
        validate(key)?;
        let (bucket, rest) = split(key);
        let bucket = match bucket {
            Some(segment) => encode_component(segment),
            None => FileName {
                name: String::from(ROOT_BUCKET),
                hashed: false,
            },
        };
        Ok(KeyPath {
            bucket,
            name: encode_component(rest),
        })
    }

    /// What a file name says about its key.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Decoded {
        /// The component, decoded.
        Plain(String),
        /// A hashed-shaped name. Its key, if it is one of ours, is in the
        /// record: the caller must read and verify the record and check that
        /// the key maps back to this name.
        Hashed,
        /// Not a name this codec writes (a temp file, or a stray file).
        Foreign,
    }

    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    /// Decodes one file name. Only the canonical encoding of a component
    /// decodes; anything else is [`Decoded::Foreign`].
    pub fn decode_component(name: &str) -> Decoded {
        if name.is_empty() {
            return Decoded::Foreign;
        }
        if name.starts_with(HASH_MARK) {
            return if is_hashed_shape(name) {
                Decoded::Hashed
            } else {
                Decoded::Foreign
            };
        }
        let bytes = name.as_bytes();
        let mut raw = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let (Some(hi), Some(lo)) = (
                    bytes.get(i + 1).copied().and_then(hex_value),
                    bytes.get(i + 2).copied().and_then(hex_value),
                ) else {
                    return Decoded::Foreign;
                };
                raw.push((hi << 4) | lo);
                i += 3;
            } else {
                raw.push(bytes[i]);
                i += 1;
            }
        }
        let Ok(decoded) = String::from_utf8(raw) else {
            return Decoded::Foreign;
        };
        if decoded.is_empty() || plain_encode(&decoded) != name || is_hashed(&decoded) {
            return Decoded::Foreign;
        }
        Decoded::Plain(decoded)
    }

    fn is_hashed_shape(name: &str) -> bool {
        let b = name.as_bytes();
        b.len() == 2 + HASHED_PREFIX_LEN + HASH_HEX_LEN
            && b[0] == b'~'
            && b[1 + HASHED_PREFIX_LEN] == b'~'
            // The kept prefix is plain-encoded text.
            && b[1..1 + HASHED_PREFIX_LEN].iter().all(|&c| {
                c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || matches!(c, b'_' | b'.' | b'-' | b'%' | b'A'..=b'F')
            })
            && b[2 + HASHED_PREFIX_LEN..]
                .iter()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
    }

    /// What a bucket directory and file name say about their key.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum DecodedKey {
        /// The full key.
        Key(String),
        /// A component is hashed: read the key from the record header.
        NeedsHeader,
        /// Not a key file this codec writes.
        Foreign,
    }

    /// Recovers the key stored at `kv/<bucket>/<name>`.
    pub fn decode_key(bucket: &str, name: &str) -> DecodedKey {
        let name = match decode_component(name) {
            Decoded::Plain(n) => Some(n),
            Decoded::Hashed => None,
            Decoded::Foreign => return DecodedKey::Foreign,
        };
        let bucket = if bucket == ROOT_BUCKET {
            None
        } else {
            match decode_component(bucket) {
                Decoded::Plain(b) => Some(Some(b)),
                Decoded::Hashed => Some(None),
                Decoded::Foreign => return DecodedKey::Foreign,
            }
        };
        match (bucket, name) {
            (None, Some(name)) => {
                // A root-bucket key has no `/`; a name that decodes to one
                // belongs in another bucket.
                if name.contains('/') {
                    DecodedKey::Foreign
                } else {
                    DecodedKey::Key(name)
                }
            }
            (Some(Some(bucket)), Some(name)) => {
                if bucket.contains('/') {
                    return DecodedKey::Foreign;
                }
                let mut key = bucket;
                key.push('/');
                key.push_str(&name);
                DecodedKey::Key(key)
            }
            _ => DecodedKey::NeedsHeader,
        }
    }
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::vec::Vec;
    use std::collections::BTreeSet;

    fn tricky_keys() -> Vec<String> {
        let mut keys: Vec<String> = [
            "embedded_config.json",
            "thesaurus_engineer.json",
            "usage/metrics/agent-1.json",
            "usage/executions/agent/2026-12-14.json",
            "conversations/01J.json",
            "tinyclaw:inbound:abc",
            "bus/tinyclaw/inbound/00000000000000000001-ab",
            "Mixed/Case",
            "mixed/case",
            "MIXED/CASE",
            "x",
            "_/x",
            "@/x",
            "%40/x",
            "a//b",
            "a/b/",
            ".hidden",
            "trailing.",
            "a/.dot",
            "a/..",
            "~tilde",
            "con",
            "con.json",
            "CON",
            "nul/x",
            "com1.txt",
            "console",
            "space key",
            "per%cent",
            "unicode/\u{e9}t\u{e9}",
            "emoji/\u{1F600}",
            "null\u{0}byte",
        ]
        .iter()
        .map(|s| s.to_string())
        .filter(|k| validate(k).is_ok())
        .collect();
        keys.push("long/".to_string() + &"a".repeat(300));
        keys.push("long/".to_string() + &"b".repeat(300));
        keys.push("A".repeat(250));
        keys.push(format!("{}/tail", "Z".repeat(90)));
        keys.push("k".repeat(MAX_KEY_LEN));
        // A hashed name whose kept prefix ends in a dot must still not end
        // in one.
        keys.push(format!("dots/{}.{}", "a".repeat(99), "b".repeat(200)));
        keys
    }

    #[test]
    fn validation() {
        assert_eq!(validate(""), Err(KeyError::Empty));
        assert_eq!(validate("/a"), Err(KeyError::LeadingSlash));
        assert_eq!(validate("a/"), Err(KeyError::TrailingSlash));
        assert_eq!(
            validate(&"k".repeat(MAX_KEY_LEN + 1)),
            Err(KeyError::TooLong {
                len: MAX_KEY_LEN + 1
            })
        );
        assert!(validate("a").is_ok());
        assert!(key_path("a/").is_err());
    }

    /// Every key's file names decode back to the key (through the header
    /// for hashed names), and no two of these keys share a path, even with
    /// case folded, as on APFS and NTFS. (Plain names are injective by the
    /// re-encoding check; hashed names are collision-resistant only.)
    #[test]
    fn round_trip_and_case_insensitive_injectivity() {
        let mut folded = BTreeSet::new();
        for key in tricky_keys() {
            let path = key_path(&key).unwrap();
            for part in [&path.bucket.name, &path.name.name] {
                assert!(part.len() <= 255, "{key}: {part} exceeds NAME_MAX");
                assert!(!part.starts_with('.'), "{key}: {part} starts with a dot");
                assert!(!part.ends_with('.'), "{key}: {part} ends with a dot");
                assert!(
                    part.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'_' | b'.' | b'-' | b'%' | b'~' | b'@' | b'A'..=b'F')),
                    "{key}: {part} has an unexpected byte"
                );
            }
            match decode_key(&path.bucket.name, &path.name.name) {
                DecodedKey::Key(back) => {
                    assert!(!path.hashed(), "{key}");
                    assert_eq!(back, key);
                }
                DecodedKey::NeedsHeader => assert!(path.hashed(), "{key}"),
                DecodedKey::Foreign => panic!("{key} decodes as foreign"),
            }
            let joined = format!("{}/{}", path.bucket.name, path.name.name).to_ascii_lowercase();
            assert!(folded.insert(joined.clone()), "{key} collides: {joined}");
        }
    }

    #[test]
    fn root_bucket_is_never_an_encoded_name() {
        for key in tricky_keys() {
            let path = key_path(&key).unwrap();
            if key.contains('/') {
                assert_ne!(path.bucket.name, ROOT_BUCKET, "{key}");
            } else {
                assert_eq!(path.bucket.name, ROOT_BUCKET, "{key}");
            }
        }
        // The cases that would collide without the reserved bucket.
        assert_ne!(key_path("x").unwrap(), key_path("_/x").unwrap());
        assert_ne!(key_path("x").unwrap(), key_path("@/x").unwrap());
    }

    #[test]
    fn escapes_what_the_platforms_need() {
        assert_eq!(encode_component("Ab").name, "%41b");
        assert_eq!(encode_component(".hidden").name, "%2Ehidden");
        assert_eq!(encode_component("trailing.").name, "trailing%2E");
        assert_eq!(encode_component("con").name, "%63on");
        assert_eq!(encode_component("con.json").name, "%63on.json");
        assert_eq!(encode_component("console").name, "console");
        assert_eq!(encode_component("a:b").name, "a%3Ab");
        assert_eq!(encode_component("~").name, "%7E");
        assert_eq!(encode_component("@").name, "%40");
        assert_eq!(encode_component("a/b").name, "a%2Fb");
    }

    #[test]
    fn long_components_hash_and_keep_a_readable_prefix() {
        let long = "a".repeat(300);
        let name = encode_component(&long);
        assert!(name.hashed);
        assert_eq!(name.name.len(), 2 + HASHED_PREFIX_LEN + HASH_HEX_LEN);
        assert!(name.name.starts_with('~'));
        assert!(name.name[1..].starts_with(&"a".repeat(HASHED_PREFIX_LEN)));
        assert!(name.name.as_bytes()[name.name.len() - 1].is_ascii_hexdigit());
        assert_eq!(decode_component(&name.name), Decoded::Hashed);
        // Exactly at the limit stays plain.
        let edge = "a".repeat(MAX_PLAIN_NAME_LEN);
        assert!(!encode_component(&edge).hashed);
        assert!(encode_component(&"a".repeat(MAX_PLAIN_NAME_LEN + 1)).hashed);
    }

    #[test]
    fn non_canonical_names_are_foreign() {
        for name in [
            "",
            ".tmp.1.2.3.tmp",
            "%61", // `a` escaped needlessly
            "%4",  // truncated escape
            "%zz", // not hex
            "%2e", // lower-case hex
            "A",   // upper case kept
            "con", // device name not escaped
            "a.",  // trailing dot kept
            "~short",
            "%FF", // not UTF-8
        ] {
            assert_eq!(decode_component(name), Decoded::Foreign, "{name:?}");
        }
        // A hashed shape is checked: the kept prefix must be plain-encoded
        // text and the hash lower-case hex.
        let shaped = |prefix: &str, hash: &str| alloc::format!("~{prefix}~{hash}");
        assert_eq!(
            decode_component(&shaped(
                &"a".repeat(HASHED_PREFIX_LEN),
                &"0".repeat(HASH_HEX_LEN)
            )),
            Decoded::Hashed
        );
        for bad in [
            shaped(&"Z".repeat(HASHED_PREFIX_LEN), &"0".repeat(HASH_HEX_LEN)),
            shaped(&"~".repeat(HASHED_PREFIX_LEN), &"0".repeat(HASH_HEX_LEN)),
            shaped(&"a".repeat(HASHED_PREFIX_LEN), &"F".repeat(HASH_HEX_LEN)),
            shaped(
                &"a".repeat(HASHED_PREFIX_LEN - 1),
                &"0".repeat(HASH_HEX_LEN),
            ),
        ] {
            assert_eq!(decode_component(&bad), Decoded::Foreign, "{bad}");
        }
        assert_eq!(decode_key("@", "a%2Fb"), DecodedKey::Foreign);
        assert_eq!(decode_key("a%2Fb", "c"), DecodedKey::Foreign);
        assert_eq!(
            decode_key("usage", "metrics%2Fx.json"),
            DecodedKey::Key("usage/metrics/x.json".into())
        );
    }
}
