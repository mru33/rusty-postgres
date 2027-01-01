//! Column value kinds, zone maps and per-chunk encoding.

use rusty_types::Datum;
use rusty_types::tsvector::TsVector;

use crate::error::TableError;
use crate::predicate::{Key, Predicate};
use crate::varint::{decode_u64, write_u64};
use crate::{Codec, MAX_VALUES, bitpack, dictionary, fsst, lz4, rle};

/// The encoding recipe chosen for one column chunk.
///
/// Ties between equally small candidates are broken in this order:
/// `Dictionary`, `Rle`, `FrameOfReference`, `BitPack`, `Delta`,
/// `DeltaOfDelta`, `Gorilla`, `Fsst`. A final LZ4 block stage is recorded
/// separately in the chunk descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Recipe {
    /// LEB128 varints.
    Varint = 1,
    /// FastLanes-style bit packing.
    BitPack = 2,
    /// Frame of reference: base plus bit-packed deltas.
    FrameOfReference = 3,
    /// Delta encoding.
    Delta = 4,
    /// Delta-of-delta encoding.
    DeltaOfDelta = 5,
    /// Run-length encoding.
    Rle = 6,
    /// Dictionary encoding.
    Dictionary = 7,
    /// Gorilla XOR encoding.
    Gorilla = 8,
    /// FSST string encoding.
    Fsst = 200,
    /// LZ4 block encoding.
    Lz4 = 201,
}

/// Policy for the optional LZ4 block stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressionPolicy {
    /// Apply LZ4 when it saves at least the configured gain.
    #[default]
    Auto,
    /// Never apply the LZ4 block stage.
    None,
    /// Apply LZ4 whenever it makes the payload smaller.
    Lz4,
}

impl CompressionPolicy {
    /// The one-byte tag stored in table metadata.
    #[must_use]
    pub fn tag(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::None => 1,
            Self::Lz4 => 2,
        }
    }

    /// Parses a policy tag.
    pub fn from_tag(tag: u8) -> Result<Self, TableError> {
        match tag {
            0 => Ok(Self::Auto),
            1 => Ok(Self::None),
            2 => Ok(Self::Lz4),
            other => Err(TableError::corrupt(format!(
                "unknown compression policy {other}"
            ))),
        }
    }

    /// A short name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Lz4 => "lz4",
        }
    }
}

impl Recipe {
    /// The one-byte tag stored in the footer.
    #[must_use]
    pub fn tag(self) -> u8 {
        self as u8
    }

    /// Looks up a recipe by tag.
    pub fn from_tag(tag: u8) -> Result<Self, TableError> {
        match tag {
            1 => Ok(Self::Varint),
            2 => Ok(Self::BitPack),
            3 => Ok(Self::FrameOfReference),
            4 => Ok(Self::Delta),
            5 => Ok(Self::DeltaOfDelta),
            6 => Ok(Self::Rle),
            7 => Ok(Self::Dictionary),
            8 => Ok(Self::Gorilla),
            200 => Ok(Self::Fsst),
            201 => Ok(Self::Lz4),
            other => Err(TableError::corrupt(format!("unknown recipe tag {other}"))),
        }
    }

    /// The integer codec behind this recipe, if it encodes `u64` values.
    #[must_use]
    pub fn inner_codec(self) -> Option<Codec> {
        match self {
            Self::Varint => Some(Codec::Varint),
            Self::BitPack => Some(Codec::BitPack),
            Self::FrameOfReference => Some(Codec::FrameOfReference),
            Self::Delta => Some(Codec::Delta),
            Self::DeltaOfDelta => Some(Codec::DeltaOfDelta),
            Self::Rle => Some(Codec::Rle),
            Self::Dictionary => Some(Codec::Dictionary),
            Self::Gorilla => Some(Codec::Gorilla),
            Self::Fsst | Self::Lz4 => None,
        }
    }

    /// A short stable name, used in statistics.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Varint => "varint",
            Self::BitPack => "bitpack",
            Self::FrameOfReference => "for",
            Self::Delta => "delta",
            Self::DeltaOfDelta => "delta_of_delta",
            Self::Rle => "rle",
            Self::Dictionary => "dictionary",
            Self::Gorilla => "gorilla",
            Self::Fsst => "fsst",
            Self::Lz4 => "lz4",
        }
    }
}

/// The logical type stored in a column chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ColumnKind {
    /// Every value is null.
    Null = 0,
    /// `bool`.
    Bool = 1,
    /// `int2`.
    Int2 = 2,
    /// `int4`.
    Int4 = 3,
    /// `int8`.
    Int8 = 4,
    /// `float4`.
    Float4 = 5,
    /// `float8`.
    Float8 = 6,
    /// `text`.
    Text = 7,
    /// `json`.
    Json = 8,
    /// `jsonb`.
    Jsonb = 9,
    /// `bytea`.
    Bytea = 10,
    /// `tsvector`.
    TsVector = 11,
}

impl ColumnKind {
    /// The one-byte tag stored in the footer.
    #[must_use]
    pub fn tag(self) -> u8 {
        self as u8
    }

    /// Looks up a kind by tag.
    pub fn from_tag(tag: u8) -> Result<Self, TableError> {
        match tag {
            0 => Ok(Self::Null),
            1 => Ok(Self::Bool),
            2 => Ok(Self::Int2),
            3 => Ok(Self::Int4),
            4 => Ok(Self::Int8),
            5 => Ok(Self::Float4),
            6 => Ok(Self::Float8),
            7 => Ok(Self::Text),
            8 => Ok(Self::Json),
            9 => Ok(Self::Jsonb),
            10 => Ok(Self::Bytea),
            11 => Ok(Self::TsVector),
            other => Err(TableError::corrupt(format!("unknown column kind {other}"))),
        }
    }

    /// The kind of a non-null datum, or `None` for null.
    pub fn of(datum: &Datum) -> Result<Option<Self>, TableError> {
        match datum {
            Datum::Null => Ok(None),
            Datum::Bool(_) => Ok(Some(Self::Bool)),
            Datum::Int2(_) => Ok(Some(Self::Int2)),
            Datum::Int4(_) => Ok(Some(Self::Int4)),
            Datum::Int8(_) => Ok(Some(Self::Int8)),
            Datum::Float4(_) => Ok(Some(Self::Float4)),
            Datum::Float8(_) => Ok(Some(Self::Float8)),
            Datum::Text(_) => Ok(Some(Self::Text)),
            Datum::Json(_) => Ok(Some(Self::Json)),
            Datum::Jsonb(_) => Ok(Some(Self::Jsonb)),
            Datum::Bytea(_) => Ok(Some(Self::Bytea)),
            Datum::TsVector(_) => Ok(Some(Self::TsVector)),
            other => Err(TableError::UnsupportedType(other.type_name().to_owned())),
        }
    }

