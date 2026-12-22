//! Random token generation backed by the operating system.
//!
//! On Unix the bytes come from `/dev/urandom` (opened with [`std::fs`]). On
//! platforms without that device the code falls back to a time/address/counter
//! mix, which is **not** cryptographically secure; the deployment target for
//! the server is Linux, where the secure path is always used.

use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::hex;

static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Fills `buffer` with random bytes.
pub fn fill(buffer: &mut [u8]) {
    if let Ok(mut file) = File::open("/dev/urandom")
        && file.read_exact(buffer).is_ok()
    {
        return;
    }
    fallback_fill(buffer);
}

/// Returns `bytes` random bytes encoded as lowercase hexadecimal.
pub fn token(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    fill(&mut buffer);
    hex::encode(&buffer)
}

/// A monotonically increasing request counter, seeded with random data so ids
/// are not predictable across restarts.
pub fn request_id_counter() -> u64 {
    static SEED: AtomicU64 = AtomicU64::new(0);
    let seed = SEED.load(Ordering::Relaxed);
    if seed == 0 {
        let mut raw = [0u8; 8];
        fill(&mut raw);
        let candidate = u64::from_le_bytes(raw) | 1;
        let _ = SEED.compare_exchange(0, candidate, Ordering::Relaxed, Ordering::Relaxed);
    }
    SEED.fetch_add(1, Ordering::Relaxed)
}

fn fallback_fill(buffer: &mut [u8]) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos
        ^ FALLBACK_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
        ^ (buffer.as_ptr() as usize as u64);
    for byte in buffer.iter_mut() {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        *byte = state.wrapping_mul(0x2545_f491_4f6c_dd1d) as u8;
    }
}
