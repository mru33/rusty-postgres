//! CPU affinity and NUMA memory placement.

use std::io;

use crate::{CInt, CVoid};

/// `CPU_SETSIZE`: the number of CPUs a [`CpuSet`] can represent.
pub const CPU_SET_SIZE: usize = 1024;

const WORDS: usize = CPU_SET_SIZE / 64;

/// `MPOL_DEFAULT`
pub const MPOL_DEFAULT: CInt = 0;
/// `MPOL_PREFERRED`
pub const MPOL_PREFERRED: CInt = 1;
/// `MPOL_BIND`
pub const MPOL_BIND: CInt = 2;
/// `MPOL_INTERLEAVE`
pub const MPOL_INTERLEAVE: CInt = 3;
/// `MPOL_LOCAL`
pub const MPOL_LOCAL: CInt = 4;
/// `MPOL_WEIGHTED_INTERLEAVE`
pub const MPOL_WEIGHTED_INTERLEAVE: CInt = 5;

/// `MPOL_MF_STRICT`
pub const MPOL_MF_STRICT: u32 = 1;
/// `MPOL_MF_MOVE`
pub const MPOL_MF_MOVE: u32 = 2;
/// `MPOL_MF_MOVE_ALL`
pub const MPOL_MF_MOVE_ALL: u32 = 4;

// The NUMA syscalls have no glibc wrappers, so they are issued directly. The
// numbers are those of the 64-bit Linux syscall tables.
#[cfg(target_arch = "x86_64")]
const SYS_MBIND: i64 = 237;
#[cfg(not(target_arch = "x86_64"))]
const SYS_MBIND: i64 = 235;
const SYS_SET_MEMPOLICY: i64 = SYS_MBIND + 1;
const SYS_GET_MEMPOLICY: i64 = SYS_MBIND + 2;

/// A `cpu_set_t`: a fixed-size bit set of CPUs.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuSet {
    bits: [u64; WORDS],
}

impl CpuSet {
    /// An empty set.
    pub fn empty() -> Self {
        Self { bits: [0; WORDS] }
    }

    /// A set with every representable CPU enabled.
    pub fn full() -> Self {
        Self {
            bits: [u64::MAX; WORDS],
        }
    }

    /// Adds `cpu` to the set.
    ///
    /// Returns `false` when `cpu` is outside `0..CPU_SET_SIZE`.
    pub fn insert(&mut self, cpu: usize) -> bool {
        if cpu >= CPU_SET_SIZE {
            return false;
        }
        self.bits[cpu / 64] |= 1 << (cpu % 64);
        true
    }

    /// Removes `cpu` from the set.
    pub fn remove(&mut self, cpu: usize) -> bool {
        if cpu >= CPU_SET_SIZE {
            return false;
        }
        self.bits[cpu / 64] &= !(1 << (cpu % 64));
        true
    }

    /// Whether `cpu` is in the set.
    pub fn contains(&self, cpu: usize) -> bool {
        cpu < CPU_SET_SIZE && self.bits[cpu / 64] & (1 << (cpu % 64)) != 0
    }

    /// Whether the set contains no CPU.
    pub fn is_empty(&self) -> bool {
        self.bits.iter().all(|word| *word == 0)
    }

    /// Number of CPUs in the set.
    pub fn count(&self) -> usize {
        self.bits
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    /// Iterates over the CPUs in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..CPU_SET_SIZE).filter(|cpu| self.contains(*cpu))
    }

    /// The set as raw bytes, as expected by the C ABI.
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: the set is a plain array of integers with no padding, so its
        // bytes are fully initialized and valid for the lifetime of self.
        unsafe {
            std::slice::from_raw_parts((self as *const Self).cast(), std::mem::size_of::<Self>())
        }
    }
}

/// A NUMA memory policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mempolicy {
    /// Use the process policy. The kernel default is [`Self::Default`], which
    /// allocates on the node running the thread.
    Default,
    /// Allocate on the node running the thread, ignoring the process policy.
    Local,
    /// Round-robin allocations across all allowed nodes.
    Interleave,
    /// Prefer `node`, falling back to other allowed nodes when it is full.
    Preferred(u32),
    /// Restrict allocations to `node`.
    Bind(u32),
}