    /// Rebuilds a datum from its encoded integer representation.
    fn to_datum(self, code: u64) -> Datum {
        match self {
            Self::Null => Datum::Null,
            Self::Bool => Datum::Bool(code != 0),
            Self::Int2 => Datum::Int2(code as i16),
            Self::Int4 => Datum::Int4(code as i32),
            Self::Int8 => Datum::Int8(code as i64),
            Self::Float4 => Datum::Float4(f32::from_bits(code as u32)),
            Self::Float8 => Datum::Float8(f64::from_bits(code)),
            Self::Text | Self::Json | Self::Jsonb | Self::Bytea | Self::TsVector => Datum::Null,
        }
    }
}

/// One endpoint of a zone map.
#[derive(Debug, Clone, PartialEq)]
pub enum ZoneValue {
    /// A boolean bound.
    Bool(bool),
    /// A signed integer bound.
    Int(i64),
    /// A floating-point bound.
    Float(f64),
    /// A text bound.
    ///
    /// Text is ordered by its UTF-8 bytes (binary collation), which coincides
    /// with Unicode code-point order and is independent of locale.
    Text(String),
}

impl ZoneValue {
    fn tag(&self) -> u8 {
        match self {
            Self::Bool(_) => 1,
            Self::Int(_) => 2,
            Self::Float(_) => 3,
            Self::Text(_) => 4,
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.tag());
        match self {
            Self::Bool(value) => out.push(u8::from(*value)),
            Self::Int(value) => out.extend_from_slice(&value.to_le_bytes()),
            Self::Float(value) => out.extend_from_slice(&value.to_bits().to_le_bytes()),
            Self::Text(value) => {
                write_u64(out, value.len() as u64);
                out.extend_from_slice(value.as_bytes());
            }
        }
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, TableError> {
        let tag = reader.u8()?;
        match tag {
            1 => Ok(Self::Bool(reader.u8()? != 0)),
            2 => Ok(Self::Int(reader.u64()? as i64)),
            3 => Ok(Self::Float(f64::from_bits(reader.u64()?))),
            4 => {
                let len = reader.varint_usize()?;
                let bytes = reader.bytes(len)?;
                let text = String::from_utf8(bytes.to_vec())
                    .map_err(|_| TableError::corrupt("zone map text is not UTF-8"))?;
                Ok(Self::Text(text))
            }
            other => Err(TableError::corrupt(format!("unknown zone map tag {other}"))),
        }
    }
}

/// Minimum and maximum non-null values of a chunk.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ZoneMap {
    /// Smallest value, if the chunk has a non-null value.
    pub min: Option<ZoneValue>,
    /// Largest value, if the chunk has a non-null value.
    pub max: Option<ZoneValue>,
}

impl ZoneMap {
    /// Returns `true` when the map has no bounds.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.min.is_none() && self.max.is_none()
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        match &self.min {
            Some(value) => value.encode(out),
            None => out.push(0),
        }
        match &self.max {
            Some(value) => value.encode(out),
            None => out.push(0),
        }
    }

    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, TableError> {
        let min = match reader.peek_u8()? {
            0 => {
                reader.u8()?;
                None
            }
            _ => Some(ZoneValue::decode(reader)?),
        };
        let max = match reader.peek_u8()? {
            0 => {
                reader.u8()?;
                None
            }
            _ => Some(ZoneValue::decode(reader)?),
        };
        Ok(Self { min, max })
    }
}

/// A chunk after column encoding, before it is placed in a part.
#[derive(Debug)]
pub(crate) struct EncodedChunk {
    pub(crate) kind: ColumnKind,
    pub(crate) recipe: Recipe,
    pub(crate) lz4: bool,
    pub(crate) raw_len: u64,
    pub(crate) encoded_len: u64,
    pub(crate) null_count: u64,
    pub(crate) payload: Vec<u8>,
    pub(crate) zone_map: ZoneMap,
}

fn logical_size(datum: &Datum) -> usize {
    match datum {
        Datum::Null => 0,
        Datum::Text(value) | Datum::Json(value) | Datum::Jsonb(value) => value.len(),
        Datum::TsVector(value) => value.to_string().len(),
        Datum::Bytea(value) => value.len(),
        _ => 8,
    }
}

fn value_code(datum: &Datum) -> u64 {
    match datum {
        Datum::Null => 0,
        Datum::Bool(value) => u64::from(*value),
        Datum::Int2(value) => i64::from(*value) as u64,
        Datum::Int4(value) => i64::from(*value) as u64,
        Datum::Int8(value) => *value as u64,
        Datum::Float4(value) => u64::from(value.to_bits()),
        Datum::Float8(value) => value.to_bits(),
        _ => 0,
    }
}

fn zone_map(kind: ColumnKind, values: &[&Datum]) -> ZoneMap {
    match kind {
        ColumnKind::Bool => {
            let mut min = true;
            let mut max = false;
            for value in values {
                if let Datum::Bool(flag) = value {
                    min &= *flag;
                    max |= *flag;
                }
            }
            ZoneMap {
                min: Some(ZoneValue::Bool(min)),
                max: Some(ZoneValue::Bool(max)),
            }
        }
        ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => {
            let mut min = i64::MAX;
            let mut max = i64::MIN;
            for value in values {
                let code = value_code(value) as i64;
                min = min.min(code);
                max = max.max(code);
            }
            ZoneMap {
                min: Some(ZoneValue::Int(min)),
                max: Some(ZoneValue::Int(max)),
            }
        }
        ColumnKind::Float4 | ColumnKind::Float8 => {
            let mut min = f64::INFINITY;
            let mut max = f64::NEG_INFINITY;
            for value in values {
                let number = match value {
                    Datum::Float4(number) => f64::from(*number),
                    Datum::Float8(number) => *number,
                    _ => continue,
                };
                if number.is_nan() {
                    continue;
                }
                min = min.min(number);
                max = max.max(number);
            }
            if min > max {
                ZoneMap::default()
            } else {
                ZoneMap {
                    min: Some(ZoneValue::Float(min)),
                    max: Some(ZoneValue::Float(max)),
                }
            }
        }
        ColumnKind::Text | ColumnKind::Json | ColumnKind::Jsonb => {
            let mut min: Option<String> = None;
            let mut max: Option<String> = None;
            for value in values {
                let text = match value {
                    Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text) => text,
                    _ => continue,
                };
                if min.as_ref().is_none_or(|bound| text < bound) {
                    min = Some(text.clone());
                }
                if max.as_ref().is_none_or(|bound| text > bound) {
                    max = Some(text.clone());
                }
            }
            ZoneMap {
                min: min.map(ZoneValue::Text),
                max: max.map(ZoneValue::Text),
            }
        }
        ColumnKind::Bytea | ColumnKind::TsVector | ColumnKind::Null => ZoneMap::default(),
    }
}

