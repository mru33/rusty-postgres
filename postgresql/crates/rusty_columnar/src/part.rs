//! Columnar part format: chunk data, footer directory, zone maps and delete
//! vector, stored through [`RelationFile`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusty_storage::{PAGE_SIZE, Page, RelationFile, crc32c};
use rusty_types::Datum;

use crate::bitmap::DeleteVector;
use crate::bloom::BloomFilter;
use crate::column::{
    ChunkMeta, ColumnKind, Reader, Recipe, ZoneMap, ZoneValue, check_count, put_u32, put_u64,
};
use crate::error::TableError;
use crate::part_codec::{NONCE_LEN, NoEncryption, PartCodec, TAG_LEN};
use crate::statistics::TableStatistics;
use crate::varint::write_u64;

/// Magic stored at the start of the first storage page of every part.
pub const PART_MAGIC: [u8; 8] = *b"RCPART01";
/// Magic stored at the start of every part footer.
pub const FOOTER_MAGIC: [u8; 8] = *b"RCLMNFTR";
/// Current part format version.
pub const PART_VERSION: u32 = 3;

const STORAGE_HEADER_LEN: usize = 16;
const CHECKSUM_LEN: usize = 4;
const FOOTER_LEN_LEN: usize = 8;
const TRAILER_LEN: usize = TAG_LEN + CHECKSUM_LEN + FOOTER_LEN_LEN;

/// Descriptor of one column chunk inside a row group.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkDescriptor {
    /// Column index in the table schema.
    pub column: u32,
    /// Logical type of the stored values.
    pub kind: ColumnKind,
    /// Encoding recipe chosen for the chunk.
    pub recipe: Recipe,
    /// Whether the LZ4 block stage was applied on top of the recipe.
    pub lz4: bool,
    /// Absolute byte offset of the chunk payload in the part blob.
    pub data_offset: u64,
    /// Logical (uncompressed) size of the values in bytes.
    pub raw_len: u64,
    /// Length of the recipe payload before the LZ4 block stage.
    pub encoded_len: u64,
    /// Length of the payload actually stored in the part.
    pub stored_len: u64,
    /// Number of null values in the chunk.
    pub null_count: u64,
    /// Minimum and maximum non-null values.
    pub zone_map: ZoneMap,
    /// Bloom filter over the non-null values, if one was built.
    pub bloom: Option<BloomFilter>,
    /// GIN-style token index for text values, if one was built.
    pub token_index: Option<crate::token::TokenIndex>,
}

/// Per-row MVCC metadata chunks of one row group.
///
/// The three arrays hold `xmin`, `xmax` and `cid` for every row in the group.
/// They are ordinary column chunks encoded with the same recipe cascade as user
/// columns: `xmin` usually forms long runs, `xmax` is mostly zero, and `cid` is
/// small. At 8 bytes of raw input per array, a row group carries 24 bytes of
/// raw MVCC metadata per row before compression.
#[derive(Debug, Clone, PartialEq)]
pub struct MvccChunks {
    /// Inserting transaction id per row.
    pub xmin: ChunkDescriptor,
    /// Deleting or updating transaction id per row (0 when none).
    pub xmax: ChunkDescriptor,
    /// Command id of the last change per row.
    pub cid: ChunkDescriptor,
}

impl MvccChunks {
    /// The three descriptors in `xmin`, `xmax`, `cid` order.
    #[must_use]
    pub fn all(&self) -> [&ChunkDescriptor; 3] {
        [&self.xmin, &self.xmax, &self.cid]
    }

    /// Raw logical bytes of the metadata.
    #[must_use]
    pub fn raw_bytes(&self) -> u64 {
        self.all().iter().map(|chunk| chunk.raw_len).sum()
    }

    /// Encoded bytes before the LZ4 block stage.
    #[must_use]
    pub fn encoded_bytes(&self) -> u64 {
        self.all().iter().map(|chunk| chunk.encoded_len).sum()
    }

    /// Bytes actually stored after the LZ4 block stage.
    #[must_use]
    pub fn stored_bytes(&self) -> u64 {
        self.all().iter().map(|chunk| chunk.stored_len).sum()
    }
}

/// Directory entry for one row group.
#[derive(Debug, Clone, PartialEq)]
pub struct RowGroupDirectory {
    /// Global row number of the first row in the group.
    pub first_row: u64,
    /// Number of rows in the group.
    pub row_count: u64,
    /// One descriptor per column, ordered by column index.
    pub chunks: Vec<ChunkDescriptor>,
    /// Per-row MVCC metadata, or `None` for a part without it.
    pub mvcc: Option<MvccChunks>,
}

/// Everything stored at the end of a part.
#[derive(Debug, Clone, PartialEq)]
pub struct PartFooter {
    /// Format version.
    pub version: u32,
    /// Number of columns in the table.
    pub column_count: u32,
    /// Total rows in the part, including deleted rows.
    pub total_rows: u64,
    /// Oldest `xmin` at the last vacuum, or 0 when never vacuumed.
    pub vacuum_horizon: u32,
    /// Codec tag for the data region (0 plain, 1 ChaCha20-Poly1305).
    pub codec: u8,
    /// Key identifier of the encryption key.
    pub key_id: u32,
    /// AEAD nonce of the data region.
    pub nonce: [u8; NONCE_LEN],
    /// Row-group directory.
    pub row_groups: Vec<RowGroupDirectory>,
    /// Deleted row positions with their deleting transaction ids.
    pub delete_vector: DeleteVector,
    /// Planner statistics last written for this part.
    pub statistics: Option<TableStatistics>,
}

