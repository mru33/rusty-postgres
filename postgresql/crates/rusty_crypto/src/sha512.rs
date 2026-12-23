//! SHA-512 and its truncated variants SHA-384, SHA-512/256 and SHA-512/224
//! (FIPS 180-4).
//!
//! All four share the SHA-512 compression function and 128-byte block size;
//! they differ only in their initial hash values and output length.

/// SHA-512 initial hash value.
const H0_512: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

/// SHA-384 initial hash value.
const H0_384: [u64; 8] = [
    0xcbbb9d5dc1059ed8,
    0x629a292a367cd507,
    0x9159015a3070dd17,
    0x152fecd8f70e5939,
    0x67332667ffc00b31,
    0x8eb44a8768581511,
    0xdb0c2e0d64f98fa7,
    0x47b5481dbefa4fa4,
];

/// SHA-512/256 initial hash value.
const H0_512_256: [u64; 8] = [
    0x22312194fc2bf72c,
    0x9f555fa3c84c64c2,
    0x2393b86b6f53b151,
    0x963877195940eabd,
    0x96283ee2a88effe3,
    0xbe5e1e2553863992,
    0x2b0199fc2c85b8aa,
    0x0eb72ddc81c52ca2,
];

/// SHA-512/224 initial hash value.
const H0_512_224: [u64; 8] = [
    0x8c3d37c819544da2,
    0x73e1996689dcd4d6,
    0x1dfab7ae32ff9c82,
    0x679dd514582f9fcf,
    0x0f6d2b697bd44da8,
    0x77e36f7304c48942,
    0x3f9d85a86a1d36c8,
    0x1112e6ad91d692a1,
];

/// Streaming state shared by all SHA-512 variants.
#[derive(Clone)]
struct Core {
    state: [u64; 8],
    buffer: [u8; 128],
    buffered: usize,
    length: u128,
}

impl Core {
    fn new(iv: [u64; 8]) -> Self {
        Self {
            state: iv,
            buffer: [0; 128],
            buffered: 0,
            length: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u128);
        let mut rest = data;
        while !rest.is_empty() {
            let take = (128 - self.buffered).min(rest.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&rest[..take]);
            self.buffered += take;
            rest = &rest[take..];
            if self.buffered == 128 {
                compress(&mut self.state, &self.buffer);
                self.buffered = 0;
            }
        }
    }

    fn finalize(mut self) -> [u64; 8] {
        let bit_len = self.length.wrapping_mul(8);
        self.buffer[self.buffered] = 0x80;
        self.buffered += 1;
        if self.buffered > 112 {
            for b in &mut self.buffer[self.buffered..] {
                *b = 0;
            }
            compress(&mut self.state, &self.buffer);
            self.buffered = 0;
        }
        for b in &mut self.buffer[self.buffered..112] {
            *b = 0;
        }
        self.buffer[112..128].copy_from_slice(&bit_len.to_be_bytes());
        compress(&mut self.state, &self.buffer);
        self.state
    }
}

fn truncate<const N: usize>(state: &[u64; 8]) -> [u8; N] {
    let mut full = [0u8; 64];
    for (chunk, word) in full.chunks_mut(8).zip(state.iter()) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&full[..N]);
    out
}

/// Streaming SHA-512 hasher.
///
/// ```
/// use rusty_crypto::Sha512;
/// let mut h = Sha512::new();
/// h.update(b"ab").update(b"c");
/// assert_eq!(h.finalize(), Sha512::digest(b"abc"));
/// ```
#[derive(Clone)]
pub struct Sha512 {
    core: Core,
}

impl Default for Sha512 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha512 {
    /// Create a fresh hasher.
    pub fn new() -> Self {
        Self {
            core: Core::new(H0_512),
        }
    }

    /// Absorb `data`. Returns `self` so calls can be chained.
    ///
    /// The length is tracked modulo 2^128 bytes, matching the FIPS 180-4
    /// length field.
    pub fn update(&mut self, data: &[u8]) -> &mut Self {
        self.core.update(data);
        self
    }

    /// Finish hashing and return the 64-byte digest.
    pub fn finalize(self) -> [u8; 64] {
        truncate::<64>(&self.core.finalize())
    }

    /// One-shot convenience: hash `data`.
    pub fn digest(data: &[u8]) -> [u8; 64] {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }
}

/// Streaming SHA-384 hasher (SHA-512 truncated to 48 bytes).
///
/// ```
/// use rusty_crypto::Sha384;
/// assert_eq!(Sha384::digest(b"abc").len(), 48);
/// ```
#[derive(Clone)]
pub struct Sha384 {
    core: Core,
}

impl Default for Sha384 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha384 {
    /// Create a fresh hasher.
    pub fn new() -> Self {
        Self {
            core: Core::new(H0_384),
        }
    }

    /// Absorb `data`. Returns `self` so calls can be chained.
    pub fn update(&mut self, data: &[u8]) -> &mut Self {
        self.core.update(data);
        self
    }

    /// Finish hashing and return the 48-byte digest.
    pub fn finalize(self) -> [u8; 48] {
        truncate::<48>(&self.core.finalize())
    }

    /// One-shot convenience: hash `data`.
    pub fn digest(data: &[u8]) -> [u8; 48] {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }
}

/// Streaming SHA-512/256 hasher (SHA-512 truncated to 32 bytes).
#[derive(Clone)]
pub struct Sha512_256 {
    core: Core,
}

impl Default for Sha512_256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha512_256 {
    /// Create a fresh hasher.
    pub fn new() -> Self {
        Self {
            core: Core::new(H0_512_256),
        }
    }

    /// Absorb `data`. Returns `self` so calls can be chained.
    pub fn update(&mut self, data: &[u8]) -> &mut Self {
        self.core.update(data);
        self
    }

    /// Finish hashing and return the 32-byte digest.
    pub fn finalize(self) -> [u8; 32] {
        truncate::<32>(&self.core.finalize())
    }

    /// One-shot convenience: hash `data`.
    pub fn digest(data: &[u8]) -> [u8; 32] {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }
}

/// Streaming SHA-512/224 hasher (SHA-512 truncated to 28 bytes).
#[derive(Clone)]
pub struct Sha512_224 {
    core: Core,
}

impl Default for Sha512_224 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha512_224 {
    /// Create a fresh hasher.
    pub fn new() -> Self {
        Self {
            core: Core::new(H0_512_224),
        }
    }

    /// Absorb `data`. Returns `self` so calls can be chained.
    pub fn update(&mut self, data: &[u8]) -> &mut Self {
        self.core.update(data);
        self
    }

    /// Finish hashing and return the 28-byte digest.
    pub fn finalize(self) -> [u8; 28] {
        truncate::<28>(&self.core.finalize())
    }

    /// One-shot convenience: hash `data`.
    pub fn digest(data: &[u8]) -> [u8; 28] {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }
}

const K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

fn compress(state: &mut [u64; 8], block: &[u8; 128]) {
    let mut w = [0u64; 80];
    for (i, word) in w.iter_mut().take(16).enumerate() {
        let j = i * 8;
        *word = u64::from_be_bytes([
            block[j],
            block[j + 1],
            block[j + 2],
            block[j + 3],
            block[j + 4],
            block[j + 5],
            block[j + 6],
            block[j + 7],
        ]);
    }
    for i in 16..80 {
        let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
        let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for (i, &k) in K.iter().enumerate() {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let ch = (e & f) ^ (!e & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(k)
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}