impl Mempolicy {
    fn mode(self) -> CInt {
        match self {
            Self::Default => MPOL_DEFAULT,
            Self::Local => MPOL_LOCAL,
            Self::Interleave => MPOL_INTERLEAVE,
            Self::Preferred(_) => MPOL_PREFERRED,
            Self::Bind(_) => MPOL_BIND,
        }
    }

    fn node(self) -> Option<u32> {
        match self {
            Self::Preferred(node) | Self::Bind(node) => Some(node),
            _ => None,
        }
    }
}

mod ffi {
    use super::{CInt, CVoid, CpuSet};
    use crate::CSize;

    unsafe extern "C" {
        pub(super) fn sched_setaffinity(pid: CInt, size: CSize, mask: *const CpuSet) -> CInt;
        pub(super) fn sched_getaffinity(pid: CInt, size: CSize, mask: *mut CpuSet) -> CInt;
        pub(super) fn getcpu(cpu: *mut u32, node: *mut u32, tcache: *mut CVoid) -> CInt;
        pub(super) fn syscall(number: i64, ...) -> i64;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn nodemask(policy: Mempolicy) -> (u64, u64) {
    match policy.node() {
        Some(node) if node < 64 => (1u64 << node, 64),
        Some(_) => (0, 64),
        None => (0, 0),
    }
}

fn numa_syscall(number: i64, args: [u64; 6]) -> io::Result<i64> {
    // SAFETY: number selects a NUMA syscall of the 64-bit Linux ABI and every
    // argument is an integer or a pointer to a value that outlives the call.
    let rc = unsafe { ffi::syscall(number, args[0], args[1], args[2], args[3], args[4], args[5]) };
    if rc < 0 { Err(last_error()) } else { Ok(rc) }
}

/// Returns the CPUs the calling thread is allowed to run on.
pub fn get_affinity() -> io::Result<CpuSet> {
    let mut set = CpuSet::empty();
    // SAFETY: set is a live cpu_set_t of CPU_SET_SIZE bits, which is the size
    // reported to the kernel; pid 0 means the calling thread.
    if unsafe { ffi::sched_getaffinity(0, std::mem::size_of::<CpuSet>(), &mut set) } < 0 {
        Err(last_error())
    } else {
        Ok(set)
    }
}

/// Restricts the calling thread to the CPUs in `set`.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] for an empty set, and `EPERM` when
/// the process lacks permission to change its affinity.
pub fn set_affinity(set: &CpuSet) -> io::Result<()> {
    if set.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "affinity mask must contain at least one CPU",
        ));
    }
    // SAFETY: set is a live cpu_set_t of CPU_SET_SIZE bits; pid 0 means the
    // calling thread.
    if unsafe { ffi::sched_setaffinity(0, std::mem::size_of::<CpuSet>(), set) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Returns the CPU and NUMA node the calling thread is running on.
pub fn getcpu() -> io::Result<(u32, u32)> {
    let mut cpu = 0u32;
    let mut node = 0u32;
    // SAFETY: both out-pointers are live u32 values and the cache pointer may
    // be null; the kernel only writes through the out-pointers.
    if unsafe { ffi::getcpu(&mut cpu, &mut node, std::ptr::null_mut()) } < 0 {
        Err(last_error())
    } else {
        Ok((cpu, node))
    }
}

/// Sets the NUMA memory policy for the calling thread.
///
/// The default policy is [`Mempolicy::Default`], which allocates on the node
/// running the thread. A policy set here persists for the thread until changed.
pub fn set_mempolicy(policy: Mempolicy) -> io::Result<()> {
    let (mask, maxnode) = nodemask(policy);
    numa_syscall(
        SYS_SET_MEMPOLICY,
        [
            policy.mode() as u64,
            (&mask as *const u64) as u64,
            maxnode,
            0,
            0,
            0,
        ],
    )?;
    Ok(())
}

/// Returns the NUMA memory policy of the calling thread.
///
/// A `Bind` or `Preferred` policy reports its lowest-numbered node; multi-node
/// masks are not reconstructed.
pub fn get_mempolicy() -> io::Result<Mempolicy> {
    let mut mode = 0;
    let mut mask = 0u64;
    numa_syscall(
        SYS_GET_MEMPOLICY,
        [
            (&mut mode as *mut CInt) as u64,
            (&mut mask as *mut u64) as u64,
            64,
            0,
            0,
            0,
        ],
    )?;
    let first_node = (mask != 0).then(|| mask.trailing_zeros());
    Ok(match mode {
        MPOL_LOCAL => Mempolicy::Local,
        MPOL_INTERLEAVE => Mempolicy::Interleave,
        MPOL_PREFERRED => first_node.map_or(Mempolicy::Default, Mempolicy::Preferred),
        MPOL_BIND => first_node.map_or(Mempolicy::Default, Mempolicy::Bind),
        _ => Mempolicy::Default,
    })
}

/// Applies `policy` to the pages fully covered by `region`.
///
/// Partially covered pages at either edge are left alone, so the address
/// handed to the kernel is always page-aligned. `flags` is a combination of
/// `MPOL_MF_*`.
pub fn mbind(region: &mut [u8], policy: Mempolicy, flags: u32) -> io::Result<()> {
    if region.is_empty() {
        return Ok(());
    }
    let page = crate::page_size()?;
    let base = region.as_mut_ptr() as usize;
    let start = (base + page - 1) & !(page - 1);
    let end = (base + region.len()) & !(page - 1);
    if start >= end {
        return Ok(());
    }
    let (mask, maxnode) = nodemask(policy);
    numa_syscall(
        SYS_MBIND,
        [
            start as u64,
            (end - start) as u64,
            policy.mode() as u64,
            (&mask as *const u64) as u64,
            maxnode,
            u64::from(flags),
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_set_tracks_membership() {
        let mut set = CpuSet::empty();
        assert!(set.is_empty());
        assert!(set.insert(0));
        assert!(set.insert(63));
        assert!(set.insert(64));
        assert!(!set.insert(CPU_SET_SIZE));
        assert_eq!(set.count(), 3);
        assert!(set.contains(0) && set.contains(63) && set.contains(64));
        assert!(!set.contains(1));
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![0, 63, 64]);
        assert_eq!(set.as_bytes().len(), std::mem::size_of::<CpuSet>());
        assert!(set.remove(63));
        assert!(!set.contains(63));
        assert!(!set.remove(CPU_SET_SIZE));
        assert_eq!(set, CpuSet::empty().with(0, 64));
        assert_eq!(CpuSet::full().count(), CPU_SET_SIZE);
    }

    #[test]
    fn affinity_get_set_roundtrip() {
        let original = get_affinity().unwrap();
        assert!(!original.is_empty());
        let cpu = original.iter().next().unwrap();
        let mut single = CpuSet::empty();
        single.insert(cpu);
        match set_affinity(&single) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
            Err(err) => panic!("unexpected sched_setaffinity error: {err}"),
        }
        let observed = get_affinity().unwrap();
        assert!(observed.contains(cpu));
        set_affinity(&original).unwrap();
        assert_eq!(get_affinity().unwrap(), original);
    }

    #[test]
    fn getcpu_reports_a_valid_cpu() {
        let (cpu, node) = getcpu().unwrap();
        assert!((cpu as usize) < CPU_SET_SIZE);
        assert!(node < 1024);
    }

    #[test]
    fn default_mempolicy_is_readable() {
        let policy = get_mempolicy().unwrap();
        // The kernel default is MPOL_DEFAULT; any thread policy is acceptable.
        let _ = policy;
    }

    impl CpuSet {
        fn with(mut self, a: usize, b: usize) -> Self {
            self.insert(a);
            self.insert(b);
            self
        }
    }
}
