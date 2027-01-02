//! The columnar [`Vector`] and row-group [`Batch`] data model.
//!
//! A [`Vector`] is one typed, null-aware column. A [`Batch`] is a set of
//! equal-length vectors, the unit of data that flows between executor nodes.
//! Values convert to and from [`rusty_types::datum::Datum`] at the boundaries
//! (expression evaluation, storage, output).

use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BYTEA, OID_CHAR, OID_DATE, OID_DATEMULTIRANGE, OID_DATERANGE,
    OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT4MULTIRANGE, OID_INT4RANGE, OID_INT8,
    OID_INT8MULTIRANGE, OID_INT8RANGE, OID_INTERVAL, OID_INVALID, OID_JSON, OID_JSONB, OID_NAME,
    OID_NUMERIC, OID_NUMMULTIRANGE, OID_NUMRANGE, OID_PG_LSN, OID_TEXT, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSMULTIRANGE, OID_TSQUERY, OID_TSRANGE, OID_TSTZMULTIRANGE,
    OID_TSTZRANGE, OID_TSVECTOR, OID_VARBIT, OID_XML,
};

use crate::error::ExecError;
use crate::index::Tid;

/// `varchar` type OID (`rusty_planner::types::OID_VARCHAR`).
const OID_VARCHAR: u32 = 1043;
/// `bpchar` type OID (`rusty_planner::types::OID_BPCHAR`).
const OID_BPCHAR: u32 = 1042;
/// `unknown` pseudo-type OID (`rusty_planner::types::OID_UNKNOWN`).
const OID_UNKNOWN: u32 = 705;

/// A typed, null-aware column of values.
///
/// Each variant stores one `Option<T>` per row (`None` is SQL `NULL`), except
/// [`Vector::Null`], a run of nulls with no element type, and
/// [`Vector::Dictionary`], which stores integer codes into a shared value
/// vector. Dictionary encoding keeps repeated group keys, join keys and
/// projected constants compact; [`Vector::get`] transparently resolves a code
/// to its value.
#[derive(Clone, Debug, PartialEq)]
pub enum Vector {
    /// A run of `len` SQL nulls with no element type.
    Null(usize),
    /// `bool` values.
    Bool(Vec<Option<bool>>),
    /// `int2` (`smallint`) values.
    Int2(Vec<Option<i16>>),
    /// `int4` (`integer`) values.
    Int4(Vec<Option<i32>>),
    /// `int8` (`bigint`) values.
    Int8(Vec<Option<i64>>),
    /// `float4` (`real`) values.
    Float4(Vec<Option<f32>>),
    /// `float8` (`double precision`) values.
    Float8(Vec<Option<f64>>),
    /// `numeric` values.
    Numeric(Vec<Option<Numeric>>),
    /// `text` values (also used for `varchar`, `bpchar` and `name`).
    Text(Vec<Option<String>>),
    /// `bytea` values.
    Bytes(Vec<Option<Vec<u8>>>),
    /// Values of a type without a dedicated column representation (arrays,
    /// ranges, network types, ...), carried as datums.
    Datum(Vec<Option<Datum>>),
    /// Dictionary-encoded values.
    Dictionary {
        /// One code per row; `None` is SQL `NULL`, otherwise an index into
        /// `values`.
        codes: Vec<Option<u32>>,
        /// The distinct values the codes refer to.
        values: Box<Vector>,
    },
}