fn write_descriptor(out: &mut Vec<u8>, chunk: &ChunkDescriptor) {
    put_u32(out, chunk.column);
    out.push(chunk.kind.tag());
    out.push(chunk.recipe.tag());
    out.push(u8::from(chunk.lz4));
    put_u64(out, chunk.data_offset);
    put_u64(out, chunk.raw_len);
    put_u64(out, chunk.encoded_len);
    put_u64(out, chunk.stored_len);
    put_u64(out, chunk.null_count);
    chunk.zone_map.encode(out);
    match &chunk.bloom {
        Some(bloom) => {
            out.push(1);
            bloom.encode(out);
        }
        None => out.push(0),
    }
    match &chunk.token_index {
        Some(index) => {
            out.push(1);
            index.encode(out);
        }
        None => out.push(0),
    }
}

fn read_descriptor(reader: &mut Reader<'_>, row_count: u64) -> Result<ChunkDescriptor, TableError> {
    let column = reader.u32()?;
    let kind = ColumnKind::from_tag(reader.u8()?)?;
    let recipe = Recipe::from_tag(reader.u8()?)?;
    let lz4 = match reader.u8()? {
        0 => false,
        1 => true,
        _ => return Err(TableError::corrupt("invalid LZ4 flag")),
    };
    let data_offset = reader.u64()?;
    let raw_len = reader.u64()?;
    let encoded_len = reader.u64()?;
    let stored_len = reader.u64()?;
    let null_count = reader.u64()?;
    if null_count > row_count {
        return Err(TableError::corrupt("chunk null count exceeds row count"));
    }
    if stored_len > encoded_len {
        return Err(TableError::corrupt(
            "stored chunk is larger than its encoding",
        ));
    }
    if lz4 {
        if stored_len >= encoded_len {
            return Err(TableError::corrupt(
                "LZ4 flag set without a smaller payload",
            ));
        }
    } else if stored_len != encoded_len {
        return Err(TableError::corrupt("stored length differs without LZ4"));
    }
    let zone_map = ZoneMap::decode(reader)?;
    let bloom = match reader.u8()? {
        0 => None,
        1 => {
            let bit_len = reader.varint()?;
            let hashes = reader.u8()?;
            let len = reader.varint_usize()?;
            let bits = reader.bytes(len)?.to_vec();
            Some(BloomFilter::from_raw(bit_len, hashes, bits)?)
        }
        _ => return Err(TableError::corrupt("invalid Bloom filter flag")),
    };
    let token_index = match reader.u8()? {
        0 => None,
        1 => Some(crate::token::TokenIndex::decode(reader)?),
        _ => return Err(TableError::corrupt("invalid token index flag")),
    };
    Ok(ChunkDescriptor {
        column,
        kind,
        recipe,
        lz4,
        data_offset,
        raw_len,
        encoded_len,
        stored_len,
        null_count,
        zone_map,
        bloom,
        token_index,
    })
}

