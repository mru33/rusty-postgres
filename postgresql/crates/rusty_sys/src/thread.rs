//! Thread creation and joining.
//!
//! `std::thread` already has a safe spawning API. These helpers centralize the
//! policy the server applies to every thread it creates: a validated name, an
//! explicit stack size, and optional CPU pinning. Joining goes through the
//! returned [`JoinHandle`], whose `join` reports a panicked child as an error
//! instead of propagating the panic into the joining thread.

use std::io;
use std::thread::{self, JoinHandle};

/// Stack size used for server threads when the caller has no better estimate.
pub const DEFAULT_STACK_SIZE: usize = 2 * 1024 * 1024;

fn validate_name(name: &str) -> io::Result<()> {
    if name.as_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "thread name contains NUL",
        ));
    }
    Ok(())
}

/// Spawns a named thread with an explicit stack size.
///
/// The kernel limits a thread name to 15 bytes; longer names are truncated by
/// the OS rather than rejected. A name containing NUL is rejected with
/// [`io::ErrorKind::InvalidInput`] because the underlying C interface is
/// NUL-terminated.
pub fn spawn<F, T>(name: &str, stack_size: usize, f: F) -> io::Result<JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    validate_name(name)?;
    thread::Builder::new()
        .name(name.to_owned())
        .stack_size(stack_size)
        .spawn(f)
}

/// Returns how many threads the process can run at once.
///
/// Falls back to one when the platform cannot report a value.
pub fn available_parallelism() -> usize {
    thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

/// Spawns a named thread that starts pinned to the CPUs in `cpus`.
///
/// The affinity is applied to the calling thread only for the duration of the
/// spawn: on Linux a new thread inherits its creator's affinity mask, so the
/// child starts on `cpus` and the caller's mask is restored before this
/// function returns. An empty set, or a kernel refusal to change affinity, is
/// reported as an error and no thread is spawned.
///
/// If restoring the caller's mask fails after the child was created, the error
/// is returned and the (already running) child is detached.
#[cfg(target_os = "linux")]
pub fn spawn_pinned<F, T>(
    name: &str,
    stack_size: usize,
    cpus: &crate::CpuSet,
    f: F,
) -> io::Result<JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    validate_name(name)?;
    if cpus.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "affinity mask must contain at least one CPU",
        ));
    }
    let original = crate::get_affinity()?;
    crate::set_affinity(cpus)?;
    let spawned = spawn(name, stack_size, f);
    // Restore the caller's mask whether or not the spawn succeeded.
    let restored = crate::set_affinity(&original);
    match spawned {
        Ok(handle) => {
            restored?;
            Ok(handle)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_runs_the_closure_under_its_name() {
        let handle = spawn("rusty-worker", 128 * 1024, || {
            let name = thread::current().name().map(str::to_owned);
            (name, 6 * 7)
        })
        .unwrap();
        let (name, value) = handle.join().unwrap();
        assert_eq!(name.as_deref(), Some("rusty-worker"));
        assert_eq!(value, 42);
    }

    #[test]
    fn a_panicking_child_is_reported_by_join() {
        let handle = spawn("rusty-panics", DEFAULT_STACK_SIZE, || panic!("boom")).unwrap();
        assert!(handle.join().is_err());
    }

    #[test]
    fn names_with_nul_are_rejected_before_spawning() {
        let err = spawn("bad\0name", DEFAULT_STACK_SIZE, || ()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn available_parallelism_is_at_least_one() {
        assert!(available_parallelism() >= 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pinned_thread_inherits_the_requested_affinity() {
        let original = crate::get_affinity().unwrap();
        let Some(cpu) = original.iter().next() else {
            return;
        };
        let mut single = crate::CpuSet::empty();
        single.insert(cpu);
        // A container may forbid changing affinity; skip in that case.
        if crate::set_affinity(&single).is_err() {
            return;
        }
        let handle = spawn_pinned("rusty-pinned", DEFAULT_STACK_SIZE, &single, || {
            crate::get_affinity()
        })
        .unwrap();
        let observed = handle.join().unwrap().unwrap();
        crate::set_affinity(&original).unwrap();
        assert_eq!(observed, single);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pinning_to_an_empty_set_is_rejected() {
        let err = spawn_pinned(
            "rusty-empty",
            DEFAULT_STACK_SIZE,
            &crate::CpuSet::empty(),
            || (),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
