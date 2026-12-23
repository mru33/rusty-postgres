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
mod thread;
#[cfg(unix)]
mod time;
#[cfg(unix)]
mod unix;

#[cfg(target_os = "linux")]
mod alloc;
#[cfg(target_os = "linux")]
mod cpu;
#[cfg(target_os = "linux")]
mod dir;
#[cfg(target_os = "linux")]
mod fs;
#[cfg(target_os = "linux")]
mod io_uring;
#[cfg(target_os = "linux")]
mod locale;
#[cfg(target_os = "linux")]
mod proc;
#[cfg(target_os = "linux")]
mod process;
#[cfg(target_os = "linux")]
mod timerfd;
#[cfg(target_os = "linux")]
mod transfer;

#[cfg(unix)]
pub use event::*;
#[cfg(unix)]
pub use mem::*;
#[cfg(unix)]
pub use net::*;
#[cfg(unix)]
pub use signal::*;
#[cfg(unix)]
pub use thread::*;
#[cfg(unix)]
pub use time::*;
#[cfg(unix)]
pub use unix::*;

#[cfg(target_os = "linux")]
pub use alloc::*;
#[cfg(target_os = "linux")]
pub use cpu::*;
#[cfg(target_os = "linux")]
pub use dir::*;
#[cfg(target_os = "linux")]
pub use fs::*;
#[cfg(target_os = "linux")]
pub use io_uring::*;
#[cfg(target_os = "linux")]
pub use locale::*;
#[cfg(target_os = "linux")]
pub use proc::*;
#[cfg(target_os = "linux")]
pub use process::*;
#[cfg(target_os = "linux")]
pub use timerfd::*;
#[cfg(target_os = "linux")]
pub use transfer::*;

pub mod simd;

#[cfg(not(unix))]
compile_error!(
    "rusty_sys currently targets Unix only. Linux/WSL2 is the primary platform; \
     a Windows backend will be added behind the same API."
);
