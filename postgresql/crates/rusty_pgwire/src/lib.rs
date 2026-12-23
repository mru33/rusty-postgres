//! # `rusty_pgwire`
//!
//! Codec for the PostgreSQL v3 wire protocol, shared by the Rusty PostgreSQL
//! server and client library.
//!
//! The crate is `std`-only, has no third-party dependencies and contains no
//! `unsafe` code.
//!
//! ## What is here
//!
//! - [`read_startup`]: parse startup packets into a [`StartupRequest`],
//!   with a hard [`MAX_STARTUP_LEN`] bound.
//! - [`read_frontend_message`]: parse frontend messages into a
//!   [`FrontendMessage`], with a configurable length bound.
//! - Backend builders such as [`row_description`], [`data_row`],
//!   [`command_complete`] and [`error_response`].
//! - Small encoders for the messages a client sends most often:
//!   [`encode_startup`], [`encode_ssl_request`], [`encode_cancel_request`],
//!   [`encode_query`], [`encode_password`] and friends.
//!
//! ## C strings
//!
//! The protocol represents most strings as NUL-terminated C strings, so an
//! interior NUL cannot be represented. When *encoding*, this crate uses a
//! documented lossy policy: the string is truncated at its first NUL byte.
//! When *decoding*, strings must be properly terminated and valid UTF-8;
//! malformed input is rejected with [`PgWireError::Protocol`] or
//! [`PgWireError::InvalidUtf8`] instead of being silently repaired.
//!
//! ## Length limits
//!
//! Every length prefix is validated before a buffer is allocated: startup
//! packets are capped at [`MAX_STARTUP_LEN`], and frontend messages at
//! [`DEFAULT_MAX_MESSAGE_LEN`] unless a caller supplies another limit. This
//! prevents a peer from exhausting memory with a single oversized claim.
//!
//! ## Example
//!
//! ```
//! use rusty_pgwire::{FrontendMessage, encode_query, read_frontend_message};
//!
//! let bytes = encode_query("SELECT 1");
//! let mut cursor = bytes.as_slice();
//! assert_eq!(
//!     read_frontend_message(&mut cursor).unwrap(),
//!     FrontendMessage::Query("SELECT 1".to_owned())
//! );
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod backend;
mod cancel;
#[cfg(test)]
mod conformance;
mod copy;
mod error;
mod format;
mod frontend;
mod function;
mod messages;
mod pg_error;
mod startup;
mod startup_machine;
#[cfg(test)]
mod tests;
mod tracer;
mod util;
mod value;

pub use backend::*;
pub use cancel::*;
pub use copy::*;
pub use error::PgWireError;
pub use format::*;
pub use frontend::*;
pub use function::*;
pub use messages::*;
pub use pg_error::*;
pub use startup::*;
pub use startup_machine::*;
pub use tracer::*;
pub use value::*;