impl PartFooter {
    /// Serializes the footer (without checksum or trailing length).
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&FOOTER_MAGIC);
        put_u32(&mut out, self.version);
        put_u32(&mut out, self.column_count);
        put_u64(&mut out, self.total_rows);
        put_u32(&mut out, self.vacuum_horizon);
        out.push(self.codec);
        put_u32(&mut out, self.key_id);
        out.extend_from_slice(&self.nonce);
        put_u32(&mut out, self.row_groups.len() as u32);
        for row_group in &self.row_groups {
            put_u64(&mut out, row_group.first_row);
            put_u64(&mut out, row_group.row_count);
            put_u32(&mut out, row_group.chunks.len() as u32);
            for chunk in &row_group.chunks {
                write_descriptor(&mut out, chunk);
            }
            match &row_group.mvcc {
                Some(mvcc) => {
                    out.push(1);
                    for chunk in mvcc.all() {
                        write_descriptor(&mut out, chunk);
                    }
                }
                None => out.push(0),
            }
        }
        let delete = self.delete_vector.encode();
        write_u64(&mut out, self.delete_vector.len() as u64);
        write_u64(&mut out, delete.len() as u64);
        out.extend_from_slice(&delete);
        match &self.statistics {
            Some(statistics) => {
                out.push(1);
                statistics.encode(&mut out);
            }
            None => out.push(0),
        }
        out
    }

    /// Parses and validates a footer.
    pub fn parse(bytes: &[u8]) -> Result<Self, TableError> {
        let mut reader = Reader::new(bytes);
        let magic = reader.bytes(8)?;
        if magic != FOOTER_MAGIC {
            return Err(TableError::corrupt("bad part footer magic"));
        }
        let version = reader.u32()?;
        if version != PART_VERSION {
            return Err(TableError::corrupt(format!(
                "unsupported part version {version}"
            )));
        }
        let column_count = reader.u32()? as usize;
        check_count(column_count)?;
        let total_rows = reader.u64()?;
        let vacuum_horizon = reader.u32()?;
        let codec = reader.u8()?;
        if codec > 1 {
            return Err(TableError::corrupt("unknown part codec"));
        }
        let key_id = reader.u32()?;
        let nonce = {
            let bytes = reader.bytes(NONCE_LEN)?;
            let mut nonce = [0u8; NONCE_LEN];
            nonce.copy_from_slice(bytes);
            nonce
        };
        let row_group_count = reader.u32()? as usize;
        check_count(row_group_count)?;
        let mut row_groups = Vec::with_capacity(row_group_count);
        let mut expected_first = 0u64;
        for _ in 0..row_group_count {
            let first_row = reader.u64()?;
            let row_count = reader.u64()?;
            if first_row != expected_first {
                return Err(TableError::corrupt("row group directory is not contiguous"));
            }
            expected_first = expected_first
                .checked_add(row_count)
                .ok_or_else(|| TableError::corrupt("row count overflow"))?;
            let chunk_count = reader.u32()? as usize;
            if chunk_count != column_count {
                return Err(TableError::corrupt(
                    "row group does not have one chunk per column",
                ));
            }
            let mut chunks = Vec::with_capacity(chunk_count);
            for index in 0..chunk_count {
                let chunk = read_descriptor(&mut reader, row_count)?;
                if chunk.column as usize != index {
                    return Err(TableError::corrupt("chunk columns are out of order"));
                }
                chunks.push(chunk);
            }
            let mvcc = match reader.u8()? {
                0 => None,
                1 => Some(MvccChunks {
                    xmin: read_descriptor(&mut reader, row_count)?,
                    xmax: read_descriptor(&mut reader, row_count)?,
                    cid: read_descriptor(&mut reader, row_count)?,
                }),
                _ => return Err(TableError::corrupt("invalid MVCC metadata flag")),
            };
            row_groups.push(RowGroupDirectory {
                first_row,
                row_count,
                chunks,
                mvcc,
            });
        }
        if expected_first != total_rows {
            return Err(TableError::corrupt(
                "row group directory does not cover all rows",
            ));
        }
        let delete_len = reader.varint_usize()?;
        if delete_len as u64 != total_rows {
            return Err(TableError::corrupt(
                "delete vector length does not match row count",
            ));
        }
        let delete_bytes_len = reader.varint_usize()?;
        let delete_bytes = reader.bytes(delete_bytes_len)?;
        let delete_vector = DeleteVector::decode(delete_len, delete_bytes)?;
        let statistics = match reader.u8()? {
            0 => None,
            1 => Some(TableStatistics::decode(&mut reader)?),
            _ => return Err(TableError::corrupt("invalid statistics flag")),
        };
        if !reader.is_empty() {
            return Err(TableError::corrupt("trailing bytes in part footer"));
        }
        Ok(Self {
            version,
            column_count: column_count as u32,
            total_rows,
            vacuum_horizon,
            codec,
            key_id,
            nonce,
            row_groups,
            delete_vector,
            statistics,
        })
    }

    /// Sum of the encoded chunk sizes.
    #[must_use]
    pub fn encoded_bytes(&self) -> u64 {
        self.row_groups
            .iter()
            .flat_map(|group| group.chunks.iter())
            .map(|chunk| chunk.encoded_len)
            .sum()
    }

    /// Sum of the stored chunk sizes, after the LZ4 block stage.
    #[must_use]
    pub fn stored_chunk_bytes(&self) -> u64 {
        self.row_groups
            .iter()
            .flat_map(|group| group.chunks.iter())
            .map(|chunk| chunk.stored_len)
            .sum()
    }

    /// Raw bytes of the MVCC metadata arrays.
    #[must_use]
    pub fn mvcc_raw_bytes(&self) -> u64 {
        self.row_groups
            .iter()
            .filter_map(|group| group.mvcc.as_ref())
            .map(MvccChunks::raw_bytes)
            .sum()
    }

    /// Encoded bytes of the MVCC metadata arrays.
    #[must_use]
    pub fn mvcc_encoded_bytes(&self) -> u64 {
        self.row_groups
            .iter()
            .filter_map(|group| group.mvcc.as_ref())
            .map(MvccChunks::encoded_bytes)
            .sum()
    }

    /// Stored bytes of the MVCC metadata arrays.
    #[must_use]
    pub fn mvcc_stored_bytes(&self) -> u64 {
        self.row_groups
            .iter()
            .filter_map(|group| group.mvcc.as_ref())
            .map(MvccChunks::stored_bytes)
            .sum()
    }
}

/// A parsed part kept in memory by the table.
#[derive(Debug, Clone)]
pub struct Part {
    id: u64,
    path: PathBuf,
    footer: PartFooter,
    stored_bytes: u64,
    codec: Arc<dyn PartCodec>,
}

impl Part {
    /// Opens an unencrypted part and parses its footer.
    pub fn open(id: u64, path: impl AsRef<Path>) -> Result<Self, TableError> {
        Self::open_with_codec(id, path, Arc::new(NoEncryption))
    }

    /// Opens a part with the codec that can decrypt its data region.
    pub fn open_with_codec(
        id: u64,
        path: impl AsRef<Path>,
        codec: Arc<dyn PartCodec>,
    ) -> Result<Self, TableError> {
        let path = path.as_ref().to_path_buf();
        let blob = read_part_bytes(&path)?;
        let parsed = parse_part_blob(&blob)?;
        if parsed.footer.codec != codec.codec_tag() {
            return Err(TableError::WrongKey(parsed.footer.key_id));
        }
        if parsed.footer.codec != 0 && parsed.footer.key_id != codec.key_id() {
            return Err(TableError::WrongKey(parsed.footer.key_id));
        }
        Ok(Self {
            id,
            path,
            footer: parsed.footer,
            stored_bytes: blob.len() as u64,
            codec,
        })
    }