impl Vector {
    /// Returns the number of rows in the vector.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Null(len) => *len,
            Self::Bool(values) => values.len(),
            Self::Int2(values) => values.len(),
            Self::Int4(values) => values.len(),
            Self::Int8(values) => values.len(),
            Self::Float4(values) => values.len(),
            Self::Float8(values) => values.len(),
            Self::Numeric(values) => values.len(),
            Self::Text(values) => values.len(),
            Self::Bytes(values) => values.len(),
            Self::Datum(values) => values.len(),
            Self::Dictionary { codes, .. } => codes.len(),
        }
    }

    /// Returns `true` when the vector has no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` when row `index` is SQL `NULL`.
    ///
    /// An out-of-range index counts as null so callers never panic on a ragged
    /// batch; [`Vector::get`] still reports out-of-range access as `None`.
    #[must_use]
    pub fn is_null(&self, index: usize) -> bool {
        if index >= self.len() {
            return true;
        }
        match self {
            Self::Null(_) => true,
            Self::Bool(values) => values[index].is_none(),
            Self::Int2(values) => values[index].is_none(),
            Self::Int4(values) => values[index].is_none(),
            Self::Int8(values) => values[index].is_none(),
            Self::Float4(values) => values[index].is_none(),
            Self::Float8(values) => values[index].is_none(),
            Self::Numeric(values) => values[index].is_none(),
            Self::Text(values) => values[index].is_none(),
            Self::Bytes(values) => values[index].is_none(),
            Self::Datum(values) => values[index].is_none(),
            Self::Dictionary { codes, values } => match codes[index] {
                None => true,
                Some(code) => values.is_null(code as usize),
            },
        }
    }

    /// Returns row `index` as a [`Datum`], or `None` when out of range.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<Datum> {
        if index >= self.len() {
            return None;
        }
        match self {
            Self::Null(_) => Some(Datum::Null),
            Self::Bool(values) => Some(values[index].map_or(Datum::Null, Datum::Bool)),
            Self::Int2(values) => Some(values[index].map_or(Datum::Null, Datum::Int2)),
            Self::Int4(values) => Some(values[index].map_or(Datum::Null, Datum::Int4)),
            Self::Int8(values) => Some(values[index].map_or(Datum::Null, Datum::Int8)),
            Self::Float4(values) => Some(values[index].map_or(Datum::Null, Datum::Float4)),
            Self::Float8(values) => Some(values[index].map_or(Datum::Null, Datum::Float8)),
            Self::Numeric(values) => {
                Some(values[index].clone().map_or(Datum::Null, Datum::Numeric))
            }
            Self::Text(values) => Some(values[index].clone().map_or(Datum::Null, Datum::Text)),
            Self::Bytes(values) => Some(values[index].clone().map_or(Datum::Null, Datum::Bytea)),
            Self::Datum(values) => values[index].clone(),
            Self::Dictionary { codes, values } => match codes[index] {
                None => Some(Datum::Null),
                Some(code) => values.get(code as usize).or(Some(Datum::Null)),
            },
        }
    }

    /// Returns the PostgreSQL type OID of the vector's element type.
    ///
    /// [`Vector::Null`] has no element type and returns
    /// [`rusty_types::oid::OID_INVALID`].
    #[must_use]
    pub fn type_oid(&self) -> u32 {
        match self {
            Self::Null(_) => OID_INVALID,
            Self::Bool(_) => OID_BOOL,
            Self::Int2(_) => OID_INT2,
            Self::Int4(_) => OID_INT4,
            Self::Int8(_) => OID_INT8,
            Self::Float4(_) => OID_FLOAT4,
            Self::Float8(_) => OID_FLOAT8,
            Self::Numeric(_) => OID_NUMERIC,
            Self::Text(_) => OID_TEXT,
            Self::Bytes(_) => OID_BYTEA,
            Self::Datum(_) => OID_INVALID,
            Self::Dictionary { values, .. } => values.type_oid(),
        }
    }

    /// Materializes the vector as a list of datums.
    #[must_use]
    pub fn to_datums(&self) -> Vec<Datum> {
        (0..self.len())
            .map(|index| self.get(index).unwrap_or(Datum::Null))
            .collect()
    }

    /// Builds a vector of `len` copies of `value`.
    ///
    /// A null value becomes [`Vector::Null`]; every other value keeps its
    /// natural type.
    #[must_use]
    pub fn constant(value: Datum, len: usize) -> Self {
        if value.is_null() && !matches!(value, Datum::Enum { .. }) {
            return Self::Null(len);
        }
        let single = [value];
        Self::from_datums(&single, OID_INVALID).repeat(len)
    }

    /// Repeats a one-element vector `len` times.
    fn repeat(&self, len: usize) -> Self {
        match self {
            Self::Null(_) => Self::Null(len),
            Self::Bool(values) => Self::Bool(vec![values[0]; len]),
            Self::Int2(values) => Self::Int2(vec![values[0]; len]),
            Self::Int4(values) => Self::Int4(vec![values[0]; len]),
            Self::Int8(values) => Self::Int8(vec![values[0]; len]),
            Self::Float4(values) => Self::Float4(vec![values[0]; len]),
            Self::Float8(values) => Self::Float8(vec![values[0]; len]),
            Self::Numeric(values) => Self::Numeric(vec![values[0].clone(); len]),
            Self::Text(values) => Self::Text(vec![values[0].clone(); len]),
            Self::Bytes(values) => Self::Bytes(vec![values[0].clone(); len]),
            Self::Datum(values) => Self::Datum(vec![values[0].clone(); len]),
            Self::Dictionary { codes, values } => Self::Dictionary {
                codes: vec![codes[0]; len],
                values: values.clone(),
            },
        }
    }

    /// Converts datums to a vector, inferring the type when `type_oid` is
    /// invalid or `unknown`.
    ///
    /// Conversion failures fall back to the value's text representation, so
    /// this never fails; use [`Vector::try_from_datums`] when a type mismatch
    /// must be an error.
    #[must_use]
    pub fn from_datums(values: &[Datum], type_oid: u32) -> Self {
        Self::try_from_datums(values, type_oid).unwrap_or_else(|_| {
            Self::Text(
                values
                    .iter()
                    .map(|value| {
                        if value.is_null() {
                            None
                        } else {
                            Some(value.to_string())
                        }
                    })
                    .collect(),
            )
        })
    }

    /// Converts datums to a vector of the requested type.
    ///
    /// When `type_oid` is invalid or `unknown` the type is inferred from the
    /// first non-null datum. Types outside the vector model (`date`,
    /// `timestamp`, `json`, ...) are carried as their PostgreSQL text output,
    /// except for `pg_lsn` and range/multirange values, which are kept as
    /// datums so function calls and comparisons retain their type.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::Type`] when a non-null value cannot be represented
    /// as the requested type.
    pub fn try_from_datums(values: &[Datum], type_oid: u32) -> Result<Self, ExecError> {
        let len = values.len();
        let effective = if type_oid == OID_INVALID || type_oid == OID_UNKNOWN {
            values
                .iter()
                .find(|value| !value.is_null())
                .map_or(OID_INVALID, Datum::type_oid)
        } else {
            type_oid
        };
        if effective == OID_INVALID {
            if values.iter().all(Datum::is_null) {
                return Ok(Self::Null(len));
            }
            return Ok(Self::Datum(
                values
                    .iter()
                    .map(|value| {
                        if value.is_null() {
                            None
                        } else {
                            Some(value.clone())
                        }
                    })
                    .collect(),
            ));
        }
        if rusty_types::typeio::array_element_oid(effective).is_some() {
            return Ok(Self::Datum(
                values
                    .iter()
                    .map(|value| {
                        if value.is_null() {
                            None
                        } else {
                            Some(value.clone())
                        }
                    })
                    .collect(),
            ));
        }
        match effective {
            OID_BOOL => Ok(Self::Bool(collect(values, |value| match value {
                Datum::Bool(value) => Some(*value),
                _ => None,
            })?)),
            OID_INT2 => Ok(Self::Int2(collect(values, |value| {
                i16::try_from(datum_i64(value)?).ok()
            })?)),
            OID_INT4 => Ok(Self::Int4(collect(values, |value| {
                i32::try_from(datum_i64(value)?).ok()
            })?)),
            OID_INT8 => Ok(Self::Int8(collect(values, datum_i64)?)),
            OID_FLOAT4 => Ok(Self::Float4(collect(values, |value| {
                datum_f64(value).map(|value| value as f32)
            })?)),
            OID_FLOAT8 => Ok(Self::Float8(collect(values, datum_f64)?)),
            OID_NUMERIC => Ok(Self::Numeric(collect(values, datum_numeric)?)),
            OID_TEXT | OID_VARCHAR | OID_BPCHAR | OID_NAME | OID_CHAR => {
                Ok(Self::Text(collect(values, |value| {
                    Some(datum_text(value))
                })?))
            }
            OID_BYTEA => Ok(Self::Bytes(collect(values, |value| match value {
                Datum::Bytea(bytes) => Some(bytes.clone()),
                _ => None,
            })?)),
            OID_PG_LSN | OID_BIT | OID_VARBIT | OID_DATE | OID_TIME | OID_TIMETZ
            | OID_TIMESTAMP | OID_TIMESTAMPTZ | OID_INTERVAL | OID_JSON | OID_JSONB
            | OID_INT4RANGE | OID_INT8RANGE | OID_NUMRANGE | OID_DATERANGE | OID_TSRANGE
            | OID_TSTZRANGE | OID_INT4MULTIRANGE | OID_INT8MULTIRANGE | OID_NUMMULTIRANGE
            | OID_DATEMULTIRANGE | OID_TSMULTIRANGE | OID_TSTZMULTIRANGE | OID_TSVECTOR
            | OID_TSQUERY | OID_XML => Ok(Self::Datum(
                values
                    .iter()
                    .map(|value| {
                        if value.is_null() {
                            None
                        } else {
                            Some(value.clone())
                        }
                    })
                    .collect(),
            )),
            _ if values
                .iter()
                .any(|value| matches!(value, Datum::Enum { .. })) =>
            {
                Ok(Self::Datum(
                    values
                        .iter()
                        .map(|value| match value {
                            Datum::Enum { .. } => Some(value.clone()),
                            other if other.is_null() => None,
                            other => Some(other.clone()),
                        })
                        .collect(),
                ))
            }
            _ => Ok(Self::Text(collect(values, |value| {
                Some(datum_text(value))
            })?)),
        }
    }

    /// Converts owned datums to a vector, moving common heap-backed values.
    fn try_from_owned_datums(values: Vec<Datum>, type_oid: u32) -> Result<Self, ExecError> {
        let is_text = matches!(
            type_oid,
            OID_TEXT | OID_VARCHAR | OID_BPCHAR | OID_NAME | OID_CHAR
        );
        if is_text
            && values
                .iter()
                .all(|value| matches!(value, Datum::Null | Datum::Text(_)))
        {
            return Ok(Self::Text(
                values
                    .into_iter()
                    .map(|value| match value {
                        Datum::Text(text) => Some(text),
                        Datum::Null => None,
                        _ => unreachable!("checked above"),
                    })
                    .collect(),
            ));
        }
        if type_oid == OID_BYTEA
            && values
                .iter()
                .all(|value| matches!(value, Datum::Null | Datum::Bytea(_)))
        {
            return Ok(Self::Bytes(
                values
                    .into_iter()
                    .map(|value| match value {
                        Datum::Bytea(bytes) => Some(bytes),
                        Datum::Null => None,
                        _ => unreachable!("checked above"),
                    })
                    .collect(),
            ));
        }
        Self::try_from_datums(&values, type_oid)
    }

    /// Builds a dictionary vector from a value vector and one code per row.
    ///
    /// A code of `None` (or one past the end of `values`) is SQL `NULL`.
    #[must_use]
    pub fn dictionary(values: Self, codes: Vec<Option<u32>>) -> Self {
        Self::Dictionary {
            codes,
            values: Box::new(values),
        }
    }

    /// Selects rows by index, materializing dictionary vectors.
    #[must_use]
    pub fn take(&self, indices: &[usize]) -> Self {
        match self {
            Self::Null(_) => Self::Null(indices.len()),
            Self::Bool(values) => Self::Bool(
                indices
                    .iter()
                    .map(|&i| values.get(i).copied().unwrap_or(None))
                    .collect(),
            ),
            Self::Int2(values) => Self::Int2(
                indices
                    .iter()
                    .map(|&i| values.get(i).copied().unwrap_or(None))
                    .collect(),
            ),
            Self::Int4(values) => Self::Int4(
                indices
                    .iter()
                    .map(|&i| values.get(i).copied().unwrap_or(None))
                    .collect(),
            ),
            Self::Int8(values) => Self::Int8(
                indices
                    .iter()
                    .map(|&i| values.get(i).copied().unwrap_or(None))
                    .collect(),
            ),
            Self::Float4(values) => Self::Float4(
                indices
                    .iter()
                    .map(|&i| values.get(i).copied().unwrap_or(None))
                    .collect(),
            ),
            Self::Float8(values) => Self::Float8(
                indices
                    .iter()
                    .map(|&i| values.get(i).copied().unwrap_or(None))
                    .collect(),
            ),
            Self::Numeric(values) => Self::Numeric(
                indices
                    .iter()
                    .map(|&i| values.get(i).cloned().unwrap_or(None))
                    .collect(),
            ),
            Self::Text(values) => Self::Text(
                indices
                    .iter()
                    .map(|&i| values.get(i).cloned().unwrap_or(None))
                    .collect(),
            ),
            Self::Bytes(values) => Self::Bytes(
                indices
                    .iter()
                    .map(|&i| values.get(i).cloned().unwrap_or(None))
                    .collect(),
            ),
            Self::Datum(values) => Self::Datum(
                indices
                    .iter()
                    .map(|&i| values.get(i).cloned().unwrap_or(None))
                    .collect(),
            ),
            Self::Dictionary { .. } => {
                let datums: Vec<Datum> = indices
                    .iter()
                    .map(|index| self.get(*index).unwrap_or(Datum::Null))
                    .collect();
                Self::from_datums(&datums, self.type_oid())
            }
        }
    }

    /// Returns a contiguous sub-range of rows, clamped to the vector.
    #[must_use]
    pub fn slice(&self, offset: usize, len: usize) -> Self {
        let start = offset.min(self.len());
        let end = start.saturating_add(len).min(self.len());
        match self {
            Self::Null(_) => Self::Null(end - start),
            Self::Bool(values) => Self::Bool(values[start..end].to_vec()),
            Self::Int2(values) => Self::Int2(values[start..end].to_vec()),
            Self::Int4(values) => Self::Int4(values[start..end].to_vec()),
            Self::Int8(values) => Self::Int8(values[start..end].to_vec()),
            Self::Float4(values) => Self::Float4(values[start..end].to_vec()),
            Self::Float8(values) => Self::Float8(values[start..end].to_vec()),
            Self::Numeric(values) => Self::Numeric(values[start..end].to_vec()),
            Self::Text(values) => Self::Text(values[start..end].to_vec()),
            Self::Bytes(values) => Self::Bytes(values[start..end].to_vec()),
            Self::Datum(values) => Self::Datum(values[start..end].to_vec()),
            Self::Dictionary { codes, values } => Self::Dictionary {
                codes: codes[start..end].to_vec(),
                values: values.clone(),
            },
        }
    }

    /// Keeps only the rows whose mask entry is `true`.
    ///
    /// Entries past the end of `mask` count as `false`.
    #[must_use]
    pub fn filter(&self, mask: &[bool]) -> Self {
        let kept = count_mask(mask, self.len());
        self.filter_with_kept(mask, kept)
    }

    /// Keeps only the rows whose mask entry is `true`, using a precomputed
    /// number of kept rows to avoid recounting the mask.
    #[must_use]
    pub(crate) fn filter_with_kept(&self, mask: &[bool], kept: usize) -> Self {
        match self {
            Self::Null(_) => Self::Null(kept),
            Self::Bool(values) => Self::Bool(filter_slice(values, mask, kept)),
            Self::Int2(values) => Self::Int2(filter_slice(values, mask, kept)),
            Self::Int4(values) => Self::Int4(filter_slice(values, mask, kept)),
            Self::Int8(values) => Self::Int8(filter_slice(values, mask, kept)),
            Self::Float4(values) => Self::Float4(filter_slice(values, mask, kept)),
            Self::Float8(values) => Self::Float8(filter_slice(values, mask, kept)),
            Self::Numeric(values) => Self::Numeric(filter_slice(values, mask, kept)),
            Self::Text(values) => Self::Text(filter_slice(values, mask, kept)),
            Self::Bytes(values) => Self::Bytes(filter_slice(values, mask, kept)),
            Self::Datum(values) => Self::Datum(filter_slice(values, mask, kept)),
            Self::Dictionary { codes, values } => Self::Dictionary {
                codes: filter_slice(codes, mask, kept),
                values: values.clone(),
            },
        }
    }
}

