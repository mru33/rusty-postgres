//! # `rusty_dump`
//!
//! Logical backup and restore for Rusty PostgreSQL, compatible in spirit with
//! `pg_dump` and `pg_restore`.
//!
//! The crate connects with [`rusty_client`], opens a `REPEATABLE READ`
//! transaction so the catalog and the table data come from one consistent
//! snapshot, reads the catalog with SQL, and renders either plain SQL or the
//! Rusty custom archive format (see [`archive`]).
//!
//! The two binaries in this crate are `pg_dump` and `pg_restore`. Everything
//! they do is available from the library:
//!
//! ```no_run
//! use rusty_client::ClientOptions;
//! use rusty_dump::discover::Snapshot;
//!
//! let options = ClientOptions::new("postgres").with_database("postgres");
//! let client = rusty_client::Client::connect(options).expect("connect");
//! let mut snapshot = Snapshot::begin(client).expect("begin");
//! let catalog = snapshot.discover().expect("catalog");
//! assert_eq!(catalog.database.name, "postgres");
//! snapshot.finish().expect("commit");
//! ```
//!
//! The crate is `std`-only, contains no `unsafe` code and has no third-party
//! dependencies.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod archive;
pub mod catalog;
pub mod cli;
pub mod copy;
mod crc32c;
pub mod discover;
pub mod emit;
pub mod quote;
pub mod restore;

use std::fmt;

/// An error from dumping or restoring.
#[derive(Debug)]
pub enum DumpError {
    /// A failure from the PostgreSQL client.
    Client(rusty_client::ClientError),
    /// An I/O failure.
    Io(std::io::Error),
    /// A malformed archive.
    Archive(archive::ArchiveError),
    /// A catalog query returned something unexpected.
    Catalog(String),
    /// A command-line option is invalid.
    InvalidOption(String),
    /// The server or client does not support a required feature.
    Unsupported(String),
}

impl fmt::Display for DumpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "i/o error: {error}"),
            Self::Archive(error) => write!(f, "{error}"),
            Self::Catalog(message) => write!(f, "catalog error: {message}"),
            Self::InvalidOption(message) => write!(f, "invalid option: {message}"),
            Self::Unsupported(message) => write!(f, "unsupported: {message}"),
        }
    }
}

impl std::error::Error for DumpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Client(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Archive(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusty_client::ClientError> for DumpError {
    fn from(error: rusty_client::ClientError) -> Self {
        Self::Client(error)
    }
}

impl From<std::io::Error> for DumpError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<archive::ArchiveError> for DumpError {
    fn from(error: archive::ArchiveError) -> Self {
        Self::Archive(error)
    }
}
