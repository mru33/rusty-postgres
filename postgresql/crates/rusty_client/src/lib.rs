//! # `rusty_client`
//!
//! A libpq-equivalent PostgreSQL client for Rusty PostgreSQL. It speaks the
//! v3 wire protocol over TCP or a Unix-domain socket, performs startup and
//! authentication, and offers simple and extended query execution, COPY,
//! cancellation and LISTEN/NOTIFY handling.
//!
//! The crate is `std`-only, has no third-party runtime dependencies, and
//! contains no `unsafe` code. The wire codec comes from `rusty_pgwire`; the
//! authentication cryptography (MD5, SHA-256, HMAC-SHA-256, PBKDF2, base64 and
//! SCRAM-SHA-256) is implemented in this crate.
//!
//! ## Authentication
//!
//! SCRAM-SHA-256 is the default and recommended method. MD5 is supported only
//! for compatibility with legacy servers; it offers no protection beyond
//! answering a challenge and should not be used for new deployments.
//! `SCRAM-SHA-256-PLUS` channel binding is not supported, so the client
//! always uses the plain `SCRAM-SHA-256` mechanism with the `n,,` GS2 header.
//!
//! Binary and text parameter/result formats, COPY text/CSV/binary helpers,
//! pipeline mode, URL and keyword/value DSNs, service-file configuration,
//! `.pgpass` lookup, asynchronous notification polling and streaming
//! replication (`physical` and `logical`) are also available. Bounded
//! connection pooling, transaction guards, batched execution and typed row
//! accessors are provided by [`Pool`], [`Transaction`], [`Client::batch`] and
//! [`QueryResult`].
//!
//! ## TLS
//!
//! [`SslMode`] controls the `SSLRequest` negotiation. When the server accepts
//! TLS, the connection is upgraded with `rusty_tls` before the startup packet
//! and authentication exchange. A configured `sslrootcert` enables certificate
//! validation; without one the connector uses its anonymous (unauthenticated)
//! mode, which is only appropriate on an already-trusted channel.
//! `verify-ca` and `verify-full` require a CA bundle.
//!
//! ## Example
//!
//! ```no_run
//! use rusty_client::{Client, ClientOptions, SslMode};
//!
//! let options = ClientOptions::new("postgres")
//!     .with_database("postgres")
//!     .with_sslmode(SslMode::Prefer);
//! let mut client = Client::connect(options).expect("connect");
//! let results = client.simple_query("SELECT 1").expect("query");
//! assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
//! client.close().expect("close");
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod client;
mod config;
mod copy;
mod crypto;
mod error;
mod options;
mod pool;
mod protocol;
mod replication;
mod socket;
#[cfg(test)]
mod fuzz_tests;
#[cfg(test)]
mod tests;
mod transaction;
mod value;

pub use client::{CancelToken, Client, Statement};
pub use copy::{
    BINARY_COPY_SIGNATURE, BinaryCopyResult, CopyOptions, decode_binary_copy, decode_copy_csv,
    decode_copy_text, decode_copy_text_row, encode_binary_copy, encode_copy_csv,
    encode_copy_csv_row, encode_copy_text, encode_copy_text_row,
};
pub use error::ClientError;
pub use options::{ClientOptions, RetryPolicy, SslMode};
pub use pool::{Pool, PoolStats, PooledClient};
pub use protocol::{
    Column, CopyFormat, CopyResponse, CopyResult, FunctionCall, Notice, Notification, QueryResult,
    TransactionStatus,
};
pub use replication::{
    IdentifySystem, Lsn, ReplicationClient, ReplicationMessage, ReplicationSlot,
    StandbyStatusUpdate, StreamControl, TimelineHistory,
};
pub use transaction::Transaction;
pub use value::{BinaryValue, FormatCode, Interval, Value};
