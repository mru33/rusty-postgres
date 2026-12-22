//! Portable byte and word kernels.
//!
//! Every kernel has a scalar reference implementation in [`scalar`] and a
//! hardware-accelerated path selected at runtime: SSE2 (part of the x86_64
//! baseline) or AVX2 when detected on x86_64, and NEON when detected on
//! aarch64. Results are identical on every path.

/// Straightforward scalar reference implementations.
pub mod scalar {
    /// Compares two byte slices.
    pub fn bytes_equal(a: &[u8], b: &[u8]) -> bool {
        a == b
    }

    /// Returns the index of the first `needle` byte.
    pub fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
        haystack.iter().position(|&byte| byte == needle)
    }

    /// Counts the set bits in every byte.
    pub fn popcount(bytes: &[u8]) -> u64 {
        bytes.iter().map(|byte| u64::from(byte.count_ones())).sum()
    }

    /// Returns the smallest byte, or `None` for an empty slice.
    pub fn min_u8(bytes: &[u8]) -> Option<u8> {
        bytes.iter().copied().min()
    }

    /// Returns the largest byte, or `None` for an empty slice.
    pub fn max_u8(bytes: &[u8]) -> Option<u8> {
        bytes.iter().copied().max()
    }

    /// Sums `u64` values with wrapping arithmetic.
    pub fn sum_u64(values: &[u64]) -> u64 {
        values.iter().copied().fold(0, u64::wrapping_add)
    }
}

/// Whether AVX2 is available at runtime.
pub fn avx2_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Whether NEON is available at runtime.
pub fn neon_available() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        is_aarch64_feature_detected!("neon")
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        false
    }
}

/// Compares two byte slices.
pub fn bytes_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        x86::bytes_equal(a, b)
    }
    #[cfg(target_arch = "aarch64")]
    {
        aarch64::bytes_equal(a, b)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        scalar::bytes_equal(a, b)
    }
}

/// Returns the index of the first `needle` byte.
pub fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        x86::find_byte(haystack, needle)
    }
    #[cfg(target_arch = "aarch64")]
    {
        aarch64::find_byte(haystack, needle)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        scalar::find_byte(haystack, needle)
    }
}

/// Counts the set bits in every byte.
pub fn popcount(bytes: &[u8]) -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        x86::popcount(bytes)
    }
    #[cfg(target_arch = "aarch64")]
    {
        aarch64::popcount(bytes)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        scalar::popcount(bytes)
    }
}

/// Returns the smallest byte, or `None` for an empty slice.
pub fn min_u8(bytes: &[u8]) -> Option<u8> {
    #[cfg(target_arch = "x86_64")]
    {
        x86::min_u8(bytes)
    }
    #[cfg(target_arch = "aarch64")]
    {
        aarch64::min_u8(bytes)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        scalar::min_u8(bytes)
    }
}

/// Returns the largest byte, or `None` for an empty slice.
pub fn max_u8(bytes: &[u8]) -> Option<u8> {
    #[cfg(target_arch = "x86_64")]
    {
        x86::max_u8(bytes)
    }
    #[cfg(target_arch = "aarch64")]
    {
        aarch64::max_u8(bytes)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        scalar::max_u8(bytes)
    }
}