    /// Stable part identifier.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Path of the relation file backing the part.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Parsed footer.
    #[must_use]
    pub fn footer(&self) -> &PartFooter {
        &self.footer
    }

    /// Mutable footer, for delete-vector updates.
    pub fn footer_mut(&mut self) -> &mut PartFooter {
        &mut self.footer
    }

    /// Number of rows in the part, including deleted rows.
    #[must_use]
    pub fn row_count(&self) -> u64 {
        self.footer.total_rows
    }

    /// Bytes occupied by the stored part.
    #[must_use]
    pub fn stored_bytes(&self) -> u64 {
        self.stored_bytes
    }

    fn read_plaintext(&self) -> Result<(Vec<u8>, PartFooter, [u8; TAG_LEN]), TableError> {
        let raw = read_part_bytes(&self.path)?;
        let parsed = parse_part_blob(&raw)?;
        if parsed.footer.codec != self.codec.codec_tag() {
            return Err(TableError::WrongKey(parsed.footer.key_id));
        }
        if parsed.footer.codec != 0 && parsed.footer.key_id != self.codec.key_id() {
            return Err(TableError::WrongKey(parsed.footer.key_id));
        }
        let mut data = raw[..parsed.data_len].to_vec();
        if parsed.footer.codec != 0 {
            let footer_end = raw.len() - TRAILER_LEN;
            let aad = &raw[parsed.data_len..footer_end];
            self.codec
                .decrypt(&parsed.footer.nonce, aad, &mut data, &parsed.tag)?;
        }
        Ok((data, parsed.footer, parsed.tag))
    }

    /// Reads the logical part blob with its data region decrypted.
    pub fn read_blob(&self) -> Result<Vec<u8>, TableError> {
        let (data, footer, _) = self.read_plaintext()?;
        Ok(assemble_part(&data, &footer))
    }

    /// Statistics for every column in the part.
    #[must_use]
    pub fn stats(&self) -> PartStats {
        PartStats::from_footer(&self.footer, self.stored_bytes)
    }

    /// Rewrites the part with its current footer (used after deletes).
    pub fn rewrite_footer(&mut self) -> Result<(), TableError> {
        let (data, _, _) = self.read_plaintext()?;
        let updated = assemble_part_with_codec(&data, &self.footer, self.codec.as_ref())?;
        write_part_bytes(&self.path, &updated)?;
        self.stored_bytes = updated.len() as u64;
        Ok(())
    }