/// Candidate recipes for a column kind, in deterministic tie-breaking order.
fn candidates(kind: ColumnKind) -> &'static [Recipe] {
    const INTEGER: [Recipe; 6] = [
        Recipe::Dictionary,
        Recipe::Rle,
        Recipe::FrameOfReference,
        Recipe::BitPack,
        Recipe::Delta,
        Recipe::DeltaOfDelta,
    ];
    const FLOAT: [Recipe; 7] = [
        Recipe::Dictionary,
        Recipe::Rle,
        Recipe::FrameOfReference,
        Recipe::BitPack,
        Recipe::Delta,
        Recipe::DeltaOfDelta,
        Recipe::Gorilla,
    ];
    const TEXT: [Recipe; 1] = [Recipe::Fsst];
    const BYTES: [Recipe; 1] = [Recipe::Lz4];
    const EMPTY: [Recipe; 1] = [Recipe::Varint];
    match kind {
        ColumnKind::Null => &EMPTY,
        ColumnKind::Bool | ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => &INTEGER,
        ColumnKind::Float4 | ColumnKind::Float8 => &FLOAT,
        ColumnKind::Text | ColumnKind::Json | ColumnKind::Jsonb | ColumnKind::TsVector => &TEXT,
        ColumnKind::Bytea => &BYTES,
    }
}

fn encode_recipe(
    non_null: &[&Datum],
    codes: &[u64],
    recipe: Recipe,
) -> Result<Vec<u8>, TableError> {
    match recipe {
        Recipe::Fsst => {
            let strings: Vec<Vec<u8>> = non_null
                .iter()
                .map(|value| match value {
                    Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text) => {
                        text.as_bytes().to_vec()
                    }
                    Datum::TsVector(vector) => vector.to_string().into_bytes(),
                    _ => Vec::new(),
                })
                .collect();
            let references: Vec<&[u8]> = strings.iter().map(Vec::as_slice).collect();
            Ok(fsst::encode(&references)?)
        }
        Recipe::Lz4 => {
            let mut bytes = Vec::new();
            for value in non_null {
                let Datum::Bytea(data) = value else {
                    continue;
                };
                write_u64(&mut bytes, data.len() as u64);
                bytes.extend_from_slice(data);
            }
            Ok(lz4::compress(&bytes)?)
        }
        other => {
            let codec = other
                .inner_codec()
                .ok_or_else(|| TableError::corrupt("recipe has no integer codec"))?;
            Ok(codec.encode(codes)?)
        }
    }
}

/// Applies the LZ4 block stage when the policy allows it and it pays off.
fn maybe_lz4(
    recipe: Recipe,
    payload: Vec<u8>,
    policy: CompressionPolicy,
    min_gain: f64,
) -> Result<(Vec<u8>, bool), TableError> {
    if recipe == Recipe::Lz4 || payload.is_empty() || policy == CompressionPolicy::None {
        return Ok((payload, false));
    }
    let compressed = lz4::compress(&payload)?;
    let gain = 1.0 - compressed.len() as f64 / payload.len() as f64;
    let threshold = match policy {
        CompressionPolicy::Auto => min_gain.clamp(0.0, 1.0),
        CompressionPolicy::Lz4 => 0.0,
        CompressionPolicy::None => 1.0,
    };
    if gain > threshold || (threshold == 0.0 && compressed.len() < payload.len()) {
        Ok((compressed, true))
    } else {
        Ok((payload, false))
    }
}

/// Encodes one column of a row group with the default compression policy.
pub(crate) fn encode_chunk(values: &[Datum]) -> Result<EncodedChunk, TableError> {
    encode_chunk_with(values, CompressionPolicy::Auto, 0.0)
}

/// Encodes one column of a row group with an explicit compression policy.
pub(crate) fn encode_chunk_with(
    values: &[Datum],
    policy: CompressionPolicy,
    min_gain: f64,
) -> Result<EncodedChunk, TableError> {
    let null_count = values.iter().filter(|value| value.is_null()).count() as u64;
    let non_null: Vec<&Datum> = values.iter().filter(|value| !value.is_null()).collect();
    let kind = match non_null.first() {
        Some(first) => ColumnKind::of(first)?.unwrap_or(ColumnKind::Null),
        None => ColumnKind::Null,
    };
    for value in &non_null {
        let value_kind = ColumnKind::of(value)?;
        if value_kind != Some(kind) {
            return Err(TableError::invalid_row(
                "a column chunk contains mixed value types",
            ));
        }
    }
    let raw_len: u64 = values.iter().map(|value| logical_size(value) as u64).sum();
    let zone_map = if non_null.is_empty() {
        ZoneMap::default()
    } else {
        zone_map(kind, &non_null)
    };
    let codes: Vec<u64> = non_null.iter().map(|value| value_code(value)).collect();

    let mut best: Option<(usize, Recipe, Vec<u8>)> = None;
    for &recipe in candidates(kind) {
        let body = encode_recipe(&non_null, &codes, recipe)?;
        if best.as_ref().is_none_or(|(len, _, _)| body.len() < *len) {
            best = Some((body.len(), recipe, body));
        }
    }
    let (_, recipe, body) =
        best.ok_or_else(|| TableError::corrupt("no encoding recipe available"))?;

    let mut payload = Vec::new();
    if null_count > 0 {
        let mut bitmap = vec![0u8; values.len().div_ceil(8)];
        for (index, value) in values.iter().enumerate() {
            if value.is_null() {
                bitmap[index / 8] |= 1 << (index % 8);
            }
        }
        payload.extend_from_slice(&bitmap);
    }
    payload.extend_from_slice(&body);
    let encoded_len = payload.len() as u64;
    let (payload, lz4) = maybe_lz4(recipe, payload, policy, min_gain)?;

    Ok(EncodedChunk {
        kind,
        recipe,
        lz4,
        raw_len,
        encoded_len,
        null_count,
        payload,
        zone_map,
    })
}

