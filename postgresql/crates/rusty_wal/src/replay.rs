//! Pure record replay over a byte slice.
//!
//! [`replay`] never touches the filesystem.  It parses records until the input
//! ends, a record is incomplete (a torn tail), or a record fails validation.
//! A failure is only accepted as a torn tail when no later offset contains a
//! valid record; otherwise the corruption is in the middle of the log and is
//! reported as [`WalError::Corrupt`].

use crate::compression::{NO_COMPRESSION, WalCodec};
use crate::error::WalError;
use crate::lsn::Lsn;
use crate::record::WalRecord;

/// How the input ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TailState {
    /// The input ended exactly after a valid record.
    Clean,
    /// An incomplete or invalid record was discarded at the end.
    Torn {
        /// Offset of the first byte that was not part of a valid record.
        valid_end: usize,
    },
}

/// Pure replay result.
pub fn replay(bytes: &[u8]) -> Result<(Vec<WalRecord>, TailState), WalError> {
    replay_with_codec(bytes, &NO_COMPRESSION)
}

/// Pure replay result using `codec` to decode compressed records.
pub fn replay_with_codec(
    bytes: &[u8],
    codec: &dyn WalCodec,
) -> Result<(Vec<WalRecord>, TailState), WalError> {
    let scan = scan_bytes(bytes, Lsn::ZERO, codec);
    match scan.end {
        ScanEnd::Clean => Ok((scan.records, TailState::Clean)),
        ScanEnd::Torn => Ok((
            scan.records,
            TailState::Torn {
                valid_end: scan.valid_end,
            },
        )),
        ScanEnd::Corrupt { at } => Err(WalError::corrupt(format!(
            "invalid record at offset {at} with a later valid record"
        ))),
    }
}

/// Internal scan classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScanEnd {
    /// Input ended at a record boundary.
    Clean,
    /// The tail was incomplete or invalid with nothing valid after it.
    Torn,
    /// A record was invalid but a later record parsed, so this is mid-log
    /// corruption rather than a torn tail.
    Corrupt { at: usize },
}

/// Internal scan result.
pub(crate) struct Scan {
    pub records: Vec<WalRecord>,
    pub valid_end: usize,
    pub end: ScanEnd,
}

/// Scans `bytes`, tagging records with LSNs starting at `base`.
pub(crate) fn scan_bytes(bytes: &[u8], base: Lsn, codec: &dyn WalCodec) -> Scan {
    let mut records = Vec::new();
    let mut position = 0usize;
    loop {
        if position == bytes.len() {
            return Scan {
                records,
                valid_end: position,
                end: ScanEnd::Clean,
            };
        }
        match parse_record_at(bytes, position, base, codec) {
            Ok(Some((record, total))) => {
                records.push(record);
                position += total;
            }
            Ok(None) => {
                return Scan {
                    records,
                    valid_end: position,
                    end: ScanEnd::Torn,
                };
            }
            Err(_) => {
                let rest = &bytes[position..];
                let complete_compressed = rest.len() >= 4
                    && WalRecord::is_compressed(rest)
                    && WalRecord::peek_len(rest)
                        .map(|total| position + total <= bytes.len())
                        .unwrap_or(false);
                if complete_compressed || find_later_valid(bytes, position + 1, base, codec) {
                    return Scan {
                        records,
                        valid_end: position,
                        end: ScanEnd::Corrupt { at: position },
                    };
                }
                return Scan {
                    records,
                    valid_end: position,
                    end: ScanEnd::Torn,
                };
            }
        }
    }
}

fn parse_record_at(
    bytes: &[u8],
    position: usize,
    base: Lsn,
    codec: &dyn WalCodec,
) -> Result<Option<(WalRecord, usize)>, WalError> {
    let rest = &bytes[position..];
    if rest.len() < 4 {
        return Ok(None);
    }
    let total = WalRecord::peek_len(rest)?;
    if rest.len() < total {
        return Ok(None);
    }
    let lsn = base + position as u64;
    let record = WalRecord::decode_with(rest, lsn, codec)?;
    Ok(Some((record, total)))
}