    /// Validates the footer, checksum, zone maps, Bloom filters and MVCC
    /// metadata of this part.
    pub fn verify(&self) -> Result<(), TableError> {
        let blob = self.read_blob()?;
        let parsed = parse_part_blob(&blob)?;
        let footer = &parsed.footer;
        for group in &footer.row_groups {
            let row_count = group.row_count as usize;
            let mvcc = group
                .mvcc
                .as_ref()
                .ok_or_else(|| TableError::corrupt("row group has no MVCC metadata"))?;
            let xmin = decode_meta_chunk(&blob, &mvcc.xmin, row_count)?;
            let xmax = decode_meta_chunk(&blob, &mvcc.xmax, row_count)?;
            let _cid = decode_meta_chunk(&blob, &mvcc.cid, row_count)?;
            for chunk in &group.chunks {
                verify_zone_map(&chunk.zone_map)?;
                let decoded = crate::column::decode_chunk(
                    ChunkMeta {
                        column: chunk.column as usize,
                        kind: chunk.kind,
                        recipe: chunk.recipe,
                        block_lz4: chunk.lz4,
                        null_count: chunk.null_count as usize,
                        row_count,
                        payload: chunk_bytes(&blob, chunk)?,
                    },
                    None,
                    &[],
                )?;
                if decoded.len() != row_count {
                    return Err(TableError::corrupt("chunk row count mismatch"));
                }
                let values: Vec<Datum> = decoded
                    .into_iter()
                    .map(|value| value.ok_or_else(|| TableError::corrupt("missing value")))
                    .collect::<Result<_, _>>()?;
                if let Some(bloom) = &chunk.bloom {
                    verify_bloom(bloom, chunk.kind, &values)?;
                }
                if let Some(index) = &chunk.token_index {
                    verify_token_index(index, &values)?;
                }
            }
            for row in 0..row_count {
                if xmin[row] == 0 {
                    return Err(TableError::corrupt("row has no inserting xid"));
                }
                if let Some(delete_xmax) = footer.delete_vector.xmax(row) {
                    if xmax[row] != 0 && xmax[row] != delete_xmax {
                        return Err(TableError::corrupt(
                            "delete vector xmax disagrees with row metadata",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

fn chunk_bytes<'a>(blob: &'a [u8], chunk: &ChunkDescriptor) -> Result<&'a [u8], TableError> {
    let start = usize::try_from(chunk.data_offset)
        .map_err(|_| TableError::corrupt("chunk offset does not fit"))?;
    let len = usize::try_from(chunk.stored_len)
        .map_err(|_| TableError::corrupt("chunk length does not fit"))?;
    let end = start
        .checked_add(len)
        .ok_or_else(|| TableError::corrupt("chunk range overflow"))?;
    blob.get(start..end)
        .ok_or_else(|| TableError::corrupt("chunk range outside part"))
}

fn decode_meta_chunk(
    blob: &[u8],
    chunk: &ChunkDescriptor,
    row_count: usize,
) -> Result<Vec<u32>, TableError> {
    let decoded = crate::column::decode_chunk(
        ChunkMeta {
            column: chunk.column as usize,
            kind: chunk.kind,
            recipe: chunk.recipe,
            block_lz4: chunk.lz4,
            null_count: chunk.null_count as usize,
            row_count,
            payload: chunk_bytes(blob, chunk)?,
        },
        None,
        &[],
    )?;
    let mut out = Vec::with_capacity(row_count);
    for value in decoded {
        match value {
            Some(Datum::Int8(raw)) => out.push(
                u32::try_from(raw)
                    .map_err(|_| TableError::corrupt("MVCC metadata does not fit u32"))?,
            ),
            _ => return Err(TableError::corrupt("invalid MVCC metadata value")),
        }
    }
    if out.len() != row_count {
        return Err(TableError::corrupt("MVCC metadata count mismatch"));
    }
    Ok(out)
}

fn verify_zone_map(zone: &ZoneMap) -> Result<(), TableError> {
    match (&zone.min, &zone.max) {
        (None, None) => Ok(()),
        (Some(min), Some(max)) => {
            let valid = match (min, max) {
                (ZoneValue::Bool(a), ZoneValue::Bool(b)) => a <= b,
                (ZoneValue::Int(a), ZoneValue::Int(b)) => a <= b,
                (ZoneValue::Float(a), ZoneValue::Float(b)) => a <= b || a.is_nan() || b.is_nan(),
                (ZoneValue::Text(a), ZoneValue::Text(b)) => a <= b,
                _ => false,
            };
            if valid {
                Ok(())
            } else {
                Err(TableError::corrupt("zone map bounds are inconsistent"))
            }
        }
        _ => Err(TableError::corrupt("zone map has only one bound")),
    }
}

fn verify_token_index(
    index: &crate::token::TokenIndex,
    values: &[Datum],
) -> Result<(), TableError> {
    if index.rows() as usize != values.len() {
        return Err(TableError::corrupt("token index row count mismatch"));
    }
    for (row, value) in values.iter().enumerate() {
        let text = match value {
            Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text) => text,
            _ => continue,
        };
        for token in crate::token::tokenize(text) {
            if !index.posting(&token).contains(&(row as u32)) {
                return Err(TableError::corrupt("token index misses a stored token"));
            }
        }
    }
    Ok(())
}

fn verify_bloom(bloom: &BloomFilter, kind: ColumnKind, values: &[Datum]) -> Result<(), TableError> {
    if bloom.bit_len() == 0 || bloom.hashes() == 0 {
        return Err(TableError::corrupt("empty Bloom filter"));
    }
    for value in values {
        let present = match value {
            Datum::Bool(value) => bloom.might_contain_u64(kind.tag(), u64::from(*value)),
            Datum::Int2(value) => bloom.might_contain_u64(kind.tag(), i64::from(*value) as u64),
            Datum::Int4(value) => bloom.might_contain_u64(kind.tag(), i64::from(*value) as u64),
            Datum::Int8(value) => bloom.might_contain_u64(kind.tag(), *value as u64),
            Datum::Float4(value) => bloom.might_contain_u64(kind.tag(), u64::from(value.to_bits())),
            Datum::Float8(value) => bloom.might_contain_u64(kind.tag(), value.to_bits()),
            Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text) => {
                bloom.might_contain(kind.tag(), text.as_bytes())
            }
            Datum::Bytea(bytes) => bloom.might_contain(kind.tag(), bytes),
            _ => true,
        };
        if !present {
            return Err(TableError::corrupt("Bloom filter misses a stored value"));
        }
    }
    Ok(())
}

/// Per-column statistics of a part.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnStats {
    /// Column index.
    pub column: usize,
    /// Number of chunks contributing to the column.
    pub chunks: u64,
    /// Rows in the column, including nulls.
    pub rows: u64,
    /// Null values.
    pub null_count: u64,
    /// Logical bytes of the column.
    pub raw_bytes: u64,
    /// Bytes after the recipe, before the LZ4 block stage.
    pub encoded_bytes: u64,
    /// Bytes after the LZ4 block stage.
    pub compressed_bytes: u64,
    /// Bytes attributed to the column on storage, including its share of the
    /// footer and page overhead.
    pub stored_bytes: u64,
    /// Recipes chosen for the column's chunks, in row-group order.
    pub recipes: Vec<Recipe>,
    /// Number of chunks whose payload was shrunk by LZ4.
    pub lz4_chunks: u64,
    /// `raw_bytes / encoded_bytes`, or 1.0 for an empty column.
    pub compression_ratio: f64,
}

impl ColumnStats {
    /// Compression ratio of the column (`raw / encoded`).
    #[must_use]
    pub fn ratio(&self) -> f64 {
        self.compression_ratio
    }

    /// Recipe of the first chunk, if any.
    #[must_use]
    pub fn primary_recipe(&self) -> Option<Recipe> {
        self.recipes.first().copied()
    }
}

/// Statistics for a whole part.
#[derive(Debug, Clone, PartialEq)]
pub struct PartStats {
    /// Bytes occupied by the part on storage.
    pub stored_bytes: u64,
    /// Rows in the part, including deleted rows.
    pub row_count: u64,
    /// Rows marked deleted.
    pub deleted_rows: u64,
    /// Per-column statistics.
    pub columns: Vec<ColumnStats>,
    /// Sum of logical column bytes.
    pub total_raw_bytes: u64,
    /// Sum of encoded column bytes before the LZ4 block stage.
    pub total_encoded_bytes: u64,
    /// Sum of compressed column bytes after the LZ4 block stage.
    pub total_compressed_bytes: u64,
    /// Raw bytes of the MVCC metadata arrays.
    pub mvcc_raw_bytes: u64,
    /// Encoded bytes of the MVCC metadata arrays.
    pub mvcc_encoded_bytes: u64,
    /// Stored bytes of the MVCC metadata arrays.
    pub mvcc_stored_bytes: u64,
    /// Serialized size of the delete vector.
    pub delete_vector_bytes: u64,
    /// Fraction of chunks with a non-empty zone map.
    pub zone_map_effectiveness: f64,
    /// `total_raw_bytes / total_encoded_bytes`, or 1.0 when empty.
    pub compression_ratio: f64,
}

impl PartStats {
    /// Aggregates a footer into per-column statistics.
    #[must_use]
    pub fn from_footer(footer: &PartFooter, stored_bytes: u64) -> Self {
        let column_count = footer.column_count as usize;
        let mut columns: Vec<ColumnStats> = (0..column_count)
            .map(|column| ColumnStats {
                column,
                chunks: 0,
                rows: 0,
                null_count: 0,
                raw_bytes: 0,
                encoded_bytes: 0,
                compressed_bytes: 0,
                stored_bytes: 0,
                recipes: Vec::new(),
                lz4_chunks: 0,
                compression_ratio: 1.0,
            })
            .collect();
        for row_group in &footer.row_groups {
            for chunk in &row_group.chunks {
                let Some(stats) = columns.get_mut(chunk.column as usize) else {
                    continue;
                };
                stats.chunks += 1;
                stats.rows += row_group.row_count;
                stats.null_count += chunk.null_count;
                stats.raw_bytes += chunk.raw_len;
                stats.encoded_bytes += chunk.encoded_len;
                stats.compressed_bytes += chunk.stored_len;
                stats.recipes.push(chunk.recipe);
                stats.lz4_chunks += u64::from(chunk.lz4);
            }
        }
        for stats in &mut columns {
            if stats.encoded_bytes > 0 {
                stats.compression_ratio = stats.raw_bytes as f64 / stats.encoded_bytes as f64;
            }
        }
        let total_raw_bytes = columns.iter().map(|stats| stats.raw_bytes).sum();
        let total_encoded_bytes = columns.iter().map(|stats| stats.encoded_bytes).sum();
        let total_compressed_bytes = columns.iter().map(|stats| stats.compressed_bytes).sum();
        let overhead = stored_bytes.saturating_sub(total_compressed_bytes);
        let mut assigned = 0u64;
        let mut extras = vec![0u64; columns.len()];
        for (index, stats) in columns.iter().enumerate() {
            extras[index] = if index + 1 == columns.len() {
                overhead - assigned
            } else {
                let share = overhead
                    .saturating_mul(stats.compressed_bytes)
                    .checked_div(total_compressed_bytes)
                    .unwrap_or(0);
                assigned += share;
                share
            };
        }
        for (stats, extra) in columns.iter_mut().zip(extras) {
            stats.stored_bytes = stats.compressed_bytes + extra;
        }
        let compression_ratio = if total_encoded_bytes > 0 {
            total_raw_bytes as f64 / total_encoded_bytes as f64
        } else {
            1.0
        };
        let mvcc_raw_bytes = footer.mvcc_raw_bytes();
        let mvcc_encoded_bytes = footer.mvcc_encoded_bytes();
        let mvcc_stored_bytes = footer.mvcc_stored_bytes();
        let total_chunks: u64 = footer
            .row_groups
            .iter()
            .map(|group| group.chunks.len() as u64)
            .sum();
        let mapped_chunks: u64 = footer
            .row_groups
            .iter()
            .flat_map(|group| group.chunks.iter())
            .filter(|chunk| !chunk.zone_map.is_empty())
            .count() as u64;
        let zone_map_effectiveness = if total_chunks > 0 {
            mapped_chunks as f64 / total_chunks as f64
        } else {
            0.0
        };
        let delete_vector_bytes = footer.delete_vector.encode().len() as u64;
        Self {
            stored_bytes,
            row_count: footer.total_rows,
            deleted_rows: footer.delete_vector.count_ones() as u64,
            columns,
            total_raw_bytes,
            total_encoded_bytes,
            total_compressed_bytes,
            mvcc_raw_bytes,
            mvcc_encoded_bytes,
            mvcc_stored_bytes,
            delete_vector_bytes,
            zone_map_effectiveness,
            compression_ratio,
        }
    }

    /// Stored MVCC metadata bytes as a fraction of stored user-column bytes.
    #[must_use]
    pub fn metadata_overhead(&self) -> f64 {
        if self.total_compressed_bytes > 0 {
            self.mvcc_stored_bytes as f64 / self.total_compressed_bytes as f64
        } else {
            0.0
        }
    }

    /// Stored MVCC metadata bytes per row.
    #[must_use]
    pub fn metadata_bytes_per_row(&self) -> f64 {
        if self.row_count > 0 {
            self.mvcc_stored_bytes as f64 / self.row_count as f64
        } else {
            0.0
        }
    }

    /// Compression ratio of the part (`raw / encoded`).
    #[must_use]
    pub fn ratio(&self) -> f64 {
        self.compression_ratio
    }

    /// Ratio of logical bytes to bytes actually stored (`raw / stored`).
    #[must_use]
    pub fn stored_ratio(&self) -> f64 {
        if self.stored_bytes > 0 {
            self.total_raw_bytes as f64 / self.stored_bytes as f64
        } else {
            1.0
        }
    }
}

/// Parsed view of a part blob.
pub struct ParsedPart {
    /// Footer stored at the end of the blob.
    pub footer: PartFooter,
    /// Start of the footer.
    pub footer_start: usize,
    /// End of the chunk data (equal to `footer_start`).
    pub data_len: usize,
    /// AEAD tag of the data region (all zero when unencrypted).
    pub tag: [u8; TAG_LEN],
}

/// Parses a part blob, validating its checksum, footer and chunk bounds.
///
/// The authentication tag is returned but not verified; only a [`Part`] with
/// the matching [`PartCodec`] can decrypt and authenticate the data region.
pub fn parse_part_blob(blob: &[u8]) -> Result<ParsedPart, TableError> {
    if blob.len() < TRAILER_LEN {
        return Err(TableError::corrupt("part is shorter than its trailer"));
    }
    let checksum_offset = blob.len() - CHECKSUM_LEN - FOOTER_LEN_LEN;
    let tag_start = checksum_offset
        .checked_sub(TAG_LEN)
        .ok_or_else(|| TableError::corrupt("part is shorter than its trailer"))?;
    let mut length_bytes = [0u8; 8];
    length_bytes.copy_from_slice(&blob[blob.len() - FOOTER_LEN_LEN..]);
    let footer_len = u64::from_le_bytes(length_bytes);
    let footer_len = usize::try_from(footer_len)
        .map_err(|_| TableError::corrupt("footer length does not fit"))?;
    if footer_len > tag_start {
        return Err(TableError::corrupt("footer length exceeds part size"));
    }
    let footer_start = tag_start - footer_len;
    let stored = u32::from_le_bytes([
        blob[checksum_offset],
        blob[checksum_offset + 1],
        blob[checksum_offset + 2],
        blob[checksum_offset + 3],
    ]);
    let computed = crc32c(&blob[..tag_start]);
    if stored != computed {
        return Err(TableError::corrupt("part checksum mismatch"));
    }
    let mut tag = [0u8; TAG_LEN];
    tag.copy_from_slice(&blob[tag_start..checksum_offset]);
    let footer = PartFooter::parse(&blob[footer_start..tag_start])?;
    for row_group in &footer.row_groups {
        let mvcc = row_group.mvcc.iter().flat_map(|mvcc| mvcc.all());
        for chunk in row_group.chunks.iter().chain(mvcc) {
            let end = chunk
                .data_offset
                .checked_add(chunk.stored_len)
                .ok_or_else(|| TableError::corrupt("chunk range overflow"))?;
            if end > footer_start as u64 {
                return Err(TableError::corrupt("chunk range exceeds data region"));
            }
        }
    }
    Ok(ParsedPart {
        footer,
        footer_start,
        data_len: footer_start,
        tag,
    })
}

/// Number of storage pages needed for a part blob.
fn page_count(blob_len: usize) -> usize {
    (STORAGE_HEADER_LEN + blob_len).div_ceil(PAGE_SIZE)
}

/// Writes a part blob into a relation file.
pub fn write_part_bytes(path: &Path, blob: &[u8]) -> Result<(), TableError> {
    let blocks = page_count(blob.len());
    let mut relation = RelationFile::create(path)?;
    let mut position = 0usize;
    for block in 0..blocks {
        let mut page = Page::new();
        let start = if block == 0 {
            let bytes = page.as_bytes_mut();
            bytes[..8].copy_from_slice(&PART_MAGIC);
            bytes[8..16].copy_from_slice(&(blob.len() as u64).to_le_bytes());
            STORAGE_HEADER_LEN
        } else {
            0
        };
        let available = PAGE_SIZE - start;
        let take = available.min(blob.len() - position);
        page.as_bytes_mut()[start..start + take].copy_from_slice(&blob[position..position + take]);
        position += take;
        relation.write_block(block as u32, &page)?;
    }
    relation.fsync()?;
    Ok(())
}

/// Reads a part blob back from a relation file.
pub fn read_part_bytes(path: &Path) -> Result<Vec<u8>, TableError> {
    let mut relation = RelationFile::open(path)?;
    let blocks = relation.nblocks()?;
    if blocks == 0 {
        return Err(TableError::corrupt("empty part relation"));
    }
    if blocks > u64::from(u32::MAX) {
        return Err(TableError::corrupt("part has too many pages"));
    }
    let mut page = Page::new();
    relation.read_block(0, &mut page)?;
    let bytes = page.as_bytes();
    if bytes[..8] != PART_MAGIC {
        return Err(TableError::corrupt("bad part storage magic"));
    }
    let mut length_bytes = [0u8; 8];
    length_bytes.copy_from_slice(&bytes[8..16]);
    let blob_len = u64::from_le_bytes(length_bytes);
    let blob_len =
        usize::try_from(blob_len).map_err(|_| TableError::corrupt("part length does not fit"))?;
    let expected_blocks = page_count(blob_len) as u64;
    if blocks != expected_blocks {
        return Err(TableError::corrupt("part page count does not match length"));
    }
    let mut blob = Vec::with_capacity(blob_len);
    for block in 0..blocks as u32 {
        if block != 0 {
            relation.read_block(block, &mut page)?;
        }
        let start = if block == 0 { STORAGE_HEADER_LEN } else { 0 };
        let available = PAGE_SIZE - start;
        let take = available.min(blob_len - blob.len());
        blob.extend_from_slice(&page.as_bytes()[start..start + take]);
    }
    Ok(blob)
}

/// Builds a complete unencrypted part blob from chunk data and a footer.
#[must_use]
pub fn assemble_part(data: &[u8], footer: &PartFooter) -> Vec<u8> {
    let footer_bytes = footer.serialize();
    let mut blob = Vec::with_capacity(data.len() + footer_bytes.len() + TRAILER_LEN);
    blob.extend_from_slice(data);
    blob.extend_from_slice(&footer_bytes);
    let checksum = crc32c(&blob);
    blob.extend_from_slice(&[0u8; TAG_LEN]);
    blob.extend_from_slice(&checksum.to_le_bytes());
    blob.extend_from_slice(&(footer_bytes.len() as u64).to_le_bytes());
    blob
}

/// Builds a part blob, encrypting the data region with `codec`.
///
/// The serialized footer is the AEAD associated data, so any footer change is
/// detected by authentication.
pub fn assemble_part_with_codec(
    data: &[u8],
    footer: &PartFooter,
    codec: &dyn PartCodec,
) -> Result<Vec<u8>, TableError> {
    let mut footer = footer.clone();
    footer.codec = codec.codec_tag();
    footer.key_id = codec.key_id();
    footer.nonce = codec.make_nonce()?;
    let footer_bytes = footer.serialize();
    let mut blob = data.to_vec();
    let tag = codec.encrypt(&footer.nonce, &footer_bytes, &mut blob)?;
    blob.extend_from_slice(&footer_bytes);
    let checksum = crc32c(&blob);
    blob.extend_from_slice(&tag);
    blob.extend_from_slice(&checksum.to_le_bytes());
    blob.extend_from_slice(&(footer_bytes.len() as u64).to_le_bytes());
    Ok(blob)
}

/// Returns the zone map of a chunk, if the footer has one.
#[must_use]
pub fn chunk_zone_map(footer: &PartFooter, row_group: usize, column: usize) -> Option<&ZoneMap> {
    footer
        .row_groups
        .get(row_group)?
        .chunks
        .get(column)
        .map(|chunk| &chunk.zone_map)
}

/// Returns a zone value as a display string, for analysis output.
#[must_use]
pub fn zone_value_text(value: &ZoneValue) -> String {
    match value {
        ZoneValue::Bool(value) => value.to_string(),
        ZoneValue::Int(value) => value.to_string(),
        ZoneValue::Float(value) => value.to_string(),
        ZoneValue::Text(value) => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_footer() -> PartFooter {
        PartFooter {
            version: PART_VERSION,
            column_count: 1,
            total_rows: 2,
            vacuum_horizon: 0,
            codec: 0,
            key_id: 0,
            nonce: [0; NONCE_LEN],
            row_groups: vec![RowGroupDirectory {
                first_row: 0,
                row_count: 2,
                mvcc: None,
                chunks: vec![ChunkDescriptor {
                    column: 0,
                    kind: ColumnKind::Int8,
                    recipe: Recipe::Delta,
                    lz4: false,
                    data_offset: 0,
                    raw_len: 16,
                    encoded_len: 5,
                    stored_len: 5,
                    null_count: 0,
                    zone_map: ZoneMap {
                        min: Some(ZoneValue::Int(1)),
                        max: Some(ZoneValue::Int(2)),
                    },
                    bloom: None,
                    token_index: None,
                }],
            }],
            delete_vector: DeleteVector::new(2),
            statistics: None,
        }
    }

    #[test]
    fn corrupted_recipe_tag_is_rejected() {
        let bytes = sample_footer().serialize();
        let recipe_offset = FOOTER_MAGIC.len() + 4 + 4 + 8 + 4 + 4 + 8 + 8 + 4 + 4 + 1;
        let mut corrupted = bytes;
        corrupted[recipe_offset] = 99;
        assert!(matches!(
            PartFooter::parse(&corrupted),
            Err(TableError::Corrupt(_))
        ));
    }

    #[test]
    fn stats_include_recipe_and_stored_bytes() {
        let footer = sample_footer();
        let stats = PartStats::from_footer(&footer, 1000);
        assert_eq!(stats.columns[0].recipes, vec![Recipe::Delta]);
        assert_eq!(stats.columns[0].primary_recipe(), Some(Recipe::Delta));
        assert_eq!(stats.columns[0].lz4_chunks, 0);
        assert_eq!(stats.columns[0].compressed_bytes, 5);
        assert_eq!(
            stats
                .columns
                .iter()
                .map(|column| column.stored_bytes)
                .sum::<u64>(),
            1000
        );
        assert!(stats.ratio() > 1.0);
    }
}
