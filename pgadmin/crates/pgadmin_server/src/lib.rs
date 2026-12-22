//! # `pgadmin_server`
//!
//! HTTP/JSON/UI shell for the Rusty PostgreSQL administration web app.
//!
//! The crate is `std`-only, contains no `unsafe` code and has no third-party
//! dependencies. It implements its own HTTP/1.1 server, JSON codec, router,
//! middleware chain and session store so the whole surface can be audited in
//! one place.
//!
//! ## Layers
//!
//! - [`http`]: request parsing (with hard limits), response writing and
//!   percent/query-string decoding.
//! - [`json`]: a small JSON parser and serializer with a nesting cap.
//! - [`router`]: path matching with `:params`, method matching and
//!   `404`/`405` handling.
//! - [`middleware`]: request ids, security headers, sessions and CSRF checks.
//! - [`session`]: in-memory sessions with `HttpOnly`/`SameSite=Strict` cookies.
//! - [`auth`]: the [`PasswordVerifier`] trait and a PBKDF2-HMAC-SHA256
//!   verifier backed by [`rusty_crypto`].
//! - [`cipher`]: authenticated encryption for stored profile passwords.
//! - [`ui`]: Angular-build or embedded-shell asset resolution.
//! - [`connector`]: the [`DatabaseConnector`] seam and its `rusty_client`
//!   implementation, [`PgConnector`].
//! - [`profiles`]: connection profiles behind a [`ProfileStore`] trait.
//! - [`profile_file`]: file-backed profiles with atomic JSON writes.
//! - [`app`]: the concrete [`App`] wiring the routes and middleware together.
//!
//! `App::new` uses in-memory profiles; `App::from_env` loads them from
//! `PGADMIN_PROFILES` (or `pgadmin-profiles.json` in the working directory).
//!
//! ## Running the server
//!
//! ```no_run
//! use std::net::TcpListener;
//! use std::sync::Arc;
//! use pgadmin_server::App;
//!
//! let app = Arc::new(App::new());
//! let listener = TcpListener::bind("127.0.0.1:5050").unwrap();
//! app.serve(listener).unwrap();
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod app;
pub mod assets;
pub mod auth;
pub mod cancel;
pub mod cipher;
pub mod connector;
pub mod error;
pub mod hex;
pub mod http;
pub mod json;
pub mod middleware;
pub mod profile_file;
pub mod profiles;
pub mod random;
pub mod ratelimit;
pub mod readonly;
pub mod router;
pub mod session;
#[cfg(test)]
mod tests;
pub mod ui;

pub use app::{App, AppServices, Credentials};
pub use auth::{PasswordVerifier, Pbkdf2Verifier, constant_time_eq};
pub use cancel::{CancelFlag, QueryRegistry};
pub use cipher::AeadCipher;
pub use connector::{ConnectorConfig, DatabaseConnector, PgConnector, QueryColumn, QueryResult};
pub use error::{Error, Result};
pub use http::{Method, Request, Response};
pub use profile_file::FileProfileStore;
pub use profiles::{ConnectionProfile, InMemoryProfileStore, NewProfile, ProfileStore};
pub use ratelimit::{LoginAuditLog, LoginAuditRecord, LoginRateLimiter};
pub use router::Router;
pub use session::{Session, SessionStore};
pub use ui::UiAssets;