fn find_later_valid(bytes: &[u8], start: usize, base: Lsn, codec: &dyn WalCodec) -> bool {
    let mut position = start;
    while position < bytes.len() {
        if matches!(parse_record_at(bytes, position, base, codec), Ok(Some(_))) {
            return true;
        }
        position += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::{TailState, replay, replay_with_codec};
    use crate::lsn::Lsn;
    use crate::record::WalRecord;

    fn encode_log(payloads: &[&[u8]]) -> (Vec<u8>, Vec<usize>) {
        let mut bytes = Vec::new();
        let mut starts = Vec::new();
        let mut prev = Lsn::ZERO;
        for payload in payloads {
            let start = bytes.len();
            starts.push(start);
            let record = WalRecord::new(prev, 1, 1, 0, payload.to_vec());
            bytes.extend(record.encode().unwrap());
            prev = Lsn::new(start as u64);
        }
        (bytes, starts)
    }

    fn rng(state: &mut u64) -> u64 {
        let mut value = *state;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        *state = value;
        value
    }

    #[test]
    fn replay_clean_log_returns_every_record() {
        let (bytes, starts) = encode_log(&[b"one", b"two", b"three"]);
        let (records, tail) = replay(&bytes).unwrap();
        assert_eq!(tail, TailState::Clean);
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].payload, b"one");
        assert_eq!(records[1].payload, b"two");
        assert_eq!(records[2].payload, b"three");
        for (record, start) in records.iter().zip(starts) {
            assert_eq!(record.lsn, Lsn::new(start as u64));
        }
    }

    #[test]
    fn replay_returns_the_valid_prefix_on_random_truncation() {
        let (bytes, starts) = encode_log(&[b"alpha", b"beta", b"gamma", b"delta"]);
        let mut ends = starts[1..].to_vec();
        ends.push(bytes.len());
        for cut in 0..=bytes.len() {
            let (records, tail) = replay(&bytes[..cut]).unwrap();
            let complete = ends.iter().filter(|&&end| end <= cut).count();
            assert_eq!(records.len(), complete, "cut {cut}");
            for record in &records {
                assert!(
                    record.lsn + record.total_len() as u64 <= Lsn::new(cut as u64),
                    "cut {cut}"
                );
            }
            if cut == bytes.len() || starts.contains(&cut) {
                assert_eq!(tail, TailState::Clean, "cut {cut}");
            } else {
                let valid_end = if complete == 0 { 0 } else { ends[complete - 1] };
                match tail {
                    TailState::Torn { valid_end: end } => assert_eq!(end, valid_end, "cut {cut}"),
                    TailState::Clean => panic!("cut {cut} should be torn"),
                }
            }
        }
    }

    #[test]
    fn replay_flags_mid_log_corruption() {
        let (bytes, _) = encode_log(&[b"first", b"second", b"third"]);
        let first = WalRecord::new(Lsn::ZERO, 1, 1, 0, b"first".to_vec());
        let first_len = first.total_len();
        let mut corrupt = bytes.clone();
        corrupt[first_len - 1] ^= 0xFF;
        assert!(replay(&corrupt).unwrap_err().is_corrupt());

        let mut last = bytes;
        let last_byte = last.len() - 1;
        last[last_byte] ^= 0xFF;
        let (records, tail) = replay(&last).unwrap();
        assert_eq!(records.len(), 2);
        assert!(matches!(tail, TailState::Torn { .. }));
    }

    #[test]
    fn replay_never_panics_on_arbitrary_bytes() {
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        for case in 0..500 {
            let len = (rng(&mut state) % 256) as usize;
            let mut bytes = vec![0u8; len];
            for byte in &mut bytes {
                *byte = rng(&mut state) as u8;
            }
            let outcome = catch_unwind(AssertUnwindSafe(|| replay(&bytes)));
            assert!(outcome.is_ok(), "case {case} panicked");
            if let Ok((records, tail)) = outcome.unwrap() {
                if let TailState::Torn { valid_end } = tail {
                    assert!(valid_end <= bytes.len());
                }
                for record in records {
                    assert!(record.lsn.as_u64() <= bytes.len() as u64);
                }
            }
        }
    }

    #[test]
    fn replay_survives_structured_mutations_and_keeps_a_valid_prefix() {
        use crate::compression::RleCodec;
        use crate::record::WalRecord as Record;

        static RLE: RleCodec = RleCodec;

        fn rng(state: &mut u64) -> u64 {
            let mut value = *state;
            value ^= value << 13;
            value ^= value >> 7;
            value ^= value << 17;
            *state = value;
            value
        }

        let mut state = 0xDEAD_BEEF_1234_5678u64;
        for case in 0..400 {
            let count = 1 + (rng(&mut state) % 5) as usize;
            let mut bytes = Vec::new();
            let mut prev = Lsn::ZERO;
            for index in 0..count {
                let length = (rng(&mut state) % 40) as usize;
                let byte = index as u8;
                let record = Record::new(prev, index as u32, 2, 0, vec![byte; length]);
                let encoded = record.encode_with(&RLE).unwrap().bytes;
                prev = Lsn::new(bytes.len() as u64);
                bytes.extend(encoded);
            }

            let mut mutated = bytes;
            let mutations = 1 + rng(&mut state) % 4;
            for _ in 0..mutations {
                if mutated.is_empty() {
                    break;
                }
                match rng(&mut state) % 4 {
                    0 => {
                        let position = (rng(&mut state) as usize) % mutated.len();
                        mutated[position] ^= (rng(&mut state) as u8) | 1;
                    }
                    1 => {
                        let cut = (rng(&mut state) as usize) % (mutated.len() + 1);
                        mutated.truncate(cut);
                    }
                    2 => {
                        let position = (rng(&mut state) as usize) % mutated.len();
                        let value = rng(&mut state) as u8;
                        mutated.insert(position, value);
                    }
                    _ => {
                        let position = (rng(&mut state) as usize) % mutated.len();
                        mutated.remove(position);
                    }
                }
            }

            let outcome = catch_unwind(AssertUnwindSafe(|| replay_with_codec(&mutated, &RLE)));
            assert!(outcome.is_ok(), "case {case} panicked");
            let Ok((records, tail)) = outcome.unwrap() else {
                continue;
            };
            let mut expected = 0usize;
            for record in &records {
                assert_eq!(record.lsn, Lsn::new(expected as u64), "case {case}");
                let decoded =
                    WalRecord::decode_with(&mutated[expected..], record.lsn, &RLE).unwrap();
                assert_eq!(&decoded, record, "case {case}");
                expected += record.total_len();
                assert!(expected <= mutated.len(), "case {case}");
            }
            match tail {
                TailState::Clean => assert_eq!(expected, mutated.len(), "case {case}"),
                TailState::Torn { valid_end } => {
                    assert_eq!(valid_end, expected, "case {case}");
                }
            }
        }
    }

    #[test]
    fn replay_never_panics_on_single_byte_corruption() {
        let (bytes, _) = encode_log(&[b"aa", b"bb", b"cc", b"dd"]);
        for position in 0..bytes.len() {
            let mut corrupt = bytes.clone();
            corrupt[position] ^= 0xFF;
            let outcome = catch_unwind(AssertUnwindSafe(|| replay(&corrupt)));
            assert!(outcome.is_ok(), "position {position} panicked");
            if let Ok((records, _)) = outcome.unwrap() {
                assert!(records.len() < 4, "position {position} kept every record");
            }
        }
    }
}
