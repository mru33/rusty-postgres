//! Deterministic malformed-input tests for the wire decoders.
//!
//! Each test feeds pseudo-random and truncated byte sequences to a decoder and
//! requires that it either rejects them with a typed error or decodes them; it
//! must never panic, overflow or allocate based on an unvalidated length. The
//! generator is a fixed-seed xorshift so failures reproduce exactly.

use std::io::Cursor;

use crate::copy::{CopyOptions, decode_binary_copy, decode_copy_csv, decode_copy_text};
use crate::protocol::{self, FunctionCall};
use crate::value::{BinaryValue, FormatCode, Value};

/// Fixed-seed xorshift64* generator.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut state = self.0;
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        self.0 = state;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() % bound as u64) as usize
        }
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64() as u8).collect()
    }

    fn pick<'a, T>(&mut self, values: &'a [T]) -> &'a T {
        &values[self.below(values.len())]
    }
}

/// Every backend message tag the decoder understands.
const BACKEND_TAGS: &[u8] = b"RSKZTDCIEN123nstVGHWdcA";

/// Type OIDs the value decoder has special cases for, plus unknown ones.
const TYPE_OIDS: &[i32] = &[
    16, 17, 20, 21, 23, 25, 700, 701, 1082, 1083, 1114, 1186, 0, -1, 999_999,
];

#[test]
fn backend_message_frames_never_panic() {
    let mut rng = Rng::new(0x5EED_0001);
    for _ in 0..4_000 {
        let tag = *rng.pick(BACKEND_TAGS);
        let len = rng.below(48);
        let payload = rng.bytes(len);
        let mut frame = vec![tag];
        frame.extend_from_slice(&(payload.len() as i32 + 4).to_be_bytes());
        frame.extend_from_slice(&payload);
        let _ = protocol::read_backend_message(&mut Cursor::new(&frame));
    }
}

#[test]
fn unknown_backend_tags_never_panic() {
    let mut rng = Rng::new(0x5EED_0002);
    for _ in 0..2_000 {
        let tag = rng.next_u64() as u8;
        if BACKEND_TAGS.contains(&tag) {
            continue;
        }
        let len = rng.below(32);
        let payload = rng.bytes(len);
        let mut frame = vec![tag];
        frame.extend_from_slice(&(payload.len() as i32 + 4).to_be_bytes());
        frame.extend_from_slice(&payload);
        let _ = protocol::read_backend_message(&mut Cursor::new(&frame));
    }
}

#[test]
fn truncated_and_oversized_frames_are_rejected() {
    // A frame that claims more bytes than it carries.
    for tag in BACKEND_TAGS {
        let mut frame = vec![*tag, 0, 0, 0, 40];
        frame.extend_from_slice(b"short");
        assert!(
            protocol::read_backend_message(&mut Cursor::new(&frame)).is_err(),
            "truncated frame with tag {tag:#04x} was accepted"
        );
    }

    // Length fields below the mandatory four bytes.
    for claimed in [0i32, 1, 2, 3, -1, i32::MIN] {
        let mut frame = vec![b'Z'];
        frame.extend_from_slice(&claimed.to_be_bytes());
        assert!(
            protocol::read_backend_message(&mut Cursor::new(&frame)).is_err(),
            "length {claimed} was accepted"
        );
    }

    // A length beyond the 1 GiB protocol cap is rejected before allocating.
    let mut frame = vec![b'D'];
    frame.extend_from_slice(&(protocol::MAX_BACKEND_MESSAGE_LEN as i32 + 1).to_be_bytes());
    assert!(protocol::read_backend_message(&mut Cursor::new(&frame)).is_err());

    // Empty input.
    assert!(protocol::read_backend_message(&mut Cursor::new(&[][..])).is_err());
    assert!(protocol::read_backend_message(&mut Cursor::new(&[b'Z'][..])).is_err());
}

#[test]
fn random_byte_streams_never_panic() {
    let mut rng = Rng::new(0x5EED_0003);
    for _ in 0..1_000 {
        let len = rng.below(96);
        let mut data = rng.bytes(len);
        // Overwrite the length field with a small value: a hostile length is
        // covered separately, and random 31-bit lengths would make the
        // decoder allocate up to the 1 GiB protocol cap.
        if data.len() >= 5 {
            let claimed = (rng.below(64) as i32 + 4).to_be_bytes();
            data[1..5].copy_from_slice(&claimed);
        }
        let _ = protocol::read_backend_message(&mut Cursor::new(&data));
    }
}

#[test]
fn function_call_parse_never_panics() {
    let mut rng = Rng::new(0x5EED_0004);
    for _ in 0..4_000 {
        let len = rng.below(64);
        let data = rng.bytes(len);
        let _ = FunctionCall::parse(&data);
    }
}

#[test]
fn value_decoders_never_panic() {
    let mut rng = Rng::new(0x5EED_0005);
    for _ in 0..6_000 {
        let oid = *rng.pick(TYPE_OIDS);
        let len = rng.below(24);
        let bytes = rng.bytes(len);
        let _ = BinaryValue::decode(oid, &bytes);
        let format = if rng.below(2) == 0 {
            FormatCode::Text
        } else {
            FormatCode::Binary
        };
        let _ = Value::decode(oid, format, &bytes);
    }
}

#[test]
fn binary_copy_decoder_never_panics() {
    let mut rng = Rng::new(0x5EED_0006);
    for _ in 0..4_000 {
        let mut data = Vec::new();
        if rng.below(2) == 0 {
            data.extend_from_slice(crate::copy::BINARY_COPY_SIGNATURE);
            data.extend_from_slice(&[0, 0, 0, 0]);
            data.extend_from_slice(&[0, 0]);
        }
        let len = rng.below(48);
        data.extend(rng.bytes(len));
        let _ = decode_binary_copy(&data);
    }
}

#[test]
fn text_and_csv_copy_decoders_never_panic() {
    let mut rng = Rng::new(0x5EED_0007);
    let alphabet = b"ab,\t\n\r\"\\N0123";
    for _ in 0..4_000 {
        let len = rng.below(48);
        let data: Vec<u8> = (0..len)
            .map(|_| *rng.pick(alphabet.as_slice()))
            .collect();
        let options = CopyOptions {
            header: rng.below(4) == 0,
            null: if rng.below(4) == 0 {
                Some("NULL".to_owned())
            } else {
                None
            },
            ..CopyOptions::default()
        };
        let _ = decode_copy_text(&data, &options);
        let _ = decode_copy_csv(&data, &options);
    }
}

#[test]
fn format_codes_reject_everything_but_text_and_binary() {
    assert!(matches!(FormatCode::from_code(0), Ok(FormatCode::Text)));
    assert!(matches!(FormatCode::from_code(1), Ok(FormatCode::Binary)));
    for code in [2i16, -1, i16::MIN, i16::MAX] {
        assert!(FormatCode::from_code(code).is_err());
    }
}