/// A callback that decides whether a decoded value passes a predicate.
pub(crate) type DatumFilter<'a> = dyn Fn(usize, &Datum) -> bool + 'a;

/// Everything needed to decode one chunk payload.
pub(crate) struct ChunkMeta<'a> {
    /// Column index.
    pub(crate) column: usize,
    /// Logical value type.
    pub(crate) kind: ColumnKind,
    /// Encoding recipe.
    pub(crate) recipe: Recipe,
    /// Whether the LZ4 block stage was applied.
    pub(crate) block_lz4: bool,
    /// Number of null values.
    pub(crate) null_count: usize,
    /// Number of rows in the chunk.
    pub(crate) row_count: usize,
    /// Stored payload.
    pub(crate) payload: &'a [u8],
}

fn decode_all(
    kind: ColumnKind,
    recipe: Recipe,
    body: &[u8],
    non_null: usize,
) -> Result<Vec<Datum>, TableError> {
    match recipe {
        Recipe::Fsst => {
            let strings = fsst::decode(body)?;
            if strings.len() != non_null {
                return Err(TableError::corrupt("text chunk value count mismatch"));
            }
            strings
                .into_iter()
                .map(|bytes| {
                    let text = String::from_utf8(bytes)
                        .map_err(|_| TableError::corrupt("text chunk is not UTF-8"))?;
                    match kind {
                        ColumnKind::Text => Ok(Datum::Text(text)),
                        ColumnKind::Json => Ok(Datum::Json(text)),
                        ColumnKind::Jsonb => Ok(Datum::Jsonb(text)),
                        ColumnKind::TsVector => TsVector::parse(&text)
                            .map(Datum::TsVector)
                            .map_err(|error| {
                                TableError::corrupt(format!("invalid tsvector: {error}"))
                            }),
                        _ => Err(TableError::corrupt("text recipe in a non-text column")),
                    }
                })
                .collect()
        }
        Recipe::Lz4 => {
            let raw = lz4::decompress(body)?;
            let mut cursor = 0;
            let mut values = Vec::new();
            while cursor < raw.len() {
                let (len, used) = decode_u64(&raw[cursor..])?;
                cursor += used;
                let len = usize::try_from(len)
                    .map_err(|_| TableError::corrupt("bytea length does not fit"))?;
                let end = cursor
                    .checked_add(len)
                    .ok_or_else(|| TableError::corrupt("bytea length overflow"))?;
                let data = raw
                    .get(cursor..end)
                    .ok_or_else(|| TableError::corrupt("truncated bytea value"))?;
                cursor = end;
                values.push(Datum::Bytea(data.to_vec()));
                if values.len() > non_null {
                    return Err(TableError::corrupt("bytea chunk value count mismatch"));
                }
            }
            if values.len() != non_null {
                return Err(TableError::corrupt("bytea chunk value count mismatch"));
            }
            Ok(values)
        }
        _ => {
            let codec = recipe
                .inner_codec()
                .ok_or_else(|| TableError::corrupt("recipe has no integer codec"))?;
            let entries = codec.decode(body)?;
            if entries.len() != non_null {
                return Err(TableError::corrupt("column chunk value count mismatch"));
            }
            Ok(entries
                .into_iter()
                .map(|entry| kind.to_datum(entry))
                .collect())
        }
    }
}

fn predicates_match_code(predicates: &[Predicate], kind: ColumnKind, code: u64) -> Option<bool> {
    let key = Key::of_code(kind, code)?;
    for predicate in predicates {
        match predicate.matches_key(&key) {
            Ok(true) => {}
            Ok(false) => return Some(false),
            Err(()) => return None,
        }
    }
    Some(true)
}

fn pushdown_dictionary(
    column: usize,
    kind: ColumnKind,
    body: &[u8],
    non_null: usize,
    filter: Option<&DatumFilter<'_>>,
    predicates: &[Predicate],
) -> Result<Option<Vec<Option<Datum>>>, TableError> {
    let (dictionary, codes) = dictionary::decode_entries(body)?;
    if codes.len() != non_null {
        return Err(TableError::corrupt("dictionary code count mismatch"));
    }
    let mut kept = Vec::with_capacity(dictionary.len());
    for &entry in &dictionary {
        let Some(value) = predicates_match_code(predicates, kind, entry) else {
            return Ok(None);
        };
        kept.push(value);
    }
    let mut out = Vec::with_capacity(non_null);
    for code in codes {
        let index = usize::try_from(code)
            .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
        let &keep = kept
            .get(index)
            .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?;
        if keep {
            let datum = kind.to_datum(dictionary[index]);
            let pass = filter.is_none_or(|filter| filter(column, &datum));
            out.push(pass.then_some(datum));
        } else {
            out.push(None);
        }
    }
    Ok(Some(out))
}

fn pushdown_rle(
    column: usize,
    kind: ColumnKind,
    body: &[u8],
    non_null: usize,
    filter: Option<&DatumFilter<'_>>,
    predicates: &[Predicate],
) -> Result<Option<Vec<Option<Datum>>>, TableError> {
    let runs = rle::decode_runs(body)?;
    let mut out = Vec::with_capacity(non_null);
    let mut total = 0usize;
    for (value, run) in runs {
        let run = usize::try_from(run).map_err(|_| TableError::corrupt("run length too large"))?;
        total = total
            .checked_add(run)
            .ok_or_else(|| TableError::corrupt("run length overflow"))?;
        if total > non_null {
            return Err(TableError::corrupt("RLE run exceeds value count"));
        }
        let Some(keep) = predicates_match_code(predicates, kind, value) else {
            return Ok(None);
        };
        let datum = kind.to_datum(value);
        for _ in 0..run {
            if keep {
                let pass = filter.is_none_or(|filter| filter(column, &datum));
                out.push(pass.then_some(datum.clone()));
            } else {
                out.push(None);
            }
        }
    }
    if total != non_null {
        return Err(TableError::corrupt("RLE value count mismatch"));
    }
    Ok(Some(out))
}