/// Sums `u64` values with wrapping arithmetic.
pub fn sum_u64(values: &[u64]) -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        x86::sum_u64(values)
    }
    #[cfg(target_arch = "aarch64")]
    {
        aarch64::sum_u64(values)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        scalar::sum_u64(values)
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use core::arch::x86_64::*;

    pub(super) fn bytes_equal(a: &[u8], b: &[u8]) -> bool {
        if super::avx2_available() {
            // SAFETY: runtime detection confirmed that the CPU supports AVX2.
            unsafe { bytes_equal_avx2(a, b) }
        } else {
            bytes_equal_sse2(a, b)
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn bytes_equal_avx2(a: &[u8], b: &[u8]) -> bool {
        // SAFETY: the caller checked AVX2 support at runtime and both slices
        // have the same length, so every 32-byte load stays in bounds.
        unsafe {
            let mut i = 0;
            while i + 32 <= a.len() {
                let va = _mm256_loadu_si256(a.as_ptr().add(i).cast());
                let vb = _mm256_loadu_si256(b.as_ptr().add(i).cast());
                if _mm256_movemask_epi8(_mm256_cmpeq_epi8(va, vb)) != -1 {
                    return false;
                }
                i += 32;
            }
            a[i..] == b[i..]
        }
    }

    fn bytes_equal_sse2(a: &[u8], b: &[u8]) -> bool {
        // SAFETY: SSE2 is part of the x86_64 baseline, and every 16-byte load is
        // bounded by a.len(), which equals b.len().
        unsafe {
            let mut i = 0;
            while i + 16 <= a.len() {
                let va = _mm_loadu_si128(a.as_ptr().add(i).cast());
                let vb = _mm_loadu_si128(b.as_ptr().add(i).cast());
                if _mm_movemask_epi8(_mm_cmpeq_epi8(va, vb)) != 0xFFFF {
                    return false;
                }
                i += 16;
            }
            a[i..] == b[i..]
        }
    }

    pub(super) fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
        if super::avx2_available() {
            // SAFETY: runtime detection confirmed that the CPU supports AVX2.
            unsafe { find_byte_avx2(haystack, needle) }
        } else {
            find_byte_sse2(haystack, needle)
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn find_byte_avx2(haystack: &[u8], needle: u8) -> Option<usize> {
        // SAFETY: the caller checked AVX2 support at runtime; every 32-byte load
        // stays in bounds of haystack.
        unsafe {
            let needle_vec = _mm256_set1_epi8(needle as i8);
            let mut i = 0;
            while i + 32 <= haystack.len() {
                let chunk = _mm256_loadu_si256(haystack.as_ptr().add(i).cast());
                let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, needle_vec));
                if mask != 0 {
                    return Some(i + (mask as u32).trailing_zeros() as usize);
                }
                i += 32;
            }
            haystack[i..]
                .iter()
                .position(|&byte| byte == needle)
                .map(|offset| i + offset)
        }
    }

    fn find_byte_sse2(haystack: &[u8], needle: u8) -> Option<usize> {
        // SAFETY: SSE2 is part of the x86_64 baseline and every 16-byte load is
        // bounded by haystack.len().
        unsafe {
            let needle_vec = _mm_set1_epi8(needle as i8);
            let mut i = 0;
            while i + 16 <= haystack.len() {
                let chunk = _mm_loadu_si128(haystack.as_ptr().add(i).cast());
                let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, needle_vec));
                if mask != 0 {
                    return Some(i + (mask as u32).trailing_zeros() as usize);
                }
                i += 16;
            }
            haystack[i..]
                .iter()
                .position(|&byte| byte == needle)
                .map(|offset| i + offset)
        }
    }

    pub(super) fn popcount(bytes: &[u8]) -> u64 {
        if super::avx2_available() {
            // SAFETY: runtime detection confirmed that the CPU supports AVX2.
            unsafe { popcount_avx2(bytes) }
        } else {
            popcount_sse2(bytes)
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn popcount_avx2(bytes: &[u8]) -> u64 {
        // SAFETY: the caller checked AVX2 support at runtime; every 32-byte load
        // stays in bounds of bytes.
        unsafe {
            let low = _mm256_set1_epi8(0x55);
            let two = _mm256_set1_epi8(0x33);
            let four = _mm256_set1_epi8(0x0F);
            let zero = _mm256_setzero_si256();
            let mut total = _mm256_setzero_si256();
            let mut i = 0;
            while i + 32 <= bytes.len() {
                let mut x = _mm256_loadu_si256(bytes.as_ptr().add(i).cast());
                x = _mm256_sub_epi8(x, _mm256_and_si256(_mm256_srli_epi16(x, 1), low));
                x = _mm256_add_epi8(
                    _mm256_and_si256(x, two),
                    _mm256_and_si256(_mm256_srli_epi16(x, 2), two),
                );
                x = _mm256_and_si256(_mm256_add_epi8(x, _mm256_srli_epi16(x, 4)), four);
                total = _mm256_add_epi64(total, _mm256_sad_epu8(x, zero));
                i += 32;
            }
            let mut count = reduce_sum_u64_256(total);
            for &byte in &bytes[i..] {
                count += u64::from(byte.count_ones());
            }
            count
        }
    }

    fn popcount_sse2(bytes: &[u8]) -> u64 {
        // SAFETY: SSE2 is part of the x86_64 baseline and every 16-byte load is
        // bounded by bytes.len().
        unsafe {
            let low = _mm_set1_epi8(0x55);
            let two = _mm_set1_epi8(0x33);
            let four = _mm_set1_epi8(0x0F);
            let zero = _mm_setzero_si128();
            let mut total = _mm_setzero_si128();
            let mut i = 0;
            while i + 16 <= bytes.len() {
                let mut x = _mm_loadu_si128(bytes.as_ptr().add(i).cast());
                x = _mm_sub_epi8(x, _mm_and_si128(_mm_srli_epi16(x, 1), low));
                x = _mm_add_epi8(
                    _mm_and_si128(x, two),
                    _mm_and_si128(_mm_srli_epi16(x, 2), two),
                );
                x = _mm_and_si128(_mm_add_epi8(x, _mm_srli_epi16(x, 4)), four);
                total = _mm_add_epi64(total, _mm_sad_epu8(x, zero));
                i += 16;
            }
            let mut count = reduce_sum_u64_128(total);
            for &byte in &bytes[i..] {
                count += u64::from(byte.count_ones());
            }
            count
        }
    }

    pub(super) fn min_u8(bytes: &[u8]) -> Option<u8> {
        if bytes.is_empty() {
            return None;
        }
        if super::avx2_available() {
            // SAFETY: runtime detection confirmed AVX2 and the slice is non-empty.
            Some(unsafe { min_u8_avx2(bytes) })
        } else {
            Some(min_u8_sse2(bytes))
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn min_u8_avx2(bytes: &[u8]) -> u8 {
        // SAFETY: the caller checked AVX2 support at runtime and the slice is
        // non-empty; every 32-byte load stays in bounds.
        unsafe {
            let mut acc = _mm256_set1_epi8(-1);
            let mut i = 0;
            while i + 32 <= bytes.len() {
                acc = _mm256_min_epu8(acc, _mm256_loadu_si256(bytes.as_ptr().add(i).cast()));
                i += 32;
            }
            let mut lanes = [0u8; 32];
            _mm256_storeu_si256(lanes.as_mut_ptr().cast(), acc);
            let mut min = lanes.iter().copied().min().unwrap_or(u8::MAX);
            for &byte in &bytes[i..] {
                min = min.min(byte);
            }
            min
        }
    }

    fn min_u8_sse2(bytes: &[u8]) -> u8 {
        // SAFETY: SSE2 is part of the x86_64 baseline, the slice is non-empty,
        // and every 16-byte load stays in bounds.
        unsafe {
            let mut acc = _mm_set1_epi8(-1);
            let mut i = 0;
            while i + 16 <= bytes.len() {
                acc = _mm_min_epu8(acc, _mm_loadu_si128(bytes.as_ptr().add(i).cast()));
                i += 16;
            }
            let mut lanes = [0u8; 16];
            _mm_storeu_si128(lanes.as_mut_ptr().cast(), acc);
            let mut min = lanes.iter().copied().min().unwrap_or(u8::MAX);
            for &byte in &bytes[i..] {
                min = min.min(byte);
            }
            min
        }
    }

    pub(super) fn max_u8(bytes: &[u8]) -> Option<u8> {
        if bytes.is_empty() {
            return None;
        }
        if super::avx2_available() {
            // SAFETY: runtime detection confirmed AVX2 and the slice is non-empty.
            Some(unsafe { max_u8_avx2(bytes) })
        } else {
            Some(max_u8_sse2(bytes))
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn max_u8_avx2(bytes: &[u8]) -> u8 {
        // SAFETY: the caller checked AVX2 support at runtime and the slice is
        // non-empty; every 32-byte load stays in bounds.
        unsafe {
            let mut acc = _mm256_setzero_si256();
            let mut i = 0;
            while i + 32 <= bytes.len() {
                acc = _mm256_max_epu8(acc, _mm256_loadu_si256(bytes.as_ptr().add(i).cast()));
                i += 32;
            }
            let mut lanes = [0u8; 32];
            _mm256_storeu_si256(lanes.as_mut_ptr().cast(), acc);
            let mut max = lanes.iter().copied().max().unwrap_or(0);
            for &byte in &bytes[i..] {
                max = max.max(byte);
            }
            max
        }
    }

    fn max_u8_sse2(bytes: &[u8]) -> u8 {
        // SAFETY: SSE2 is part of the x86_64 baseline, the slice is non-empty,
        // and every 16-byte load stays in bounds.
        unsafe {
            let mut acc = _mm_setzero_si128();
            let mut i = 0;
            while i + 16 <= bytes.len() {
                acc = _mm_max_epu8(acc, _mm_loadu_si128(bytes.as_ptr().add(i).cast()));
                i += 16;
            }
            let mut lanes = [0u8; 16];
            _mm_storeu_si128(lanes.as_mut_ptr().cast(), acc);
            let mut max = lanes.iter().copied().max().unwrap_or(0);
            for &byte in &bytes[i..] {
                max = max.max(byte);
            }
            max
        }
    }

    pub(super) fn sum_u64(values: &[u64]) -> u64 {
        if super::avx2_available() {
            // SAFETY: runtime detection confirmed that the CPU supports AVX2.
            unsafe { sum_u64_avx2(values) }
        } else {
            sum_u64_sse2(values)
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn sum_u64_avx2(values: &[u64]) -> u64 {
        // SAFETY: the caller checked AVX2 support at runtime; every 32-byte load
        // stays in bounds of values.
        unsafe {
            let mut acc = _mm256_setzero_si256();
            let mut i = 0;
            while i + 4 <= values.len() {
                acc = _mm256_add_epi64(acc, _mm256_loadu_si256(values.as_ptr().add(i).cast()));
                i += 4;
            }
            let mut total = reduce_sum_u64_256(acc);
            for &value in &values[i..] {
                total = total.wrapping_add(value);
            }
            total
        }
    }

    fn sum_u64_sse2(values: &[u64]) -> u64 {
        // SAFETY: SSE2 is part of the x86_64 baseline and every 16-byte load is
        // bounded by values.len().
        unsafe {
            let mut acc = _mm_setzero_si128();
            let mut i = 0;
            while i + 2 <= values.len() {
                acc = _mm_add_epi64(acc, _mm_loadu_si128(values.as_ptr().add(i).cast()));
                i += 2;
            }
            let mut total = reduce_sum_u64_128(acc);
            for &value in &values[i..] {
                total = total.wrapping_add(value);
            }
            total
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn reduce_sum_u64_256(value: __m256i) -> u64 {
        let low = _mm256_castsi256_si128(value);
        let high = _mm256_extracti128_si256(value, 1);
        reduce_sum_u64_128(_mm_add_epi64(low, high))
    }

    fn reduce_sum_u64_128(value: __m128i) -> u64 {
        // SAFETY: unpacking and extracting lanes stays within the 128-bit value.
        unsafe {
            let high = _mm_unpackhi_epi64(value, value);
            let low_u64 = _mm_cvtsi128_si64(value) as u64;
            let high_u64 = _mm_cvtsi128_si64(high) as u64;
            low_u64.wrapping_add(high_u64)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn pattern(len: usize) -> Vec<u8> {
            (0..len).map(|i| ((i * 37 + 11) % 251) as u8).collect()
        }

        #[test]
        fn sse2_paths_match_scalar() {
            let data = pattern(1031);
            let mut altered = data.clone();
            altered[500] ^= 1;
            assert!(bytes_equal_sse2(&data, &data));
            assert!(!bytes_equal_sse2(&data, &altered));

            let needle = data[777];
            assert_eq!(
                find_byte_sse2(&data, needle),
                super::super::scalar::find_byte(&data, needle)
            );
            assert_eq!(popcount_sse2(&data), super::super::scalar::popcount(&data));
            assert_eq!(
                min_u8_sse2(&data),
                super::super::scalar::min_u8(&data).unwrap()
            );
            assert_eq!(
                max_u8_sse2(&data),
                super::super::scalar::max_u8(&data).unwrap()
            );
            let values = [3u64, 5, 7, 11, 13];
            assert_eq!(
                sum_u64_sse2(&values),
                super::super::scalar::sum_u64(&values)
            );
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(unused_unsafe)]
mod aarch64 {
    use core::arch::aarch64::*;

    pub(super) fn bytes_equal(a: &[u8], b: &[u8]) -> bool {
        if super::neon_available() {
            // SAFETY: runtime detection confirmed that the CPU supports NEON.
            unsafe { bytes_equal_neon(a, b) }
        } else {
            super::scalar::bytes_equal(a, b)
        }
    }

    unsafe fn bytes_equal_neon(a: &[u8], b: &[u8]) -> bool {
        // SAFETY: the caller checked NEON support at runtime and both slices have
        // the same length, so every 16-byte load stays in bounds.
        unsafe {
            let mut i = 0;
            while i + 16 <= a.len() {
                let va = vld1q_u8(a.as_ptr().add(i));
                let vb = vld1q_u8(b.as_ptr().add(i));
                if vminvq_u8(vceqq_u8(va, vb)) != 0xFF {
                    return false;
                }
                i += 16;
            }
            a[i..] == b[i..]
        }
    }

    pub(super) fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
        if super::neon_available() {
            // SAFETY: runtime detection confirmed that the CPU supports NEON.
            unsafe { find_byte_neon(haystack, needle) }
        } else {
            super::scalar::find_byte(haystack, needle)
        }
    }

    unsafe fn find_byte_neon(haystack: &[u8], needle: u8) -> Option<usize> {
        // SAFETY: the caller checked NEON support at runtime; every 16-byte load
        // stays in bounds of haystack.
        unsafe {
            let needle_vec = vdupq_n_u8(needle);
            let mut i = 0;
            while i + 16 <= haystack.len() {
                let mut lanes = [0u8; 16];
                let chunk = vld1q_u8(haystack.as_ptr().add(i));
                vst1q_u8(lanes.as_mut_ptr(), vceqq_u8(chunk, needle_vec));
                if let Some(offset) = lanes.iter().position(|&lane| lane != 0) {
                    return Some(i + offset);
                }
                i += 16;
            }
            haystack[i..]
                .iter()
                .position(|&byte| byte == needle)
                .map(|offset| i + offset)
        }
    }

    pub(super) fn popcount(bytes: &[u8]) -> u64 {
        if super::neon_available() {
            // SAFETY: runtime detection confirmed that the CPU supports NEON.
            unsafe { popcount_neon(bytes) }
        } else {
            super::scalar::popcount(bytes)
        }
    }

    unsafe fn popcount_neon(bytes: &[u8]) -> u64 {
        // SAFETY: the caller checked NEON support at runtime; every 16-byte load
        // stays in bounds of bytes.
        unsafe {
            let mut total = 0u64;
            let mut i = 0;
            while i + 16 <= bytes.len() {
                let mut lanes = [0u8; 16];
                let chunk = vld1q_u8(bytes.as_ptr().add(i));
                vst1q_u8(lanes.as_mut_ptr(), vcntq_u8(chunk));
                total += lanes.iter().map(|&count| u64::from(count)).sum::<u64>();
                i += 16;
            }
            for &byte in &bytes[i..] {
                total += u64::from(byte.count_ones());
            }
            total
        }
    }

    pub(super) fn min_u8(bytes: &[u8]) -> Option<u8> {
        if bytes.is_empty() {
            return None;
        }
        if super::neon_available() {
            // SAFETY: runtime detection confirmed NEON and the slice is non-empty.
            Some(unsafe { min_u8_neon(bytes) })
        } else {
            super::scalar::min_u8(bytes)
        }
    }

    unsafe fn min_u8_neon(bytes: &[u8]) -> u8 {
        // SAFETY: the caller checked NEON support at runtime; every load stays in
        // bounds of the non-empty slice.
        unsafe {
            let mut acc = vdupq_n_u8(u8::MAX);
            let mut i = 0;
            while i + 16 <= bytes.len() {
                acc = vminq_u8(acc, vld1q_u8(bytes.as_ptr().add(i)));
                i += 16;
            }
            let mut lanes = [0u8; 16];
            vst1q_u8(lanes.as_mut_ptr(), acc);
            let mut min = lanes.iter().copied().min().unwrap_or(u8::MAX);
            for &byte in &bytes[i..] {
                min = min.min(byte);
            }
            min
        }
    }

    pub(super) fn max_u8(bytes: &[u8]) -> Option<u8> {
        if bytes.is_empty() {
            return None;
        }
        if super::neon_available() {
            // SAFETY: runtime detection confirmed NEON and the slice is non-empty.
            Some(unsafe { max_u8_neon(bytes) })
        } else {
            super::scalar::max_u8(bytes)
        }
    }

    unsafe fn max_u8_neon(bytes: &[u8]) -> u8 {
        // SAFETY: the caller checked NEON support at runtime; every load stays in
        // bounds of the non-empty slice.
        unsafe {
            let mut acc = vdupq_n_u8(0);
            let mut i = 0;
            while i + 16 <= bytes.len() {
                acc = vmaxq_u8(acc, vld1q_u8(bytes.as_ptr().add(i)));
                i += 16;
            }
            let mut lanes = [0u8; 16];
            vst1q_u8(lanes.as_mut_ptr(), acc);
            let mut max = lanes.iter().copied().max().unwrap_or(0);
            for &byte in &bytes[i..] {
                max = max.max(byte);
            }
            max
        }
    }

    pub(super) fn sum_u64(values: &[u64]) -> u64 {
        if super::neon_available() {
            // SAFETY: runtime detection confirmed that the CPU supports NEON.
            unsafe { sum_u64_neon(values) }
        } else {
            super::scalar::sum_u64(values)
        }
    }

    unsafe fn sum_u64_neon(values: &[u64]) -> u64 {
        // SAFETY: the caller checked NEON support at runtime; every 16-byte load
        // stays in bounds of values.
        unsafe {
            let mut acc = vdupq_n_u64(0);
            let mut i = 0;
            while i + 2 <= values.len() {
                acc = vaddq_u64(acc, vld1q_u64(values.as_ptr().add(i)));
                i += 2;
            }
            let mut lanes = [0u64; 2];
            vst1q_u64(lanes.as_mut_ptr(), acc);
            let mut total = lanes[0].wrapping_add(lanes[1]);
            for &value in &values[i..] {
                total = total.wrapping_add(value);
            }
            total
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn byte(&mut self) -> u8 {
            (self.next() >> 33) as u8
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() as usize) % bound
        }
    }

    fn random_bytes(rng: &mut XorShift, len: usize) -> Vec<u8> {
        (0..len).map(|_| rng.byte()).collect()
    }

    #[test]
    fn bytes_equal_matches_scalar() {
        let mut rng = XorShift(0x1234_5678_9abc_def1);
        for len in 0..300 {
            let a = random_bytes(&mut rng, len);
            let b = a.clone();
            assert_eq!(bytes_equal(&a, &b), scalar::bytes_equal(&a, &b));
            assert!(bytes_equal(&a, &b));
            if len > 0 {
                let mut c = a.clone();
                let index = rng.below(len);
                c[index] ^= 0x80;
                assert!(!bytes_equal(&a, &c));
            }
            let shorter = &a[..len / 2];
            assert!(len == 0 || !bytes_equal(&a, shorter));
        }
    }

    #[test]
    fn find_byte_matches_scalar() {
        let mut rng = XorShift(0xdead_beef_cafe_babe);
        for len in 0..300 {
            let haystack = random_bytes(&mut rng, len);
            let needle = rng.byte();
            assert_eq!(
                find_byte(&haystack, needle),
                scalar::find_byte(&haystack, needle)
            );
            if len > 0 {
                let index = rng.below(len);
                let mut with_needle = haystack.clone();
                with_needle[index] = needle;
                assert_eq!(
                    find_byte(&with_needle, needle),
                    scalar::find_byte(&with_needle, needle)
                );
                assert!(find_byte(&with_needle, needle).is_some());
            }
        }
        assert_eq!(find_byte(&[], 0), None);
    }

    #[test]
    fn popcount_matches_scalar() {
        let mut rng = XorShift(0x0f0f_1234_5678_abcd);
        for len in 0..300 {
            let bytes = random_bytes(&mut rng, len);
            assert_eq!(popcount(&bytes), scalar::popcount(&bytes));
        }
        assert_eq!(popcount(&[0xFF; 64]), 64 * 8);
        assert_eq!(popcount(&[0; 64]), 0);
    }

    #[test]
    fn min_max_match_scalar() {
        let mut rng = XorShift(0xfeed_face_0001_2345);
        for len in 0..300 {
            let bytes = random_bytes(&mut rng, len);
            assert_eq!(min_u8(&bytes), scalar::min_u8(&bytes));
            assert_eq!(max_u8(&bytes), scalar::max_u8(&bytes));
        }
        assert_eq!(min_u8(&[]), None);
        assert_eq!(max_u8(&[]), None);
        assert_eq!(min_u8(&[9, 3, 7]), Some(3));
        assert_eq!(max_u8(&[9, 3, 7]), Some(9));
    }

    #[test]
    fn sum_u64_matches_scalar() {
        let mut rng = XorShift(0xabcd_ef01_2345_6789);
        for len in 0..64 {
            let values: Vec<u64> = (0..len).map(|_| rng.next()).collect();
            assert_eq!(sum_u64(&values), scalar::sum_u64(&values));
        }
        let maxed = [u64::MAX, 1, u64::MAX];
        assert_eq!(sum_u64(&maxed), scalar::sum_u64(&maxed));
    }

    #[test]
    fn runtime_detection_does_not_panic() {
        let _ = avx2_available();
        let _ = neon_available();
    }
}
