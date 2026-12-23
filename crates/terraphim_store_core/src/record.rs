//! The record format, version 1.
//!
//! Every value is stored as one record, little-endian:
//!
//! | Offset    | Size | Field                                              |
//! |-----------|------|----------------------------------------------------|
//! | 0         | 6    | magic `TPHREC`                                     |
//! | 6         | 2    | format version, 1                                  |
//! | 8         | 2    | flags; bit 0 is the cache class, any other bit is an error |
//! | 10        | 2    | key length K, at most [`crate::key::MAX_KEY_LEN`]  |
//! | 12        | 8    | payload length P, at most [`MAX_PAYLOAD_LEN`]      |
//! | 20        | K    | the key, UTF-8                                     |
//! | 20+K      | P    | the payload                                        |
//! | 20+K+P    | 4    | CRC-32C of every preceding byte                    |
//!
//! The file's length must be exactly `24 + K + P`, so a truncated or
//! extended file is detected before the checksum is computed, and the
//! checksum detects damage within. The stored key lets a reader confirm it
//! has the file it asked for.

use core::fmt;

use crate::crc32c;
use crate::key::MAX_KEY_LEN;

/// The first six bytes of every record.
pub const MAGIC: [u8; 6] = *b"TPHREC";
/// The format version this crate writes and reads.
pub const VERSION: u16 = 1;
/// Header bytes before the key.
pub const HEADER_LEN: usize = 20;
/// Checksum bytes after the payload.
pub const TRAILER_LEN: usize = 4;
/// Largest payload, 1 GiB.
pub const MAX_PAYLOAD_LEN: u64 = 1 << 30;
/// Flag: the record is a rebuildable cache entry (written without fsync).
pub const FLAG_CACHE: u16 = 1;
/// Every flag this version defines.
pub const KNOWN_FLAGS: u16 = FLAG_CACHE;

/// Why bytes are not a valid record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordError {
    /// Shorter than an empty record.
    TooShort { len: usize },
    /// The first six bytes are not [`MAGIC`].
    BadMagic,
    /// A format version this crate does not read.
    UnsupportedVersion { version: u16 },
    /// A flag this version does not define.
    UnknownFlags { flags: u16 },
    /// The key length exceeds [`MAX_KEY_LEN`].
    KeyTooLong { len: usize },
    /// The payload length exceeds [`MAX_PAYLOAD_LEN`].
    PayloadTooLarge { len: u64 },
    /// The header's lengths do not add up to the file's length.
    LengthMismatch { expected: u64, actual: u64 },
    /// The stored checksum does not match the content.
    ChecksumMismatch { stored: u32, computed: u32 },
    /// The key is not UTF-8.
    KeyNotUtf8,
    /// The record holds another key than the one asked for.
    KeyMismatch,
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordError::TooShort { len } => write!(f, "record too short ({len} bytes)"),
            RecordError::BadMagic => write!(f, "not a record (bad magic)"),
            RecordError::UnsupportedVersion { version } => {
                write!(f, "unsupported record format version {version}")
            }
            RecordError::UnknownFlags { flags } => write!(f, "unknown record flags {flags:#06x}"),
            RecordError::KeyTooLong { len } => write!(f, "record key length {len} is too long"),
            RecordError::PayloadTooLarge { len } => {
                write!(f, "record payload length {len} is too large")
            }
            RecordError::LengthMismatch { expected, actual } => write!(
                f,
                "record length mismatch: header says {expected} bytes, found {actual} (truncated or torn)"
            ),
            RecordError::ChecksumMismatch { stored, computed } => write!(
                f,
                "record checksum mismatch: stored {stored:#010x}, computed {computed:#010x}"
            ),
            RecordError::KeyNotUtf8 => write!(f, "record key is not UTF-8"),
            RecordError::KeyMismatch => write!(f, "record holds a different key"),
        }
    }
}

impl core::error::Error for RecordError {}

/// A decoded record, borrowing from the bytes it was decoded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordRef<'a> {
    /// The flags ([`FLAG_CACHE`] or none).
    pub flags: u16,
    /// The key the record was written under.
    pub key: &'a str,
    /// The payload.
    pub payload: &'a [u8],
}

