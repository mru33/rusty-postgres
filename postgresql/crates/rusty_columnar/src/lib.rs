//! Compression codecs for Rusty PostgreSQL's columnar storage.
//!
//! Every codec is implemented with the standard library only and is written so
//! that decoding arbitrary, adversarial bytes returns a [`CodecError`] instead
//! of panicking. The crate provides:
//!
//! * [`varint`]: LEB128 unsigned and ZigZag signed varints;
//! * [`bitpack`]: FastLanes-style interleaved bit packing;
//! * [`frame`]: frame-of-reference (base plus packed deltas);
//! * [`delta`]: delta and delta-of-delta;
//! * [`rle`]: run-length encoding;
//! * [`dictionary`]: dictionary with bit-packed codes;
//! * [`gorilla`]: Gorilla XOR for `f64` and `u64`;
//! * [`fsst`]: a small FSST-style string compressor;
//! * [`lz4`]: LZ4 block compression;
//! * [`Codec`]: a tagged, self-describing container plus [`encode_best`];
//! * [`Recipe`] and [`Predicate`]: per-chunk encoding recipes and structured
//!   predicates that can be evaluated in the encoded domain;
//! * [`part`]: the on-disk part format (footer directory, zone maps, checksum,
//!   delete vector) and its [`PartStats`] statistics;
//! * [`table`]: the [`TableAm`] trait and [`ColumnarTable`], a columnar table
//!   with a row-store front, projection, pruning and compaction.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod bitmap;
mod bits;
mod bloom;
mod column;
mod error;
mod index;
mod merge;
mod part_codec;
mod predicate;
mod rowmap;
mod statistics;
mod stats_view;
mod token;
pub mod wal;

pub mod aggregate;
pub mod bitpack;
pub mod delta;
pub mod dictionary;
pub mod frame;
pub mod fsst;
pub mod gorilla;
pub mod lz4;
pub mod part;
pub mod rle;
pub mod selection;
pub mod table;
pub mod varint;
pub mod worker;

pub use aggregate::{ChunkAggregate, ChunkAggregator};
pub use bitmap::DeleteVector;
pub use bloom::{BloomFilter, DEFAULT_FALSE_POSITIVE_RATE};
pub use column::{ColumnKind, CompressionPolicy, Recipe, ZoneMap, ZoneValue};
pub use error::{CodecError, TableError};
pub use index::{
    IndexBridge, IndexEvent, IndexHandle, IndexKey, IndexMaintenance, IndexOperation, MockIndex,
    MockIndexObserver,
};
pub use merge::{MergeStats, PartMerge, PartMergeWriter};
pub use part::{
    ChunkDescriptor, ColumnStats, MvccChunks, Part, PartFooter, PartStats, RowGroupDirectory,
};
pub use part_codec::{AeadCodec, NONCE_LEN, NoEncryption, PartCodec, TAG_LEN};
pub use predicate::Predicate;
pub use rowmap::{RowIdMap, StableRowId};
pub use statistics::{
    ColumnStatistics, DISTINCT_CAP, HISTOGRAM_BUCKETS, HistogramBucket, MCV_LIMIT, McvEntry,
    TableStatistics,
};
pub use stats_view::{PartStatsRow, StatsView};
pub use table::{
    AggregateScanResult, AnalyzeStats, BulkStats, BulkWriter, ClogSnapshot, ColumnAnalysis,
    ColumnarTable, CompactionOptions, CompactionStats, MvccScan, MvccVacuumStats, NullsOrder, Row,
    RowBatch, RowId, RowVersion, ScanRequest, ScanStats, SortDirection, SortKey, TableAm,
    TableOptions, TableScan, TransactionStatusSource, VacuumStats,
};
pub use token::{TokenIndex, TokenQuery, tokenize};
pub use wal::{COLUMNAR_RMID, ColumnarRecord, ColumnarRedo, ColumnarSnapshot, replay_columnar_wal};
pub use worker::{CompactionWorker, WorkerStats};

/// Largest number of values a decoder will materialize for one call.
pub(crate) const MAX_VALUES: usize = 1 << 24;

/// Largest number of bytes a byte-oriented decoder will materialize.
pub(crate) const MAX_BYTES: usize = 1 << 28;

/// One-byte tags identifying the payload produced by a [`Codec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    /// LEB128 varint stream ([`varint`]).
    Varint = 1,
    /// FastLanes-style bit packing with an explicit width ([`bitpack`]).
    BitPack = 2,
    /// Frame of reference ([`frame`]).
    FrameOfReference = 3,
    /// Delta encoding ([`delta`]).
    Delta = 4,
    /// Delta-of-delta encoding ([`delta`]).
    DeltaOfDelta = 5,
    /// Run-length encoding ([`rle`]).
    Rle = 6,
    /// Dictionary encoding ([`dictionary`]).
    Dictionary = 7,
    /// Gorilla XOR encoding for `u64` ([`gorilla`]).
    Gorilla = 8,
}

impl Codec {
    /// Every codec, in tag order (used by [`encode_best`]).
    pub const ALL: [Codec; 8] = [
        Codec::Varint,
        Codec::BitPack,
        Codec::FrameOfReference,
        Codec::Delta,
        Codec::DeltaOfDelta,
        Codec::Rle,
        Codec::Dictionary,
        Codec::Gorilla,
    ];

    /// The one-byte tag written in front of a payload.
    pub fn tag(self) -> u8 {
        self as u8
    }

    /// Looks up a codec by its tag.
    pub fn from_tag(tag: u8) -> Result<Self, CodecError> {
        match tag {
            1 => Ok(Self::Varint),
            2 => Ok(Self::BitPack),
            3 => Ok(Self::FrameOfReference),
            4 => Ok(Self::Delta),
            5 => Ok(Self::DeltaOfDelta),
            6 => Ok(Self::Rle),
            7 => Ok(Self::Dictionary),
            8 => Ok(Self::Gorilla),
            other => Err(CodecError::corrupt(format!("unknown codec tag {other}"))),
        }
    }

