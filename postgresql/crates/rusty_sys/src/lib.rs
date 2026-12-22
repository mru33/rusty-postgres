//! Raw OS access for Rusty PostgreSQL.
//!
//! This is the **only** crate in the workspace allowed to contain `unsafe`. Every
//! other crate is `#![forbid(unsafe_code)]`. All pointers crossing this boundary
//! are wrapped in safe types before they are exposed.

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

#[cfg(unix)]
mod event;
#[cfg(unix)]
mod mem;
#[cfg(unix)]
mod net;
#[cfg(unix)]
mod signal;
#[cfg(unix)]
mod time;
#[cfg(unix)]
mod unix;

#[cfg(unix)]
pub use event::*;
#[cfg(unix)]
pub use mem::*;
#[cfg(unix)]
pub use net::*;
#[cfg(unix)]
pub use signal::*;
#[cfg(unix)]
pub use time::*;
#[cfg(unix)]
pub use unix::*;

pub mod simd;

#[cfg(not(unix))]
compile_error!(
    "rusty_sys currently targets Unix only. Linux/WSL2 is the primary platform; \
     a Windows backend will be added behind the same API."
);