impl RecordRef<'_> {
    /// Whether the record is a cache entry.
    pub fn is_cache(&self) -> bool {
        self.flags & FLAG_CACHE != 0
    }
}

/// The length of the record for a key of `key_len` bytes and a payload of
/// `payload_len` bytes.
pub fn encoded_len(key_len: usize, payload_len: u64) -> u64 {
    (HEADER_LEN + TRAILER_LEN + key_len) as u64 + payload_len
}

fn check_lengths(flags: u16, key_len: usize, payload_len: u64) -> Result<(), RecordError> {
    if flags & !KNOWN_FLAGS != 0 {
        return Err(RecordError::UnknownFlags { flags });
    }
    if key_len > MAX_KEY_LEN {
        return Err(RecordError::KeyTooLong { len: key_len });
    }
    if payload_len > MAX_PAYLOAD_LEN {
        return Err(RecordError::PayloadTooLarge { len: payload_len });
    }
    Ok(())
}

/// Decodes and verifies a whole record: magic, version, flags, lengths,
/// checksum and key encoding, in that order. Nothing is allocated.
pub fn decode(bytes: &[u8]) -> Result<RecordRef<'_>, RecordError> {
    if bytes.len() < HEADER_LEN + TRAILER_LEN {
        return Err(RecordError::TooShort { len: bytes.len() });
    }
    if bytes[0..6] != MAGIC {
        return Err(RecordError::BadMagic);
    }
    let version = u16::from_le_bytes([bytes[6], bytes[7]]);
    if version != VERSION {
        return Err(RecordError::UnsupportedVersion { version });
    }
    let flags = u16::from_le_bytes([bytes[8], bytes[9]]);
    let key_len = usize::from(u16::from_le_bytes([bytes[10], bytes[11]]));
    let mut len_bytes = [0u8; 8];
    len_bytes.copy_from_slice(&bytes[12..20]);
    let payload_len = u64::from_le_bytes(len_bytes);
    check_lengths(flags, key_len, payload_len)?;
    let expected = encoded_len(key_len, payload_len);
    let actual = bytes.len() as u64;
    if expected != actual {
        return Err(RecordError::LengthMismatch { expected, actual });
    }
    let body_end = bytes.len() - TRAILER_LEN;
    let mut stored = [0u8; 4];
    stored.copy_from_slice(&bytes[body_end..]);
    let stored = u32::from_le_bytes(stored);
    let computed = crc32c::checksum(&bytes[..body_end]);
    if stored != computed {
        return Err(RecordError::ChecksumMismatch { stored, computed });
    }
    let key = core::str::from_utf8(&bytes[HEADER_LEN..HEADER_LEN + key_len])
        .map_err(|_| RecordError::KeyNotUtf8)?;
    Ok(RecordRef {
        flags,
        key,
        payload: &bytes[HEADER_LEN + key_len..body_end],
    })
}

/// Decodes a record and checks that it holds `key`.
pub fn decode_for<'a>(bytes: &'a [u8], key: &str) -> Result<RecordRef<'a>, RecordError> {
    let record = decode(bytes)?;
    if record.key != key {
        return Err(RecordError::KeyMismatch);
    }
    Ok(record)
}

