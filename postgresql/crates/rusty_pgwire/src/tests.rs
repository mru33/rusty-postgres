//! Cross-module robustness tests: arbitrary input must never panic.

use crate::{
    PasswordMode, encode_query, encode_startup, read_frontend_message, read_frontend_message_with,
    read_startup_with_max,
};

/// A tiny deterministic xorshift generator so the fuzz-ish tests are
/// reproducible without a dependency.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn byte(&mut self) -> u8 {
        self.next_u64() as u8
    }
}

#[test]
fn random_input_never_panics() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..5_000 {
        let len = (rng.next_u64() % 96) as usize;
        let mut bytes = Vec::with_capacity(len);
        for _ in 0..len {
            bytes.push(rng.byte());
        }

        let _ = read_startup_with_max(&mut bytes.as_slice(), 256);
        let _ = read_frontend_message_with(&mut bytes.as_slice(), 256, PasswordMode::Password);
        let _ = read_frontend_message_with(&mut bytes.as_slice(), 256, PasswordMode::SaslInitial);
        let _ = read_frontend_message_with(&mut bytes.as_slice(), 256, PasswordMode::SaslResponse);
    }
}

#[test]
fn mutated_valid_messages_never_panic() {
    let mut rng = Rng(0xdead_beef_cafe_babe);
    let startup = encode_startup(&[("user", "alice"), ("database", "test")]);
    let query = encode_query("SELECT * FROM t WHERE id = 1");
    for _ in 0..2_000 {
        for base in [&startup, &query] {
            let mut bytes = base.clone();
            let flips = 1 + (rng.next_u64() % 4) as usize;
            for _ in 0..flips {
                let index = (rng.next_u64() as usize) % bytes.len();
                bytes[index] = rng.byte();
            }
            let _ = read_startup_with_max(&mut bytes.as_slice(), 256);
            let _ = read_frontend_message(&mut bytes.as_slice());
        }
    }
}
