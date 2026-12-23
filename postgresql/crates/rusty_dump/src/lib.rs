//! # `rusty_dump`
//!
//! Logical backup and restore for Rusty PostgreSQL, compatible in spirit with
//! `pg_dump` and `pg_restore`.
//!
//! The crate connects with [`rusty_client`], opens a `REPEATABLE READ`
//! transaction so the catalog and the table data come from one consistent
//! snapshot, reads the catalog with SQL, and writes plain SQL, the Rusty
//! custom archive (see [`archive`]), tar, or a directory archive.
//!
//! Plain SQL and custom archives are streamed through [`stream`]: entries are
//! written as they are planned and table rows are written as they arrive, so
//! a dump never holds every table in memory. The catalog plan itself stays in
//! memory, and the client buffers one table's COPY payload at a time.
//!
//! The binaries in this crate are `pg_dump`, `pg_restore` and `pg_dumpall`.
//! Everything they do is available from the library:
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
pub mod codec;
pub mod copy;
mod crc32c;
pub mod diff;
pub mod discover;
pub mod emit;
pub mod files;
pub mod filter;
pub mod globals;
pub mod list;
pub mod quote;
pub mod restore;
pub mod stream;
pub mod tar;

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
    /// A locally produced error carrying a SQLSTATE code.
    SqlState {
        /// SQLSTATE code such as `42P01`.
        code: &'static str,
        /// Human-readable message.
        message: String,
    },
    /// Several errors collected by a restore that did not stop on the first.
    RestoreErrors(Vec<String>),
}

impl DumpError {
    /// The SQLSTATE code carried by a server error, if any.
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            Self::Client(error) => error.sqlstate(),
            Self::SqlState { code, .. } => Some(code),
            _ => None,
        }
    }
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
            Self::SqlState { code, message } => write!(f, "ERROR {code}: {message}"),
            Self::RestoreErrors(errors) => {
                write!(f, "restore completed with {} error(s):", errors.len())?;
                for error in errors {
                    write!(f, "\n  {error}")?;
                }
                Ok(())
            }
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