fn pushdown_for(
    column: usize,
    kind: ColumnKind,
    body: &[u8],
    non_null: usize,
    filter: Option<&DatumFilter<'_>>,
    predicates: &[Predicate],
) -> Result<Option<Vec<Option<Datum>>>, TableError> {
    let (base, mut position) = decode_u64(body)?;
    let width = *body
        .get(position)
        .ok_or(TableError::Codec(crate::error::CodecError::Truncated))?;
    position += 1;
    let (count, used) = decode_u64(&body[position..])?;
    position += used;
    let count =
        usize::try_from(count).map_err(|_| TableError::corrupt("FOR count does not fit"))?;
    if count != non_null {
        return Err(TableError::corrupt("FOR value count mismatch"));
    }
    let deltas = bitpack::try_unpack(&body[position..], width, count)?;
    let mut out = Vec::with_capacity(non_null);
    for delta in deltas {
        let value = base
            .checked_add(delta)
            .ok_or(TableError::Codec(crate::error::CodecError::Overflow))?;
        let Some(keep) = predicates_match_code(predicates, kind, value) else {
            return Ok(None);
        };
        if keep {
            let datum = kind.to_datum(value);
            let pass = filter.is_none_or(|filter| filter(column, &datum));
            out.push(pass.then_some(datum));
        } else {
            out.push(None);
        }
    }
    Ok(Some(out))
}

/// Decodes one column chunk.
///
/// Returns `None` for rows rejected by a predicate or value filter and
/// `Some(Datum)` for rows that are kept. Comparison predicates reject null
/// values; `IS NULL` and `IS NOT NULL` decide them from the null bitmap. The
/// optional value filter is applied to every value, including nulls, after the
/// predicates.
pub(crate) fn decode_chunk(
    meta: ChunkMeta<'_>,
    filter: Option<&DatumFilter<'_>>,
    predicates: &[Predicate],
) -> Result<Vec<Option<Datum>>, TableError> {
    let ChunkMeta {
        column,
        kind,
        recipe,
        block_lz4,
        null_count,
        row_count,
        payload,
    } = meta;
    if null_count > row_count {
        return Err(TableError::corrupt("null count exceeds row count"));
    }
    let non_null = row_count - null_count;
    let decompressed;
    let payload = if block_lz4 {
        decompressed = lz4::decompress(payload)?;
        decompressed.as_slice()
    } else {
        payload
    };
    let mut position = 0;
    let nulls = if null_count > 0 {
        let len = row_count.div_ceil(8);
        let bytes = payload
            .get(position..position + len)
            .ok_or_else(|| TableError::corrupt("truncated null bitmap"))?;
        position += len;
        let vector = crate::bitmap::Bitmap::from_bytes(row_count, bytes)?;
        if vector.count_ones() != null_count {
            return Err(TableError::corrupt("null bitmap disagrees with null count"));
        }
        vector
    } else {
        crate::bitmap::Bitmap::new(row_count)
    };
    let body = &payload[position..];

    let only_is_null =
        !predicates.is_empty() && predicates.iter().all(|p| matches!(p, Predicate::IsNull));
    let decoded: Vec<Option<Datum>> = if only_is_null {
        vec![None; non_null]
    } else {
        let pushdown = if predicates.is_empty() {
            None
        } else {
            match recipe {
                Recipe::Dictionary => {
                    pushdown_dictionary(column, kind, body, non_null, filter, predicates)?
                }
                Recipe::Rle => pushdown_rle(column, kind, body, non_null, filter, predicates)?,
                Recipe::FrameOfReference => {
                    pushdown_for(column, kind, body, non_null, filter, predicates)?
                }
                _ => None,
            }
        };
        match pushdown {
            Some(values) => values,
            None => {
                let values = decode_all(kind, recipe, body, non_null)?;
                values
                    .into_iter()
                    .map(|datum| {
                        let keep = predicates.iter().all(|p| p.matches(&datum));
                        let pass = filter.is_none_or(|filter| filter(column, &datum));
                        (keep && pass).then_some(datum)
                    })
                    .collect()
            }
        }
    };

    aggregate_decoded(
        column, decoded, nulls, null_count, row_count, predicates, filter,
    )
}

/// Aggregates an encoded chunk directly.
///
/// Numeric chunks are folded from their decoded value codes (the integer sum
/// uses the SIMD kernel) without building one [`Datum`] per cell. Text and
/// bytea recipes fall back to a full decode and the borrowed chunk kernel.
/// The null bitmap is validated but never expanded into values.
pub(crate) fn aggregate_encoded_chunk(
    meta: ChunkMeta<'_>,
    op: crate::aggregate::Aggregate,
) -> Result<crate::aggregate::ChunkAggregate, TableError> {
    let ChunkMeta {
        kind,
        recipe,
        block_lz4,
        null_count,
        row_count,
        payload,
        ..
    } = meta;
    if null_count > row_count {
        return Err(TableError::corrupt("null count exceeds row count"));
    }
    let non_null = row_count - null_count;
    let decompressed;
    let payload = if block_lz4 {
        decompressed = lz4::decompress(payload)?;
        decompressed.as_slice()
    } else {
        payload
    };
    let bitmap_len = if null_count > 0 {
        row_count.div_ceil(8)
    } else {
        0
    };
    let bitmap_bytes = payload
        .get(..bitmap_len)
        .ok_or_else(|| TableError::corrupt("truncated null bitmap"))?;
    if null_count > 0 {
        let bitmap = crate::bitmap::Bitmap::from_bytes(row_count, bitmap_bytes)?;
        if bitmap.count_ones() != null_count {
            return Err(TableError::corrupt("null bitmap disagrees with null count"));
        }
    }
    let body = &payload[bitmap_len..];

    if op == crate::aggregate::Aggregate::Count {
        return Ok(crate::aggregate::ChunkAggregate::Count(non_null as u64));
    }

    if let Some(_codec) = recipe.inner_codec() {
        if recipe == Recipe::Rle {
            return aggregate_rle_encoded(kind, body, non_null, op);
        }
        if recipe == Recipe::Dictionary {
            return aggregate_dictionary_encoded(kind, body, non_null, op);
        }
        let codes = _codec.decode(body)?;
        if codes.len() != non_null {
            return Err(TableError::corrupt("column chunk value count mismatch"));
        }
        return crate::aggregate::aggregate_codes(kind, &codes, op);
    }

    let values = decode_all(kind, recipe, body, non_null)?;
    let chunk: Vec<Option<Datum>> = values.into_iter().map(Some).collect();
    crate::aggregate::aggregate_chunk(&chunk, op)
}

