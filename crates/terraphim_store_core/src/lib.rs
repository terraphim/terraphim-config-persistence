//! The `no_std` core of the Terraphim plain-file store (ADR-3756 revision 2,
//! terraphim-ai#3756 comment 134090).
//!
//! It holds what does not need an operating system:
//!
//! - [`key`]: key validation and the key-to-file-name codec (injective for
//!   names up to 200 encoded bytes, collision-resistant beyond);
//! - [`record`]: the versioned record format, with length framing and a
//!   CRC-32C trailer, so a torn, truncated or damaged file is detected
//!   before its payload is parsed;
//! - [`crc32c`], [`sha256`] and [`fnv`]: the record checksum, the long-name
//!   hash and a small key hash, with no dependencies;
//! - [`selection`]: the keys of the role selection's field files.
//!
//! Without the `alloc` feature the crate validates keys, decodes records in
//! place and computes checksums. Encoding (records, file names, keys from
//! file names) needs `alloc`, which is on by default. The file I/O is in the
//! `terraphim_store` crate.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(test)]
extern crate std;

// Planted negative for scripts/no-std-check.sh: under this cfg the crate
// needs std, so the bare-metal build must fail.
#[cfg(terraphim_store_core_plant_std)]
extern crate std;
#[cfg(terraphim_store_core_plant_std)]
pub use std::fs::File as PlantedStdDependency;

pub mod crc32c;
pub mod fnv;
pub mod key;
pub mod record;
pub mod selection;
pub mod sha256;

pub use key::KeyError;
pub use record::{RecordError, RecordRef};