    /// Encodes values with this codec (without the tag byte).
    pub fn encode(self, values: &[u64]) -> Result<Vec<u8>, CodecError> {
        match self {
            Self::Varint => varint::encode(values),
            Self::BitPack => {
                let width = bitpack::bit_width_for(values);
                let packed = bitpack::try_pack(values, width)?;
                let mut out = Vec::new();
                varint::write_u64(&mut out, values.len() as u64);
                out.push(width);
                out.extend_from_slice(&packed);
                Ok(out)
            }
            Self::FrameOfReference => frame::encode(values),
            Self::Delta => delta::encode(values),
            Self::DeltaOfDelta => delta::encode_delta_of_delta(values),
            Self::Rle => rle::encode(values),
            Self::Dictionary => dictionary::encode(values),
            Self::Gorilla => gorilla::encode_u64(values),
        }
    }

    /// Decodes a payload produced by [`Codec::encode`].
    pub fn decode(self, payload: &[u8]) -> Result<Vec<u64>, CodecError> {
        match self {
            Self::Varint => varint::decode(payload),
            Self::BitPack => {
                let (count, mut position) = varint::decode_u64(payload)?;
                let count = usize::try_from(count).map_err(|_| CodecError::TooLarge)?;
                if count > MAX_VALUES {
                    return Err(CodecError::TooLarge);
                }
                let width = *payload.get(position).ok_or(CodecError::Truncated)?;
                position += 1;
                bitpack::try_unpack(&payload[position..], width, count)
            }
            Self::FrameOfReference => frame::decode(payload),
            Self::Delta => delta::decode(payload),
            Self::DeltaOfDelta => delta::decode_delta_of_delta(payload),
            Self::Rle => rle::decode(payload),
            Self::Dictionary => dictionary::decode(payload),
            Self::Gorilla => gorilla::decode_u64(payload),
        }
    }
}

/// Encodes values with every lightweight codec and keeps the smallest payload.
///
/// Ties are broken deterministically in favour of the codec with the lowest
/// tag. The result is a one-byte tag followed by the payload.
pub fn encode_best(values: &[u64]) -> Result<Vec<u8>, CodecError> {
    let mut best: Option<(usize, Codec, Vec<u8>)> = None;
    for codec in Codec::ALL {
        let payload = codec.encode(values)?;
        let is_better = match &best {
            None => true,
            Some((size, _, _)) => payload.len() < *size,
        };
        if is_better {
            best = Some((payload.len(), codec, payload));
        }
    }
    let (_, codec, payload) = best.ok_or_else(|| CodecError::corrupt("no codec available"))?;
    let mut out = Vec::with_capacity(payload.len() + 1);
    out.push(codec.tag());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decodes a blob produced by [`encode_best`] (or any tagged codec payload).
pub fn decode(blob: &[u8]) -> Result<Vec<u64>, CodecError> {
    let (&tag, payload) = blob.split_first().ok_or(CodecError::Truncated)?;
    Codec::from_tag(tag)?.decode(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpora() -> Vec<Vec<u64>> {
        vec![
            vec![],
            vec![0],
            vec![42],
            vec![7; 512],
            (0..512).collect(),
            (0..512).map(|value| value * 3).collect(),
            (0..512).map(|value| 512 - value).collect(),
            (0..512)
                .map(|value| if value % 2 == 0 { 0 } else { u64::MAX })
                .collect(),
            (0..512).map(|value| value % 5).collect(),
        ]
    }

    #[test]
    fn every_codec_roundtrips_every_corpus() {
        for values in corpora() {
            for codec in Codec::ALL {
                let payload = codec.encode(&values).expect("encode");
                assert_eq!(
                    codec.decode(&payload).expect("decode"),
                    values,
                    "{codec:?} on {} values",
                    values.len()
                );
            }
        }
    }

    #[test]
    fn tagged_roundtrip() {
        for values in corpora() {
            let blob = encode_best(&values).expect("encode");
            assert_eq!(decode(&blob).expect("decode"), values);
        }
    }

    #[test]
    fn picks_rle_for_runs() {
        let blob = encode_best(&[42; 1000]).expect("encode");
        assert_eq!(blob[0], Codec::Rle.tag());
    }

    #[test]
    fn picks_dictionary_for_low_cardinality_large_values() {
        let values: Vec<u64> = (0..10_000)
            .map(|index| 1_000_000 * (index % 4 + 1))
            .collect();
        let blob = encode_best(&values).expect("encode");
        assert_eq!(blob[0], Codec::Dictionary.tag());
    }

    #[test]
    fn unknown_tag_is_corrupt() {
        assert!(matches!(decode(&blob(0)), Err(CodecError::Corrupt(_))));
        assert!(matches!(decode(&blob(99)), Err(CodecError::Corrupt(_))));
    }

    fn blob(tag: u8) -> Vec<u8> {
        vec![tag]
    }

    #[test]
    fn empty_tagged_blob_is_truncated() {
        assert_eq!(decode(&[]), Err(CodecError::Truncated));
    }

    #[test]
    fn deterministic_output() {
        for values in corpora() {
            assert_eq!(encode_best(&values), encode_best(&values));
        }
    }

    #[test]
    fn truncated_payloads_never_panic() {
        let values: Vec<u64> = (0..100).map(|value| value * value).collect();
        let blob = encode_best(&values).expect("encode");
        for cut in 0..blob.len() {
            let _ = decode(&blob[..cut]);
        }
    }
}