/// Aggregates an encoded chunk, considering only rows marked visible.
///
/// This avoids materializing `Datum` values for numeric columns by decoding
/// integer codes and folding only visible, non-null rows.
pub(crate) fn aggregate_encoded_chunk_masked(
    meta: ChunkMeta<'_>,
    op: crate::aggregate::Aggregate,
    visible: &[bool],
) -> Result<crate::aggregate::ChunkAggregate, TableError> {
    let ChunkMeta {
        kind,
        recipe,
        block_lz4,
        null_count,
        row_count,
        payload,
        ..
    } = meta;
    if null_count > row_count {
        return Err(TableError::corrupt("null count exceeds row count"));
    }
    if visible.len() != row_count {
        return Err(TableError::corrupt("visibility mask length mismatch"));
    }
    let non_null = row_count - null_count;
    let decompressed;
    let payload = if block_lz4 {
        decompressed = lz4::decompress(payload)?;
        decompressed.as_slice()
    } else {
        payload
    };
    let bitmap_len = if null_count > 0 { row_count.div_ceil(8) } else { 0 };
    let bitmap_bytes = payload
        .get(..bitmap_len)
        .ok_or_else(|| TableError::corrupt("truncated null bitmap"))?;
    let null_bitmap = if null_count > 0 {
        let bitmap = crate::bitmap::Bitmap::from_bytes(row_count, bitmap_bytes)?;
        if bitmap.count_ones() != null_count {
            return Err(TableError::corrupt("null bitmap disagrees with null count"));
        }
        Some(bitmap)
    } else {
        None
    };
    let body = &payload[bitmap_len..];

    if op == crate::aggregate::Aggregate::Count {
        let mut count = 0u64;
        for row in 0..row_count {
            if !visible[row] {
                continue;
            }
            if !null_bitmap.as_ref().is_some_and(|b| b.get(row)) {
                count += 1;
            }
        }
        return Ok(crate::aggregate::ChunkAggregate::Count(count));
    }

    if let Some(codec) = recipe.inner_codec() {
        if recipe == Recipe::Dictionary {
            let (dict, codes) = dictionary::decode_entries(body)?;
            if codes.len() != non_null {
                return Err(TableError::corrupt("dictionary code count mismatch"));
            }
            let mut filtered = Vec::with_capacity(codes.len());
            let mut code_index = 0usize;
            for row in 0..row_count {
                if null_bitmap.as_ref().is_some_and(|b| b.get(row)) {
                    continue;
                }
                let code = *codes
                    .get(code_index)
                    .ok_or_else(|| TableError::corrupt("dictionary code count mismatch"))?;
                code_index += 1;
                if !visible[row] {
                    continue;
                }
                let idx = usize::try_from(code)
                    .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
                let value_code = *dict
                    .get(idx)
                    .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?;
                filtered.push(value_code);
            }
            if code_index != codes.len() {
                return Err(TableError::corrupt("dictionary code count mismatch"));
            }
            return crate::aggregate::aggregate_codes(kind, &filtered, op);
        }

        let codes = codec.decode(body)?;
        if codes.len() != non_null {
            return Err(TableError::corrupt("column chunk value count mismatch"));
        }
        let mut filtered = Vec::with_capacity(codes.len());
        let mut code_index = 0usize;
        for row in 0..row_count {
            if null_bitmap.as_ref().is_some_and(|b| b.get(row)) {
                continue;
            }
            let value_code = *codes
                .get(code_index)
                .ok_or_else(|| TableError::corrupt("column chunk value count mismatch"))?;
            code_index += 1;
            if visible[row] {
                filtered.push(value_code);
            }
        }
        if code_index != codes.len() {
            return Err(TableError::corrupt("column chunk value count mismatch"));
        }
        return crate::aggregate::aggregate_codes(kind, &filtered, op);
    }

    let values = decode_all(kind, recipe, body, non_null)?;
    let mut agg = crate::aggregate::ChunkAggregator::new(op);
    let mut value_index = 0usize;
    for row in 0..row_count {
        if null_bitmap.as_ref().is_some_and(|b| b.get(row)) {
            continue;
        }
        let value = values
            .get(value_index)
            .ok_or_else(|| TableError::corrupt("column chunk value count mismatch"))?;
        value_index += 1;
        if !visible[row] {
            continue;
        }
        agg.add_value(value)?;
    }
    if value_index != values.len() {
        return Err(TableError::corrupt("column chunk value count mismatch"));
    }
    Ok(agg.finish())
}