/// Counts `true` entries in `mask` up to `len`.
fn count_mask(mask: &[bool], len: usize) -> usize {
    let mut count = 0usize;
    let limit = len.min(mask.len());
    for &keep in &mask[..limit] {
        if keep {
            count += 1;
        }
    }
    count
}

/// Filters a typed slice by a boolean mask in one pass.
fn filter_slice<T: Clone>(values: &[Option<T>], mask: &[bool], kept: usize) -> Vec<Option<T>> {
    let limit = values.len().min(mask.len());
    let mut out = Vec::with_capacity(kept);
    for index in 0..limit {
        if mask[index] {
            out.push(values[index].clone());
        }
    }
    out
}

impl Vector {
    /// Appends rows from `other` to this vector.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidBatch`] when the vectors have incompatible
    /// representations.
    pub(crate) fn append(&mut self, other: &Self) -> Result<(), ExecError> {
        if let Self::Null(len) = self {
            if let Self::Null(other_len) = other {
                *len += *other_len;
                return Ok(());
            }
            let mut datums = vec![Datum::Null; *len];
            datums.extend(other.to_datums());
            let type_oid = other.type_oid();
            *self = Self::from_datums(&datums, type_oid);
            return Ok(());
        }
        if let Self::Null(other_len) = other {
            match self {
                Self::Bool(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Int2(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Int4(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Int8(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Float4(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Float8(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Numeric(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Text(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Bytes(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Datum(values) => values.extend(std::iter::repeat(None).take(*other_len)),
                Self::Dictionary { codes, .. } => codes.extend(std::iter::repeat(None).take(*other_len)),
                Self::Null(len) => { *len += *other_len; }
            }
            return Ok(());
        }
        match (self, other) {
            (Self::Bool(values), Self::Bool(other_values)) => {
                values.extend_from_slice(other_values);
                Ok(())
            }
            (Self::Int2(values), Self::Int2(other_values)) => {
                values.extend_from_slice(other_values);
                Ok(())
            }
            (Self::Int4(values), Self::Int4(other_values)) => {
                values.extend_from_slice(other_values);
                Ok(())
            }
            (Self::Int8(values), Self::Int8(other_values)) => {
                values.extend_from_slice(other_values);
                Ok(())
            }
            (Self::Float4(values), Self::Float4(other_values)) => {
                values.extend_from_slice(other_values);
                Ok(())
            }
            (Self::Float8(values), Self::Float8(other_values)) => {
                values.extend_from_slice(other_values);
                Ok(())
            }
            (Self::Numeric(values), Self::Numeric(other_values)) => {
                values.extend(other_values.iter().cloned());
                Ok(())
            }
            (Self::Text(values), Self::Text(other_values)) => {
                values.extend(other_values.iter().cloned());
                Ok(())
            }
            (Self::Bytes(values), Self::Bytes(other_values)) => {
                values.extend(other_values.iter().cloned());
                Ok(())
            }
            (Self::Datum(values), Self::Datum(other_values)) => {
                values.extend(other_values.iter().cloned());
                Ok(())
            }
            (Self::Dictionary { codes, values }, Self::Dictionary { codes: other_codes, values: other_values }) => {
                if values.as_ref() == other_values.as_ref() {
                    codes.extend_from_slice(other_codes);
                    return Ok(());
                }
                let mut expanded: Vec<Datum> = Vec::with_capacity(codes.len() + other_codes.len());
                for code in codes.iter() {
                    match code {
                        Some(c) => expanded.push(values.get(*c as usize).unwrap_or(Datum::Null)),
                        None => expanded.push(Datum::Null),
                    }
                }
                for code in other_codes.iter() {
                    match code {
                        Some(c) => expanded.push(other_values.get(*c as usize).unwrap_or(Datum::Null)),
                        None => expanded.push(Datum::Null),
                    }
                }
                let type_oid = values.type_oid();
                **values = Self::from_datums(&expanded, type_oid);
                *codes = (0..expanded.len()).map(|i| Some(i as u32)).collect();
                Ok(())
            }
            (this, other) => {
                let mut datums = this.to_datums();
                datums.extend(other.to_datums());
                let type_oid = if this.type_oid() != OID_INVALID { this.type_oid() } else { other.type_oid() };
                *this = Self::from_datums(&datums, type_oid);
                Ok(())
            }
        }
    }
}

/// Collects datums with a per-value extractor, rejecting unconvertible
/// non-null values.
fn collect<T>(
    values: &[Datum],
    mut extract: impl FnMut(&Datum) -> Option<T>,
) -> Result<Vec<Option<T>>, ExecError> {
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            if value.is_null() {
                Ok(None)
            } else {
                extract(value).map(Some).ok_or_else(|| {
                    ExecError::Type(format!(
                        "cannot represent value {value} (type {}) at row {index}",
                        value.type_name()
                    ))
                })
            }
        })
        .collect()
}

/// Extracts an integer from any integer-family datum.
fn datum_i64(value: &Datum) -> Option<i64> {
    match value {
        Datum::Int2(value) => Some(i64::from(*value)),
        Datum::Int4(value) => Some(i64::from(*value)),
        Datum::Int8(value) => Some(*value),
        Datum::Bool(value) => Some(i64::from(*value)),
        _ => None,
    }
}

/// Extracts a float from any numeric-family datum.
fn datum_f64(value: &Datum) -> Option<f64> {
    match value {
        Datum::Int2(value) => Some(f64::from(*value)),
        Datum::Int4(value) => Some(f64::from(*value)),
        Datum::Int8(value) => Some(*value as f64),
        Datum::Float4(value) => Some(f64::from(*value)),
        Datum::Float8(value) => Some(*value),
        Datum::Numeric(value) => value.to_string().parse().ok(),
        _ => None,
    }
}

/// Extracts a numeric from any numeric-family datum.
fn datum_numeric(value: &Datum) -> Option<Numeric> {
    match value {
        Datum::Int2(value) => Some(Numeric::from_i64(i64::from(*value))),
        Datum::Int4(value) => Some(Numeric::from_i64(i64::from(*value))),
        Datum::Int8(value) => Some(Numeric::from_i64(*value)),
        Datum::Numeric(value) => Some(value.clone()),
        _ => None,
    }
}

/// Renders a datum as text, preserving text values verbatim.
fn datum_text(value: &Datum) -> String {
    match value {
        Datum::Text(text) => text.clone(),
        other => other.to_string(),
    }
}

/// A horizontal slice of a result: equal-length columns plus a row count.
///
/// The row count is stored explicitly so a batch can have zero columns but a
/// non-zero row count (for example `SELECT` with an empty target list).
#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    columns: Vec<Vector>,
    len: usize,
    tids: Option<Vec<Tid>>,
}

impl Batch {
    /// Builds a batch from columns, taking the row count from the first
    /// column.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidBatch`] when the columns have different
    /// lengths.
    pub fn try_new(columns: Vec<Vector>) -> Result<Self, ExecError> {
        let len = columns.first().map_or(0, Vector::len);
        Self::try_new_with_len(columns, len)
    }

    /// Builds a batch from columns and an explicit row count.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidBatch`] when a column's length differs from
    /// `len`.
    pub fn try_new_with_len(columns: Vec<Vector>, len: usize) -> Result<Self, ExecError> {
        if let Some((index, column)) = columns
            .iter()
            .enumerate()
            .find(|(_, column)| column.len() != len)
        {
            return Err(ExecError::InvalidBatch(format!(
                "column {index} has length {} but the batch has {len} rows",
                column.len()
            )));
        }
        Ok(Self {
            columns,
            len,
            tids: None,
        })
    }

    /// Attaches one tuple identifier per row.
    #[must_use]
    pub fn with_tids(mut self, tids: Vec<Tid>) -> Self {
        self.tids = Some(tids);
        self
    }

    /// Returns the tuple identifiers attached to the rows, if any.
    #[must_use]
    pub fn tids(&self) -> Option<&[Tid]> {
        self.tids.as_deref()
    }

    /// Removes and returns the tuple identifiers attached to the rows, if any.
    #[must_use]
    pub fn take_tids(&mut self) -> Option<Vec<Tid>> {
        self.tids.take()
    }

    /// Returns the tuple identifier of one row, if one is attached.
    #[must_use]
    pub fn tid(&self, index: usize) -> Option<Tid> {
        self.tids
            .as_ref()
            .and_then(|tids| tids.get(index))
            .copied()
            .filter(|tid| *tid != Tid::INVALID)
    }

    /// Returns the number of rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the batch has no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the number of columns.
    #[must_use]
    pub fn width(&self) -> usize {
        self.columns.len()
    }

    /// Returns column `index`, if it exists.
    #[must_use]
    pub fn column(&self, index: usize) -> Option<&Vector> {
        self.columns.get(index)
    }

    /// Returns the columns.
    #[must_use]
    pub fn columns(&self) -> &[Vector] {
        &self.columns
    }

    /// Consumes the batch and returns its columns.
    #[must_use]
    pub fn into_columns(self) -> Vec<Vector> {
        self.columns
    }

    /// Returns row `index` as datums, or `None` when out of range.
    #[must_use]
    pub fn row(&self, index: usize) -> Option<Vec<Datum>> {
        if index >= self.len {
            return None;
        }
        Some(
            self.columns
                .iter()
                .map(|column| column.get(index).unwrap_or(Datum::Null))
                .collect(),
        )
    }

    /// Materializes every row as datums.
    #[must_use]
    pub fn rows(&self) -> Vec<Vec<Datum>> {
        (0..self.len).filter_map(|index| self.row(index)).collect()
    }

    /// Builds a batch from rows and their column type OIDs.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidBatch`] for ragged rows and
    /// [`ExecError::Type`] when a value cannot be represented as its column
    /// type.
    pub fn from_rows(rows: &[Vec<Datum>], types: &[u32]) -> Result<Self, ExecError> {
        if let Some((index, row)) = rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.len() != types.len())
        {
            return Err(ExecError::InvalidBatch(format!(
                "row {index} has {} values but the schema has {} columns",
                row.len(),
                types.len()
            )));
        }
        let mut columns = Vec::with_capacity(types.len());
        for (column, type_oid) in types.iter().enumerate() {
            let values: Vec<Datum> = rows.iter().map(|row| row[column].clone()).collect();
            columns.push(Vector::try_from_datums(&values, *type_oid)?);
        }
        Self::try_new_with_len(columns, rows.len())
    }

    /// Builds a batch from owned rows and their column type OIDs.
    ///
    /// This avoids cloning row values when the caller no longer needs them.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidBatch`] for ragged rows and
    /// [`ExecError::Type`] when a value cannot be represented as its column
    /// type.
    pub fn from_owned_rows(mut rows: Vec<Vec<Datum>>, types: &[u32]) -> Result<Self, ExecError> {
        if let Some((index, row)) = rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.len() != types.len())
        {
            return Err(ExecError::InvalidBatch(format!(
                "row {index} has {} values but the schema has {} columns",
                row.len(),
                types.len()
            )));
        }
        let len = rows.len();
        let mut columns = Vec::with_capacity(types.len());
        for (column, type_oid) in types.iter().enumerate() {
            let mut values = Vec::with_capacity(len);
            for row in &mut rows {
                values.push(std::mem::replace(&mut row[column], Datum::Null));
            }
            columns.push(Vector::try_from_owned_datums(values, *type_oid)?);
        }
        Self::try_new_with_len(columns, len)
    }

    /// Returns a sub-range of rows, clamped to the batch.
    #[must_use]
    pub fn slice(&self, offset: usize, len: usize) -> Self {
        let start = offset.min(self.len);
        let end = start.saturating_add(len).min(self.len);
        let out_len = end - start;
        let columns = self
            .columns
            .iter()
            .map(|column| column.slice(start, out_len))
            .collect();
        let tids = self.tids.as_ref().map(|tids| tids[start..end].to_vec());
        Self {
            columns,
            len: out_len,
            tids,
        }
    }

    /// Keeps only the rows whose mask entry is `true`.
    #[must_use]
    pub fn filter(&self, mask: &[bool]) -> Self {
        let kept = count_mask(mask, self.len);
        self.filter_with_kept(mask, kept)
    }

    /// Keeps only the rows whose mask entry is `true`, using a precomputed
    /// number of kept rows to avoid recounting the mask.
    #[must_use]
    pub(crate) fn filter_with_kept(&self, mask: &[bool], kept: usize) -> Self {
        let tids = self.tids.as_ref().map(|tids| {
            let limit = self.len.min(mask.len()).min(tids.len());
            let mut out = Vec::with_capacity(kept);
            for index in 0..limit {
                if mask[index] {
                    out.push(tids[index]);
                }
            }
            out
        });
        Self {
            columns: self
                .columns
                .iter()
                .map(|column| column.filter_with_kept(mask, kept))
                .collect(),
            len: kept,
            tids,
        }
    }

    /// Appends rows from `other` into this batch.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidBatch`] when widths do not match.
    pub(crate) fn append(&mut self, other: Self) -> Result<(), ExecError> {
        if self.width() != other.width() {
            return Err(ExecError::InvalidBatch(format!(
                "cannot append batches of width {} and {}",
                self.width(),
                other.width()
            )));
        }
        for (column, other_column) in self.columns.iter_mut().zip(other.columns.into_iter()) {
            column.append(&other_column)?;
        }
        self.len += other.len;
        match (&mut self.tids, other.tids) {
            (Some(tids), Some(other_tids)) => tids.extend(other_tids),
            (Some(tids), None) => tids.extend(std::iter::repeat(Tid::INVALID).take(other.len)),
            (None, Some(other_tids)) => {
                let mut merged = vec![Tid::INVALID; self.len - other.len];
                merged.extend(other_tids);
                self.tids = Some(merged);
            }
            (None, None) => {}
        }
        Ok(())
    }

    /// Concatenates batches with the same width.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidBatch`] when the batches have different
    /// column counts.
    pub fn concat(batches: &[Self]) -> Result<Self, ExecError> {
        let mut iter = batches.iter();
        let Some(first) = iter.next() else {
            return Ok(Self {
                columns: Vec::new(),
                len: 0,
                tids: None,
            });
        };
        let mut out = first.clone();
        for batch in iter {
            out.append(batch.clone())?;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::{Batch, Vector};
    use rusty_types::datum::Datum;
    use rusty_types::oid::{OID_BYTEA, OID_INT4, OID_TEXT};

    #[test]
    fn vector_length_and_nulls() {
        let vector = Vector::Int4(vec![Some(1), None, Some(3)]);
        assert_eq!(vector.len(), 3);
        assert!(!vector.is_null(0));
        assert!(vector.is_null(1));
        assert!(vector.is_null(99));
        assert_eq!(vector.type_oid(), OID_INT4);
        assert_eq!(vector.get(1), Some(Datum::Null));
        assert_eq!(vector.get(9), None);
    }

    #[test]
    fn vector_round_trips_datums() {
        let datums = vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)];
        let vector = Vector::try_from_datums(&datums, OID_INT4).unwrap();
        assert_eq!(vector.to_datums(), datums);
    }

    #[test]
    fn vector_infers_type_from_first_non_null() {
        let vector = Vector::try_from_datums(&[Datum::Null, Datum::Text("x".into())], 0).unwrap();
        assert_eq!(vector.type_oid(), OID_TEXT);
        assert_eq!(vector.len(), 2);
    }

    #[test]
    fn all_null_vector_has_no_type() {
        let vector = Vector::try_from_datums(&[Datum::Null, Datum::Null], 0).unwrap();
        assert_eq!(vector, Vector::Null(2));
    }

    #[test]
    fn vector_constant_and_take() {
        let vector = Vector::constant(Datum::Int4(7), 4);
        assert_eq!(vector, Vector::Int4(vec![Some(7); 4]));
        assert_eq!(vector.take(&[0, 2]), Vector::Int4(vec![Some(7), Some(7)]));
        assert_eq!(Vector::constant(Datum::Null, 2), Vector::Null(2));
    }

    #[test]
    fn vector_filter_keeps_masked_rows() {
        let vector = Vector::Int4(vec![Some(1), None, Some(3), Some(4)]);
        assert_eq!(
            vector.filter(&[true, false, true, false]),
            Vector::Int4(vec![Some(1), Some(3)])
        );
        assert_eq!(
            Vector::Null(3).filter(&[true, false, true]),
            Vector::Null(2)
        );
    }

    #[test]
    fn dictionary_resolves_codes() {
        let values = Vector::Text(vec![Some("a".into()), Some("b".into())]);
        let dictionary = Vector::dictionary(values, vec![Some(0), None, Some(1), Some(9)]);
        assert_eq!(dictionary.len(), 4);
        assert_eq!(dictionary.get(0), Some(Datum::Text("a".into())));
        assert_eq!(dictionary.get(1), Some(Datum::Null));
        assert_eq!(dictionary.get(2), Some(Datum::Text("b".into())));
        assert_eq!(dictionary.get(3), Some(Datum::Null));
        assert!(dictionary.is_null(9));
    }

    #[test]
    fn batch_validates_column_lengths() {
        let error = Batch::try_new(vec![Vector::Int4(vec![Some(1)]), Vector::Null(2)]).unwrap_err();
        assert!(error.to_string().contains("length"));
    }

    #[test]
    fn batch_from_rows_and_back() {
        let rows = vec![
            vec![Datum::Int4(1), Datum::Text("a".into())],
            vec![Datum::Int4(2), Datum::Null],
        ];
        let batch = Batch::from_rows(&rows, &[OID_INT4, OID_TEXT]).unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.width(), 2);
        assert_eq!(batch.rows(), rows);
        assert_eq!(batch.row(0), Some(rows[0].clone()));
        assert_eq!(batch.row(5), None);
    }

    #[test]
    fn owned_rows_preserve_heap_values_and_nulls() {
        let rows = vec![
            vec![Datum::Text("payload".into()), Datum::Bytea(vec![1, 2])],
            vec![Datum::Null, Datum::Null],
        ];
        let text_pointer = match &rows[0][0] {
            Datum::Text(value) => value.as_ptr(),
            _ => unreachable!(),
        };
        let bytes_pointer = match &rows[0][1] {
            Datum::Bytea(value) => value.as_ptr(),
            _ => unreachable!(),
        };
        let expected = Batch::from_rows(&rows, &[OID_TEXT, OID_BYTEA]).unwrap();
        let batch = Batch::from_owned_rows(rows, &[OID_TEXT, OID_BYTEA]).unwrap();
        assert_eq!(batch, expected);
        match (&batch.columns()[0], &batch.columns()[1]) {
            (Vector::Text(text), Vector::Bytes(bytes)) => {
                assert_eq!(text[0].as_ref().unwrap().as_ptr(), text_pointer);
                assert_eq!(bytes[0].as_ref().unwrap().as_ptr(), bytes_pointer);
            }
            _ => panic!("unexpected vector types"),
        }
    }

    #[test]
    fn owned_rows_preserve_conversions_and_errors() {
        let rows = vec![vec![Datum::Int4(7)], vec![Datum::Null]];
        assert_eq!(
            Batch::from_owned_rows(rows.clone(), &[OID_TEXT]).unwrap(),
            Batch::from_rows(&rows, &[OID_TEXT]).unwrap()
        );
        assert_eq!(
            Batch::from_owned_rows(rows.clone(), &[OID_BYTEA])
                .unwrap_err()
                .to_string(),
            Batch::from_rows(&rows, &[OID_BYTEA])
                .unwrap_err()
                .to_string()
        );
        assert_eq!(
            Batch::from_owned_rows(vec![vec![], vec![]], &[])
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn batch_slice_filter_concat() {
        let batch = Batch::from_rows(
            &[
                vec![Datum::Int4(1)],
                vec![Datum::Int4(2)],
                vec![Datum::Int4(3)],
            ],
            &[OID_INT4],
        )
        .unwrap();
        let sliced = batch.slice(1, 5);
        assert_eq!(sliced.len(), 2);
        let filtered = batch.filter(&[false, true, true]);
        assert_eq!(
            filtered.rows(),
            vec![vec![Datum::Int4(2)], vec![Datum::Int4(3)]]
        );
        let joined = Batch::concat(&[batch.clone(), filtered]).unwrap();
        assert_eq!(joined.len(), 5);
    }

    #[test]
    fn zero_column_batch_carries_row_count() {
        let batch = Batch::try_new_with_len(Vec::new(), 1).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.width(), 0);
        assert_eq!(batch.rows(), vec![Vec::<Datum>::new()]);
    }
}