/// Encodes a record.
#[cfg(feature = "alloc")]
pub fn encode(key: &str, flags: u16, payload: &[u8]) -> Result<alloc::vec::Vec<u8>, RecordError> {
    let payload_len = payload.len() as u64;
    check_lengths(flags, key.len(), payload_len)?;
    let total = encoded_len(key.len(), payload_len) as usize;
    let mut out = alloc::vec::Vec::with_capacity(total);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    // check_lengths bounds the key at MAX_KEY_LEN (4096), so it fits in u16.
    out.extend_from_slice(&(key.len() as u16).to_le_bytes());
    out.extend_from_slice(&payload_len.to_le_bytes());
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(payload);
    let crc = crc32c::checksum(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn sample() -> Vec<u8> {
        encode("usage/metrics/a.json", 0, br#"{"n":1,"name":"x"}"#).unwrap()
    }

    #[test]
    fn round_trip() {
        let bytes = sample();
        let r = decode(&bytes).unwrap();
        assert_eq!(r.key, "usage/metrics/a.json");
        assert_eq!(r.payload, br#"{"n":1,"name":"x"}"#);
        assert!(!r.is_cache());
        assert_eq!(
            bytes.len() as u64,
            encoded_len(r.key.len(), r.payload.len() as u64)
        );
        let cache = encode("k", FLAG_CACHE, b"").unwrap();
        let r = decode(&cache).unwrap();
        assert!(r.is_cache());
        assert!(r.payload.is_empty());
        assert_eq!(decode_for(&cache, "k").unwrap().key, "k");
        assert_eq!(decode_for(&cache, "other"), Err(RecordError::KeyMismatch));
    }

    /// Every single-byte change anywhere in a record is detected.
    #[test]
    fn every_single_byte_flip_is_detected() {
        let bytes = sample();
        for i in 0..bytes.len() {
            for bit in 0..8 {
                let mut damaged = bytes.clone();
                damaged[i] ^= 1 << bit;
                assert!(
                    decode_for(&damaged, "usage/metrics/a.json").is_err(),
                    "byte {i} bit {bit}"
                );
            }
        }
    }

    /// A payload flip passes the magic, version, flag and length checks, so
    /// only the checksum catches it: the CRC is load-bearing.
    #[test]
    fn payload_damage_is_caught_by_the_checksum_alone() {
        let bytes = sample();
        let payload_start = HEADER_LEN + "usage/metrics/a.json".len();
        for i in payload_start..bytes.len() - TRAILER_LEN {
            let mut damaged = bytes.clone();
            damaged[i] ^= 0x20;
            assert!(
                matches!(decode(&damaged), Err(RecordError::ChecksumMismatch { .. })),
                "payload byte {i}"
            );
        }
    }

    #[test]
    fn truncation_and_extension_are_length_mismatches() {
        let bytes = sample();
        let full = bytes.len() as u64;
        for cut in [1usize, 4, 10] {
            let short = &bytes[..bytes.len() - cut];
            assert_eq!(
                decode(short),
                Err(RecordError::LengthMismatch {
                    expected: full,
                    actual: full - cut as u64
                })
            );
        }
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(
            decode(&long),
            Err(RecordError::LengthMismatch {
                expected: full,
                actual: full + 1
            })
        );
        // Half a record, as an in-place writer leaves it.
        assert!(matches!(
            decode(&bytes[..bytes.len() / 2]),
            Err(RecordError::LengthMismatch { .. })
        ));
        assert_eq!(decode(&bytes[..5]), Err(RecordError::TooShort { len: 5 }));
        assert_eq!(decode(&[]), Err(RecordError::TooShort { len: 0 }));
    }

    #[test]
    fn header_fields_are_checked() {
        let bytes = sample();
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert_eq!(decode(&bad), Err(RecordError::BadMagic));
        let mut bad = bytes.clone();
        bad[6] = 2;
        assert_eq!(
            decode(&bad),
            Err(RecordError::UnsupportedVersion { version: 2 })
        );
        let mut bad = bytes.clone();
        bad[8] = 0b10;
        assert_eq!(decode(&bad), Err(RecordError::UnknownFlags { flags: 2 }));
        assert_eq!(
            encode("k", 0b100, b""),
            Err(RecordError::UnknownFlags { flags: 4 })
        );
        let long_key = "k".repeat(MAX_KEY_LEN + 1);
        assert_eq!(
            encode(&long_key, 0, b""),
            Err(RecordError::KeyTooLong {
                len: MAX_KEY_LEN + 1
            })
        );
        let mut bad = bytes.clone();
        bad[12..20].copy_from_slice(&(MAX_PAYLOAD_LEN + 1).to_le_bytes());
        assert_eq!(
            decode(&bad),
            Err(RecordError::PayloadTooLarge {
                len: MAX_PAYLOAD_LEN + 1
            })
        );
    }

    #[test]
    fn a_non_utf8_key_with_a_valid_checksum_is_rejected() {
        let mut bytes = encode("ab", 0, b"p").unwrap();
        bytes[HEADER_LEN] = 0xFF;
        let end = bytes.len() - TRAILER_LEN;
        let crc = crc32c::checksum(&bytes[..end]);
        bytes[end..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(decode(&bytes), Err(RecordError::KeyNotUtf8));
    }
}