fn aggregate_rle_encoded(
    kind: ColumnKind,
    body: &[u8],
    non_null: usize,
    op: crate::aggregate::Aggregate,
) -> Result<crate::aggregate::ChunkAggregate, TableError> {
    let runs = rle::decode_runs(body)?;
    let mut total = 0usize;
    let mut sum_u64 = 0u64;
    let mut int_extreme: Option<i64> = None;
    let mut float_extreme: Option<f64> = None;
    let mut bool_extreme: Option<bool> = None;
    for (value, run) in runs {
        let run_len = usize::try_from(run).map_err(|_| TableError::corrupt("run length too large"))?;
        total = total
            .checked_add(run_len)
            .ok_or_else(|| TableError::corrupt("run length overflow"))?;
        if total > non_null {
            return Err(TableError::corrupt("RLE run exceeds value count"));
        }
        match op {
            crate::aggregate::Aggregate::Sum => match kind {
                ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => {
                    sum_u64 = sum_u64.wrapping_add(value.wrapping_mul(run));
                }
                ColumnKind::Float4 => {
                    let v = f64::from(f32::from_bits(value as u32));
                    float_extreme = Some(float_extreme.unwrap_or(0.0) + v * (run_len as f64));
                }
                ColumnKind::Float8 => {
                    let v = f64::from_bits(value);
                    float_extreme = Some(float_extreme.unwrap_or(0.0) + v * (run_len as f64));
                }
                _ => {
                    return Err(TableError::invalid_row(
                        "sum is only defined for numeric columns",
                    ));
                }
            },
            crate::aggregate::Aggregate::Min | crate::aggregate::Aggregate::Max => match kind {
                ColumnKind::Bool => {
                    let v = value != 0;
                    bool_extreme = Some(match bool_extreme {
                        None => v,
                        Some(cur) if op == crate::aggregate::Aggregate::Min => cur && v,
                        Some(cur) => cur || v,
                    });
                }
                ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => {
                    let v = value as i64;
                    int_extreme = Some(match int_extreme {
                        None => v,
                        Some(cur) if op == crate::aggregate::Aggregate::Min => cur.min(v),
                        Some(cur) => cur.max(v),
                    });
                }
                ColumnKind::Float4 => {
                    let v = f64::from(f32::from_bits(value as u32));
                    float_extreme = Some(match float_extreme {
                        None => v,
                        Some(cur) if op == crate::aggregate::Aggregate::Min => cur.min(v),
                        Some(cur) => cur.max(v),
                    });
                }
                ColumnKind::Float8 => {
                    let v = f64::from_bits(value);
                    float_extreme = Some(match float_extreme {
                        None => v,
                        Some(cur) if op == crate::aggregate::Aggregate::Min => cur.min(v),
                        Some(cur) => cur.max(v),
                    });
                }
                _ => {
                    return Err(TableError::invalid_row(
                        "min/max is not defined for this column kind",
                    ));
                }
            },
            crate::aggregate::Aggregate::Count => {}
        }
    }
    if total != non_null {
        return Err(TableError::corrupt("RLE value count mismatch"));
    }
    if non_null == 0 {
        return Ok(crate::aggregate::ChunkAggregate::Empty);
    }
    Ok(match op {
        crate::aggregate::Aggregate::Sum => match kind {
            ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => {
                crate::aggregate::ChunkAggregate::Integer(sum_u64 as i64)
            }
            ColumnKind::Float4 | ColumnKind::Float8 => {
                crate::aggregate::ChunkAggregate::Float(float_extreme.unwrap_or(0.0))
            }
            _ => return Err(TableError::invalid_row("sum is only defined for numeric columns")),
        },
        crate::aggregate::Aggregate::Min | crate::aggregate::Aggregate::Max => match kind {
            ColumnKind::Bool => crate::aggregate::ChunkAggregate::Boolean(bool_extreme.unwrap_or(false)),
            ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => {
                crate::aggregate::ChunkAggregate::Integer(int_extreme.unwrap_or(0))
            }
            ColumnKind::Float4 | ColumnKind::Float8 => {
                crate::aggregate::ChunkAggregate::Float(float_extreme.unwrap_or(0.0))
            }
            _ => return Err(TableError::invalid_row("min/max is not defined for this column kind")),
        },
        crate::aggregate::Aggregate::Count => crate::aggregate::ChunkAggregate::Count(non_null as u64),
    })
}

fn aggregate_dictionary_encoded(
    kind: ColumnKind,
    body: &[u8],
    non_null: usize,
    op: crate::aggregate::Aggregate,
) -> Result<crate::aggregate::ChunkAggregate, TableError> {
    let (dict, codes) = dictionary::decode_entries(body)?;
    if codes.len() != non_null {
        return Err(TableError::corrupt("dictionary code count mismatch"));
    }
    // Aggregate by scanning codes but avoid expanding to a separate values vector beyond what decode_entries returned.
    // For min/max on integers we can also consider only referenced dict entries, but scanning codes is cheap and simple.
    match op {
        crate::aggregate::Aggregate::Sum => match kind {
            ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => {
                let mut sum = 0u64;
                for &code in &codes {
                    let idx = usize::try_from(code)
                        .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
                    let v = *dict
                        .get(idx)
                        .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?;
                    sum = sum.wrapping_add(v);
                }
                Ok(crate::aggregate::ChunkAggregate::Integer(sum as i64))
            }
            ColumnKind::Float4 => {
                let mut sum = 0.0f64;
                for &code in &codes {
                    let idx = usize::try_from(code)
                        .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
                    let v = *dict
                        .get(idx)
                        .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?;
                    sum += f64::from(f32::from_bits(v as u32));
                }
                Ok(crate::aggregate::ChunkAggregate::Float(sum))
            }
            ColumnKind::Float8 => {
                let mut sum = 0.0f64;
                for &code in &codes {
                    let idx = usize::try_from(code)
                        .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
                    let v = *dict
                        .get(idx)
                        .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?;
                    sum += f64::from_bits(v);
                }
                Ok(crate::aggregate::ChunkAggregate::Float(sum))
            }
            _ => Err(TableError::invalid_row("sum is only defined for numeric columns")),
        },
        crate::aggregate::Aggregate::Min | crate::aggregate::Aggregate::Max => {
            if codes.is_empty() {
                return Ok(crate::aggregate::ChunkAggregate::Empty);
            }
            // Scan referenced values only.
            let mut it = codes.iter();
            let first_code = *it.next().unwrap();
            let first_idx = usize::try_from(first_code)
                .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
            let first = *dict
                .get(first_idx)
                .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?;
            match kind {
                ColumnKind::Bool => {
                    let mut best = first != 0;
                    for &code in it {
                        let idx = usize::try_from(code)
                            .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
                        let v = *dict
                            .get(idx)
                            .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?
                            != 0;
                        best = if op == crate::aggregate::Aggregate::Min { best && v } else { best || v };
                    }
                    Ok(crate::aggregate::ChunkAggregate::Boolean(best))
                }
                ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => {
                    let mut best = first as i64;
                    for &code in it {
                        let idx = usize::try_from(code)
                            .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
                        let v = *dict
                            .get(idx)
                            .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?
                            as i64;
                        best = if op == crate::aggregate::Aggregate::Min { best.min(v) } else { best.max(v) };
                    }
                    Ok(crate::aggregate::ChunkAggregate::Integer(best))
                }
                ColumnKind::Float4 => {
                    let mut best = f64::from(f32::from_bits(first as u32));
                    for &code in it {
                        let idx = usize::try_from(code)
                            .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
                        let v = f64::from(f32::from_bits(
                            *dict
                                .get(idx)
                                .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?
                                as u32,
                        ));
                        best = if op == crate::aggregate::Aggregate::Min { best.min(v) } else { best.max(v) };
                    }
                    Ok(crate::aggregate::ChunkAggregate::Float(best))
                }
                ColumnKind::Float8 => {
                    let mut best = f64::from_bits(first);
                    for &code in it {
                        let idx = usize::try_from(code)
                            .map_err(|_| TableError::corrupt("dictionary code does not fit"))?;
                        let v = f64::from_bits(
                            *dict
                                .get(idx)
                                .ok_or_else(|| TableError::corrupt("dictionary code out of range"))?,
                        );
                        best = if op == crate::aggregate::Aggregate::Min { best.min(v) } else { best.max(v) };
                    }
                    Ok(crate::aggregate::ChunkAggregate::Float(best))
                }
                _ => Err(TableError::invalid_row("min/max is not defined for this column kind")),
            }
        }
        crate::aggregate::Aggregate::Count => Ok(crate::aggregate::ChunkAggregate::Count(non_null as u64)),
    }
}

fn aggregate_decoded(
    column: usize,
    decoded: Vec<Option<Datum>>,
    nulls: crate::bitmap::Bitmap,
    null_count: usize,
    row_count: usize,
    predicates: &[Predicate],
    filter: Option<&DatumFilter<'_>>,
) -> Result<Vec<Option<Datum>>, TableError> {
    if decoded.len() != row_count - null_count {
        return Err(TableError::corrupt("column chunk value count mismatch"));
    }
    let null_keep = predicates.iter().all(|p| p.matches(&Datum::Null));
    let mut values = decoded.into_iter();
    let mut out = Vec::with_capacity(row_count);
    for index in 0..row_count {
        if nulls.get(index) {
            let keep = null_keep && filter.is_none_or(|filter| filter(column, &Datum::Null));
            out.push(keep.then_some(Datum::Null));
        } else {
            out.push(
                values
                    .next()
                    .ok_or_else(|| TableError::corrupt("missing column value"))?,
            );
        }
    }
    Ok(out)
}

/// A bounds-checked little-endian reader used by the part footer.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.position == self.bytes.len()
    }

    pub(crate) fn peek_u8(&self) -> Result<u8, TableError> {
        self.bytes
            .get(self.position)
            .copied()
            .ok_or_else(|| TableError::corrupt("truncated part footer"))
    }

    pub(crate) fn u8(&mut self) -> Result<u8, TableError> {
        let value = self.peek_u8()?;
        self.position += 1;
        Ok(value)
    }

    pub(crate) fn u32(&mut self) -> Result<u32, TableError> {
        let bytes = self.bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, TableError> {
        let bytes = self.bytes(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(array))
    }

    pub(crate) fn varint(&mut self) -> Result<u64, TableError> {
        let (value, used) = decode_u64(&self.bytes[self.position..])?;
        self.position += used;
        Ok(value)
    }

    pub(crate) fn varint_usize(&mut self) -> Result<usize, TableError> {
        let value = self.varint()?;
        usize::try_from(value).map_err(|_| TableError::corrupt("length does not fit usize"))
    }

    pub(crate) fn bytes(&mut self, len: usize) -> Result<&'a [u8], TableError> {
        let end = self
            .position
            .checked_add(len)
            .ok_or_else(|| TableError::corrupt("footer length overflow"))?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or_else(|| TableError::corrupt("truncated part footer"))?;
        self.position = end;
        Ok(slice)
    }
}

/// Appends a fixed little-endian `u32`.
pub(crate) fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Appends a fixed little-endian `u64`.
pub(crate) fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Validates that a count is within the AM's allocation limit.
pub(crate) fn check_count(count: usize) -> Result<(), TableError> {
    if count > MAX_VALUES {
        return Err(TableError::corrupt("declared count is too large"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_forced(recipe: Recipe, kind: ColumnKind, values: &[Datum]) -> Vec<Datum> {
        let non_null: Vec<&Datum> = values.iter().filter(|value| !value.is_null()).collect();
        let codes: Vec<u64> = non_null.iter().map(|value| value_code(value)).collect();
        let body = encode_recipe(&non_null, &codes, recipe).expect("encode");
        let decoded = decode_chunk(
            ChunkMeta {
                column: 0,
                kind,
                recipe,
                block_lz4: false,
                null_count: 0,
                row_count: values.len(),
                payload: &body,
            },
            None,
            &[],
        )
        .expect("decode");
        decoded
            .into_iter()
            .map(|value| value.expect("kept"))
            .collect()
    }

    #[test]
    fn every_recipe_roundtrips() {
        let ints = vec![
            Datum::Int8(0),
            Datum::Int8(1),
            Datum::Int8(1),
            Datum::Int8(2),
            Datum::Int8(3),
            Datum::Int8(5),
        ];
        for recipe in [
            Recipe::Varint,
            Recipe::BitPack,
            Recipe::FrameOfReference,
            Recipe::Delta,
            Recipe::DeltaOfDelta,
            Recipe::Rle,
            Recipe::Dictionary,
        ] {
            assert_eq!(
                decode_forced(recipe, ColumnKind::Int8, &ints),
                ints,
                "{recipe:?}"
            );
        }
        let floats = vec![
            Datum::Float8(1.0),
            Datum::Float8(1.5),
            Datum::Float8(2.0),
            Datum::Float8(2.5),
        ];
        assert_eq!(
            decode_forced(Recipe::Gorilla, ColumnKind::Float8, &floats),
            floats
        );
        let texts = vec![
            Datum::Text("alpha".into()),
            Datum::Text("beta".into()),
            Datum::Text("alphabet".into()),
        ];
        assert_eq!(decode_forced(Recipe::Fsst, ColumnKind::Text, &texts), texts);
        let bytes = vec![Datum::Bytea(vec![0, 1]), Datum::Bytea(vec![2, 3, 4])];
        assert_eq!(decode_forced(Recipe::Lz4, ColumnKind::Bytea, &bytes), bytes);
    }

    #[test]
    fn lz4_stage_is_applied_only_when_smaller() {
        let zeros = vec![0u8; 4096];
        let (payload, applied) =
            maybe_lz4(Recipe::BitPack, zeros.clone(), CompressionPolicy::Auto, 0.0).expect("stage");
        assert!(applied);
        assert!(payload.len() < zeros.len());

        let mut state = 0x1234_5678u64;
        let random: Vec<u8> = (0..4096)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) as u8
            })
            .collect();
        let (payload, applied) = maybe_lz4(
            Recipe::BitPack,
            random.clone(),
            CompressionPolicy::Auto,
            0.0,
        )
        .expect("stage");
        assert!(!applied);
        assert_eq!(payload, random);

        let (payload, applied) =
            maybe_lz4(Recipe::Lz4, zeros, CompressionPolicy::Auto, 0.0).expect("stage");
        assert!(!applied);
        assert_eq!(payload.len(), 4096);
    }

    #[test]
    fn recipe_choice_is_deterministic() {
        let values: Vec<Datum> = (0..200).map(|value| Datum::Int8(value * 37 % 91)).collect();
        let first = encode_chunk(&values).expect("encode");
        let second = encode_chunk(&values).expect("encode");
        assert_eq!(first.recipe, second.recipe);
        assert_eq!(first.lz4, second.lz4);
        assert_eq!(first.payload, second.payload);
    }
}
